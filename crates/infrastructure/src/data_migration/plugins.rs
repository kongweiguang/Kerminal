//! 插件目录的只读预检分类，保障损坏、未知或未来 schema 状态不被覆盖。
//!
//! 阶段 2 已移除 schema 1 布局迁移与 `.migration` 搬运事务：`schema = 2` 状态由
//! `PluginStore` 加载时就地升级至 `schema = 3`，未知或 `schema < 2` / `schema > 3`
//! 以及非受控残留材料在此统一阻断，保留原文件现场。
//!
//! @author kongweiguang

use std::{
    fs::{self, Metadata},
    io::{self, Read},
    path::Path,
};

use kerminal_application::{
    AppError, AppResult,
    data_migration::{
        DataMigrationBlocker, DataMigrationNotice, PluginLayoutOutcome, PluginLayoutReadiness,
        PluginLayoutReport,
    },
};
use kerminal_domain::plugins::PluginId;

use crate::plugins::{
    layout,
    store::{is_recovery_name, parse_legacy_json_v2_state, parse_toml_state},
};

const MAX_STATE_BYTES: u64 = 16 * 1024 * 1024;

/// 分类结果直接决定迁移屏障是否放行；未知材料或无效状态必须进入 `Recovery`。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PluginLayoutClass {
    Fresh,
    Current,
    Recovery,
}

/// 只读分类携带固定安全分类，不回传插件路径或清单正文。
///
/// @author kongweiguang
pub struct PluginLayoutInspection {
    pub class: PluginLayoutClass,
    pub blockers: Vec<DataMigrationBlocker>,
    pub notices: Vec<DataMigrationNotice>,
}

impl PluginLayoutInspection {
    /// 数据迁移预检需要单独判断插件屏障，不能绕过损坏或不支持的插件状态。
    ///
    /// @author kongweiguang
    pub fn readiness(&self) -> PluginLayoutReadiness {
        if !self.blockers.is_empty() {
            return PluginLayoutReadiness::Blocked;
        }
        match self.class {
            PluginLayoutClass::Fresh => PluginLayoutReadiness::Fresh,
            PluginLayoutClass::Current => PluginLayoutReadiness::Current,
            PluginLayoutClass::Recovery => PluginLayoutReadiness::Blocked,
        }
    }

    /// 阶段 2 移除 schema 1 目录搬运后，插件布局本身不再要求独立迁移步骤。
    ///
    /// @author kongweiguang
    pub fn requires_migration(&self) -> bool {
        false
    }
}

/// 只读入口：不创建根目录、锁、日志或状态；供数据迁移预检和只读 catalogs 共用。
///
/// @author kongweiguang
pub fn inspect(root: &Path) -> AppResult<PluginLayoutInspection> {
    let plugins = layout::plugin_root(root);
    let metadata = match fs::symlink_metadata(&plugins) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(PluginLayoutInspection {
                class: PluginLayoutClass::Fresh,
                blockers: Vec::new(),
                notices: Vec::new(),
            });
        }
        Err(source) => return Err(io_error("检查插件目录失败", source)),
    };
    if !metadata.is_dir() || !layout::safe_metadata(&metadata) {
        return Ok(blocked_inspection(
            DataMigrationBlocker::PluginLayoutUnsupportedMaterial,
        ));
    }

    let entries = list_entries(&plugins)?;
    if entries.is_empty() {
        return Ok(PluginLayoutInspection {
            class: PluginLayoutClass::Fresh,
            blockers: Vec::new(),
            notices: Vec::new(),
        });
    }

    let mut has_toml = false;
    let mut has_legacy_json = false;
    let mut only_fresh_control_entries = true;
    for (name, entry_meta) in &entries {
        if is_recovery_name(std::ffi::OsStr::new(name)) {
            return Ok(blocked_inspection(
                DataMigrationBlocker::PluginLayoutResidualMaterial,
            ));
        }
        match name.as_str() {
            layout::STATE_FILE => {
                if !entry_meta.is_file() || !layout::safe_metadata(entry_meta) {
                    return Ok(blocked_inspection(
                        DataMigrationBlocker::PluginLayoutStateInvalid { schema: None },
                    ));
                }
                has_toml = true;
                only_fresh_control_entries = false;
            }
            layout::LEGACY_STATE_JSON_FILE => {
                if !entry_meta.is_file() || !layout::safe_metadata(entry_meta) {
                    return Ok(blocked_inspection(
                        DataMigrationBlocker::PluginLayoutStateInvalid { schema: None },
                    ));
                }
                has_legacy_json = true;
                only_fresh_control_entries = false;
            }
            layout::BOOT_MARKER_FILE | "dev-reload.json" | "dev-reload-result.json" => {
                if !entry_meta.is_file() || !layout::safe_metadata(entry_meta) {
                    return Ok(blocked_inspection(
                        DataMigrationBlocker::PluginLayoutUnsupportedMaterial,
                    ));
                }
            }
            layout::CATALOG_CACHE_DIRECTORY => {
                if !entry_meta.is_dir() || !layout::safe_metadata(entry_meta) {
                    return Ok(blocked_inspection(
                        DataMigrationBlocker::PluginLayoutUnsupportedMaterial,
                    ));
                }
            }
            layout::DATA_DIRECTORY
            | layout::LOGS_DIRECTORY
            | layout::STAGING_DIRECTORY
            | layout::TRASH_DIRECTORY
            | layout::PENDING_DIRECTORY => {
                if !entry_meta.is_dir() || !layout::safe_metadata(entry_meta) {
                    return Ok(blocked_inspection(
                        DataMigrationBlocker::PluginLayoutUnsupportedMaterial,
                    ));
                }
                only_fresh_control_entries = false;
            }
            _ => {
                if PluginId::parse(name).is_ok()
                    && entry_meta.is_dir()
                    && layout::safe_metadata(entry_meta)
                {
                    only_fresh_control_entries = false;
                } else {
                    return Ok(blocked_inspection(
                        DataMigrationBlocker::PluginLayoutUnsupportedMaterial,
                    ));
                }
            }
        }
    }

    if has_toml {
        let path = plugins.join(layout::STATE_FILE);
        let Some(bytes) = read_bounded_regular(&path, MAX_STATE_BYTES)? else {
            return Ok(blocked_inspection(
                DataMigrationBlocker::PluginLayoutStateInvalid { schema: None },
            ));
        };
        if parse_toml_state(&bytes).is_err() {
            return Ok(blocked_inspection(
                DataMigrationBlocker::PluginLayoutStateInvalid {
                    schema: probe_toml_schema(&bytes),
                },
            ));
        }
        return Ok(PluginLayoutInspection {
            class: PluginLayoutClass::Current,
            blockers: Vec::new(),
            notices: Vec::new(),
        });
    }

    if has_legacy_json {
        let path = plugins.join(layout::LEGACY_STATE_JSON_FILE);
        let Some(bytes) = read_bounded_regular(&path, MAX_STATE_BYTES)? else {
            return Ok(blocked_inspection(
                DataMigrationBlocker::PluginLayoutStateInvalid { schema: None },
            ));
        };
        if parse_legacy_json_v2_state(&bytes).is_err() {
            return Ok(blocked_inspection(
                DataMigrationBlocker::PluginLayoutStateInvalid {
                    schema: probe_json_schema(&bytes),
                },
            ));
        }
        return Ok(PluginLayoutInspection {
            class: PluginLayoutClass::Current,
            blockers: Vec::new(),
            notices: Vec::new(),
        });
    }

    if only_fresh_control_entries {
        return Ok(PluginLayoutInspection {
            class: PluginLayoutClass::Fresh,
            blockers: Vec::new(),
            notices: Vec::new(),
        });
    }

    Ok(PluginLayoutInspection {
        class: PluginLayoutClass::Current,
        blockers: Vec::new(),
        notices: Vec::new(),
    })
}

