//! During startup, perform 5 idempotent operations to converge the selection of plugins, and isolate any package corruption within a single plugin.
//!
//! The order of convergence is fixed as follows:
//! 1. Clean up remnants of `.staging/`;
//! 2. Clean up remnants of `.trash/`;
//! 3. Atomic application `.pending/<id>` (Old directories moved to `.trash/` -> New directories moved to `plugins/<id>` -> Cleared `.trash/`);
//! 4. Execute `.pending/<id>.remove` (remove `plugins/<id>`, clean up the entry in `state.toml`, and related `dev_links`);
//! 5. Scanned `plugins/*/` and `dev_links`, aligned with `state.toml` (`schema = 3`), and then generated an activation list.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

use kerminal_application::{
    external_contributions::PreparedPlugin, plugins::is_reserved_plugin_id,
};
use kerminal_domain::plugins::{
    PluginBootMarker, PluginBootPhase, PluginId, PluginSource, PluginStoreState, PluginVersion,
};
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};

use super::{
    layout::{self, LayoutError},
    store::{PluginStore, PluginStoreError, PluginStoreSnapshot, empty_snapshot, layout_error},
};
use kerminal_storage::storage::remove_file_with_parent_sync;

/// The host uses the same protocol verifier to access this port. The startup and installation processes do not need to be explained separately.
pub trait BootPackageValidator {
    type Manifest: Clone;

    /// The caller has specified a specific version directory. It’s still necessary to verify the list of items, package contents, as well as compatibility issues related to identities and APIs.
    fn validate(
        &self,
        directory: &Path,
        id: &PluginId,
        version: &PluginVersion,
        source: PluginSource,
    ) -> Result<Self::Manifest, BootPackageError>;
}

/// Enabled the use of package verification for protocols that require installation. Inventory rules are not replicated across infrastructure components.
pub struct ProtocolBootValidator {
    pub host_api: String,
    pub platform: kerminal_plugin_protocol::Platform,
}

impl BootPackageValidator for ProtocolBootValidator {
    type Manifest = PreparedPlugin;

    /// The source must be authorized to retain the namespace; both the identity, API, and current platform details must match those in the package content.
    fn validate(
        &self,
        directory: &Path,
        id: &PluginId,
        version: &PluginVersion,
        source: PluginSource,
    ) -> Result<Self::Manifest, BootPackageError> {
        let package = self.validated_package(directory, id, version, source)?;
        prepare_plugin(directory, id, version, package)
    }
}

impl ProtocolBootValidator {
    /// Only the package-level verification is completed, and the verified content is returned. No UI resource snapshots are created in advance.
    ///
    /// @author kongweiguang
    pub(super) fn validated_package(
        &self,
        directory: &Path,
        id: &PluginId,
        version: &PluginVersion,
        source: PluginSource,
    ) -> Result<kerminal_plugin_protocol::ValidatedPackage, BootPackageError> {
        use kerminal_plugin_protocol::{ManifestPolicy, Platform, PluginRuntime, ProtocolError};

        let policy = if source == PluginSource::Official && id.as_str().starts_with("kerminal.") {
            ManifestPolicy::Official
        } else {
            ManifestPolicy::ThirdParty
        };
        let package =
            kerminal_plugin_protocol::validate_package(directory, policy).map_err(|error| {
                if matches!(error, ProtocolError::Io { .. }) {
                    BootPackageError::Unavailable
                } else {
                    BootPackageError::Corrupt
                }
            })?;
        if package.manifest.id != id.as_str() || package.manifest.version != version.to_string() {
            return Err(BootPackageError::Corrupt);
        }
        if !package
            .manifest
            .supports_host_api(&self.host_api)
            .map_err(|_| BootPackageError::Corrupt)?
        {
            return Err(BootPackageError::Incompatible);
        }
        let platform = match &package.manifest.runtime {
            PluginRuntime::None { .. } => Platform::Any,
            PluginRuntime::Sidecar { .. } | PluginRuntime::Oneshot { .. } => self.platform,
        };
        package
            .validate_for_platform(platform)
            .map_err(|_| BootPackageError::Incompatible)?;
        Ok(package)
    }
}

const MAX_LOCALE_BYTES: u64 = 1024 * 1024;
pub(super) const MAX_UI_RESOURCE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_UI_SNAPSHOT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_UI_SNAPSHOT_FILES: usize = 1024;

