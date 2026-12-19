//! 迁移状态的只读扫描与业务 planner 汇总。
//!
//! @author kongweiguang

use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

use kerminal_application::{
    AppError, AppResult,
    connections::host_types::HostConfigurationCatalog,
    data_migration::{
        DataMigrationBlocker, DataMigrationInspection, DataMigrationIssue, DataMigrationNotice,
        DataMigrationReadiness, DataMigrationSubsystem, PluginLayoutReadiness, RecoveryAction,
        RecoveryImpact, StartupDisposition,
    },
};
use serde::Deserialize;
use serde_json::Value;

use super::{
    FileEdit, agents, configuration, marker, operational_state, plugins, profile_hosts,
    recovery::QuarantineItemPlan,
    sqlite, transaction, vault, window_state,
    workspace::{
        self,
        outcome::{PlannerCompletion, PlannerOutcome},
    },
};

mod legacy_transactions;

const MAX_DOCUMENT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_STORAGE_LOCK_BYTES: u64 = 4 * 1024;

/// 预检同时携带隔离计划，供锁内迁移在写入前执行安全复制与清理。
pub(super) struct RootInspection {
    pub inspection: DataMigrationInspection,
    pub quarantine: Vec<QuarantineItemPlan>,
}

/// 已知上一契约走显式 planner，当前契约校验新增持久状态；所有检查保持无写入与无数据库连接。
/// 根目录安全与 marker 先于插件及子 planner 检查，未来格式绝不触发任何探测。
///
/// @author kongweiguang
pub(super) fn inspect_root(
    root: &Path,
    legacy_window_state: Option<&Path>,
    host_types: Option<&HostConfigurationCatalog>,
) -> AppResult<DataMigrationInspection> {
    inspect_root_detailed(root, legacy_window_state, host_types)
        .map(|root_inspection| root_inspection.inspection)
}

/// 与 inspect_root 共用同一分类路径，同时返回待执行隔离计划。
///
/// @author kongweiguang
pub(super) fn inspect_root_detailed(
    root: &Path,
    legacy_window_state: Option<&Path>,
    host_types: Option<&HostConfigurationCatalog>,
) -> AppResult<RootInspection> {
    inspect_root_inner(root, legacy_window_state, host_types, false)
        .map(|inspection| inspection.expect("非快速路径预检必须返回完整状态"))
}

/// 当前 marker 快速路径与完整预检使用同一分类逻辑；非 current / 缺失根返回 None 继续完整迁移。
///
/// @author kongweiguang
pub(super) fn inspect_current_fast_path(root: &Path) -> AppResult<Option<DataMigrationInspection>> {
    Ok(inspect_root_inner(root, None, None, true)?.map(|result| result.inspection))
}

fn inspect_root_inner(
    root: &Path,
    legacy_window_state: Option<&Path>,
    host_types: Option<&HostConfigurationCatalog>,
    require_current: bool,
) -> AppResult<Option<RootInspection>> {
    let root_metadata = match fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if require_current {
                return Ok(None);
            }
            return Ok(Some(assemble_inspection(InspectionParts {
                readiness: DataMigrationReadiness::Fresh,
                ..InspectionParts::default()
            })));
        }
        Err(_) => {
            return Ok(Some(root_protected_inspection("无法读取数据根目录")));
        }
    };
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        let detail = if root_metadata.file_type().is_symlink() {
            "数据根路径是符号链接"
        } else {
            "数据根路径不是目录"
        };
        return Ok(Some(root_protected_inspection(detail)));
    }

    let marker_details = marker::read_marker_detailed(root)?;
    if marker_details.protected_unclassifiable {
        return Ok(Some(protected_marker_inspection(marker_details.fields)));
    }
    if let marker::MarkerRead::Blocked(
        blocker @ (DataMigrationBlocker::FutureDataFormat { .. }
        | DataMigrationBlocker::FutureMigrationContract { .. }),
    ) = marker_details.state.clone()
    {
        return Ok(Some(future_marker_inspection(
            blocker,
            marker_details.fields,
        )));
    }
    if require_current && !matches!(marker_details.state, marker::MarkerRead::Current) {
        return Ok(None);
    }

    // marker 非未来代后才允许探测插件布局，避免未来根被误判成插件问题。
    let plugin = plugins::inspect_for_migration(root);
    let plugin_issues = plugin.issues();
    let plugin_layout = plugin.readiness();
    let plugin_migration = plugin.requires_migration();
    let plugin_notices = plugin.notices;
    if !plugin.blockers.is_empty() {
        return Ok(Some(assemble_inspection(InspectionParts {
            readiness: DataMigrationReadiness::Blocked,
            notices: plugin_notices,
            recovery_pending: plugin_migration,
            plugin_layout,
            blockers: plugin.blockers,
            extra_issues: plugin_issues,
            ..InspectionParts::default()
        })));
    }

    let observed_data_format = marker_details.fields.data_format;
    let observed_contract = marker_details.fields.migration_contract;
    let mut plans = Vec::new();
    let mut extra_issues = plugin_issues;
    let mut notices = plugin_notices;
    let marker_state = match marker_details.state.clone() {
        marker::MarkerRead::Blocked(blocker) => {
            append_recoverable_blocker(root, &blocker, &mut plans, &mut extra_issues);
            marker::MarkerRead::Missing
        }
        state => state,
    };

    match marker_state {
        marker::MarkerRead::Current => {
            let scan = transaction::inspect_active_journals(root)?;
            extra_issues.extend(scan.issues);
            plans.extend(scan.quarantine_plans);
            // Current 根的 `.storage-transactions/` 由运行态子系统独占，绝不能在这里扫描或隔离。
            let recovery_pending = scan.recovery_pending;
            if !recovery_pending {
                // 有效 active journal 待前滚时，所有独立 planner 扫描都让位于 resume_journal()，
                // 避免把事务正在使用的 SQLite/工作区/Vault 文件误判为损坏并提前隔离。
                // Current 根同时覆盖配置、Agent 和窗口状态，避免运行时才发现只读恢复横幅。
                extend_planner_result(
                    &mut plans,
                    &mut extra_issues,
                    &mut notices,
                    "configuration",
                    configuration::inspect_current_configuration_outcome(root, host_types),
                );
                extend_planner_result(
                    &mut plans,
                    &mut extra_issues,
                    &mut notices,
                    "agents",
                    agents::inspect_current_agents_outcome(root),
                );
                extend_planner_result(
                    &mut plans,
                    &mut extra_issues,
                    &mut notices,
                    "window_state",
                    window_state::inspect_current_window_state_outcome(root),
                );
                extend_planner_result(
                    &mut plans,
                    &mut extra_issues,
                    &mut notices,
                    "workspace",
                    workspace::validate_current_workspace_outcome(root),
                );
                extend_planner_result(
                    &mut plans,
                    &mut extra_issues,
                    &mut notices,
                    "operational_state",
                    operational_state::plan_current_operational_state_outcome(root),
                );
                extend_planner_result(
                    &mut plans,
                    &mut extra_issues,
                    &mut notices,
                    "vault",
                    vault::inspect_current_vault_outcome(root),
                );
                extend_planner_result(
                    &mut plans,
                    &mut extra_issues,
                    &mut notices,
                    "command_history",
                    sqlite::inspect_legacy_command_history_outcome(root),
                );
            }
            Ok(Some(assemble_inspection(InspectionParts {
                readiness: DataMigrationReadiness::Current,
                data_format: Some(marker::CURRENT_DATA_FORMAT),
                migration_contract: Some(marker::CURRENT_MIGRATION_CONTRACT),
                notices,
                recovery_pending: recovery_pending || plugin_migration,
                plugin_layout,
                plans,
                extra_issues,
                ..InspectionParts::default()
            })))
        }
        marker::MarkerRead::PreviousSupported(contract) => {
            let scan = transaction::inspect_journals(root)?;
            extra_issues.extend(scan.issues);
            plans.extend(scan.quarantine_plans);
            // 上一契约根同样不得扫描当前运行态独占的 `.storage-transactions/`。
            let recovery_pending = scan.recovery_pending;
            if !recovery_pending {
                extend_planner_result(
                    &mut plans,
                    &mut extra_issues,
                    &mut notices,
                    "command_history",
                    sqlite::inspect_legacy_command_history_outcome(root),
                );
                match collect_plan_outcome(root, legacy_window_state, host_types, Some(contract)) {
                    Ok(mut outcome) => {
                        let edits = std::mem::take(&mut outcome.edits);
                        extend_inspection_outcome(
                            &mut plans,
                            &mut extra_issues,
                            &mut notices,
                            outcome,
                        );
                        if let Err(blocker) = validate_edits(root, &edits) {
                            append_planning_conflict(&blocker, &mut extra_issues);
                        }
                    }
                    Err(blocker) => {
                        append_planning_conflict(&blocker, &mut extra_issues);
                    }
                }
            }
            Ok(Some(assemble_inspection(InspectionParts {
                readiness: DataMigrationReadiness::Legacy,
                data_format: Some(marker::CURRENT_DATA_FORMAT),
                migration_contract: Some(contract),
                notices,
                recovery_pending: recovery_pending || plugin_migration,
                plugin_layout,
                plans,
                extra_issues,
                ..InspectionParts::default()
            })))
        }
        marker::MarkerRead::Missing => {
            let scan = transaction::inspect_journals(root)?;
            extra_issues.extend(scan.issues);
            plans.extend(scan.quarantine_plans);
            // 只有无 marker 的旧根才允许扫描旧 storage-manifest/.storage-transactions；
            // 函数内部会跳过当前运行态独占的恢复文件，单个旧材料不可读时告警跳过。
            if let Err(error) = append_legacy_storage_recovery(root, &mut plans) {
                tracing::warn!(
                    error_code = error.public_code().as_str(),
                    message = error.public_message(),
                    "旧存储恢复材料检查失败，已跳过"
                );
            }
            let recovery_pending = scan.recovery_pending;
            if recovery_pending {
                // active journal 待前滚时绝不执行独立 SQLite 扫描，避免提前隔离事务中的库文件。
                return Ok(Some(assemble_inspection(InspectionParts {
                    readiness: DataMigrationReadiness::Legacy,
                    data_format: observed_data_format,
                    migration_contract: observed_contract,
                    notices,
                    recovery_pending: true,
                    plugin_layout,
                    plans,
                    extra_issues,
                    ..InspectionParts::default()
                })));
            }
            extend_planner_result(
                &mut plans,
                &mut extra_issues,
                &mut notices,
                "command_history",
                sqlite::inspect_legacy_command_history_outcome(root),
            );
            let entries = read_root_entries(root)?;
            let marker_plan = plans
                .iter()
                .any(|plan| plan.relative_path == Path::new(marker::MARKER_FILE_NAME));
            if entries.is_empty() {
                return Ok(Some(assemble_inspection(InspectionParts {
                    readiness: DataMigrationReadiness::Fresh,
                    data_format: observed_data_format,
                    migration_contract: observed_contract,
                    notices,
                    recovery_pending: plugin_migration,
                    plugin_layout,
                    plans,
                    extra_issues,
                    ..InspectionParts::default()
                })));
            }
            let has_signature = has_kerminal_signature(root, &entries, plugin_layout)?;
            let known_root = has_signature || marker_plan || has_kerminal_recovery_history(root)?;
            if !known_root {
                return Ok(Some(unknown_non_empty_root_inspection()));
            }
            if !has_signature {
                // 损坏 marker 或历史恢复目录证明归属，但没有其它旧数据时按新根初始化。
                return Ok(Some(assemble_inspection(InspectionParts {
                    readiness: DataMigrationReadiness::Fresh,
                    data_format: observed_data_format,
                    migration_contract: observed_contract,
                    notices,
                    recovery_pending: plugin_migration,
                    plugin_layout,
                    plans,
                    extra_issues,
                    ..InspectionParts::default()
                })));
            }
            match collect_plan_outcome(root, legacy_window_state, host_types, None) {
                Ok(mut outcome) => {
                    let edits = std::mem::take(&mut outcome.edits);
                    extend_inspection_outcome(&mut plans, &mut extra_issues, &mut notices, outcome);
                    if let Err(blocker) = validate_edits(root, &edits) {
                        append_planning_conflict(&blocker, &mut extra_issues);
                    }
                }
                Err(blocker) => {
                    append_planning_conflict(&blocker, &mut extra_issues);
                }
            }
            Ok(Some(assemble_inspection(InspectionParts {
                readiness: DataMigrationReadiness::Legacy,
                data_format: observed_data_format,
                migration_contract: observed_contract,
                notices,
                recovery_pending: plugin_migration,
                plugin_layout,
                plans,
                extra_issues,
                ..InspectionParts::default()
            })))
        }
        marker::MarkerRead::Blocked(_) => unreachable!("future 与旧控状态已在上方分流"),
    }
}

