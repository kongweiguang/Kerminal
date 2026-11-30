//! 远端同步清单、本机基线状态、连接配置与老 Git 迁移提示的持久化模型。
//!
//! 所有本地文件统一保存在 `<config-root>/sync/` 下，绝不参与跨设备上传，
//! 并使用共享原子提交原语写盘以避免中断留下半写 JSON/TOML。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Duration, Utc};
use kerminal_application::{
    AppError, AppResult,
    configuration_sync::{
        SyncBackendConfig, SyncConflictItem, SyncEntityCounts, SyncEntityKind, SyncPreferences,
    },
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::storage::{AtomicCommitError, CommitMode, commit_staged_file};

pub(crate) const SYNC_DIR_NAME: &str = "sync";
pub(crate) const SYNC_CONFIG_FILE: &str = "config.toml";
pub(crate) const SYNC_STATE_FILE: &str = "state.json";
pub(crate) const LEGACY_GIT_NOTICE_FILE: &str = "legacy-git-notice.json";
pub(crate) const MANIFEST_SCHEMA_VERSION: u32 = 1;
pub(crate) const CONFIG_SCHEMA_VERSION: u32 = 1;
pub(crate) const STATE_SCHEMA_VERSION: u32 = 1;
/// 已删除实体的软删除墓碑保留天数，防止长时间离线设备上线后复活已删条目。
const TOMBSTONE_RETENTION_DAYS: i64 = 30;
const MAX_LOCAL_SYNC_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// 远端 `manifest.enc` 解密后的完整同步清单。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncManifest {
    pub schema_version: u32,
    pub revision: u64,
    pub updated_at: String,
    pub device_id: String,
    #[serde(default)]
    pub entities: BTreeMap<String, ManifestEntity>,
    #[serde(default)]
    pub tombstones: BTreeMap<String, ManifestTombstone>,
}

impl SyncManifest {
    /// 为空远端构造初始清单；首次同步提交后会递增为 revision 1。
    pub(crate) fn empty(device_id: impl Into<String>) -> Self {
        Self {
            schema_version: MANIFEST_SCHEMA_VERSION,
            revision: 0,
            updated_at: Utc::now().to_rfc3339(),
            device_id: device_id.into(),
            entities: BTreeMap::new(),
            tombstones: BTreeMap::new(),
        }
    }

    /// 清理超过保留期的旧墓碑，控制清单体积长期有界。
    pub(crate) fn prune_expired_tombstones(&mut self, now: DateTime<Utc>) {
        let cutoff = now - Duration::days(TOMBSTONE_RETENTION_DAYS);
        self.tombstones.retain(|_, tombstone| {
            DateTime::parse_from_rfc3339(&tombstone.deleted_at)
                .map(|ts| ts.with_timezone(&Utc) >= cutoff)
                .unwrap_or(true)
        });
    }
}

/// 清单中单个活跃实体的内容寻址与元信息。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManifestEntity {
    pub kind: SyncEntityKind,
    pub display_name: String,
    /// 实体规范化明文字节的 SHA-256，用于判定是否发生语义变化。
    pub content_hash: String,
    /// 远端不可变密文块路径（`blobs/<sha256>.enc` 中的哈希标识）。
    pub blob_hash: String,
    pub updated_at: String,
    pub device_id: String,
}

/// 清单中已删除实体的墓碑记录。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManifestTombstone {
    pub kind: SyncEntityKind,
    pub display_name: String,
    pub deleted_at: String,
    pub device_id: String,
}

/// 本机 `<config-root>/sync/config.toml` 非敏感配置。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersistedSyncConfig {
    pub schema_version: u32,
    pub enabled: bool,
    pub device_id: String,
    pub backend: SyncBackendConfig,
    #[serde(default)]
    pub preferences: SyncPreferences,
}

/// 本机基线中单个实体的上次同步记录。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BaseEntityRecord {
    pub kind: SyncEntityKind,
    pub display_name: String,
    pub content_hash: String,
    pub blob_hash: String,
    pub updated_at: String,
}

/// 持久化暂存的单条未决冲突，包含用户裁决所需的远端元信息。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PendingConflictRecord {
    pub item: SyncConflictItem,
    pub local_content_hash: Option<String>,
    pub remote_content_hash: Option<String>,
    pub remote_blob_hash: Option<String>,
}

