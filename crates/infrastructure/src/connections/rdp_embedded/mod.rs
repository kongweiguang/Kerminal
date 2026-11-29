//! 内置 RDP 受管会话、事件与协议适配。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{
        RdpInputCommand, RdpSessionEventStream, RdpSessionFactory, RdpSessionHandle,
        RdpSessionTarget,
    },
};
use tokio::{
    sync::{Mutex as AsyncMutex, mpsc, oneshot},
    task::JoinHandle,
    time::{Instant as TokioInstant, timeout_at},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub mod channels;
pub mod cliprdr;
pub mod cliprdr_cache;
pub mod cliprdr_download;
pub mod cliprdr_drop;
mod cliprdr_file_worker;
pub mod cliprdr_files;
pub mod cliprdr_image;
pub mod cliprdr_limit;
pub mod cliprdr_raw;
pub mod cliprdr_raw_frames;
mod config;
mod diagnostics;
mod dvc_channel;
mod dvc_guard;
mod egfx;
mod events;
pub mod framebuffer;
mod handshake;
pub mod input;
mod network;
mod presentation;
pub mod rdpdr;
pub mod rdpdr_path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod rdpdr_unix;
mod rdpdr_worker;
pub mod tls;
mod worker;
mod worker_clipboard;
mod worker_clipboard_files;
mod worker_clipboard_io;

use events::{EventHub, FailedEventStream};

const INPUT_CAPACITY: usize = 256;
const SESSION_CAPACITY: usize = 128;
type Registry = Mutex<HashMap<Uuid, Arc<ManagedEmbeddedSession>>>;

/// 工厂同步门禁和注册表共用锁域，关闭期间不能出现未登记的新会话。
pub struct IronRdpSessionFactory {
    sessions: Arc<Registry>,
    shutting_down: AtomicBool,
    cache_root: PathBuf,
    cache_sessions: Mutex<HashSet<Uuid>>,
    cache_cleanup: AsyncMutex<Option<JoinHandle<AppResult<()>>>>,
}

struct ManagedEmbeddedSession {
    id: Uuid,
    input: mpsc::Sender<RdpInputCommand>,
    cancellation: CancellationToken,
    events: Arc<EventHub>,
    join: AsyncMutex<JoinState>,
    registry: Weak<Registry>,
}

struct JoinState {
    task: Option<JoinHandle<AppResult<()>>>,
    result: Option<AppResult<()>>,
}

/// 会话句柄与 registry 共享 owner；关闭超时后 join handle 仍保留供重试。
pub struct IronRdpSessionHandle {
    managed: Arc<ManagedEmbeddedSession>,
}

impl Default for IronRdpSessionFactory {
    /// 默认实例独占自己的会话目录，不创建额外 Tokio runtime。
    fn default() -> Self {
        Self::new()
    }
}

impl IronRdpSessionFactory {
    /// 会话在调用方的共享 runtime 上执行，工厂只负责登记和关闭资源。
    pub fn new() -> Self {
        Self::build(cliprdr_cache::clipboard_cache_root())
    }

    /// 测试或隔离宿主可指定绝对缓存根，避免接触真实用户会话目录。
    pub fn with_cache_root(root: PathBuf) -> AppResult<Self> {
        if !root.is_absolute() {
            return Err(AppError::invalid("RDP 剪贴板缓存根必须为绝对路径"));
        }
        Ok(Self::build(root))
    }

    /// 缓存登记与受管清理任务由工厂持有，单个会话关闭后仍可继续粘贴。
    fn build(root: PathBuf) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            shutting_down: AtomicBool::new(false),
            cache_root: root,
            cache_sessions: Mutex::new(HashSet::new()),
            cache_cleanup: AsyncMutex::new(None),
        }
    }

    /// 先取消所有 owner，再逐个按同一绝对截止时间 join；超时保留未完成记录。
    pub async fn shutdown_until(&self, deadline: TokioInstant) -> AppResult<usize> {
        let sessions = {
            let sessions = self
                .sessions
                .lock()
                .map_err(|_| AppError::infrastructure("RDP 会话目录不可用"))?;
            self.shutting_down.store(true, Ordering::Release);
            sessions.values().cloned().collect::<Vec<_>>()
        };
        for session in &sessions {
            session.cancellation.cancel();
        }
        let mut completed = 0;
        let mut first_error = None;
        for session in sessions {
            match session.close_until(deadline).await {
                Ok(()) => completed += 1,
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        // 即使个别会话回收失败或超时，也必须继续收尾其余会话与磁盘剪贴板缓存，避免临时文件泄漏。
        if let Err(error) = self.cleanup_clipboard_cache(deadline).await {
            first_error.get_or_insert(error);
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(completed),
        }
    }

    /// 清理任务跨超时保留 owner；重试等待同一任务，不冒称缓存已释放。
    async fn cleanup_clipboard_cache(&self, deadline: TokioInstant) -> AppResult<()> {
        let mut cleanup = timeout_at(deadline, self.cache_cleanup.lock())
            .await
            .map_err(|_| AppError::timeout("等待 RDP 剪贴板缓存清理锁"))?;
        if cleanup.is_none() {
            let ids = self
                .cache_sessions
                .lock()
                .map_err(|_| AppError::infrastructure("RDP 剪贴板缓存目录不可用"))?
                .iter()
                .copied()
                .collect::<Vec<_>>();
            if ids.is_empty() {
                return Ok(());
            }
            let root = self.cache_root.clone();
            *cleanup = Some(tokio::task::spawn_blocking(move || {
                for id in ids {
                    cliprdr_cache::cleanup_session(&root, id)?;
                }
                Ok(())
            }));
        }
        let task = cleanup
            .as_mut()
            .ok_or_else(|| AppError::infrastructure("RDP 剪贴板清理任务不可用"))?;
        let outcome = timeout_at(deadline, task)
            .await
            .map_err(|_| AppError::timeout("等待 RDP 剪贴板缓存清理"))?;
        *cleanup = None;
        let result = outcome.map_err(|error| {
            AppError::infrastructure_with_source("RDP 剪贴板缓存清理任务失败", error)
        })?;
        result?;
        self.cache_sessions
            .lock()
            .map_err(|_| AppError::infrastructure("RDP 剪贴板缓存目录不可用"))?
            .clear();
        Ok(())
    }
}

impl Drop for IronRdpSessionFactory {
    /// 异常丢弃工厂也要通知所有 actor；最终回收仍由显式 shutdown 等待确认。
    fn drop(&mut self) {
        if let Ok(sessions) = self.sessions.lock() {
            for session in sessions.values() {
                session.cancellation.cancel();
            }
        }
    }
}

#[async_trait]
impl RdpSessionFactory for IronRdpSessionFactory {
    /// 先登记 actor 与有界输入，再返回句柄；已关闭工厂不能与新建并发穿越门禁。
    async fn open(
        &self,
        target: RdpSessionTarget,
        cancel: CancellationToken,
    ) -> AppResult<Arc<dyn RdpSessionHandle>> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("RDP 会话打开已取消"));
        }
        if !(640..=8192).contains(&target.initial_width)
            || !target.initial_width.is_multiple_of(2)
            || !(480..=8192).contains(&target.initial_height)
            || !(100..=500).contains(&target.scale_percent)
        {
            return Err(AppError::invalid("RDP 会话初始尺寸无效"));
        }
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| AppError::infrastructure("RDP 异步运行时不可用"))?;
        let needs_preflight = !target.shared_folders.is_empty();
        let (ready_sender, ready_receiver) = if needs_preflight {
            let (sender, receiver) = oneshot::channel();
            (Some(sender), Some(receiver))
        } else {
            (None, None)
        };
        let managed = {
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|_| AppError::infrastructure("RDP 会话目录不可用"))?;
            if self.shutting_down.load(Ordering::Acquire) {
                return Err(AppError::cancelled("RDP 会话服务正在关闭"));
            }
            if sessions.len() >= SESSION_CAPACITY {
                return Err(AppError::conflict("RDP 会话数量已达上限"));
            }
            let id = Uuid::new_v4();
            self.cache_sessions
                .lock()
                .map_err(|_| AppError::infrastructure("RDP 剪贴板缓存目录不可用"))?
                .insert(id);
            let cancellation = CancellationToken::new();
            let events = EventHub::new();
            let (input, receiver) = mpsc::channel(INPUT_CAPACITY);
            let task = runtime.spawn(worker::run(
                target,
                cancel.clone(),
                cancellation.clone(),
                receiver,
                events.clone(),
                ready_sender,
                worker::ClipboardSession {
                    id,
                    root: self.cache_root.clone(),
                },
            ));
            let managed = Arc::new(ManagedEmbeddedSession {
                id,
                input,
                cancellation,
                events,
                join: AsyncMutex::new(JoinState {
                    task: Some(task),
                    result: None,
                }),
                registry: Arc::downgrade(&self.sessions),
            });
            sessions.insert(id, managed.clone());
            managed
        };
        if let Some(ready_receiver) = ready_receiver {
            // 打开 future 被丢弃时仍取消受管预检，owner 保留在注册表供 shutdown 等待。
            let guard = managed.cancellation.clone().drop_guard();
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(AppError::cancelled("RDP 会话打开已取消")),
                _ = managed.cancellation.cancelled() => Err(AppError::cancelled("RDP 会话服务正在关闭")),
                result = ready_receiver => result.map_err(|_| AppError::infrastructure("RDP 共享目录预检未返回"))?,
            };
            if let Err(error) = result {
                managed.cancellation.cancel();
                // 预检失败应尽快回收；超时仍保留注册表 owner 供后续 shutdown。
                if !matches!(error, AppError::Cancelled { .. })
                    && let Err(cleanup) = managed
                        .close_until(TokioInstant::now() + std::time::Duration::from_secs(5))
                        .await
                {
                    return Err(error.with_source(cleanup));
                }
                return Err(error);
            }
            if cancel.is_cancelled() || managed.cancellation.is_cancelled() {
                return Err(AppError::cancelled("RDP 会话打开已取消"));
            }
            let _ = guard.disarm();
        }
        Ok(Arc::new(IronRdpSessionHandle { managed }))
    }
}

