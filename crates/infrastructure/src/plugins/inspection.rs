//! 外部插件目录的唯一权威只读分类器与遗留材料自愈隔离入口。
//!
//! 分类器把 `plugins/` 下每个直接子项归入已知当前布局、无害系统垃圾、
//! 可自动隔离残留或受保护问题；预检阶段绝不写盘，只有显式调用
//! `reconcile_with_quarantine` 或迁移锁内入口才会把可恢复材料移入
//! `.kerminal-recovery/<timestamp>-<uuid>/originals/plugins/`。
//!
//! @author kongweiguang

use std::{
    ffi::OsStr,
    fs::{self, Metadata, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use chrono::Utc;
use kerminal_application::{
    AppError, AppResult,
    data_migration::{
        DataMigrationBlocker, DataMigrationIssue, DataMigrationNotice, DataMigrationSubsystem,
        PluginLayoutReadiness, RecoveredItem, RecoveryImpact, StartupRecoverySummary,
    },
};
use kerminal_domain::plugins::{PLUGIN_STORE_SCHEMA, PluginId};

use super::{
    layout,
    store::{self, PluginRecoveryDisposition},
};
use crate::storage::{AtomicCommitError, remove_file_with_parent_sync};

const MAX_STATE_BYTES: u64 = 16 * 1024 * 1024;
const RECOVERY_ROOT: &str = ".kerminal-recovery";
const ORIGINALS_DIRECTORY: &str = "originals";
const COPY_BUFFER_BYTES: usize = 64 * 1024;
const OS_JUNK: [&str; 3] = [".DS_Store", "Thumbs.db", "desktop.ini"];
const LEGACY_RESIDUE_DIRECTORIES: [&str; 6] = [
    ".migration",
    ".backup",
    "_incoming",
    "packages",
    "staging",
    "backup",
];

/// 分类结果决定插件布局是否可直接放行；受保护材料降级为内置模式而不是阻断整个应用。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PluginLayoutClass {
    Fresh,
    Current,
    /// 保留兼容变体；新分类器不再用阻断换取安全，受保护布局进入 `Current` + 内置模式。
    Recovery,
}

/// 只读分类携带结构化问题、兼容旧阻断字段与隔离计划；不包含任何磁盘写入副作用。
///
/// @author kongweiguang
pub struct PluginLayoutInspection {
    pub class: PluginLayoutClass,
    /// 保留旧字段供尚未升级的调用方识别真阻断；自愈与内置降级分支保持为空。
    pub blockers: Vec<DataMigrationBlocker>,
    pub notices: Vec<DataMigrationNotice>,
    /// 结构化问题列表；同时提供字段与方法，兼容预检与恢复摘要两条消费链。
    pub issues: Vec<DataMigrationIssue>,
    root: PathBuf,
    quarantine: Vec<PluginQuarantineEntry>,
    builtin_only_required: bool,
    maintenance_required: bool,
}

/// 单个待隔离项记录原始路径、受控相对路径与分类码；`copy_before_remove`
/// 用于恢复记录，要求先完整复制并同步恢复副本再移除原文件。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginQuarantineEntry {
    pub source: PathBuf,
    pub relative_path: String,
    pub reason_code: String,
    pub copy_before_remove: bool,
}

/// 单个已隔离条目只暴露受控相对路径、原因码与影响等级，供恢复摘要展示。
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuarantinedPluginItem {
    pub original_relative_path: String,
    pub backup_relative_path: String,
    pub reason_code: String,
    pub impact: RecoveryImpact,
}

/// 隔离执行回执；受保护布局返回 `builtin_only = true` 且不创建恢复目录。
///
/// @author kongweiguang
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginQuarantineReport {
    pub recovery_dir_relative_path: Option<String>,
    pub items: Vec<QuarantinedPluginItem>,
    pub builtin_only: bool,
}

impl PluginQuarantineReport {
    /// 判断本次是否实际移动或复制了文件，避免为无操作创建空恢复目录。
    ///
    /// @author kongweiguang
    pub fn is_empty(&self) -> bool {
        self.recovery_dir_relative_path.is_none() && self.items.is_empty()
    }

    /// 转换为应用层恢复记录，保持单一受控相对路径与原因码语义。
    ///
    /// @author kongweiguang
    pub fn recovered_items(&self) -> Vec<RecoveredItem> {
        self.items
            .iter()
            .map(|item| RecoveredItem {
                subsystem: DataMigrationSubsystem::Plugins,
                original_relative_path: item.original_relative_path.clone(),
                backup_relative_path: item.backup_relative_path.clone(),
                reason_code: item.reason_code.clone(),
                impact: item.impact,
            })
            .collect()
    }