/// 合并各业务 planner 的变更；按已完成契约区分首次拆分与后续升级。
/// 日志只含公开错误码和受控文案，阻断项 DTO 保持原有兼容格式。
/// @author kongweiguang
#[allow(dead_code)]
pub(super) fn collect_plan(
    root: &Path,
    legacy_window_state: Option<&Path>,
    host_types: Option<&HostConfigurationCatalog>,
    source_contract: Option<u32>,
) -> Result<Vec<FileEdit>, DataMigrationBlocker> {
    let outcome = collect_plan_outcome(root, legacy_window_state, host_types, source_contract)?;
    if outcome.completion != PlannerCompletion::Complete {
        // 兼容入口没有批次元数据，不能把 Deferred/BatchRequired 的部分编辑交给旧调用方提交。
        return Err(DataMigrationBlocker::ConfigurationNotMigratable);
    }
    Ok(outcome.edits)
}

/// 事务提交需要完整的完成度与 Agent 批次元数据，不能只提取 edits 后丢失未收敛信号。
pub(super) fn collect_plan_detailed(
    root: &Path,
    legacy_window_state: Option<&Path>,
    host_types: Option<&HostConfigurationCatalog>,
    source_contract: Option<u32>,
) -> Result<PlannerOutcome, DataMigrationBlocker> {
    collect_plan_outcome(root, legacy_window_state, host_types, source_contract)
}

