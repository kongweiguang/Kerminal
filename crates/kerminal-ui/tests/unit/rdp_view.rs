//! In-window regression for RDP recovery, tile ownership, and session close.
//!
//! @author kongweiguang

use std::{
    cell::RefCell,
    future::Future,
    pin::Pin,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use async_trait::async_trait;
use gpui_kit::{Entity, TestAppContext};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor,
    connections::{
        CredentialResolver, HostConnectionRepository, ResolvedCredential,
        rdp_session::{RdpSessionEventStream, RdpSessionFactory, RdpSessionTarget},
    },
};
use kerminal_domain::connections::{CredentialRef, HostConnectionProfile};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;

struct NoHosts(Arc<AtomicUsize>);
#[async_trait]
impl HostConnectionRepository for NoHosts {
    /// Idle recovery must not access configuration; any open call fails explicitly to expose unexpected dialing.
    async fn load(&self, _: &HostId) -> AppResult<HostConnectionProfile> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(AppError::not_found("test host"))
    }

    /// Built-in RDP uses a dedicated projection; counting exposes any unexpected read during recovery.
    async fn load_rdp_host(
        &self,
        _: &HostId,
    ) -> AppResult<kerminal_application::connections::rdp_session::RdpHostSnapshot> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(AppError::not_found("test RDP host"))
    }
}
struct NoCredentials;
#[async_trait]
impl CredentialResolver for NoCredentials {
    /// Recovery must not access credentials; calling this port means an unexpected connection occurred.
    async fn resolve(
        &self,
        _: &CredentialRef,
        _: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        Err(AppError::not_found("test credential"))
    }
}
struct CountingFactory(Arc<AtomicUsize>);
#[async_trait]
impl RdpSessionFactory for CountingFactory {
    /// Counting verifies that recovery creates no network sessions.
    async fn open(
        &self,
        _: RdpSessionTarget,
        _: CancellationToken,
    ) -> AppResult<Arc<dyn RdpSessionHandle>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(AppError::not_found("test session"))
    }
}
struct EmptyStream;
#[async_trait]
impl RdpSessionEventStream for EmptyStream {
    /// Test handles produce no background events, avoiding races with the manually constructed frame sequence.
    async fn recv(&mut self, _: CancellationToken) -> AppResult<Option<RdpSessionEvent>> {
        Ok(None)
    }
}
struct RecordingHandle {
    commands: Arc<Mutex<Vec<RdpInputCommand>>>,
    closed: Arc<AtomicUsize>,
}
impl RdpSessionHandle for RecordingHandle {
    /// A stable test identity lets assertions independently confirm the session was never replaced.
    fn session_id(&self) -> Uuid {
        Uuid::nil()
    }
    /// Records the input sequence to verify focus-loss release and close boundaries.
    fn try_send_input(&self, command: RdpInputCommand) -> AppResult<()> {
        self.commands.lock().expect("commands").push(command);
        Ok(())
    }
    /// Each subscription holds an independent observer; event-consumption state is never shared.
    fn subscribe(&self) -> Box<dyn RdpSessionEventStream> {
        Box::new(EmptyStream)
    }
    /// The close counter increments only when the actual future completes; creating the future must not count as recycled.
    fn close_until(&self, _: Instant) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
        Box::pin(async move {
            self.closed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

struct FailOnceHandle(Arc<AtomicUsize>);
impl RdpSessionHandle for FailOnceHandle {
    /// A retryable close must preserve the same resource identity.
    fn session_id(&self) -> Uuid {
        Uuid::nil()
    }
    /// This test only cares about close receipts and does not simulate input-queue failures.
    fn try_send_input(&self, _: RdpInputCommand) -> AppResult<()> {
        Ok(())
    }
    /// An independent empty stream does not interfere with close state.
    fn subscribe(&self) -> Box<dyn RdpSessionEventStream> {
        Box::new(EmptyStream)
    }
    /// First close fails; the next close for the same owner succeeds.
    fn close_until(&self, _: Instant) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
        Box::pin(async move {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(AppError::infrastructure("first close failed"))
            } else {
                Ok(())
            }
        })
    }
}

/// Uses in-memory ports and a test window, never touching the user's config root or remotes.
fn mount(
    app: &mut TestAppContext,
    auto_connect: bool,
) -> (
    tokio::runtime::Runtime,
    Entity<RdpSessionView>,
    &mut gpui_kit::VisualTestContext,
    Arc<AtomicUsize>,
) {
    app.update(gpui_kit::init);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let calls = Arc::new(AtomicUsize::new(0));
    let sessions = Arc::new(RdpSessionService::new(
        Arc::new(NoHosts(calls.clone())),
        Arc::new(NoCredentials),
        Arc::new(CountingFactory(calls.clone())),
    ));
    let state = RdpSavedState {
        host_id: HostId::parse("test-rdp").expect("id"),
        scale_mode: RdpScaleMode::Fit,
        capture_keyboard: false,
        toolbar_hidden: false,
        auto_connect,
    };
    let mounted = Rc::new(RefCell::new(None));
    let slot = mounted.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let view =
            cx.new(|cx| RdpSessionView::new(state, None, sessions, None, executor, window, cx));
        *slot.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = mounted.borrow_mut().take().expect("mounted");
    (runtime, view, visual, calls)
}

#[path = "rdp_clipboard.rs"]
mod clipboard;
#[path = "rdp_detach_tiles.rs"]
mod detach_tiles;
#[path = "rdp_display_polish.rs"]
mod display_polish;
#[path = "rdp_pointer_polish.rs"]
mod pointer_polish;
#[path = "rdp_shortcut_errors.rs"]
mod shortcut_errors;
#[path = "rdp_toolbar_pointer.rs"]
mod toolbar_pointer;
#[path = "rdp_ui_polish.rs"]
mod ui_polish;

/// The factory only accepts workspace tabs; page hosts must not reuse remote sessions.
#[test]
fn rdp_factory_supports_tabs_but_not_pages() {
    use crate::features::rdp::content::{RDP_SESSION_CONTENT_ID, RdpContentFactory};
    use crate::plugins::content::{ContentFactory, ContentKind};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let calls = Arc::new(AtomicUsize::new(0));
    let sessions = Arc::new(RdpSessionService::new(
        Arc::new(NoHosts(calls.clone())),
        Arc::new(NoCredentials),
        Arc::new(CountingFactory(calls)),
    ));
    let factory = RdpContentFactory::new(
        sessions,
        None,
        ApplicationTaskExecutor::new(runtime.handle().clone()),
    );
    assert_eq!(factory.content_id(), RDP_SESSION_CONTENT_ID);
    assert!(factory.supports(ContentKind::Tab));
    assert!(!factory.supports(ContentKind::Page));
    assert!(factory.supports_state_version(1));
    assert!(!factory.supports_state_version(2));
}

/// When the old workspace carries no auto-connect intent, activating the tab still creates no RDP session.
#[gpui_kit::test]
fn rdp_cold_restore_stays_idle_without_dialing(app: &mut TestAppContext) {
    let (runtime, view, visual, calls) = mount(app, false);
    visual.update(|_, app| view.update(app, |view, cx| view.activate(cx)));
    visual.run_until_parked();
    runtime.block_on(tokio::task::yield_now());
    visual.update(|_, app| assert_eq!(view.read(app).phase, RdpViewPhase::Idle));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// Empty tile batches advance the generation without repainting; valid tiles still notify and keep original caching behavior.
#[gpui_kit::test]
fn rdp_empty_tile_batches_do_not_notify(app: &mut TestAppContext) {
    let (_runtime, view, visual, _) = mount(app, false);
    let notifications = Rc::new(std::cell::Cell::new(0));
    let observed = notifications.clone();
    let _subscription =
        visual.update(|_, app| app.observe(&view, move |_, _| observed.set(observed.get() + 1)));
    visual.run_until_parked();
    notifications.set(0);
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.apply_event(
                RdpSessionEvent::TilesUpdated {
                    generation: 5,
                    tiles: Vec::new(),
                },
                cx,
            );
            assert_eq!(view.generation, 5);
            assert!(view.pending_tiles.is_empty());
        })
    });
    assert_eq!(notifications.get(), 0);
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.apply_event(
                RdpSessionEvent::TilesUpdated {
                    generation: 5,
                    tiles: vec![RdpDirtyTile {
                        col: 0,
                        row: 0,
                        width: 1,
                        height: 1,
                        bgra_bytes: Arc::from(vec![0; 4]),
                    }],
                },
                cx,
            );
        })
    });
    assert_eq!(notifications.get(), 1);
}

