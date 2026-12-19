//! Agent 工作区的一次性 0.4 数据迁移规划；普通 Agent reader 不再解析旧 live 引用。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use kerminal_application::{
    AppError, AppResult,
    agents::{builtin_resume_argv, initial_provider_session},
    data_migration::{DataMigrationIssue, DataMigrationSubsystem, RecoveryImpact},
};
use kerminal_domain::{
    agents::{
        AgentLaunchPermissionMode, AgentLauncherKey, AgentProvider, AgentProviderSession,
        AgentSession, AgentSessionLaunch, AgentSessionScope, AgentSessionStatus,
        AgentTargetBinding, AgentTargetLiveStatus,
    },
    identity::{AgentSessionId, PaneId, SessionId, TabId},
};
use serde::Deserialize;
use serde_json::{Map, Value};
use toml_edit::{DocumentMut, Item, TableLike, Value as TomlValue, value};

use super::workspace::outcome::{PlannerCompletion, PlannerOutcome};
use super::{FileEdit, recovery::QuarantineItemPlan};

const SESSIONS_RELATIVE: &str = "agents/sessions";
const JOURNAL_FILE: &str = ".agent-workspace-transaction.json";
const STAGE_SUFFIX: &str = ".agent-stage";
const MAX_SESSION_COUNT: usize = 16_384;
const MAX_SESSION_FILE_BYTES: u64 = 1024 * 1024;
const MAX_CONTEXT_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_TOTAL_READ_BYTES: usize = 128 * 1024 * 1024;

/// 在一次性转换中解码 scope 历史别名；普通 Store 与领域当前模型只接受规范字段名。
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum AgentSessionScopeDocument {
    Tab {
        #[serde(rename = "tabId", alias = "tab_id")]
        tab_id: TabId,
    },
    Global,
}

impl From<AgentSessionScopeDocument> for AgentSessionScope {
    /// 将迁移 DTO 转成当前领域归属值，不把旧别名带入普通运行路径。
    ///
    /// @author kongweiguang
    fn from(scope: AgentSessionScopeDocument) -> Self {
        match scope {
            AgentSessionScopeDocument::Tab { tab_id } => Self::Tab { tab_id },
            AgentSessionScopeDocument::Global => Self::Global,
        }
    }
}

/// 与当前 Store 的持久 DTO 对齐，以领域恢复入口校验业务不变量，再由 toml_edit 原地规范化。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentSessionDocument {
    schema_version: u32,
    agent_session_id: AgentSessionId,
    agent_id: AgentProvider,
    #[serde(default)]
    launcher_key: Option<AgentLauncherKey>,
    #[serde(default)]
    permission_mode: Option<AgentLaunchPermissionMode>,
    title: String,
    created_at: String,
    updated_at: String,
    status: AgentSessionStatus,
    workspace_root: String,
    session_root: String,
    launch: AgentSessionLaunch,
    #[serde(default)]
    scope: Option<AgentSessionScopeDocument>,
    #[serde(default)]
    target: Option<AgentSessionTargetDocument>,
}

impl AgentSessionDocument {
    /// 与普通 Store 一样按实际 argv 校验显式权限；旧文件缺省时仍由领域推断，避免误报或改变策略。
    ///
    /// @author kongweiguang
    fn restore(self) -> AppResult<AgentSession> {
        let permission_mode = self.permission_mode;
        let session = AgentSession::restore(
            self.schema_version,
            self.agent_session_id,
            self.agent_id,
            self.launcher_key,
            self.title,
            self.created_at,
            self.updated_at,
            self.status,
            self.workspace_root,
            self.session_root,
            self.launch,
            self.scope.map(AgentSessionScope::from),
            self.target.map(AgentTargetBinding::from),
        )
        .map_err(|_| migration_corrupt())?;
        if permission_mode.is_some_and(|mode| mode != session.permission_mode) {
            return Err(migration_corrupt());
        }
        Ok(session)
    }
}

/// session.toml 的旧稳定目标键名只在迁移边界归一化到当前领域值对象。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentSessionTargetDocument {
    #[serde(default, alias = "bindingId")]
    binding_id: Option<String>,
    #[serde(
        default,
        rename = "binding_generation",
        alias = "generation",
        alias = "bindingGeneration"
    )]
    generation: u64,
    #[serde(default, alias = "paneId")]
    pane_id: Option<PaneId>,
    #[serde(default, alias = "tabId")]
    tab_id: Option<TabId>,
    #[serde(
        default,
        rename = "target_terminal_session_id",
        alias = "terminal_session_id",
        alias = "targetTerminalSessionId",
        alias = "terminalSessionId"
    )]
    terminal_session_id: Option<SessionId>,
    #[serde(default, alias = "targetRef")]
    target_ref: Option<String>,
    #[serde(default, alias = "targetKind")]
    target_kind: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    shell: Option<String>,
    #[serde(alias = "liveStatus")]
    live_status: AgentTargetLiveStatus,
    #[serde(default, alias = "lastSeenAt")]
    last_seen_at: Option<String>,
}

impl From<AgentSessionTargetDocument> for AgentTargetBinding {
    /// 保留目标定义和显式 terminal id；迁移只作领域校验，不把定义误当作 live 状态。
    ///
    /// @author kongweiguang
    fn from(target: AgentSessionTargetDocument) -> Self {
        Self {
            binding_id: target.binding_id,
            generation: target.generation,
            pane_id: target.pane_id,
            tab_id: target.tab_id,
            terminal_session_id: target.terminal_session_id,
            target_ref: target.target_ref,
            target_kind: target.target_kind,
            cwd: target.cwd,
            shell: target.shell,
            live_status: target.live_status,
            last_seen_at: target.last_seen_at,
        }
    }
}