/// 本机 `<config-root>/sync/state.json` 同步基线与未知结果门禁。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalSyncState {
    pub schema_version: u32,
    pub device_id: String,
    pub last_sync_at: Option<String>,
    pub last_revision: Option<u64>,
    pub last_manifest_etag: Option<String>,
    #[serde(default)]
    pub outcome_unknown: bool,
    #[serde(default)]
    pub base_entities: BTreeMap<String, BaseEntityRecord>,
    /// 上次同步确认的跨端设置 JSON 基线，供字段级三方合并使用。
    #[serde(default)]
    pub settings_base: Option<serde_json::Value>,
    /// 上次同步确认的主机分组 JSON 基线，供按组 ID 集合三方合并使用。
    #[serde(default)]
    pub host_groups_base: Option<serde_json::Value>,
    #[serde(default)]
    pub pending_conflicts: Vec<PendingConflictRecord>,
}

impl LocalSyncState {
    /// 构造全新的空白本地同步基线。
    pub(crate) fn fresh(device_id: impl Into<String>) -> Self {
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            device_id: device_id.into(),
            last_sync_at: None,
            last_revision: None,
            last_manifest_etag: None,
            outcome_unknown: false,
            base_entities: BTreeMap::new(),
            settings_base: None,
            host_groups_base: None,
            pending_conflicts: Vec::new(),
        }
    }

    /// 统计当前基线中的已同步资产摘要。
    pub(crate) fn entity_counts(&self) -> SyncEntityCounts {
        let mut counts = SyncEntityCounts::default();
        for entity in self.base_entities.values() {
            match entity.kind {
                SyncEntityKind::Host | SyncEntityKind::LocalHost => counts.hosts += 1,
                SyncEntityKind::HostGroups => counts.host_groups += 1,
                SyncEntityKind::Credential => counts.credentials += 1,
                SyncEntityKind::Snippet => counts.snippets += 1,
                SyncEntityKind::Workflow => counts.workflows += 1,
                SyncEntityKind::Profile => counts.profiles += 1,
                SyncEntityKind::Settings => counts.settings = true,
            }
        }
        counts
    }
}

/// 迁移器检测到老 `.git/` 时写入的一次性界面提示标记。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyGitNotice {
    pub schema_version: u32,
    pub detected_at: String,
    pub dismissed: bool,
}

/// 返回本机同步内部目录路径 `<root>/sync`。
pub(crate) fn sync_dir(root: &Path) -> PathBuf {
    root.join(SYNC_DIR_NAME)
}

/// 读取本机同步连接配置；不存在时返回 `Ok(None)`。
pub(crate) fn read_sync_config(root: &Path) -> AppResult<Option<PersistedSyncConfig>> {
    let path = sync_dir(root).join(SYNC_CONFIG_FILE);
    let Some(bytes) = read_regular_file_if_exists(&path, "读取同步配置失败")? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| AppError::invalid("本机同步配置文件不是有效的 UTF-8 文本"))?;
    let config: PersistedSyncConfig =
        toml::from_str(text).map_err(|_| AppError::invalid("本机同步配置文件格式损坏"))?;
    if config.schema_version != CONFIG_SCHEMA_VERSION {
        return Err(AppError::invalid("不支持的本机同步配置版本"));
    }
    Ok(Some(config))
}

/// 原子保存本机同步连接配置。
pub(crate) fn write_sync_config(root: &Path, config: &PersistedSyncConfig) -> AppResult<()> {
    let text = toml::to_string_pretty(config)
        .map_err(|_| AppError::infrastructure("序列化同步配置失败"))?;
    write_atomic_sync_file(root, SYNC_CONFIG_FILE, text.as_bytes())
}

/// 读取本机同步基线；不存在时按给定 `device_id` 返回空基线。
pub(crate) fn read_sync_state(root: &Path, fallback_device_id: &str) -> AppResult<LocalSyncState> {
    let path = sync_dir(root).join(SYNC_STATE_FILE);
    let Some(bytes) = read_regular_file_if_exists(&path, "读取同步状态基线失败")? else {
        return Ok(LocalSyncState::fresh(fallback_device_id));
    };
    let state: LocalSyncState =
        serde_json::from_slice(&bytes).map_err(|_| AppError::invalid("同步状态基线文件已损坏"))?;
    if state.schema_version != STATE_SCHEMA_VERSION {
        return Err(AppError::invalid("不支持的同步状态基线版本"));
    }
    Ok(state)
}