/// Create an immutable snapshot from the same test package. This function should only be called when starting worker threads or background executors.
fn prepare_plugin(
    directory: &Path,
    id: &PluginId,
    version: &PluginVersion,
    package: kerminal_plugin_protocol::ValidatedPackage,
) -> Result<PreparedPlugin, BootPackageError> {
    let mut localizations = BTreeMap::new();
    let mut total = 0u64;
    if let Some(l10n) = &package.manifest.l10n {
        let prefix = format!("{l10n}/");
        for (path, metadata) in &package.files {
            let Some(locale) = path
                .strip_prefix(&prefix)
                .and_then(|name| name.strip_suffix(".json"))
            else {
                continue;
            };
            let bytes = read_snapshot_file(directory, path, metadata.size, MAX_LOCALE_BYTES)?;
            total = total
                .checked_add(bytes.len() as u64)
                .ok_or(BootPackageError::Corrupt)?;
            if total > MAX_UI_SNAPSHOT_BYTES || localizations.len() >= MAX_UI_SNAPSHOT_FILES {
                return Err(BootPackageError::Corrupt);
            }
            let dictionary: LocaleDictionary =
                serde_json::from_slice(&bytes).map_err(|_| BootPackageError::Corrupt)?;
            localizations.insert(locale.to_owned(), dictionary.0);
        }
        if !localizations.contains_key("en") {
            return Err(BootPackageError::Corrupt);
        }
    }

    let mut native_views = BTreeMap::new();
    let mut resource_paths = BTreeSet::new();
    if let Some(icon) = &package.manifest.icon
        && matches!(
            kerminal_plugin_protocol::classify_icon_reference(icon),
            Ok(kerminal_plugin_protocol::IconReference::PackagePath)
        )
    {
        resource_paths.insert(icon.clone());
    }
    for tool in &package.manifest.contributes.tools {
        if let Some(icon) = &tool.icon
            && matches!(
                kerminal_plugin_protocol::classify_icon_reference(icon),
                Ok(kerminal_plugin_protocol::IconReference::PackagePath)
            )
        {
            resource_paths.insert(icon.clone());
        }
    }
    for (view_id, view) in &package.views {
        let value = serde_json::to_value(view).map_err(|_| BootPackageError::Corrupt)?;
        collect_icon_paths(&value, &package.files, &mut resource_paths);
        native_views.insert(view_id.clone(), Arc::new(value));
    }
    let mut resources = BTreeMap::new();
    let mut total = 0u64;
    for path in resource_paths {
        let file = package.files.get(&path).ok_or(BootPackageError::Corrupt)?;
        let bytes = read_snapshot_file(directory, &path, file.size, MAX_UI_RESOURCE_BYTES)?;
        total = total
            .checked_add(bytes.len() as u64)
            .ok_or(BootPackageError::Corrupt)?;
        if total > MAX_UI_SNAPSHOT_BYTES || resources.len() >= MAX_UI_SNAPSHOT_FILES {
            return Err(BootPackageError::Corrupt);
        }
        resources.insert(path, Arc::<[u8]>::from(bytes));
    }
    Ok(PreparedPlugin {
        id: id.clone(),
        version: version.clone(),
        directory: directory.to_path_buf(),
        package: Arc::new(package),
        native_views,
        localizations,
        resources,
    })
}

/// The icon values may be stored within the container nodes. Only the actual files involved in the inventory process are collected, and the icon names are not used as part of the path.
fn collect_icon_paths(
    node: &serde_json::Value,
    files: &BTreeMap<String, kerminal_plugin_protocol::PackageFile>,
    paths: &mut BTreeSet<String>,
) {
    match node {
        serde_json::Value::Object(map) => {
            if let Some(icon) = map.get("icon").and_then(serde_json::Value::as_str)
                && files.contains_key(icon)
            {
                paths.insert(icon.to_owned());
            }
            for child in map.values() {
                collect_icon_paths(child, files, paths);
            }
        }
        serde_json::Value::Array(array) => {
            for child in array {
                collect_icon_paths(child, files, paths);
            }
        }
        _ => {}
    }
}