impl ManagedEmbeddedSession {
    /// 单个 owner 可被多个关闭者等待；超时不会取走任务句柄或清理目录。
    async fn close_until(&self, deadline: TokioInstant) -> AppResult<()> {
        self.cancellation.cancel();
        let mut join = timeout_at(deadline, self.join.lock())
            .await
            .map_err(|_| AppError::timeout("等待 RDP 会话关闭锁"))?;
        if let Some(Err(error)) = &join.result {
            return Err(error.clone());
        }
        if let Some(task) = &mut join.task {
            let result = timeout_at(deadline, task)
                .await
                .map_err(|_| AppError::timeout("等待 RDP 会话资源回收"))?;
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(error) => Err(AppError::infrastructure_with_source(
                    "RDP 会话任务异常终止",
                    error,
                )),
            };
            join.task = None;
            join.result = Some(outcome.clone());
            outcome?;
        }
        drop(join);
        if let Some(registry) = self.registry.upgrade() {
            let mut sessions = registry
                .lock()
                .map_err(|_| AppError::infrastructure("RDP 会话目录不可用"))?;
            if sessions
                .get(&self.id)
                .is_some_and(|session| std::ptr::eq(Arc::as_ptr(session), self))
            {
                sessions.remove(&self.id);
            }
        }
        Ok(())
    }
}

