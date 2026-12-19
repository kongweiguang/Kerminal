//! Vault schema 1 的一次性 AAD 元数据修复；普通运行时 reader 不承担旧字段兜底。
//!
//! @author kongweiguang

use std::{collections::HashSet, fs, io, path::Path, str};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use kerminal_application::{
    AppError, AppResult,
    data_migration::{DataMigrationSubsystem, RecoveryImpact},
};
use kerminal_domain::connections::{
    CredentialRef,
    credentials::{CredentialKind, CredentialReference},
};
use serde::Deserialize;
use toml_edit::{DocumentMut, Item, Value};

use super::workspace::outcome::{PlannerCompletion, PlannerOutcome};
use super::{FileEdit, profile_hosts};
use crate::vault::profile_migration::{self, MigrationKeyHealth};

const VAULT_RELATIVE_PATH: &str = "secrets/vault.toml";
const VAULT_KEY_RELATIVE_PATH: &str = "secrets/vault-key.toml";
const CURRENT_ALGORITHM: &str = "xchacha20poly1305";
const NONCE_BYTES: usize = 24;
const AUTH_TAG_BYTES: usize = 16;

/// 只反序列化检查 schema 字段；未知 TOML 字段由 DocumentMut 原位保留。
#[derive(Deserialize)]
struct VaultDocument {
    schema_version: u32,
    #[serde(default)]
    entries: Vec<VaultEntryDocument>,
}

/// 描述 schema 1 的必要密文元数据，不读取 key 或尝试解密凭据正文。
#[derive(Deserialize)]
struct VaultEntryDocument {
    id: String,
    kind: String,
    algorithm: String,
    key_id: String,
    #[serde(default)]
    associated_data: Option<String>,
    nonce: String,
    ciphertext: String,
    created_at: String,
    updated_at: String,
}

/// 只为明确旧格式补 AAD 的可逆元数据表示，密钥、nonce 与 ciphertext 都不参与改写。
struct AadUpdate {
    id: String,
    encoded: String,
}

/// 一次迁移中的 vault 规划：损坏库与配套 key 作为同一原子恢复对备份，
/// 只移除损坏的 vault.toml，让启动以空库继续且保留全部原密文供人工恢复。
///
/// @author kongweiguang
pub(super) fn plan_vault_migration_outcome(root: &Path) -> AppResult<PlannerOutcome> {
    let mut outcome = PlannerOutcome::new();
    match inspect_vault_source(root)? {
        VaultSourceState::Missing => {
            if let Some(failure) = vault_key_pair_failure(root, false) {
                return Ok(failure);
            }
            return Ok(outcome);
        }
        VaultSourceState::Unsafe(detail) => {
            outcome.push_issue(
                "unsafe_vault_path",
                DataMigrationSubsystem::Vault,
                RecoveryImpact::FeatureUnavailable,
                Some(VAULT_RELATIVE_PATH.to_owned()),
                Some(detail.to_owned()),
            );
            outcome.require_completion(PlannerCompletion::Deferred);
            return Ok(outcome);
        }
        VaultSourceState::Regular(before) => match plan_vault_bytes(before) {
            Ok(edit) => {
                // 只有结构有效的 vault 才检查配套 key；损坏 vault 沿用原有整对保留策略。
                if let Some(failure) = vault_key_pair_failure(root, true) {
                    return Ok(failure);
                }
                if let Some(edit) = edit {
                    outcome.push_edit(edit);
                }
            }
            Err(_) => {
                outcome.push_quarantine(
                    DataMigrationSubsystem::Vault,
                    VAULT_RELATIVE_PATH,
                    "corrupt_vault",
                    RecoveryImpact::FeatureUnavailable,
                    Some("凭据库无法解析或不符合当前格式，已保留原密文".to_owned()),
                    true,
                );
                if has_regular_key_file(root) {
                    outcome.push_quarantine(
                        DataMigrationSubsystem::Vault,
                        VAULT_KEY_RELATIVE_PATH,
                        "vault_key_preserved",
                        RecoveryImpact::FeatureUnavailable,
                        Some("凭据库密钥已随损坏库一起归档".to_owned()),
                        false,
                    );
                }
            }
        },
    }
    Ok(outcome)
}