/// 锁内检查插件布局门禁；阻断项存在时停止后续数据迁移并保留现场。
///
/// @author kongweiguang
pub fn migrate_locked(root: &Path) -> AppResult<PluginLayoutReport> {
    let inspection = inspect(root)?;
    if !inspection.blockers.is_empty() {
        return Err(AppError::conflict("插件布局预检存在阻断项"));
    }
    Ok(PluginLayoutReport {
        outcome: PluginLayoutOutcome::AlreadyCurrent,
    })
}

/// 构造仅包含单个阻断分类的 `Recovery` 预检结果，避免局部探测直接覆盖现场。
///
/// @author kongweiguang
fn blocked_inspection(blocker: DataMigrationBlocker) -> PluginLayoutInspection {
    PluginLayoutInspection {
        class: PluginLayoutClass::Recovery,
        blockers: vec![blocker],
        notices: Vec::new(),
    }
}

/// 按名称排序枚举目录下直接子项的 `symlink_metadata`，确保预检判定顺序稳定且不跟随链接。
///
/// @author kongweiguang
fn list_entries(directory: &Path) -> AppResult<Vec<(String, Metadata)>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory).map_err(|source| io_error("读取插件目录失败", source))?
    {
        let entry = entry.map_err(|source| io_error("读取插件目录失败", source))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let metadata = fs::symlink_metadata(entry.path())
            .map_err(|source| io_error("检查插件目录项失败", source))?;
        entries.push((name, metadata));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(entries)
}

/// 以 no-follow 与字节上限安全读取常规状态文件，防超大文件或重解析点在预检阶段被误读。
///
/// @author kongweiguang
fn read_bounded_regular(path: &Path, limit: u64) -> AppResult<Option<Vec<u8>>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error("读取插件状态文件失败", source)),
    };
    if !metadata.is_file() || !layout::safe_metadata(&metadata) || metadata.len() > limit {
        return Ok(None);
    }
    let file = layout::open_read_no_follow(path)
        .map_err(|source| io_error("打开插件状态文件失败", source))?;
    let opened = file
        .metadata()
        .map_err(|source| io_error("读取插件状态元数据失败", source))?;
    if !opened.is_file() || !layout::safe_metadata(&opened) || opened.len() > limit {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| io_error("读取插件状态文件失败", source))?;
    if bytes.len() as u64 > limit {
        return Ok(None);
    }
    Ok(Some(bytes))
}

/// 尽最大努力从 `state.toml` 原文中提取顶层 `schema` 整数用于诊断阻断详情。
///
/// @author kongweiguang
fn probe_toml_schema(bytes: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(bytes).ok()?;
    let value: toml::Value = toml::from_str(text).ok()?;
    value
        .get("schema")
        .and_then(toml::Value::as_integer)
        .and_then(|schema| u32::try_from(schema).ok())
}

/// 尽最大努力从旧 `state.json` 原文中提取顶层 `schema` 整数用于诊断阻断详情。
///
/// @author kongweiguang
fn probe_json_schema(bytes: &[u8]) -> Option<u32> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    value
        .get("schema")
        .and_then(serde_json::Value::as_u64)
        .and_then(|schema| u32::try_from(schema).ok())
}

/// 将底层 I/O 错误包装为不泄露内部路径细节的 `AppError::infrastructure_with_source`。
///
/// @author kongweiguang
fn io_error(message: &'static str, source: io::Error) -> AppError {
    AppError::infrastructure_with_source(message, source)
}

#[cfg(test)]
#[path = "../../tests/support/plugin_layout_migration_unit.rs"]
mod tests;