/// 已知 Profile 映射贯穿每个会话；损坏会话/上下文/临时文件逐项验证备份隔离，其他会话正常迁移。
///
/// @author kongweiguang
pub(super) fn plan_agent_migration_with_profiles_outcome(
    root: &Path,
    profile_mapping: &BTreeMap<String, String>,
) -> AppResult<PlannerOutcome> {
    let mut outcome = PlannerOutcome::new();
    let Some(canonical_root) = canonical_root_if_present(root)? else {
        return Ok(outcome);
    };
    // 已提交批次中的会话不再重复读取；未提交 active 永远不会进入这个集合。
    let completed_sessions = super::journal::completed_agent_session_ids(&canonical_root)?;
    let agents_root = match existing_directory(&canonical_root.join("agents"), &canonical_root) {
        Ok(Some(dir)) => dir,
        Ok(None) => return Ok(outcome),
        Err(_) => {
            outcome.push_issue(
                "unsafe_agent_root",
                DataMigrationSubsystem::Agents,
                RecoveryImpact::Notice,
                Some("agents".to_owned()),
                Some("Agent 数据目录不是安全目录".to_owned()),
            );
            outcome.require_completion(PlannerCompletion::Deferred);
            return Ok(outcome);
        }
    };
    let sessions_root = match existing_directory(&agents_root.join("sessions"), &canonical_root) {
        Ok(Some(dir)) => dir,
        Ok(None) => return Ok(outcome),
        Err(_) => {
            outcome.push_issue(
                "unsafe_agent_root",
                DataMigrationSubsystem::Agents,
                RecoveryImpact::Notice,
                Some(SESSIONS_RELATIVE.to_owned()),
                Some("Agent 会话目录不是安全目录".to_owned()),
            );
            outcome.require_completion(PlannerCompletion::Deferred);
            return Ok(outcome);
        }
    };

    let mut entries = Vec::new();
    match fs::read_dir(&sessions_root) {
        Ok(reader) => {
            for entry in reader {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(_) => {
                        outcome.require_completion(PlannerCompletion::Deferred);
                        continue;
                    }
                };
                if entries.len() >= MAX_SESSION_COUNT {
                    outcome.push_issue(
                        "agent_session_limit_exceeded",
                        DataMigrationSubsystem::Agents,
                        RecoveryImpact::Notice,
                        Some(SESSIONS_RELATIVE.to_owned()),
                        Some("Agent 会话数量超出迁移上限，其余会话已跳过".to_owned()),
                    );
                    outcome.require_completion(PlannerCompletion::Deferred);
                    break;
                }
                entries.push(entry);
            }
        }
        Err(_) => {
            outcome.push_issue(
                "unsafe_agent_root",
                DataMigrationSubsystem::Agents,
                RecoveryImpact::Notice,
                Some(SESSIONS_RELATIVE.to_owned()),
                Some("Agent 会话目录不可读取".to_owned()),
            );
            outcome.require_completion(PlannerCompletion::Deferred);
            return Ok(outcome);
        }
    }
    entries.sort_by_key(|entry| entry.file_name());

    let mut read_bytes = 0usize;
    for entry in entries {
        let Some(raw_id) = entry.file_name().into_string().ok() else {
            outcome.push_issue(
                "unsafe_agent_session_entry",
                DataMigrationSubsystem::Agents,
                RecoveryImpact::Notice,
                Some(SESSIONS_RELATIVE.to_owned()),
                Some("Agent 会话目录名不是有效文本".to_owned()),
            );
            outcome.require_completion(PlannerCompletion::Deferred);
            continue;
        };
        let relative_entry = PathBuf::from(SESSIONS_RELATIVE).join(&raw_id);
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => {
                outcome.require_completion(PlannerCompletion::Deferred);
                continue;
            }
        };
        if file_type.is_symlink() {
            outcome.push_issue(
                "unsafe_agent_session_entry",
                DataMigrationSubsystem::Agents,
                RecoveryImpact::Notice,
                Some(relative_entry.to_string_lossy().replace('\\', "/")),
                Some("Agent 会话路径包含符号链接".to_owned()),
            );
            outcome.require_completion(PlannerCompletion::Deferred);
            continue;
        }
        if !file_type.is_dir() {
            if is_agent_temp_name(&raw_id) {
                push_agent_temp_plan(&mut outcome, &relative_entry, &raw_id);
            } else {
                outcome.push_quarantine(
                    DataMigrationSubsystem::Agents,
                    relative_entry,
                    "unexpected_agent_session_entry",
                    RecoveryImpact::Notice,
                    Some("Agent 会话目录下存在未识别的文件，已归档".to_owned()),
                    true,
                );
            }
            continue;
        }
        if completed_sessions.contains(&raw_id) {
            continue;
        }
        let id = match AgentSessionId::parse(&raw_id) {
            Ok(id) if validate_session_path_id(&id).is_ok() => id,
            _ => {
                if is_safe_relative_component(&raw_id) {
                    outcome.push_quarantine(
                        DataMigrationSubsystem::Agents,
                        relative_entry,
                        "corrupt_agent_session",
                        RecoveryImpact::FeatureUnavailable,
                        Some("Agent 会话标识无效，已整体归档".to_owned()),
                        true,
                    );
                } else {
                    outcome.require_completion(PlannerCompletion::Deferred);
                }
                continue;
            }
        };
        let session_root = match fs::canonicalize(entry.path()) {
            Ok(path) if path.starts_with(&canonical_root) && path.starts_with(&sessions_root) => {
                path
            }
            _ => {
                outcome.push_issue(
                    "unsafe_agent_session_entry",
                    DataMigrationSubsystem::Agents,
                    RecoveryImpact::Notice,
                    Some(relative_entry.to_string_lossy().replace('\\', "/")),
                    Some("Agent 会话目录越过数据根或不可读取".to_owned()),
                );
                outcome.require_completion(PlannerCompletion::Deferred);
                continue;
            }
        };

        if quarantine_stale_agent_temp_files(
            &canonical_root,
            &session_root,
            &relative_entry,
            &mut outcome,
        ) {
            // 暂存/事务文件已进入本轮隔离计划，下一轮会在干净会话目录上重新规划。
            continue;
        }
        match plan_one_session_salvage(
            &canonical_root,
            &session_root,
            &relative_entry,
            &id,
            &mut read_bytes,
            profile_mapping,
        ) {
            SessionSalvageResult::Salvaged(salvage) => {
                let edit_start = outcome.edits.len();
                outcome.edits.extend(salvage.edits);
                outcome.push_agent_batch(raw_id.clone(), edit_start..outcome.edits.len());
                for plan in salvage.quarantine {
                    outcome.push_quarantine_plan(plan);
                }
                outcome.issues.extend(salvage.issues);
            }
            SessionSalvageResult::Corrupt(detail) => {
                outcome.push_quarantine(
                    DataMigrationSubsystem::Agents,
                    relative_entry,
                    "corrupt_agent_session",
                    RecoveryImpact::FeatureUnavailable,
                    Some(detail.to_owned()),
                    true,
                );
            }
            SessionSalvageResult::Skipped(completion, detail) => {
                outcome.push_issue(
                    "agent_session_skipped",
                    DataMigrationSubsystem::Agents,
                    RecoveryImpact::Notice,
                    Some(relative_entry.to_string_lossy().replace('\\', "/")),
                    Some(detail.to_owned()),
                );
                outcome.require_completion(completion);
                if completion == PlannerCompletion::BatchRequired {
                    break;
                }
            }
        }
    }
    Ok(outcome)
}

