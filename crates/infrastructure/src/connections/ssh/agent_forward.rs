//! SSH Agent channel 的有界准入与连接级回收。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use kerminal_application::{AppError, AppResult};
use russh::{
    Channel, ChannelOpenFailure,
    client::{ChannelOpenHandle, Msg},
};
use tokio::sync::Semaphore;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const MAX_AGENT_CHANNELS: usize = 16;
const AGENT_BUFFER_BYTES: usize = 16 * 1024;
#[cfg(windows)]
const WINDOWS_ERROR_PIPE_BUSY: i32 = 231;

/// 每个 SSH peer 拥有独立准入门禁；关闭与任务登记在同一锁下串行化。
pub(super) struct AgentForward {
    enabled: bool,
    state: Mutex<AgentState>,
    cancel: CancellationToken,
    tasks: TaskTracker,
    permits: Arc<Semaphore>,
    #[cfg(test)]
    test_agent: Mutex<Option<tokio::io::DuplexStream>>,
}

/// PTY 建立期间持有临时授权；未来被取消时 Drop 自动撤销，避免迟到入站通道绕过门禁。
pub(super) struct AgentGrant {
    owner: Arc<AgentForward>,
    committed: bool,
}

impl AgentGrant {
    /// 仅在 PTY 建立成功后保留授权，连接关闭时统一取消所有 Agent 通道。
    pub(super) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for AgentGrant {
    /// 不论失败还是 future 被丢弃，都只撤销本次尚未提交的授权。
    fn drop(&mut self) {
        if !self.committed {
            self.owner.revoke();
        }
    }
}

#[derive(Default)]
struct AgentState {
    grants: usize,
    closed: bool,
}

impl AgentForward {
    /// 缺省拒绝所有入站通道，只有目标 peer 的显式配置能创建有效 owner。
    pub(super) fn new(enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            enabled,
            state: Mutex::new(AgentState::default()),
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
            permits: Arc::new(Semaphore::new(MAX_AGENT_CHANNELS)),
            #[cfg(test)]
            test_agent: Mutex::new(None),
        })
    }

    /// 只有转发请求获确认后才开放准入；并发 PTY 各自持有一次成功计数。
    pub(super) fn arm(self: &Arc<Self>) -> Option<AgentGrant> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !self.enabled || state.closed {
            return None;
        }
        state.grants = state.grants.checked_add(1)?;
        Some(AgentGrant {
            owner: Arc::clone(self),
            committed: false,
        })
    }

    /// PTY 建立失败时只撤销本次授权，避免干扰同时成功的其它 PTY。
    fn revoke(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.grants = state.grants.saturating_sub(1);
    }

    /// 用固定配额与持久跟踪器登记任务，拒绝关闭期间及过量入站请求。
    pub(super) fn accept(&self, channel: Channel<Msg>, reply: ChannelOpenHandle) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !self.enabled || state.grants == 0 || state.closed {
            drop(state);
            drop(reply);
            return;
        }
        let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
            drop(state);
            drop(reply);
            return;
        };
        let cancel = self.cancel.clone();
        #[cfg(test)]
        let test_agent = self
            .test_agent
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        self.tasks.spawn(async move {
            let _permit = permit;
            let connected = tokio::select! {
                _ = cancel.cancelled() => return,
                result = tokio::time::timeout(Duration::from_secs(5), async {
                    #[cfg(test)]
                    if let Some(agent) = test_agent {
                        return Ok(Box::new(agent) as Box<dyn kerminal_application::connections::AsyncDuplex>);
                    }
                    connect_system_agent().await.map(|agent| Box::new(agent) as Box<dyn kerminal_application::connections::AsyncDuplex>)
                }) => match result {
                    Ok(result) => result,
                    Err(_) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "SSH Agent connection timed out")),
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
        });
    }

    /// 同步阻止后续登记并取消所有连接，允许 deadline 超时后继续等待同一批任务。
    pub(super) fn cancel(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.closed = true;
        self.cancel.cancel();
        self.tasks.close();
    }

    /// 只有所有已登记任务退出后才报告回收成功。
    pub(super) async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.cancel();
        tokio::time::timeout_at(deadline, self.tasks.wait())
            .await
            .map_err(|_| AppError::timeout("SSH Agent 转发任务回收"))
    }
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
async fn connect_system_agent() -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient>
{
    connect_named_agent(r"\\.\pipe\openssh-ssh-agent").await
}

/// 繁忙管道短暂重试，外层连接期限与取消信号共同限制等待时间。
#[cfg(windows)]
async fn connect_named_agent(
    path: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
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
async fn connect_system_agent() -> std::io::Result<tokio::net::UnixStream> {
    let path = std::env::var_os("SSH_AUTH_SOCK")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "SSH_AUTH_SOCK unavailable")
        })?;
    tokio::net::UnixStream::connect(path).await
}