/// 原子保存本机同步基线。
pub(crate) fn write_sync_state(root: &Path, state: &LocalSyncState) -> AppResult<()> {
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|_| AppError::infrastructure("序列化同步状态基线失败"))?;
    write_atomic_sync_file(root, SYNC_STATE_FILE, &bytes)
}

/// 检查是否存在尚未关闭的老 Git 迁移过渡提示。
pub(crate) fn has_active_legacy_git_notice(root: &Path) -> bool {
    let path = sync_dir(root).join(LEGACY_GIT_NOTICE_FILE);
    let Ok(Some(bytes)) = read_regular_file_if_exists(&path, "读取迁移提示失败") else {
        return false;
    };
    serde_json::from_slice::<LegacyGitNotice>(&bytes)
        .map(|notice| !notice.dismissed)
        .unwrap_or(false)
}

/// 将老 Git 迁移提示标记为已关闭。
pub(crate) fn dismiss_legacy_git_notice(root: &Path) -> AppResult<()> {
    let path = sync_dir(root).join(LEGACY_GIT_NOTICE_FILE);
    let Some(bytes) = read_regular_file_if_exists(&path, "读取迁移提示失败")? else {
        return Ok(());
    };
    let mut notice: LegacyGitNotice = serde_json::from_slice(&bytes).unwrap_or(LegacyGitNotice {
        schema_version: 1,
        detected_at: Utc::now().to_rfc3339(),
        dismissed: true,
    });
    notice.dismissed = true;
    let updated = serde_json::to_vec_pretty(&notice)
        .map_err(|_| AppError::infrastructure("序列化迁移提示失败"))?;
    write_atomic_sync_file(root, LEGACY_GIT_NOTICE_FILE, &updated)
}

/// 使用共享原子替换原语在 `<root>/sync/` 下安全落盘文件。
fn write_atomic_sync_file(root: &Path, file_name: &str, bytes: &[u8]) -> AppResult<()> {
    let dir = sync_dir(root);
    fs::create_dir_all(&dir)
        .map_err(|source| AppError::infrastructure_with_source("创建同步元数据目录失败", source))?;
    let destination = dir.join(file_name);
    let exists = match fs::symlink_metadata(&destination) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(AppError::conflict("同步元数据目标路径不是普通文件"));
        }
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "检查同步元数据路径失败",
                source,
            ));
        }
    };
    let staged = dir.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));
    let write_res = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)?;
        io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(source) = write_res {
        let _ = fs::remove_file(&staged);
        return Err(AppError::infrastructure_with_source(
            "写入同步元数据暂存文件失败",
            source,
        ));
    }
    let mode = if exists {
        CommitMode::ReplaceExisting
    } else {
        CommitMode::CreateNew
    };
    match commit_staged_file(&staged, &destination, mode) {
        Ok(()) => Ok(()),
        Err(AtomicCommitError::NotCommitted(source)) => {
            let _ = fs::remove_file(&staged);
            Err(AppError::infrastructure_with_source(
                "提交同步元数据文件失败",
                source,
            ))
        }
        Err(AtomicCommitError::CommitUnknown(source)) => match fs::read(&destination) {
            Ok(actual) if actual == bytes => Ok(()),
            _ => Err(AppError::outcome_unknown_with_source(
                "同步元数据提交结果未知",
                source,
            )),
        },
    }
}

/// 限量安全读取普通文件，拒绝符号链接和超大文件。
fn read_regular_file_if_exists(path: &Path, message: &'static str) -> AppResult<Option<Vec<u8>>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(AppError::infrastructure_with_source(message, source)),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(AppError::conflict("同步元数据路径存在不安全符号链接或目录"));
    }
    if metadata.len() > MAX_LOCAL_SYNC_FILE_BYTES {
        return Err(AppError::invalid("同步元数据文件超出安全大小限制"));
    }
    fs::read(path)
        .map(Some)
        .map_err(|source| AppError::infrastructure_with_source(message, source))
}