/// Current 根 Agent 健康检查只归档明确损坏的会话/上下文，绝不把运行态 Ready/active 重写成迁移状态。
pub(super) fn inspect_current_agents_outcome(root: &Path) -> AppResult<PlannerOutcome> {
    let mut outcome = PlannerOutcome::new();
    let Some(canonical_root) = canonical_root_if_present(root)? else {
        return Ok(outcome);
    };
    let agents_root = match existing_directory(&canonical_root.join("agents"), &canonical_root) {
        Ok(Some(directory)) => directory,
        Ok(None) => return Ok(outcome),
        Err(_) => {
            outcome.push_issue(
                "unsafe_agent_root",
                DataMigrationSubsystem::Agents,
                RecoveryImpact::FeatureUnavailable,
                Some("agents".to_owned()),
                Some("Agent 数据目录不可用，原路径已保留".to_owned()),
            );
            return Ok(outcome);
        }
    };
    let sessions_root = match existing_directory(&agents_root.join("sessions"), &canonical_root) {
        Ok(Some(directory)) => directory,
        Ok(None) => return Ok(outcome),
        Err(_) => {
            outcome.push_issue(
                "unsafe_agent_root",
                DataMigrationSubsystem::Agents,
                RecoveryImpact::FeatureUnavailable,
                Some(SESSIONS_RELATIVE.to_owned()),
                Some("Agent 会话目录不可用，原路径已保留".to_owned()),
            );
            return Ok(outcome);
        }
    };
    let mut entries = Vec::new();
    match fs::read_dir(&sessions_root) {
        Ok(reader) => {
            for entry in reader {
                match entry {
                    Ok(entry) => entries.push(entry),
                    Err(_) => outcome.push_issue(
                        "unsafe_agent_session_entry",
                        DataMigrationSubsystem::Agents,
                        RecoveryImpact::FeatureUnavailable,
                        Some(SESSIONS_RELATIVE.to_owned()),
                        Some("Agent 会话目录条目暂时不可读".to_owned()),
                    ),
                }
            }
        }
        Err(_) => {
            outcome.push_issue(
                "unsafe_agent_root",
                DataMigrationSubsystem::Agents,
                RecoveryImpact::FeatureUnavailable,
                Some(SESSIONS_RELATIVE.to_owned()),
                Some("Agent 会话目录暂时不可读".to_owned()),
            );
            return Ok(outcome);
        }
    }
    entries.sort_by_key(|entry| entry.file_name());
    let mut read_bytes = 0usize;
    for entry in entries {
        let Some(raw_id) = entry.file_name().into_string().ok() else {
            outcome.push_issue(
                "unsafe_agent_session_entry",
                DataMigrationSubsystem::Agents,
                RecoveryImpact::FeatureUnavailable,
                Some(SESSIONS_RELATIVE.to_owned()),
                Some("Agent 会话目录名不是有效文本".to_owned()),
            );
            continue;
        };
        let relative_entry = PathBuf::from(SESSIONS_RELATIVE).join(&raw_id);
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => {
                outcome.push_issue(
                    "unsafe_agent_session_entry",
                    DataMigrationSubsystem::Agents,
                    RecoveryImpact::FeatureUnavailable,
                    Some(relative_entry.to_string_lossy().replace('\\', "/")),
                    Some("Agent 会话类型暂时不可读".to_owned()),
                );
                continue;
            }
        };
        if file_type.is_symlink() {
            outcome.push_issue(
                "unsafe_agent_session_entry",
                DataMigrationSubsystem::Agents,
                RecoveryImpact::FeatureUnavailable,
                Some(relative_entry.to_string_lossy().replace('\\', "/")),
                Some("Agent 会话路径包含符号链接，原路径已保留".to_owned()),
            );
            continue;
        }
        if !file_type.is_dir() {
            if is_agent_temp_name(&raw_id) && file_type.is_file() {
                push_agent_temp_plan(&mut outcome, &relative_entry, &raw_id);
            } else if file_type.is_file() {
                outcome.push_quarantine(
                    DataMigrationSubsystem::Agents,
                    relative_entry,
                    "unexpected_agent_session_entry",
                    RecoveryImpact::Notice,
                    Some("Agent 会话目录下存在未识别的普通文件，已归档".to_owned()),
                    true,
                );
            } else {
                outcome.push_issue(
                    "unsafe_agent_session_entry",
                    DataMigrationSubsystem::Agents,
                    RecoveryImpact::FeatureUnavailable,
                    Some(relative_entry.to_string_lossy().replace('\\', "/")),
                    Some("Agent 会话路径不是安全普通文件".to_owned()),
                );
            }
            continue;
        }
        let id = match AgentSessionId::parse(&raw_id) {
            Ok(id) if validate_session_path_id(&id).is_ok() => id,
            _ => {
                if is_safe_relative_component(&raw_id) {
                    outcome.push_quarantine(
                        DataMigrationSubsystem::Agents,
                        relative_entry,
                        "corrupt_agent_session",
                        RecoveryImpact::FeatureUnavailable,
                        Some("Agent 会话标识无效，已整体归档".to_owned()),
                        true,
                    );
                } else {
                    outcome.push_issue(
                        "unsafe_agent_session_entry",
                        DataMigrationSubsystem::Agents,
                        RecoveryImpact::FeatureUnavailable,
                        Some(relative_entry.to_string_lossy().replace('\\', "/")),
                        Some("Agent 会话标识不安全，原路径已保留".to_owned()),
                    );
                }
                continue;
            }
        };
        let session_root = match fs::canonicalize(entry.path()) {
            Ok(path) if path.starts_with(&canonical_root) && path.starts_with(&sessions_root) => {
                path
            }
            _ => {
                outcome.push_issue(
                    "unsafe_agent_session_entry",
                    DataMigrationSubsystem::Agents,
                    RecoveryImpact::FeatureUnavailable,
                    Some(relative_entry.to_string_lossy().replace('\\', "/")),
                    Some("Agent 会话目录越过数据根或暂时不可读".to_owned()),
                );
                continue;
            }
        };
        if preserve_current_agent_transaction_files(
            &canonical_root,
            &session_root,
            &relative_entry,
            &mut outcome,
        ) {
            continue;
        }
        match inspect_one_current_session(&canonical_root, &session_root, &id, &mut read_bytes) {
            CurrentSessionHealth::Healthy => {}
            CurrentSessionHealth::CorruptSession(detail) => {
                outcome.push_quarantine(
                    DataMigrationSubsystem::Agents,
                    relative_entry,
                    "corrupt_agent_session",
                    RecoveryImpact::FeatureUnavailable,
                    Some(detail.to_owned()),
                    true,
                );
            }
            CurrentSessionHealth::CorruptContext(relative, detail) => {
                outcome.push_quarantine(
                    DataMigrationSubsystem::Agents,
                    relative_entry.join(relative),
                    "corrupt_agent_context",
                    RecoveryImpact::Notice,
                    Some(detail.to_owned()),
                    true,
                );
            }
            CurrentSessionHealth::Deferred(detail) => {
                outcome.push_issue(
                    "agent_session_skipped",
                    DataMigrationSubsystem::Agents,
                    RecoveryImpact::Notice,
                    Some(relative_entry.to_string_lossy().replace('\\', "/")),
                    Some(detail.to_owned()),
                );
            }
        }
    }
    Ok(outcome)
}

