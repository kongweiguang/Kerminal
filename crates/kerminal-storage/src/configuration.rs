//! File-based config repository for `~/.kerminal` and the startup recovery gate.
//!
//! @author kongweiguang

use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use kerminal_application::configuration_changes::{
    ConfigurationChangeEvent, ConfigurationChangeRepository,
};
use kerminal_application::connections::host_types::HostConfigurationCatalog;
use kerminal_application::preferences::{
    CONFIG_GUIDE_REVISION, ConfigurationGuideStatus, ConfigurationRepository,
    ConfigurationValidationReport, ConfigurationValidationRepository, ConfigurationValidationScope,
    ProfileDraft, ProfileRepository, ProfileRevision, SettingsRepository, SettingsSnapshot,
    VersionedProfile, VersionedSettings,
};
use kerminal_application::{AppError, AppResult};
use kerminal_domain::preferences::{
    ConfigDocument, ConfigDocumentPath, ConfigRevision, ConfigurationIssue, ConfigurationIssueKind,
    ConfigurationMode, ConfigurationRecoveryState, TerminalProfile,
};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio::task;

use crate::storage::{CommitMode, StorageCoordinator, StorageLock};

mod host_group_transaction;
mod host_types;
pub(crate) mod index;
mod local_host_recovery;
mod plugin_settings;
mod profile_default_transaction;
mod settings;
pub mod theme_import_fs;
pub(crate) mod toml_store;
mod validation;

pub use host_group_transaction::{
    DeletedHostDocument, HostGroupCascadeTransactionResult, HostGroupTransactionResult,
};
pub(crate) use host_types::ensure_builtin_types;
pub use host_types::host_configuration_catalog;
pub(crate) use index::WatcherRegistration;
pub use index::{CachedHostCatalog, HostCatalogSnapshot};

/// Single-source configuration guide embedded from `crates/kerminal-storage/resources/config-guide.md`.
///
/// @author kongweiguang
pub const CONFIG_GUIDE: &str = include_str!("../resources/config-guide.md");

pub(crate) const CONFIG_GUIDE_MARKER_PREFIX: &str =
    "<!-- kerminal-generated-config-guide revision=";

/// One process-shared config file repository; once startup recovery mode is determined, it cannot be bypassed by the UI before process exit.
#[derive(Clone)]
pub struct ConfigurationStore {
    inner: Arc<ConfigurationStoreInner>,
}

struct ConfigurationStoreInner {
    root: PathBuf,
    recovery: RwLock<ConfigurationRecoveryState>,
    changes: broadcast::Sender<ConfigurationChangeEvent>,
    guide_status: ConfigurationGuideStatus,
    storage: StorageCoordinator,
    host_types: Arc<HostConfigurationCatalog>,
    index: Arc<index::ConfigurationIndex>,
}

/// Return a startup error when the user data root is unavailable; the source error is kept for desktop startup diagnostics, and messages contain no absolute paths.
#[derive(Debug)]
pub struct ConfigurationStoreInitError {
    source: io::Error,
}

impl ConfigurationStore {
    /// Local hosts read back directly still go through the same schema and ciphertext-reference validation, avoiding bypassing the startup scan.
    ///
    /// @author kongweiguang
    pub fn validate_host_source(id: &str, source: &str) -> AppResult<()> {
        validation::validate_document(&ConfigDocumentPath::Host(id.to_owned()), source)
            .map_err(|source| AppError::configuration_corrupt("本地主机配置").with_source(source))
    }

    /// External edits may be read before the watcher fires; host projections must re-validate against the same frozen directory.
    pub fn validate_host_document(&self, id: &str, source: &str) -> AppResult<()> {
        validation::validate_document_with_host_types(
            &ConfigDocumentPath::Host(id.to_owned()),
            source,
            &self.inner.host_types,
        )
        .map_err(|source| AppError::configuration_corrupt("主机配置").with_source(source))
    }

    /// Create the user data root and recover profile, host/group journals; corrupt files are preserved verbatim and block writes.
    pub fn initialize(root: impl AsRef<Path>) -> Result<Self, ConfigurationStoreInitError> {
        let host_types = host_configuration_catalog(Vec::new()).map_err(|source| {
            ConfigurationStoreInitError {
                source: io::Error::other(source.to_string()),
            }
        })?;
        Self::initialize_with_host_types(root, host_types)
    }

    /// Freeze all codecs before recovering journals and scanning files, so first reads and later validation never use different rules.
    ///
    /// At the same stage, best-effort fill in the managed `.gitignore`: the offline validator requires key ignore rules to exist in the hosts scope;
    /// when rules are missing, startup continues and the protection gap surfaces through validator diagnostics and the Git commit gate;
    /// unsafe paths or write failures preserve the original path without blocking recovery or normal startup.
    /// Writes happen before the recovery scan, so recovery-state roots may also get protective rules, without changing their read-only recovery verdict.
    ///
    /// @author kongweiguang
    pub fn initialize_with_host_types(
        root: impl AsRef<Path>,
        host_types: Arc<HostConfigurationCatalog>,
    ) -> Result<Self, ConfigurationStoreInitError> {
        let root = root.as_ref().to_path_buf();
        let storage = StorageCoordinator::new(root.clone());
        Self::initialize_with_host_types_and_storage(root, host_types, storage)
    }

    /// Production startup has the composition root create the single store coordinator in advance and pass it in, so plugin startup transactions, config repository and
    /// vault/SQLite share the same in-process root lock; otherwise multiple coordinators in the same process could only coordinate via cross-process lock retries
    /// with a ~1s cap, and first-frame waits on background writes might be misjudged as lock-unavailable.
    /// The coordinator root must match the config root, avoiding locking one directory while writing to the current root.
    ///
    /// @author kongweiguang
    pub fn initialize_with_host_types_and_storage(
        root: impl AsRef<Path>,
        host_types: Arc<HostConfigurationCatalog>,
        storage: StorageCoordinator,
    ) -> Result<Self, ConfigurationStoreInitError> {
        let root = root.as_ref().to_path_buf();
        if storage.root() != root.as_path() {
            return Err(ConfigurationStoreInitError {
                source: io::Error::other("配置存储协调器根目录不一致"),
            });
        }
        host_types::ensure_builtin_types(&host_types).map_err(|source| {
            ConfigurationStoreInitError {
                source: io::Error::other(source.to_string()),
            }
        })?;
        fs::create_dir_all(&root).map_err(|source| ConfigurationStoreInitError { source })?;
        let guide_status = ensure_config_guide(&root, &storage);
        let profile_transaction_recovery =
            profile_default_transaction::recover_profile_default_transaction(&root, &storage);
        let host_group_transaction_recovery =
            host_group_transaction::recover_host_group_transaction(&root, &storage, &host_types);
        let mut recovery =
            validation::inspect_startup_configuration_with_host_types(&root, &host_types);
        if profile_transaction_recovery.is_err() {
            recovery.issues.push(unreadable_issue(
                ".storage-transactions/profile-default.json".to_owned(),
            ));
        }
        if host_group_transaction_recovery.is_err() {
            recovery.issues.push(unreadable_issue(
                ".storage-transactions/host-group.json".to_owned(),
            ));
        }
        if profile_transaction_recovery.is_err() || host_group_transaction_recovery.is_err() {
            recovery
                .issues
                .sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
            recovery.mode = ConfigurationMode::ReadOnlyRecovery;
        }
        let (changes, _initial_receiver) = broadcast::channel(64);
        Ok(Self {
            inner: Arc::new(ConfigurationStoreInner {
                root,
                recovery: RwLock::new(recovery),
                changes,
                guide_status,
                storage,
                host_types,
                index: Arc::new(index::ConfigurationIndex::new()),
            }),
        })
    }

