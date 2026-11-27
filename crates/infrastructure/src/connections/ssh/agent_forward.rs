//! SSH Agent channel 的有界准入、PTY 授权和连接级回收。
//!
//! @author kongweiguang

use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use kerminal_application::{AppError, AppResult, connections::AsyncDuplex};
use russh::{
    Channel, ChannelOpenFailure,
    client::{ChannelOpenHandle, Msg},
};
use tokio::sync::Semaphore;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const MAX_AGENT_CHANNELS: usize = 16;
const AGENT_BUFFER_BYTES: usize = 16 * 1024;
const AGENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(windows)]
const WINDOWS_ERROR_PIPE_BUSY: i32 = 231;

/// 把平台连接过程与字节桥接分开，便于在不接触真实系统 Agent 时验证同一协议路径。
type AgentConnectFuture = Pin<Box<dyn Future<Output = io::Result<Box<dyn AsyncDuplex>>> + Send>>;
type AgentConnector = dyn Fn() -> AgentConnectFuture + Send + Sync;

/// 每个 SSH peer 的转发准入和任务 owner；所有入站、授权与关闭共用一把锁。
pub(super) struct AgentForward {
    enabled: bool,
    state: Mutex<AgentState>,
    cancel: CancellationToken,
    tasks: TaskTracker,
    permits: Arc<Semaphore>,
    connector: Arc<AgentConnector>,
}

#[derive(Default)]
struct AgentState {
    grants: usize,
    closed: bool,
    current: Option<Arc<AgentEpoch>>,
    retired: Vec<Arc<AgentEpoch>>,
}

/// SSH 入站 Agent channel 不携带来源 PTY；每次撤销授权时退役当前批次以保守隔离。
struct AgentEpoch {
    cancel: CancellationToken,
    tasks: TaskTracker,
}

impl AgentEpoch {
    /// 子 token 让连接关闭覆盖所有批次，单个批次关闭不取消同连接的后续 PTY。
    fn new(parent: &CancellationToken) -> Arc<Self> {
        Arc::new(Self {
            cancel: parent.child_token(),
            tasks: TaskTracker::new(),
        })
    }

    /// 先阻止新任务登记，再取消已有字节桥接；调用者须在 owner 锁内执行。
    fn retire(&self) {
        self.cancel.cancel();
        self.tasks.close();
    }
}

/// 授权跟随单个 PTY 的控制器和读泵；失败或 Drop 时同步撤销，关闭可重复等待。
pub(in crate::connections) struct AgentGrant {
    owner: Arc<AgentForward>,
    retired: Mutex<Option<Vec<Arc<AgentEpoch>>>>,
}

impl AgentGrant {
    /// 原子撤销一次授权，并保存本次需确认回收的批次供超时后重试。
    pub(in crate::connections) fn revoke(&self) {
        let mut retired = self
            .retired
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if retired.is_none() {
            *retired = Some(self.owner.revoke());
        }
    }

    /// 共享调用方的绝对期限；任何仍未结束的批次都不能伪装为关闭成功。
    pub(in crate::connections) async fn close_until(
        &self,
        deadline: tokio::time::Instant,
    ) -> AppResult<()> {
        self.revoke();
        let epochs = self
            .retired
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
            .unwrap_or_default();
        for epoch in epochs {
            tokio::time::timeout_at(deadline, epoch.tasks.wait())
                .await
                .map_err(|_| AppError::timeout("SSH Agent PTY 转发任务回收"))?;
        }
        Ok(())
    }
}

impl Drop for AgentGrant {
    /// 无法异步等待的 Drop 也先撤销准入；连接级跟踪器继续保留尚未结束的任务。
    fn drop(&mut self) {
        self.revoke();
    }
}

impl AgentForward {
    /// 使用系统 Agent 连接器，调用方必须显式启用后才能创建授权。
    pub(super) fn new(enabled: bool) -> Arc<Self> {
        Self::with_connector(enabled, Arc::new(system_agent_connector))
    }

    /// 连接器属于当前 peer，不共享全局环境或测试状态；所有字节传输仍复用同一 owner。
    fn with_connector(enabled: bool, connector: Arc<AgentConnector>) -> Arc<Self> {
        Arc::new(Self {
            enabled,
            state: Mutex::new(AgentState::default()),
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
            permits: Arc::new(Semaphore::new(MAX_AGENT_CHANNELS)),
            connector,
        })
    }