    /// 生成工作台恢复摘要；内置模式由 `PluginLayoutInspection::requires_builtin_only()` 单独表达，
    /// 不再混入恢复摘要制造全局降级标记。
    ///
    /// @author kongweiguang
    pub fn recovery_summary(&self) -> StartupRecoverySummary {
        StartupRecoverySummary {
            recovery_dir_relative_path: self.recovery_dir_relative_path.clone(),
            items: self.recovered_items(),
            isolated_workspace: false,
            previous_root_backup_name: None,
        }
    }
}

impl PluginLayoutInspection {
    /// 数据迁移预检需要单独判断插件屏障；受保护布局以降级内置模式放行而不是整体阻断。
    ///
    /// @author kongweiguang
    pub fn readiness(&self) -> PluginLayoutReadiness {
        if !self.blockers.is_empty() {
            return PluginLayoutReadiness::Blocked;
        }
        match self.class {
            PluginLayoutClass::Fresh => PluginLayoutReadiness::Fresh,
            PluginLayoutClass::Current | PluginLayoutClass::Recovery => {
                PluginLayoutReadiness::Current
            }
        }
    }

    /// 自动隔离与恢复记录清理仍需进入维护事务；受保护布局保持零写入，不触发维护。
    ///
    /// @author kongweiguang
    pub fn requires_migration(&self) -> bool {
        self.maintenance_required
    }

    /// 返回结构化问题列表副本，供预检汇总与启动分流直接消费。
    ///
    /// @author kongweiguang
    pub fn issues(&self) -> Vec<DataMigrationIssue> {
        self.issues.clone()
    }

    /// 返回待隔离原始绝对路径与原因码，调用方只读核对计划而不触发写盘。
    ///
    /// @author kongweiguang
    pub fn quarantine_paths(&self) -> Vec<(PathBuf, String)> {
        self.quarantine
            .iter()
            .map(|entry| (entry.source.clone(), entry.reason_code.clone()))
            .collect()
    }

    /// 返回相对数据根的待隔离路径与原因码，直接供恢复计划适配器转换为受控计划项。
    ///
    /// @author kongweiguang
    pub fn quarantine_relative_paths(&self) -> Vec<(PathBuf, String)> {
        self.quarantine
            .iter()
            .map(|entry| {
                (
                    PathBuf::from(entry.relative_path.clone()),
                    entry.reason_code.clone(),
                )
            })
            .collect()
    }

    /// 暴露完整隔离计划条目，供恢复引擎复用同一来源路径与移除语义。
    ///
    /// @author kongweiguang
    pub fn quarantine_entries(&self) -> &[PluginQuarantineEntry] {
        &self.quarantine
    }

    /// 未来 schema、不安全路径或无法证明的恢复记录要求真正内置模式，禁止任何插件写盘。
    ///
    /// @author kongweiguang
    pub fn requires_builtin_only(&self) -> bool {
        self.builtin_only_required
    }