    /// For offline CLI validation of a given root; does not initialize the repository, create root directories or lock files, and performs no migration or recovery.
    ///
    /// No write lock is taken so the validation command can inspect directories never started before while keeping the file system read-only; callers must accept per-file read semantics when concurrent with external edits.
    ///
    /// @author kongweiguang
    pub fn validate_root(
        root: impl AsRef<Path>,
        scope: ConfigurationValidationScope,
    ) -> AppResult<ConfigurationValidationReport> {
        let host_types = host_configuration_catalog(Vec::new())?;
        Self::validate_root_with_host_types(root, scope, &host_types)
    }

    /// Offline validation reuses the frozen directory from the composition root, keeping the same judgment as normal startup when reading extension fields.
    pub fn validate_root_with_host_types(
        root: impl AsRef<Path>,
        scope: ConfigurationValidationScope,
        host_types: &HostConfigurationCatalog,
    ) -> AppResult<ConfigurationValidationReport> {
        host_types::ensure_builtin_types(host_types)?;
        let root = root.as_ref();
        if root.as_os_str().is_empty() {
            return Err(AppError::invalid("配置根目录不能为空"));
        }
        validate_configuration_root_read_only(root, scope, host_types)
    }

    /// Expose the immutable directory to repository projections, avoiding codec re-registration for the same config root.
    pub fn host_types(&self) -> &Arc<HostConfigurationCatalog> {
        &self.inner.host_types
    }

    /// Expose the same resolved root directory, so vault, SQLite and other file adapters share the path layout.
    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    /// Register an active `ConfigurationChangeWatcher`, making it trust event-driven invalidation for its lifetime.
    pub(crate) fn register_watcher(&self) -> WatcherRegistration {
        self.inner.index.register_watcher()
    }

    /// Return whether an active `ConfigurationChangeWatcher` currently exists.
    pub fn has_active_watcher(&self) -> bool {
        self.inner.index.has_active_watcher()
    }