/// 与正式规划共用同一汇聚逻辑，允许事务测试在指定 planner 边界注入可恢复故障。
pub(super) fn collect_plan_detailed_with<F>(
    root: &Path,
    legacy_window_state: Option<&Path>,
    host_types: Option<&HostConfigurationCatalog>,
    source_contract: Option<u32>,
    fault: &F,
) -> Result<PlannerOutcome, DataMigrationBlocker>
where
    F: Fn(&'static str) -> Option<AppError> + ?Sized,
{
    collect_plan_outcome_with(
        root,
        legacy_window_state,
        host_types,
        source_contract,
        fault,
    )
}

/// 收集全部子 planner 的编辑、隔离计划与问题；关键 planner 失败必须留下 Deferred，
/// 不能在丢失未迁移输入的情况下把根提升为最终 Current。
///
/// @author kongweiguang
fn collect_plan_outcome(
    root: &Path,
    legacy_window_state: Option<&Path>,
    host_types: Option<&HostConfigurationCatalog>,
    source_contract: Option<u32>,
) -> Result<PlannerOutcome, DataMigrationBlocker> {
    collect_plan_outcome_with(
        root,
        legacy_window_state,
        host_types,
        source_contract,
        &|_: &'static str| None,
    )
}

/// planner 故障注入只改变结果来源，正式调用传入恒为 None 的闭包。
fn collect_plan_outcome_with<F>(
    root: &Path,
    legacy_window_state: Option<&Path>,
    host_types: Option<&HostConfigurationCatalog>,
    source_contract: Option<u32>,
    fault: &F,
) -> Result<PlannerOutcome, DataMigrationBlocker>
where
    F: Fn(&'static str) -> Option<AppError> + ?Sized,
{
    let mut combined = PlannerOutcome::new();
    let mut vault_outcome = vault::plan_vault_migration_outcome(root).map_err(|_| {
        DataMigrationBlocker::ManagedDataInvalid {
            relative_path: "secrets/vault.toml".to_owned(),
        }
    })?;
    // 损坏 vault 与配套 key 必须在本轮先完成验证备份隔离；否则 profile host 环境密封
    // 会读取损坏密文或与隔离计划产生同一路径的 CAS 冲突。
    if vault_outcome.has_quarantine() || vault_outcome.completion != PlannerCompletion::Complete {
        return Ok(vault_outcome);
    }
    let mut vault_edits = std::mem::take(&mut vault_outcome.edits);
    combined.extend(vault_outcome);

    let mapping: std::collections::BTreeMap<String, String> =
        match profile_hosts::plan_profile_hosts_outcome(
            root,
            root,
            &mut vault_edits,
            &Default::default(),
            profile_hosts::ProfileHostMode::InPlace {
                create_missing: source_contract
                    .is_none_or(|contract| contract < marker::PROFILE_HOST_SPLIT_CONTRACT),
            },
        ) {
            Ok(plan) => {
                combined.extend(plan.outcome);
                plan.mapping
            }
            Err(error) => {
                if combined.has_quarantine() {
                    extend_critical_planner_result(
                        &mut combined,
                        "profile_hosts",
                        DataMigrationSubsystem::Configuration,
                        Err(error),
                    );
                    return Ok(combined);
                }
                warn_planner_failure("profile_hosts", &error);
                return Err(DataMigrationBlocker::ConfigurationNotMigratable);
            }
        };

    let configuration_result = match fault("configuration") {
        Some(error) => Err(error),
        None => configuration::plan_configuration_migration_outcome(root, host_types),
    };
    extend_critical_planner_result(
        &mut combined,
        "configuration",
        DataMigrationSubsystem::Configuration,
        configuration_result,
    );
    let agent_result = match fault("agent_workspace") {
        Some(error) => Err(error),
        None => agents::plan_agent_migration_with_profiles_outcome(root, &mapping),
    };
    extend_critical_planner_result(
        &mut combined,
        "agent_workspace",
        DataMigrationSubsystem::Agents,
        agent_result,
    );
    let workspace_result = match fault("workspace") {
        Some(error) => Err(error),
        None => workspace::plan_workspace_migration_outcome(root, &mapping),
    };
    extend_critical_planner_result(
        &mut combined,
        "workspace",
        DataMigrationSubsystem::Workspace,
        workspace_result,
    );
    let window_state_result = match fault("window_state") {
        Some(error) => Err(error),
        None => window_state::plan_window_state_migration_outcome(root, legacy_window_state),
    };
    extend_critical_planner_result(
        &mut combined,
        "window_state",
        DataMigrationSubsystem::WindowState,
        window_state_result,
    );
    let operational_state_result = match fault("operational_state") {
        Some(error) => Err(error),
        None => operational_state::plan_operational_state_migration_outcome(root),
    };
    extend_critical_planner_result(
        &mut combined,
        "operational_state",
        DataMigrationSubsystem::OperationalState,
        operational_state_result,
    );
    combined.edits.extend(vault_edits);
    // 契约 5 彻底移除旧版 Git CLI 同步；若根目录仍存在历史 `.git/`，保留其原样不删除，
    // 仅生成确定性一次性过渡提示文件供新版同步界面引导用户重新配置。
    if path_exists_without_following(&root.join(".git")).unwrap_or(false)
        && !path_exists_without_following(&root.join("sync/legacy-git-notice.json")).unwrap_or(true)
    {
        combined.push_edit(FileEdit {
            relative_path: std::path::PathBuf::from("sync/legacy-git-notice.json"),
            before: None,
            after: br#"{"schemaVersion":1,"detectedAt":"migrated-to-e2ee-sync","dismissed":false}"#
                .to_vec(),
        });
    }
    combined.dedup_quarantine();
    Ok(combined)
}

/// 关键 planner 的 Err 不能只记录日志后丢失；统一保留可重试问题并将完成度降为 Deferred。
fn extend_critical_planner_result(
    combined: &mut PlannerOutcome,
    stage: &'static str,
    subsystem: DataMigrationSubsystem,
    result: AppResult<PlannerOutcome>,
) {
    match result {
        Ok(outcome) => combined.extend(outcome),
        Err(error) => {
            warn_planner_failure(stage, &error);
            combined.push_issue(
                "planner_deferred",
                subsystem,
                RecoveryImpact::Notice,
                None,
                Some(format!("{stage} 规划失败，已保留旧格式标记，可重试")),
            );
            combined.require_completion(PlannerCompletion::Deferred);
        }
    }
}

/// 将子 planner 结果并入当前预检，按规范化路径去重隔离项并保留全部问题/提示。
fn extend_inspection_outcome(
    plans: &mut Vec<QuarantineItemPlan>,
    extra_issues: &mut Vec<DataMigrationIssue>,
    notices: &mut Vec<DataMigrationNotice>,
    mut outcome: PlannerOutcome,
) {
    outcome.dedup_quarantine();
    for plan in outcome.quarantine {
        let key = plan.relative_path.to_string_lossy().replace('\\', "/");
        if plans
            .iter()
            .all(|existing| existing.relative_path.to_string_lossy().replace('\\', "/") != key)
        {
            plans.push(plan);
        }
    }
    extra_issues.extend(outcome.issues);
    for notice in outcome.notices {
        if !notices.contains(&notice) {
            notices.push(notice);
        }
    }
}

/// 将一次子 planner 调用并入预检；局部失败只告警跳过，不把整个预检变成错误。
fn extend_planner_result(
    plans: &mut Vec<QuarantineItemPlan>,
    extra_issues: &mut Vec<DataMigrationIssue>,
    notices: &mut Vec<DataMigrationNotice>,
    stage: &'static str,
    result: AppResult<PlannerOutcome>,
) {
    match result {
        Ok(outcome) => extend_inspection_outcome(plans, extra_issues, notices, outcome),
        Err(error) => warn_planner_failure(stage, &error),
    }
}

/// 子 planner 的局部失败只记录受控告警并跳过，不回显用户路径或配置正文。
fn warn_planner_failure(stage: &'static str, error: &AppError) {
    tracing::warn!(
        stage,
        error_code = error.public_code().as_str(),
        message = error.public_message(),
        "数据迁移子模块规划失败，已局部跳过"
    );
}
/// 仅允许受控配置与稳定运行定义；旧转发摘要作为原文 CAS/备份项，不能被修改。
pub(super) fn validate_edits(root: &Path, edits: &[FileEdit]) -> Result<(), DataMigrationBlocker> {
    let mut seen = std::collections::BTreeSet::new();
    for edit in edits {
        validate_edit(root, edit, &mut seen)?;
    }
    Ok(())
}

/// 单个编辑的路径白名单、去重与 before 状态核验。
fn validate_edit(
    root: &Path,
    edit: &FileEdit,
    seen: &mut std::collections::BTreeSet<String>,
) -> Result<(), DataMigrationBlocker> {
    let path = &edit.relative_path;
    let normalized = path.to_string_lossy().replace('\\', "/");
    let safe_components = path
        .components()
        .all(|part| matches!(part, Component::Normal(_)));
    let agent_path = Path::new(&normalized);
    let agent_parts = agent_path.components().collect::<Vec<_>>();
    let agent_shape = match agent_parts.as_slice() {
        [
            Component::Normal(agents),
            Component::Normal(sessions),
            Component::Normal(id),
            Component::Normal(file),
        ] if agents.to_str() == Some("agents")
            && sessions.to_str() == Some("sessions")
            && !id.is_empty() =>
        {
            matches!(file.to_str(), Some("session.toml" | "provider.toml"))
        }
        [
            Component::Normal(agents),
            Component::Normal(sessions),
            Component::Normal(id),
            Component::Normal(context),
            Component::Normal(file),
        ] if agents.to_str() == Some("agents")
            && sessions.to_str() == Some("sessions")
            && context.to_str() == Some("context")
            && !id.is_empty() =>
        {
            matches!(
                file.to_str(),
                Some("mcp-endpoint.json" | "target-binding.json" | "terminal-snapshot.json")
            )
        }
        _ => false,
    };
    let config_path = match agent_parts.as_slice() {
        [Component::Normal(directory), Component::Normal(file)]
            if matches!(
                directory.to_str(),
                Some("profiles" | "hosts" | "snippets" | "workflows")
            ) =>
        {
            file.to_str().is_some_and(|name| {
                name.ends_with(".toml") && name != ".toml" && name != "groups.toml"
            })
        }
        _ => false,
    };
    let allowed = config_path
        || normalized == "settings.toml"
        || normalized == "hosts/groups.toml"
        || normalized == "secrets/vault.toml"
        || normalized == "secrets/vault-key.toml" && edit.before.is_none()
        || normalized == "kerminal-config.md"
        || normalized == marker::MARKER_FILE_NAME
        || agent_shape
        || normalized == "workspace/session.json"
        || normalized == "window-state.json";
    let allowed = allowed
        || normalized == "data/port-forwards/definitions.json"
        || normalized == "sync/legacy-git-notice.json"
        || (normalized == operational_state::LEGACY_FORWARDS
            && edit.before.as_deref() == Some(edit.after.as_slice()));
    if !safe_components
        || !allowed
        || !edit_path_is_safe(root, path, edit.before.as_deref())
        || !seen.insert(normalized.clone())
    {
        return Err(DataMigrationBlocker::ManagedDataInvalid {
            relative_path: safe_relative_path(&normalized)
                .unwrap_or_else(|| "managed-path".to_owned()),
        });
    }
    Ok(())
}

/// 插件目录在主机配置扫描前冻结，因此新根可能先有插件状态，再进入数据格式初始化。
/// 只有通过插件布局分类的状态才构成签名，不能把任意同名文件当成受管数据放行。
fn has_kerminal_signature(
    root: &Path,
    entries: &[String],
    plugin_layout: PluginLayoutReadiness,
) -> AppResult<bool> {
    // Fresh/Current/Legacy/RecoveryPending 都由分类器确认属于受管根；RecoveryPending
    // 覆盖“插件迁移已完成、数据 marker 尚未写出”的中断窗口，否则收尾永远无法执行。
    if entries == ["plugins"] && plugin_layout != PluginLayoutReadiness::Blocked {
        return Ok(true);
    }
    for name in [
        "settings.toml",
        "storage-manifest.toml",
        ".storage-transactions",
        ".kerminal-migration",
        "logs",
        "agents",
        "sync",
        "window-state.json",
        "kerminal-config.md",
        "backups",
        "plugins",
    ] {
        if entries.iter().any(|entry| entry == name) {
            return Ok(true);
        }
    }
    for (directory, suffix) in [
        ("profiles", ".toml"),
        ("hosts", ".toml"),
        ("snippets", ".toml"),
        ("workflows", ".toml"),
    ] {
        let path = root.join(directory);
        if directory_has_matching_file(&path, suffix)? {
            return Ok(true);
        }
    }
    for name in [
        "workspace/session.json",
        "data/command.sqlite",
        "secrets/vault.toml",
        "secrets/vault-key.toml",
        operational_state::LEGACY_FORWARDS,
        "data/port-forwards/definitions.json",
        "data/transfer-recovery.json",
    ] {
        if path_exists_without_following(&root.join(name))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 恢复目录的存在本身即 Kerminal 归属证据；损坏 marker 被隔离后仍不能把
/// 原根误判为陌生目录，避免隔离动作反而触发根保护。
fn has_kerminal_recovery_history(root: &Path) -> AppResult<bool> {
    Ok(matches!(
        std::fs::symlink_metadata(root.join(".kerminal-recovery")),
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink()
    ))
}

/// 仅忽略崩溃遗留的无关联 staging 文件；其它未知用户材料仍参与根归属判定。
fn is_orphan_staging_residue(name: &str) -> bool {
    name.strip_prefix(".kerminal-quarantine-")
        .and_then(|rest| rest.strip_suffix(".staging"))
        .is_some_and(|id| !id.is_empty())
}

/// 当前运行态独占的 `.storage-transactions/` 条目；无 marker 旧根扫描时必须原样保留。
pub(super) fn is_always_preserved_runtime_entry(name: &str) -> bool {
    matches!(
        name,
        "sync-apply.json"
            | "local-host-environment.json"
            | "local-host-operation.lock"
            | "snippet-import"
    )
}

/// 结构上合法的当前 profile-default/host-group journal 交还给所属运行态完成恢复，不进入旧事务隔离。
fn is_structurally_valid_current_journal(relative: &str, bytes: &[u8]) -> bool {
    if relative.ends_with("profile-default.json") {
        return is_valid_current_profile_default(bytes);
    }
    if relative.ends_with("host-group.json") {
        return is_valid_current_host_group(bytes);
    }
    false
}

/// 只做当前 profile journal 的结构与路径检查，不执行其中的恢复编辑。
fn is_valid_current_profile_default(bytes: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    if object.get("schema_version").and_then(Value::as_u64) != Some(1) {
        return false;
    }
    let Some(entries) = object.get("entries").and_then(Value::as_array) else {
        return false;
    };
    if entries.is_empty() {
        return false;
    }
    entries.iter().all(|entry| {
        let Some(entry) = entry.as_object() else {
            return false;
        };
        let Some(path) = entry.get("relative_path").and_then(Value::as_str) else {
            return false;
        };
        let Some(revision) = entry.get("before_revision").and_then(Value::as_str) else {
            return false;
        };
        let Some(after) = entry.get("after_source").and_then(Value::as_str) else {
            return false;
        };
        is_safe_profile_journal_path(path)
            && is_sha256_hex_lower(revision)
            && toml::from_str::<toml::Value>(after).is_ok()
    })
}

/// 只做当前 host-group journal 的操作摘要、路径和 TOML 结构检查。
fn is_valid_current_host_group(bytes: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    if object.get("schema_version").and_then(Value::as_u64) != Some(1) {
        return false;
    }
    let Some(operation) = object.get("operation").and_then(Value::as_object) else {
        return false;
    };
    let deleted_ok = operation
        .get("deleted_group_id")
        .and_then(Value::as_str)
        .is_some_and(is_safe_group_id);
    let destination_ok = match operation.get("destination_group_id") {
        None | Some(Value::Null) => true,
        Some(Value::String(value)) => is_safe_group_id(value),
        _ => false,
    };
    let delete_hosts_ok = matches!(operation.get("delete_hosts"), None | Some(Value::Bool(_)));
    if !deleted_ok || !destination_ok || !delete_hosts_ok {
        return false;
    }
    let Some(entries) = object.get("entries").and_then(Value::as_array) else {
        return false;
    };
    if entries.is_empty() {
        return false;
    }
    entries.iter().all(|entry| {
        let Some(entry) = entry.as_object() else {
            return false;
        };
        let Some(path) = entry.get("relative_path").and_then(Value::as_str) else {
            return false;
        };
        let Some(revision) = entry.get("before_revision").and_then(Value::as_str) else {
            return false;
        };
        let after_ok = match entry.get("after_source") {
            None | Some(Value::Null) => true,
            Some(Value::String(source)) => toml::from_str::<toml::Value>(source).is_ok(),
            _ => false,
        };
        is_safe_host_journal_path(path) && is_sha256_hex_lower(revision) && after_ok
    })
}

/// profile 恢复项只能指向 profiles 下的单层 TOML 文件。
fn is_safe_profile_journal_path(path: &str) -> bool {
    path.strip_prefix("profiles/")
        .and_then(|value| value.strip_suffix(".toml"))
        .is_some_and(|id| !id.is_empty() && !id.contains(['/', '\\']))
}

/// host 恢复项只能指向 hosts 下的单层 TOML 或固定 groups 文档。
fn is_safe_host_journal_path(path: &str) -> bool {
    path == "hosts/groups.toml"
        || path
            .strip_prefix("hosts/")
            .and_then(|value| value.strip_suffix(".toml"))
            .is_some_and(|id| !id.is_empty() && !id.contains(['/', '\\']))
}

/// 分组 ID 使用配置文件名同款字符集，拒绝路径分隔与父目录语义。
fn is_safe_group_id(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
}

/// 当前 journal 的 revision 必须是小写 64 位 SHA-256 十六进制。
fn is_sha256_hex_lower(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 旧 manifest 与 `.storage-transactions/*` 损坏/未完成时转为隔离计划，绝不阻断启动。
///
/// @author kongweiguang
fn append_legacy_storage_recovery(
    root: &Path,
    plans: &mut Vec<QuarantineItemPlan>,
) -> AppResult<()> {
    let manifest = inspect_old_manifest(root, plans)?;
    inspect_old_storage_transactions(root, manifest.as_ref(), plans)
}

/// `storage-manifest.toml` 是旧恢复证据；损坏或未完成时与旧事务控制材料一起隔离。
fn inspect_old_manifest(
    root: &Path,
    plans: &mut Vec<QuarantineItemPlan>,
) -> AppResult<Option<OldStorageManifest>> {
    let relative = Path::new("storage-manifest.toml");
    let path = root.join(relative);
    // 超大普通文件是可验证隔离的旧数据，不能因读取上限把整个启动预检变成 Err。
    // 链接、非普通文件和元数据 I/O 错误仍走原有 fail-closed 路径，绝不伪装成可安全读取。
    match fs::symlink_metadata(&path) {
        Ok(metadata)
            if metadata.is_file()
                && !metadata.file_type().is_symlink()
                && metadata.len() > MAX_DOCUMENT_BYTES =>
        {
            plans.push(legacy_plan(
                "storage-manifest.toml",
                "corrupt_legacy_transaction",
                Some("旧存储事务清单超过安全读取上限".to_owned()),
            ));
            return Ok(None);
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "检查旧存储事务清单失败",
                source,
            ));
        }
    }
    let Some(bytes) = read_optional_regular_file(root, relative, MAX_DOCUMENT_BYTES)? else {
        return Ok(None);
    };
    let parsed = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|source| toml::from_str::<OldStorageManifest>(source).ok());
    let Some(manifest) = parsed else {
        plans.push(legacy_plan(
            "storage-manifest.toml",
            "corrupt_legacy_transaction",
            Some("旧存储事务清单无法解析".to_owned()),
        ));
        return Ok(None);
    };
    let malformed = manifest.change_sets.iter().any(|change| {
        change.id.trim().is_empty()
            || change.started_at.trim().is_empty()
            || !matches!(
                change.status.as_str(),
                "started" | "applied" | "failed" | "repaired"
            )
    });
    if malformed {
        plans.push(legacy_plan(
            "storage-manifest.toml",
            "corrupt_legacy_transaction",
            Some("旧存储事务清单字段不完整".to_owned()),
        ));
        return Ok(None);
    }
    if manifest.schema_version != 1
        || manifest.active_change_set_id.is_some()
        || manifest.repair_state.is_some()
        || manifest
            .change_sets
            .iter()
            .any(|change| matches!(change.status.as_str(), "started" | "failed"))
    {
        plans.push(legacy_plan(
            "storage-manifest.toml",
            "pending_legacy_transaction",
            Some("旧存储事务清单仍有未完成状态".to_owned()),
        ));
    }
    Ok(Some(manifest))
}

/// 活动旧 journal 与未完成存档先备份隔离，有效终态历史存档保持原样不重放。
fn inspect_old_storage_transactions(
    root: &Path,
    manifest: Option<&OldStorageManifest>,
    plans: &mut Vec<QuarantineItemPlan>,
) -> AppResult<()> {
    for relative in [
        ".storage-transactions/profile-default.json",
        ".storage-transactions/host-group.json",
    ] {
        let bytes = match read_optional_regular_file(root, Path::new(relative), MAX_DOCUMENT_BYTES)
        {
            Ok(Some(bytes)) => bytes,
            Ok(None) => continue,
            // 无法安全读取的当前运行态控制路径宁可保留现场，也不能让 inspect 返回未分类错误。
            Err(_) => continue,
        };
        if is_structurally_valid_current_journal(relative, &bytes) {
            continue;
        }
        let valid = if relative.ends_with("profile-default.json") {
            serde_json::from_slice::<OldProfileJournal>(&bytes).is_ok_and(|journal| {
                journal.schema_version == 1
                    && !journal.entries.is_empty()
                    && journal.entries.iter().all(valid_old_journal_entry)
            })
        } else {
            serde_json::from_slice::<OldHostGroupJournal>(&bytes).is_ok_and(|journal| {
                journal.schema_version == 1
                    && !journal.operation.deleted_group_id.is_empty()
                    && !journal.entries.is_empty()
                    && journal
                        .operation
                        .destination_group_id
                        .as_deref()
                        .is_none_or(|id| !id.is_empty())
                    && journal.entries.iter().all(valid_old_journal_entry)
            })
        };
        plans.push(legacy_plan(
            relative,
            if valid {
                "pending_legacy_transaction"
            } else {
                "corrupt_legacy_transaction"
            },
            None,
        ));
    }
    let transactions = root.join(".storage-transactions");
    if path_exists_without_following(&transactions)? {
        let metadata =
            fs::symlink_metadata(&transactions).map_err(io_error("读取旧事务目录失败"))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            plans.push(legacy_plan(
                ".storage-transactions",
                "corrupt_legacy_transaction",
                Some("旧事务目录不是普通目录".to_owned()),
            ));
        } else {
            legacy_transactions::inspect_archives(root, manifest, plans)?;
        }
    }
    Ok(())
}

/// 构造旧事务相关隔离计划，统一子系统、影响级别与移除语义。
fn legacy_plan(
    relative_path: &str,
    reason_code: &str,
    detail: Option<String>,
) -> QuarantineItemPlan {
    QuarantineItemPlan {
        subsystem: DataMigrationSubsystem::LegacyTransaction,
        relative_path: PathBuf::from(relative_path),
        reason_code: reason_code.to_owned(),
        impact: RecoveryImpact::Notice,
        detail,
        remove_after_backup: true,
    }
}

/// 根目录入口只列出一层名称用于识别；不递归读取 transcript、vendor 或用户自定义目录。
fn read_root_entries(root: &Path) -> AppResult<Vec<String>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(root).map_err(io_error("读取用户数据根目录失败"))? {
        let item = item.map_err(io_error("读取用户数据根目录失败"))?;
        let name = item.file_name().to_string_lossy().into_owned();
        if matches!(
            name.as_str(),
            ".kerminal-recovery" | ".DS_Store" | "Thumbs.db" | "desktop.ini"
        ) {
            continue;
        }
        if name == ".storage.lock" && is_valid_storage_lock(root)? {
            continue;
        }
        if name == ".kerminal-migration" && is_empty_migration_directory(root)? {
            continue;
        }
        if is_orphan_staging_residue(&name) {
            continue;
        }
        entries.push(name);
    }
    Ok(entries)
}