    /// 返回预检绑定的数据根，隔离操作必须落回同一根下的受控恢复目录。
    ///
    /// @author kongweiguang
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 执行隔离计划：受保护布局零写入，可恢复材料先完整保留到
    /// `.kerminal-recovery/<timestamp>-<uuid>/originals/plugins/` 再移除原项。
    ///
    /// @author kongweiguang
    pub fn reconcile_with_quarantine(&self) -> AppResult<PluginQuarantineReport> {
        if self.builtin_only_required {
            return Ok(PluginQuarantineReport {
                recovery_dir_relative_path: None,
                items: Vec::new(),
                builtin_only: true,
            });
        }
        if self.quarantine.is_empty() {
            return Ok(PluginQuarantineReport::default());
        }
        let mut batch: Option<RecoveryBatch> = None;
        let mut items = Vec::new();
        for entry in &self.quarantine {
            let metadata = match fs::symlink_metadata(&entry.source) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(AppError::infrastructure_with_source(
                        "检查待隔离插件材料失败",
                        source,
                    ));
                }
            };
            if !layout::safe_metadata(&metadata) {
                return Err(AppError::conflict("待隔离插件材料已变为链接或重解析点"));
            }
            let file_name = entry
                .source
                .file_name()
                .ok_or_else(|| AppError::invalid("待隔离插件材料路径无效"))?;
            let active_batch = match batch.as_mut() {
                Some(batch) => batch,
                None => {
                    let created = RecoveryBatch::create(&self.root)?;
                    batch = Some(created);
                    batch.as_mut().expect("刚刚创建的恢复批次")
                }
            };
            let destination = active_batch.originals_directory.join(file_name);
            if fs::symlink_metadata(&destination).is_ok() {
                return Err(AppError::conflict("插件隔离目标已存在"));
            }
            if entry.copy_before_remove {
                copy_regular_file_preserving_original(&entry.source, &destination, &metadata)?;
            } else {
                fs::rename(&entry.source, &destination).map_err(|source| {
                    AppError::infrastructure_with_source("隔离插件遗留材料失败", source)
                })?;
            }
            items.push(QuarantinedPluginItem {
                original_relative_path: entry.relative_path.clone(),
                backup_relative_path: format!(
                    "{}/{}/{}/{}",
                    active_batch.relative_directory,
                    ORIGINALS_DIRECTORY,
                    layout::PLUGINS_DIRECTORY,
                    file_name.to_string_lossy()
                ),
                reason_code: entry.reason_code.clone(),
                impact: RecoveryImpact::Notice,
            });
        }
        let recovery_dir_relative_path = batch.map(|batch| batch.relative_directory);
        Ok(PluginQuarantineReport {
            recovery_dir_relative_path,
            items,
            builtin_only: false,
        })
    }
}

/// 一次隔离操作独占一个时间戳 + UUID 批次，路径固定且可审计。
struct RecoveryBatch {
    relative_directory: String,
    originals_directory: PathBuf,
}

impl RecoveryBatch {
    /// 逐级核对并创建恢复目录；任何已有链接、重解析点或同名普通文件都拒绝跟随。
    ///
    /// @author kongweiguang
    fn create(root: &Path) -> AppResult<Self> {
        let batch_name = format!(
            "{}-{}",
            Utc::now().format("%Y%m%dT%H%M%SZ"),
            uuid::Uuid::new_v4()
        );
        let segments = [
            RECOVERY_ROOT,
            batch_name.as_str(),
            ORIGINALS_DIRECTORY,
            layout::PLUGINS_DIRECTORY,
        ];
        let originals_directory = ensure_safe_directory_chain(root, &segments)?;
        Ok(Self {
            relative_directory: format!("{RECOVERY_ROOT}/{batch_name}"),
            originals_directory,
        })
    }
}

/// 只读入口：不创建根目录、锁、日志、恢复目录或状态；供数据迁移预检和目录装配共用。
///
/// @author kongweiguang
pub fn inspect(root: &Path) -> AppResult<PluginLayoutInspection> {
    let plugins = layout::plugin_root(root);
    let metadata = match fs::symlink_metadata(&plugins) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(fresh_inspection(root));
        }
        Err(source) => return Err(io_error("检查插件目录失败", source)),
    };
    if !metadata.is_dir() || !layout::safe_metadata(&metadata) {
        return Ok(protected_inspection(
            root,
            DataMigrationIssue {
                code: "plugin_unsafe_root".to_owned(),
                subsystem: DataMigrationSubsystem::Plugins,
                impact: RecoveryImpact::FeatureUnavailable,
                relative_path: Some(layout::PLUGINS_DIRECTORY.to_owned()),
                auto_recoverable: false,
                detail: Some("插件目录不是安全普通目录".to_owned()),
                suggested_actions: Vec::new(),
            },
        ));
    }

    let entries = list_entries(&plugins)?;
    if entries.is_empty() {
        return Ok(fresh_inspection(root));
    }

    let mut state = InspectionBuilder::new(root);
    for entry in entries {
        let name = entry.name.as_str();
        if is_os_junk(name) {
            continue;
        }
        let relative_path = format!("{}/{}", layout::PLUGINS_DIRECTORY, name);

        // 链接、重解析点和未知文件类型绝不跟随、绝不自动隔离，保留现场并降级内置模式。
        if !layout::safe_metadata(&entry.metadata) {
            state.protected_issue(
                "plugin_unsafe_root",
                Some(relative_path),
                Some("插件目录项包含链接或重解析点".to_owned()),
            );
            continue;
        }

        if is_legacy_residue(name) {
            state.auto_issue(&entry, &relative_path, "plugin_legacy_residue", false);
            continue;
        }
        if is_crash_temp(name) {
            state.auto_issue(&entry, &relative_path, "plugin_crash_temp", false);
            continue;
        }
        if control_name_eq(name, layout::STATE_FILE) {
            state.classify_toml_state(&entry, &relative_path)?;
            continue;
        }
        if control_name_eq(name, layout::LEGACY_STATE_JSON_FILE) {
            state.classify_json_state(&entry, &relative_path)?;
            continue;
        }
        if control_name_eq(name, layout::BOOT_MARKER_FILE) {
            state.classify_boot_marker(&entry, &relative_path)?;
            continue;
        }
        if control_name_eq(name, "dev-reload.json")
            || control_name_eq(name, "dev-reload-result.json")
        {
            if entry.metadata.is_file() {
                continue;
            }
            state.auto_issue(&entry, &relative_path, "plugin_unknown_material", false);
            continue;
        }
        if is_known_directory(name) {
            if entry.metadata.is_dir() {
                if !control_name_eq(name, layout::CATALOG_CACHE_DIRECTORY) {
                    state.only_fresh_control = false;
                }
            } else {
                state.auto_issue(&entry, &relative_path, "plugin_unknown_material", false);
            }
            continue;
        }
        if store::is_recovery_name(OsStr::new(name)) {
            state.classify_recovery(&entry, &relative_path)?;
            continue;
        }
        if PluginId::parse(name).is_ok() && entry.metadata.is_dir() {
            state.only_fresh_control = false;
            continue;
        }
        state.auto_issue(&entry, &relative_path, "plugin_unknown_material", false);
    }
    Ok(state.finish())
}