/// While hidden only the latest CPU tile is kept; display, replacement, and resize each verify texture retirement.
#[gpui_kit::test]
fn rdp_tile_retirement_and_hidden_flush(app: &mut TestAppContext) {
    let (_runtime, view, visual, _) = mount(app, false);
    let tile = |value| RdpDirtyTile {
        col: 0,
        row: 0,
        width: 2,
        height: 2,
        bgra_bytes: Arc::from(vec![value; 16]),
    };
    visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.apply_event(
                RdpSessionEvent::FrameResized {
                    width: 2,
                    height: 2,
                    tile_size: 2,
                },
                cx,
            );
            view.apply_event(
                RdpSessionEvent::TilesUpdated {
                    generation: 1,
                    tiles: vec![tile(1)],
                },
                cx,
            );
            view.apply_event(
                RdpSessionEvent::TilesUpdated {
                    generation: 2,
                    tiles: vec![tile(2)],
                },
                cx,
            );
            assert!(view.tiles.is_empty());
            assert_eq!(view.pending_tiles.len(), 1);
            view.visibility_changed(true, true, cx).expect("visible");
            assert_eq!(view.tiles[&(0, 0)].as_bytes(0).expect("frame")[0], 2);
            view.apply_event(
                RdpSessionEvent::TilesUpdated {
                    generation: 3,
                    tiles: vec![tile(3)],
                },
                cx,
            );
            assert_eq!(view.retired_images.len(), 1);
            view.apply_event(
                RdpSessionEvent::FrameResized {
                    width: 4,
                    height: 4,
                    tile_size: 2,
                },
                cx,
            );
            assert!(view.tiles.is_empty());
            assert_eq!(view.retired_images.len(), 2);
        })
    });
    visual.update(|window, cx| window.draw(cx).clear(cx));
    visual.update(|_, app| assert!(view.read(app).retired_images.is_empty()));
}

