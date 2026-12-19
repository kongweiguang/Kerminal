//! 恢复目录的词法边界、后台打开与 Workbench 结果回调。
//!
//! @author kongweiguang

use std::{
    path::{Component, Path, PathBuf},
    process::Command,
    sync::Arc,
};

use gpui_kit::{App, Entity};
use kerminal_application::preferences::InterfaceLanguage;
use kerminal_ui::{RootView, StartupRecoveryBackupTarget, StartupRecoveryDirectoryHandler};

use crate::recovery_support::{
    is_plain_directory, normalized_active_root, valid_backup_directory_name,
};
use crate::recovery_text::localized_recovery_text;

/// 验证工作台摘要中的目录目标，拒绝绝对路径、父目录、多段备份名和任何越根路径。
///
/// @author kongweiguang
pub(crate) fn resolve_backup_target(
    active_root: &Path,
    target: &StartupRecoveryBackupTarget,
) -> Result<PathBuf, String> {
    let active_root = normalized_active_root(active_root)?;
    match target {
        StartupRecoveryBackupTarget::RecoveryDirectory(relative) => {
            let relative_path = Path::new(relative);
            if relative.trim().is_empty()
                || relative_path.is_absolute()
                || relative.contains('\\')
                || relative.contains(':')
                || relative_path
                    .components()
                    .any(|component| !matches!(component, Component::Normal(_)))
            {
                return Err("恢复目录路径无效".to_owned());
            }
            let candidate = active_root.join(relative_path);
            if !candidate.starts_with(&active_root) || candidate == active_root {
                return Err("恢复目录必须位于当前数据根内".to_owned());
            }
            Ok(candidate)
        }
        StartupRecoveryBackupTarget::PreviousRootBackup(name) => {
            let path = Path::new(name);
            let valid = valid_backup_directory_name(name);
            if !valid {
                return Err("旧根备份目录名无效".to_owned());
            }
            let parent = active_root
                .parent()
                .ok_or_else(|| "当前数据根没有父目录".to_owned())?;
            let candidate = parent.join(path);
            if candidate == active_root {
                return Err("旧根备份不能指向当前数据根".to_owned());
            }
            Ok(candidate)
        }
    }
}

/// 目录打开失败保留双语文案，实际选择语言延迟到 GPUI 回执线程。
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub(crate) struct RecoveryOpenError {
    zh_cn: String,
    en_us: String,
}