/// 执行一次完整只读分类后再隔离；确保分类与落盘使用同一规则来源。
///
/// @author kongweiguang
pub fn reconcile_with_quarantine(root: &Path) -> AppResult<PluginQuarantineReport> {
    inspect(root)?.reconcile_with_quarantine()
}

struct InspectionEntry {
    name: String,
    path: PathBuf,
    metadata: Metadata,
}

struct InspectionBuilder {
    root: PathBuf,
    issues: Vec<DataMigrationIssue>,
    quarantine: Vec<PluginQuarantineEntry>,
    only_fresh_control: bool,
    builtin_only_required: bool,
}

impl InspectionBuilder {
    /// 初始化当前次分类的兼容字段；所有阻断语义由结构化 issues 表达。
    ///
    /// @author kongweiguang
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            issues: Vec::new(),
            quarantine: Vec::new(),
            only_fresh_control: true,
            builtin_only_required: false,
        }
    }

    /// 可自动隔离的残留统一发 Notice 与隔离计划，迁移维护阶段保留副本后移除。
    ///
    /// @author kongweiguang
    fn auto_issue(
        &mut self,
        entry: &InspectionEntry,
        relative_path: &str,
        code: &str,
        copy_before_remove: bool,
    ) {
        self.only_fresh_control = false;
        self.issues.push(DataMigrationIssue {
            code: code.to_owned(),
            subsystem: DataMigrationSubsystem::Plugins,
            impact: RecoveryImpact::Notice,
            relative_path: Some(relative_path.to_owned()),
            auto_recoverable: true,
            detail: None,
            suggested_actions: Vec::new(),
        });
        self.quarantine.push(PluginQuarantineEntry {
            source: entry.path.clone(),
            relative_path: relative_path.to_owned(),
            reason_code: code.to_owned(),
            copy_before_remove,
        });
    }

    /// 受保护问题只降级外部插件能力，不添加阻断项，也不进入自动隔离计划。
    ///
    /// @author kongweiguang
    fn protected_issue(
        &mut self,
        code: &str,
        relative_path: Option<String>,
        detail: Option<String>,
    ) {
        self.only_fresh_control = false;
        self.builtin_only_required = true;
        self.issues.push(DataMigrationIssue {
            code: code.to_owned(),
            subsystem: DataMigrationSubsystem::Plugins,
            impact: RecoveryImpact::FeatureUnavailable,
            relative_path,
            auto_recoverable: false,
            detail,
            suggested_actions: Vec::new(),
        });
    }

    /// `.boot.toml` 与 store 共用探测器：可证明损坏的标记自动隔离，
    /// 过大或未来 schema 的标记保持原样并降级内置模式。
    ///
    /// @author kongweiguang
    fn classify_boot_marker(
        &mut self,
        entry: &InspectionEntry,
        relative_path: &str,
    ) -> AppResult<()> {
        match store::probe_boot_marker(&entry.path)
            .map_err(|source| io_error("检查插件启动标记失败", source))?
        {
            store::BootMarkerProbe::Missing | store::BootMarkerProbe::Valid(_) => Ok(()),
            store::BootMarkerProbe::Corrupt => {
                self.auto_issue(entry, relative_path, "plugin_corrupt_boot_marker", false);
                Ok(())
            }
            store::BootMarkerProbe::Oversized => {
                self.protected_issue(
                    "plugin_boot_marker_oversized",
                    Some(relative_path.to_owned()),
                    Some("启动标记超过 64 KiB 上限".to_owned()),
                );
                Ok(())
            }
            store::BootMarkerProbe::FutureSchema => {
                self.protected_issue(
                    "plugin_future_boot_schema",
                    Some(relative_path.to_owned()),
                    Some("启动标记使用未来 schema".to_owned()),
                );
                Ok(())
            }
        }
    }

    /// 区分当前/旧版/损坏/未来 TOML 状态；超限文件与未来大整数 schema 都不能被当成损坏文件归档。
    ///
    /// @author kongweiguang
    fn classify_toml_state(
        &mut self,
        entry: &InspectionEntry,
        relative_path: &str,
    ) -> AppResult<()> {
        self.only_fresh_control = false;
        let bytes = match read_state_file(&entry.path, &entry.metadata)? {
            StateFileRead::Bytes(bytes) => bytes,
            StateFileRead::Oversized => {
                self.protected_issue(
                    "plugin_state_oversized",
                    Some(relative_path.to_owned()),
                    Some("状态文件超过 16 MiB 上限".to_owned()),
                );
                return Ok(());
            }
            StateFileRead::Invalid => {
                self.auto_issue(entry, relative_path, "plugin_corrupt_state", false);
                return Ok(());
            }
        };
        let schema = probe_toml_schema(&bytes);
        if let Some(StateSchema::Future(schema)) = schema.as_ref() {
            self.protected_issue(
                "plugin_future_schema",
                Some(relative_path.to_owned()),
                Some(format!("schema {schema}")),
            );
            return Ok(());
        }
        match store::parse_toml_state(&bytes) {
            Ok(_) => Ok(()),
            Err(_) => {
                let code = if matches!(schema, Some(StateSchema::Value(1))) {
                    "plugin_legacy_state"
                } else {
                    "plugin_corrupt_state"
                };
                self.auto_issue(entry, relative_path, code, false);
                Ok(())
            }
        }
    }

    /// 区分当前 v2 JSON、旧版 schema 1、损坏、超限与未来 JSON 状态。
    ///
    /// @author kongweiguang
    fn classify_json_state(
        &mut self,
        entry: &InspectionEntry,
        relative_path: &str,
    ) -> AppResult<()> {
        self.only_fresh_control = false;
        let bytes = match read_state_file(&entry.path, &entry.metadata)? {
            StateFileRead::Bytes(bytes) => bytes,
            StateFileRead::Oversized => {
                self.protected_issue(
                    "plugin_state_oversized",
                    Some(relative_path.to_owned()),
                    Some("状态文件超过 16 MiB 上限".to_owned()),
                );
                return Ok(());
            }
            StateFileRead::Invalid => {
                self.auto_issue(entry, relative_path, "plugin_corrupt_state", false);
                return Ok(());
            }
        };
        let schema = probe_json_schema(&bytes);
        if let Some(StateSchema::Future(schema)) = schema.as_ref() {
            self.protected_issue(
                "plugin_future_schema",
                Some(relative_path.to_owned()),
                Some(format!("schema {schema}")),
            );
            return Ok(());
        }
        match store::parse_legacy_json_v2_state(&bytes) {
            Ok(_) => Ok(()),
            Err(_) => {
                let code = if matches!(schema, Some(StateSchema::Value(1))) {
                    "plugin_legacy_state"
                } else {
                    "plugin_corrupt_state"
                };
                self.auto_issue(entry, relative_path, code, false);
                Ok(())
            }
        }
    }

    /// 恢复记录通过只读 disposition 判定自动处理或降级内置：只有 Applied/NotApplied
    /// 可证明解除死锁，分叉与旧格式无基线证据必须原样保留。
    ///
    /// @author kongweiguang
    fn classify_recovery(&mut self, entry: &InspectionEntry, relative_path: &str) -> AppResult<()> {
        self.only_fresh_control = false;
        if !entry.metadata.is_file() {
            self.protected_issue(
                "plugin_recovery_diverged",
                Some(relative_path.to_owned()),
                Some("恢复记录不是安全普通文件".to_owned()),
            );
            return Ok(());
        }
        match store::inspect_recovery_readonly_at(&self.root, &entry.path) {
            Ok(inspection) => match inspection.disposition() {
                PluginRecoveryDisposition::Applied | PluginRecoveryDisposition::NotApplied => {
                    self.auto_issue(entry, relative_path, "plugin_recovery_resolvable", true);
                    Ok(())
                }
                PluginRecoveryDisposition::Diverged | PluginRecoveryDisposition::Indeterminate => {
                    self.protected_issue(
                        "plugin_recovery_diverged",
                        Some(relative_path.to_owned()),
                        Some("恢复记录无法证明已生效或未生效".to_owned()),
                    );
                    Ok(())
                }
            },
            Err(_) => {
                self.protected_issue(
                    "plugin_recovery_diverged",
                    Some(relative_path.to_owned()),
                    Some("恢复记录无法安全解析或当前状态不可读".to_owned()),
                );
                Ok(())
            }
        }
    }

    /// 汇总分类：受保护布局稳定落在 `Current`，自动隔离残留同样不阻断维护流程。
    ///
    /// @author kongweiguang
    fn finish(self) -> PluginLayoutInspection {
        let class = if self.builtin_only_required {
            PluginLayoutClass::Current
        } else if self.only_fresh_control {
            PluginLayoutClass::Fresh
        } else {
            PluginLayoutClass::Current
        };
        let maintenance_required = !self.builtin_only_required && !self.quarantine.is_empty();
        PluginLayoutInspection {
            class,
            blockers: Vec::new(),
            notices: Vec::new(),
            issues: self.issues,
            root: self.root,
            quarantine: self.quarantine,
            builtin_only_required: self.builtin_only_required,
            maintenance_required,
        }
    }
}

