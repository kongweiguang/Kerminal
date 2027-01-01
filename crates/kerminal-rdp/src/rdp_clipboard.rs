//! Asynchronous system clipboard interface, with formats that can be verified independently.
//!
//! @author kongweiguang

use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{RdpClipboardContent, RdpSystemClipboardPort},
};

pub use kerminal_platform::dropfiles;
pub mod image;
#[cfg(windows)]
mod windows;

/// The platform clipboard does not require any persistent threads; all operations are performed using the shared blocking pool during runtime.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemRdpClipboard;

#[async_trait]
impl RdpSystemClipboardPort for SystemRdpClipboard {
    /// Files take precedence over images and text. They are read without affecting the user’s clipboard contents.
    async fn read(&self) -> AppResult<Option<RdpClipboardContent>> {
        #[cfg(windows)]
        {
            tokio::task::spawn_blocking(windows::read)
                .await
                .map_err(join_error)?
        }
        #[cfg(not(windows))]
        {
            Ok(None)
        }
    }

    /// Text conversion and system calls can be blocked during execution. If an error occurs, a detailed error message will be retained.
    async fn write_text(&self, text: String) -> AppResult<()> {
        #[cfg(windows)]
        {
            tokio::task::spawn_blocking(move || windows::write_text(text))
                .await
                .map_err(join_error)?
        }
        #[cfg(not(windows))]
        {
            let _ = text;
            Err(unsupported())
        }
    }

    /// First, complete the preparations related to restricted decoding and both formats. Then, activate the system clipboard.
    async fn write_image_png(&self, png_bytes: Arc<[u8]>) -> AppResult<()> {
        #[cfg(windows)]
        {
            tokio::task::spawn_blocking(move || windows::write_image(&png_bytes))
                .await
                .map_err(join_error)?
        }
        #[cfg(not(windows))]
        {
            let _ = png_bytes;
            Err(unsupported())
        }
    }

    /// Utilize the existing CF_HDROP ownership transfer logic to prevent asynchronous calls from blocking the interface.
    async fn write_files(&self, paths: Vec<PathBuf>) -> AppResult<()> {
        #[cfg(windows)]
        {
            tokio::task::spawn_blocking(move || windows::write_files(paths))
                .await
                .map_err(join_error)?
        }
        #[cfg(not(windows))]
        {
            let _ = paths;
            Err(unsupported())
        }
    }
}

/// The blocked tasks that exit abnormally cannot be considered as successful system clipboard operations.
#[cfg(windows)]
fn join_error(error: tokio::task::JoinError) -> AppError {
    AppError::infrastructure_with_source("RDP 系统剪贴板任务失败", error)
}

/// Platforms for which the system adapter has not been provided yet have clearly indicated that they do not support this feature.
#[cfg(not(windows))]
fn unsupported() -> AppError {
    AppError::unsupported("当前平台暂不支持 RDP 系统剪贴板")
}
