//! RDP 恢复、瓦片所有权与会话关闭的窗口内回归。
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
    /// 空闲恢复不得访问配置；任何打开调用都显式失败以暴露意外拨号。
    async fn load(&self, _: &HostId) -> AppResult<HostConnectionProfile> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(AppError::not_found("test host"))
    }

    /// 内置 RDP 使用专用投影；计数能够发现恢复期间任何意外读取。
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
    /// 恢复过程中不得访问凭据，调用本端口意味着发生意外连接。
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
    /// 计数用于验证恢复不会创建网络会话。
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
    /// 测试句柄不产生后台事件，避免与手动构造的帧序列竞争。
    async fn recv(&mut self, _: CancellationToken) -> AppResult<Option<RdpSessionEvent>> {
        Ok(None)
    }
}
struct RecordingHandle {
    commands: Arc<Mutex<Vec<RdpInputCommand>>>,
    closed: Arc<AtomicUsize>,
}
impl RdpSessionHandle for RecordingHandle {
    /// 稳定测试身份便于独立确认会话没有被替换。
    fn session_id(&self) -> Uuid {
        Uuid::nil()
    }
    /// 记录输入序列，以验证失焦释放与关闭边界。
    fn try_send_input(&self, command: RdpInputCommand) -> AppResult<()> {
        self.commands.lock().expect("commands").push(command);
        Ok(())
    }
    /// 每个订阅持有独立观察者，不共享事件消费状态。
    fn subscribe(&self) -> Box<dyn RdpSessionEventStream> {
        Box::new(EmptyStream)
    }
    /// 关闭计数只在实际 future 完成时递增，不能把创建 future 当作资源已回收。
    fn close_until(&self, _: Instant) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
        Box::pin(async move {
            self.closed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

struct FailOnceHandle(Arc<AtomicUsize>);
impl RdpSessionHandle for FailOnceHandle {
    /// 可重试关闭必须保留同一资源身份。
    fn session_id(&self) -> Uuid {
        Uuid::nil()
    }
    /// 此测试只关注关闭回执，不模拟输入队列失败。
    fn try_send_input(&self, _: RdpInputCommand) -> AppResult<()> {
        Ok(())
    }
    /// 独立空流不干扰关闭状态。
    fn subscribe(&self) -> Box<dyn RdpSessionEventStream> {
        Box::new(EmptyStream)
    }
    /// 首次失败，下一次对同一个 owner 的关闭成功。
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

/// 使用内存端口和测试窗口，不访问用户的配置根或远端。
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

/// 工厂只接受工作区标签，页面宿主不能复用远程会话。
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

/// 旧工作区不含自动连接意图时，即使激活标签也不会创建 RDP 会话。
#[gpui_kit::test]
fn rdp_cold_restore_stays_idle_without_dialing(app: &mut TestAppContext) {
    let (runtime, view, visual, calls) = mount(app, false);
    visual.update(|_, app| view.update(app, |view, cx| view.activate(cx)));
    visual.run_until_parked();
    runtime.block_on(tokio::task::yield_now());
    visual.update(|_, app| assert_eq!(view.read(app).phase, RdpViewPhase::Idle));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// 空瓦片批次推进代次但不触发重绘；有效瓦片仍发出通知并保持原有缓存行为。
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

/// 隐藏时只保留最新 CPU 瓦片；显示、替换和尺寸变化分别验证纹理退休。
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

/// 关闭正在打开的标签要等待迟到句柄，并按原截止时间真正回收它。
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

/// 失败关闭不能永久锁住视图，下一次关闭仍等待原句柄而不创建新连接。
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

/// 隐藏和关闭均发送统一修饰键释放；关闭 future 完成后才确认句柄被回收。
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
