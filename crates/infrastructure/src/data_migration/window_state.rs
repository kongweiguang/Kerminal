//! 旧 Tauri 窗口状态的一次迁移规划；普通窗口仓储不再保留旧解码路径。
//!
//! @author kongweiguang

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use kerminal_application::{
    AppError, AppResult,
    data_migration::{DataMigrationSubsystem, RecoveryImpact},
    platform::window_state::{WindowRect, WindowStateSnapshot},
};
use serde::Deserialize;

use super::FileEdit;
use super::workspace::outcome::PlannerOutcome;
use crate::platform::window_state::validate_current_window_state;

const CURRENT_FILE_NAME: &str = "window-state.json";
const MAX_STATE_BYTES: u64 = 16 * 1024;

/// Current 根窗口状态只做局部健康自愈；未来版本、链接和暂时不可读绝不误归档。
pub(super) fn inspect_current_window_state_outcome(root: &Path) -> AppResult<PlannerOutcome> {
    let mut outcome = PlannerOutcome::new();
    let current_path = root.join(CURRENT_FILE_NAME);
    let metadata = match fs::symlink_metadata(&current_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(outcome),
        Err(_) => {
            outcome.push_issue(
                "unsafe_window_state_path",
                DataMigrationSubsystem::WindowState,
                RecoveryImpact::FeatureUnavailable,
                Some(CURRENT_FILE_NAME.to_owned()),
                Some("窗口状态暂时不可读，原文件已保留".to_owned()),
            );
            return Ok(outcome);
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        outcome.push_issue(
            "unsafe_window_state_path",
            DataMigrationSubsystem::WindowState,
            RecoveryImpact::FeatureUnavailable,
            Some(CURRENT_FILE_NAME.to_owned()),
            Some("窗口状态路径不是安全普通文件，原路径已保留".to_owned()),
        );
        return Ok(outcome);
    }
    if metadata.len() > MAX_STATE_BYTES {
        outcome.push_issue(
            "unsupported_window_state",
            DataMigrationSubsystem::WindowState,
            RecoveryImpact::FeatureUnavailable,
            Some(CURRENT_FILE_NAME.to_owned()),
            Some("窗口状态超出健康检查上限，原文件已保留".to_owned()),
        );
        return Ok(outcome);
    }
    let bytes = match fs::read(&current_path) {
        Ok(bytes) => bytes,
        Err(_) => {
            outcome.push_issue(
                "unsafe_window_state_path",
                DataMigrationSubsystem::WindowState,
                RecoveryImpact::FeatureUnavailable,
                Some(CURRENT_FILE_NAME.to_owned()),
                Some("窗口状态暂时不可读，原文件已保留".to_owned()),
            );
            return Ok(outcome);
        }
    };
    let document = match serde_json::from_slice::<serde_json::Value>(&bytes) {
        Ok(document) => document,
        Err(_) => {
            outcome.push_quarantine(
                DataMigrationSubsystem::WindowState,
                CURRENT_FILE_NAME,
                "corrupt_window_state",
                RecoveryImpact::Notice,
                Some("窗口状态 JSON 损坏，已单独归档".to_owned()),
                true,
            );
            return Ok(outcome);
        }
    };
    if document
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        .is_some_and(|version| version > 1)
    {
        outcome.push_issue(
            "unsupported_window_state",
            DataMigrationSubsystem::WindowState,
            RecoveryImpact::FeatureUnavailable,
            Some(CURRENT_FILE_NAME.to_owned()),
            Some("窗口状态使用未来 schema，原文件已保留".to_owned()),
        );
        return Ok(outcome);
    }
    match validate_current_window_state(&current_path) {
        Ok(true) => {}
        Ok(false) => {}
        Err(_) => outcome.push_quarantine(
            DataMigrationSubsystem::WindowState,
            CURRENT_FILE_NAME,
            "corrupt_window_state",
            RecoveryImpact::Notice,
            Some("窗口状态内容损坏，已单独归档".to_owned()),
            true,
        ),
    }
    Ok(outcome)
}

/// 窗口状态永远不阻断迁移：损坏当前文件先校验备份再隔离，无效旧源直接跳过并给出提示。
///
/// @author kongweiguang
pub(super) fn plan_window_state_migration_outcome(
    root: &Path,
    legacy_path: Option<&Path>,
) -> AppResult<PlannerOutcome> {
    let mut outcome = PlannerOutcome::new();
    let current_path = root.join(CURRENT_FILE_NAME);
    match validate_current_window_state(&current_path) {
        Ok(true) => return Ok(outcome),
        Ok(false) => {}
        Err(_) => {
            // 链接、非普通文件或损坏内容都只能隔离可安全复制的普通文件。
            match fs::symlink_metadata(&current_path) {
                Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_file() => {
                    outcome.push_quarantine(
                        DataMigrationSubsystem::WindowState,
                        CURRENT_FILE_NAME,
                        "corrupt_window_state",
                        RecoveryImpact::Notice,
                        Some("窗口状态文件损坏或版本不受支持".to_owned()),
                        true,
                    );
                }
                Ok(_) => outcome.push_issue(
                    "unsafe_window_state_path",
                    DataMigrationSubsystem::WindowState,
                    RecoveryImpact::Notice,
                    Some(CURRENT_FILE_NAME.to_owned()),
                    Some("窗口状态路径不是可安全隔离的普通文件".to_owned()),
                ),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => outcome.push_issue(
                    "unsafe_window_state_path",
                    DataMigrationSubsystem::WindowState,
                    RecoveryImpact::Notice,
                    Some(CURRENT_FILE_NAME.to_owned()),
                    Some("窗口状态存储暂不可读取".to_owned()),
                ),
            }
            return Ok(outcome);
        }
    }
    let Some(legacy_path) = legacy_path else {
        return Ok(outcome);
    };
    let snapshot = match read_legacy_file(legacy_path) {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) | Err(_) => {
            outcome.push_issue(
                "window_state_legacy_skipped",
                DataMigrationSubsystem::WindowState,
                RecoveryImpact::Notice,
                None,
                Some("旧版窗口状态缺失或无效，已跳过导入".to_owned()),
            );
            return Ok(outcome);
        }
    };
    let mut after = serde_json::to_vec(&serde_json::json!({
        "schema_version": 1,
        "revision": 1,
        "state": {
            "normal_bounds": snapshot.normal_bounds,
            "maximized": snapshot.maximized,
            "fullscreen": snapshot.fullscreen,
        },
    }))
    .map_err(|_| AppError::infrastructure("无法编码迁移后的窗口状态"))?;
    after.push(b'\n');
    outcome.push_edit(FileEdit {
        relative_path: PathBuf::from(CURRENT_FILE_NAME),
        before: None,
        after,
    });
    Ok(outcome)
}