    /// Quickly confirm on hot read paths that no unfinished transaction directory exists; when a directory exists, fall back to exact journal validation.
    pub fn ensure_transactions_absent_fast(&self) -> AppResult<()> {
        if self.has_active_watcher() && self.recovery_state().mode == ConfigurationMode::ReadWrite {
            return Ok(());
        }
        let dir = self.inner.root.join(".storage-transactions");
        match fs::symlink_metadata(&dir) {
            Ok(_) => self.ensure_configuration_transactions_absent(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(AppError::infrastructure_with_source(
                "检查配置事务目录失败",
                source,
            )),
        }
    }

    /// Read the host directory cache of the write-through in-memory index.
    pub fn cached_hosts(&self) -> Option<Arc<CachedHostCatalog>> {
        self.inner.index.get_hosts()
    }

    /// Write the fully validated host directory snapshot.
    pub fn set_cached_hosts(&self, catalog: Arc<CachedHostCatalog>) {
        self.inner.index.set_hosts(catalog);
    }

    /// Read the host-group snapshot of the write-through in-memory index; always verify the single-file `hosts/groups.toml` metadata stamp,
    /// avoiding stale snapshots from external rewrites or corruption within the active watcher's 120ms debounce window.
    pub fn cached_groups(
        &self,
    ) -> Option<Arc<kerminal_application::connections::management::HostGroupSnapshot>> {
        let entry = self.inner.index.get_groups()?;
        let fresh =
            index::EntryStamp::read(&self.inner.root.join("hosts/groups.toml")) == entry.stamp;
        fresh.then(|| Arc::clone(&entry.value))
    }

    /// Write-through update of the host-group snapshot.
    pub fn set_cached_groups(
        &self,
        groups: Arc<kerminal_application::connections::management::HostGroupSnapshot>,
    ) {
        let has_watcher = self.has_active_watcher();
        let stamp = index::EntryStamp::read(&self.inner.root.join("hosts/groups.toml"));
        self.inner.index.set_groups(groups, stamp, has_watcher);
    }

    /// Precisely invalidate the host directory cache.
    pub(crate) fn invalidate_hosts_index(&self) {
        self.inner.index.invalidate_hosts();
    }

    /// Precisely invalidate the group cache.
    pub(crate) fn invalidate_groups_index(&self) {
        self.inner.index.invalidate_groups();
    }

    /// Return a safely displayable startup recovery state, leaking neither raw TOML, field values nor absolute root paths.
    pub fn recovery_state(&self) -> ConfigurationRecoveryState {
        match self.inner.recovery.read() {
            Ok(state) => state.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// The external watcher rescans config under the shared storage lock; only relative paths and safe recovery summaries are published, never file contents.
    pub fn refresh_external_changes(
        &self,
        changed_paths: Vec<String>,
        full_rescan_required: bool,
    ) -> AppResult<ConfigurationRecoveryState> {
        let lock =
            self.inner.storage.lock().map_err(|source| {
                AppError::infrastructure_with_source("无法锁定配置存储", source)
            })?;
        let mut recovery = validation::inspect_startup_configuration_with_host_types(
            &self.inner.root,
            &self.inner.host_types,
        );
        match fs::symlink_metadata(
            self.inner
                .root
                .join(profile_default_transaction::profile_default_journal_path()),
        ) {
            Ok(_) => {
                recovery.issues.push(unreadable_issue(
                    ".storage-transactions/profile-default.json".to_owned(),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => recovery.issues.push(unreadable_issue(
                ".storage-transactions/profile-default.json".to_owned(),
            )),
        }
        match fs::symlink_metadata(
            self.inner
                .root
                .join(".storage-transactions/host-group.json"),
        ) {
            Ok(_) => recovery.issues.push(unreadable_issue(
                ".storage-transactions/host-group.json".to_owned(),
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => recovery.issues.push(unreadable_issue(
                ".storage-transactions/host-group.json".to_owned(),
            )),
        }
        recovery
            .issues
            .sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        if !recovery.issues.is_empty() {
            recovery.mode = ConfigurationMode::ReadOnlyRecovery;
        }
        // Invalidate the memory index by changed paths before releasing the lock, ensuring later queries never read expired snapshots.
        if recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            self.inner.index.invalidate_all();
        } else {
            self.inner
                .index
                .invalidate_paths(&changed_paths, full_rescan_required);
        }
        let snapshot = recovery.clone();
        match self.inner.recovery.write() {
            Ok(mut current) => *current = recovery,
            Err(poisoned) => *poisoned.into_inner() = recovery,
        }
        drop(lock);

        let event = ConfigurationChangeEvent {
            relative_paths: changed_paths
                .iter()
                .map(|path| safe_relative_path(Path::new(path)))
                .filter(|path| !path.is_empty())
                .collect(),
            recovery_state: snapshot.clone(),
            full_rescan_required,
        };
        let _ = self.inner.changes.send(event);
        Ok(snapshot)
    }

    /// Re-check the current recovery state after acquiring the storage lock, preventing config writes when the watcher just discovered corruption.
    fn ensure_writable(&self) -> AppResult<()> {
        if self.recovery_state().mode == ConfigurationMode::ReadOnlyRecovery {
            return Err(AppError::configuration_corrupt("文件化配置")
                .with_source(ConfigurationWriteBlocked));
        }
        Ok(())
    }

    /// Ordinary config paths uniformly check profile and host/group journals, avoiding read/write pass-through while any transaction is half-complete.
    fn ensure_configuration_transactions_absent(&self) -> AppResult<()> {
        ensure_configuration_transactions_absent_at_root(&self.inner.root)
    }

    /// Return the startup-time guide update result, so the desktop can show a hint without writing auxiliary documents into the recovery gate.
    pub fn configuration_guide_status(&self) -> ConfigurationGuideStatus {
        self.inner.guide_status
    }

    /// Return a clone of the same process mutex and lock file, letting vault, SQLite and file repositories share the write boundary.
    pub fn storage_coordinator(&self) -> StorageCoordinator {
        self.inner.storage.clone()
    }

    /// Move file reads into the Tokio blocking pool, so synchronous disk I/O never occupies async network worker threads.
    async fn read_blocking(&self, path: ConfigDocumentPath) -> AppResult<Option<ConfigDocument>> {
        let store = self.clone();
        task::spawn_blocking(move || store.read_document(path))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("读取配置任务意外终止", source)
            })?
    }

    /// Read raw bytes and compute the revision under the shared storage lock, preserving unknown TOML fields for editors to save verbatim.
    fn read_document(&self, path: ConfigDocumentPath) -> AppResult<Option<ConfigDocument>> {
        let _lock =
            self.inner.storage.lock().map_err(|source| {
                AppError::infrastructure_with_source("无法锁定配置存储", source)
            })?;
        self.ensure_configuration_transactions_absent()?;
        self.read_document_unlocked(path)
    }

    /// Reuse reads and the transaction gate when credential cleanup already holds the same storage lock, avoiding deadlocks from re-locking.
    ///
    /// @author kongweiguang
    pub fn read_host_document_locked(
        &self,
        lock: &StorageLock<'_>,
        host_id: &str,
    ) -> AppResult<Option<ConfigDocument>> {
        self.ensure_host_documents_readable_locked(lock)?;
        self.read_document_unlocked(ConfigDocumentPath::Host(host_id.to_owned()))
    }

    /// When the caller already completed the transaction gate at the start of this lock domain, reading host raw documents no longer re-checks journals file by file.
    ///
    /// Cooperative writers must hold the same storage lock, and snapshots inside the lock never see midway-created transactions; external writers ignoring the lock
    /// may equally appear after the last check, so per-file re-checking provides no extra guarantee.
    /// Therefore batch listing checks only once at snapshot start, both preserving the overall rejection semantics of unfinished transactions and avoiding
    /// double journal-metadata probing per file.
    ///
    /// @author kongweiguang
    pub fn read_host_document_in_snapshot_locked(
        &self,
        _lock: &StorageLock<'_>,
        host_id: &str,
    ) -> AppResult<Option<ConfigDocument>> {
        self.read_document_unlocked(ConfigDocumentPath::Host(host_id.to_owned()))
    }

    /// Even an empty host directory must check config transactions; unfinished transactions must never be mistaken for nonexistent references.
    ///
    /// @author kongweiguang
    pub fn ensure_host_documents_readable_locked(&self, _lock: &StorageLock<'_>) -> AppResult<()> {
        self.ensure_configuration_transactions_absent()?;
        Ok(())
    }

    /// Run the read-only config validator inside the shared lock; bad documents are returned as a report, never triggering writes or recovery overwrite.
    fn validate_configuration_document(
        &self,
        scope: ConfigurationValidationScope,
    ) -> AppResult<ConfigurationValidationReport> {
        let _lock =
            self.inner.storage.lock().map_err(|source| {
                AppError::infrastructure_with_source("无法锁定配置存储", source)
            })?;
        validate_configuration_root_read_only(&self.inner.root, scope, &self.inner.host_types)
    }

    /// Read a single raw document when the caller already holds the shared storage lock, avoiding recursive acquisition of the same lock.
    fn read_document_unlocked(
        &self,
        path: ConfigDocumentPath,
    ) -> AppResult<Option<ConfigDocument>> {
        let relative_path = relative_path(&path)?;
        let absolute_path = safe_join(&self.inner.root, &relative_path)?;
        let Some(source) = read_configuration_file(&absolute_path)
            .map_err(|source| AppError::infrastructure_with_source("读取配置文档失败", source))?
        else {
            return Ok(None);
        };
        Ok(Some(ConfigDocument {
            path,
            revision: revision_for(&source),
            source,
        }))
    }

    /// Enumerate profile files while the caller holds the shared lock, providing a consistent view within the same transaction.
    fn list_profiles_document_unlocked(&self) -> AppResult<Vec<TerminalProfile>> {
        self.ensure_configuration_transactions_absent()?;
        let directory = self.inner.root.join("profiles");
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(AppError::infrastructure_with_source(
                    "读取终端 profile 目录失败",
                    error,
                ));
            }
        };

        let mut profiles = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| {
                AppError::infrastructure_with_source("读取终端 profile 文件列表失败", source)
            })?;
            let path = entry.path();
            if path.extension() != Some(OsStr::new("toml")) {
                continue;
            }
            let file_type = entry.file_type().map_err(|source| {
                AppError::infrastructure_with_source("检查终端 profile 文件失败", source)
            })?;
            // Consistent with current directory enumeration: regular listings ignore symlink entries; direct reads by ID may still follow links.
            if !file_type.is_file() {
                continue;
            }
            let Some(profile_id) = path.file_stem().and_then(OsStr::to_str) else {
                continue;
            };
            let relative = PathBuf::from("profiles").join(entry.file_name());
            if self.recovery_state().issues.iter().any(|issue| {
                issue.relative_path == safe_relative_path(&relative)
                    || issue.relative_path == "profiles"
            }) {
                continue;
            }
            let source = read_configuration_file(&path)
                .map_err(|source| {
                    AppError::infrastructure_with_source("读取终端 profile 失败", source)
                })?
                .ok_or_else(|| AppError::not_found("终端 profile 不存在"))?;
            validation::validate_document(
                &ConfigDocumentPath::Profile(profile_id.to_owned()),
                &source,
            )
            .map_err(|source| {
                AppError::configuration_corrupt("终端 profile").with_source(source)
            })?;
            let document: ProfileTomlDocument = toml::from_str(&source).map_err(|source| {
                AppError::configuration_corrupt("终端 profile").with_source(source)
            })?;
            if document.id != profile_id {
                return Err(AppError::configuration_corrupt("终端 profile")
                    .with_source(ProfilePathMismatch));
            }
            profiles.push(document.into_profile());
        }
        profiles.sort_by(|left, right| {
            left.sort_order
                .cmp(&right.sort_order)
                .then_with(|| left.name.cmp(&right.name))
        });
        Ok(profiles)
    }

    /// Read each profile's raw-byte revision for the config page; the list is still ordered stably on disk.
    fn list_versioned_profiles_document(&self) -> AppResult<Vec<VersionedProfile>> {
        let _lock =
            self.inner.storage.lock().map_err(|source| {
                AppError::infrastructure_with_source("无法锁定配置存储", source)
            })?;
        self.ensure_configuration_transactions_absent()?;
        self.list_versioned_profiles_document_unlocked()
    }

    /// Build the profile revision list from an already-locked directory snapshot.
    fn list_versioned_profiles_document_unlocked(&self) -> AppResult<Vec<VersionedProfile>> {
        let profiles = self.list_profiles_document_unlocked()?;
        profiles
            .into_iter()
            .map(|profile| {
                let document = self
                    .read_document_unlocked(ConfigDocumentPath::Profile(profile.id.clone()))?
                    .ok_or_else(|| AppError::not_found("终端 profile 不存在"))?;
                Ok(VersionedProfile {
                    profile,
                    revision: document.revision,
                })
            })
            .collect()
    }

    /// Read a single profile, uniformly performing schema, ID/file-name consistency and read-only recovery-state checks.
    fn get_profile_document(&self, id: String) -> AppResult<Option<VersionedProfile>> {
        let _lock =
            self.inner.storage.lock().map_err(|source| {
                AppError::infrastructure_with_source("无法锁定配置存储", source)
            })?;
        self.ensure_configuration_transactions_absent()?;
        self.get_profile_document_unlocked(id)
    }

    /// Parse a single profile document while the caller holds the shared lock.
    fn get_profile_document_unlocked(&self, id: String) -> AppResult<Option<VersionedProfile>> {
        let Some(document) =
            self.read_document_unlocked(ConfigDocumentPath::Profile(id.clone()))?
        else {
            return Ok(None);
        };
        validation::validate_document(&document.path, &document.source).map_err(|source| {
            AppError::configuration_corrupt("终端 profile").with_source(source)
        })?;
        let decoded: ProfileTomlDocument = toml::from_str(&document.source).map_err(|source| {
            AppError::configuration_corrupt("终端 profile").with_source(source)
        })?;
        if decoded.id != id {
            return Err(
                AppError::configuration_corrupt("终端 profile").with_source(ProfilePathMismatch)
            );
        }
        Ok(Some(VersionedProfile {
            profile: decoded.into_profile(),
            revision: document.revision,
        }))
    }

    /// Templates no longer carry sidebar groups; other unknown keys and comments remain in the original text via toml_edit.
    ///
    /// @author kongweiguang
    fn save_profile_document(
        &self,
        draft: ProfileDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedProfile> {
        let id = draft
            .id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let path = ConfigDocumentPath::Profile(id.clone());
        let current = self.read_document(path.clone())?;
        let existing = match (expected_revision.as_ref(), current.as_ref()) {
            (None, None) => None,
            (Some(expected), Some(document)) if expected == &document.revision => {
                let decoded: ProfileTomlDocument =
                    toml::from_str(&document.source).map_err(|source| {
                        AppError::configuration_corrupt("终端 profile").with_source(source)
                    })?;
                if decoded.id != id {
                    return Err(AppError::configuration_corrupt("终端 profile")
                        .with_source(ProfilePathMismatch));
                }
                Some(decoded)
            }
            _ => {
                return Err(AppError::conflict(
                    "profile 已被其它操作修改，请重新读取后保存",
                ));
            }
        };
        let timestamp = unix_millis_string();
        let payload = ProfileTomlWrite {
            schema_version: 1,
            id: id.clone(),
            name: draft.name,
            shell: draft.shell,
            args: draft.args,
            cwd: draft.cwd,
            env: draft.env,
            is_default: existing.as_ref().is_some_and(|profile| profile.is_default),
            sidebar_group_id: None,
            sort_order: draft.sort_order,
            created_at: existing
                .as_ref()
                .map(|profile| profile.created_at.clone())
                .unwrap_or_else(|| timestamp.clone()),
            updated_at: timestamp,
        };
        let mut updated = match current {
            Some(document) => {
                document
                    .source
                    .parse::<toml_edit::DocumentMut>()
                    .map_err(|source| {
                        AppError::configuration_corrupt("终端 profile").with_source(source)
                    })?
            }
            None => toml_edit::DocumentMut::new(),
        };
        let replacement = toml_edit::ser::to_document(&payload)
            .map_err(|source| AppError::invalid("profile 字段无法编码").with_source(source))?;
        for key in [
            "schema_version",
            "id",
            "name",
            "shell",
            "args",
            "cwd",
            "env",
            "is_default",
            "sidebar_group_id",
            "sort_order",
            "created_at",
            "updated_at",
        ] {
            if let Some(item) = replacement.get(key) {
                updated[key] = item.clone();
            } else {
                updated.remove(key);
            }
        }
        let source = updated.to_string();
        let revision = self.write_document(path, source, expected_revision)?;
        self.inner.index.invalidate_profiles();
        let profile = payload.into_profile();
        Ok(VersionedProfile { profile, revision })
    }

    /// Delete a single regular file under the shared lock with CAS; final symlinks are never followed or wrongly deleted.
    fn delete_profile_document(&self, id: String, expected: ConfigRevision) -> AppResult<bool> {
        self.ensure_writable()?;
        let relative = relative_path(&ConfigDocumentPath::Profile(id))?;
        let _lock =
            self.inner.storage.lock().map_err(|source| {
                AppError::infrastructure_with_source("无法锁定配置存储", source)
            })?;
        self.ensure_writable()?;
        self.ensure_configuration_transactions_absent()?;
        let path = safe_join(&self.inner.root, &relative)?;
        if final_path_is_symlink(&path)
            .map_err(|source| AppError::infrastructure_with_source("检查配置目标失败", source))?
        {
            return Err(AppError::conflict("符号链接 profile 可以读取，但不能删除"));
        }
        let Some(source) = read_configuration_file(&path)
            .map_err(|source| AppError::infrastructure_with_source("读取 profile 失败", source))?
        else {
            return Ok(false);
        };
        if expected.as_str() != revision_for(&source).as_str() {
            return Err(AppError::conflict(
                "profile 已被其它操作修改，请重新读取后删除",
            ));
        }
        fs::remove_file(path)
            .map_err(|source| AppError::infrastructure_with_source("删除 profile 失败", source))?;
        self.inner.index.invalidate_profiles();
        Ok(true)
    }

    /// Validate the snapshot against the open-time revision, going through the unified `VersionedTomlStore<SettingsSnapshot, _>`
    /// preserving-patch on the original TOML with atomic CAS commit, while write-through updating the in-memory index.
    fn save_settings_document(
        &self,
        settings: SettingsSnapshot,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedSettings> {
        self.ensure_writable()?;
        let settings = settings.validated()?;
        let _lock =
            self.inner.storage.lock().map_err(|source| {
                AppError::infrastructure_with_source("无法锁定配置存储", source)
            })?;
        self.ensure_writable()?;
        self.ensure_configuration_transactions_absent()?;
        let store = toml_store::VersionedTomlStore::new(
            &self.inner.root,
            SettingsTomlCodec,
            toml_store::AtomicWriteOptions::default(),
            "设置",
        );
        let revision = store.save(
            Path::new("settings.toml"),
            &settings,
            expected_revision.as_ref(),
        )?;
        let versioned = VersionedSettings {
            settings,
            revision: Some(revision),
        };
        let has_watcher = self.has_active_watcher();
        let stamp = index::EntryStamp::read(&self.inner.root.join("settings.toml"));
        self.inner
            .index
            .set_settings(Arc::new(versioned.clone()), stamp, has_watcher);
        Ok(versioned)
    }

    /// Host group membership and CAS are re-verified within the same storage lock, avoiding dangling references written after concurrent group deletion.
    ///
    /// @author kongweiguang
    fn write_document(
        &self,
        path: ConfigDocumentPath,
        source: String,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ConfigRevision> {
        self.ensure_writable()?;
        validation::validate_document_with_host_types(&path, &source, &self.inner.host_types)
            .map_err(|error| AppError::configuration_corrupt("配置文档").with_source(error))?;
        let relative_path = relative_path(&path)?;
        let _lock =
            self.inner.storage.lock().map_err(|source| {
                AppError::infrastructure_with_source("无法锁定配置存储", source)
            })?;
        self.ensure_writable()?;
        self.ensure_configuration_transactions_absent()?;
        if matches!(&path, ConfigDocumentPath::Host(_)) {
            let host = toml::from_str::<toml::Value>(&source)
                .map_err(|error| AppError::configuration_corrupt("主机配置").with_source(error))?;
            if let Some(group_id) = host.get("group_id").and_then(toml::Value::as_str) {
                let groups = self
                    .read_document_unlocked(ConfigDocumentPath::HostGroups)?
                    .ok_or_else(|| AppError::conflict("主机分组已变化，请刷新后再保存"))?;
                validation::validate_document(&groups.path, &groups.source).map_err(|error| {
                    AppError::configuration_corrupt("主机分组").with_source(error)
                })?;
                let groups = toml::from_str::<toml::Value>(&groups.source).map_err(|error| {
                    AppError::configuration_corrupt("主机分组").with_source(error)
                })?;
                if !groups
                    .get("groups")
                    .and_then(toml::Value::as_array)
                    .is_some_and(|groups| {
                        groups.iter().any(|group| {
                            group.get("id").and_then(toml::Value::as_str) == Some(group_id)
                        })
                    })
                {
                    return Err(AppError::conflict("主机分组已变化，请刷新后再保存"));
                }
            }
        }
        let absolute_path = safe_join(&self.inner.root, &relative_path)?;

        if final_path_is_symlink(&absolute_path)
            .map_err(|source| AppError::infrastructure_with_source("检查配置目标失败", source))?
        {
            return Err(AppError::conflict(
                "符号链接配置可以读取，但不能通过编辑器覆盖",
            ));
        }
        let current_source = read_configuration_file(&absolute_path)
            .map_err(|source| AppError::infrastructure_with_source("读取配置文档失败", source))?;
        match (expected_revision.as_ref(), current_source.as_deref()) {
            (None, None) => {}
            (Some(expected), Some(current))
                if expected.as_str() == revision_for(current).as_str() => {}
            _ => return Err(AppError::conflict("配置已被其它操作修改，请重新读取后保存")),
        }

        atomic_replace(&self.inner.root, &relative_path, source.as_bytes(), || {
            if final_path_is_symlink(&absolute_path).map_err(|source| {
                AppError::infrastructure_with_source("检查配置目标失败", source)
            })? {
                return Err(AppError::conflict(
                    "符号链接配置可以读取，但不能通过编辑器覆盖",
                ));
            }
            let latest = read_configuration_file(&absolute_path).map_err(|source| {
                AppError::infrastructure_with_source("重新读取配置文档失败", source)
            })?;
            match (expected_revision.as_ref(), latest.as_deref()) {
                (None, None) => Ok(CommitMode::CreateNew),
                (Some(expected), Some(current))
                    if expected.as_str() == revision_for(current).as_str() =>
                {
                    Ok(CommitMode::ReplaceExisting)
                }
                _ => Err(AppError::conflict("配置已被其它操作修改，请重新读取后保存")),
            }
        })?;
        match &path {
            ConfigDocumentPath::Settings => self.inner.index.invalidate_settings(),
            ConfigDocumentPath::HostGroups => self.inner.index.invalidate_groups(),
            ConfigDocumentPath::Host(_) => self.inner.index.invalidate_hosts(),
            ConfigDocumentPath::Profile(_) => self.inner.index.invalidate_profiles(),
            _ => self.inner.index.invalidate_all(),
        }
        Ok(revision_for(&source))
    }
}

impl ConfigurationChangeRepository for ConfigurationStore {
    /// Create an independent receiver per consumer of external config watching, without reading disk at subscription time.
    fn subscribe_changes(&self) -> broadcast::Receiver<ConfigurationChangeEvent> {
        self.inner.changes.subscribe()
    }

    /// Read the safe recovery state updated by the watcher; after lag, the page write gate can be corrected directly.
    fn recovery_state(&self) -> ConfigurationRecoveryState {
        ConfigurationStore::recovery_state(self)
    }
}

#[async_trait::async_trait]
impl SettingsRepository for ConfigurationStore {
    /// Complete file reading, revision computation and TOML decoding in one blocking-pool task; return directly when the in-memory index hits.
    ///
    /// Single-file `settings.toml` always verifies once against a lightweight `EntryStamp` (len + mtime), preventing external overwrite or corruption
    /// within the active watcher's debounce window from being masked by a stale cache.
    async fn load_settings(&self) -> AppResult<VersionedSettings> {
        if self.ensure_transactions_absent_fast().is_ok()
            && let Some(entry) = self.inner.index.get_settings()
            && index::EntryStamp::read(&self.inner.root.join("settings.toml")) == entry.stamp
        {
            return Ok((*entry.value).clone());
        }
        let store = self.clone();
        task::spawn_blocking(move || {
            let _lock = store.inner.storage.lock().map_err(|source| {
                AppError::infrastructure_with_source("无法锁定配置存储", source)
            })?;
            store.ensure_configuration_transactions_absent()?;
            let toml_store = toml_store::VersionedTomlStore::new(
                &store.inner.root,
                SettingsTomlCodec,
                toml_store::AtomicWriteOptions::default(),
                "设置",
            );
            let stamp = index::EntryStamp::read(&store.inner.root.join("settings.toml"));
            let has_watcher = store.has_active_watcher();
            let loaded = toml_store
                .load(Path::new("settings.toml"))
                .inspect_err(|_| {
                    store.inner.index.invalidate_settings();
                })?;
            let versioned = match loaded {
                None => VersionedSettings {
                    settings: SettingsSnapshot::default(),
                    revision: None,
                },
                Some(document) => VersionedSettings {
                    settings: document.value.validated().inspect_err(|_| {
                        store.inner.index.invalidate_settings();
                    })?,
                    revision: Some(document.revision),
                },
            };
            store
                .inner
                .index
                .set_settings(Arc::new(versioned.clone()), stamp, has_watcher);
            Ok(versioned)
        })
        .await
        .map_err(|source| AppError::infrastructure_with_source("读取设置任务意外终止", source))?
    }

    /// The same config repository reads the old document, applies a partial patch and commits through atomic CAS.
    async fn save_settings(
        &self,
        settings: SettingsSnapshot,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedSettings> {
        let store = self.clone();
        task::spawn_blocking(move || store.save_settings_document(settings, expected_revision))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("保存设置任务意外终止", source)
            })?
    }
}

#[async_trait::async_trait]
impl ConfigurationRepository for ConfigurationStore {
    /// Fix the recovery state at startup, ensuring UI and MCP use the same write gate.
    fn recovery_state(&self) -> ConfigurationRecoveryState {
        ConfigurationStore::recovery_state(self)
    }

    /// Pass the generated document's update state to the UI, so users see the reason when a custom guide is preserved.
    fn configuration_guide_status(&self) -> ConfigurationGuideStatus {
        ConfigurationStore::configuration_guide_status(self)
    }

    /// Read config document raw text and content revision, letting editors preserve unknown fields.
    async fn read(&self, path: ConfigDocumentPath) -> AppResult<Option<ConfigDocument>> {
        self.read_blocking(path).await
    }

    /// Perform parsing, locking and atomic file replacement through the blocking pool, so disk operations never block the Tokio runtime.
    async fn write(
        &self,
        path: ConfigDocumentPath,
        source: String,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ConfigRevision> {
        let store = self.clone();
        task::spawn_blocking(move || store.write_document(path, source, expected_revision))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("保存配置任务意外终止", source)
            })?
    }
}

#[async_trait::async_trait]
impl ProfileRepository for ConfigurationStore {
    /// Prefer returning validated profile lists from the write-through in-memory index; on miss, scan in the blocking pool and backfill.
    async fn list_profiles(&self) -> AppResult<Vec<TerminalProfile>> {
        if self.ensure_transactions_absent_fast().is_ok()
            && let Some(entry) = self.inner.index.get_profiles()
        {
            let fresh = (self.has_active_watcher() && entry.cached_with_watcher)
                || index::EntryStamp::read(&self.inner.root.join("profiles")) == entry.stamp;
            if fresh {
                return Ok(entry
                    .value
                    .iter()
                    .map(|item| item.profile.clone())
                    .collect());
            }
        }
        let store = self.clone();
        task::spawn_blocking(move || {
            let stamp = index::EntryStamp::read(&store.inner.root.join("profiles"));
            let has_watcher = store.has_active_watcher();
            let versioned = store.list_versioned_profiles_document()?;
            store
                .inner
                .index
                .set_profiles(Arc::new(versioned.clone()), stamp, has_watcher);
            Ok(versioned.into_iter().map(|entry| entry.profile).collect())
        })
        .await
        .map_err(|source| {
            AppError::infrastructure_with_source("读取 profile 任务意外终止", source)
        })?
    }

    /// Return the profile/revision pairs the config page needs; in-memory index hits avoid repeated disk scans.
    async fn list_versioned_profiles(&self) -> AppResult<Vec<VersionedProfile>> {
        if self.ensure_transactions_absent_fast().is_ok()
            && let Some(entry) = self.inner.index.get_profiles()
        {
            let fresh = (self.has_active_watcher() && entry.cached_with_watcher)
                || index::EntryStamp::read(&self.inner.root.join("profiles")) == entry.stamp;
            if fresh {
                return Ok((*entry.value).clone());
            }
        }
        let store = self.clone();
        task::spawn_blocking(move || {
            let stamp = index::EntryStamp::read(&store.inner.root.join("profiles"));
            let has_watcher = store.has_active_watcher();
            let versioned = store.list_versioned_profiles_document()?;
            store
                .inner
                .index
                .set_profiles(Arc::new(versioned.clone()), stamp, has_watcher);
            Ok(versioned)
        })
        .await
        .map_err(|source| {
            AppError::infrastructure_with_source("读取 profile 列表任务意外终止", source)
        })?
    }

    /// Read profiles through the application ID mapping, never letting callers pass arbitrary relative paths.
    async fn get_profile(&self, id: &str) -> AppResult<Option<VersionedProfile>> {
        let store = self.clone();
        let id = id.to_owned();
        task::spawn_blocking(move || store.get_profile_document(id))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("读取 profile 任务意外终止", source)
            })?
    }

