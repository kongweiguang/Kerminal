//! The terminal session uses a lock-free dual-buffer snapshot slot, combined with an 8ms frame timing batch publisher.
//!
//! Design motivation:
//! - The read pump holds the `SessionState` lock while parsing bursty PTY output (e.g. `cat 50MB.log`); if the UI directly
//!   `state.lock()` + `shell_integration.lock()` would cause severe frame jitter or even double-lock contention when re-reading snapshots;
//! - Uses `arc_swap::ArcSwapOption<PublishedFrame>` to atomically publish immutable snapshots plus UI binding validation metadata,
//!   degrades `render_snapshot` / `render_snapshot_ui` into lock-free O(1) atomic pointer loads;
//! - The pacing policy balances interactivity with throughput: idle data is sent immediately, while
//!   control operations such as resizing, scrolling, selection, and palette changes are also sent
//!   promptly. Continuous output bursts are combined into single packets and sent at the end of each
//!   `FRAME_PACE_INTERVAL (8ms)` segment. A flush timer is used to ensure that the last batch of
//!   output is sent properly, so that it doesn’t remain pending after the main output has stopped.
//!
//! @author kongweiguang

use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use kerminal_application::sessions::{OutputRevision, SessionChange, SessionChangeKind};
use kerminal_domain::sessions::{SessionLifecycle, SessionOwner};
use kerminal_terminal::snapshot::{RenderSnapshot, RenderSnapshotRequest};
use parking_lot::Mutex as SyncMutex;
use tokio::time::Instant;

use super::{CloseHistoryProof, ManagedSession, SessionState};

/// The frame output is done in continuous bursts, with an interval of approximately 125 FPS. Frames are released immediately when they become available or when the first byte arrives, thereby avoiding any interactive delays.
pub(super) const FRAME_PACE_INTERVAL: Duration = Duration::from_millis(8);

/// It is a immutable release frame; it also carries the render snapshot and lightweight metadata required for binding verification, completely eliminating the dual asynchronous locks in the UI snapshot hot path.
pub(super) struct PublishedFrame {
    pub(super) snapshot: Arc<RenderSnapshot>,
    pub(super) owner: SessionOwner,
    pub(super) lifecycle: SessionLifecycle,
    pub(super) shell_session_generation: u64,
    pub(super) transport_generation: u64,
    pub(super) close_history_proof: Option<CloseHistoryProof>,
}

/// Read the beat state shared by the pump and the control path. Only read and write operations occur within a short synchronization critical region; never store data across `.await`.
#[derive(Default)]
struct FramePacingState {
    last_published_at: Option<Instant>,
    pending_deadline: Option<Instant>,
    pending_revision: OutputRevision,
    pending_title_only: bool,
    pending_any: bool,
}

/// The latest frame atom slot for a single session, combined with a 8ms batch controller.
#[derive(Default)]
pub(super) struct FrameSlot {
    latest: ArcSwapOption<PublishedFrame>,
    pacing: SyncMutex<FramePacingState>,
}

impl FrameSlot {
    /// Create an empty slot; the session is created or the first fallback snapshot will immediately fill in with the initial frame.
    ///
    /// @author kongweiguang
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Lock-free O(1) load of the latest published frame for direct reads on the `render_snapshot` / `render_snapshot_ui` hot paths.
    ///
    /// @author kongweiguang
    pub(super) fn load(&self) -> Option<Arc<PublishedFrame>> {
        self.latest.load_full()
    }

    /// Atomically stores the newly published frame and clears the pending trailing-coalesce marker; the 8ms output pace baseline only advances when `pace_at` is `Some`.
    ///
    /// Initialization, metadata refresh, and control commands have been sent to `None`. This prevents accidental activation of the cooling mechanism during non-output periods, thereby avoiding delays in displaying the first byte of the output.
    ///
    /// @author kongweiguang
    fn store_published(&self, frame: Arc<PublishedFrame>, pace_at: Option<Instant>) {
        self.latest.store(Some(frame));
        let mut pacing = self.pacing.lock();
        if let Some(now) = pace_at {
            pacing.last_published_at = Some(now);
        }
        pacing.pending_deadline = None;
        pacing.pending_any = false;
        pacing.pending_title_only = true;
    }

    /// Determined whether the reader batches should be released immediately or merged into the current 8ms window. Also determined the absolute deadline for the end of the batch to be refreshed.
    ///
    /// Returns `None` for the first batch of updates, or when more than `FRAME_PACE_INTERVAL`
    /// revisions have been updated since the last publication. The caller will be notified
    /// immediately, ensuring zero additional delays in interactive feedback. During burst mode,
    /// only revisions and change types are merged, while all deadlines remain unchanged.
    ///
    /// @author kongweiguang
    fn should_defer_reader_publish(
        &self,
        revision: OutputRevision,
        title_only: bool,
        now: Instant,
    ) -> Option<Instant> {
        let mut pacing = self.pacing.lock();
        let ready = pacing
            .last_published_at
            .is_none_or(|last| now.saturating_duration_since(last) >= FRAME_PACE_INTERVAL);
        if ready {
            return None;
        }
        if pacing.pending_any {
            pacing.pending_title_only &= title_only;
        } else {
            pacing.pending_any = true;
            pacing.pending_title_only = title_only;
        }
        pacing.pending_revision = revision;
        let deadline = pacing.pending_deadline.unwrap_or_else(|| {
            let base = pacing.last_published_at.unwrap_or(now);
            base + FRAME_PACE_INTERVAL
        });
        pacing.pending_deadline = Some(deadline);
        Some(deadline)
    }