/// 只把符合当前锁 schema 的普通锁文件视为控制元数据，避免任意同名用户文件被忽略。
fn is_valid_storage_lock(root: &Path) -> AppResult<bool> {
    let Some(bytes) =
        read_optional_regular_file(root, Path::new(".storage.lock"), MAX_STORAGE_LOCK_BYTES)?
    else {
        return Ok(false);
    };
    let parsed = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|source| toml::from_str::<StorageLockDocument>(source).ok());
    Ok(parsed.is_some_and(|lock| {
        lock.schema_version == 1
            && lock.pid > 0
            && lock.process_started_at_unix_seconds > 0
            && lock.created_at_unix_ms > 0
            && uuid::Uuid::parse_str(&lock.nonce).is_ok()
    }))
}

/// 空的迁移控制目录可留在Fresh根中重试；存在任何内容时交由journal scanner阻断。
fn is_empty_migration_directory(root: &Path) -> AppResult<bool> {
    let path = root.join(".kerminal-migration");
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => return Err(io_error("检查迁移控制目录失败")(source)),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Ok(false);
    }
    let mut entries = fs::read_dir(path).map_err(io_error("读取迁移控制目录失败"))?;
    match entries.next() {
        None => Ok(true),
        Some(Ok(_)) => Ok(false),
        Some(Err(source)) => Err(io_error("读取迁移控制目录失败")(source)),
    }
}