    /// Preserve profile unknown fields and comments via toml_edit, with atomic CAS performed by the repository.
    async fn save_profile(
        &self,
        draft: ProfileDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedProfile> {
        let store = self.clone();
        task::spawn_blocking(move || store.save_profile_document(draft, expected_revision))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("保存 profile 任务意外终止", source)
            })?
    }

    /// Deletion only targets regular profile files whose revision is unchanged, preventing cross-editor modification loss.
    async fn delete_profile(&self, id: &str, expected_revision: ConfigRevision) -> AppResult<bool> {
        let store = self.clone();
        let id = id.to_owned();
        task::spawn_blocking(move || store.delete_profile_document(id, expected_revision))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("删除 profile 任务意外终止", source)
            })?
    }

    /// Switch default markers within a single blocking transaction; on cross-file commit failure, restore consistency via a local journal.
    async fn set_default_profile(
        &self,
        id: &str,
        expected_revisions: Vec<ProfileRevision>,
    ) -> AppResult<VersionedProfile> {
        let store = self.clone();
        let id = id.to_owned();
        task::spawn_blocking(move || store.set_default_profile_document(id, expected_revisions))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("切换默认 profile 任务意外终止", source)
            })?
    }
}

/// Both entries share the same transaction gate and schema/association validation; this helper itself only reads the given root.
///
/// @author kongweiguang
fn validate_configuration_root_read_only(
    root: &Path,
    scope: ConfigurationValidationScope,
    host_types: &HostConfigurationCatalog,
) -> AppResult<ConfigurationValidationReport> {
    ensure_configuration_transactions_absent_at_root(root)?;
    validation::validate_configuration_root(root, scope, host_types)
}

