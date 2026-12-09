use interprocess::local_socket::{GenericNamespaced, ListenerOptions, ToNsName};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    io::ErrorKind,
    marker::PhantomData,
    ops::{Deref, DerefMut},
};

const MAX_TOKIO_MESSAGE_BYTES: usize = 128 * 1024;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const STALE_SOCKET_OVERWRITE_SPIN_LIMIT: std::time::Duration =
    std::time::Duration::from_millis(200);
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const SECONDARY_CONNECT_RETRY_ATTEMPTS: usize = 5;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const SECONDARY_CONNECT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(20);

/// 非 Linux Unix（如 macOS）的本地命名套接字落盘为普通文件，进程崩溃或被强杀后不会自动删除。
/// 用内核托管的独占文件锁保护主实例所有权与过期套接字回收，进程任意异常退出时由内核立即释放，
/// 既防止启动永久卡死在 `ConnectionRefused`，也避免双进程并发回收造成脑裂。
///
/// @author kongweiguang
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
struct InstanceLockGuard {
    _file: std::fs::File,
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
impl InstanceLockGuard {
    /// 尝试对每个 `id` 对应的每用户临时锁文件加非阻塞独占锁；`WouldBlock` 说明已有存活主实例。
    ///
    /// @author kongweiguang
    fn try_acquire(id: &str) -> std::io::Result<Option<Self>> {
        use std::os::unix::fs::OpenOptionsExt;

        let sanitized: String = id
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        // 与 interprocess 在非 Linux Unix 上使用的 `/tmp/<id>` 保持同一目录，避免不同启动入口
        // 的 `TMPDIR` 环境变量差异导致两个进程锁到不同的锁文件。
        let lock_dir = std::path::Path::new("/tmp");
        let path = if lock_dir.is_dir() {
            lock_dir.join(format!("{sanitized}.lock"))
        } else {
            std::env::temp_dir().join(format!("{sanitized}.lock"))
        };
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }
}

/// 占位锁守卫，使 Linux（抽象命名空间）与 Windows（命名管道）与非 Linux Unix 共享同一所有权结构。
///
/// @author kongweiguang
#[cfg(not(all(unix, not(any(target_os = "linux", target_os = "android")))))]
struct InstanceLockGuard;

#[cfg(feature = "tokio")]
use std::sync::Arc;

#[cfg(not(feature = "tokio"))]
use std::sync::mpsc::Receiver;

#[cfg(feature = "tokio")]
use tokio::sync::mpsc::Receiver;

/// Primary-instance handle,can receive messages from the Secondary instance.
pub struct PrimaryInstance<T>
where
    T: Send + Serialize + DeserializeOwned + 'static,
{
    receiver: Receiver<T>,
    #[cfg(feature = "tokio")]
    shutdown: PrimaryInstanceShutdownHandle,
}

/// Tokio 单实例监听器的关闭错误；超时不消耗任务句柄，调用方可以续等。
#[cfg(feature = "tokio")]
#[derive(Debug)]
pub enum PrimaryInstanceShutdownError {
    /// 绝对截止时间到达，监听器任务仍由原 owner 保留。
    TimedOut,
    /// 监听器任务异常退出；任务结束时其 listener 已释放。
    Join(tokio::task::JoinError),
}

/// Secondary 消息失败分类；Display 不包含 instance ID、参数或 IPC 消息正文。
#[derive(Debug)]
pub enum SecondaryInstanceSendError {
    Name(std::io::Error),
    Connect(std::io::Error),
    Serialize(serde_json::Error),
    Oversized,
    Write(std::io::Error),
}

impl std::fmt::Display for SecondaryInstanceSendError {
    /// 为旧 API 日志和 UI 错误提供固定说明，不泄露单实例标识或启动参数。
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::Name(_) => "无法构造单实例本地套接字名称",
            Self::Connect(_) => "无法连接 Kerminal 主实例",
            Self::Serialize(_) => "单实例消息编码失败",
            Self::Oversized => "单实例消息超过接收上限",
            Self::Write(_) => "单实例消息发送失败",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for SecondaryInstanceSendError {
    /// 原始错误仅作为 source 留给受控诊断，不纳入稳定展示文本。
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Name(error) | Self::Connect(error) | Self::Write(error) => Some(error),
            Self::Serialize(error) => Some(error),
            Self::Oversized => None,
        }
    }
}