/// 空或仅含全新控制项的预检结果不创建任何目录。
fn fresh_inspection(root: &Path) -> PluginLayoutInspection {
    PluginLayoutInspection {
        class: PluginLayoutClass::Fresh,
        blockers: Vec::new(),
        notices: Vec::new(),
        issues: Vec::new(),
        root: root.to_path_buf(),
        quarantine: Vec::new(),
        builtin_only_required: false,
        maintenance_required: false,
    }
}

/// 根目录本身不安全时构造单个受保护问题，保持原始目录零改动。
fn protected_inspection(root: &Path, issue: DataMigrationIssue) -> PluginLayoutInspection {
    PluginLayoutInspection {
        class: PluginLayoutClass::Current,
        blockers: Vec::new(),
        notices: Vec::new(),
        issues: vec![issue],
        root: root.to_path_buf(),
        quarantine: Vec::new(),
        builtin_only_required: true,
        maintenance_required: false,
    }
}

/// 插件目录的局部 I/O 失败只降级外部插件，不能把数据迁移预检变成整根错误。
/// 调用方保留原始 error source 到 tracing；该返回值不携带路径或目录正文。
pub(crate) fn builtin_fallback_inspection(root: &Path) -> PluginLayoutInspection {
    protected_inspection(
        root,
        DataMigrationIssue {
            code: "plugin_inspection_unavailable".to_owned(),
            subsystem: DataMigrationSubsystem::Plugins,
            impact: RecoveryImpact::FeatureUnavailable,
            relative_path: Some(layout::PLUGINS_DIRECTORY.to_owned()),
            auto_recoverable: false,
            detail: Some("插件目录暂时不可读，本次迁移仅使用内置插件能力".to_owned()),
            suggested_actions: Vec::new(),
        },
    )
}