/// Check both kinds of unfinished config transactions at fixed paths, creating no directories, locks or recovery materials.
///
/// @author kongweiguang
fn ensure_configuration_transactions_absent_at_root(root: &Path) -> AppResult<()> {
    profile_default_transaction::ensure_profile_default_transaction_absent(root)?;
    host_group_transaction::ensure_host_group_transaction_absent(root)
}

#[async_trait::async_trait]
impl ConfigurationValidationRepository for ConfigurationStore {
    /// Hand config scanning and TOML parsing to the Tokio blocking pool; the validator itself is always read-only.
    async fn validate_configuration(
        &self,
        scope: ConfigurationValidationScope,
    ) -> AppResult<ConfigurationValidationReport> {
        let store = self.clone();
        task::spawn_blocking(move || store.validate_configuration_document(scope))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("配置校验任务意外终止", source)
            })?
    }
}

impl std::fmt::Display for ConfigurationStoreInitError {
    /// Only emit stable startup errors, never exposing config root paths to IPC or UI text.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("无法初始化用户配置目录")
    }
}

impl Error for ConfigurationStoreInitError {
    /// Keep the underlying directory creation cause for internal desktop diagnostics.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.source)
    }
}

/// Fresh startup only reads the current generated guide or seeds missing files; historical bodies are handled by a separate migration planner.
///
/// @author kongweiguang
fn ensure_config_guide(root: &Path, storage: &StorageCoordinator) -> ConfigurationGuideStatus {
    let destination = root.join("kerminal-config.md");
    let Ok(_lock) = storage.lock() else {
        return ConfigurationGuideStatus::Unavailable;
    };
    let metadata = match fs::symlink_metadata(&destination) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return create_config_guide(root, &destination);
        }
        Err(_) => return ConfigurationGuideStatus::Unavailable,
    };
    if !metadata.is_file() && !metadata.file_type().is_symlink() {
        return ConfigurationGuideStatus::UserModified;
    }

    let existing = match fs::read(&destination) {
        Ok(contents) => contents,
        Err(_) => return ConfigurationGuideStatus::Unavailable,
    };
    let classification = classify_runtime_config_guide(&existing);
    match classification {
        ConfigGuideClassification::Current => ConfigurationGuideStatus::Current,
        ConfigGuideClassification::Future(revision) => {
            ConfigurationGuideStatus::FutureRevision { revision }
        }
        ConfigGuideClassification::Modified => ConfigurationGuideStatus::UserModified,
    }
}

