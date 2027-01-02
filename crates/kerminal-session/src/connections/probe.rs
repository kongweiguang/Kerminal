//! The protocol adapter for host connection testing has not been saved; only existing SSH, terminal session, and RDP client detections are reused.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use async_trait::async_trait;
#[cfg(any(target_os = "windows", target_os = "linux"))]
use kerminal_core::connections::probe::RdpClientKind;
use kerminal_core::model::{
    connections::{HostConnectionProfile, HostEndpoint, RemoteProtocol},
    files::RemotePath,
    sessions::{SessionTarget, TelnetSessionTarget, TerminalSize},
};
use kerminal_core::{
    AppError, AppResult,
    connections::management::RdpClientMode,
    connections::probe::{
        ConnectionProbeBackend, ConnectionProbeOutcome, ConnectionProbeTarget, ProbeCredential,
        ProbeCredentialMaterial, ProbeVerificationLevel, RdpConnectivityProbe,
        RdpLocalAvailability, RdpTcpFailure, RdpTcpReachability, SftpProbeStatus,
    },
    connections::{
        ChannelLane, ConnectionIntent, CredentialResolver, HostConnectionRepository,
        KnownHostsRepository, OpenSftpRequest, RemoteConnectionLease, RemoteConnectionService,
        ResolvedCredential,
    },
    sessions::{
        DEFAULT_SESSION_CLOSE_BUDGET, SessionOpenCleanupOwner, SessionTransportControl,
        SessionTransportFactory, SessionTransportOpenError,
    },
};
use russh_sftp::{
    client::{SftpSession, error::Error as SftpError},
    protocol::StatusCode,
};
use tokio::{
    net::TcpStream,
    sync::{Mutex, oneshot},
    time::timeout_at,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use zeroize::Zeroizing;

use super::{RusshRemoteConnectionDependencies, RusshRemoteConnectionService};
use kerminal_storage::os_env::rdp_client::{self, RdpProbeAvailability};

/// Save the adapters required during detection and the owner responsible for failure cleanup. Do not register application terminal sessions.
#[derive(Clone)]
pub struct SystemConnectionProbe {
    credentials: Arc<dyn CredentialResolver>,
    known_hosts: Arc<dyn KnownHostsRepository>,
    transports: Arc<dyn SessionTransportFactory>,
    workers: Arc<ProbeWorkerSupervisor>,
    pending_cleanup: Arc<ProbeCleanupRegistry>,
}

/// Workers are registered within the same intake lock, ensuring that there are no late tasks after the shutdown process is completed.
#[derive(Clone)]
struct ProbeWorkerSupervisor {
    state: Arc<StdMutex<ProbeWorkerState>>,
    tasks: TaskTracker,
}

/// The cancel token used by probe serves only for task coordination and does not handle connection or persistent resource registration.
#[derive(Default)]
struct ProbeWorkerState {
    accepting: bool,
    next_id: u64,
    active: BTreeMap<u64, CancellationToken>,
}

/// There is a strict deadline for completing the detection process and clearing up any unused resources.
#[derive(Clone, Copy)]
struct ProbeDeadlines {
    operation: tokio::time::Instant,
    cleanup: tokio::time::Instant,
}

impl ProbeDeadlines {
    /// Starting from a fixed total detection time and a limited cleanup window, the timer will not be reset in subsequent stages.
    ///
    /// @author kongweiguang
    fn from_timeout(timeout: Duration) -> Self {
        let operation = tokio::time::Instant::now() + timeout;
        Self {
            operation,
            cleanup: operation + DEFAULT_SESSION_CLOSE_BUDGET,
        }
    }
}

impl ProbeWorkerSupervisor {
    /// Create a set of supervised tasks that run only within the shared Tokio runtime environment on the desktop.
    ///
    /// @author kongweiguang
    fn new() -> Self {
        Self {
            state: Arc::new(StdMutex::new(ProbeWorkerState {
                accepting: true,
                ..ProbeWorkerState::default()
            })),
            tasks: TaskTracker::new(),
        }
    }

    /// Check the shutdown status, cancel the registration source, and immediately put the future into the tracker to avoid race conditions during spawn/shutdown.
    ///
    /// @author kongweiguang
    fn spawn<T, F>(
        &self,
        cancellation: CancellationToken,
        future: F,
    ) -> AppResult<oneshot::Receiver<AppResult<T>>>
    where
        T: Send + 'static,
        F: std::future::Future<Output = AppResult<T>> + Send + 'static,
    {
        let (sender, receiver) = oneshot::channel();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.accepting {
            return Err(AppError::cancelled("应用正在关闭，拒绝新的连接测试"));
        }
        let worker_id = state.next_id;
        state.next_id = state
            .next_id
            .checked_add(1)
            .ok_or_else(|| AppError::infrastructure("连接测试 worker 标识耗尽"))?;
        state.active.insert(worker_id, cancellation);

        let supervisor = self.clone();
        self.tasks.spawn(async move {
            let _completion = ProbeWorkerCompletion {
                supervisor,
                worker_id,
            };
            let result = future.await;
            let _ = sender.send(result);
        });
        Ok(receiver)
    }

    /// Close the intake and cancel all active workers within the snapshot; continue to call the function to wait for tasks that timed out previously.
    ///
    /// @author kongweiguang
    fn begin_shutdown(&self) {
        let cancellations = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.accepting = false;
            state.active.values().cloned().collect::<Vec<_>>()
        };
        self.tasks.close();
        for cancellation in cancellations {
            cancellation.cancel();
        }
    }

    /// Keep TaskTracker as the only join owner. Timeout will only end this waiting process without losing the worker future.
    ///
    /// @author kongweiguang
    async fn wait_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        timeout_at(deadline, self.tasks.wait())
            .await
            .map_err(|_| AppError::timeout("连接测试 worker 收尾"))
    }

    /// After the worker sends the result, its cancel source is removed; TaskTracker continues to ensure that the task completely exits.
    ///
    /// @author kongweiguang
    fn finish(&self, worker_id: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active.remove(&worker_id);
    }
}

