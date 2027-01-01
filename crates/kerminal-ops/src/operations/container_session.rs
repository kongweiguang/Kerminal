//! Support for handling SessionTransport interactions between Docker and Podman.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, ffi::OsString, sync::Arc, time::Duration};

use async_trait::async_trait;
use kerminal_core::{
    AppError, AppResult,
    connections::{
        ConnectionIntent, RemoteConnectionLease, RemoteConnectionService, TerminalOpenRequest,
    },
    model::{
        files::ContainerRuntime,
        sessions::{ContainerSessionTarget, LocalSessionTarget, SessionTarget, TerminalSize},
    },
    sessions::{
        SessionOpenCleanupOwner, SessionTransport, SessionTransportFactory,
        SessionTransportOpenError,
    },
};
use kerminal_session::{
    connections::attach_owned_ssh_lease, local_pty::LocalPtySessionTransportFactory,
};
use tokio_util::sync::CancellationToken;

const LEASE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

/// If the creation of the container with SSH/PTY method fails, the System will send the task to SessionManager for retrying the closure of the allocated lease.
struct ContainerLeaseCleanupOwner {
    lease: RemoteConnectionLease,
}

#[async_trait]
impl SessionOpenCleanupOwner for ContainerLeaseCleanupOwner {
    /// The timeout will not discard the connection handle. The SessionManager can continue to clean up before the unified shutdown deadline.
    ///
    /// @author kongweiguang
    async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.lease
            .close_until(deadline, "container session transport open failed")
            .await
    }
}

/// Route the container to a local PTY or SSH PTY, without needing to create a separate terminal registry.
pub struct ContainerSessionTransportFactory {
    local: LocalPtySessionTransportFactory,
    connections: Arc<dyn RemoteConnectionService>,
}

impl ContainerSessionTransportFactory {
    /// The process involves injecting the shared SSH service into the system. The local target initiates container operations via a stateless PTY provider.
    pub fn new(connections: Arc<dyn RemoteConnectionService>) -> Self {
        Self {
            local: LocalPtySessionTransportFactory::new(),
            connections,
        }
    }
}

#[async_trait]
impl SessionTransportFactory for ContainerSessionTransportFactory {
    /// Only ContainerSessionTarget is accepted as the target. Any failed SSH leases will be handed over to SessionManager for processing.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        target: &SessionTarget,
        size: TerminalSize,
        cancellation: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        let SessionTarget::Container(target) = target else {
            return Err(AppError::unsupported("容器终端 provider 不支持此会话目标").into());
        };
        validate_container_target(target)?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("容器终端创建已取消").into());
        }

        match target.host_id.as_ref() {
            None => {
                let local_target = SessionTarget::Local(LocalSessionTarget {
                    program: runtime_program(target.runtime).into(),
                    args: runtime_arguments(target),
                    working_directory: None,
                    environment: BTreeMap::new(),
                });
                self.local.open(&local_target, size, cancellation).await
            }
            Some(host_id) => self.open_remote(target, host_id, size, cancellation).await,
        }
    }
}

impl ContainerSessionTransportFactory {
    /// Each remote connection involves a separate lease. If the connection fails, that lease will be terminated, but any error messages will still be retained.
    ///
    /// @author kongweiguang
    async fn open_remote(
        &self,
        target: &ContainerSessionTarget,
        host_id: &kerminal_core::model::identity::HostId,
        size: TerminalSize,
        cancellation: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        let arguments = runtime_arguments(target)
            .into_iter()
            .map(|argument| {
                argument
                    .into_string()
                    .map_err(|_| AppError::invalid("远程容器命令包含非 UTF-8 参数"))
            })
            .collect::<AppResult<Vec<_>>>()?;
        let lease = self
            .connections
            .connect(
                host_id.clone(),
                ConnectionIntent::Terminal,
                cancellation.clone(),
            )
            .await?;
        if cancellation.is_cancelled() {
            return Err(close_failed_lease(lease, AppError::cancelled("容器终端创建已取消")).await);
        }
        match lease
            .open_terminal(
                TerminalOpenRequest {
                    term: "xterm-256color".to_owned(),
                    size,
                    environment: BTreeMap::new(),
                    command: None,
                    program: Some(runtime_program(target.runtime).to_owned()),
                    args: arguments,
                    working_directory: None,
                },
                cancellation.clone(),
            )
            .await
        {
            Ok(transport) => Ok(attach_owned_ssh_lease(
                transport,
                lease,
                "remote container terminal session closed",
            )),
            Err(error) => Err(close_failed_lease(lease, error).await),
        }
    }
}

/// Fixed the container identification and command constraints, to prevent the CLI from interpreting user inputs as options or empty commands.
fn validate_container_target(target: &ContainerSessionTarget) -> AppResult<()> {
    let mut chars = target.container_id.chars();
    if !chars
        .next()
        .is_some_and(|character| character.is_ascii_alphanumeric())
        || target.container_id.len() > 128
        || !chars.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-')
        })
    {
        return Err(AppError::invalid("容器标识格式无效"));
    }
    if target.command.is_empty()
        || target.command.iter().any(|argument| {
            argument.is_empty() || argument.to_string_lossy().chars().any(char::is_control)
        })
    {
        return Err(AppError::invalid("容器 exec 命令无效"));
    }
    Ok(())
}

/// Returns a fixed-size runtime executable; user inputs are only passed as separate arguments in the subsequent argv elements.
fn runtime_program(runtime: ContainerRuntime) -> &'static str {
    match runtime {
        ContainerRuntime::Docker => "docker",
        ContainerRuntime::Podman => "podman",
    }
}

/// Construct `exec -it` argv; the command items are not concatenated into a single shell-text.
fn runtime_arguments(target: &ContainerSessionTarget) -> Vec<OsString> {
    let mut arguments = vec![
        OsString::from("exec"),
        OsString::from("--interactive"),
        OsString::from("--tty"),
        OsString::from(&target.container_id),
    ];
    arguments.extend(target.command.iter().cloned());
    arguments
}

/// If the cleanup fails for the first time, the lease owner should be retained, to avoid discarding the active SSH peer just because it’s part of the error chain.
///
/// @author kongweiguang
async fn close_failed_lease(
    lease: RemoteConnectionLease,
    error: AppError,
) -> SessionTransportOpenError {
    match lease
        .close_until(
            tokio::time::Instant::now() + LEASE_CLEANUP_TIMEOUT,
            "容器终端创建失败",
        )
        .await
    {
        Ok(()) => SessionTransportOpenError::new(error),
        Err(cleanup) => SessionTransportOpenError::with_cleanup(
            error.with_source(cleanup),
            Arc::new(ContainerLeaseCleanupOwner { lease }),
        ),
    }
}