enum CurrentSessionHealth {
    Healthy,
    CorruptSession(&'static str),
    CorruptContext(PathBuf, &'static str),
    Deferred(&'static str),
}

/// 只验证当前会话可读性，不执行 legacy alias、stale 或 provider 创建等写计划。
fn inspect_one_current_session(
    canonical_root: &Path,
    session_root: &Path,
    expected_id: &AgentSessionId,
    read_bytes: &mut usize,
) -> CurrentSessionHealth {
    let session_bytes = match read_optional_document(
        canonical_root,
        session_root,
        Path::new("session.toml"),
        MAX_SESSION_FILE_BYTES,
        read_bytes,
    ) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return CurrentSessionHealth::CorruptSession("Agent 会话元数据缺失"),
        Err(DocumentReadError::Corrupt) => {
            return if is_regular_file_without_symlink(&session_root.join("session.toml")) {
                CurrentSessionHealth::CorruptSession("Agent 会话元数据路径损坏")
            } else {
                CurrentSessionHealth::Deferred("Agent 会话元数据路径不安全，已保留")
            };
        }
        Err(DocumentReadError::TooLarge) => {
            return CurrentSessionHealth::Deferred("Agent 会话元数据超出健康检查上限");
        }
        Err(DocumentReadError::BudgetExceeded) => {
            return CurrentSessionHealth::Deferred("Agent 健康检查读取预算耗尽，剩余会话留待下轮");
        }
        Err(DocumentReadError::Io) => {
            return CurrentSessionHealth::Deferred("Agent 会话元数据暂时不可读");
        }
    };
    let Ok(session_text) = std::str::from_utf8(&session_bytes) else {
        return CurrentSessionHealth::CorruptSession("Agent 会话元数据不是有效 UTF-8");
    };
    let session_file: AgentSessionDocument = match toml::from_str(session_text) {
        Ok(document) => document,
        Err(_) => return CurrentSessionHealth::CorruptSession("Agent 会话元数据无法解析"),
    };
    let session = match session_file.restore() {
        Ok(session) => session,
        Err(_) => return CurrentSessionHealth::CorruptSession("Agent 会话领域校验失败"),
    };
    if session.agent_session_id.as_str() != expected_id.as_str() {
        return CurrentSessionHealth::CorruptSession("Agent 会话身份与目录不一致");
    }

    match read_optional_document(
        canonical_root,
        session_root,
        Path::new("provider.toml"),
        MAX_SESSION_FILE_BYTES,
        read_bytes,
    ) {
        Ok(None) => {}
        Ok(Some(bytes)) => {
            let valid = std::str::from_utf8(&bytes)
                .ok()
                .and_then(|text| toml::from_str::<AgentProviderSession>(text).ok())
                .is_some_and(|provider| {
                    provider.validate().is_ok() && provider.provider == session.agent_id
                });
            if !valid {
                return CurrentSessionHealth::CorruptSession("Agent provider 元数据损坏");
            }
        }
        Err(DocumentReadError::Corrupt) => {
            return if is_regular_file_without_symlink(&session_root.join("provider.toml")) {
                CurrentSessionHealth::CorruptSession("Agent provider 路径损坏")
            } else {
                CurrentSessionHealth::Deferred("Agent provider 路径不安全，已保留")
            };
        }
        Err(DocumentReadError::TooLarge)
        | Err(DocumentReadError::BudgetExceeded)
        | Err(DocumentReadError::Io) => {
            return CurrentSessionHealth::Deferred("Agent provider 暂时不可读或超出检查预算");
        }
    }

    for relative in [
        Path::new("context/mcp-endpoint.json"),
        Path::new("context/target-binding.json"),
        Path::new("context/terminal-snapshot.json"),
        Path::new("context/workspace-snapshot.json"),
    ] {
        let bytes = match read_optional_document(
            canonical_root,
            session_root,
            relative,
            MAX_CONTEXT_FILE_BYTES,
            read_bytes,
        ) {
            Ok(None) => continue,
            Ok(Some(bytes)) => bytes,
            Err(DocumentReadError::Corrupt) => {
                return if is_regular_file_without_symlink(&session_root.join(relative)) {
                    CurrentSessionHealth::CorruptContext(
                        relative.to_path_buf(),
                        "Agent 上下文路径损坏",
                    )
                } else {
                    CurrentSessionHealth::Deferred("Agent 上下文路径不安全，已保留")
                };
            }
            Err(DocumentReadError::TooLarge)
            | Err(DocumentReadError::BudgetExceeded)
            | Err(DocumentReadError::Io) => {
                return CurrentSessionHealth::Deferred("Agent 上下文暂时不可读或超出检查预算");
            }
        };
        match validate_current_context_document(&bytes, expected_id) {
            CurrentContextHealth::Healthy => {}
            CurrentContextHealth::Future => {
                return CurrentSessionHealth::Deferred("Agent 上下文使用未来 schema，已保留");
            }
            CurrentContextHealth::Corrupt => {
                return CurrentSessionHealth::CorruptContext(
                    relative.to_path_buf(),
                    "Agent 上下文内容损坏",
                );
            }
        }
    }
    CurrentSessionHealth::Healthy
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CurrentContextHealth {
    Healthy,
    Future,
    Corrupt,
}

/// 当前 context 只做 envelope 与身份检查；业务 runtime 字段由所属 Store 自己校验。
fn validate_current_context_document(
    bytes: &[u8],
    expected_id: &AgentSessionId,
) -> CurrentContextHealth {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return CurrentContextHealth::Corrupt;
    };
    let Some(object) = value.as_object() else {
        return CurrentContextHealth::Corrupt;
    };
    let Some(schema) = object.get("schemaVersion").and_then(Value::as_u64) else {
        return CurrentContextHealth::Corrupt;
    };
    if schema > 1 {
        return CurrentContextHealth::Future;
    }
    if schema != 1
        || object.get("agentSessionId").and_then(Value::as_str) != Some(expected_id.as_str())
        || object
            .get("generatedAt")
            .and_then(Value::as_str)
            .is_none_or(|value| value.trim().is_empty())
    {
        return CurrentContextHealth::Corrupt;
    }
    CurrentContextHealth::Healthy
}

struct SessionSalvage {
    edits: Vec<FileEdit>,
    quarantine: Vec<QuarantineItemPlan>,
    issues: Vec<DataMigrationIssue>,
}

enum SessionSalvageResult {
    Salvaged(SessionSalvage),
    Corrupt(&'static str),
    /// 资源保护或暂时性 I/O 限制：跳过该会话并记录 Notice，不归档、不误判为损坏。
    Skipped(PlannerCompletion, &'static str),
}

/// 文档读取失败分类：真实数据损坏与资源保护/暂时性 I/O 必须区分，
/// 否则预算耗尽或单文件超限会被误归类为 Corrupt 并隔离正常会话。
#[derive(Debug)]
enum DocumentReadError {
    /// 路径越界、符号链接、非普通文件等结构性损坏，可安全归档。
    Corrupt,
    /// 单文件超过大小上限，属于资源保护而非数据损坏。
    TooLarge,
    /// 累计读取预算耗尽，剩余项应跳过而非隔离。
    BudgetExceeded,
    /// 暂时性 I/O 或权限错误，保留原文件并提示。
    Io,
}

/// 会话根与 context 目录中的 Agent Store 临时文件先备份隔离，避免在混合提交态上继续规划。
fn quarantine_stale_agent_temp_files(
    canonical_root: &Path,
    session_root: &Path,
    relative_session: &Path,
    outcome: &mut PlannerOutcome,
) -> bool {
    let mut found = false;
    let mut directories = vec![(session_root.to_path_buf(), relative_session.to_path_buf())];
    if let Ok(Some(context_root)) =
        existing_directory(&session_root.join("context"), canonical_root)
    {
        directories.push((context_root, relative_session.join("context")));
    }
    for (directory, relative_directory) in directories {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        let mut entries = entries.filter_map(Result::ok).collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let Some(name) = entry.file_name().into_string().ok() else {
                continue;
            };
            if !is_agent_temp_name(&name) {
                continue;
            }
            found = true;
            let relative = relative_directory.join(&name);
            match entry.file_type() {
                Ok(file_type) if !file_type.is_symlink() && file_type.is_file() => {
                    push_agent_temp_plan(outcome, &relative, &name);
                }
                Ok(_) => outcome.push_issue(
                    "unsafe_agent_temp_path",
                    DataMigrationSubsystem::Agents,
                    RecoveryImpact::Notice,
                    Some(relative.to_string_lossy().replace('\\', "/")),
                    Some("Agent 临时文件不是可安全归档的普通文件".to_owned()),
                ),
                Err(_) => {}
            }
        }
    }
    found
}

fn is_agent_temp_name(name: &str) -> bool {
    name == JOURNAL_FILE || name.ends_with(STAGE_SUFFIX)
}

/// Current 根中的 Agent journal/stage 归运行态 Store 所有；数据迁移不能把可能活跃的证据当成孤儿。
fn preserve_current_agent_transaction_files(
    canonical_root: &Path,
    session_root: &Path,
    relative_session: &Path,
    outcome: &mut PlannerOutcome,
) -> bool {
    let mut directories = vec![session_root.to_path_buf()];
    if let Ok(Some(context)) = existing_directory(&session_root.join("context"), canonical_root) {
        directories.push(context);
    }
    let mut found = false;
    for directory in directories {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name();
            if name.to_str().is_some_and(is_agent_temp_name) {
                found = true;
            }
        }
    }
    if found {
        outcome.push_issue(
            "active_agent_workspace_transaction_preserved",
            DataMigrationSubsystem::Agents,
            RecoveryImpact::FeatureUnavailable,
            Some(relative_session.to_string_lossy().replace('\\', "/")),
            Some("Agent 运行态事务材料由所属 Store 恢复，数据迁移已保留原文件".to_owned()),
        );
    }
    found
}

fn push_agent_temp_plan(outcome: &mut PlannerOutcome, relative: &Path, name: &str) {
    let reason = if name == JOURNAL_FILE {
        "stale_agent_workspace_transaction"
    } else {
        "stale_agent_stage"
    };
    outcome.push_quarantine(
        DataMigrationSubsystem::Agents,
        relative,
        reason,
        RecoveryImpact::Notice,
        Some("未完成的 Agent 临时文件已归档并清理".to_owned()),
        true,
    );
}

fn is_safe_relative_component(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains('/')
        && !value.contains('\\')
        && !value.contains(':')
}

/// 只接受可作为单一路径组件的 session id，保持 Store 的旧标识语义并阻断路径跳转。
///
/// @author kongweiguang
fn validate_session_path_id(id: &AgentSessionId) -> AppResult<()> {
    let value = id.as_str();
    let mut components = Path::new(value).components();
    if value.trim().is_empty()
        || value.contains('/')
        || value.contains('\\')
        || value.contains(':')
        || value.chars().any(char::is_control)
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(migration_corrupt());
    }
    Ok(())
}

/// 校验固定目录不是符号链接且仍位于配置根内；缺失目录只表示没有可迁移 Agent 数据。
///
/// @author kongweiguang
fn existing_directory(path: &Path, canonical_root: &Path) -> AppResult<Option<PathBuf>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(migration_io_error(error)),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(migration_corrupt());
    }
    let canonical = fs::canonicalize(path).map_err(migration_io_error)?;
    if !canonical.starts_with(canonical_root) {
        return Err(migration_corrupt());
    }
    Ok(Some(canonical))
}