/// Whether it is during a worker future panic or a normal return, the active cancel tokens will be released. The TaskTracker will retain the join lifecycle for itself.
struct ProbeWorkerCompletion {
    supervisor: ProbeWorkerSupervisor,
    worker_id: u64,
}

impl Drop for ProbeWorkerCompletion {
    /// Use a drop guard to prevent panic paths from leaving the token in the active table.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        self.supervisor.finish(self.worker_id);
    }
}

/// Only the resources that were not closed during the last cleanup process will be retained. These resources can be cleaned up at a unified deadline when the application exits.
#[derive(Default)]
struct ProbeCleanupRegistry {
    owners: Mutex<Vec<PendingProbeCleanup>>,
}

/// The detector can attempt to close the resources owned by the resource owner again. Once successful, the resource will be removed from the collection.
enum PendingProbeCleanup {
    Open(Arc<dyn SessionOpenCleanupOwner>),
    Transport(Arc<dyn SessionTransportControl>),
    Ssh(Arc<RusshRemoteConnectionService>),
}

impl PendingProbeCleanup {
    /// Use the same absolute deadline to close the resources again, without resetting the budget among the owners.
    async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        match self {
            Self::Open(owner) => owner.close_until(deadline).await,
            Self::Transport(control) => control.close_until(deadline).await,
            Self::Ssh(service) => service.shutdown_until(deadline).await,
        }
    }
}

impl ProbeCleanupRegistry {
    /// Retain the owner who still holds the underlying handle, to avoid losing the manager of tasks/controls after a timeout error occurs.
    ///
    /// @author kongweiguang
    async fn retain(&self, owner: PendingProbeCleanup) {
        self.owners.lock().await.push(owner);
    }

    /// When the application exits, it will attempt to reallocate the probe resources that have not been released yet. Any failed attempts will be retained for use in the next shutdown process.
    ///
    /// @author kongweiguang
    async fn shutdown_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        let owners = {
            let mut owners = self.owners.lock().await;
            std::mem::take(&mut *owners)
        };
        let mut remaining = Vec::new();
        let mut errors: Option<AppError> = None;
        let mut owners = owners.into_iter();

        while let Some(owner) = owners.next() {
            if tokio::time::Instant::now() >= deadline {
                errors = append_cleanup_error(errors, AppError::timeout("连接测试资源清理"));
                remaining.push(owner);
                remaining.extend(owners);
                break;
            }
            if let Err(error) = owner.close_until(deadline).await {
                errors = append_cleanup_error(errors, error);
                remaining.push(owner);
            }
        }

