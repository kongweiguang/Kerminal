//! 终端会话无锁双缓冲快照槽与 8ms 帧节拍合批发布器。
//!
//! 设计动机：
//! - 读泵解析突发 PTY 输出（如 `cat 50MB.log`）时持有 `SessionState` 锁，若 UI 直接通过
//!   `state.lock()` + `shell_integration.lock()` 回读快照，会导致严重帧抖动甚至双锁争用；
//! - 采用 `arc_swap::ArcSwapOption<PublishedFrame>` 原子发布不可变快照及 UI 绑定校验元数据，
//!   使 `render_snapshot` / `render_snapshot_ui` 退化为零锁 O(1) 原子指针加载；
//! - 节拍策略兼顾交互与吞吐：空闲首字节回显与控制操作（resize / scroll / selection / palette）
//!   立即发布；连续突发输出按 `FRAME_PACE_INTERVAL (8ms)` 合批，并在 reader `select!` 中挂载
//!   尾部 flush 定时器，确保输出停止后最后一批次绝不滞留。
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

/// 连续输出合批的帧节拍间隔（约 125 FPS）；空闲或首字节到达时立即发布，不引入交互延迟。
pub(super) const FRAME_PACE_INTERVAL: Duration = Duration::from_millis(8);

/// 不可变发布帧；同时携带渲染快照与绑定校验所需轻量元数据，彻底免去 UI 快照热路径双异步锁。
pub(super) struct PublishedFrame {
    pub(super) snapshot: Arc<RenderSnapshot>,
    pub(super) owner: SessionOwner,
    pub(super) lifecycle: SessionLifecycle,
    pub(super) shell_session_generation: u64,
    pub(super) transport_generation: u64,
    pub(super) close_history_proof: Option<CloseHistoryProof>,
}

/// 读泵与控制路径共享的节拍状态；仅在短同步临界区内读写，绝不跨 `.await` 持有。
#[derive(Default)]
struct FramePacingState {
    last_published_at: Option<Instant>,
    pending_deadline: Option<Instant>,
    pending_revision: OutputRevision,
    pending_title_only: bool,
    pending_any: bool,
}

/// 单会话最新帧原子槽位与 8ms 合批控制器。
#[derive(Default)]
pub(super) struct FrameSlot {
    latest: ArcSwapOption<PublishedFrame>,
    pacing: SyncMutex<FramePacingState>,
}

impl FrameSlot {
    /// 创建一个空槽位；会话创建或首次回退快照会立即填入初始帧。
    ///
    /// @author kongweiguang
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// 零锁 O(1) 加载最新已发布帧，供 `render_snapshot` / `render_snapshot_ui` 热路径直接读取。
    ///
    /// @author kongweiguang
    pub(super) fn load(&self) -> Option<Arc<PublishedFrame>> {
        self.latest.load_full()
    }

    /// 原子写入新发布帧并清空待刷新的尾部合批标记；仅当 `pace_at` 为 `Some` 时推进 8ms 输出节拍基准。
    ///
    /// 初始化、元数据刷新与控制命令传入 `None`，避免非输出发布误触发冷却窗口而延迟首字节回显。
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

    /// 判定 reader 批次应立即发布还是合并进当前 8ms 窗口；返回待刷新的尾部绝对截止时间。
    ///
    /// 首个批次或距离上次发布超过 `FRAME_PACE_INTERVAL` 时返回 `None` 并由调用方立即发布，
    /// 保证交互回显零额外延迟；处于突发窗口内时仅合并 revision 与变更类型并保留同一截止时间。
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

    /// 取出已到期或被强制触发的尾部待发布批次，供 reader 退出或定时器到期时立即补发。
    ///
    /// @author kongweiguang
    pub(super) fn pending_deadline(&self) -> Option<Instant> {
        let pacing = self.pacing.lock();
        pacing
            .pending_any
            .then_some(pacing.pending_deadline)
            .flatten()
    }

    /// 清除并取出当前挂起的变更类型；若无挂起批次则返回 `None`。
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

/// 由当前 `SessionState` 与无锁元数据构造一份不可变 `PublishedFrame`。
///
/// 始终按 `since_revision: None` 生成底层 `RenderSnapshot`，确保任意落后的视图都不会丢失
/// 中间脏行；配合 `kerminal-terminal` 的 `Arc` 行复用，未变更行无需深拷贝。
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

/// 立即重建并发布最新帧，同时广播 `SessionChange`；不推进 reader 输出突发冷却基准。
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

/// 立即重建并发布最新快照，同时保留调用方为生命周期事件显式指定的 `SessionChange.revision`。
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

/// 仅刷新帧上的 owner / lifecycle / generation 元数据，不触发引擎快照重建。
///
/// 若当前 8ms 节拍窗口内仍有未刷新的 reader 批次，或底层快照 revision 已落后于 engine，
/// 必须先全量发布最新快照，避免 `store_published` 清空 `pending_any` 而静默丢弃最新输出。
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

/// 按 8ms 节拍发布 reader 批次输出；空闲或首个真实输出批次立即发布，突发窗口内合批并返回尾部 deadline。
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

/// 若节拍器中存在未发布的突发尾部，立即补发一次完整最新帧并推进输出节拍基准。
///
/// @author kongweiguang
pub(super) fn flush_pending_frame(session: &ManagedSession, state: &mut SessionState) {
    if let Some(kind) = session.frame_slot.take_pending_kind() {
        let revision = state.engine.revision();
        publish_frame_now_with_revision(session, state, revision, kind, Some(Instant::now()));
    }
}

/// 按请求的 `since_revision` 零拷贝投影已发布快照；版本未变时清空 `dirty_rows` 避免无效重绘。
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