    /// 服务端确认请求后创建 PTY 授权；相同连接可有多个独立 PTY。
    pub(super) fn arm(self: &Arc<Self>) -> Option<Arc<AgentGrant>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !self.enabled || state.closed {
            return None;
        }
        state.grants = state.grants.checked_add(1)?;
        if state.current.is_none() {
            state.current = Some(AgentEpoch::new(&self.cancel));
        }
        Some(Arc::new(AgentGrant {
            owner: Arc::clone(self),
            retired: Mutex::new(None),
        }))
    }

    /// 撤销一个 PTY 时退役全部当前桥接；无法识别来源的协议通道不能留给其他 PTY。
    fn revoke(&self) -> Vec<Arc<AgentEpoch>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.grants = state.grants.saturating_sub(1);
        state.retired.retain(|epoch| !epoch.tasks.is_empty());
        if let Some(epoch) = state.current.take() {
            epoch.retire();
            state.retired.push(epoch);
        }
        if state.grants > 0 && !state.closed {
            state.current = Some(AgentEpoch::new(&self.cancel));
        }
        state.retired.clone()
    }

    /// 在同一临界区登记任务与批次，避免关闭恰好越过尚未登记的转发任务。
    pub(super) fn accept(&self, channel: Channel<Msg>, reply: ChannelOpenHandle) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(epoch) = state
            .current
            .as_ref()
            .filter(|_| self.enabled && state.grants > 0 && !state.closed)
            .cloned()
        else {
            drop(state);
            drop(reply);
            return;
        };
        let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
            drop(state);
            drop(reply);
            return;
        };
        let cancel = epoch.cancel.clone();
        let connector = Arc::clone(&self.connector);
        self.tasks.spawn(epoch.tasks.track_future(async move {
            let _permit = permit;
            let connected = tokio::select! {
                _ = cancel.cancelled() => return,
                result = tokio::time::timeout(AGENT_CONNECT_TIMEOUT, connector()) => match result {
                    Ok(result) => result,
                    Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "SSH Agent connection timed out")),
                },
            };
            let mut agent = match connected {
                Ok(agent) => agent,
                Err(error) => {
                    tracing::debug!(kind = ?error.kind(), "SSH Agent 连接不可用，拒绝转发通道");
                    tokio::select! {
                        _ = cancel.cancelled() => {},
                        () = reply.reject(ChannelOpenFailure::ConnectFailed) => {},
                    }
                    return;
                }
            };
            tokio::select! {
                _ = cancel.cancelled() => return,
                () = reply.accept() => {},
            }
            let mut remote = channel.into_stream();
            bridge(&mut remote, &mut agent, &cancel).await;
        }));
    }

    /// 连接结束同步停止所有批次；实际任务仍由同一跟踪器保留到显式等待完成。
    pub(super) fn cancel(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.closed = true;
        self.cancel.cancel();
        if let Some(epoch) = state.current.as_ref() {
            epoch.retire();
        }
        self.tasks.close();
    }

    /// 只有连接上的全部桥接任务完成后，才允许 lease 报告已关闭。
    pub(super) async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.cancel();
        tokio::time::timeout_at(deadline, self.tasks.wait())
            .await
            .map_err(|_| AppError::timeout("SSH Agent 转发任务回收"))
    }
}

/// 平台连接器只传递字节流，不记录密钥材料，也不在系统 Agent 不可用时切换目标。
fn system_agent_connector() -> AgentConnectFuture {
    Box::pin(async {
        connect_system_agent()
            .await
            .map(|agent| Box::new(agent) as Box<dyn AsyncDuplex>)
    })
}

/// 固定每方向缓冲上限，并让取消立即结束两个方向的 I/O。
async fn bridge<A, B>(remote: &mut A, agent: &mut B, cancel: &CancellationToken)
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    B: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    tokio::select! {
        _ = cancel.cancelled() => {},
        result = tokio::io::copy_bidirectional_with_sizes(remote, agent, AGENT_BUFFER_BYTES, AGENT_BUFFER_BYTES) => {
            if let Err(error) = result {
                tracing::debug!(kind = ?error.kind(), "SSH Agent 转发通道已结束");
            }
        },
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/ssh_agent_forward_lifecycle.rs"]
mod tests;

/// Windows 使用 OpenSSH 标准命名管道，不读取或记录 Agent 协议正文。
#[cfg(windows)]
async fn connect_system_agent() -> io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    connect_named_agent(r"\\.\pipe\openssh-ssh-agent").await
}

/// 繁忙管道短暂重试，外层连接期限与取消信号共同限制等待时间。
#[cfg(windows)]
async fn connect_named_agent(
    path: &str,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(path) {
            Ok(agent) => return Ok(agent),
            Err(error) if error.raw_os_error() == Some(WINDOWS_ERROR_PIPE_BUSY) => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            Err(error) => return Err(error),
        }
    }
}

/// Unix 只连接系统提供的 SSH_AUTH_SOCK，未配置或失效均拒绝该通道。
#[cfg(unix)]
async fn connect_system_agent() -> io::Result<tokio::net::UnixStream> {
    let path = std::env::var_os("SSH_AUTH_SOCK")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "SSH_AUTH_SOCK unavailable"))?;
    tokio::net::UnixStream::connect(path).await
}