/// Check each level of the path again and open the handle to prevent resources from exceeding the allocated size during linking or reading.
pub(super) fn read_snapshot_file(
    root: &Path,
    path: &str,
    expected: u64,
    limit: u64,
) -> Result<Vec<u8>, BootPackageError> {
    kerminal_plugin_protocol::validate_package_path(path).map_err(|_| BootPackageError::Corrupt)?;
    if expected > limit {
        return Err(BootPackageError::Corrupt);
    }
    let mut current = root.to_path_buf();
    let mut segments = path.split('/').peekable();
    while let Some(segment) = segments.next() {
        current.push(segment);
        let metadata = fs::symlink_metadata(&current).map_err(|_| BootPackageError::Unavailable)?;
        if !safe_metadata(&metadata)
            || if segments.peek().is_some() {
                !metadata.is_dir()
            } else {
                !metadata.is_file()
            }
        {
            return Err(BootPackageError::Corrupt);
        }
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options
        .open(current)
        .map_err(|_| BootPackageError::Unavailable)?;
    let metadata = file.metadata().map_err(|_| BootPackageError::Unavailable)?;
    if !metadata.is_file() || !safe_metadata(&metadata) || metadata.len() != expected {
        return Err(BootPackageError::Corrupt);
    }
    ensure_single_open_link(&file, &metadata)?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| BootPackageError::Unavailable)?;
    if bytes.len() as u64 != expected {
        return Err(BootPackageError::Corrupt);
    }
    Ok(bytes)
}

/// Unix checks the number of links from the opened file handles, to prevent resource reading from bypassing the package directory boundary.
#[cfg(unix)]
fn ensure_single_open_link(_file: &File, metadata: &fs::Metadata) -> Result<(), BootPackageError> {
    use std::os::unix::fs::MetadataExt;
    if metadata.nlink() != 1 {
        return Err(BootPackageError::Corrupt);
    }
    Ok(())
}

/// The Windows standard library does not expose the number of links. Instead, it uses a unified handle check implemented through `layout::is_single_link_handle`.
#[cfg(windows)]
fn ensure_single_open_link(file: &File, _metadata: &fs::Metadata) -> Result<(), BootPackageError> {
    let single = layout::is_single_link_handle(file).map_err(|_| BootPackageError::Unavailable)?;
    if !single {
        return Err(BootPackageError::Corrupt);
    }
    Ok(())
}

/// Platforms with unverified hard links must be denied access, rather than treating these risks as legitimate.
#[cfg(not(any(unix, windows)))]
fn ensure_single_open_link(_file: &File, _metadata: &fs::Metadata) -> Result<(), BootPackageError> {
    Err(BootPackageError::Unavailable)
}

/// When reading the translation, it is necessary to retain the semantic distinction between duplicate keys used in the protocol. This ensures that there are no discrepancies with the validated interpretations.
struct LocaleDictionary(BTreeMap<String, String>);

impl<'de> Deserialize<'de> for LocaleDictionary {
    /// Only strings and dictionaries are accepted as input. Duplicate keys cannot be silently overwritten by the JSON parser.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DictionaryVisitor;
        impl<'de> Visitor<'de> for DictionaryVisitor {
            type Value = LocaleDictionary;

            /// Errors should only describe the format, avoiding any translation content provided by the echo plugins.
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a translation object without duplicate keys")
            }

            /// Check each identity individually. Nested structures or non-string translations are not accepted.
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, String>()? {
                    if entries.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate translation key"));
                    }
                }
                Ok(LocaleDictionary(entries))
            }
        }
        deserializer.deserialize_map(DictionaryVisitor)
    }
}

/// Fixed error categories are used for display purposes, to avoid introducing unreliable information or local paths into the system.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BootPackageError {
    Missing,
    Corrupt,
    Incompatible,
    Unavailable,
    /// The old script list is still retained in a directory for unmounting purposes, but the current protocol no longer parses or executes it.
    Unsupported,
    /// The plugins that were manually installed have not been confirmed to be enabled yet.
    Unconfirmed,
}

/// The installation process is frozen together with the declaration phase. Disabling plugins still allows for the display of static hosting configuration information.
#[derive(Clone, Debug)]
pub struct BootPlugin<M> {
    pub id: PluginId,
    pub version: PluginVersion,
    pub directory: PathBuf,
    pub enabled: bool,
    pub manifest: M,
}

/// The snapshot is only returned after 5 steps of convergence and state submission. The caller cannot register unconverged versions that are yet to take effect.
#[derive(Clone, Debug)]
pub struct BootSnapshot<M> {
    pub boot_id: String,
    pub safe_mode: bool,
    /// Does this startup process completely bypass the traditional disk boot procedure, and only loads the built-in capabilities?
    pub builtin_only: bool,
    pub store: PluginStoreSnapshot,
    pub plugins: Vec<BootPlugin<M>>,
    pub rejected: BTreeMap<PluginId, BootPackageError>,
    pub cleanup_failed: bool,
}

/// The offline snapshot also returns both available declarations and reasons for rejection, without falsifying the transaction start flag.
pub type StaticPluginSnapshot<M> = (Vec<BootPlugin<M>>, BTreeMap<PluginId, BootPackageError>);

