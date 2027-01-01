//! It utilizes asynchronous I/O capabilities provided by local PTYs, SSH channels, or container exec commands.
//!
//! @author kongweiguang

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use kerminal_domain::connections::RemoteShellDialect;
use kerminal_domain::sessions::{SessionExitStatus, TerminalSize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{AppError, AppResult};
use kerminal_domain::sessions::SessionTarget;

/// When the session transport cannot be delivered, the resource owner still needs to be reclaimed by the SessionManager.
///
/// @author kongweiguang
#[async_trait]
pub trait SessionOpenCleanupOwner: Send + Sync {
    /// Close the resources obtained from this open within the shared absolute deadline. If the timeout occurs, it is necessary to continue holding the handle for subsequent retries.
    ///
    /// The owner only closes the resource, without providing a session exit status. Repeated calls must be handled securely, and the shared connections of the provider should not be closed.
    ///
    /// @author kongweiguang
    async fn close_until(&self, deadline: Instant) -> AppResult<()>;
}

/// The SessionTransportFactory returns the main error and allows for retrial of the cleanup process when the resource reclaiming fails.
///
/// If “cleanup” is set to None, it means that no resources need to be retained, or the provider has
/// already completed its cleanup tasks. If it is set to Some, it indicates that the manager must
/// take over as the owner until `close_until` is successful. Only then can the session slot be
/// released.
///
/// @author kongweiguang
#[must_use = "open cleanup owners must be retained by SessionManager"]
pub struct SessionTransportOpenError {
    error: AppError,
    cleanup: Option<Arc<dyn SessionOpenCleanupOwner>>,
}

impl SessionTransportOpenError {
    /// Failed to construct resources that need to be reclaimed. For example, target verification failed or the provider has completed the rollback process.
    ///
    /// @author kongweiguang
    pub fn new(error: AppError) -> Self {
        Self {
            error,
            cleanup: None,
        }
    }

    /// Return the primary error and assign it to a unique cleanup owner, to prevent losing the handle after hiding active resources in the error source.
    ///
    /// @author kongweiguang
    pub fn with_cleanup(error: AppError, cleanup: Arc<dyn SessionOpenCleanupOwner>) -> Self {
        Self {
            error,
            cleanup: Some(cleanup),
        }
    }

    /// Hand over the primary error and the optional owner to SessionManager. They will be registered and reattempted for reclaiming through the same session ID.
    ///
    /// @author kongweiguang
    pub fn into_parts(self) -> (AppError, Option<Arc<dyn SessionOpenCleanupOwner>>) {
        (self.error, self.cleanup)
    }
}

impl From<AppError> for SessionTransportOpenError {
    /// Those who have not obtained the necessary resources can still use `?` to exit the system. At the same time, the error category remains unchanged.
    ///
    /// @author kongweiguang
    fn from(error: AppError) -> Self {
        Self::new(error)
    }
}

impl std::fmt::Debug for SessionTransportOpenError {
    /// Record whether the stable master error exists and whether the owner is present. Do not format the internal handle or connection data of the owner.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionTransportOpenError")
            .field("error", &self.error)
            .field("has_cleanup_owner", &self.cleanup.is_some())
            .finish()
    }
}

impl std::fmt::Display for SessionTransportOpenError {
    /// It is recommended to keep the stable and public documentation related to the primary AppError, without revealing the underlying endpoint or resource owner to the caller.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.error, formatter)
    }
}

impl std::error::Error for SessionTransportOpenError {
    /// The primary cause of the error remains intact. The cleanup task is explicitly handed over to the manager by `into_parts`; no errors are hidden within the error chain.
    ///
    /// @author kongweiguang
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// The lifecycle management of both “owned streams” and “transports” that have been split apart.
///
/// @author kongweiguang
/// The ownership of the reader/writer is now managed by SessionService, thereby eliminating the need for separate maintenance of read/write operations by SSH, UI, or MCP.
pub struct SessionTransport {
    pub reader: Pin<Box<dyn AsyncRead + Send + 'static>>,
    pub writer: Pin<Box<dyn AsyncWrite + Send + 'static>>,
    pub control: Arc<dyn SessionTransportControl>,
    /// The provider has identified a shell dialect that meets the requirements of explicit targets or verified connection configurations. In cases where such dialects are unknown, the execution of related commands is not allowed.
    pub shell_dialect: RemoteShellDialect,
    /// PTY adapter: The local child PID that can be observed. For remote channels or providers whose process IDs are not exposed, leave the field empty.
    pub process_id: Option<u32>,
    /// The provider has confirmed that the hook is ready to be invoked, and has been injected into the system. However, this does not mean that the PTY has been successfully delivered, and the initial prompt markers have been generated.
    pub shell_integration_enabled: bool,
    /// It is a nonce associated with this bootstrap process. Messages that aren’t pre-bound to this nonce cannot provide proof of capability.
    pub shell_editing_nonce: Option<String>,
}

impl SessionTransport {
    /// Assemble the transport from the split asynchronous streams, and establish unified ownership along with proper closures for the entry points.
    ///
    /// @author kongweiguang
    pub fn new<R, W, C>(reader: R, writer: W, control: C) -> Self
    where
        R: AsyncRead + Send + 'static,
        W: AsyncWrite + Send + 'static,
        C: SessionTransportControl + 'static,
    {
        Self {
            reader: Box::pin(reader),
            writer: Box::pin(writer),
            control: Arc::new(control),
            shell_dialect: RemoteShellDialect::Unknown,
            process_id: None,
            shell_integration_enabled: false,
            shell_editing_nonce: None,
        }
    }