/// Closing a tab that is still opening must wait for the late handle and truly recycle it by the original deadline.
#[gpui_kit::test]
fn rdp_close_waits_for_late_open_result(app: &mut TestAppContext) {
    let (_runtime, view, visual, _) = mount(app, false);
    let commands = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicUsize::new(0));
    let pending = PendingOpen::new();
    let future = visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.pending_open = Some(pending.clone());
            let original_generation = view.opening_generation;
            let future = view
                .begin_close(Instant::now() + std::time::Duration::from_secs(1), cx)
                .expect("close");
            assert_ne!(
                view.opening_generation, original_generation,
                "stale open callback must be invalidated"
            );
            future
        })
    });
    pending.finish(Ok(Arc::new(RecordingHandle {
        commands,
        closed: closed.clone(),
    })));
    futures::executor::block_on(future).expect("late session closed");
    assert_eq!(closed.load(Ordering::SeqCst), 1);
}

/// A failed close must not permanently lock the view; the next close still waits for the original handle without creating a new connection.
#[gpui_kit::test]
fn rdp_close_failure_can_retry_the_same_handle(app: &mut TestAppContext) {
    let (_runtime, view, visual, _) = mount(app, false);
    let attempts = Arc::new(AtomicUsize::new(0));
    let first = visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.session = Some(Arc::new(FailOnceHandle(attempts.clone())));
            view.begin_close(Instant::now() + std::time::Duration::from_secs(1), cx)
                .expect("first close")
        })
    });
    assert!(futures::executor::block_on(first).is_err());
    let second = visual.update(|_, app| {
        view.update(app, |view, cx| {
            assert!(!view.is_closing());
            view.begin_close(Instant::now() + std::time::Duration::from_secs(1), cx)
                .expect("retry close")
        })
    });
    futures::executor::block_on(second).expect("closed");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

/// Both hide and close send a unified modifier release; handle recycling is confirmed only after the close future completes.
#[gpui_kit::test]
fn rdp_visibility_and_close_release_remote_keys(app: &mut TestAppContext) {
    let (_runtime, view, visual, _) = mount(app, false);
    let commands = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicUsize::new(0));
    let handle = Arc::new(RecordingHandle {
        commands: commands.clone(),
        closed: closed.clone(),
    });
    let future = visual.update(|_, app| {
        view.update(app, |view, cx| {
            view.session = Some(handle);
            view.capturing = true;
            view.visibility_changed(false, false, cx).expect("hide");
            assert!(!view.capturing);
            view.begin_close(Instant::now() + std::time::Duration::from_secs(1), cx)
                .expect("close")
        })
    });
    assert_eq!(closed.load(Ordering::SeqCst), 0);
    futures::executor::block_on(future).expect("closed");
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    assert_eq!(
        commands
            .lock()
            .expect("commands")
            .iter()
            .filter(|command| **command == RdpInputCommand::ReleaseAllModifiers)
            .count(),
        2
    );
}
