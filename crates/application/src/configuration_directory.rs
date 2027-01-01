//! Use cases where users explicitly open the fixed configuration directory and ports.
//!
//! @author kongweiguang

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::{AppError, AppResult};

/// The directory identity is determined by the application enumeration process. Callers cannot provide any arbitrary paths to the platform adapter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigurationDirectoryKind {
    /// This application is used to read and repair the fixed root directory of the configuration.
    Root,
    /// The directory containing the command segments that users use for maintenance purposes.
    Snippets,
    /// Terminal recording and export will be saved in the “logs/sessions” directory.
    SessionLogs,
}

/// The operating system has accepted the request to open the directory. However, this does not indicate that the directory has actually been displayed by the file manager.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenConfigurationDirectoryResult {
    RequestAccepted { kind: ConfigurationDirectoryKind },
}

/// The platform side is only responsible for parsing fixed directories and requesting the operating system to open them. It does not handle paths or commands constructed by users.
#[async_trait]
pub trait ConfigurationDirectoryPort: Send + Sync + 'static {
    /// Respond to the cancel before the process starts; once the system receives the request, the caller can only report that the request has been submitted.
    async fn request_open(
        &self,
        kind: ConfigurationDirectoryKind,
        cancellation: CancellationToken,
    ) -> AppResult<()>;

    /// Locate the individual recording/export file within the fixed recording directory in the system file manager. Ensure that no invalid paths are selected.
    ///
    /// @author kongweiguang
    async fn request_reveal_session_log(
        &self,
        _file_name: String,
        _cancellation: CancellationToken,
    ) -> AppResult<()> {
        Err(AppError::unsupported("当前构建未启用定位录制文件能力"))
    }
}

/// Configure the directory to open use cases; the UI shares a fixed directory allowlist and result semantics with external entries.
#[derive(Clone)]
pub struct ConfigurationDirectoryService {
    port: Arc<dyn ConfigurationDirectoryPort>,
}

impl ConfigurationDirectoryService {
    /// Inject the unique platform port to prevent the panel from directly using local paths or launching external processes.
    pub fn new(port: Arc<dyn ConfigurationDirectoryPort>) -> Self {
        Self { port }
    }

    /// Request to open a dynamically configured directory. The response merely indicates that the request to start the operating system has been accepted.
    pub async fn open(
        &self,
        kind: ConfigurationDirectoryKind,
        cancellation: CancellationToken,
    ) -> AppResult<OpenConfigurationDirectoryResult> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("配置目录打开请求已取消"));
        }

        self.port.request_open(kind, cancellation).await?;
        Ok(OpenConfigurationDirectoryResult::RequestAccepted { kind })
    }

    /// Please locate a specific file within the fixed recording directory in the system file manager. Only single-file names are accepted.
    ///
    /// @author kongweiguang
    pub async fn reveal_session_log(
        &self,
        file_name: String,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("定位录制文件请求已取消"));
        }

        self.port
            .request_reveal_session_log(file_name, cancellation)
            .await
    }
}
