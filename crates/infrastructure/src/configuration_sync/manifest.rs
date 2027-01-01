//! A persistent model that stores remote synchronization lists, local baseline status, connection configurations, and recommendations for migrating to the new Git version.
//!
//! All local files are stored under the `<config-root>/sync/` directory. They never involve
//! cross-device uploads. Additionally, shared atomic commit mechanisms are used to write data to
//! disk, ensuring that no interruptions occur and preventing incomplete JSON/TOML files from being
//! left behind.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    io,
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

use crate::configuration::toml_store;

pub(crate) const SYNC_DIR_NAME: &str = "sync";
pub(crate) const SYNC_CONFIG_FILE: &str = "config.toml";
pub(crate) const SYNC_STATE_FILE: &str = "state.json";
pub(crate) const LEGACY_GIT_NOTICE_FILE: &str = "legacy-git-notice.json";
pub(crate) const MANIFEST_SCHEMA_VERSION: u32 = 1;
pub(crate) const CONFIG_SCHEMA_VERSION: u32 = 1;
pub(crate) const STATE_SCHEMA_VERSION: u32 = 1;
/// The soft-deleted flags of deleted entities are retained for a certain number of days, thereby preventing devices that have been offline for a long time from restoring deleted entries after they come back online.
const TOMBSTONE_RETENTION_DAYS: i64 = 30;
const MAX_LOCAL_SYNC_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// The complete synchronization list after decryption for the remote `manifest.enc`.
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
    /// It serves as an initial list for constructing the remote structure. After the first synchronization, it will be incremented to revision 1.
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

    /// Old tombstones that have exceeded their retention period are being removed, ensuring that the volume of the inventory remains within reasonable limits over time.
    pub(crate) fn prune_expired_tombstones(&mut self, now: DateTime<Utc>) {
        let cutoff = now - Duration::days(TOMBSTONE_RETENTION_DAYS);
        self.tombstones.retain(|_, tombstone| {
            DateTime::parse_from_rfc3339(&tombstone.deleted_at)
                .map(|ts| ts.with_timezone(&Utc) >= cutoff)
                .unwrap_or(true)
        });
    }
}

/// The list includes detailed information and metadata for each active entity.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManifestEntity {
    pub kind: SyncEntityKind,
    pub display_name: String,
    /// Calculate the SHA-256 hash of the text section for each entity. This helps determine whether there are any semantic changes between different entities.
    pub content_hash: String,
    /// Remote, immutable ciphertext block path (hash identifier in `blobs/<sha256>.enc`).
    pub blob_hash: String,
    pub updated_at: String,
    pub device_id: String,
}

/// The tombstone records of the entities that have been removed from the list are now empty.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManifestTombstone {
    pub kind: SyncEntityKind,
    pub display_name: String,
    pub deleted_at: String,
    pub device_id: String,
}

/// The configuration of this device `<config-root>/sync/config.toml` is not sensitive.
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

/// The last synchronization record for a single entity in the local baseline.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BaseEntityRecord {
    pub kind: SyncEntityKind,
    pub display_name: String,
    pub content_hash: String,
    pub blob_hash: String,
    pub updated_at: String,
}

/// It represents a single unresolved conflict that requires resolution by the user. This includes all necessary metadata from the remote server.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PendingConflictRecord {
    pub item: SyncConflictItem,
    pub local_content_hash: Option<String>,
    pub remote_content_hash: Option<String>,
    pub remote_blob_hash: Option<String>,
}

/// This device `<config-root>/sync/state.json` has synchronized with the gate, but the result is unknown.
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
    /// The JSON baseline for cross-terminal settings confirmed during the last synchronization process is used for field-level merges with third parties.
    #[serde(default)]
    pub settings_base: Option<serde_json::Value>,
    /// The JSON template of the host groups confirmed during the last synchronization is provided for aggregation by third parties based on group IDs.
    #[serde(default)]
    pub host_groups_base: Option<serde_json::Value>,
    #[serde(default)]
    pub pending_conflicts: Vec<PendingConflictRecord>,
}

impl LocalSyncState {
    /// A completely new local synchronization baseline is created.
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

    /// Summarize the assets that have been synchronized in the current baseline.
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

/// The migrator detected a one-time interface prompt marker that was written during the migration of the old `.git/` version.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyGitNotice {
    pub schema_version: u32,
    pub detected_at: String,
    pub dismissed: bool,
}

/// Return to the local machine to synchronize the internal directory path `<root>/sync`.
pub(crate) fn sync_dir(root: &Path) -> PathBuf {
    root.join(SYNC_DIR_NAME)
}

/// Reading the local synchronization connection settings; if there are no such settings, `Ok(None)` will be returned.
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

/// The atomic synchronization connection configuration is preserved locally.
pub(crate) fn write_sync_config(root: &Path, config: &PersistedSyncConfig) -> AppResult<()> {
    let text = toml::to_string_pretty(config)
        .map_err(|_| AppError::infrastructure("序列化同步配置失败"))?;
    write_atomic_sync_file(root, SYNC_CONFIG_FILE, text.as_bytes())
}

/// Read the local synchronization baseline. If it does not exist, return an empty baseline using the specified `device_id`.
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

/// The atomic backup retains the local synchronization baseline.
pub(crate) fn write_sync_state(root: &Path, state: &LocalSyncState) -> AppResult<()> {
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|_| AppError::infrastructure("序列化同步状态基线失败"))?;
    write_atomic_sync_file(root, SYNC_STATE_FILE, &bytes)
}

/// Check whether there are any remaining warnings related to old Git migrations that need to be addressed.
pub(crate) fn has_active_legacy_git_notice(root: &Path) -> bool {
    let path = sync_dir(root).join(LEGACY_GIT_NOTICE_FILE);
    let Ok(Some(bytes)) = read_regular_file_if_exists(&path, "读取迁移提示失败") else {
        return false;
    };
    serde_json::from_slice::<LegacyGitNotice>(&bytes)
        .map(|notice| !notice.dismissed)
        .unwrap_or(false)
}

/// Mark the prompt for migrating from old Git versions as closed.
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

/// Use the unified `toml_store` atomic replacement mechanism to securely persist to disk files under `<root>/sync/`.
fn write_atomic_sync_file(root: &Path, file_name: &str, bytes: &[u8]) -> AppResult<()> {
    let destination = sync_dir(root).join(file_name);
    crate::configuration::toml_store::atomic_write_simple(
        &destination,
        bytes,
        true,
        true,
        "同步元数据",
    )
}

/// Limited safe access to ordinary files; symbolic links and extremely large files are not allowed.
fn read_regular_file_if_exists(path: &Path, message: &'static str) -> AppResult<Option<Vec<u8>>> {
    toml_store::read_regular_file_bytes(path, Some(MAX_LOCAL_SYNC_FILE_BYTES), false).map_err(
        |source| match source.kind() {
            io::ErrorKind::InvalidInput => {
                AppError::conflict("同步元数据路径存在不安全符号链接或目录")
            }
            io::ErrorKind::InvalidData => AppError::invalid("同步元数据文件超出安全大小限制"),
            _ => AppError::infrastructure_with_source(message, source),
        },
    )
}