/// Runtime only recognizes the current body and digest-validated future revisions, containing no historical version upgrade rules.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigGuideClassification {
    Current,
    Future(u32),
    Modified,
}

/// Only the current revision is recognized as the managed guide; old digest whitelists stay in the one-shot migration module.
///
/// @author kongweiguang
fn classify_runtime_config_guide(contents: &[u8]) -> ConfigGuideClassification {
    let Some((revision, digest)) = config_guide_marker(contents) else {
        return ConfigGuideClassification::Modified;
    };
    if revision > CONFIG_GUIDE_REVISION {
        return ConfigGuideClassification::Future(revision);
    }
    if revision == CONFIG_GUIDE_REVISION && digest == config_guide_digest(CONFIG_GUIDE) {
        ConfigGuideClassification::Current
    } else {
        ConfigGuideClassification::Modified
    }
}

/// Parse the generated marker and validate the body digest, so hand-copied markers are never mistaken as proof of generated-file ownership.
///
/// @author kongweiguang
pub(crate) fn config_guide_marker(contents: &[u8]) -> Option<(u32, String)> {
    let source = std::str::from_utf8(contents).ok()?;
    let (header, body) = source.split_once('\n')?;
    let header = header.strip_suffix('\r').unwrap_or(header);
    let metadata = header.strip_prefix(CONFIG_GUIDE_MARKER_PREFIX)?;
    let metadata = metadata.strip_suffix(" -->")?;
    let (revision, expected_digest) = metadata.split_once(" sha256=")?;
    let revision = revision.parse::<u32>().ok()?;
    let digest = config_guide_digest(body);
    (digest == expected_digest).then_some((revision, digest))
}