/// 在目标目录中只检查普通一层 TOML 文件，便于既有配置类别成为 legacy 根签名。
fn directory_has_matching_file(directory: &Path, suffix: &str) -> AppResult<bool> {
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "读取配置目录失败",
                source,
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Ok(false);
    }
    for entry in fs::read_dir(directory).map_err(io_error("读取配置目录失败"))? {
        let entry = entry.map_err(io_error("读取配置目录失败"))?;
        let item_meta = entry.metadata().map_err(io_error("读取配置目录失败"))?;
        if item_meta.is_file() && entry.file_name().to_string_lossy().ends_with(suffix) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 只读取普通 managed 文件；`None` 表示末端缺失，链接、目录和超大文件均拒绝。
pub(super) fn read_optional_regular_file(
    root: &Path,
    relative: &Path,
    max_bytes: u64,
) -> AppResult<Option<Vec<u8>>> {
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(AppError::invalid("迁移预检路径无效"));
    }
    let mut current = root.to_path_buf();
    let parts = relative.components().collect::<Vec<_>>();
    for (index, part) in parts.iter().enumerate() {
        current.push(part.as_os_str());
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "读取迁移预检文件失败",
                    source,
                ));
            }
        };
        let is_last = index + 1 == parts.len();
        if metadata.file_type().is_symlink()
            || if is_last {
                !metadata.is_file() || metadata.len() > max_bytes
            } else {
                !metadata.is_dir()
            }
        {
            return Err(AppError::conflict("迁移预检路径包含链接或非普通文件"));
        }
    }
    fs::read(current)
        .map(Some)
        .map_err(|source| AppError::infrastructure_with_source("读取迁移预检文件失败", source))
}

/// 对末端作不跟随链接的存在性检查，供只读状态判定调用。
fn path_exists_without_following(path: &Path) -> AppResult<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(AppError::infrastructure_with_source(
            "检查迁移路径失败",
            source,
        )),
    }
}

/// 结构化旧 manifest 与两个旧 journal DTO；缺失 Option 字段按 serde 默认语义接受。
#[derive(Deserialize)]
struct OldStorageManifest {
    schema_version: u32,
    active_change_set_id: Option<String>,
    repair_state: Option<serde_json::Value>,
    change_sets: Vec<OldManifestChangeSet>,
}

#[derive(Deserialize)]
struct OldManifestChangeSet {
    id: String,
    status: String,
    started_at: String,
    completed_at: Option<String>,
    #[serde(default)]
    touched_files: Vec<String>,
}