        let mut shared = self.owners.lock().await;
        remaining.append(&mut *shared);
        *shared = remaining;
        if !shared.is_empty() {
            errors = append_cleanup_error(
                errors,
                AppError::conflict("关闭连接测试期间仍有资源等待清理"),
            );
        }
        errors.map_or(Ok(()), Err)
    }
}

impl SystemConnectionProbe {
    /// Reuse the composition root for external credential parsing, known_hosts records, and
    /// transport factories, to avoid creating application sessions. The active worker is separate
    /// from the legacy cleanup owner; callers can individually close and clear this adapter.
    ///
    /// @author kongweiguang
    pub fn new(
        credentials: Arc<dyn CredentialResolver>,
        known_hosts: Arc<dyn KnownHostsRepository>,
        transports: Arc<dyn SessionTransportFactory>,
    ) -> Self {
        Self {
            credentials,
            known_hosts,
            transports,
            workers: Arc::new(ProbeWorkerSupervisor::new()),
            pending_cleanup: Arc::new(ProbeCleanupRegistry::default()),
        }
    }

    /// When the application exits, use the shared absolute deadline to clean up any remaining
    /// owners that were detected during the timeout. First, close and wait for the workers, then
    /// clean up the resources they may have just registered, to avoid delays in releasing ownership
    /// after shutdown.
    ///
    /// @author kongweiguang
    pub async fn shutdown_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.workers.begin_shutdown();
        self.workers.wait_until(deadline).await?;
        self.pending_cleanup.shutdown_until(deadline).await
    }

    /// Select a unique adapter according to the target protocol; RDP determines the local
    /// capabilities based on the mode and independently checks TCP, without reading passwords. A
    /// fixed total probing time limit and subsequent cleanup limits are set for each request.
    /// Canceling only interrupts I/O without losing ownership of the worker.
    ///
    /// @author kongweiguang
    async fn probe_inner(
        &self,
        target: ConnectionProbeTarget,
        caller_cancellation: CancellationToken,
        deadlines: ProbeDeadlines,
    ) -> AppResult<ConnectionProbeOutcome> {
        if caller_cancellation.is_cancelled() {
            return Err(AppError::cancelled("连接测试已取消"));
        }
        let operation_cancellation = caller_cancellation.child_token();
        let operation_token = operation_cancellation.clone();
        let operation = async move {
            match target.profile.protocol {
                RemoteProtocol::Ssh | RemoteProtocol::Sftp => {
                    self.probe_ssh(target, operation_token.clone(), deadlines)
                        .await
                }
                RemoteProtocol::Telnet | RemoteProtocol::Serial => {
                    self.probe_terminal_transport(target, operation_token.clone(), deadlines)
                        .await
                }
                RemoteProtocol::Rdp => {
                    probe_rdp_connectivity(
                        &target.profile.endpoint,
                        target.rdp_client_mode,
                        &operation_token,
                        deadlines.operation,
                    )
                    .await
                }
            }
        };
        tokio::pin!(operation);
        let result = tokio::select! {
            biased;
            _ = caller_cancellation.cancelled() => {
                operation_cancellation.cancel();
                operation.as_mut().await
            }
            _ = tokio::time::sleep_until(deadlines.operation) => {
                operation_cancellation.cancel();
                operation.as_mut().await
            }
            result = operation.as_mut() => result,
        };

        if caller_cancellation.is_cancelled() {
            Err(AppError::cancelled("连接测试已取消"))
        } else if operation_cancellation.is_cancelled()
            || tokio::time::Instant::now() >= deadlines.operation
        {
            Err(AppError::timeout("连接测试"))
        } else {
            result
        }
    }

    /// The connection test uses the official known_hosts file to perform the handshake process.
    /// Unknown hosts are automatically allowed through the default trust policy, and any attempts
    /// to connect to such hosts are recorded. There is no need for read-only fingerprint checks or
    /// one-time PIN verification procedures. This avoids having two different sets of rules applied
    /// during the pre-connection check and during the actual connection.
    ///
    /// @author kongweiguang
    async fn probe_ssh(
        &self,
        mut target: ConnectionProbeTarget,
        cancellation: CancellationToken,
        deadlines: ProbeDeadlines,
    ) -> AppResult<ConnectionProbeOutcome> {
        let credentials: Arc<dyn CredentialResolver> = Arc::new(ProbeCredentialResolver {
            saved: Arc::clone(&self.credentials),
            transient: std::mem::take(&mut target.transient_credentials),
        });
        let hosts: Arc<dyn HostConnectionRepository> = Arc::new(ProbeHostRepository {
            profile: target.profile.clone(),
        });
        let service = create_ssh_service(hosts, credentials, Arc::clone(&self.known_hosts));
        let result = connect_and_check_sftp(
            service.as_ref(),
            &target.profile,
            target.sftp_remote_start_directory.as_ref(),
            target.check_optional_sftp,
            &cancellation,
            deadlines,
        )
        .await;
        let shutdown = self.close_ssh_service(&service, deadlines.cleanup).await;
        combine_cleanup(result, shutdown)
    }

    /// Directly reuse the factory injected by the composition, open the temporary transport and
    /// close it before returning. No SessionInfo is created. Temporary opens are not registered as
    /// sessions; errors in transport or opening can only be handled according to a unified cleanup
    /// budget.
    ///
    /// @author kongweiguang
    async fn probe_terminal_transport(
        &self,
        target: ConnectionProbeTarget,
        cancellation: CancellationToken,
        deadlines: ProbeDeadlines,
    ) -> AppResult<ConnectionProbeOutcome> {
        let (session_target, level) = match target.profile.protocol {
            RemoteProtocol::Telnet => (
                SessionTarget::Telnet(TelnetSessionTarget {
                    host: target.profile.endpoint.host,
                    port: target.profile.endpoint.port,
                }),
                ProbeVerificationLevel::TelnetTransportConnected,
            ),
            RemoteProtocol::Serial => (
                SessionTarget::Serial(
                    target
                        .serial
                        .ok_or_else(|| AppError::invalid("串口连接参数不完整"))?,
                ),
                ProbeVerificationLevel::SerialDeviceOpened,
            ),
            _ => return Err(AppError::invalid("终端传输探测协议不匹配")),
        };
        let size = TerminalSize::new(80, 24, 0, 0)
            .map_err(|_| AppError::invalid("连接测试终端尺寸无效"))?;
        ensure_probe_active(&cancellation, deadlines.operation)?;
        let transport = match self
            .transports
            .open(&session_target, size, cancellation.clone())
            .await
        {
            Ok(transport) => transport,
            Err(error) => return self.finish_open_error(error, deadlines.cleanup).await,
        };

        let outcome =
            if cancellation.is_cancelled() || tokio::time::Instant::now() >= deadlines.operation {
                Err(AppError::cancelled("连接测试已取消"))
            } else {
                Ok(ConnectionProbeOutcome::Verified(level))
            };
        let control = Arc::clone(&transport.control);
        let cleanup = self.close_transport(control, deadlines.cleanup).await;
        drop(transport);
        combine_cleanup(outcome, cleanup)
    }

    /// After the timeout, the unique owner associated with the open error will be retained until
    /// the application shuts down, in accordance with the factory's cleaning contract. If the
    /// factory fails and carries the resource owner, the application will be closed or handed over
    /// to the cleanup process within this window.
    ///
    /// @author kongweiguang
    async fn finish_open_error(
        &self,
        error: SessionTransportOpenError,
        deadline: tokio::time::Instant,
    ) -> AppResult<ConnectionProbeOutcome> {
        let (operation_error, cleanup_owner) = error.into_parts();
        let cleanup = match cleanup_owner {
            Some(owner) => {
                let result = owner.close_until(deadline).await;
                if result.is_err() {
                    self.pending_cleanup
                        .retain(PendingProbeCleanup::Open(owner))
                        .await;
                }
                result
            }
            None => Ok(()),
        };
        combine_cleanup(Err(operation_error), cleanup)
    }

    /// Successfully shut down the transport within the specified cleanup deadline; if unsuccessful,
    /// retain control for further handling by the application during shutdown. The failed control
    /// must continue to exist, to prevent the JoinHandle it contains from being lost along with the
    /// local transport.
    ///
    /// @author kongweiguang
    async fn close_transport(
        &self,
        control: Arc<dyn SessionTransportControl>,
        deadline: tokio::time::Instant,
    ) -> AppResult<()> {
        let result = control.close_until(deadline).await;
        if result.is_err() {
            self.pending_cleanup
                .retain(PendingProbeCleanup::Transport(control))
                .await;
        }
        result
    }

    /// When the SSH service fails to shut down, its pending cleanup tasks will be retained, so that
    /// subsequent shutdowns can continue to run. The pending peer cleanup tasks related to the
    /// russh service will also be preserved, allowing the system to retry these tasks during
    /// shutdown.
    ///
    /// @author kongweiguang
    async fn close_ssh_service(
        &self,
        service: &Arc<RusshRemoteConnectionService>,
        deadline: tokio::time::Instant,
    ) -> AppResult<()> {
        let result = service.shutdown_until(deadline).await;
        if result.is_err() {
            self.pending_cleanup
                .retain(PendingProbeCleanup::Ssh(Arc::clone(service)))
                .await;
        }
        result
    }
}