/// Snapshot in windowless running mode: No directory modifications or status upgrades are performed. Only the current disk directory and status are read-only.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub struct StaticPluginCatalogSnapshot<M> {
    pub plugins: Vec<BootPlugin<M>>,
    pub rejected: BTreeMap<PluginId, BootPackageError>,
}

impl<M> BootSnapshot<M> {
    /// The safe mode and disabled state only affect the loading process; they do not delete any verified declarations or persistent identities.
    pub fn enabled_plugins(&self) -> impl Iterator<Item = &BootPlugin<M>> {
        self.plugins
            .iter()
            .filter(|plugin| plugin.enabled && !self.safe_mode)
    }
}

impl PluginStore {
    /// The offline tool only reads the effective version of the package. It does not create locks,
    /// apply `.pending/`, or modify `state.toml` or `.boot.toml`. The state is checked twice to
    /// ensure that the installation choices remain unchanged during the package verification
    /// process. Inaccessible packages are marked as rejected.
    ///
    /// @author kongweiguang
    pub fn read_static_plugins<V: BootPackageValidator>(
        &self,
        validator: &V,
    ) -> Result<StaticPluginSnapshot<V::Manifest>, PluginStoreError> {
        let snapshot = self.read_static_catalog(validator)?;
        Ok((snapshot.plugins, snapshot.rejected))
    }

    /// It only reads the current disk state and the ready external packages stored in `dev_links`.
    /// It never writes any information related to the disk’s state or startup markers. By comparing
    /// the state before and after reading, it ensures that no concurrent modifications occur during
    /// the reading process. In case of conflicts, an error is clearly reported instead of combining
    /// half-finished data into a single view.
    ///
    /// @author kongweiguang
    pub fn read_static_catalog<V: BootPackageValidator>(
        &self,
        validator: &V,
    ) -> Result<StaticPluginCatalogSnapshot<V::Manifest>, PluginStoreError> {
        let before = self.read_unlocked()?;
        let mut plugins = Vec::new();
        let mut rejected = BTreeMap::new();
        let candidates = collect_static_candidates(self.root(), &before.state)?;
        for (id, directory) in candidates {
            if is_reserved_plugin_id(id.as_str()) {
                rejected.insert(id, BootPackageError::Unsupported);
                continue;
            }
            let enabled = before.state.enabled.get(&id).copied().unwrap_or(false);
            match read_discovered_package(&directory, validator, &id) {
                Ok((version, manifest)) => plugins.push(BootPlugin {
                    id,
                    version,
                    directory,
                    enabled,
                    manifest,
                }),
                Err(reason) => {
                    rejected.insert(id, reason);
                }
            }
        }
        if self.read_unlocked()?.state != before.state {
            return Err(PluginStoreError::Conflict);
        }
        Ok(StaticPluginCatalogSnapshot { plugins, rejected })
    }

    /// Idempotent 5-step startup convergence: Converge disk directories and `state.toml`
    /// (`schema = 3`) in a unified storage lock, maintaining an independent `.boot.toml` early
    /// failure protection flag. The results of any interruption or restart are consistent.
    ///
    /// @author kongweiguang
    pub fn begin_startup<V: BootPackageValidator>(
        &self,
        validator: &V,
        requested_safe_mode: bool,
    ) -> Result<BootSnapshot<V::Manifest>, PluginStoreError> {
        self.with_write_lock(|current| {
            let prior_crashes =
                self.read_boot_marker_unlocked()?
                    .map_or(0, |boot| match boot.phase {
                        PluginBootPhase::RegistryFrozen => {
                            boot.consecutive_early_crashes.saturating_add(1)
                        }
                        PluginBootPhase::Starting | PluginBootPhase::FirstFrame => 0,
                    });
            let safe_mode = requested_safe_mode || prior_crashes >= 2;
            let boot_id = uuid::Uuid::new_v4().to_string();
            let boot_marker = PluginBootMarker {
                id: boot_id.clone(),
                phase: PluginBootPhase::Starting,
                consecutive_early_crashes: prior_crashes,
            };

            let mut next = current.state.clone();

            // Step 1: Clean up the remaining directories related to `.staging/`.
            let mut cleanup_failed = !layout::cleanup_staging(self.root()).unwrap_or(false);
            // Step 2: Clean up the remaining directories related to `.trash/`.
            cleanup_failed |= !layout::cleanup_trash(self.root()).unwrap_or(false);

            let mut rejected = BTreeMap::new();
            // Step 3: Apply the atomic application `.pending/<id>` (first remove `.trash/` for older versions, then rename the new version, and finally clear `.trash/`).
            cleanup_failed |= apply_pending_packages(self.root(), &mut next, &mut rejected)?;
            // Step 4: Execute `.pending/<id>.remove` (Delete `plugins/<id>`, clean up `state.toml` and __CODE3%).
            cleanup_failed |= apply_pending_removals(self.root(), &mut next, &mut rejected)?;
            // Step 5: Scan `plugins/*/` and `dev_links`, align them with `state.toml` (schema = 3), clean up invalid records, and generate an activation list.
            let plugins =
                align_and_build_plugins(self.root(), validator, &mut next, &mut rejected)?;

            let store = if !current.is_persisted() || next != current.state {
                self.compare_and_swap_locked(current, next)?
            } else {
                current.clone()
            };
            self.write_boot_marker_unlocked(&boot_marker)?;

            Ok(BootSnapshot {
                boot_id,
                safe_mode,
                builtin_only: false,
                store,
                plugins,
                rejected,
                cleanup_failed,
            })
        })
    }