    /// The expired or forcibly triggered batches of data are retrieved and ready for distribution. These batches can be used by readers to exit the system, or can be immediately distributed when the timers expire.
    ///
    /// @author kongweiguang
    pub(super) fn pending_deadline(&self) -> Option<Instant> {
        let pacing = self.pacing.lock();
        pacing
            .pending_any
            .then_some(pacing.pending_deadline)
            .flatten()
    }

    /// Clear and retrieve all currently pending change types. If there are no pending batches, return `None`.
    ///
    /// @author kongweiguang
    fn take_pending_kind(&self) -> Option<SessionChangeKind> {
        let mut pacing = self.pacing.lock();
        if !pacing.pending_any {
            return None;
        }
        let kind = if pacing.pending_title_only {
            SessionChangeKind::Title
        } else {
            SessionChangeKind::Output
        };
        pacing.pending_any = false;
        pacing.pending_deadline = None;
        pacing.pending_title_only = true;
        Some(kind)
    }
}

/// Create an immutable `PublishedFrame` from the current `SessionState` and unlocked metadata.
///
/// The underlying `RenderSnapshot` is always built using `since_revision: None`, ensuring that no
/// views with arbitrary delays will lose any intermediate dirty rows. Additionally, by reusing the
/// `Arc` lines provided by `kerminal-terminal`, unchanged lines do not need to be deeply copied.
///
/// @author kongweiguang
fn build_frame(
    session: &ManagedSession,
    state: &mut SessionState,
    snapshot: Arc<RenderSnapshot>,
) -> Arc<PublishedFrame> {
    Arc::new(PublishedFrame {
        snapshot,
        owner: state.info.owner.clone(),
        lifecycle: state.info.lifecycle,
        shell_session_generation: session.shell_session_generation(),
        transport_generation: session
            .transport_generation
            .load(std::sync::atomic::Ordering::Acquire),
        close_history_proof: state.close_history_proof.clone(),
    })
}

/// Rebuild and publish the latest frame immediately. Also, broadcast `SessionChange`. Do not proceed with sending burst cooling commands to the reader.
///
/// @author kongweiguang
pub(super) fn publish_frame_now(
    session: &ManagedSession,
    state: &mut SessionState,
    kind: SessionChangeKind,
) {
    let revision = state.engine.revision();
    publish_frame_now_with_revision(session, state, revision, kind, None);
}

/// Immediately rebuilds and publishes the latest snapshot while preserving the `SessionChange.revision` explicitly specified by the caller for lifecycle events.
///
/// @author kongweiguang
fn publish_frame_now_with_revision(
    session: &ManagedSession,
    state: &mut SessionState,
    revision: OutputRevision,
    kind: SessionChangeKind,
    pace_at: Option<Instant>,
) {
    let snapshot = Arc::new(
        state
            .engine
            .render_snapshot(RenderSnapshotRequest::default()),
    );
    let frame = build_frame(session, state, snapshot);
    session.frame_slot.store_published(frame, pace_at);
    session
        .changes
        .send_replace(SessionChange { revision, kind });
}

/// Only the owner/lifecycle/generation metadata on the frame is refreshed, without triggering the engine snapshot reconstruction.
///
/// If unflushed reader batches remain in the current 8ms pace window, or the underlying snapshot revision already lags the engine,
/// Must publish the latest full snapshot first, otherwise `store_published` clears `pending_any` and silently drops the newest output.
///
/// @author kongweiguang
pub(super) fn publish_frame_meta_only(
    session: &ManagedSession,
    state: &mut SessionState,
    revision: OutputRevision,
    kind: SessionChangeKind,
) {
    let engine_revision = state.engine.revision();
    let Some(existing) = session.frame_slot.load() else {
        publish_frame_now_with_revision(session, state, revision, kind, None);
        return;
    };
    if existing.snapshot.revision != engine_revision
        || session.frame_slot.pending_deadline().is_some()
    {
        publish_frame_now_with_revision(session, state, revision, kind, None);
        return;
    }
    let frame = build_frame(session, state, Arc::clone(&existing.snapshot));
    session.frame_slot.store_published(frame, None);
    session
        .changes
        .send_replace(SessionChange { revision, kind });
}

/// Publishes reader batch output on the 8ms pace; idle or the first real output batch publishes immediately, bursts within the window are coalesced and a trailing deadline is returned.
///
/// @author kongweiguang
pub(super) fn publish_reader_batch(
    session: &ManagedSession,
    state: &mut SessionState,
    title_only: bool,
) -> Option<Instant> {
    let now = Instant::now();
    let revision = state.engine.revision();
    if let Some(deadline) = session
        .frame_slot
        .should_defer_reader_publish(revision, title_only, now)
    {
        return Some(deadline);
    }
    let kind = if title_only {
        SessionChangeKind::Title
    } else {
        SessionChangeKind::Output
    };
    publish_frame_now_with_revision(session, state, revision, kind, Some(now));
    None
}

/// If there are any unissued burst endings in the metronome, immediately send out one complete latest frame to compensate, and continue advancing the output tempo baseline.
///
/// @author kongweiguang
pub(super) fn flush_pending_frame(session: &ManagedSession, state: &mut SessionState) {
    if let Some(kind) = session.frame_slot.take_pending_kind() {
        let revision = state.engine.revision();
        publish_frame_now_with_revision(session, state, revision, kind, Some(Instant::now()));
    }
}

/// Zero-copy projection of the published snapshot at the requested `since_revision`; when the version is unchanged `dirty_rows` is cleared to avoid useless repaints.
///
/// @author kongweiguang
pub(super) fn project_snapshot(
    frame: &PublishedFrame,
    request: RenderSnapshotRequest,
) -> RenderSnapshot {
    let mut snapshot = (*frame.snapshot).clone();
    if request.since_revision == Some(snapshot.revision) {
        snapshot.dirty_rows = Arc::from([]);
    }
    snapshot
}
