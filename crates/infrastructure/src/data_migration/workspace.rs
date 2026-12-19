//! 仅在旧格式迁移入口归一化已知 v3 工作区缺省字段。
//!
//! @author kongweiguang

use std::{collections::BTreeMap, path::PathBuf};

use kerminal_application::{AppError, AppResult, workspace::WorkspaceSessionDocument};
use serde_json::{Value, json};

use std::path::Path;

use kerminal_application::data_migration::{DataMigrationSubsystem, RecoveryImpact};

use super::{FileEdit, inspection::read_optional_regular_file};

mod file_workspace;
pub(crate) mod outcome;

use outcome::PlannerOutcome;

const SESSION_RELATIVE_PATH: &str = "workspace/session.json";
const MAX_SESSION_BYTES: u64 = 16 * 1024 * 1024;

/// 只在独立迁移中补齐已知缺省并聚合旧文件标签；普通 reader 不承担兼容写入。
///
/// @author kongweiguang
pub(super) fn normalize_workspace_bytes(source: &[u8]) -> AppResult<Option<Vec<u8>>> {
    let mut value: Value = serde_json::from_slice(source)
        .map_err(|_| AppError::configuration_corrupt("工作区会话"))?;
    if value.get("version").and_then(Value::as_u64) != Some(3) {
        return Err(AppError::configuration_corrupt("工作区会话"));
    }
    let panes = value
        .as_object_mut()
        .and_then(|root| root.get_mut("terminalPanes"))
        .and_then(Value::as_array_mut)
        .ok_or_else(|| AppError::configuration_corrupt("工作区会话"))?;

    let mut changed = false;
    for pane in panes {
        let fields = pane
            .as_object_mut()
            .ok_or_else(|| AppError::configuration_corrupt("工作区会话"))?;
        if matches!(fields.get("prompt"), None | Some(Value::Null)) {
            fields.insert("prompt".to_owned(), json!("PS>"));
            changed = true;
        }
        if matches!(fields.get("status"), None | Some(Value::Null)) {
            fields.insert("status".to_owned(), json!("offline"));
            changed = true;
        }
    }

    WorkspaceSessionDocument::try_from_value(value.clone())
        .map_err(|_| AppError::configuration_corrupt("工作区会话"))?;
    changed |= file_workspace::aggregate(&mut value)?;
    if !changed {
        return Ok(None);
    }
    let after = serde_json::to_vec(&value)
        .map_err(|_| AppError::infrastructure("无法编码迁移后的工作区会话"))?;
    Ok(Some(after))
}

/// 当前 marker 不允许夹带旧顶层文件标签；失败保留原文，必须显式运行迁移而非 reader 自动归拢。
/// @author kongweiguang
pub(super) fn validate_current_workspace_bytes(source: &[u8]) -> AppResult<()> {
    let mut value: Value = serde_json::from_slice(source)
        .map_err(|_| AppError::configuration_corrupt("工作区会话"))?;
    let document = WorkspaceSessionDocument::try_from_value(value.clone())
        .map_err(|_| AppError::configuration_corrupt("工作区会话"))?;
    if document
        .workspace_snapshot()?
        .terminal_tabs
        .iter()
        .any(|tab| {
            matches!(
                tab,
                kerminal_application::workspace::WorkspaceSessionTab::WorkspaceFile { .. }
            )
        })
    {
        return Err(AppError::configuration_corrupt(
            "当前工作区仍包含旧文件标签",
        ));
    }
    file_workspace::aggregate(&mut value)?;
    Ok(())
}