#[async_trait]
impl ConnectionProbeBackend for SystemConnectionProbe {
    /// Place the worker in the existing Tokio runtime, so that when the caller cancels or
    /// terminates the future, the cleanup process can still proceed. It is constrained by both the
    /// supervisor’s intake gate and TaskTracker, ensuring that the application’s shutdown can be
    /// canceled and resumed.
    ///
    /// @author kongweiguang
    async fn probe(
        &self,
        target: ConnectionProbeTarget,
        cancellation: CancellationToken,
    ) -> AppResult<ConnectionProbeOutcome> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("连接测试已取消"));
        }
        let deadlines = ProbeDeadlines::from_timeout(target.timeout);
        let worker_cancellation = cancellation.child_token();
        let mut cancellation_guard = CancelWorkerOnDrop {
            token: worker_cancellation.clone(),
            completed: false,
        };
        let worker = self.clone();
        let worker_token = worker_cancellation.clone();
        let result_receiver = self.workers.spawn(worker_cancellation, async move {
            worker.probe_inner(target, worker_token, deadlines).await
        })?;
        let result = result_receiver
            .await
            .map_err(|_| AppError::infrastructure("连接测试 worker 意外终止"))?;
        cancellation_guard.completed = true;
        result
    }
}

/// Notify the workers who have left the call stack to cancel their tasks when the UI future is destroyed, and let the workers handle the cleanup of resources themselves.
struct CancelWorkerOnDrop {
    token: CancellationToken,
    completed: bool,
}