/// 与存储协调器当前 schema v1 对齐，只用于根目录枚举时识别其保留锁文件。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StorageLockDocument {
    schema_version: u32,
    pid: u32,
    process_started_at_unix_seconds: u64,
    created_at_unix_ms: u64,
    nonce: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OldProfileJournal {
    schema_version: u32,
    entries: Vec<OldJournalEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OldHostGroupJournal {
    schema_version: u32,
    operation: OldHostGroupOperation,
    entries: Vec<OldJournalEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OldHostGroupOperation {
    deleted_group_id: String,
    destination_group_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OldJournalEntry {
    relative_path: String,
    before_revision: String,
    after_source: String,
}

/// 统一装配预检与隔离计划的内部字段。
struct InspectionParts {
    readiness: DataMigrationReadiness,
    data_format: Option<u32>,
    migration_contract: Option<u32>,
    blockers: Vec<DataMigrationBlocker>,
    extra_issues: Vec<DataMigrationIssue>,
    notices: Vec<DataMigrationNotice>,
    recovery_pending: bool,
    plugin_layout: PluginLayoutReadiness,
    plans: Vec<QuarantineItemPlan>,
}

impl Default for InspectionParts {
    /// 默认按 Fresh / 无问题构造，可靠地配合结构体更新语法避免遗漏字段。
    fn default() -> Self {
        Self {
            readiness: DataMigrationReadiness::Fresh,
            data_format: None,
            migration_contract: None,
            blockers: Vec::new(),
            extra_issues: Vec::new(),
            notices: Vec::new(),
            recovery_pending: false,
            plugin_layout: PluginLayoutReadiness::Fresh,
            plans: Vec::new(),
        }
    }
}

/// 所有局部异常都映射成结构化 issue；只有根保护与未来格式保持 RecoveryRequired。
fn assemble_inspection(parts: InspectionParts) -> RootInspection {
    let mut issues = Vec::new();
    for blocker in &parts.blockers {
        issues.push(issue_for_blocker(blocker));
    }
    issues.extend(parts.extra_issues);
    for plan in &parts.plans {
        issues.push(issue_for_plan(plan));
    }
    let root_protected = issues
        .iter()
        .any(|issue| issue.impact == RecoveryImpact::RootProtected)
        || parts.blockers.iter().any(blocker_is_root_protected);
    let has_pending_work = parts.recovery_pending
        || !parts.plans.is_empty()
        || !parts.blockers.is_empty()
        || parts.plugin_layout == PluginLayoutReadiness::Blocked
        || parts.readiness != DataMigrationReadiness::Current;
    let disposition = if root_protected {
        StartupDisposition::RecoveryRequired
    } else if has_pending_work {
        StartupDisposition::MaintenanceRequired
    } else {
        StartupDisposition::Ready
    };
    let available_actions = match disposition {
        StartupDisposition::RecoveryRequired => recovery_root_actions(),
        StartupDisposition::MaintenanceRequired => maintenance_actions(),
        StartupDisposition::Ready => Vec::new(),
    };
    RootInspection {
        inspection: DataMigrationInspection {
            readiness: parts.readiness,
            data_format: parts.data_format,
            migration_contract: parts.migration_contract,
            blockers: parts.blockers,
            notices: parts.notices,
            recovery_pending: parts.recovery_pending,
            plugin_layout: parts.plugin_layout,
            disposition,
            issues,
            available_actions,
        },
        quarantine: parts.plans,
    }
}

/// 根目录受保护信号的唯一分类来源，与 `effective_disposition` 保持同一安全底线。
fn blocker_is_root_protected(blocker: &DataMigrationBlocker) -> bool {
    matches!(
        blocker,
        DataMigrationBlocker::UnknownNonEmptyRoot
            | DataMigrationBlocker::FutureDataFormat { .. }
            | DataMigrationBlocker::FutureMigrationContract { .. }
    )
}

/// 非空且无法确认归属 Kerminal 的陌生目录保留现场并进入恢复窗口。
fn unknown_non_empty_root_inspection() -> RootInspection {
    root_protected_inspection("数据根目录非空且无法确认归属 Kerminal，原文件已保留")
}

/// 物理根保护统一进入恢复窗口，同时保留兼容的 UnknownNonEmptyRoot 阻断字段。
fn root_protected_inspection(detail: &str) -> RootInspection {
    let actions = recovery_root_actions();
    let issue = DataMigrationIssue {
        code: "unknown_non_empty_root".to_owned(),
        subsystem: DataMigrationSubsystem::Root,
        impact: RecoveryImpact::RootProtected,
        relative_path: None,
        auto_recoverable: false,
        detail: Some(detail.to_owned()),
        suggested_actions: actions.clone(),
    };
    RootInspection {
        inspection: DataMigrationInspection {
            readiness: DataMigrationReadiness::Blocked,
            data_format: None,
            migration_contract: None,
            blockers: vec![DataMigrationBlocker::UnknownNonEmptyRoot],
            notices: Vec::new(),
            recovery_pending: false,
            plugin_layout: PluginLayoutReadiness::Fresh,
            disposition: StartupDisposition::RecoveryRequired,
            issues: vec![issue],
            available_actions: actions,
        },
        quarantine: Vec::new(),
    }
}

/// 未来数据代或未来契约进入恢复窗口，并保留探测到的版本供降级决策展示。
fn future_marker_inspection(
    blocker: DataMigrationBlocker,
    fields: marker::MarkerFields,
) -> RootInspection {
    let actions = recovery_root_actions();
    let (code, detail) = match &blocker {
        DataMigrationBlocker::FutureDataFormat { data_format } => (
            "future_data_format",
            format!("detected data format {data_format}"),
        ),
        DataMigrationBlocker::FutureMigrationContract { migration_contract } => (
            "future_migration_contract",
            format!("detected migration contract {migration_contract}"),
        ),
        _ => ("future_data_format", "detected future format".to_owned()),
    };
    let issue = DataMigrationIssue {
        code: code.to_owned(),
        subsystem: DataMigrationSubsystem::FormatMarker,
        impact: RecoveryImpact::RootProtected,
        relative_path: None,
        auto_recoverable: false,
        detail: Some(detail),
        suggested_actions: actions.clone(),
    };
    RootInspection {
        inspection: DataMigrationInspection {
            readiness: DataMigrationReadiness::Blocked,
            data_format: fields.data_format,
            migration_contract: fields.migration_contract,
            blockers: vec![blocker],
            notices: Vec::new(),
            recovery_pending: false,
            plugin_layout: PluginLayoutReadiness::Fresh,
            disposition: StartupDisposition::RecoveryRequired,
            issues: vec![issue],
            available_actions: actions,
        },
        quarantine: Vec::new(),
    }
}

/// 超大/无法安全分类的 marker 必须进入 RootProtected 恢复窗口，绝不能自动隔离或改写原根。
fn protected_marker_inspection(fields: marker::MarkerFields) -> RootInspection {
    let actions = recovery_root_actions();
    let issue = DataMigrationIssue {
        code: "protected_marker".to_owned(),
        subsystem: DataMigrationSubsystem::FormatMarker,
        impact: RecoveryImpact::RootProtected,
        relative_path: safe_relative_path(marker::MARKER_FILE_NAME),
        auto_recoverable: false,
        detail: Some("格式标记超过安全读取上限，原文件已保留".to_owned()),
        suggested_actions: actions.clone(),
    };
    RootInspection {
        inspection: DataMigrationInspection {
            readiness: DataMigrationReadiness::Blocked,
            data_format: fields.data_format,
            migration_contract: fields.migration_contract,
            blockers: vec![DataMigrationBlocker::MarkerCorrupt],
            notices: Vec::new(),
            recovery_pending: false,
            plugin_layout: PluginLayoutReadiness::Fresh,
            disposition: StartupDisposition::RecoveryRequired,
            issues: vec![issue],
            available_actions: actions,
        },
        quarantine: Vec::new(),
    }
}

/// 恢复窗口动作顺序即主次按钮顺序：优先隔离工作区，其次备份并全新初始化。
fn recovery_root_actions() -> Vec<RecoveryAction> {
    vec![
        RecoveryAction::OpenIsolatedWorkspace,
        RecoveryAction::BackupAndInitialize,
        RecoveryAction::OpenDataDirectory,
        RecoveryAction::CopyDiagnostics,
        RecoveryAction::Exit,
    ]
}

/// 后台自愈类问题的常用后续动作；隔离工作区始终保留为失败时的逃生入口。
fn maintenance_actions() -> Vec<RecoveryAction> {
    vec![
        RecoveryAction::Retry,
        RecoveryAction::OpenIsolatedWorkspace,
        RecoveryAction::OpenDataDirectory,
    ]
}

/// 将旧阻断枚举映射为稳定 camelCase 展示码与恢复影响级别。
#[allow(clippy::too_many_lines)]
fn issue_for_blocker(blocker: &DataMigrationBlocker) -> DataMigrationIssue {
    let (code, subsystem, impact, relative_path, auto_recoverable, detail) = match blocker {
        DataMigrationBlocker::MarkerCorrupt => (
            "marker_corrupt",
            DataMigrationSubsystem::FormatMarker,
            RecoveryImpact::Notice,
            safe_relative_path(marker::MARKER_FILE_NAME),
            true,
            Some("格式标记文件损坏".to_owned()),
        ),
        DataMigrationBlocker::FutureDataFormat { data_format } => (
            "future_data_format",
            DataMigrationSubsystem::FormatMarker,
            RecoveryImpact::RootProtected,
            None,
            false,
            Some(format!("detected data format {data_format}")),
        ),
        DataMigrationBlocker::UnsupportedDataFormat { data_format } => (
            "unsupported_data_format",
            DataMigrationSubsystem::FormatMarker,
            RecoveryImpact::Notice,
            safe_relative_path(marker::MARKER_FILE_NAME),
            true,
            Some(format!("detected data format {data_format}")),
        ),
        DataMigrationBlocker::FutureMigrationContract { migration_contract } => (
            "future_migration_contract",
            DataMigrationSubsystem::FormatMarker,
            RecoveryImpact::RootProtected,
            None,
            false,
            Some(format!("detected migration contract {migration_contract}")),
        ),
        DataMigrationBlocker::UnsupportedMigrationContract { migration_contract } => (
            "unsupported_migration_contract",
            DataMigrationSubsystem::FormatMarker,
            RecoveryImpact::Notice,
            safe_relative_path(marker::MARKER_FILE_NAME),
            true,
            Some(format!("detected migration contract {migration_contract}")),
        ),
        DataMigrationBlocker::UnknownNonEmptyRoot => (
            "unknown_non_empty_root",
            DataMigrationSubsystem::Root,
            RecoveryImpact::RootProtected,
            None,
            false,
            Some("数据根路径受保护".to_owned()),
        ),
        DataMigrationBlocker::PendingLegacyTransaction { relative_path } => (
            "pending_legacy_transaction",
            DataMigrationSubsystem::LegacyTransaction,
            RecoveryImpact::Notice,
            safe_relative_path(relative_path),
            true,
            None,
        ),
        DataMigrationBlocker::CorruptLegacyTransaction { relative_path } => (
            "corrupt_legacy_transaction",
            DataMigrationSubsystem::LegacyTransaction,
            RecoveryImpact::Notice,
            safe_relative_path(relative_path),
            true,
            None,
        ),
        DataMigrationBlocker::CorruptMigrationJournal => (
            "corrupt_migration_journal",
            DataMigrationSubsystem::MigrationJournal,
            RecoveryImpact::Notice,
            safe_relative_path(".kerminal-migration/active.json"),
            true,
            None,
        ),
        DataMigrationBlocker::InputConflict { relative_path } => (
            "input_conflict",
            subsystem_for_path(relative_path),
            impact_for_subsystem(subsystem_for_path(relative_path)),
            safe_relative_path(relative_path),
            true,
            None,
        ),
        DataMigrationBlocker::ManagedDataInvalid { relative_path } => (
            "managed_data_invalid",
            subsystem_for_path(relative_path),
            impact_for_subsystem(subsystem_for_path(relative_path)),
            safe_relative_path(relative_path),
            true,
            None,
        ),
        DataMigrationBlocker::ConfigurationNotMigratable => (
            "configuration_not_migratable",
            DataMigrationSubsystem::Configuration,
            RecoveryImpact::ConfigurationReadOnly,
            None,
            true,
            None,
        ),
        DataMigrationBlocker::AgentWorkspaceNotMigratable => (
            "agent_workspace_not_migratable",
            DataMigrationSubsystem::Agents,
            RecoveryImpact::FeatureUnavailable,
            None,
            true,
            None,
        ),
        DataMigrationBlocker::WindowStateNotMigratable => (
            "window_state_not_migratable",
            DataMigrationSubsystem::WindowState,
            RecoveryImpact::FeatureUnavailable,
            safe_relative_path("window-state.json"),
            true,
            None,
        ),
        DataMigrationBlocker::UnsupportedWorkspaceSessionSchema { version } => (
            "unsupported_workspace_session_schema",
            DataMigrationSubsystem::Workspace,
            RecoveryImpact::FeatureUnavailable,
            safe_relative_path("workspace/session.json"),
            true,
            Some(format!(
                "detected workspace schema {}",
                version
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "unknown".to_owned())
            )),
        ),
        DataMigrationBlocker::UnsupportedCommandHistorySchema { schema_version } => (
            "unsupported_command_history_schema",
            DataMigrationSubsystem::CommandHistory,
            RecoveryImpact::FeatureUnavailable,
            safe_relative_path("data/command.sqlite"),
            true,
            Some(format!("detected schema version {schema_version}")),
        ),
        DataMigrationBlocker::CorruptCommandHistoryDatabase => (
            "corrupt_command_history_database",
            DataMigrationSubsystem::CommandHistory,
            RecoveryImpact::FeatureUnavailable,
            safe_relative_path("data/command.sqlite"),
            true,
            None,
        ),
        DataMigrationBlocker::OrphanedMigrationData => (
            "orphaned_migration_data",
            DataMigrationSubsystem::MigrationJournal,
            RecoveryImpact::Notice,
            safe_relative_path(".kerminal-migration"),
            true,
            None,
        ),
        DataMigrationBlocker::PluginLayoutUnsupportedMaterial => (
            "plugin_layout_unsupported_material",
            DataMigrationSubsystem::Plugins,
            RecoveryImpact::FeatureUnavailable,
            None,
            true,
            None,
        ),
        DataMigrationBlocker::PluginLayoutStateInvalid { schema } => (
            "plugin_layout_state_invalid",
            DataMigrationSubsystem::Plugins,
            RecoveryImpact::FeatureUnavailable,
            None,
            true,
            schema.map(|value| format!("plugin schema {value}")),
        ),
        DataMigrationBlocker::PluginLayoutResidualMaterial => (
            "plugin_layout_residual_material",
            DataMigrationSubsystem::Plugins,
            RecoveryImpact::FeatureUnavailable,
            None,
            true,
            None,
        ),
    };
    let suggested_actions = if impact == RecoveryImpact::RootProtected {
        recovery_root_actions()
    } else {
        maintenance_actions()
    };
    DataMigrationIssue {
        code: code.to_owned(),
        subsystem,
        impact,
        relative_path,
        auto_recoverable,
        detail,
        suggested_actions,
    }
}

/// 把隔离计划映射为同码同路径的可序列化问题条目。
fn issue_for_plan(plan: &QuarantineItemPlan) -> DataMigrationIssue {
    let relative = plan.relative_path.to_string_lossy().replace('\\', "/");
    let suggested_actions = if plan.impact == RecoveryImpact::RootProtected {
        recovery_root_actions()
    } else {
        maintenance_actions()
    };
    DataMigrationIssue {
        code: plan.reason_code.clone(),
        subsystem: plan.subsystem,
        impact: plan.impact,
        relative_path: safe_relative_path(&relative),
        auto_recoverable: plan.impact != RecoveryImpact::RootProtected,
        detail: plan.detail.clone(),
        suggested_actions,
    }
}

/// 编辑集合冲突不能转成单文件隔离：否则外层自愈会删掉冲突文件后提交其余关联编辑。
fn append_planning_conflict(
    blocker: &DataMigrationBlocker,
    extra_issues: &mut Vec<DataMigrationIssue>,
) {
    tracing::warn!(?blocker, "迁移关联编辑校验冲突，保留全部原文件且不提交");
    extra_issues.push(issue_for_blocker(blocker));
}

/// 非未来阻断都转成隔离计划；pathless 阻断仅保留结构化问题，不再阻断启动。
fn append_recoverable_blocker(
    root: &Path,
    blocker: &DataMigrationBlocker,
    plans: &mut Vec<QuarantineItemPlan>,
    extra_issues: &mut Vec<DataMigrationIssue>,
) {
    if let Some(generated) = plans_for_blocker(root, blocker) {
        if generated.is_empty() {
            extra_issues.push(issue_for_blocker(blocker));
        } else {
            plans.extend(generated);
        }
    } else {
        extra_issues.push(issue_for_blocker(blocker));
    }
}

/// 将带路径的旧阻断转为隔离计划；未知/pathless 阻断返回 None 由调用方保留 issue。
fn plans_for_blocker(
    root: &Path,
    blocker: &DataMigrationBlocker,
) -> Option<Vec<QuarantineItemPlan>> {
    let (subsystem, paths, reason_code, impact, detail): (
        DataMigrationSubsystem,
        Vec<&str>,
        &str,
        RecoveryImpact,
        Option<String>,
    ) = match blocker {
        DataMigrationBlocker::MarkerCorrupt => (
            DataMigrationSubsystem::FormatMarker,
            vec![marker::MARKER_FILE_NAME],
            "marker_corrupt",
            RecoveryImpact::Notice,
            Some("格式标记文件损坏".to_owned()),
        ),
        DataMigrationBlocker::UnsupportedDataFormat { data_format } => (
            DataMigrationSubsystem::FormatMarker,
            vec![marker::MARKER_FILE_NAME],
            "unsupported_data_format",
            RecoveryImpact::Notice,
            Some(format!("detected data format {data_format}")),
        ),
        DataMigrationBlocker::UnsupportedMigrationContract { migration_contract } => (
            DataMigrationSubsystem::FormatMarker,
            vec![marker::MARKER_FILE_NAME],
            "unsupported_migration_contract",
            RecoveryImpact::Notice,
            Some(format!("detected migration contract {migration_contract}")),
        ),
        DataMigrationBlocker::PendingLegacyTransaction { relative_path } => (
            DataMigrationSubsystem::LegacyTransaction,
            vec![relative_path.as_str()],
            "pending_legacy_transaction",
            RecoveryImpact::Notice,
            None,
        ),
        DataMigrationBlocker::CorruptLegacyTransaction { relative_path } => (
            DataMigrationSubsystem::LegacyTransaction,
            vec![relative_path.as_str()],
            "corrupt_legacy_transaction",
            RecoveryImpact::Notice,
            None,
        ),
        DataMigrationBlocker::CorruptMigrationJournal => (
            DataMigrationSubsystem::MigrationJournal,
            vec![".kerminal-migration/active.json"],
            "corrupt_migration_journal",
            RecoveryImpact::Notice,
            None,
        ),
        DataMigrationBlocker::OrphanedMigrationData => (
            DataMigrationSubsystem::MigrationJournal,
            vec![".kerminal-migration"],
            "orphaned_migration_data",
            RecoveryImpact::Notice,
            None,
        ),
        DataMigrationBlocker::InputConflict { relative_path } => {
            let subsystem = subsystem_for_path(relative_path);
            (
                subsystem,
                vec![relative_path.as_str()],
                "input_conflict",
                impact_for_subsystem(subsystem),
                None,
            )
        }
        DataMigrationBlocker::ManagedDataInvalid { relative_path } => {
            let subsystem = subsystem_for_path(relative_path);
            (
                subsystem,
                vec![relative_path.as_str()],
                "managed_data_invalid",
                impact_for_subsystem(subsystem),
                None,
            )
        }
        DataMigrationBlocker::WindowStateNotMigratable => (
            DataMigrationSubsystem::WindowState,
            vec!["window-state.json"],
            "window_state_not_migratable",
            RecoveryImpact::FeatureUnavailable,
            None,
        ),
        DataMigrationBlocker::UnsupportedWorkspaceSessionSchema { version } => (
            DataMigrationSubsystem::Workspace,
            vec!["workspace/session.json"],
            "unsupported_workspace_session_schema",
            RecoveryImpact::FeatureUnavailable,
            Some(format!(
                "detected workspace schema {}",
                version
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "unknown".to_owned())
            )),
        ),
        DataMigrationBlocker::UnsupportedCommandHistorySchema { schema_version } => (
            DataMigrationSubsystem::CommandHistory,
            vec![
                "data/command.sqlite",
                "data/command.sqlite-wal",
                "data/command.sqlite-shm",
            ],
            "unsupported_command_history_schema",
            RecoveryImpact::FeatureUnavailable,
            Some(format!("detected schema version {schema_version}")),
        ),
        DataMigrationBlocker::CorruptCommandHistoryDatabase => (
            DataMigrationSubsystem::CommandHistory,
            vec![
                "data/command.sqlite",
                "data/command.sqlite-wal",
                "data/command.sqlite-shm",
            ],
            "corrupt_command_history_database",
            RecoveryImpact::FeatureUnavailable,
            None,
        ),
        _ => return None,
    };
    let mut plans = Vec::new();
    for path in paths {
        let Some(safe) = safe_relative_path(path) else {
            continue;
        };
        if !path_exists_without_following(&root.join(&safe)).unwrap_or(false) {
            continue;
        }
        plans.push(QuarantineItemPlan {
            subsystem,
            relative_path: PathBuf::from(safe),
            reason_code: reason_code.to_owned(),
            impact,
            detail: detail.clone(),
            remove_after_backup: true,
        });
    }
    Some(plans)
}

/// 从固定受管相对路径推断子系统，仅用于稳定展示与降级统计。
fn subsystem_for_path(path: &str) -> DataMigrationSubsystem {
    let normalized = path.replace('\\', "/");
    if normalized == marker::MARKER_FILE_NAME {
        return DataMigrationSubsystem::FormatMarker;
    }
    if normalized == ".kerminal-migration" || normalized.starts_with(".kerminal-migration/") {
        return DataMigrationSubsystem::MigrationJournal;
    }
    if normalized == "storage-manifest.toml"
        || normalized == ".storage-transactions"
        || normalized.starts_with(".storage-transactions/")
    {
        return DataMigrationSubsystem::LegacyTransaction;
    }
    match normalized.split('/').next().unwrap_or_default() {
        "secrets" => DataMigrationSubsystem::Vault,
        "workspace" => DataMigrationSubsystem::Workspace,
        "agents" => DataMigrationSubsystem::Agents,
        "sync" => DataMigrationSubsystem::Sync,
        "data" if normalized.starts_with("data/command.sqlite") => {
            DataMigrationSubsystem::CommandHistory
        }
        "data"
            if normalized.starts_with("data/port-forwards/")
                || normalized == "data/transfer-recovery.json" =>
        {
            DataMigrationSubsystem::OperationalState
        }
        "window-state.json" => DataMigrationSubsystem::WindowState,
        _ => DataMigrationSubsystem::Configuration,
    }
}

/// pathless 阻断退化为非阻断降级影响，避免自动隔离后仍进入恢复窗口。
fn impact_for_subsystem(subsystem: DataMigrationSubsystem) -> RecoveryImpact {
    match subsystem {
        DataMigrationSubsystem::Root => RecoveryImpact::RootProtected,
        DataMigrationSubsystem::Configuration => RecoveryImpact::ConfigurationReadOnly,
        DataMigrationSubsystem::FormatMarker
        | DataMigrationSubsystem::MigrationJournal
        | DataMigrationSubsystem::LegacyTransaction
        | DataMigrationSubsystem::OperationalState => RecoveryImpact::Notice,
        _ => RecoveryImpact::FeatureUnavailable,
    }
}

/// 只接受受控相对路径（拒绝绝对路径、父目录段、盘符与空段），返回统一正斜杠形式。
fn safe_relative_path(path: &str) -> Option<String> {
    let normalized = path.replace('\\', "/");
    if normalized.is_empty()
        || normalized.starts_with('/')
        || normalized.contains(':')
        || normalized.contains('\0')
    {
        return None;
    }
    let mut parts = Vec::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        parts.push(part);
    }
    let candidate = Path::new(&normalized);
    if !candidate
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let candidate_path = parts.iter().collect::<PathBuf>();
    if candidate_path.is_absolute() {
        return None;
    }
    Some(parts.join("/"))
}