/// 将一次性归一化结果封装为固定路径 CAS 编辑，规划阶段不访问磁盘或创建目录。
///
/// @author kongweiguang
pub(super) fn plan_workspace_migration(
    before: Option<Vec<u8>>,
    profile_mapping: &BTreeMap<String, String>,
) -> AppResult<Option<FileEdit>> {
    let Some(before) = before else {
        return Ok(None);
    };
    let normalized = normalize_workspace_bytes(&before)?;
    let mut value: Value = serde_json::from_slice(normalized.as_deref().unwrap_or(&before))
        .map_err(|_| AppError::configuration_corrupt("工作区会话"))?;
    let changed = remap_known_profile_references(&mut value, profile_mapping)?;
    if normalized.is_none() && !changed {
        return Ok(None);
    }
    WorkspaceSessionDocument::try_from_value(value.clone())
        .map_err(|_| AppError::configuration_corrupt("工作区会话"))?;
    let after = serde_json::to_vec(&value)
        .map_err(|_| AppError::infrastructure("无法编码迁移后的工作区会话"))?;
    Ok(Some(FileEdit {
        relative_path: PathBuf::from(SESSION_RELATIVE_PATH),
        before: Some(before),
        after,
    }))
}

/// 迁移规划把损坏、旧版本、缺失字段或重复文件标签都转为验证备份后的自动隔离，
/// 让工作台直接以空工作区启动而不是阻断整根启动。
///
/// @author kongweiguang
pub(super) fn plan_workspace_migration_outcome(
    root: &Path,
    profile_mapping: &BTreeMap<String, String>,
) -> AppResult<PlannerOutcome> {
    let mut outcome = PlannerOutcome::new();
    let relative = Path::new(SESSION_RELATIVE_PATH);
    match read_optional_regular_file(root, relative, MAX_SESSION_BYTES) {
        Ok(None) => return Ok(outcome),
        Ok(Some(before)) => match plan_workspace_migration(Some(before), profile_mapping) {
            Ok(Some(edit)) => outcome.push_edit(edit),
            Ok(None) => {}
            Err(_) => outcome.push_quarantine(
                DataMigrationSubsystem::Workspace,
                relative,
                "corrupt_workspace_session",
                RecoveryImpact::Notice,
                Some("工作区会话无法解析或不受当前格式支持".to_owned()),
                true,
            ),
        },
        Err(_) => outcome.push_issue(
            "unsafe_workspace_session_path",
            DataMigrationSubsystem::Workspace,
            RecoveryImpact::Notice,
            Some(SESSION_RELATIVE_PATH.to_owned()),
            Some("工作区会话路径不是可安全读取的普通文件".to_owned()),
        ),
    }
    Ok(outcome)
}

/// 当前 marker 只读校验工作区：旧文件标签或不兼容文档安全隔离，绝不阻断工作台启动。
///
/// @author kongweiguang
pub(super) fn validate_current_workspace_outcome(root: &Path) -> AppResult<PlannerOutcome> {
    let mut outcome = PlannerOutcome::new();
    let relative = Path::new(SESSION_RELATIVE_PATH);
    match read_optional_regular_file(root, relative, MAX_SESSION_BYTES) {
        Ok(Some(bytes)) => {
            if validate_current_workspace_bytes(&bytes).is_err() {
                outcome.push_quarantine(
                    DataMigrationSubsystem::Workspace,
                    relative,
                    "incompatible_workspace_session",
                    RecoveryImpact::Notice,
                    Some("当前工作区会话包含不兼容内容".to_owned()),
                    true,
                );
            }
        }
        Ok(None) => {}
        Err(_) => outcome.push_issue(
            "unsafe_workspace_session_path",
            DataMigrationSubsystem::Workspace,
            RecoveryImpact::Notice,
            Some(SESSION_RELATIVE_PATH.to_owned()),
            Some("工作区会话路径不是可安全读取的普通文件".to_owned()),
        ),
    }
    Ok(outcome)
}