impl Drop for CancelWorkerOnDrop {
    /// The worker will only be canceled when the caller leaves early. After the normal completion, the returned results will not be interrupted.
    fn drop(&mut self) {
        if !self.completed {
            self.token.cancel();
        }
    }
}

/// Expose the host’s draft copy to existing SSH connection services, without accessing the disk or host directory.
struct ProbeHostRepository {
    profile: HostConnectionProfile,
}

#[async_trait]
impl HostConnectionRepository for ProbeHostRepository {
    /// Only returns the single profile obtained from this detection, to avoid temporary HostIds pointing to other already saved hosts.
    async fn load(
        &self,
        host_id: &kerminal_core::model::identity::HostId,
    ) -> AppResult<HostConnectionProfile> {
        if host_id == &self.profile.host_id {
            Ok(self.profile.clone())
        } else {
            Err(AppError::not_found("临时连接目标不存在"))
        }
    }
}

/// Priority will be given to parsing the inputted “zeroed materials”. All other opaque references will still be handled by the official vault resolver.
struct ProbeCredentialResolver {
    saved: Arc<dyn CredentialResolver>,
    transient: Vec<ProbeCredential>,
}

#[async_trait]
impl CredentialResolver for ProbeCredentialResolver {
    /// Only those items that match the random references in the input will be selected. Those that do not match will not be guessed, and instead, they will be sent back to the original vault parser for processing.
    async fn resolve(
        &self,
        reference: &kerminal_core::model::connections::CredentialRef,
        cancel: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        if let Some(credential) = self
            .transient
            .iter()
            .find(|credential| credential.reference == *reference)
        {
            return Ok(match &credential.material {
                ProbeCredentialMaterial::Password(secret) => {
                    ResolvedCredential::Password(Zeroizing::new(secret.as_str().to_owned()))
                }
                ProbeCredentialMaterial::PrivateKey(secret) => {
                    ResolvedCredential::PrivateKey(Zeroizing::new(secret.to_vec()))
                }
                ProbeCredentialMaterial::KeyPassphrase(secret) => {
                    ResolvedCredential::KeyPassphrase(Zeroizing::new(secret.as_str().to_owned()))
                }
            });
        }
        self.saved.resolve(reference, cancel).await
    }
}