/// Windows/macOS 的大小写不敏感文件系统上，控制文件名按 ASCII 忽略大小写比较；
/// 读取与隔离仍使用目录项返回的真实路径。
fn control_name_eq(actual: &str, expected: &str) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        actual.eq_ignore_ascii_case(expected)
    } else {
        actual == expected
    }
}

/// 系统自动生成的垃圾文件直接忽略，不参与分类、阻断或隔离。
fn is_os_junk(name: &str) -> bool {
    OS_JUNK.iter().any(|junk| control_name_eq(name, junk))
}

/// 已知旧版遗留目录必须优先于插件身份解析，避免同名普通目录被误认为插件。
fn is_legacy_residue(name: &str) -> bool {
    LEGACY_RESIDUE_DIRECTORIES
        .iter()
        .any(|legacy| control_name_eq(name, legacy))
}

/// 崩溃临时文件只识别已知 Kerminal 命名，其他普通文件走未知材料隔离。
fn is_crash_temp(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with(".tmp")
        || lower.starts_with(".plugin-recovery-stage-")
        || (lower.starts_with(".dev-reload-result.") && lower.ends_with(".tmp"))
}

/// 当前布局共享目录名单；错误类型由分类器转成可恢复或受保护分支。
fn is_known_directory(name: &str) -> bool {
    [
        layout::DATA_DIRECTORY,
        layout::LOGS_DIRECTORY,
        layout::CATALOG_CACHE_DIRECTORY,
        layout::STAGING_DIRECTORY,
        layout::TRASH_DIRECTORY,
        layout::PENDING_DIRECTORY,
    ]
    .iter()
    .any(|expected| control_name_eq(name, expected))
}