/// 读取配置根时不创建目录；不存在的根由 core 继续处理其他迁移器。
///
/// @author kongweiguang
fn canonical_root_if_present(root: &Path) -> AppResult<Option<PathBuf>> {
    match fs::canonicalize(root) {
        Ok(path) => {
            let metadata = fs::metadata(&path).map_err(migration_io_error)?;
            if !metadata.is_dir() {
                return Err(migration_corrupt());
            }
            Ok(Some(path))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(migration_io_error(error)),
    }
}

/// 单会话 salvage：session/provider 不可恢复时隔离整个目录，仅 context 损坏时只隔离该上下文。
///
/// 先完成会话名称身份校验再读取固定文件；所有中间编辑只存在于返回值，失败时不泄漏半成品。
///
/// @author kongweiguang
fn plan_one_session_salvage(
    canonical_root: &Path,
    session_root: &Path,
    relative_session: &Path,
    expected_id: &AgentSessionId,
    read_bytes: &mut usize,
    profile_mapping: &BTreeMap<String, String>,
) -> SessionSalvageResult {
    let session_bytes = match read_optional_document(
        canonical_root,
        session_root,
        Path::new("session.toml"),
        MAX_SESSION_FILE_BYTES,
        read_bytes,
    ) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return SessionSalvageResult::Corrupt("Agent 会话元数据缺失");
        }
        Err(DocumentReadError::Corrupt) => {
            return SessionSalvageResult::Corrupt("Agent 会话元数据路径不安全");
        }
        Err(DocumentReadError::TooLarge) => {
            return SessionSalvageResult::Skipped(
                PlannerCompletion::Deferred,
                "Agent 会话元数据超出单文件大小上限，已跳过",
            );
        }
        Err(DocumentReadError::BudgetExceeded) => {
            return SessionSalvageResult::Skipped(
                PlannerCompletion::BatchRequired,
                "Agent 迁移读取预算耗尽，剩余会话已跳过",
            );
        }
        Err(DocumentReadError::Io) => {
            return SessionSalvageResult::Skipped(
                PlannerCompletion::Deferred,
                "Agent 会话元数据暂时不可读取，已跳过",
            );
        }
    };
    let Ok(session_text) = std::str::from_utf8(&session_bytes) else {
        return SessionSalvageResult::Corrupt("Agent 会话元数据不是有效 UTF-8");
    };
    let session_file: AgentSessionDocument = match toml::from_str(session_text) {
        Ok(document) => document,
        Err(_) => return SessionSalvageResult::Corrupt("Agent 会话元数据无法解析"),
    };
    let scope_was_missing = session_file.scope.is_none();
    let mut session = match session_file.restore() {
        Ok(session) => session,
        Err(_) => return SessionSalvageResult::Corrupt("Agent 会话领域校验失败"),
    };
    if session.agent_session_id.as_str() != expected_id.as_str() {
        return SessionSalvageResult::Corrupt("Agent 会话身份与目录不一致");
    }

    let mut edits = Vec::new();
    match provider_document_migration(
        canonical_root,
        session_root,
        expected_id,
        &session,
        read_bytes,
    ) {
        Ok(Some(provider_edit)) => edits.push(provider_edit),
        Ok(None) => {}
        Err(ProviderMigrationError::Corrupt) => {
            return SessionSalvageResult::Corrupt("Agent provider 元数据损坏");
        }
        Err(ProviderMigrationError::Skipped(completion, detail)) => {
            return SessionSalvageResult::Skipped(completion, detail);
        }
    }

    if scope_was_missing {
        let scope = session
            .target
            .as_ref()
            .and_then(|target| target.tab_id.clone())
            .map(|tab_id| AgentSessionScope::Tab { tab_id })
            .unwrap_or(AgentSessionScope::Global);
        session.scope = Some(scope);
    }

    let mut document = match session_text.parse::<DocumentMut>() {
        Ok(document) => document,
        Err(_) => return SessionSalvageResult::Corrupt("Agent 会话元数据无法解析"),
    };
    let mut session_changed = match normalize_target_aliases(&mut document) {
        Ok(changed) => changed,
        Err(_) => return SessionSalvageResult::Corrupt("Agent 会话目标字段不兼容"),
    };
    session_changed |= match remap_session_profile_target(&mut document, profile_mapping) {
        Ok(changed) => changed,
        Err(_) => return SessionSalvageResult::Corrupt("Agent 会话目标字段不兼容"),
    };
    let Some(scope) = session.scope.as_ref() else {
        return SessionSalvageResult::Corrupt("Agent 会话缺少目标归属");
    };
    session_changed |= match normalize_session_scope(&mut document, scope, scope_was_missing) {
        Ok(changed) => changed,
        Err(_) => return SessionSalvageResult::Corrupt("Agent 会话目标归属不兼容"),
    };
    if session.status == AgentSessionStatus::Active {
        let Ok(now) = unix_timestamp_seconds() else {
            return SessionSalvageResult::Corrupt("Agent 迁移时钟不可用");
        };
        session.mark_cli_stale(now);
        document["status"] = value("stale");
        document["updated_at"] = value(session.updated_at.clone());
        session_changed = true;
    }
    if session_changed {
        edits.push(file_edit(
            expected_id,
            Path::new("session.toml"),
            session_bytes,
            document.to_string().into_bytes(),
        ));
    }

    let mut quarantine = Vec::new();
    let issues = Vec::new();
    let contexts = [
        Path::new("context/mcp-endpoint.json"),
        Path::new("context/target-binding.json"),
        Path::new("context/terminal-snapshot.json"),
    ];
    for relative in contexts {
        let transform_result = match relative.to_str() {
            Some("context/mcp-endpoint.json") => plan_context_salvage(
                canonical_root,
                session_root,
                expected_id,
                relative,
                read_bytes,
                &mut edits,
                migrate_mcp_endpoint_context,
            ),
            Some("context/target-binding.json") => plan_context_salvage(
                canonical_root,
                session_root,
                expected_id,
                relative,
                read_bytes,
                &mut edits,
                |bytes, id| {
                    migrate_target_binding_context_with_profiles(bytes, id, profile_mapping)
                },
            ),
            _ => plan_context_salvage(
                canonical_root,
                session_root,
                expected_id,
                relative,
                read_bytes,
                &mut edits,
                migrate_terminal_snapshot_context,
            ),
        };
        match transform_result {
            ContextSalvage::Clean => {}
            ContextSalvage::Quarantine => {
                quarantine.push(QuarantineItemPlan {
                    subsystem: DataMigrationSubsystem::Agents,
                    relative_path: relative_session.join(relative),
                    reason_code: "corrupt_agent_context".to_owned(),
                    impact: RecoveryImpact::Notice,
                    detail: Some("Agent 会话上下文损坏或不兼容，已单独归档".to_owned()),
                    remove_after_backup: true,
                });
            }
            ContextSalvage::Skipped(completion, detail) => {
                // 会话与 context 是同一关联集合；任一项未读完就整会话留待下轮，绝不提交半份。
                return SessionSalvageResult::Skipped(completion, detail);
            }
            ContextSalvage::UnsafePath => {
                return SessionSalvageResult::Skipped(
                    PlannerCompletion::Deferred,
                    "Agent 会话上下文路径不安全，整会话留待下轮",
                );
            }
        }
    }
    SessionSalvageResult::Salvaged(SessionSalvage {
        edits,
        quarantine,
        issues,
    })
}

enum ContextSalvage {
    Clean,
    Quarantine,
    /// 资源保护或暂时性 I/O：跳过该上下文并记录 Notice，不归档。
    Skipped(PlannerCompletion, &'static str),
    UnsafePath,
}

/// 单个 context 文件独立转换；真实损坏只隔离该文件，资源保护/暂时 I/O 只跳过并提示。
fn plan_context_salvage(
    canonical_root: &Path,
    session_root: &Path,
    id: &AgentSessionId,
    relative_path: &Path,
    read_bytes: &mut usize,
    edits: &mut Vec<FileEdit>,
    transform: impl FnOnce(&[u8], &AgentSessionId) -> AppResult<Option<Vec<u8>>>,
) -> ContextSalvage {
    match read_optional_document(
        canonical_root,
        session_root,
        relative_path,
        MAX_CONTEXT_FILE_BYTES,
        read_bytes,
    ) {
        Ok(None) => ContextSalvage::Clean,
        Ok(Some(before)) => match transform(&before, id) {
            Ok(Some(after)) => {
                edits.push(file_edit(id, relative_path, before, after));
                ContextSalvage::Clean
            }
            Ok(None) => ContextSalvage::Clean,
            Err(_) => ContextSalvage::Quarantine,
        },
        Err(DocumentReadError::Corrupt) => {
            if is_regular_file_without_symlink(&session_root.join(relative_path)) {
                ContextSalvage::Quarantine
            } else {
                ContextSalvage::UnsafePath
            }
        }
        Err(DocumentReadError::TooLarge) => ContextSalvage::Skipped(
            PlannerCompletion::Deferred,
            "Agent 上下文文件超出大小上限，已跳过",
        ),
        Err(DocumentReadError::BudgetExceeded) => ContextSalvage::Skipped(
            PlannerCompletion::BatchRequired,
            "Agent 迁移读取预算耗尽，剩余上下文已跳过",
        ),
        Err(DocumentReadError::Io) => ContextSalvage::Skipped(
            PlannerCompletion::Deferred,
            "Agent 上下文文件暂时不可读取，已跳过",
        ),
    }
}

fn is_regular_file_without_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|metadata| !metadata.file_type().is_symlink() && metadata.is_file())
}

