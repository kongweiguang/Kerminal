//! 异步系统剪贴板端口及可独立验证的格式转换。
//!
//! @author kongweiguang

use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{RdpClipboardContent, RdpSystemClipboardPort},
};

pub mod dropfiles;
pub mod image;
#[cfg(windows)]
mod windows;

/// 平台剪贴板无常驻线程；每次操作都在共享运行时的 blocking pool 完成。
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemRdpClipboard;

#[async_trait]
impl RdpSystemClipboardPort for SystemRdpClipboard {
    /// 文件优先于图片和文本，读取时不改变用户剪贴板。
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

    /// 文本转换与系统调用在阻塞线程执行，失败时保留明确错误。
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

    /// 先完成受限解码和两种格式的准备，再打开系统剪贴板。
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

    /// 复用现有 CF_HDROP 所有权交接逻辑，防止异步调用阻塞界面。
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

/// 异常退出的阻塞任务不能被解释为系统剪贴板操作成功。
#[cfg(windows)]
fn join_error(error: tokio::task::JoinError) -> AppError {
    AppError::infrastructure_with_source("RDP 系统剪贴板任务失败", error)
}

/// 尚未提供系统适配器的平台明确返回不支持。
#[cfg(not(windows))]
fn unsupported() -> AppError {
    AppError::unsupported("当前平台暂不支持 RDP 系统剪贴板")
}