/// 按名称排序收集直接子项，保持诊断顺序稳定且绝不跟随链接读取目录。
fn list_entries(directory: &Path) -> AppResult<Vec<InspectionEntry>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory).map_err(|source| io_error("读取插件目录失败", source))?
    {
        let entry = entry.map_err(|source| io_error("读取插件目录失败", source))?;
        let path = entry.path();
        let metadata =
            fs::symlink_metadata(&path).map_err(|source| io_error("检查插件目录项失败", source))?;
        entries.push(InspectionEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            path,
            metadata,
        });
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(entries)
}

/// 状态文件读取结果必须区分“不可读/非普通文件”与“超过上限”，避免把超限未来文件误当损坏文件归档。
enum StateFileRead {
    Bytes(Vec<u8>),
    Oversized,
    Invalid,
}

/// schema 在 narrowing 到 `u32` 前先与当前代比较，覆盖 `> u32::MAX` 的未来整数。
enum StateSchema {
    Value(u32),
    Future(String),
}

/// 正整数 schema 先按 `u64` 与当前代比较；只有不超过当前代的值才允许窄化。
fn classify_schema(value: u64) -> StateSchema {
    if value > u64::from(PLUGIN_STORE_SCHEMA) {
        StateSchema::Future(value.to_string())
    } else {
        StateSchema::Value(value as u32)
    }
}

/// 以 no-follow 与字节上限安全读取状态文件；超限单独返回，绝不进入自动隔离分支。
fn read_state_file(path: &Path, metadata: &Metadata) -> AppResult<StateFileRead> {
    if !metadata.is_file() || !layout::safe_metadata(metadata) {
        return Ok(StateFileRead::Invalid);
    }
    if metadata.len() > MAX_STATE_BYTES {
        return Ok(StateFileRead::Oversized);
    }
    let file = layout::open_read_no_follow(path)
        .map_err(|source| io_error("打开插件状态文件失败", source))?;
    let opened = file
        .metadata()
        .map_err(|source| io_error("读取插件状态元数据失败", source))?;
    if !opened.is_file() || !layout::safe_metadata(&opened) {
        return Ok(StateFileRead::Invalid);
    }
    if opened.len() > MAX_STATE_BYTES {
        return Ok(StateFileRead::Oversized);
    }
    let mut bytes = Vec::new();
    file.take(MAX_STATE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| io_error("读取插件状态文件失败", source))?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Ok(StateFileRead::Oversized);
    }
    Ok(StateFileRead::Bytes(bytes))
}

/// 尽最大努力从 `state.toml` 原文提取顶层 `schema`；解析器溢出时回退到原始整数 token 扫描。
fn probe_toml_schema(bytes: &[u8]) -> Option<StateSchema> {
    let text = std::str::from_utf8(bytes).ok()?;
    if let Ok(value) = toml::from_str::<toml::Value>(text)
        && let Some(schema) = value.get("schema").and_then(toml::Value::as_integer)
    {
        if schema < 0 {
            return None;
        }
        return Some(classify_schema(schema as u64));
    }
    match store::scan_top_level_toml_integer(text, "schema") {
        Some(store::TomlIntegerToken::Value(value)) => Some(classify_schema(value)),
        Some(store::TomlIntegerToken::Overflow(raw)) => Some(StateSchema::Future(raw)),
        Some(store::TomlIntegerToken::NotInteger) | None => None,
    }
}