    /// Mark the shell syntax that has been confirmed by the provider, to prevent the workflow caller from using the default remote shell.
    ///
    /// @author kongweiguang
    pub fn with_shell_dialect(mut self, shell_dialect: RemoteShellDialect) -> Self {
        self.shell_dialect = shell_dialect;
        self
    }

    /// The local process ID actually obtained by the additional provider. This prevents the application layer from attempting to guess the PID based on shell commands.
    ///
    /// @author kongweiguang
    pub fn with_process_id(mut self, process_id: Option<u32>) -> Self {
        self.process_id = process_id;
        self
    }

    /// Recorded that the provider has completed the shell hook initialization process. This allows for clear distinction between cases where the feature is not enabled and those where it has not been observed yet.
    ///
    /// @author kongweiguang
    pub fn with_shell_integration_enabled(mut self, enabled: bool) -> Self {
        self.shell_integration_enabled = enabled;
        self
    }

    /// Retain the nonce generated during startup, so that the reader can reject old connections or private messages from unrelated shells.
    ///
    /// @author kongweiguang
    pub fn with_shell_editing_nonce(mut self, nonce: Option<String>) -> Self {
        self.shell_editing_nonce = nonce;
        self
    }
}

/// The transport mechanism allows for the resizing of local terminals. The application port does not rely on any specific implementation details related to the terminal itself.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TerminalResizeCapability {
    /// SSH, Unix PTY, and transports that do not declare their capabilities follow Alacritty's default policies.
    #[default]
    Generic,
    /// The transport system has confirmed that it uses Viewport-Growth semantic technology for local Windows environments.
    WindowsConPty,
}

/// The ability to resize PTY/channels, handle exit situations, and close them properly.
///
/// @author kongweiguang
#[async_trait]
pub trait SessionTransportControl: Send + Sync {
    /// When the resource is officially released, it is bound to the application session identity. By default, no action is taken. The serial port is used to establish a precise debugging route.
    ///
    /// @author kongweiguang
    fn bind_session(
        &self,
        _session_id: &kerminal_domain::identity::SessionId,
        _session_generation: u64,
    ) {
    }

    /// Returns the resize capability verified by the actual PTY backend. By default, the “generic” protection is applied to all existing adapters.
    ///
    /// @author kongweiguang
    fn terminal_resize_capability(&self) -> TerminalResizeCapability {
        TerminalResizeCapability::Generic
    }

    /// Update the window size of the actual transport interface, ensuring that the TUI receives dimensions that are consistent with those of the grid.
    async fn resize(&self, size: TerminalSize) -> AppResult<()>;

    /// Independently observe the exit of the local child process. Do not wait for PTY to output EOF or for the I/O worker to reclaim resources.
    ///
    /// `Some` only confirms the status of native children; the caller still needs to drain the
    /// output and complete resource reclaiming through `wait_exit`. By default, `None` indicates
    /// that this protocol does not have an independent child exit signal. Therefore, the reader EOF
    /// should continue to be used as a criterion, to avoid misinterpretation of the remote
    /// channel’s closing semantics as being equivalent to the local process’ semantics.
    ///
    /// @author kongweiguang
    async fn observe_child_exit(&self) -> AppResult<Option<SessionExitStatus>> {
        Ok(None)
    }

    /// After the Native Child exits, only the PTY master/HPCON is released; the output reader drain remains intact.
    ///
    /// This path cannot be reused for `close_until`. If the user actively closes it, the process
    /// tree will be terminated, and the queue of pending tasks will be discarded. In such cases,
    /// it’s necessary to retain the output of confirmed child processes. By default, such requests
    /// are explicitly rejected, to avoid situations where necessary PTY lifecycle operations are
    /// overlooked, despite the child processes being actively monitored.
    ///
    /// @author kongweiguang
    async fn release_after_child_exit_until(&self, _deadline: Instant) -> AppResult<()> {
        Err(AppError::unsupported(
            "终端 transport 不支持 native child 退出后的 PTY 释放",
        ))
    }

    /// Close the current PTY/channel according to the absolute deadline set by the caller. The adapter is responsible for maintaining ownership of any cleanup actions that occur after the timeout.
    ///
    /// @author kongweiguang
    async fn close_until(&self, deadline: Instant) -> AppResult<()>;

    /// A limited default budget is provided for disabling regular single sessions; global shutdowns should directly pass along their unified deadline.
    ///
    /// @author kongweiguang
    async fn close(&self) -> AppResult<()> {
        self.close_until(Instant::now() + Duration::from_secs(5))
            .await
    }

    /// Wait for the child/channel to exit completely, so that the SessionInfo and closing process can confirm the reclaim.
    async fn wait_exit(&self) -> AppResult<SessionExitStatus>;
}

/// Create an application port for a owned terminal channel based on the explicit target.
///
/// @author kongweiguang
/// The multi-protocol provider is located within the desktop composition root directory. This port allows the UI, MCP, and Agent to share the same creation path.
#[async_trait]
pub trait SessionTransportFactory: Send + Sync {
    /// Establish the target transport; cancel only the newly opened channels, and do not close the shared connections of the provider.
    ///
    /// SessionManager will retain this “future” until it returns a result. It cannot be dropped due
    /// to the caller’s cancellation. The Provider must reclaim any undelivered PTY/channels before
    /// returning an error. After a successful return, the ownership of the transport is transferred
    /// to the manager. Even if the creation request is canceled, the manager will still close any
    /// late-successful results.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        target: &SessionTarget,
        size: TerminalSize,
        cancel: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError>;
}

/// Raised general transport errors as errors that are easily understandable across all application boundaries.
///
/// @author kongweiguang
pub fn io_transport_error(error: io::Error) -> crate::AppError {
    crate::AppError::infrastructure_with_source("终端 I/O 操作失败", error)
}