/// Machine-generated marker for co-generated documents; digests normalize line endings, compatible with Windows and Unix user directories.
///
/// @author kongweiguang
pub(crate) fn managed_config_guide() -> Vec<u8> {
    let digest = config_guide_digest(CONFIG_GUIDE);
    format!(
        "{CONFIG_GUIDE_MARKER_PREFIX}{CONFIG_GUIDE_REVISION} sha256={digest} -->\n{CONFIG_GUIDE}"
    )
    .into_bytes()
}

/// Compute digests over the LF-normalized form of UTF-8 text, so editor line-ending conversion is never misjudged as user modification.
///
/// @author kongweiguang
pub(crate) fn config_guide_digest(source: &str) -> String {
    let normalized = source.replace("\r\n", "\n").replace('\r', "\n");
    toml_store::sha256_hex(normalized.as_bytes())
}

/// Seed the guide via same-directory staging + CreateNew, so racing creation never overwrites an earlier user file.
fn create_config_guide(root: &Path, destination: &Path) -> ConfigurationGuideStatus {
    let content = managed_config_guide();
    let _ = root;
    match toml_store::atomic_write_bytes(
        destination,
        &content,
        toml_store::AtomicWriteOptions {
            owner_only_permissions: false,
            ..Default::default()
        },
        || Ok(CommitMode::CreateNew),
        "配置指南",
    ) {
        Ok(()) => ConfigurationGuideStatus::Created,
        Err(error) if error.public_code() == kerminal_application::PublicErrorCode::Conflict => {
            ConfigurationGuideStatus::UserModified
        }
        Err(_) => ConfigurationGuideStatus::Unavailable,
    }
}