impl RdpSessionHandle for IronRdpSessionHandle {
    /// 稳定身份只对应这个受管 actor，不按 endpoint 复用。
    fn session_id(&self) -> Uuid {
        self.managed.id
    }

    /// 队列满或关闭时返回明确错误，不能丢弃可能的按键释放。
    fn try_send_input(&self, command: RdpInputCommand) -> AppResult<()> {
        if self.managed.cancellation.is_cancelled() {
            return Err(AppError::cancelled("RDP 会话正在关闭"));
        }
        match &command {
            RdpInputCommand::SetClipboardText(text) => cliprdr::validate_text(text)?,
            RdpInputCommand::SetClipboardImagePng(png)
                if png.is_empty()
                    || png.len() > crate::platform::rdp_clipboard::image::MAX_IMAGE_BYTES =>
            {
                return Err(AppError::invalid("RDP 剪贴板图片无效或过大"));
            }
            RdpInputCommand::SetClipboardFiles(paths)
            | RdpInputCommand::DropLocalFiles { paths, .. }
                if paths.is_empty()
                    || paths.len() > cliprdr_files::MAX_FILE_ENTRIES
                    || paths.iter().any(|path| !path.is_absolute()) =>
            {
                return Err(AppError::invalid("RDP 文件剪贴板路径无效"));
            }
            _ => {}
        }
        self.managed
            .input
            .try_send(command)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => AppError::conflict("RDP 输入队列已满"),
                mpsc::error::TrySendError::Closed(_) => AppError::cancelled("RDP 会话已关闭"),
            })
    }

    /// 每次订阅取得状态和完整瓦片快照，丢帧后可以安全重订阅。
    fn subscribe(&self) -> Box<dyn RdpSessionEventStream> {
        self.managed
            .events
            .subscribe()
            .unwrap_or_else(|error| Box::new(FailedEventStream(error)))
    }

    /// 适配应用层 std deadline，整个等待链不会延长调用方的绝对截止时间。
    fn close_until(
        &self,
        deadline: Instant,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
        Box::pin(self.managed.close_until(TokioInstant::from_std(deadline)))
    }
}