/// 当前 marker 路径只验证 vault 是否可识别；有效库不产生格式迁移编辑，损坏时仍安全隔离。
///
/// @author kongweiguang
pub(super) fn inspect_current_vault_outcome(root: &Path) -> AppResult<PlannerOutcome> {
    let mut outcome = PlannerOutcome::new();
    match inspect_vault_source(root)? {
        VaultSourceState::Missing => {
            if let Some(failure) = vault_key_pair_failure(root, false) {
                return Ok(failure);
            }
        }
        VaultSourceState::Unsafe(detail) => {
            outcome.push_issue(
                "unsafe_vault_path",
                DataMigrationSubsystem::Vault,
                RecoveryImpact::FeatureUnavailable,
                Some(VAULT_RELATIVE_PATH.to_owned()),
                Some(detail.to_owned()),
            );
            outcome.require_completion(PlannerCompletion::Deferred);
        }
        VaultSourceState::Regular(before) => {
            if let Ok(before) = plan_vault_bytes(before) {
                let _ = before;
                if let Some(failure) = vault_key_pair_failure(root, true) {
                    return Ok(failure);
                }
            } else {
                outcome.push_quarantine(
                    DataMigrationSubsystem::Vault,
                    VAULT_RELATIVE_PATH,
                    "corrupt_vault",
                    RecoveryImpact::FeatureUnavailable,
                    Some("凭据库无法解析或不符合当前格式，已保留原密文".to_owned()),
                    true,
                );
                if has_regular_key_file(root) {
                    outcome.push_quarantine(
                        DataMigrationSubsystem::Vault,
                        VAULT_KEY_RELATIVE_PATH,
                        "vault_key_preserved",
                        RecoveryImpact::FeatureUnavailable,
                        Some("凭据库密钥已随损坏库一起归档".to_owned()),
                        false,
                    );
                }
            }
        }
    }
    Ok(outcome)
}

///损坏 key 会使已有 vault 无法安全续写；将有效 vault 一并隔离，避免下一轮误判为可新建密钥。
fn vault_key_pair_failure(root: &Path, vault_present: bool) -> Option<PlannerOutcome> {
    let health = profile_migration::inspect_migration_key_health(root);
    match health {
        MigrationKeyHealth::Missing | MigrationKeyHealth::Valid => None,
        MigrationKeyHealth::Corrupt
            if !vault_present && !profile_hosts::profiles_require_credentials(root) =>
        {
            // 已归档损坏 vault 后留下的孤立 key 只作历史证据；没有环境需要密封时无需删除。
            None
        }
        MigrationKeyHealth::Corrupt => {
            let mut outcome = PlannerOutcome::new();
            outcome.push_quarantine(
                DataMigrationSubsystem::Vault,
                VAULT_KEY_RELATIVE_PATH,
                "corrupt_vault_key",
                RecoveryImpact::FeatureUnavailable,
                Some("凭据密钥结构损坏，已保留原件".to_owned()),
                true,
            );
            if vault_present {
                outcome.push_quarantine(
                    DataMigrationSubsystem::Vault,
                    VAULT_RELATIVE_PATH,
                    "vault_pair_invalidated",
                    RecoveryImpact::FeatureUnavailable,
                    Some("密钥损坏使配对密文不可安全续写，已共同保留".to_owned()),
                    true,
                );
            }
            Some(outcome)
        }
        MigrationKeyHealth::Unsafe | MigrationKeyHealth::Unreadable => {
            let mut outcome = PlannerOutcome::new();
            outcome.push_issue(
                if health == MigrationKeyHealth::Unsafe {
                    "unsafe_vault_key_path"
                } else {
                    "vault_key_check_deferred"
                },
                DataMigrationSubsystem::Vault,
                RecoveryImpact::FeatureUnavailable,
                Some(VAULT_KEY_RELATIVE_PATH.to_owned()),
                Some("凭据密钥无法安全读取，原文件已保留".to_owned()),
            );
            outcome.require_completion(PlannerCompletion::Deferred);
            Some(outcome)
        }
    }
}