impl RecoveryOpenError {
    pub(crate) fn from_zh(zh_cn: String) -> Self {
        let en_us = match zh_cn.as_str() {
            "恢复目录路径无效" => "The recovery folder path is invalid.",
            "恢复目录必须位于当前数据根内" => {
                "The recovery folder must stay inside the current data folder."
            }
            "旧根备份目录名无效" => "The previous-root backup folder name is invalid.",
            "当前数据根没有父目录" => "The current data folder has no parent folder.",
            "旧根备份不能指向当前数据根" => {
                "The previous-root backup cannot point to the current data folder."
            }
            "数据目录及其父目录都不可用" => {
                "Neither the data folder nor its parent folder is available."
            }
            "目标备份目录不存在或不是普通目录" => {
                "The backup folder does not exist or is not a regular directory."
            }
            "无法启动系统文件管理器" => "Could not start the system file manager.",
            "当前数据根无法解析" => "The current data folder could not be resolved.",
            "目标目录无法解析" => "The target folder could not be resolved.",
            "恢复目录不能越过当前数据根" => {
                "The recovery folder cannot escape the current data folder."
            }
            "当前数据根的父目录无法解析" => {
                "The current data folder's parent could not be resolved."
            }
            "旧根备份必须位于当前数据根的同级目录" => {
                "The previous-root backup must be a sibling of the current data folder."
            }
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

    pub fn localized(&self) -> String {
        self.localized_with(None)
    }

    pub fn localized_with(&self, language: Option<InterfaceLanguage>) -> String {
        localized_recovery_text(&self.zh_cn, &self.en_us, language)
    }
}

impl From<String> for RecoveryOpenError {
    fn from(message: String) -> Self {
        Self::from_zh(message)
    }
}

/// 构造工作台目录回调；worker 只发送结果，GPUI task 负责成功清除和失败反馈。
///
/// @author kongweiguang
pub(crate) fn workbench_directory_handler(
    active_root: PathBuf,
    runtime: tokio::runtime::Handle,
    root: &Entity<RootView>,
    cx: &mut App,
) -> StartupRecoveryDirectoryHandler {
    let (sender, mut receiver) =
        tokio::sync::mpsc::unbounded_channel::<Result<(), RecoveryOpenError>>();
    let weak_root = root.downgrade();
    cx.spawn(async move |cx| {
        while let Some(result) = receiver.recv().await {
            let error = result.err().map(|error| error.localized());
            let _ = weak_root.update(cx, |root, cx| {
                root.report_startup_recovery_open_error(error, cx);
            });
        }
    })
    .detach();
    Arc::new(move |target| {
        let root = active_root.clone();
        let runtime = runtime.clone();
        let sender = sender.clone();
        drop(runtime.spawn_blocking(move || {
            let result = open_directory(&root, Some(&target));
            if let Err(error) = &result {
                tracing::warn!(event = "STARTUP_RECOVERY_DIRECTORY_OPEN_FAILED", reason = %error.zh_cn);
            }
            let _ = sender.send(result);
        }));
    })
}

/// 在后台打开恢复目录或工作台备份目录；不等待文件管理器退出，避免 UI 线程阻塞。
///
/// @author kongweiguang
pub(crate) fn open_directory_in_background(
    runtime: &tokio::runtime::Handle,
    active_root: PathBuf,
    target: Option<StartupRecoveryBackupTarget>,
) -> tokio::task::JoinHandle<Result<(), RecoveryOpenError>> {
    runtime.spawn_blocking(move || open_directory(&active_root, target.as_ref()))
}

/// 校验目录真实存在后启动系统文件管理器；根目录不存在时仅对“打开数据目录”回退到父目录。
///
/// @author kongweiguang
fn open_directory(
    active_root: &Path,
    target: Option<&StartupRecoveryBackupTarget>,
) -> Result<(), RecoveryOpenError> {
    let active_root = normalized_active_root(active_root)?;
    let active_root = active_root.as_path();
    let candidate = match target {
        Some(target) => resolve_backup_target(active_root, target)?,
        None => {
            if is_plain_directory(active_root) {
                active_root.to_path_buf()
            } else if let Some(parent) = active_root.parent()
                && is_plain_directory(parent)
            {
                parent.to_path_buf()
            } else {
                return Err("数据目录及其父目录都不可用".to_owned().into());
            }
        }
    };
    if !is_plain_directory(&candidate) {
        return Err("目标备份目录不存在或不是普通目录".to_owned().into());
    }
    if let Some(target) = target {
        validate_resolved_directory_target(active_root, &candidate, target)?;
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

/// 词法检查后再解析真实目录，阻止中间目录链接把恢复路径带到根外；备份兄弟目录只允许同父目录。
///
/// @author kongweiguang
fn validate_resolved_directory_target(
    active_root: &Path,
    candidate: &Path,
    target: &StartupRecoveryBackupTarget,
) -> Result<(), String> {
    let resolved_root =
        std::fs::canonicalize(active_root).map_err(|_| "当前数据根无法解析".to_owned())?;
    let resolved_candidate =
        std::fs::canonicalize(candidate).map_err(|_| "目标目录无法解析".to_owned())?;
    match target {
        StartupRecoveryBackupTarget::RecoveryDirectory(_) => {
            if !resolved_candidate.starts_with(&resolved_root)
                || resolved_candidate == resolved_root
            {
                return Err("恢复目录不能越过当前数据根".to_owned());
            }
        }
        StartupRecoveryBackupTarget::PreviousRootBackup(_) => {
            let parent = active_root
                .parent()
                .ok_or_else(|| "当前数据根没有父目录".to_owned())?;
            let resolved_parent = std::fs::canonicalize(parent)
                .map_err(|_| "当前数据根的父目录无法解析".to_owned())?;
            if resolved_candidate == resolved_root
                || resolved_candidate.parent() != Some(resolved_parent.as_path())
            {
                return Err("旧根备份必须位于当前数据根的同级目录".to_owned());
            }
        }
    }
    Ok(())
}