/// This configuration only involves creating a Russh service that has access to the SSH port used by this profile and the application.
fn create_ssh_service(
    hosts: Arc<dyn HostConnectionRepository>,
    credentials: Arc<dyn CredentialResolver>,
    known_hosts: Arc<dyn KnownHostsRepository>,
) -> Arc<RusshRemoteConnectionService> {
    Arc::new(RusshRemoteConnectionService::new(
        RusshRemoteConnectionDependencies {
            hosts,
            credentials,
            known_hosts,
        },
    ))
}

/// Establish an SSH authentication connection; for SFTP-only targets, only the starting directory
/// of the configuration is listed, and the cancellation and cleanup processes are performed step by
/// step. This function automatically closes the SFTP session and the connection lease, preventing
/// any resources from being discarded if they are still held by other processes.
///
/// @author kongweiguang
async fn connect_and_check_sftp(
    service: &dyn RemoteConnectionService,
    profile: &HostConnectionProfile,
    remote_start_directory: Option<&RemotePath>,
    check_optional_sftp: bool,
    cancellation: &CancellationToken,
    deadlines: ProbeDeadlines,
) -> AppResult<ConnectionProbeOutcome> {
    ensure_probe_active(cancellation, deadlines.operation)?;
    let lease = await_probe_operation(
        service.connect(
            profile.host_id.clone(),
            ConnectionIntent::Sftp,
            cancellation.clone(),
        ),
        cancellation,
        deadlines.operation,
        "SSH/SFTP 认证",
    )
    .await?;
    if profile.protocol != RemoteProtocol::Sftp {
        let result = if check_optional_sftp {
            let attempt =
                probe_sftp_directory(&lease, remote_start_directory, cancellation, deadlines).await;
            let outcome = match attempt.result {
                Ok(()) => Ok(ConnectionProbeOutcome::SshAuthenticated {
                    sftp: SftpProbeStatus::Available,
                }),
                Err(error) if error.public_code() == kerminal_core::PublicErrorCode::Cancelled => {
                    Err(error)
                }
                Err(error) => Ok(ConnectionProbeOutcome::SshAuthenticated {
                    sftp: SftpProbeStatus::Failed {
                        code: error.public_code(),
                        message: error.public_message(),
                    },
                }),
            };
            combine_cleanup(outcome, attempt.cleanup)
        } else {
            Ok(ConnectionProbeOutcome::Verified(
                ProbeVerificationLevel::SshAuthenticated,
            ))
        };
        let cleanup = lease
            .close_until(deadlines.cleanup, "connection probe complete")
            .await;
        return combine_cleanup(result, cleanup);
    }

    let attempt =
        probe_sftp_directory(&lease, remote_start_directory, cancellation, deadlines).await;
    let result = combine_cleanup(
        attempt.result.map(|_| {
            ConnectionProbeOutcome::Verified(ProbeVerificationLevel::SftpDirectoryAccessible)
        }),
        attempt.cleanup,
    );
    let lease_cleanup = lease
        .close_until(deadlines.cleanup, "connection probe complete")
        .await;
    combine_cleanup(result, lease_cleanup)
}