enum VaultSourceState {
    Missing,
    Unsafe(&'static str),
    Regular(Vec<u8>),
}

/// 只读分类 vault 源；路径链接或非普通目录都转为可见提示，不在这里抛错阻断启动。
fn inspect_vault_source(root: &Path) -> AppResult<VaultSourceState> {
    let root_metadata = match fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(VaultSourceState::Missing);
        }
        Err(error) => return Err(storage_error("读取凭据库根目录失败", error)),
    };
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Ok(VaultSourceState::Unsafe("凭据数据根不是安全目录"));
    }
    let secrets_path = root.join("secrets");
    let secrets_metadata = match fs::symlink_metadata(&secrets_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(VaultSourceState::Missing);
        }
        Err(error) => return Err(storage_error("读取凭据目录失败", error)),
    };
    if secrets_metadata.file_type().is_symlink() || !secrets_metadata.is_dir() {
        return Ok(VaultSourceState::Unsafe("凭据目录不是安全目录"));
    }
    let vault_path = root.join(VAULT_RELATIVE_PATH);
    let vault_metadata = match fs::symlink_metadata(&vault_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(VaultSourceState::Missing);
        }
        Err(error) => return Err(storage_error("读取凭据库文件状态失败", error)),
    };
    if vault_metadata.file_type().is_symlink() || !vault_metadata.is_file() {
        return Ok(VaultSourceState::Unsafe(
            "凭据库路径不是可安全读取的普通文件",
        ));
    }
    let source = match fs::read(&vault_path) {
        Ok(source) => source,
        Err(_) => return Ok(VaultSourceState::Unsafe("凭据库文件不可读取")),
    };
    Ok(VaultSourceState::Regular(source))
}

/// 仅普通文件 key 可进入同一恢复操作；链接或缺失 key 不伪造配对归档。
fn has_regular_key_file(root: &Path) -> bool {
    fs::symlink_metadata(root.join(VAULT_KEY_RELATIVE_PATH))
        .is_ok_and(|metadata| !metadata.file_type().is_symlink() && metadata.is_file())
}

/// 对已读取的 vault 字节执行现有 schema 1 AAD 规划，供迁移入口与结果分类共用。
///
/// @author kongweiguang
fn plan_vault_bytes(before: Vec<u8>) -> AppResult<Option<FileEdit>> {
    let source = str::from_utf8(&before).map_err(|_| invalid_vault())?;
    let parsed: VaultDocument = toml::from_str(source).map_err(|_| invalid_vault())?;
    if parsed.schema_version != 1 {
        return Err(invalid_vault());
    }

    let mut ids = HashSet::with_capacity(parsed.entries.len());
    let mut updates = Vec::new();
    for entry in &parsed.entries {
        if !ids.insert(entry.id.as_str()) {
            return Err(invalid_vault());
        }
        if let Some(encoded) = validate_entry(entry)? {
            updates.push(AadUpdate {
                id: entry.id.clone(),
                encoded,
            });
        }
    }
    if updates.is_empty() {
        return Ok(None);
    }

    let mut document = source.parse::<DocumentMut>().map_err(|_| invalid_vault())?;
    apply_aad_updates(&mut document, &parsed.entries, &updates)?;
    let after = document.to_string().into_bytes();
    if after == before {
        return Err(invalid_vault());
    }
    Ok(Some(FileEdit {
        relative_path: VAULT_RELATIVE_PATH.into(),
        before: Some(before),
        after,
    }))
}

/// 校验每条密文引用与 host 值对象，并仅为缺失 AAD 生成当前 writer 的等价编码。
///
/// @author kongweiguang
fn validate_entry(entry: &VaultEntryDocument) -> AppResult<Option<String>> {
    let reference = CredentialRef::new(entry.id.clone()).map_err(|_| invalid_vault())?;
    CredentialKind::parse(&entry.kind).map_err(|_| invalid_vault())?;
    // 应用自身的服务引用（如 MCP 令牌）不是七段 host 凭据，但仍以 id 作为 AAD 解密。
    let host_reference = CredentialReference::parse(reference).ok();
    let service_reference = is_service_reference(entry.id.as_str());
    if host_reference.is_none() && !service_reference
        || entry.algorithm != CURRENT_ALGORITHM
        || entry.key_id.trim().is_empty()
        || entry.created_at.trim().is_empty()
        || entry.updated_at.trim().is_empty()
    {
        return Err(invalid_vault());
    }
    if let Some(parsed_reference) = host_reference
        && parsed_reference.reference().as_str() != entry.id
    {
        return Err(invalid_vault());
    }

    let nonce = BASE64.decode(&entry.nonce).map_err(|_| invalid_vault())?;
    let ciphertext = BASE64
        .decode(&entry.ciphertext)
        .map_err(|_| invalid_vault())?;
    if nonce.len() != NONCE_BYTES || ciphertext.len() < AUTH_TAG_BYTES {
        return Err(invalid_vault());
    }

    match entry.associated_data.as_deref() {
        Some(value) if !value.is_empty() => {
            let decoded = BASE64.decode(value).map_err(|_| invalid_vault())?;
            if decoded != entry.id.as_bytes() {
                return Err(invalid_vault());
            }
            Ok(None)
        }
        _ => Ok(Some(BASE64.encode(entry.id.as_bytes()))),
    }
}