/// 会话只改明确的 profile: 目标并保留 TOML 注释，其他 target_ref 不按字符串猜测。
fn remap_session_profile_target(
    document: &mut DocumentMut,
    mapping: &BTreeMap<String, String>,
) -> AppResult<bool> {
    let Some(target) = document.get_mut("target") else {
        return Ok(false);
    };
    let table = target.as_table_like_mut().ok_or_else(migration_corrupt)?;
    let replacement = table
        .get("target_ref")
        .and_then(Item::as_str)
        .and_then(|reference| {
            super::workspace::remap_reference(reference, "profile:", mapping, false)
        });
    let Some(replacement) = replacement else {
        return Ok(false);
    };
    let current = table
        .get_mut("target_ref")
        .and_then(Item::as_value_mut)
        .ok_or_else(migration_corrupt)?;
    let decor = current.decor().clone();
    *current = TomlValue::from(replacement);
    current.decor_mut().clone_from(&decor);
    Ok(true)
}

/// 仅在迁移边界把 session.toml target 的旧字段名改成 store 当前严格接受的 snake_case。
///
/// 双写同一语义字段时整份迁移失败；搬移 TOML 节点而不是重建文档，以保留值与装饰。
///
/// @author kongweiguang
fn normalize_target_aliases(document: &mut DocumentMut) -> AppResult<bool> {
    let Some(target) = document.as_table_mut().get_mut("target") else {
        return Ok(false);
    };
    match target {
        Item::Table(table) => normalize_target_table_aliases(table),
        Item::Value(TomlValue::InlineTable(table)) => normalize_target_table_aliases(table),
        _ => Err(migration_corrupt()),
    }
}

/// 归一化所有已知历史 target 键；不触碰未知字段，且发现多个别名或双键时拒绝清理。
///
/// @author kongweiguang
fn normalize_target_table_aliases(table: &mut impl TableLike) -> AppResult<bool> {
    const ALIASES: [(&str, &[&str]); 9] = [
        ("binding_id", &["bindingId"]),
        ("binding_generation", &["generation", "bindingGeneration"]),
        ("pane_id", &["paneId"]),
        ("tab_id", &["tabId"]),
        (
            "target_terminal_session_id",
            &[
                "terminal_session_id",
                "targetTerminalSessionId",
                "terminalSessionId",
            ],
        ),
        ("target_ref", &["targetRef"]),
        ("target_kind", &["targetKind"]),
        ("live_status", &["liveStatus"]),
        ("last_seen_at", &["lastSeenAt"]),
    ];

    let mut changed = false;
    for (canonical, aliases) in ALIASES {
        let present_aliases = aliases
            .iter()
            .copied()
            .filter(|alias| table.contains_key(alias))
            .collect::<Vec<_>>();
        if present_aliases.is_empty() {
            continue;
        }
        if table.contains_key(canonical) || present_aliases.len() != 1 {
            return Err(migration_corrupt());
        }

        let alias = present_aliases[0];
        let decor = table
            .key(alias)
            .ok_or_else(migration_corrupt)?
            .leaf_decor()
            .clone();
        let item = table.remove(alias).ok_or_else(migration_corrupt)?;
        if table.insert(canonical, item).is_some() {
            return Err(migration_corrupt());
        }
        let mut canonical_key = table.key_mut(canonical).ok_or_else(migration_corrupt)?;
        *canonical_key.leaf_decor_mut() = decor;
        changed = true;
    }
    Ok(changed)
}

/// 将旧 scope 的 tab_id 改为规范 tabId；缺少字段时只从此文件的已存目标归属迁移。
///
/// 双写或非法表结构拒绝迁移；插入缺失字段时写出当前领域序列化形式。
///
/// @author kongweiguang
fn normalize_session_scope(
    document: &mut DocumentMut,
    scope: &AgentSessionScope,
    missing: bool,
) -> AppResult<bool> {
    if missing {
        if document.as_table().contains_key("scope") {
            return Err(migration_corrupt());
        }
        let mut table = toml_edit::InlineTable::new();
        match scope {
            AgentSessionScope::Global => {
                table.insert("kind", TomlValue::from("global"));
            }
            AgentSessionScope::Tab { tab_id } => {
                table.insert("kind", TomlValue::from("tab"));
                table.insert("tabId", TomlValue::from(tab_id.as_str()));
            }
        }
        document["scope"] = Item::Value(TomlValue::InlineTable(table));
        return Ok(true);
    }

    let scope_item = document
        .as_table_mut()
        .get_mut("scope")
        .ok_or_else(migration_corrupt)?;
    match scope_item {
        Item::Table(table) => normalize_scope_table_alias(table),
        Item::Value(TomlValue::InlineTable(table)) => normalize_scope_table_alias(table),
        _ => Err(migration_corrupt()),
    }
}

/// 仅移动 scope 的历史字段节点，保留 TOML 注释并拒绝双写。
///
/// @author kongweiguang
fn normalize_scope_table_alias(table: &mut impl TableLike) -> AppResult<bool> {
    if !table.contains_key("tab_id") {
        return Ok(false);
    }
    if table.contains_key("tabId") {
        return Err(migration_corrupt());
    }
    let decor = table
        .key("tab_id")
        .ok_or_else(migration_corrupt)?
        .leaf_decor()
        .clone();
    let item = table.remove("tab_id").ok_or_else(migration_corrupt)?;
    if table.insert("tabId", item).is_some() {
        return Err(migration_corrupt());
    }
    *table
        .key_mut("tabId")
        .ok_or_else(migration_corrupt)?
        .leaf_decor_mut() = decor;
    Ok(true)
}

