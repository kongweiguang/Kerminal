//! 持久运行定义的一次性转换；历史 PID、监听器和在途传输不成为可重放的当前任务。
//!
//! @author kongweiguang

use std::{collections::BTreeSet, path::Path};

use kerminal_application::{
    AppError, AppResult,
    data_migration::{DataMigrationSubsystem, RecoveryImpact},
    operations::PortForwardDefinition,
};
use kerminal_domain::{
    identity::HostId,
    operations::{
        ForwardEndpoint, ForwardKind, PortForwardConfig, ProxyApplyScope, ProxyProtocol,
        RemoteAccessScope,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{FileEdit, inspection::read_optional_regular_file, workspace::outcome::PlannerOutcome};

pub(super) const LEGACY_FORWARDS: &str = "data/port-forwards/sessions.json";
const CURRENT_FORWARDS: &str = "data/port-forwards/definitions.json";
const TRANSFER_RECOVERY: &str = "data/transfer-recovery.json";
const MAX_FORWARD_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TRANSFER_RECOVERY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FORWARD_DEFINITIONS: usize = 2048;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ForwardDefinitionsDocument {
    schema_version: u32,
    definitions: Vec<PortForwardDefinition>,
}

/// 仅稳定字段进入新定义；仍严格解码旧摘要已知的运行字段以阻断损坏或未来记录。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyForwardSummary {
    id: String,
    host_id: String,
    #[serde(rename = "hostName")]
    _host_name: String,
    name: String,
    kind: ForwardKind,
    #[serde(default, rename = "origin")]
    _origin: Option<LegacyOrigin>,
    bind_host: String,
    local_bind_host: Option<String>,
    remote_bind_host: Option<String>,
    source_port: u16,
    target_host: Option<String>,
    target_port: Option<u16>,
    #[serde(rename = "localEndpoint")]
    _local_endpoint: Option<LegacyEndpoint>,
    #[serde(rename = "remoteEndpoint")]
    _remote_endpoint: Option<LegacyEndpoint>,
    proxy_protocol: Option<LegacyProxyProtocol>,
    remote_access_scope: Option<RemoteAccessScope>,
    #[serde(rename = "proxyUrl")]
    _proxy_url: Option<String>,
    #[serde(default)]
    proxy_apply_scope: ProxyApplyScope,
    #[serde(default, rename = "commandPreview")]
    _command_preview: String,
    #[serde(rename = "lastError")]
    _last_error: Option<String>,
    #[serde(rename = "runtime")]
    _runtime: Option<LegacyRuntime>,
    #[serde(rename = "pid")]
    _pid: Option<u32>,
    #[serde(rename = "status")]
    _status: LegacyStatus,
    #[serde(rename = "createdAt")]
    _created_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum LegacyOrigin {
    User,
    McpTool,
    NetworkAssist,
    HostPreset,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum LegacyProxyProtocol {
    Http,
    Socks5,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum LegacyStatus {
    Running,
    Exited,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyEndpoint {
    #[serde(default, rename = "host")]
    _host: String,
    #[serde(rename = "port")]
    _port: Option<u16>,
    #[serde(rename = "label")]
    _label: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyRuntime {
    #[serde(rename = "mode")]
    _mode: LegacyRuntimeMode,
    #[serde(default, rename = "backend")]
    _backend: String,
    #[serde(default, rename = "tunnelKind")]
    _tunnel_kind: String,
    #[serde(rename = "managedSessionId")]
    _managed_session_id: Option<String>,
    #[serde(rename = "managedChannelId")]
    _managed_channel_id: Option<String>,
    #[serde(rename = "managedChannelKind")]
    _managed_channel_kind: Option<String>,
    #[serde(rename = "managedTunnelId")]
    _managed_tunnel_id: Option<String>,
    #[serde(rename = "fallbackReason")]
    _fallback_reason: Option<String>,
    #[serde(rename = "recentFailure")]
    _recent_failure: Option<String>,
    #[serde(default, rename = "cleanupStatus")]
    _cleanup_status: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum LegacyRuntimeMode {
    Unknown,
    ManagedSshRuntime,
    OpenSshProcess,
    OpenSshPty,
    Restored,
}

/// 转发只转换为停止态定义；损坏的当前定义/恢复记录与无法整体解析的旧摘要都先备份再隔离，
/// 部分不受支持的旧记录保留受支持定义并给出可关闭提示，绝不阻断整根启动。
///
/// @author kongweiguang
pub(super) fn plan_operational_state_migration_outcome(root: &Path) -> AppResult<PlannerOutcome> {
    let mut outcome = PlannerOutcome::new();
    inspect_current_documents(root, &mut outcome)?;
    if outcome.has_quarantine() {
        return Ok(outcome);
    }
    let original =
        match read_optional_regular_file(root, Path::new(LEGACY_FORWARDS), MAX_FORWARD_BYTES) {
            Ok(Some(original)) => original,
            Ok(None) => return Ok(outcome),
            Err(_) => {
                outcome.push_issue(
                    "unsafe_legacy_port_forward_path",
                    DataMigrationSubsystem::OperationalState,
                    RecoveryImpact::Notice,
                    Some(LEGACY_FORWARDS.to_owned()),
                    Some("旧转发摘要路径不是可安全读取的普通文件".to_owned()),
                );
                return Ok(outcome);
            }
        };
    let value: Value = match serde_json::from_slice(&original) {
        Ok(value) => value,
        Err(_) => {
            quarantine_legacy_forwards(&mut outcome);
            return Ok(outcome);
        }
    };
    if value.get("schema_version").and_then(Value::as_u64) != Some(1) {
        quarantine_legacy_forwards(&mut outcome);
        return Ok(outcome);
    }
    let Some(sessions) = value.get("sessions").and_then(Value::as_array) else {
        quarantine_legacy_forwards(&mut outcome);
        return Ok(outcome);
    };
    if sessions.len() > MAX_FORWARD_DEFINITIONS {
        quarantine_legacy_forwards(&mut outcome);
        return Ok(outcome);
    }

    let mut definitions = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut skipped = 0usize;
    for session in sessions {
        let converted = serde_json::from_value::<LegacyForwardSummary>(session.clone())
            .map_err(|_| AppError::invalid("旧转发记录字段不完整"))
            .and_then(convert_legacy_forward);
        match converted {
            Ok(definition) if seen_ids.insert(definition.id.clone()) => {
                definitions.push(definition);
            }
            Ok(_) | Err(_) => skipped += 1,
        }
    }
    definitions.sort_by(|left, right| left.id.cmp(&right.id));

    let existing_before =
        read_optional_regular_file(root, Path::new(CURRENT_FORWARDS), MAX_FORWARD_BYTES)
            .map_err(|_| AppError::conflict("当前转发定义路径不可安全读取"))?;
    let merged_definitions = if let Some(bytes) = existing_before.as_ref() {
        let existing = validate_forward_definitions(bytes)?;
        let mut merged = existing.definitions;
        for definition in &definitions {
            if merged.iter().all(|item| item.id != definition.id) {
                merged.push(definition.clone());
            }
        }
        merged.sort_by(|left, right| left.id.cmp(&right.id));
        merged
    } else {
        definitions
    };

    if skipped == 0 {
        // 全部旧记录可转换时保留旧文件原文作为 CAS/备份哨兵，旧运行信息永远不自动复活。
        outcome.push_edit(FileEdit {
            relative_path: LEGACY_FORWARDS.into(),
            before: Some(original.clone()),
            after: original,
        });
    } else {
        outcome.push_issue(
            "legacy_port_forwards_skipped",
            DataMigrationSubsystem::OperationalState,
            RecoveryImpact::Notice,
            Some(LEGACY_FORWARDS.to_owned()),
            Some(format!(
                "旧转发摘要中有 {skipped} 条记录不受支持或字段不完整，已跳过并保留原文件"
            )),
        );
    }

    let should_write_definitions = match existing_before.as_ref() {
        Some(bytes) => {
            let existing = validate_forward_definitions(bytes)?;
            existing.definitions != merged_definitions
        }
        None => !merged_definitions.is_empty(),
    };
    if should_write_definitions {
        let current = ForwardDefinitionsDocument {
            schema_version: 1,
            definitions: merged_definitions,
        };
        let after = serde_json::to_vec_pretty(&current)
            .map_err(|_| AppError::infrastructure("编码当前转发定义失败"))?;
        validate_forward_definitions(&after)?;
        outcome.push_edit(FileEdit {
            relative_path: CURRENT_FORWARDS.into(),
            before: existing_before,
            after,
        });
    }
    Ok(outcome)
}

/// 当前 marker 的只读校验：损坏的转发定义或传输恢复记录转为隔离计划而非阻断。
///
/// @author kongweiguang
pub(super) fn plan_current_operational_state_outcome(root: &Path) -> AppResult<PlannerOutcome> {
    let mut outcome = PlannerOutcome::new();
    inspect_current_documents(root, &mut outcome)?;
    Ok(outcome)
}

/// 校验当前定义与恢复记录；任何无法解析的普通文件都进入验证备份隔离计划。
fn inspect_current_documents(root: &Path, outcome: &mut PlannerOutcome) -> AppResult<()> {
    match read_optional_regular_file(root, Path::new(CURRENT_FORWARDS), MAX_FORWARD_BYTES) {
        Ok(Some(bytes)) => {
            if validate_forward_definitions(&bytes).is_err() {
                outcome.push_quarantine(
                    DataMigrationSubsystem::OperationalState,
                    CURRENT_FORWARDS,
                    "corrupt_port_forward_definitions",
                    RecoveryImpact::FeatureUnavailable,
                    Some("端口转发定义无法解析或不符合当前格式".to_owned()),
                    true,
                );
            }
        }
        Ok(None) => {}
        Err(_) => outcome.push_issue(
            "unsafe_port_forward_definitions_path",
            DataMigrationSubsystem::OperationalState,
            RecoveryImpact::Notice,
            Some(CURRENT_FORWARDS.to_owned()),
            Some("端口转发定义路径不是可安全读取的普通文件".to_owned()),
        ),
    }
    match read_optional_regular_file(
        root,
        Path::new(TRANSFER_RECOVERY),
        MAX_TRANSFER_RECOVERY_BYTES,
    ) {
        Ok(Some(bytes)) => {
            let valid = std::str::from_utf8(&bytes).ok().is_some_and(|source| {
                crate::files::validate_transfer_recovery_document(source).is_ok()
            });
            if !valid {
                outcome.push_quarantine(
                    DataMigrationSubsystem::OperationalState,
                    TRANSFER_RECOVERY,
                    "corrupt_transfer_recovery",
                    RecoveryImpact::Notice,
                    Some("传输恢复记录无法解析或不符合当前格式".to_owned()),
                    true,
                );
            }
        }
        Ok(None) => {}
        Err(_) => outcome.push_issue(
            "unsafe_transfer_recovery_path",
            DataMigrationSubsystem::OperationalState,
            RecoveryImpact::Notice,
            Some(TRANSFER_RECOVERY.to_owned()),
            Some("传输恢复记录路径不是可安全读取的普通文件".to_owned()),
        ),
    }
    Ok(())
}

/// 无法整体解析的旧摘要直接隔离原文件，让运行态以空转发列表重新开始。
fn quarantine_legacy_forwards(outcome: &mut PlannerOutcome) {
    outcome.push_quarantine(
        DataMigrationSubsystem::OperationalState,
        LEGACY_FORWARDS,
        "corrupt_legacy_port_forwards",
        RecoveryImpact::Notice,
        Some("旧转发摘要无法解析，已保留原文件".to_owned()),
        true,
    );
}

/// 新文档拒绝未知字段及重复 ID，避免 serde 的忽略策略把未来配置静默降级成当前格式。
fn validate_forward_definitions(bytes: &[u8]) -> AppResult<ForwardDefinitionsDocument> {
    if bytes.len() as u64 > MAX_FORWARD_BYTES {
        return Err(AppError::invalid("转发定义文档过大"));
    }
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|_| AppError::invalid("转发定义文档不是有效 JSON"))?;
    if let Some(definitions) = value.get("definitions").and_then(Value::as_array) {
        for definition in definitions {
            if let Some(config) = definition.get("config") {
                require_known_fields(
                    config,
                    &[
                        "hostId",
                        "name",
                        "kind",
                        "bind",
                        "destination",
                        "proxyProtocol",
                        "remoteAccessScope",
                        "proxyApplyScope",
                    ],
                )?;
                for endpoint in [config.get("bind"), config.get("destination")]
                    .into_iter()
                    .flatten()
                {
                    if !endpoint.is_null() {
                        require_known_fields(endpoint, &["host", "port"])?;
                    }
                }
            }
        }
    }
    let document: ForwardDefinitionsDocument =
        serde_json::from_value(value).map_err(|_| AppError::invalid("转发定义文档结构无效"))?;
    if document.schema_version != 1 || document.definitions.len() > MAX_FORWARD_DEFINITIONS {
        return Err(AppError::invalid("转发定义文档版本或数量不受支持"));
    }
    let mut ids = BTreeSet::new();
    for definition in &document.definitions {
        definition.validate()?;
        if !ids.insert(&definition.id) {
            return Err(AppError::conflict("转发定义包含重复 ID"));
        }
    }
    Ok(document)
}

/// 字段白名单只用于已知当前定义的嵌套对象，不试图容错解释未来配置。
fn require_known_fields(value: &Value, allowed: &[&str]) -> AppResult<()> {
    let object = value
        .as_object()
        .ok_or_else(|| AppError::invalid("转发定义对象无效"))?;
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(AppError::invalid("转发定义包含未知字段"));
    }
    Ok(())
}

/// 解析并保留旧主机稳定 ID，绝不生成替代身份；已知 remote+SOCKS 显式转换而不推断 HTTP。
fn convert_legacy_forward(summary: LegacyForwardSummary) -> AppResult<PortForwardDefinition> {
    let proxy_protocol = match summary.proxy_protocol {
        None => None,
        Some(LegacyProxyProtocol::Socks5) => Some(ProxyProtocol::Socks5),
        Some(LegacyProxyProtocol::Http) => {
            return Err(AppError::unsupported("旧 HTTP 转发须人工处理"));
        }
    };
    let kind = if summary.kind == ForwardKind::Remote
        && proxy_protocol == Some(ProxyProtocol::Socks5)
        && summary.target_host.is_none()
        && summary.target_port.is_none()
    {
        ForwardKind::RemoteDynamic
    } else {
        summary.kind
    };
    let bind = ForwardEndpoint::new(summary.bind_host, summary.source_port)
        .map_err(|_| AppError::invalid("旧转发监听端点无效"))?;
    let specific_bind = match kind {
        ForwardKind::Local | ForwardKind::Dynamic => summary.local_bind_host,
        ForwardKind::Remote | ForwardKind::RemoteDynamic => summary.remote_bind_host,
    };
    if let Some(host) = specific_bind.filter(|host| !host.trim().is_empty()) {
        let specific = ForwardEndpoint::new(host, summary.source_port)
            .map_err(|_| AppError::invalid("旧转发专用监听端点无效"))?;
        if specific != bind {
            return Err(AppError::conflict("旧转发监听地址互相冲突"));
        }
    }
    let destination = match (summary.target_host, summary.target_port) {
        (Some(host), Some(port)) => Some(
            ForwardEndpoint::new(host, port)
                .map_err(|_| AppError::invalid("旧转发目标端点无效"))?,
        ),
        (None, None) => None,
        _ => return Err(AppError::invalid("旧转发目标端点不完整")),
    };
    let definition = PortForwardDefinition {
        id: summary.id,
        config: PortForwardConfig {
            host_id: HostId::parse(&summary.host_id)
                .map_err(|_| AppError::invalid("旧转发主机 ID 无效"))?,
            name: summary.name,
            kind,
            bind,
            destination,
            proxy_protocol,
            remote_access_scope: summary.remote_access_scope,
            proxy_apply_scope: summary.proxy_apply_scope,
        },
    };
    definition.validate()?;
    Ok(definition)
}

#[cfg(test)]
#[path = "../../tests/support/data_migration_operational_state_unit.rs"]
mod tests;