/// 只改已知本地主机身份；未知 ID、远程目标与共享 machine-local 原样保留。
fn remap_known_profile_references(
    value: &mut Value,
    mapping: &BTreeMap<String, String>,
) -> AppResult<bool> {
    let root = value
        .as_object_mut()
        .ok_or_else(|| AppError::configuration_corrupt("工作区会话"))?;
    let mut changed = remap_prefixed_field(root, "selectedMachineId", "profile:", mapping, false);
    if let Some(machines) = root
        .get_mut("sidebarMachines")
        .and_then(Value::as_array_mut)
    {
        for machine in machines {
            if let Some(fields) = machine.as_object_mut() {
                changed |= remap_prefixed_field(fields, "id", "profile:", mapping, false);
            }
        }
    }
    if let Some(panes) = root.get_mut("terminalPanes").and_then(Value::as_array_mut) {
        for pane in panes {
            let fields = pane
                .as_object_mut()
                .ok_or_else(|| AppError::configuration_corrupt("工作区会话"))?;
            changed |= remap_prefixed_field(fields, "machineId", "profile:", mapping, false);
            if fields.get("mode").and_then(Value::as_str) == Some("local") {
                changed |= remap_id_field(fields, "profileId", mapping);
            }
            if let Some(target) = fields.get_mut("target").and_then(Value::as_object_mut)
                && target.get("kind").and_then(Value::as_str) == Some("local")
            {
                changed |= remap_id_field(target, "profileId", mapping);
            }
            if let Some(tmux) = fields.get_mut("tmuxBinding").and_then(Value::as_object_mut) {
                changed |= remap_prefixed_field(tmux, "targetRef", "local:", mapping, true);
            }
        }
    }
    if let Some(tabs) = root.get_mut("terminalTabs").and_then(Value::as_array_mut) {
        for tab in tabs {
            if let Some(fields) = tab.as_object_mut() {
                changed |= remap_prefixed_field(fields, "machineId", "profile:", mapping, false);
                if let Some(target) = fields.get_mut("target").and_then(Value::as_object_mut)
                    && target.get("kind").and_then(Value::as_str) == Some("local")
                {
                    changed |= remap_id_field(target, "profileId", mapping);
                }
            }
        }
    }
    Ok(changed)
}

/// 显式本地目标缺失或未知时不作替代，避免转向其他模板或主机。
fn remap_id_field(
    fields: &mut serde_json::Map<String, Value>,
    key: &str,
    mapping: &BTreeMap<String, String>,
) -> bool {
    let Some(replacement) = fields
        .get(key)
        .and_then(Value::as_str)
        .and_then(|id| mapping.get(id))
    else {
        return false;
    };
    fields.insert(key.to_owned(), Value::String(replacement.clone()));
    true
}

/// 仅替换完整已知前缀的 Profile ID，tmux 的 socket 后缀保持原样。
pub(super) fn remap_reference(
    value: &str,
    prefix: &str,
    mapping: &BTreeMap<String, String>,
    socket_suffix: bool,
) -> Option<String> {
    let remaining = value.strip_prefix(prefix)?;
    let (id, suffix) = if socket_suffix {
        remaining
            .split_once('|')
            .map_or((remaining, ""), |(id, _)| (id, &remaining[id.len()..]))
    } else {
        (remaining, "")
    };
    let next = mapping.get(id)?;
    Some(format!("{prefix}{next}{suffix}"))
}

/// 修改 JSON 对象的单个已知引用，不遍历未知扩展字段。
fn remap_prefixed_field(
    fields: &mut serde_json::Map<String, Value>,
    key: &str,
    prefix: &str,
    mapping: &BTreeMap<String, String>,
    socket_suffix: bool,
) -> bool {
    let replacement = fields
        .get(key)
        .and_then(Value::as_str)
        .and_then(|value| remap_reference(value, prefix, mapping, socket_suffix));
    if let Some(replacement) = replacement {
        fields.insert(key.to_owned(), Value::String(replacement));
        true
    } else {
        false
    }
}

#[cfg(test)]
#[path = "../../tests/support/data_migration_workspace_unit.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/support/data_migration_file_workspace_unit.rs"]
mod file_workspace_tests;