/// 将共享 JSON 数字分类映射为插件布局的 schema 分类。
fn map_json_schema_number(number: store::JsonSchemaNumber) -> Option<StateSchema> {
    match number {
        store::JsonSchemaNumber::Value(value) => Some(classify_schema(value)),
        store::JsonSchemaNumber::Future(raw) => Some(StateSchema::Future(raw)),
        store::JsonSchemaNumber::Invalid => None,
    }
}

/// 从旧 `state.json` 原文提取顶层 `schema`；解析失败时回退到顶层原始整数扫描。
fn probe_json_schema(bytes: &[u8]) -> Option<StateSchema> {
    match serde_json::from_slice::<serde_json::Value>(bytes) {
        Ok(value) => value
            .get("schema")
            .and_then(store::probe_json_schema_number)
            .and_then(map_json_schema_number),
        Err(_) => {
            let text = std::str::from_utf8(bytes).ok()?;
            store::scan_top_level_json_integer(text, "schema").and_then(map_json_schema_number)
        }
    }
}

/// 逐级核对并创建受控目录链，拒绝任何链接、重解析点或同名文件占位。
fn ensure_safe_directory_chain(root: &Path, segments: &[&str]) -> AppResult<PathBuf> {
    let mut current = root.to_path_buf();
    for segment in segments {
        current.push(segment);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if !metadata.is_dir() || !layout::safe_metadata(&metadata) {
                    return Err(AppError::conflict("隔离恢复目录路径不安全"));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(source) => {
                        return Err(AppError::infrastructure_with_source(
                            "创建隔离恢复目录失败",
                            source,
                        ));
                    }
                }
                let metadata = fs::symlink_metadata(&current).map_err(|source| {
                    AppError::infrastructure_with_source("检查隔离恢复目录失败", source)
                })?;
                if !metadata.is_dir() || !layout::safe_metadata(&metadata) {
                    return Err(AppError::conflict("隔离恢复目录路径不安全"));
                }
            }
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "检查隔离恢复目录失败",
                    source,
                ));
            }
        }
    }
    Ok(current)
}

/// 恢复记录必须先完整复制并同步到恢复区再删除原文件；复制失败时原文件绝不移动。
fn copy_regular_file_preserving_original(
    source: &Path,
    destination: &Path,
    metadata: &Metadata,
) -> AppResult<()> {
    if !metadata.is_file() || !layout::safe_metadata(metadata) {
        return Err(AppError::conflict("待恢复插件记录不是安全普通文件"));
    }
    let mut input = layout::open_read_no_follow(source)
        .map_err(|source| AppError::infrastructure_with_source("打开插件恢复记录失败", source))?;
    let opened = input
        .metadata()
        .map_err(|source| AppError::infrastructure_with_source("检查插件恢复记录失败", source))?;
    if !opened.is_file() || !layout::safe_metadata(&opened) || opened.len() != metadata.len() {
        return Err(AppError::conflict("插件恢复记录在复制前发生变化"));
    }
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|source| AppError::infrastructure_with_source("创建插件恢复副本失败", source))?;
    let mut buffer = [0u8; COPY_BUFFER_BYTES];
    let mut copied = 0u64;
    loop {
        let read = input.read(&mut buffer).map_err(|source| {
            AppError::infrastructure_with_source("读取插件恢复记录失败", source)
        })?;
        if read == 0 {
            break;
        }
        output.write_all(&buffer[..read]).map_err(|source| {
            AppError::infrastructure_with_source("写入插件恢复副本失败", source)
        })?;
        copied = copied.saturating_add(read as u64);
        if copied > metadata.len() {
            return Err(AppError::conflict("插件恢复记录在复制期间增长"));
        }
    }
    if copied != metadata.len() {
        return Err(AppError::conflict("插件恢复记录复制不完整"));
    }
    output
        .sync_all()
        .map_err(|source| AppError::infrastructure_with_source("同步插件恢复副本失败", source))?;
    drop(output);
    remove_file_with_parent_sync(source).map_err(|error| match error {
        AtomicCommitError::NotCommitted(source) | AtomicCommitError::CommitUnknown(source) => {
            AppError::infrastructure_with_source("移除已恢复插件记录失败", source)
        }
    })?;
    Ok(())
}

/// 将底层 I/O 错误包装为不泄露内部路径细节的 `AppError::infrastructure_with_source`。
fn io_error(message: &'static str, source: io::Error) -> AppError {
    AppError::infrastructure_with_source(message, source)
}