/// 统一构造没有敏感绝对路径的 inspection DTO（旧调用兼容保留给内部辅助测试）。
#[allow(dead_code)]
fn inspection(
    readiness: DataMigrationReadiness,
    data_format: Option<u32>,
    migration_contract: Option<u32>,
    blockers: Vec<DataMigrationBlocker>,
    notices: Vec<DataMigrationNotice>,
    recovery_pending: bool,
    plugin_layout: PluginLayoutReadiness,
) -> DataMigrationInspection {
    assemble_inspection(InspectionParts {
        readiness,
        data_format,
        migration_contract,
        blockers,
        notices,
        recovery_pending,
        plugin_layout,
        ..InspectionParts::default()
    })
    .inspection
}

/// 将系统 I/O 原因保留为内部 source，同时保证公开迁移错误不回显绝对路径。
fn io_error(context: &'static str) -> impl FnOnce(io::Error) -> AppError {
    move |source| AppError::infrastructure_with_source(context, source)
}

/// 旧 journal 条目必须包含可核对的原 revision 和完整目标内容。
fn valid_old_journal_entry(entry: &OldJournalEntry) -> bool {
    !entry.relative_path.trim().is_empty()
        && entry.before_revision.len() == 64
        && entry
            .before_revision
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        && !entry.after_source.is_empty()
}

/// planner 输入在提交前会另做 CAS；预检阶段先拒绝链接并核对 planner 的 before 原文。
fn edit_path_is_safe(root: &Path, relative: &Path, before: Option<&[u8]>) -> bool {
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return false;
    }
    let mut current = root.to_path_buf();
    let parts = relative.components().collect::<Vec<_>>();
    let mut missing_parent = false;
    for (index, part) in parts.iter().enumerate() {
        current.push(part.as_os_str());
        if missing_parent {
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink()
                    || if index + 1 == parts.len() {
                        !metadata.is_file()
                    } else {
                        !metadata.is_dir()
                    }
                {
                    return false;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && before.is_none() => {
                missing_parent = true;
            }
            Err(_) => return false,
        }
    }
    if missing_parent {
        return true;
    }
    match (before, fs::read(current)) {
        (Some(expected), Ok(actual)) => expected == actual,
        (None, Err(error)) if error.kind() == io::ErrorKind::NotFound => true,
        _ => false,
    }
}