/// 服务引用的协议与版本段固定，服务名只允许安全字符，避免把任意损坏 id 当成可迁移项。
///
/// @author kongweiguang
fn is_service_reference(value: &str) -> bool {
    let mut parts = value.split(':');
    let (Some("service"), Some("kerminal"), Some(service), Some("v1"), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return false;
    };
    !service.is_empty()
        && service
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// 只修改 entries 中指定的 AAD 值，并保留 TOML decor、未知字段、注释和其它条目顺序。
///
/// @author kongweiguang
fn apply_aad_updates(
    document: &mut DocumentMut,
    entries: &[VaultEntryDocument],
    updates: &[AadUpdate],
) -> AppResult<()> {
    let update_by_id = updates
        .iter()
        .map(|update| (update.id.as_str(), update.encoded.as_str()))
        .collect::<std::collections::HashMap<_, _>>();
    let Some(item) = document.get_mut("entries") else {
        return Err(invalid_vault());
    };

    match item {
        Item::ArrayOfTables(tables) => {
            if tables.len() != entries.len() {
                return Err(invalid_vault());
            }
            for (table, parsed) in tables.iter_mut().zip(entries) {
                let id = table
                    .get("id")
                    .and_then(Item::as_str)
                    .ok_or_else(invalid_vault)?;
                if id != parsed.id {
                    return Err(invalid_vault());
                }
                if let Some(encoded) = update_by_id.get(id) {
                    set_table_string(table, "associated_data", encoded)?;
                }
            }
        }
        Item::Value(Value::Array(array)) => {
            if array.len() != entries.len() {
                return Err(invalid_vault());
            }
            for (value, parsed) in array.iter_mut().zip(entries) {
                let table = value.as_inline_table_mut().ok_or_else(invalid_vault)?;
                let id = table
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid_vault)?;
                if id != parsed.id {
                    return Err(invalid_vault());
                }
                if let Some(encoded) = update_by_id.get(id) {
                    set_inline_string(table, "associated_data", encoded);
                }
            }
        }
        _ => return Err(invalid_vault()),
    }
    Ok(())
}

/// 更新标准 TOML 表字段时保留原字符串的空白与行尾注释，缺失字段只插入一项。
///
/// @author kongweiguang
fn set_table_string(table: &mut toml_edit::Table, key: &str, replacement: &str) -> AppResult<()> {
    if let Some(item) = table.get_mut(key) {
        let value = item.as_value_mut().ok_or_else(invalid_vault)?;
        let decor = value.decor().clone();
        *value = Value::from(replacement);
        value.decor_mut().clone_from(&decor);
    } else {
        table.insert(key, toml_edit::value(replacement));
    }
    Ok(())
}

/// 更新 inline table 中的 AAD，同时沿用现有值的行内装饰。
///
/// @author kongweiguang
fn set_inline_string(table: &mut toml_edit::InlineTable, key: &str, replacement: &str) {
    if let Some(value) = table.get_mut(key) {
        let decor = value.decor().clone();
        *value = Value::from(replacement);
        value.decor_mut().clone_from(&decor);
    } else {
        table.insert(key, Value::from(replacement));
    }
}

/// 迁移错误只输出静态分类，不把 credential ref、密文或本机路径写入日志。
///
/// @author kongweiguang
fn invalid_vault() -> AppError {
    AppError::invalid("凭据 vault 不符合当前 schema 1 格式")
}

/// 文件系统错误保留底层诊断类型，但上下文不包含用户数据正文。
///
/// @author kongweiguang
fn storage_error(context: &'static str, source: io::Error) -> AppError {
    AppError::infrastructure_with_source(context, source)
}

#[cfg(test)]
#[path = "../../tests/support/data_migration_vault_unit.rs"]
mod tests;