#[derive(Deserialize)]
struct LegacyWindowStateFile {
    main: LegacyWindowState,
}

#[derive(Deserialize)]
struct LegacyWindowState {
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    #[serde(default)]
    prev_x: Option<i32>,
    #[serde(default)]
    prev_y: Option<i32>,
    #[serde(default)]
    maximized: bool,
    #[serde(default)]
    fullscreen: bool,
}

/// 保留原 Tauri main 解码与最大化前坐标规则；只读原文件，损坏或非法几何均阻断迁移。
///
/// @author kongweiguang
fn read_legacy_file(path: &Path) -> AppResult<Option<WindowStateSnapshot>> {
    let Some(bytes) = read_bounded_file(path)? else {
        return Ok(None);
    };
    let file = serde_json::from_slice::<LegacyWindowStateFile>(&bytes)
        .map_err(|_| AppError::configuration_corrupt("旧窗口状态"))?;
    let x = if file.main.maximized {
        file.main.prev_x.unwrap_or(file.main.x)
    } else {
        file.main.x
    };
    let y = if file.main.maximized {
        file.main.prev_y.unwrap_or(file.main.y)
    } else {
        file.main.y
    };
    let snapshot = WindowStateSnapshot {
        normal_bounds: WindowRect {
            x,
            y,
            width: file.main.width,
            height: file.main.height,
        },
        maximized: file.main.maximized,
        fullscreen: file.main.fullscreen,
        host_navigation: None,
    };
    if !snapshot.normal_bounds.is_valid() {
        return Err(AppError::configuration_corrupt("旧窗口状态"));
    }
    Ok(Some(snapshot))
}

/// 旧窗口输入沿用原尺寸和非链接约束；读取失败保留原文件，不能按缺失状态继续初始化。
///
/// @author kongweiguang
fn read_bounded_file(path: &Path) -> AppResult<Option<Vec<u8>>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(AppError::infrastructure("无法读取旧窗口状态")),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > MAX_STATE_BYTES
    {
        return Err(AppError::configuration_corrupt("旧窗口状态"));
    }
    let file = fs::File::open(path).map_err(|_| AppError::infrastructure("无法读取旧窗口状态"))?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_STATE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| AppError::infrastructure("无法读取旧窗口状态"))?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Err(AppError::configuration_corrupt("旧窗口状态"));
    }
    Ok(Some(bytes))
}

#[cfg(test)]
#[path = "../../tests/support/data_migration_window_state_unit.rs"]
mod tests;
