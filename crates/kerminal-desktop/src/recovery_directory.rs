//! Background capability for "Open data directory" in the recovery window.
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use kerminal_application::preferences::InterfaceLanguage;

use crate::recovery_support::{is_plain_directory, normalized_active_root};
use crate::recovery_text::localized_recovery_text;

/// Directory open failures keep bilingual copy; the actual language choice is deferred to the GPUI receipt thread.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub(crate) struct RecoveryOpenError {
    zh_cn: String,
    en_us: String,
}

impl RecoveryOpenError {
    /// Map stable Chinese errors to bilingual copy; unknown errors use the generic recovery hint.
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

    /// Return a displayable directory-open error for the current UI language.
    ///
    /// @author kongweiguang
    pub fn localized(&self) -> String {
        self.localized_with(None)
    }

    /// Return the error for the language preference already read by the caller, avoiding background threads guessing the UI locale.
    ///
    /// @author kongweiguang
    pub fn localized_with(&self, language: Option<InterfaceLanguage>) -> String {
        localized_recovery_text(&self.zh_cn, &self.en_us, language)
    }
}

/// Open the current data directory in the background; do not wait for the file manager to exit, avoiding UI-thread blocking.
///
/// @author kongweiguang
pub(crate) fn open_directory_in_background(
    runtime: &tokio::runtime::Handle,
    active_root: PathBuf,
) -> tokio::task::JoinHandle<Result<(), RecoveryOpenError>> {
    runtime.spawn_blocking(move || open_directory(&active_root))
}

/// Verify the directory truly exists before launching the system file manager; fall back to the ordinary parent directory when the root is missing.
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