/// Convert confined document IDs into fixed config-relative paths, rejecting any escaping components.
fn relative_path(path: &ConfigDocumentPath) -> AppResult<PathBuf> {
    let relative = path
        .relative_path()
        .map_err(|_| AppError::invalid("配置文档路径无效"))?;
    if relative
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(AppError::invalid("配置文档路径无效"));
    }
    Ok(relative)
}

/// Safely join domain enum paths to the single data root, preventing future path-type extensions from introducing directory escape.
fn safe_join(root: &Path, relative: &Path) -> AppResult<PathBuf> {
    if relative
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(AppError::invalid("配置文档路径无效"));
    }
    Ok(root.join(relative))
}

/// Follow legacy workspace link semantics when reading config files; broken links still surface as unreadable errors.
fn read_configuration_file(path: &Path) -> io::Result<Option<String>> {
    let Some(bytes) = toml_store::read_regular_file_bytes(path, None, true)? else {
        return Ok(None);
    };
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|source| io::Error::new(io::ErrorKind::InvalidData, source))
}

/// Compute revisions over content bytes, avoiding false conflicts after TOML re-serialization loses comments or unknown fields.
fn revision_for(source: &str) -> ConfigRevision {
    toml_store::revision_for_bytes(source.as_bytes())
}

/// Compress scan failures into relative recovery items without absolute paths.
fn unreadable_issue(relative_path: String) -> ConfigurationIssue {
    ConfigurationIssue {
        relative_path,
        kind: ConfigurationIssueKind::Unreadable,
        line: None,
        column: None,
    }
}

/// Escape control characters in user file names, so recovery state never directly produces multiline or terminal control sequences.
fn safe_file_name(name: &OsStr) -> String {
    name.to_string_lossy()
        .chars()
        .map(|character| {
            if character.is_control() {
                format!("\\u{{{:x}}}", character as u32)
            } else {
                character.to_string()
            }
        })
        .collect()
}

/// Normalize valid scan-relative paths into forward-slash display form, escaping control characters.
fn safe_relative_path(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(safe_file_name(part)),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Return a millisecond timestamp independent of system clock formatting, keeping profile fields compatible with existing string times.
fn unix_millis_string() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string()
}

/// After same-directory staging, verify the revision a second time, then commit the complete file with no-clobber or replace primitives.
/// Unknown commits preserve surviving staging bytes for verification; only confirmed-uncommitted failures are cleaned up, unknown writes are never replayed automatically.
///
/// @author kongweiguang
fn atomic_replace(
    root: &Path,
    relative: &Path,
    contents: &[u8],
    before_commit: impl FnOnce() -> AppResult<CommitMode>,
) -> AppResult<()> {
    let path = root.join(relative);
    let before_commit = std::cell::RefCell::new(Some(before_commit));
    toml_store::atomic_write_bytes(
        &path,
        contents,
        toml_store::AtomicWriteOptions::default(),
        || {
            let callback = before_commit
                .borrow_mut()
                .take()
                .ok_or_else(|| AppError::infrastructure("原子提交前置检查重复执行"))?;
            callback()
        },
        "配置文档",
    )
}

/// Only links at the final file name are recognized; parent-directory links are still read and written normally per current workspace path usage.
fn final_path_is_symlink(path: &Path) -> io::Result<bool> {
    toml_store::final_path_is_symlink(path)
}

/// The `VersionedTomlStore` codec for `settings.toml`, reusing unified schema validation and preserving patch.
struct SettingsTomlCodec;

impl toml_store::TomlDocumentCodec<SettingsSnapshot> for SettingsTomlCodec {
    /// Run the unified document validator first, then decode into the application-layer settings snapshot.
    fn decode(&self, _relative: &Path, source: &str) -> AppResult<SettingsSnapshot> {
        validation::validate_document(&ConfigDocumentPath::Settings, source)
            .map_err(|source| AppError::configuration_corrupt("设置").with_source(source))?;
        settings::decode_settings(source)
            .map_err(|source| AppError::configuration_corrupt("设置").with_source(source))
    }

    /// Reuse the patch logic preserving unknown fields and comments to generate write-back text.
    fn encode(
        &self,
        _relative: &Path,
        existing: Option<&str>,
        value: &SettingsSnapshot,
    ) -> AppResult<String> {
        settings::patch_settings_document(existing, value)
    }
}

#[derive(Debug)]
struct ConfigurationWriteBlocked;

impl std::fmt::Display for ConfigurationWriteBlocked {
    /// Only represents write rejection by the startup gate, carrying no corrupt file paths or content.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("configuration writes are disabled during recovery")
    }
}

impl Error for ConfigurationWriteBlocked {}

/// The on-disk structure of profile files keeps schema 1 original fields and allows unknown fields to be preserved verbatim after reading.
#[derive(Deserialize)]
struct ProfileTomlDocument {
    id: String,
    name: String,
    shell: String,
    #[serde(default)]
    args: Vec<String>,
    cwd: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    is_default: bool,
    #[serde(default)]
    sidebar_group_id: Option<String>,
    sort_order: i64,
    created_at: String,
    updated_at: String,
}

/// Known schema fields used by profile form write-back; Serialize results are only used to merge corresponding keys of the original TOML.
#[derive(Serialize)]
struct ProfileTomlWrite {
    schema_version: i64,
    id: String,
    name: String,
    shell: String,
    args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    env: BTreeMap<String, String>,
    is_default: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    sidebar_group_id: Option<String>,
    sort_order: i64,
    created_at: String,
    updated_at: String,
}

impl ProfileTomlWrite {
    /// Convert committed form content into a pure domain profile; the schema version still belongs only to the file layer.
    fn into_profile(self) -> TerminalProfile {
        TerminalProfile {
            id: self.id,
            name: self.name,
            shell: self.shell,
            args: self.args,
            cwd: self.cwd,
            env: self.env,
            is_default: self.is_default,
            sidebar_group_id: self.sidebar_group_id,
            sort_order: self.sort_order,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

impl ProfileTomlDocument {
    /// Convert into the plain profile value needed for default terminal target reads, without re-serializing the original TOML.
    fn into_profile(self) -> TerminalProfile {
        TerminalProfile {
            id: self.id,
            name: self.name,
            shell: self.shell,
            args: self.args,
            cwd: self.cwd,
            env: self.env,
            is_default: self.is_default,
            sidebar_group_id: self.sidebar_group_id,
            sort_order: self.sort_order,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

/// Keep machine-diagnosable reasons for file ID mismatch, without attaching raw content to public errors.
#[derive(Debug)]
struct ProfilePathMismatch;

impl std::fmt::Display for ProfilePathMismatch {
    /// Return a fixed summary, avoiding concatenating content-provided IDs into error text.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("profile id does not match its file name")
    }
}

impl Error for ProfilePathMismatch {}