/// provider 迁移失败分类：结构性损坏可归档整会话，资源保护/暂时 I/O 只跳过。
enum ProviderMigrationError {
    Corrupt,
    Skipped(PlannerCompletion, &'static str),
}

/// 一次迁移创建缺失 provider 文件，或补齐可由当前启动策略恢复的 builtin 字段。
///
/// @author kongweiguang
fn provider_document_migration(
    canonical_root: &Path,
    session_root: &Path,
    expected_id: &AgentSessionId,
    session: &AgentSession,
    read_bytes: &mut usize,
) -> Result<Option<FileEdit>, ProviderMigrationError> {
    let before = match read_optional_document(
        canonical_root,
        session_root,
        Path::new("provider.toml"),
        MAX_SESSION_FILE_BYTES,
        read_bytes,
    ) {
        Ok(before) => before,
        Err(DocumentReadError::Corrupt) => return Err(ProviderMigrationError::Corrupt),
        Err(DocumentReadError::TooLarge) => {
            return Err(ProviderMigrationError::Skipped(
                PlannerCompletion::Deferred,
                "Agent provider 文件超出大小上限，已跳过",
            ));
        }
        Err(DocumentReadError::BudgetExceeded) => {
            return Err(ProviderMigrationError::Skipped(
                PlannerCompletion::BatchRequired,
                "Agent 迁移读取预算耗尽，provider 已跳过",
            ));
        }
        Err(DocumentReadError::Io) => {
            return Err(ProviderMigrationError::Skipped(
                PlannerCompletion::Deferred,
                "Agent provider 文件暂时不可读取，已跳过",
            ));
        }
    };
    let was_missing = before.is_none();
    let mut provider = if let Some(bytes) = before.as_ref() {
        let text = std::str::from_utf8(bytes).map_err(|_| ProviderMigrationError::Corrupt)?;
        toml::from_str::<AgentProviderSession>(text).map_err(|_| ProviderMigrationError::Corrupt)?
    } else {
        initial_provider_session(session.agent_id)
    };
    provider
        .validate()
        .map_err(|_| ProviderMigrationError::Corrupt)?;
    if provider.provider != session.agent_id {
        return Err(ProviderMigrationError::Corrupt);
    }
    let normalized = if was_missing {
        false
    } else {
        normalize_missing_builtin_resume_command(&mut provider)
            .map_err(|_| ProviderMigrationError::Corrupt)?
    };
    if !was_missing && !normalized {
        return Ok(None);
    }
    let serialized = toml::to_string_pretty(&provider)
        .map_err(|_| ProviderMigrationError::Corrupt)?
        .into_bytes();
    let edit = if let Some(before) = before {
        file_edit(expected_id, Path::new("provider.toml"), before, serialized)
    } else {
        file_creation_edit(expected_id, Path::new("provider.toml"), serialized)
    };
    Ok(Some(edit))
}

/// 只在迁移边界归一化缺失命令；先用当前 argv 策略验证 provider ID，避免写入不可恢复的 Pi 状态。
///
/// @author kongweiguang
fn normalize_missing_builtin_resume_command(
    provider: &mut AgentProviderSession,
) -> AppResult<bool> {
    if provider.provider == AgentProvider::Custom
        || !provider.resume_supported
        || provider.resume_command.is_some()
    {
        return Ok(false);
    }
    let Some(command) = initial_provider_session(provider.provider).resume_command else {
        return Err(migration_corrupt());
    };
    builtin_resume_argv(provider.provider, provider.provider_session_id.as_deref())?;
    provider.resume_command = Some(command);
    Ok(true)
}

/// 缺失固定 context/provider 文件保持缺失；结构性损坏返回 Corrupt，
/// 单文件超限/预算耗尽/暂时 I/O 分别返回 TooLarge/BudgetExceeded/Io，
/// 调用方据此决定跳过而非误归类为损坏归档。
///
/// @author kongweiguang
fn read_optional_document(
    canonical_root: &Path,
    session_root: &Path,
    relative_path: &Path,
    maximum_bytes: u64,
    total_bytes: &mut usize,
) -> Result<Option<Vec<u8>>, DocumentReadError> {
    let mut current = session_root.to_path_buf();
    let components = relative_path.components().collect::<Vec<_>>();
    if components.is_empty() {
        return Err(DocumentReadError::Corrupt);
    }
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(name) = component else {
            return Err(DocumentReadError::Corrupt);
        };
        current.push(name);
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(DocumentReadError::Io),
        };
        let is_file = index + 1 == components.len();
        if metadata.file_type().is_symlink() {
            return Err(DocumentReadError::Corrupt);
        }
        if is_file {
            if !metadata.is_file() {
                return Err(DocumentReadError::Corrupt);
            }
            if metadata.len() > maximum_bytes {
                return Err(DocumentReadError::TooLarge);
            }
        } else if !metadata.is_dir() {
            return Err(DocumentReadError::Corrupt);
        }
        let canonical = fs::canonicalize(&current).map_err(|_| DocumentReadError::Io)?;
        if !canonical.starts_with(canonical_root) || !canonical.starts_with(session_root) {
            return Err(DocumentReadError::Corrupt);
        }
        if is_file {
            let file = fs::File::open(&current).map_err(|_| DocumentReadError::Io)?;
            let opened = file.metadata().map_err(|_| DocumentReadError::Io)?;
            if !opened.is_file() {
                return Err(DocumentReadError::Corrupt);
            }
            if opened.len() > maximum_bytes {
                return Err(DocumentReadError::TooLarge);
            }
            let mut bytes = Vec::with_capacity(opened.len() as usize);
            file.take(maximum_bytes.saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|_| DocumentReadError::Io)?;
            if bytes.len() as u64 > maximum_bytes {
                return Err(DocumentReadError::TooLarge);
            }
            *total_bytes = match total_bytes.checked_add(bytes.len()) {
                Some(total) if total <= MAX_TOTAL_READ_BYTES => total,
                _ => return Err(DocumentReadError::BudgetExceeded),
            };
            return Ok(Some(bytes));
        }
    }
    Err(DocumentReadError::Corrupt)
}

/// 将合法的旧全局或本会话 scoped loopback endpoint 归空；其它 authority/path 一律保留并报错。
///
/// @author kongweiguang
fn migrate_mcp_endpoint_context(bytes: &[u8], id: &AgentSessionId) -> AppResult<Option<Vec<u8>>> {
    let (mut document, header_changed) = parse_context_json(bytes, id)?;
    let object = document.as_object_mut().ok_or_else(migration_corrupt)?;
    if required_string(object, "transport")? != "streamable-http"
        || !required_bool(object, "toolsOnly")?
    {
        return Err(migration_corrupt());
    }
    match required_nullable_string(object, "endpoint")? {
        None if header_changed => encode_context_json(&document).map(Some),
        None => Ok(None),
        Some(endpoint) => {
            validate_legacy_mcp_endpoint(endpoint, id)?;
            object.insert("endpoint".to_owned(), Value::Null);
            encode_context_json(&document).map(Some)
        }
    }
}

/// 仅接受旧 server 实际生成的 127.0.0.1 HTTP 路径和有效端口，不猜测 localhost 或未知路由。
///
/// @author kongweiguang
fn validate_legacy_mcp_endpoint(endpoint: &str, id: &AgentSessionId) -> AppResult<()> {
    let tail = endpoint
        .strip_prefix("http://127.0.0.1:")
        .ok_or_else(migration_corrupt)?;
    let slash = tail.find('/').ok_or_else(migration_corrupt)?;
    let port = &tail[..slash];
    if port.is_empty()
        || !port.bytes().all(|byte| byte.is_ascii_digit())
        || !port.parse::<u16>().ok().is_some_and(|port| port != 0)
    {
        return Err(migration_corrupt());
    }
    let path = &tail[slash..];
    let scoped = format!("/mcp/agents/{id}");
    if path != "/mcp" && path != scoped {
        return Err(migration_corrupt());
    }
    Ok(())
}

/// 将旧 Ready target 快照降为 stale，并清除 Agent CLI runtime owner；保留目标证据与未知 JSON 字段。
///
/// @author kongweiguang
/// 恢复 Agent target 上明确的 Profile 引用，同时延续现有 stale 转换和内容校验。
fn migrate_target_binding_context_with_profiles(
    bytes: &[u8],
    id: &AgentSessionId,
    profile_mapping: &BTreeMap<String, String>,
) -> AppResult<Option<Vec<u8>>> {
    let (mut document, header_changed) = parse_context_json(bytes, id)?;
    let object = document.as_object_mut().ok_or_else(migration_corrupt)?;
    let scope = object.get("scope").ok_or_else(migration_corrupt)?;
    let scope: AgentSessionScope =
        serde_json::from_value(scope.clone()).map_err(|_| migration_corrupt())?;
    if scope != AgentSessionScope::Global {
        return Err(migration_corrupt());
    }
    let binding_value = object.get_mut("binding").ok_or_else(migration_corrupt)?;
    let binding: TargetBindingContext =
        serde_json::from_value(binding_value.clone()).map_err(|_| migration_corrupt())?;
    if binding.status == AgentTargetLiveStatus::Ready
        && binding.target_terminal_session_id.is_none()
    {
        return Err(migration_corrupt());
    }
    binding.validate().map_err(|_| migration_corrupt())?;

    let binding_object = binding_value
        .as_object_mut()
        .ok_or_else(migration_corrupt)?;
    let mut changed = header_changed;
    if let Some(next) = binding_object
        .get("targetRef")
        .and_then(Value::as_str)
        .and_then(|reference| {
            super::workspace::remap_reference(reference, "profile:", profile_mapping, false)
        })
    {
        binding_object.insert("targetRef".to_owned(), Value::String(next));
        changed = true;
    }
    if binding.status == AgentTargetLiveStatus::Ready {
        binding_object.insert("status".to_owned(), Value::String("stale".to_owned()));
        binding_object.insert("stale".to_owned(), Value::Bool(true));
        changed = true;
    }

    let agent_terminal = object
        .get_mut("agentTerminal")
        .ok_or_else(migration_corrupt)?;
    match agent_terminal {
        Value::Null => {}
        Value::Object(terminal) => {
            let is_stopped = match required_string(terminal, "status")? {
                "starting" | "running" | "closing" | "exited" | "closed" | "failed" => false,
                "stopped" => true,
                _ => return Err(migration_corrupt()),
            };
            let session_id = required_nullable_string(terminal, "sessionId")?;
            if !is_stopped && session_id.is_none() {
                return Err(migration_corrupt());
            }
            if let Some(session_id) = session_id {
                SessionId::parse(session_id).map_err(|_| migration_corrupt())?;
                terminal.insert("sessionId".to_owned(), Value::Null);
                changed = true;
            }
            if !is_stopped {
                terminal.insert("status".to_owned(), Value::String("stopped".to_owned()));
                changed = true;
            }
        }
        _ => return Err(migration_corrupt()),
    }
    if changed {
        encode_context_json(&document).map(Some)
    } else {
        Ok(None)
    }
}