/// Separate the results of SFTP subsystem checks from those related to session cleanup. This ensures that successful SSH authentication is retained as the primary result.
/// @author kongweiguang
async fn probe_sftp_directory(
    lease: &RemoteConnectionLease,
    remote_start_directory: Option<&RemotePath>,
    cancellation: &CancellationToken,
    deadlines: ProbeDeadlines,
) -> SftpProbeAttempt {
    let channel = match await_probe_operation(
        lease.open_sftp(
            OpenSftpRequest {
                lane: ChannelLane::Bulk,
            },
            cancellation.clone(),
        ),
        cancellation,
        deadlines.operation,
        "SFTP subsystem",
    )
    .await
    {
        Ok(channel) => channel,
        Err(error) => return SftpProbeAttempt::failed(error),
    };
    let session = match await_probe_operation(
        async {
            SftpSession::new(channel).await.map_err(|error| {
                AppError::infrastructure_with_source("SFTP subsystem 初始化失败", error)
            })
        },
        cancellation,
        deadlines.operation,
        "SFTP subsystem 初始化",
    )
    .await
    {
        Ok(session) => session,
        Err(error) => return SftpProbeAttempt::failed(error),
    };
    let directory =
        remote_start_directory.map_or_else(|| "/".to_owned(), |path| path.as_str().to_owned());
    let result = await_probe_operation(
        async {
            session
                .read_dir(directory)
                .await
                .map(|_| ())
                .map_err(map_sftp_probe_error)
        },
        cancellation,
        deadlines.operation,
        "SFTP 起始目录读取",
    )
    .await;
    let cleanup = close_probe_sftp_session(&session, deadlines.cleanup).await;
    SftpProbeAttempt { result, cleanup }
}

/// The one-time SFTP check separates operation failures from cleanup failures, preventing the error of resource reclaiming being disguised as a capability unavailability issue.
struct SftpProbeAttempt {
    result: AppResult<()>,
    cleanup: AppResult<()>,
}

impl SftpProbeAttempt {
    /// When a session has not been established yet, only error messages will be retained. The connection lease is still closed by the caller.
    /// @author kongweiguang
    fn failed(error: AppError) -> Self {
        Self {
            result: Err(error),
            cleanup: Ok(()),
        }
    }
}

/// End the SFTP session used for read-only detection within the unified resource reclaim period.
///
/// @author kongweiguang
async fn close_probe_sftp_session(
    session: &SftpSession,
    cleanup_deadline: tokio::time::Instant,
) -> AppResult<()> {
    match timeout_at(cleanup_deadline, session.close()).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(AppError::infrastructure_with_source(
            "SFTP 测试通道关闭失败",
            error,
        )),
        Err(_) => Err(AppError::timeout("SFTP 测试通道回收")),
    }
}

/// Map directory existence and permission-related errors to stable application errors. Remote paths will not be displayed in the public documentation.
///
/// @author kongweiguang
fn map_sftp_probe_error(error: SftpError) -> AppError {
    match &error {
        SftpError::Status(status) if status.status_code == StatusCode::NoSuchFile => {
            AppError::not_found("SFTP 起始目录不存在")
        }
        SftpError::Status(status) if status.status_code == StatusCode::PermissionDenied => {
            AppError::conflict("SFTP 起始目录不可访问")
        }
        _ => AppError::infrastructure_with_source("SFTP 起始目录读取失败", error),
    }
}

/// In the built-in mode, external client discovery is skipped. Both modes return actual TCP results, without performing any authentication processes.
///
/// @author kongweiguang
async fn probe_rdp_connectivity(
    endpoint: &HostEndpoint,
    client_mode: RdpClientMode,
    cancellation: &CancellationToken,
    operation_deadline: tokio::time::Instant,
) -> AppResult<ConnectionProbeOutcome> {
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("RDP 连接测试已取消"));
    }
    let local_availability = match client_mode {
        RdpClientMode::Embedded => RdpLocalAvailability::EmbeddedEngineReady,
        RdpClientMode::External => match rdp_client::probe_client_availability() {
            #[cfg(target_os = "windows")]
            Ok(RdpProbeAvailability::WindowsMstsc) => {
                RdpLocalAvailability::ClientAvailable(RdpClientKind::WindowsMstsc)
            }
            #[cfg(target_os = "linux")]
            Ok(RdpProbeAvailability::LinuxFreeRdp) => {
                RdpLocalAvailability::ClientAvailable(RdpClientKind::LinuxFreeRdp)
            }
            #[cfg(target_os = "macos")]
            Ok(RdpProbeAvailability::MacSystemLauncher) => {
                RdpLocalAvailability::SystemLauncherAvailable {
                    association_verified: false,
                }
            }
            #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
            Ok(never) => match never {},
            Err(_) => RdpLocalAvailability::Unavailable,
        },
    };
    let remote_tcp = probe_rdp_tcp(endpoint, cancellation, operation_deadline).await?;
    Ok(ConnectionProbeOutcome::RdpConnectivity(
        RdpConnectivityProbe {
            local_availability,
            remote_tcp,
            remote_port: endpoint.port,
        },
    ))
}

