//! 恢复窗口“打开数据目录”的后台能力。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use kerminal_application::preferences::InterfaceLanguage;

use crate::recovery_support::{is_plain_directory, normalized_active_root};
use crate::recovery_text::localized_recovery_text;

/// 目录打开失败保留双语文案，实际选择语言延迟到 GPUI 回执线程。
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub(crate) struct RecoveryOpenError {
    zh_cn: String,
    en_us: String,
}

impl RecoveryOpenError {
    /// 将稳定中文错误映射为双语文案，未知错误使用通用恢复提示。
    ///
    /// @author kongweiguang
    pub(crate) fn from_zh(zh_cn: String) -> Self {
        let en_us = match zh_cn.as_str() {
            "数据目录及其父目录都不可用" => {
                "Neither the data folder nor its parent folder is available."
            }
            "数据目录不存在或不是普通目录" => {
                "The data folder does not exist or is not a regular directory."
            }
            "无法启动系统文件管理器" => "Could not start the system file manager.",
            "无法解析当前数据根的绝对路径" => {
                "Could not resolve the current data folder's absolute path."
            }
            "无法打开 Kerminal 主窗口，请重试。" => {
                "Could not open the Kerminal Workbench window. Please retry."
            }
            _ => "The folder could not be opened. Check the path and try again.",
        }
        .to_owned();
        Self { zh_cn, en_us }
    }

    /// 按当前界面语言返回可展示的目录打开错误。
    ///
    /// @author kongweiguang
    pub fn localized(&self) -> String {
        self.localized_with(None)
    }

    /// 按调用方已读取的语言偏好返回错误，避免后台线程猜测 UI locale。
    ///
    /// @author kongweiguang
    pub fn localized_with(&self, language: Option<InterfaceLanguage>) -> String {
        localized_recovery_text(&self.zh_cn, &self.en_us, language)
    }
}

/// 在后台打开当前数据目录；不等待文件管理器退出，避免 UI 线程阻塞。
///
/// @author kongweiguang
pub(crate) fn open_directory_in_background(
    runtime: &tokio::runtime::Handle,
    active_root: PathBuf,
) -> tokio::task::JoinHandle<Result<(), RecoveryOpenError>> {
    runtime.spawn_blocking(move || open_directory(&active_root))
}

/// 校验目录真实存在后启动系统文件管理器；根目录不存在时回退到普通父目录。
///
/// @author kongweiguang
fn open_directory(active_root: &Path) -> Result<(), RecoveryOpenError> {
    let active_root = normalized_active_root(active_root).map_err(RecoveryOpenError::from_zh)?;
    let active_root = active_root.as_path();
    let candidate = if is_plain_directory(active_root) {
        active_root.to_path_buf()
    } else if let Some(parent) = active_root.parent()
        && is_plain_directory(parent)
    {
        parent.to_path_buf()
    } else {
        return Err(RecoveryOpenError::from_zh(
            "数据目录及其父目录都不可用".to_owned(),
        ));
    };
    if !is_plain_directory(&candidate) {
        return Err(RecoveryOpenError::from_zh(
            "数据目录不存在或不是普通目录".to_owned(),
        ));
    }
    #[cfg(target_os = "windows")]
    let mut command = Command::new("explorer.exe");
    #[cfg(target_os = "macos")]
    let mut command = Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = Command::new("xdg-open");
    #[cfg(not(any(unix, target_os = "windows")))]
    let mut command = Command::new("xdg-open");
    command
        .arg(&candidate)
        .spawn()
        .map(|_| ())
        .map_err(|_| RecoveryOpenError::from_zh("无法启动系统文件管理器".to_owned()))
}