#[cfg(feature = "tokio")]
impl std::fmt::Display for PrimaryInstanceShutdownError {
    /// 使用不含单实例标识或 IPC 消息的安全说明，避免错误文本泄露启动参数。
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut => formatter.write_str("等待单实例监听器关闭超时"),
            Self::Join(_) => formatter.write_str("单实例监听器任务异常结束"),
        }
    }
}

#[cfg(feature = "tokio")]
impl std::error::Error for PrimaryInstanceShutdownError {
    /// Join 错误仅保留作内部诊断来源，不将原始 IPC 内容纳入公开错误。
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::TimedOut => None,
            Self::Join(error) => Some(error),
        }
    }
}

/// 持有 package listener task 的可克隆关闭控制；deadline timeout 后保留同一 JoinHandle。
#[cfg(feature = "tokio")]
#[derive(Clone)]
pub struct PrimaryInstanceShutdownHandle {
    cancellation: tokio::sync::watch::Sender<bool>,
    listener_task: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

#[cfg(feature = "tokio")]
impl PrimaryInstanceShutdownHandle {
    /// 请求唯一 accept loop 停止并在绝对截止时间内 join，超时可对同一 owner 继续等待。
    pub async fn shutdown_until(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<(), PrimaryInstanceShutdownError> {
        self.cancellation.send_replace(true);
        let mut task_owner = tokio::time::timeout_at(deadline, self.listener_task.lock())
            .await
            .map_err(|_| PrimaryInstanceShutdownError::TimedOut)?;
        let join_result = if let Some(task) = task_owner.as_mut() {
            tokio::time::timeout_at(deadline, task).await
        } else {
            return Ok(());
        };
        match join_result {
            Ok(Ok(())) => {
                task_owner.take();
                Ok(())
            }
            Ok(Err(error)) => {
                task_owner.take();
                Err(PrimaryInstanceShutdownError::Join(error))
            }
            Err(_) => Err(PrimaryInstanceShutdownError::TimedOut),
        }
    }
}

#[cfg(feature = "tokio")]
impl<T> PrimaryInstance<T>
where
    T: Send + Serialize + DeserializeOwned + 'static,
{
    /// 给宿主保留 listener task 的独立 shutdown owner，消息 consumer 仍按原 receiver API 工作。
    pub fn shutdown_handle(&self) -> PrimaryInstanceShutdownHandle {
        self.shutdown.clone()
    }
}

#[cfg(feature = "tokio")]
impl<T> Drop for PrimaryInstance<T>
where
    T: Send + Serialize + DeserializeOwned + 'static,
{
    /// 组合根初始化失败或异常退出时，drop package 主句柄也会请求 accept loop 收尾。
    fn drop(&mut self) {
        self.shutdown.cancellation.send_replace(true);
    }
}

// Kerminal listener-lifecycle patch, @author kongweiguang.

impl<T> Deref for PrimaryInstance<T>
where
    T: Send + Serialize + DeserializeOwned + 'static,
{
    type Target = Receiver<T>;

    fn deref(&self) -> &Self::Target {
        &self.receiver
    }
}

impl<T> DerefMut for PrimaryInstance<T>
where
    T: Send + Serialize + DeserializeOwned + 'static,
{
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.receiver
    }
}

/// Secondary-instance handle, can send messages to the primary instance
pub struct SecondaryInstance<T>
where
    T: Send + Serialize + DeserializeOwned + 'static,
{
    id: String,
    _phantom: PhantomData<T>,
}

impl<T> SecondaryInstance<T>
where
    T: Send + Serialize + DeserializeOwned + 'static,
{
    /// 同步发送并保留失败分类；只有成功写入本地 socket，不表示主实例已处理业务。
    #[cfg(not(feature = "tokio"))]
    pub fn try_send_message(&self, message: T) -> Result<(), SecondaryInstanceSendError> {
        use interprocess::local_socket::traits::Stream as _;

        let id = <String as AsRef<str>>::as_ref(&self.id);
        let stream = {
            #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
            {
                let mut attempt = 0;
                loop {
                    let name = id
                        .to_ns_name::<GenericNamespaced>()
                        .map_err(SecondaryInstanceSendError::Name)?;
                    match interprocess::local_socket::Stream::connect(name) {
                        Ok(stream) => break stream,
                        Err(error)
                            if attempt + 1 < SECONDARY_CONNECT_RETRY_ATTEMPTS
                                && matches!(
                                    error.kind(),
                                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                                ) =>
                        {
                            attempt += 1;
                            std::thread::sleep(SECONDARY_CONNECT_RETRY_DELAY);
                        }
                        Err(error) => return Err(SecondaryInstanceSendError::Connect(error)),
                    }
                }
            }
            #[cfg(not(all(unix, not(any(target_os = "linux", target_os = "android")))))]
            {
                let name = id
                    .to_ns_name::<GenericNamespaced>()
                    .map_err(SecondaryInstanceSendError::Name)?;
                interprocess::local_socket::Stream::connect(name)
                    .map_err(SecondaryInstanceSendError::Connect)?
            }
        };
        serde_json::to_writer(stream, &message).map_err(SecondaryInstanceSendError::Serialize)
    }

    /// 保留同步兼容 API；新桌面入口应使用 try_send_message 处理错误。
    /// Sends a message to the primary instance.
    #[cfg(not(feature = "tokio"))]
    pub fn send_message(&self, message: T) {
        if self.try_send_message(message).is_err() {
            tracing::error!("Single-instance message could not be sent");
        }
    }

    /// 异步发送并保留失败分类；没有应用层 ACK，因此成功只代表写入完成。
    #[cfg(feature = "tokio")]
    pub async fn try_send_message(&self, message: T) -> Result<(), SecondaryInstanceSendError> {
        use interprocess::local_socket::traits::tokio::Stream;
        use tokio::io::AsyncWriteExt;

        let id = <String as AsRef<str>>::as_ref(&self.id);
        let encoded =
            serde_json::to_vec(&message).map_err(SecondaryInstanceSendError::Serialize)?;
        if encoded.len() > MAX_TOKIO_MESSAGE_BYTES {
            return Err(SecondaryInstanceSendError::Oversized);
        }
        let mut stream = {
            #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
            {
                // 若并发启动的两个进程中主实例刚拿到文件锁、套接字尚未完成 bind，做有界短重试。
                let mut attempt = 0;
                loop {
                    let name = id
                        .to_ns_name::<GenericNamespaced>()
                        .map_err(SecondaryInstanceSendError::Name)?;
                    match interprocess::local_socket::tokio::Stream::connect(name).await {
                        Ok(stream) => break stream,
                        Err(error)
                            if attempt + 1 < SECONDARY_CONNECT_RETRY_ATTEMPTS
                                && matches!(
                                    error.kind(),
                                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                                ) =>
                        {
                            attempt += 1;
                            tokio::time::sleep(SECONDARY_CONNECT_RETRY_DELAY).await;
                        }
                        Err(error) => return Err(SecondaryInstanceSendError::Connect(error)),
                    }
                }
            }
            #[cfg(not(all(unix, not(any(target_os = "linux", target_os = "android")))))]
            {
                let name = id
                    .to_ns_name::<GenericNamespaced>()
                    .map_err(SecondaryInstanceSendError::Name)?;
                interprocess::local_socket::tokio::Stream::connect(name)
                    .await
                    .map_err(SecondaryInstanceSendError::Connect)?
            }
        };
        stream
            .write_all(&encoded)
            .await
            .map_err(SecondaryInstanceSendError::Write)
    }

    /// Sends a message to the primary instance.
    #[cfg(feature = "tokio")]
    pub async fn send_message(&self, message: T) {
        if self.try_send_message(message).await.is_err() {
            tracing::error!("Single-instance message could not be sent");
        }
    }
}

/// Two-state handle for a single-instance application.
pub enum SingleApplication<T = String>
where
    T: Send + Serialize + DeserializeOwned + 'static,
{
    /// Primary instance
    PrimaryInstance(PrimaryInstance<T>),
    /// Secondary instance
    SecondaryInstance(SecondaryInstance<T>),
}

impl<T> SingleApplication<T>
where
    T: Send + Serialize + DeserializeOwned + 'static,
{
    /// Creates a single-instance application handle.
    ///
    /// # Parameters
    /// - `id`: the single-instance identifier
    ///
    /// # Panics
    /// - Panics if the name conversion fails
    /// - Panics on any other creation failure
    pub fn new(id: &str) -> SingleApplication<T> {
        #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
        let lock_guard = match InstanceLockGuard::try_acquire(id) {
            Ok(Some(guard)) => guard,
            Ok(None) => {
                return SingleApplication::SecondaryInstance(SecondaryInstance {
                    id: id.to_string(),
                    _phantom: PhantomData,
                });
            }
            Err(err) => panic!("Acquire single-instance lock failed: {}", err),
        };
        #[cfg(not(all(unix, not(any(target_os = "linux", target_os = "android")))))]
        let lock_guard = InstanceLockGuard;

        let name = match id.to_ns_name::<GenericNamespaced>() {
            Ok(name) => name,
            Err(err) => panic!("Convert to namespaced name failed: {}", err),
        };

        #[cfg(not(feature = "tokio"))]
        let listener_result = ListenerOptions::new().name(name).create_sync();

        #[cfg(feature = "tokio")]
        let listener_result = ListenerOptions::new().name(name).create_tokio();

        match listener_result {
            Ok(listener) => SingleApplication::PrimaryInstance(Self::create_single_instance(
                listener, lock_guard,
            )),
            #[cfg(target_os = "windows")]
            Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                drop(lock_guard);
                SingleApplication::SecondaryInstance(SecondaryInstance {
                    id: id.to_string(),
                    _phantom: PhantomData,
                })
            }
            #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
            Err(err) if err.kind() == ErrorKind::AddrInUse => {
                // 已持有独占文件锁时再探测既有套接字：仅当确认无存活旧版主进程监听（ConnectionRefused/NotFound）
                // 时才覆盖遗留死套接字；若旧版进程仍在运行则退回 Secondary，避免误删旧实例监听。
                use interprocess::local_socket::traits::Stream as _;

                let probe_name = match id.to_ns_name::<GenericNamespaced>() {
                    Ok(name) => name,
                    Err(err) => panic!("Convert to namespaced name failed: {}", err),
                };
                match interprocess::local_socket::Stream::connect(probe_name) {
                    Ok(_) => {
                        drop(lock_guard);
                        SingleApplication::SecondaryInstance(SecondaryInstance {
                            id: id.to_string(),
                            _phantom: PhantomData,
                        })
                    }
                    Err(connect_err)
                        if matches!(
                            connect_err.kind(),
                            ErrorKind::ConnectionRefused | ErrorKind::NotFound
                        ) =>
                    {
                        let overwrite_name = match id.to_ns_name::<GenericNamespaced>() {
                            Ok(name) => name,
                            Err(err) => panic!("Convert to namespaced name failed: {}", err),
                        };
                        #[cfg(not(feature = "tokio"))]
                        let reclaimed = ListenerOptions::new()
                            .name(overwrite_name)
                            .try_overwrite(true)
                            .max_spin_time(STALE_SOCKET_OVERWRITE_SPIN_LIMIT)
                            .create_sync();
                        #[cfg(feature = "tokio")]
                        let reclaimed = ListenerOptions::new()
                            .name(overwrite_name)
                            .try_overwrite(true)
                            .max_spin_time(STALE_SOCKET_OVERWRITE_SPIN_LIMIT)
                            .create_tokio();
                        match reclaimed {
                            Ok(listener) => SingleApplication::PrimaryInstance(
                                Self::create_single_instance(listener, lock_guard),
                            ),
                            Err(reclaim_err) if reclaim_err.kind() == ErrorKind::AddrInUse => {
                                drop(lock_guard);
                                SingleApplication::SecondaryInstance(SecondaryInstance {
                                    id: id.to_string(),
                                    _phantom: PhantomData,
                                })
                            }
                            Err(reclaim_err) => {
                                panic!("Reclaim stale local socket failed: {}", reclaim_err)
                            }
                        }
                    }
                    Err(_) => {
                        drop(lock_guard);
                        SingleApplication::SecondaryInstance(SecondaryInstance {
                            id: id.to_string(),
                            _phantom: PhantomData,
                        })
                    }
                }
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            Err(err) if err.kind() == ErrorKind::AddrInUse => {
                drop(lock_guard);
                SingleApplication::SecondaryInstance(SecondaryInstance {
                    id: id.to_string(),
                    _phantom: PhantomData,
                })
            }
            Err(err) => panic!("Create local socket failed: {}", err),
        }
    }

    #[cfg(not(feature = "tokio"))]
    fn create_single_instance(
        listener: interprocess::local_socket::Listener,
        lock_guard: InstanceLockGuard,
    ) -> PrimaryInstance<T> {
        let (sender, receiver) = std::sync::mpsc::channel::<T>();
        let _ = std::thread::spawn(move || {
            let _lock_guard = lock_guard;
            loop {
                use interprocess::local_socket::traits::ListenerExt as _;
                use std::io::Read as _;

                for mut conn in listener.incoming().filter_map(|conn| {
                    conn.map_err(|err| tracing::error!("Incoming connection failed: {err}"))
                        .ok()
                }) {
                    let mut buffer = Vec::new();
                    if let Err(err) = conn.read_to_end(&mut buffer) {
                        tracing::error!("Read data failed: {err}");
                        continue;
                    }
                    if buffer.is_empty() {
                        continue;
                    }
                    let data = match serde_json::from_slice::<T>(&buffer) {
                        Ok(data) => data,
                        Err(err) => {
                            tracing::error!("Deserialize data failed: {err}");
                            continue;
                        }
                    };
                    if let Err(err) = sender.send(data) {
                        tracing::error!("Send data failed: {err}");
                    }
                }
            }
        });
        PrimaryInstance { receiver }
    }

    #[cfg(feature = "tokio")]
    /// 以一个有界 accept loop owner 管理 listener 和所有已接入消息任务，确保关闭可 join。
    fn create_single_instance(
        listener: interprocess::local_socket::tokio::Listener,
        lock_guard: InstanceLockGuard,
    ) -> PrimaryInstance<T> {
        let (sender, receiver) = tokio::sync::mpsc::channel::<T>(16);
        let (cancellation, mut cancelled) = tokio::sync::watch::channel(false);
        let listener_task = tokio::spawn(async move {
            const MAX_ACTIVE_CONNECTIONS: usize = 16;
            let mut connections = tokio::task::JoinSet::new();
            loop {
                use interprocess::local_socket::traits::tokio::Listener as _;

                tokio::select! {
                    biased;
                    change = cancelled.changed() => {
                        if change.is_err() || *cancelled.borrow() {
                            break;
                        }
                    }
                    joined = connections.join_next(), if !connections.is_empty() => {
                        if let Some(Err(_)) = joined {
                            tracing::warn!("Single-instance message task ended unexpectedly");
                        }
                    }
                    accepted = listener.accept(), if connections.len() < MAX_ACTIVE_CONNECTIONS => {
                        let conn = match accepted {
                            Ok(conn) => conn,
                            Err(error) => {
                                tracing::error!("There was an error with an incoming connection: {error}");
                                break;
                            }
                        };
                        let sender = sender.clone();
                        connections.spawn(async move {
                            use tokio::io::AsyncReadExt;
                            let mut buffer = Vec::new();
                            let mut conn = conn.take((MAX_TOKIO_MESSAGE_BYTES + 1) as u64);

                            if let Err(error) = conn.read_to_end(&mut buffer).await {
                                tracing::error!("Read data failed: {error}");
                                return;
                            };
                            if buffer.is_empty() {
                                return;
                            }
                            if buffer.len() > MAX_TOKIO_MESSAGE_BYTES {
                                tracing::warn!("Rejected oversized single-instance message");
                                return;
                            }

                            let data = match serde_json::from_slice::<T>(&buffer) {
                                Ok(data) => data,
                                Err(error) => {
                                    tracing::error!("Deserialize data failed: {error}");
                                    return;
                                }
                            };

                            if let Err(error) = sender.send(data).await {
                                tracing::error!("Send data failed: {error}");
                            }
                        });
                    }
                }
            }

            connections.abort_all();
            while connections.join_next().await.is_some() {}
            // 先释放并 unlink 套接字，再释放独占文件锁，确保后续主实例接管时不存在半关闭竞态。
            drop(listener);
            drop(lock_guard);
        });

        PrimaryInstance {
            receiver,
            shutdown: PrimaryInstanceShutdownHandle {
                cancellation,
                listener_task: Arc::new(tokio::sync::Mutex::new(Some(listener_task))),
            },
        }
    }
}