    /// Snapshot in pure memory built-in mode: No entries are read, created, or cleared `plugins/`.
    /// Therefore, the schema, fork recovery records, and insecure directories remain 100% intact in
    /// the future.
    ///
    /// @author kongweiguang
    pub fn builtin_only_snapshot<M>(&self, requested_safe_mode: bool) -> BootSnapshot<M> {
        BootSnapshot {
            boot_id: uuid::Uuid::new_v4().to_string(),
            safe_mode: requested_safe_mode,
            builtin_only: true,
            store: empty_snapshot(),
            plugins: Vec::new(),
            rejected: BTreeMap::new(),
            cleanup_failed: false,
        }
    }

    /// It serves as an internal mode entry, similar to the normal startup process. The verifier
    /// parameters are kept unchanged, allowing them to be uniformly configured by the caller.
    /// Neither `begin_startup()` is called, nor are `.boot.toml` or state files used in this mode.
    ///
    /// @author kongweiguang
    pub fn begin_builtin_only_startup<V: BootPackageValidator>(
        &self,
        _validator: &V,
        requested_safe_mode: bool,
    ) -> Result<BootSnapshot<V::Manifest>, PluginStoreError> {
        Ok(self.builtin_only_snapshot(requested_safe_mode))
    }
}

/// Step 3: Apply the atomic function `.pending/<id>`.
///
/// For each valid and non-reserved `.pending/<id>`: If the old `plugins/<id>` exists, first move
/// the atoms to `.trash/<id>-<uuid>`, then rename the `.pending/<id>` atoms to `plugins/<id>`.
/// Subsequently, clean up `.trash/`. If a crash occurs after moving to `.trash/`, restarting next
/// time will allow for idempotent recovery by replaying the movement after step 2, using `.trash/`
/// for cleanup.
///
/// @author kongweiguang
fn apply_pending_packages(
    root: &Path,
    state: &mut PluginStoreState,
    rejected: &mut BTreeMap<PluginId, BootPackageError>,
) -> Result<bool, PluginStoreError> {
    let pending_dir = layout::pending_root(root);
    let metadata = match fs::symlink_metadata(&pending_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(PluginStoreError::Io(error)),
    };
    if !metadata.is_dir() || !safe_metadata(&metadata) {
        return Err(layout_error(LayoutError::Unsafe("插件待生效目录不安全")));
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(&pending_dir).map_err(PluginStoreError::Io)? {
        let entry = entry.map_err(PluginStoreError::Io)?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.ends_with(layout::REMOVE_SUFFIX) {
            continue;
        }
        entries.push((name.to_owned(), entry.path()));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    let mut cleanup_failed = false;
    for (name, pending_path) in entries {
        let Ok(id) = PluginId::parse(&name) else {
            cleanup_failed = true;
            continue;
        };
        if is_reserved_plugin_id(id.as_str()) {
            rejected.insert(id, BootPackageError::Unsupported);
            if layout::remove_tree_verified(&pending_path).is_err() {
                cleanup_failed = true;
            }
            continue;
        }
        if layout::verify_directory(&pending_path).is_err() {
            rejected.insert(id, BootPackageError::Corrupt);
            cleanup_failed = true;
            continue;
        }
        let target_path = layout::package_directory(root, &id);
        let operation_id = uuid::Uuid::new_v4().to_string();
        match fs::symlink_metadata(&target_path) {
            Ok(target_meta) => {
                if !target_meta.is_dir() || !safe_metadata(&target_meta) {
                    rejected.insert(id, BootPackageError::Corrupt);
                    cleanup_failed = true;
                    continue;
                }
                let Ok(trash_path) = layout::trash_directory(root, &id, &operation_id) else {
                    rejected.insert(id, BootPackageError::Corrupt);
                    cleanup_failed = true;
                    continue;
                };
                if layout::move_directory(&target_path, &trash_path, &operation_id).is_err() {
                    // When the single plugin directory is occupied or needs to be moved, only that plugin will be isolated. The plugin’s state will be saved in a.pending format for retrying later. The entire application will not be interrupted during this process.
                    rejected.insert(id, BootPackageError::Corrupt);
                    cleanup_failed = true;
                    continue;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                rejected.insert(id, BootPackageError::Corrupt);
                cleanup_failed = true;
                continue;
            }
        }
        if layout::move_directory(&pending_path, &target_path, &operation_id).is_err() {
            rejected.insert(id, BootPackageError::Corrupt);
            cleanup_failed = true;
            continue;
        }
        cleanup_failed |= !layout::cleanup_trash(root).unwrap_or(false);
        state.enabled.entry(id).or_insert(true);
    }
    Ok(cleanup_failed)
}

/// Step 4: Execute `.pending/<id>.remove`.
///
/// First, remove `plugins/<id>` (if it represents a built-in reserved identity, then refuse to
/// delete the directory and record it in `rejected`; if it no longer exists, idempotently skip this
/// step). Then, clean up the plugin entries in `state.enabled` and `state.dev_links`. Finally,
/// remove the `.pending/<id>.remove` marker file. Note that the `plugins/data/<id>/` user data must
/// not be deleted at all.
///
/// @author kongweiguang
fn apply_pending_removals(
    root: &Path,
    state: &mut PluginStoreState,
    rejected: &mut BTreeMap<PluginId, BootPackageError>,
) -> Result<bool, PluginStoreError> {
    let pending_dir = layout::pending_root(root);
    let metadata = match fs::symlink_metadata(&pending_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(PluginStoreError::Io(error)),
    };
    if !metadata.is_dir() || !safe_metadata(&metadata) {
        return Err(layout_error(LayoutError::Unsafe("插件待生效目录不安全")));
    }
    let mut markers = Vec::new();
    for entry in fs::read_dir(&pending_dir).map_err(PluginStoreError::Io)? {
        let entry = entry.map_err(PluginStoreError::Io)?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(stem) = name.strip_suffix(layout::REMOVE_SUFFIX) else {
            continue;
        };
        markers.push((stem.to_owned(), entry.path()));
    }
    markers.sort_by(|left, right| left.0.cmp(&right.0));

    let mut cleanup_failed = false;
    for (stem, marker_path) in markers {
        let Ok(id) = PluginId::parse(&stem) else {
            cleanup_failed = true;
            continue;
        };
        let marker_meta = match fs::symlink_metadata(&marker_path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(PluginStoreError::Io(error)),
        };
        if !marker_meta.is_file() || !safe_metadata(&marker_meta) {
            cleanup_failed = true;
            continue;
        }
        if is_reserved_plugin_id(id.as_str()) {
            // Retain the identity, but do not perform any directory deletion operations. Instead, clean up any remaining markers and status entries.
            rejected.insert(id.clone(), BootPackageError::Unsupported);
            state.enabled.remove(&id);
            state.dev_links.remove(&id);
            if remove_file_with_parent_sync(&marker_path).is_err() {
                cleanup_failed = true;
            }
            continue;
        }
        let target_path = layout::package_directory(root, &id);
        match fs::symlink_metadata(&target_path) {
            Ok(meta) if meta.is_dir() && safe_metadata(&meta) => {
                // First, move the files to `.trash/` before cleaning up. This prevents
                // interruptions during the deletion process, ensuring that any partially deleted
                // files are still available for use in step 5. If a single plugin removal fails,
                // mark it as `.remove` and wait until the next startup attempt to retry. In no case
                // should the application’s operation be interrupted during this process.
                let operation_id = uuid::Uuid::new_v4().to_string();
                let Ok(trash_path) = layout::trash_directory(root, &id, &operation_id) else {
                    cleanup_failed = true;
                    continue;
                };
                if layout::move_directory(&target_path, &trash_path, &operation_id).is_err() {
                    cleanup_failed = true;
                    continue;
                }
                cleanup_failed |= !layout::cleanup_trash(root).unwrap_or(false);
            }
            Ok(_) => {
                cleanup_failed = true;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                cleanup_failed = true;
                continue;
            }
        }
        state.enabled.remove(&id);
        state.dev_links.remove(&id);
        if remove_file_with_parent_sync(&marker_path).is_err() {
            cleanup_failed = true;
        }
    }
    Ok(cleanup_failed)
}

/// Step 5: Scan `plugins/*/` and the registered `dev_links`. Align with `state.toml`, clean up invalid records, and generate an activation list.
///
/// Decision-making regarding rules:
/// - External directories or records that occupy built-in reserved identities (such as
///   `kerminal.core`) will never be included in the active list. Records related to `state.enabled`
///   and `state.dev_links` will be cleared, and the identity will be recorded in `rejected`.
/// - Invalid or missing `dev_links` paths are directly removed from `state.dev_links`. If there is
///   no corresponding `plugins/<id>/`, then its associated `state.enabled` entries will also be
///   cleared.
/// - Any newly discovered disks that are manually placed into the directory (not registered in
///   `state.enabled`) will not be automatically written to `state.enabled`. They remain unconfirmed,
///   at `enabled = false`, until the user completes the fingerprint verification on the extended
///   page.
///
/// @author kongweiguang
fn align_and_build_plugins<V: BootPackageValidator>(
    root: &Path,
    validator: &V,
    state: &mut PluginStoreState,
    rejected: &mut BTreeMap<PluginId, BootPackageError>,
) -> Result<Vec<BootPlugin<V::Manifest>>, PluginStoreError> {
    let mut disk_dirs = BTreeMap::new();
    let plugins_dir = layout::plugin_root(root);
    match fs::symlink_metadata(&plugins_dir) {
        Ok(metadata) => {
            if !metadata.is_dir() || !safe_metadata(&metadata) {
                return Err(layout_error(LayoutError::Unsafe("插件根目录不安全")));
            }
            for entry in fs::read_dir(&plugins_dir).map_err(PluginStoreError::Io)? {
                let entry = entry.map_err(PluginStoreError::Io)?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if is_reserved_plugin_entry(name) {
                    continue;
                }
                let Ok(id) = PluginId::parse(name) else {
                    continue;
                };
                if is_reserved_plugin_id(id.as_str()) {
                    rejected.insert(id, BootPackageError::Unsupported);
                    continue;
                }
                disk_dirs.insert(id, entry.path());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(PluginStoreError::Io(error)),
    }

    // Invalid `dev_links` has been corrected and removed.
    let mut valid_dev_links = BTreeMap::new();
    let dev_keys: Vec<_> = state.dev_links.keys().cloned().collect();
    for id in dev_keys {
        if is_reserved_plugin_id(id.as_str()) {
            state.dev_links.remove(&id);
            state.enabled.remove(&id);
            rejected.insert(id, BootPackageError::Unsupported);
            continue;
        }
        let Some(path) = state.dev_links.get(&id).cloned() else {
            continue;
        };
        if path.is_absolute() && layout::verify_directory(&path).is_ok() {
            valid_dev_links.insert(id, path);
        } else {
            state.dev_links.remove(&id);
        }
    }

    // Clean up all invalid, reserved, or missing records in `state.enabled`.
    let enabled_keys: Vec<_> = state.enabled.keys().cloned().collect();
    for id in enabled_keys {
        if is_reserved_plugin_id(id.as_str()) {
            state.enabled.remove(&id);
            rejected.insert(id, BootPackageError::Unsupported);
            continue;
        }
        if !disk_dirs.contains_key(&id) && !valid_dev_links.contains_key(&id) {
            state.enabled.remove(&id);
        }
    }

    // The effective dev_link setting is enabled by default. Any newly discovered manual drop-ins on
    // disks will never be written to `state.enabled`; they remain unregistered, forcing the use of
    // extended page fingerprints for verification. All items listed in the inventory are set to be
    // disabled, according to the default setting of `false`.
    for id in valid_dev_links.keys() {
        state.enabled.entry(id.clone()).or_insert(true);
    }

    // Merge the disk directories with valid dev_links (devlinks take precedence). Then verify and generate an activation list.
    let mut resolved = disk_dirs;
    for (id, path) in valid_dev_links {
        resolved.insert(id, path);
    }

    let mut plugins = Vec::new();
    for (id, directory) in resolved {
        let enabled = state.enabled.get(&id).copied().unwrap_or(false);
        match read_discovered_package(&directory, validator, &id) {
            Ok((version, manifest)) => plugins.push(BootPlugin {
                id,
                version,
                directory,
                enabled,
                manifest,
            }),
            Err(reason) => {
                rejected.insert(id, reason);
            }
        }
    }
    Ok(plugins)
}

/// Only read-only access is granted to the package directories in `plugins/*/` and `dev_links`; these directories are used by `read_static_catalog`.
///
/// @author kongweiguang
fn collect_static_candidates(
    root: &Path,
    state: &PluginStoreState,
) -> Result<BTreeMap<PluginId, PathBuf>, PluginStoreError> {
    let mut candidates = BTreeMap::new();
    let plugins_dir = layout::plugin_root(root);
    match fs::symlink_metadata(&plugins_dir) {
        Ok(metadata) => {
            if !metadata.is_dir() || !safe_metadata(&metadata) {
                return Err(layout_error(LayoutError::Unsafe("插件根目录不安全")));
            }
            for entry in fs::read_dir(&plugins_dir).map_err(PluginStoreError::Io)? {
                let entry = entry.map_err(PluginStoreError::Io)?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if is_reserved_plugin_entry(name) {
                    continue;
                }
                let Ok(id) = PluginId::parse(name) else {
                    continue;
                };
                candidates.insert(id, entry.path());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(PluginStoreError::Io(error)),
    }
    for (id, path) in &state.dev_links {
        if path.is_absolute() && layout::verify_directory(path).is_ok() {
            candidates.insert(id.clone(), path.clone());
        }
    }
    Ok(candidates)
}

/// Extract the version number of the detection package and use it to call the unified verifier for generating the execution list. The old script package is categorized as `Unsupported`.
///
/// @author kongweiguang
pub(super) fn read_discovered_package<V: BootPackageValidator>(
    directory: &Path,
    validator: &V,
    id: &PluginId,
) -> Result<(PluginVersion, V::Manifest), BootPackageError> {
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(BootPackageError::Missing);
        }
        Err(_) => return Err(BootPackageError::Unavailable),
    };
    if !metadata.is_dir() || !safe_metadata(&metadata) {
        return Err(BootPackageError::Corrupt);
    }
    let Some(probed) = probe_manifest(directory) else {
        return Err(BootPackageError::Corrupt);
    };
    if probed.runtime_kind == "script" {
        return Err(BootPackageError::Unsupported);
    }
    let Ok(manifest_id) = PluginId::parse(&probed.id) else {
        return Err(BootPackageError::Corrupt);
    };
    if manifest_id != *id {
        return Err(BootPackageError::Corrupt);
    }
    let Ok(version) = PluginVersion::parse(&probed.version) else {
        return Err(BootPackageError::Corrupt);
    };
    let manifest = validator.validate(directory, id, &version, PluginSource::Local)?;
    Ok((version, manifest))
}

/// Status files, recovery materials, shared directories, and point directories are not considered to be part of the plugin’s identity.
pub(super) fn is_reserved_plugin_entry(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    name.starts_with('.')
        || name == layout::DATA_DIRECTORY
        || name == layout::LOGS_DIRECTORY
        || name == layout::CATALOG_CACHE_DIRECTORY
        || lower == layout::STATE_FILE
        || lower == layout::LEGACY_STATE_JSON_FILE
        || (lower.starts_with("state-recovery-") && lower.ends_with(".json"))
}

/// The restricted read detection only retrieves the ID, version, and execution type. It does not parse the view data, execute any operations, or write anything back to the database.
pub(super) struct ProbedManifest {
    pub id: String,
    pub version: String,
    pub runtime_kind: String,
}

pub(super) fn probe_manifest(directory: &Path) -> Option<ProbedManifest> {
    let path = directory.join(kerminal_plugin_protocol::MANIFEST_FILE_NAME);
    let metadata = fs::symlink_metadata(&path).ok()?;
    if !metadata.is_file()
        || !safe_metadata(&metadata)
        || metadata.len() == 0
        || metadata.len() > kerminal_plugin_protocol::MAX_MANIFEST_BYTES as u64
    {
        return None;
    }
    let file = layout::open_read_no_follow(&path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || !safe_metadata(&opened) || opened.len() != metadata.len() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(kerminal_plugin_protocol::MAX_MANIFEST_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > kerminal_plugin_protocol::MAX_MANIFEST_BYTES {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    Some(ProbedManifest {
        id: value.get("id")?.as_str()?.to_owned(),
        version: value.get("version")?.as_str()?.to_owned(),
        runtime_kind: value.get("runtime")?.get("kind")?.as_str()?.to_owned(),
    })
}

/// Windows Junction points, along with other redirection points, are not allowed to be used as part of the startup or cleanup paths.
fn safe_metadata(metadata: &fs::Metadata) -> bool {
    layout::safe_metadata(metadata)
}