/// 与投影文件一致地读取 camelCase binding 字段；未知字段由原 JSON Value 保留而不参与重写。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TargetBindingContext {
    #[serde(default)]
    binding_id: Option<String>,
    generation: u64,
    status: AgentTargetLiveStatus,
    stale: bool,
    #[serde(default)]
    pane_id: Option<PaneId>,
    #[serde(default)]
    tab_id: Option<TabId>,
    #[serde(default)]
    target_terminal_session_id: Option<SessionId>,
    #[serde(default)]
    target_ref: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    shell: Option<String>,
    #[serde(default)]
    target_kind: Option<String>,
}

impl TargetBindingContext {
    /// 使用领域 Ready 约束校验目标快照，避免迁移把缺失 id 伪装成可重新验证定义。
    ///
    /// @author kongweiguang
    fn validate(&self) -> AppResult<()> {
        if self.stale
            != matches!(
                self.status,
                AgentTargetLiveStatus::Stale | AgentTargetLiveStatus::Closed
            )
        {
            return Err(migration_corrupt());
        }
        AgentTargetBinding {
            binding_id: self.binding_id.clone(),
            generation: self.generation,
            pane_id: self.pane_id.clone(),
            tab_id: self.tab_id.clone(),
            terminal_session_id: self.target_terminal_session_id.clone(),
            target_ref: self.target_ref.clone(),
            target_kind: self.target_kind.clone(),
            cwd: self.cwd.clone(),
            shell: self.shell.clone(),
            live_status: self.status,
            last_seen_at: None,
        }
        .validate()
        .map_err(|_| migration_corrupt())
    }
}

/// 清除 terminal-snapshot 的静态目标引用，但保留历史输出及所有计数、脱敏和截断元数据。
///
/// @author kongweiguang
fn migrate_terminal_snapshot_context(
    bytes: &[u8],
    id: &AgentSessionId,
) -> AppResult<Option<Vec<u8>>> {
    let (mut document, header_changed) = parse_context_json(bytes, id)?;
    let object = document.as_object_mut().ok_or_else(migration_corrupt)?;
    let target_id = required_nullable_string(object, "targetTerminalSessionId")?;
    let captured_bytes = required_u64(object, "capturedBytes")?;
    let max_bytes = required_u64(object, "maxBytes")?;
    let output = required_string(object, "output")?;
    if captured_bytes != output.len() as u64 || captured_bytes > max_bytes {
        return Err(migration_corrupt());
    }
    let _truncated = required_bool(object, "truncated")?;
    let _redacted = required_bool(object, "redacted")?;
    if let Some(target_id) = target_id {
        SessionId::parse(target_id).map_err(|_| migration_corrupt())?;
        object.insert("targetTerminalSessionId".to_owned(), Value::Null);
        encode_context_json(&document).map(Some)
    } else if header_changed {
        encode_context_json(&document).map(Some)
    } else {
        Ok(None)
    }
}

/// 仅在迁移边界转换已确认的 snake_case envelope 键，再核对身份并保留其它 JSON 字段。
///
/// @author kongweiguang
fn parse_context_json(bytes: &[u8], id: &AgentSessionId) -> AppResult<(Value, bool)> {
    let mut document: Value = serde_json::from_slice(bytes).map_err(|_| migration_corrupt())?;
    let object = document.as_object_mut().ok_or_else(migration_corrupt)?;
    let header_changed = normalize_context_header_aliases(object)?;
    if required_u64(object, "schemaVersion")? != 1
        || required_string(object, "agentSessionId")? != id.as_str()
        || required_string(object, "generatedAt")?.trim().is_empty()
    {
        return Err(migration_corrupt());
    }
    Ok((document, header_changed))
}

/// 归一化旧运行态文档的两个身份头；同一语义双写时失败闭合，避免选择不确定值。
///
/// @author kongweiguang
fn normalize_context_header_aliases(object: &mut Map<String, Value>) -> AppResult<bool> {
    let aliases = [
        ("schema_version", "schemaVersion"),
        ("agent_session_id", "agentSessionId"),
    ];
    let mut changed = false;
    for (legacy, current) in aliases {
        if !object.contains_key(legacy) {
            continue;
        }
        if object.contains_key(current) {
            return Err(migration_corrupt());
        }
        let value = object.remove(legacy).ok_or_else(migration_corrupt)?;
        object.insert(current.to_owned(), value);
        changed = true;
    }
    Ok(changed)
}

/// 把有限 JSON 文档重新编码并保留尾换行；输入中未知字段值不会被投影丢弃。
///
/// @author kongweiguang
fn encode_context_json(document: &Value) -> AppResult<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(document).map_err(|error| {
        AppError::infrastructure_with_source("Agent context migration encoding failed", error)
    })?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// 读取 JSON object 必填 string，不把缺失或 null 当作空值兼容。
///
/// @author kongweiguang
fn required_string<'a>(object: &'a Map<String, Value>, key: &str) -> AppResult<&'a str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(migration_corrupt)
}

/// 读取 JSON object 必填 unsigned integer，拒绝负数、浮点和缺失字段。
///
/// @author kongweiguang
fn required_u64(object: &Map<String, Value>, key: &str) -> AppResult<u64> {
    object
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(migration_corrupt)
}

/// 读取 JSON object 必填 bool，保留 false 与缺失之间的 schema 区别。
///
/// @author kongweiguang
fn required_bool(object: &Map<String, Value>, key: &str) -> AppResult<bool> {
    object
        .get(key)
        .and_then(Value::as_bool)
        .ok_or_else(migration_corrupt)
}

/// 读取 schema 中必填但允许 null 的 string，拒绝静默补写缺失目标字段。
///
/// @author kongweiguang
fn required_nullable_string<'a>(
    object: &'a Map<String, Value>,
    key: &str,
) -> AppResult<Option<&'a str>> {
    match object.get(key) {
        Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        _ => Err(migration_corrupt()),
    }
}

/// 生成相对配置根的固定文件 edit，事务层可据 before 哈希拒绝外部并发修改。
///
/// @author kongweiguang
fn file_edit(
    id: &AgentSessionId,
    document_path: &Path,
    before: Vec<u8>,
    after: Vec<u8>,
) -> FileEdit {
    FileEdit {
        relative_path: PathBuf::from(SESSIONS_RELATIVE)
            .join(id.as_str())
            .join(document_path),
        before: Some(before),
        after,
    }
}

/// 为已验证的旧会话创建固定 provider 文件；before=None 让 core 用独占 CAS 拒绝并发新增。
///
/// @author kongweiguang
fn file_creation_edit(id: &AgentSessionId, document_path: &Path, after: Vec<u8>) -> FileEdit {
    FileEdit {
        relative_path: PathBuf::from(SESSIONS_RELATIVE)
            .join(id.as_str())
            .join(document_path),
        before: None,
        after,
    }
}

/// 生成与 AgentSession::mark_cli_stale 一致的 Unix 秒字符串；时钟异常不能伪造成功时间。
///
/// @author kongweiguang
fn unix_timestamp_seconds() -> AppResult<String> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| {
            AppError::infrastructure_with_source("Agent migration clock failed", error)
        })?
        .as_secs();
    Ok(seconds.to_string())
}

/// 固定脱敏错误区域，避免把用户路径、文档正文或 provider 数据放进公开诊断。
///
/// @author kongweiguang
fn migration_corrupt() -> AppError {
    AppError::configuration_corrupt("Agent data migration")
}

/// 读取错误保留内部 source 供诊断，公开文案不展开文件路径和内容。
///
/// @author kongweiguang
fn migration_io_error(error: io::Error) -> AppError {
    AppError::infrastructure_with_source("Agent migration input could not be read", error)
}

#[cfg(test)]
#[path = "../../tests/support/agent_data_migration_unit.rs"]
mod tests;