/// Use Tokio TCP to connect to the target port. After the connection is established, close the socket immediately, without sending any RDP data.
///
/// @author kongweiguang
async fn probe_rdp_tcp(
    endpoint: &HostEndpoint,
    cancellation: &CancellationToken,
    operation_deadline: tokio::time::Instant,
) -> AppResult<RdpTcpReachability> {
    probe_rdp_tcp_with(
        TcpStream::connect((endpoint.host.as_str(), endpoint.port)),
        cancellation,
        operation_deadline,
    )
    .await
}

/// Bind the connection to the same absolute deadline and cancel token, to ensure stable coverage of the boundary during loopback testing.
///
/// @author kongweiguang
async fn probe_rdp_tcp_with<F>(
    connect: F,
    cancellation: &CancellationToken,
    operation_deadline: tokio::time::Instant,
) -> AppResult<RdpTcpReachability>
where
    F: std::future::Future<Output = std::io::Result<TcpStream>>,
{
    await_probe_operation(
        async move {
            Ok(match connect.await {
                Ok(stream) => {
                    drop(stream);
                    RdpTcpReachability::Reachable
                }
                Err(error) => {
                    RdpTcpReachability::Unreachable(classify_rdp_tcp_failure(error.kind()))
                }
            })
        },
        cancellation,
        operation_deadline,
        "RDP TCP 连接测试",
    )
    .await
}

/// Socket errors are categorized into a stable category that does not include host names. This classification allows the UI to indicate reachability without revealing the actual input address.
///
/// @author kongweiguang
fn classify_rdp_tcp_failure(kind: std::io::ErrorKind) -> RdpTcpFailure {
    match kind {
        std::io::ErrorKind::ConnectionRefused => RdpTcpFailure::ConnectionRefused,
        std::io::ErrorKind::TimedOut => RdpTcpFailure::TimedOut,
        _ => RdpTcpFailure::NetworkError,
    }
}

/// It is recommended to standardize the cancellation or overall deadline as readable errors, so that routing does not continue to initiate new SSH peers.
///
/// @author kongweiguang
fn ensure_probe_active(
    cancellation: &CancellationToken,
    operation_deadline: tokio::time::Instant,
) -> AppResult<()> {
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("连接测试已取消"));
    }
    if tokio::time::Instant::now() >= operation_deadline {
        return Err(AppError::timeout("连接测试"));
    }
    Ok(())
}

/// For TCP phases that can be safely discarded, and for SSH phases where the cleanup owner is
/// involved, a unified cancellation mechanism should be applied, taking into account the absolute
/// deadline. For Telnet/Serial, `factory.open` must survive until it returns to the transport or
/// the cleanup owner; it cannot be discarded before the deadline.
///
/// @author kongweiguang
async fn await_probe_operation<T, F>(
    future: F,
    cancellation: &CancellationToken,
    deadline: tokio::time::Instant,
    operation_name: &'static str,
) -> AppResult<T>
where
    F: std::future::Future<Output = AppResult<T>>,
{
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(AppError::cancelled("连接测试已取消")),
        result = timeout_at(deadline, future) => {
            result.unwrap_or_else(|_| Err(AppError::timeout(operation_name)))
        }
    }
}

/// Additional cleanup errors are used to help diagnose the root cause of the problem. Only the first identified error will be retained as the primary error for resolution.
///
/// @author kongweiguang
fn append_cleanup_error(primary: Option<AppError>, next: AppError) -> Option<AppError> {
    Some(match primary {
        Some(primary) => primary.with_source(next),
        None => next,
    })
}

/// Keep the main cause of the failure, and simultaneously attach the resource release failure to the masking diagnostic chain for further analysis.
fn combine_cleanup<T>(operation: AppResult<T>, cleanup: AppResult<()>) -> AppResult<T> {
    match (operation, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup_error)) => Err(error.with_source(cleanup_error)),
    }
}

impl fmt::Debug for SystemConnectionProbe {
    /// Dependency objects are not used for diagnostic purposes. It’s important to avoid including storage or host-related information in connection detection logs.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SystemConnectionProbe([redacted dependencies])")
    }
}

#[cfg(test)]
#[path = "../../tests/support/connections_probe.rs"]
mod tests;
