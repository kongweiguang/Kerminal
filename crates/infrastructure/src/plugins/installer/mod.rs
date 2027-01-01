//! The installer only releases verified, immutable versions of `.pending/`: the enable/disable switch is managed via `state.toml`.
//!
//! @author kongweiguang

mod archive;
mod download;

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    extensions::{
        CatalogSelection, DEFAULT_PLUGIN_CATALOG_URL, DropInInspection, ExtensionChange,
        ExtensionIcon, ExtensionReceipt, ExtensionsOverview, InstallProgress, InstalledPluginView,
        LocalPackageInspection, PendingPluginOperation, PluginPackageStore,
    },
    plugin_ports::PluginProcessPort,
    plugin_settings::PluginSettingsService,
    plugins::is_reserved_plugin_id,
};
use kerminal_domain::plugins::{
    PluginFingerprint, PluginId, PluginInstallStatus, PluginSource, PluginUnsupportedReason,
    PluginVersion,
};
use kerminal_plugin_protocol::{IconReference, ManifestPolicy, Platform, classify_icon_reference};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

use super::{
    boot::{
        BootPackageError, BootPackageValidator, ProtocolBootValidator, is_reserved_plugin_entry,
        probe_manifest,
    },
    catalog::CatalogClient,
    layout::{self, LayoutError},
    store::{PluginStore, PluginStoreError},
};
use crate::storage::{AtomicCommitError, CommitMode, commit_staged_file};

/// All entries share the same directory for storing credentials, status information, and settings.
#[derive(Clone)]
pub struct PackageInstaller {
    store: PluginStore,
    catalog: Arc<CatalogClient>,
    settings: Arc<PluginSettingsService>,
    host_api: String,
    platform: Platform,
}

impl PackageInstaller {
    /// The platform and APIs are fixed by the composite root. Plugins and interfaces cannot replace the host identity.
    pub fn new(
        store: PluginStore,
        catalog: Arc<CatalogClient>,
        settings: Arc<PluginSettingsService>,
        host_api: String,
        platform: Platform,
    ) -> Self {
        Self {
            store,
            catalog,
            settings,
            host_api,
            platform,
        }
    }

    /// Bind the monitored process ports to the shared settings service. This allows for independent testing, or verifying the status of active processes in Sidecar/OneShot before deleting any data.
    ///
    /// If the caller provides `PluginSettingsService`, which has already been bound to the same
    /// process port via `bind_process_port` externally, both methods are completely compatible and
    /// idempotent. It is recommended to explicitly call this method whenever the root combination
    /// is used, so as to clearly indicate the active process gate at the assembly boundary.
    ///
    /// @author kongweiguang
    pub fn with_process_port(self, process: Arc<dyn PluginProcessPort>) -> Self {
        self.settings.bind_process_port(process);
        self
    }

    /// Select the exact version and platform from the same trusted snapshot; the caller's concatenated URL cannot be accepted.
    async fn selected_asset(
        &self,
        selection: &CatalogSelection,
    ) -> AppResult<(kerminal_application::extensions::CatalogAsset, String)> {
        if selection.platform != Platform::Any && selection.platform != self.platform {
            return Err(AppError::invalid("插件资产平台不匹配"));
        }
        let verified = self.catalog.cached_matching(&selection.identity).await?;
        let plugin = verified
            .snapshot
            .catalog
            .plugins
            .iter()
            .find(|plugin| plugin.id == selection.id)
            .ok_or_else(|| AppError::not_found("插件目录条目不存在"))?;
        let version = plugin
            .versions
            .iter()
            .find(|version| version.version == selection.version)
            .ok_or_else(|| AppError::not_found("插件目录版本不存在"))?;
        let asset = version
            .assets
            .iter()
            .find(|asset| asset.platform == selection.platform)
            .ok_or_else(|| AppError::not_found("插件目录资产不存在"))?;
        Ok((asset.clone(), version.api.clone()))
    }

    /// Check the remaining space before starting. The unpacked files will be stored in `.staging/<uuid>`, and the first step of the process will reclaim any remnants from the crash.
    ///
    /// @author kongweiguang
    fn stage(&self, bytes: u64) -> AppResult<Stage> {
        let root = self.store.root();
        let staging_root = layout::ensure_directory(
            root,
            &[layout::PLUGINS_DIRECTORY, layout::STAGING_DIRECTORY],
        )
        .map_err(layout_app_error)?;
        let canonical = fs::canonicalize(&staging_root)
            .map_err(|e| AppError::infrastructure_with_source("解析插件暂存路径失败", e))?;
        let disks = sysinfo::Disks::new_with_refreshed_list()
            .map_err(|e| AppError::infrastructure_with_source("读取磁盘空间列表失败", e))?;
        let disk = disks
            .iter()
            .filter(|disk| path_on_mount(&canonical, disk.mount_point()))
            .max_by_key(|disk| disk.mount_point().components().count())
            .ok_or_else(|| AppError::infrastructure("无法确定插件暂存磁盘剩余空间"))?;
        let required = bytes
            .checked_mul(3)
            .ok_or_else(|| AppError::invalid("插件安装包大小无效"))?;
        if disk.available_space() < required {
            return Err(AppError::invalid("插件安装空间不足"));
        }
        let operation_id = uuid::Uuid::new_v4().to_string();
        let directory = staging_root.join(&operation_id);
        fs::create_dir(&directory)
            .map_err(|e| AppError::infrastructure_with_source("创建插件暂存失败", e))?;
        layout::verify_directory(&directory).map_err(layout_app_error)?;
        Ok(Stage {
            directory,
            operation_id,
        })
    }

    /// After the complete verification is completed, the compressed files will be moved to `.pending/<id>` directory. Additionally, the flag indicating whether this feature is enabled or not will be retained in `state.toml` by default.
    ///
    /// Starting step 3 will automatically complete the atomic replacement of the old version into
    /// `.trash/` with the new version. Therefore, no complex journal maintenance is required here.
    /// If `state.toml` CAS fails and it is confirmed that no changes have been committed,
    /// immediately reclaim `.pending/<id>` to prevent any remaining invalid changes from lingering.
    ///
    /// @author kongweiguang
    fn prepare_and_commit(
        &self,
        stage: &Stage,
        source: PluginSource,
        expected: Option<(&CatalogSelection, &str)>,
        verified: &archive::ArchiveExpectation,
        progress: &tokio::sync::watch::Sender<InstallProgress>,
        cancellation: &CancellationToken,
    ) -> AppResult<ExtensionReceipt> {
        progress.send_replace(InstallProgress::Verifying);
        let extracted = stage.directory.join("package");
        fs::create_dir(&extracted)
            .map_err(|e| AppError::infrastructure_with_source("创建插件解压目录失败", e))?;
        test_hooks::before_unpack::run(self.store.root(), &stage.archive());
        archive::unpack_verified(&stage.archive(), &extracted, cancellation, verified)?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件安装已取消"));
        }
        let official = match expected {
            Some((selection, _)) => selection.identity.source_url == DEFAULT_PLUGIN_CATALOG_URL,
            None => source == PluginSource::Official,
        };
        let policy = if official {
            ManifestPolicy::Official
        } else {
            ManifestPolicy::ThirdParty
        };
        let package = kerminal_plugin_protocol::validate_package(&extracted, policy)
            .map_err(|e| AppError::infrastructure_with_source("插件包校验失败", e))?;
        let id = PluginId::parse(&package.manifest.id)
            .map_err(|_| AppError::invalid("插件包身份无效"))?;
        if is_reserved_plugin_id(id.as_str()) {
            return Err(AppError::invalid("插件身份与内置单元冲突"));
        }
        let version = PluginVersion::parse(&package.manifest.version)
            .map_err(|_| AppError::invalid("插件包版本无效"))?;
        if let Some((selection, api)) = expected {
            if id != selection.id || version != selection.version || package.manifest.api != api {
                return Err(AppError::invalid("插件包与目录不匹配"));
            }
            package
                .validate_for_platform(selection.platform)
                .map_err(|_| AppError::invalid("插件包平台不匹配"))?;
        }
        let validator = ProtocolBootValidator {
            host_api: self.host_api.clone(),
            platform: self.platform,
        };
        validator
            .validate(&extracted, &id, &version, source)
            .map_err(|_| AppError::invalid("插件包与当前宿主不兼容"))?;

        let root = self.store.root();
        let expected_state = self.store.load().map_err(store_error)?;
        if expected_state.state.dev_links.contains_key(&id) {
            return Err(AppError::conflict(
                "插件当前存在开发链接，请先解除开发链接后再安装或更新",
            ));
        }
        if has_pending_operation(root, &id).map_err(layout_app_error)? {
            return Err(AppError::conflict("插件已有待处理操作"));
        }
        // If the activation directory contains versions that are already activated, and the package is still valid, then re-installation will be prevented. If the package is damaged, re-installation is allowed.
        let active_dir = layout::package_directory(root, &id);
        if layout::exists(&active_dir).map_err(layout_app_error)?
            && let Some(probed) = probe_manifest(&active_dir)
            && probed.version == version.to_string()
            && validator
                .validated_package(&active_dir, &id, &version, source)
                .is_ok()
        {
            return Err(AppError::conflict("插件版本已经安装"));
        }

        let mut next = expected_state.state.clone();
        next.enabled.entry(id.clone()).or_insert(true);

        layout::ensure_directory(
            root,
            &[layout::PLUGINS_DIRECTORY, layout::PENDING_DIRECTORY],
        )
        .map_err(layout_app_error)?;
        let pending_slot = layout::pending_package_directory(root, &id);
        #[cfg_attr(not(test), allow(unused_mut))]
        let mut move_result =
            layout::move_directory(&extracted, &pending_slot, &stage.operation_id);
        test_hooks::after_move::run(self.store.root(), &mut move_result);
        match move_result {
            Err(LayoutError::OutcomeUnknown { .. }) => {}
            result => result.map_err(layout_app_error)?,
        }
        if cancellation.is_cancelled() {
            let _ = layout::remove_tree_verified(&pending_slot);
            return Err(AppError::cancelled("插件安装已取消"));
        }
        progress.send_replace(InstallProgress::Publishing);
        if let Err(error) = self.store.compare_and_swap(&expected_state, next) {
            if !matches!(
                error,
                PluginStoreError::OutcomeUnknown { .. }
                    | PluginStoreError::RecoveryCleanupFailed {
                        state_committed: true,
                        ..
                    }
            ) {
                let _ = layout::remove_tree_verified(&pending_slot);
            }
            return Err(store_error(error));
        }
        Ok(ExtensionReceipt {
            restart_required: true,
            cleanup_warning: None,
        })
    }

    /// Confirmed that the plugin directory was placed manually: After the fingerprint calculation is completed and the protocol verification is successful, the enable flag will be set to `state.toml` in `state.toml`.
    ///
    /// @author kongweiguang
    fn confirm_drop_in_sync(
        &self,
        id: &PluginId,
        expected_fingerprint: &str,
    ) -> AppResult<ExtensionReceipt> {
        if is_reserved_plugin_id(id.as_str()) {
            return Err(AppError::invalid("插件身份与内置单元冲突"));
        }
        let root = self.store.root();
        let expected = self.store.load().map_err(store_error)?;
        if has_pending_operation(root, id).map_err(layout_app_error)? {
            return Err(AppError::conflict("插件已有待处理操作"));
        }
        if expected.state.enabled.get(id) == Some(&true) {
            return Err(AppError::conflict("插件已确认启用"));
        }
        let directory = layout::package_directory(root, id);
        if !layout::exists(&directory).map_err(layout_app_error)? {
            return Err(AppError::not_found("插件未发现"));
        }
        let requested = PluginFingerprint::parse(expected_fingerprint.to_owned())
            .map_err(|_| AppError::conflict("插件目录内容与检查结果不一致"))?;
        let actual = layout::fingerprint_tree(&directory)
            .map_err(|_| AppError::conflict("插件目录内容与检查结果不一致"))?;
        if actual != requested {
            return Err(AppError::conflict("插件目录内容与检查结果不一致"));
        }
        let probed = probe_manifest(&directory)
            .ok_or_else(|| AppError::conflict("插件目录内容与检查结果不一致"))?;
        let version = PluginVersion::parse(&probed.version)
            .map_err(|_| AppError::conflict("插件目录内容与检查结果不一致"))?;
        ProtocolBootValidator {
            host_api: self.host_api.clone(),
            platform: self.platform,
        }
        .validate(&directory, id, &version, PluginSource::DropIn)
        .map_err(|_| AppError::conflict("插件目录内容与检查结果不一致"))?;

        let mut next = expected.state.clone();
        next.enabled.insert(id.clone(), true);
        let directory_for_publish = directory;
        self.store
            .publish_and_compare(&expected, next, move || {
                match layout::fingerprint_tree(&directory_for_publish) {
                    Ok(current) if current == requested => Ok(()),
                    Ok(_) => Err(PluginStoreError::Conflict),
                    Err(LayoutError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                        Err(PluginStoreError::Conflict)
                    }
                    Err(error) => Err(PluginStoreError::Layout(error)),
                }
            })
            .map_err(store_error)?;
        Ok(ExtensionReceipt {
            restart_required: true,
            cleanup_warning: None,
        })
    }
}

/// The temporary directory is named after the UUID, and will be cleared after the installation process is completed. Any remnants from crashes are also cleared during the first step of the startup process.
struct Stage {
    directory: PathBuf,
    operation_id: String,
}

impl Stage {
    /// If the explicit cleanup fails, it is necessary to report this issue to the caller. The directories that were retained during the crash should be cleaned up during the first step of the next startup process.
    fn cleanup(&self) -> AppResult<()> {
        layout::remove_tree_verified(&self.directory).map_err(|error| match error {
            LayoutError::Io(error) => {
                AppError::outcome_unknown_with_source("插件暂存清理失败", error)
            }
            error => AppError::outcome_unknown_with_source("插件暂存清理失败", error),
        })
    }

    /// The host is fixed with a unique archive name, and plugin paths are not accepted.
    fn archive(&self) -> PathBuf {
        self.directory.join("pkg.kplugin")
    }
}

impl Drop for Stage {
    /// The temporary directory only contains newly created ordinary files. If the cleanup fails, it will be reclaimed during the first step of the next startup.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

/// Identify control files generated by desktop development processes that involve writing data to `plugins/`. This helps prevent misidentification of these files as corrupted plugin directories or drop-ins.
///
/// @author kongweiguang
fn is_dev_reload_control_file(name: &str) -> bool {
    matches!(name, "dev-reload.json" | "dev-reload-result.json")
}

/// Determine whether `.pending/<id>` or `.pending/<id>.remove` already exists, to prevent concurrent processing of the same plugin.
///
/// @author kongweiguang
fn has_pending_operation(root: &Path, id: &PluginId) -> Result<bool, LayoutError> {
    let pkg = layout::pending_package_directory(root, id);
    let remove = layout::pending_remove_marker(root, id);
    Ok(layout::exists(&pkg)? || layout::exists(&remove)?)
}

/// Parses the path to the executable directory within the installed directory. Preferring to use absolute and controlled paths like `dev_links` whenever possible.
///
/// @author kongweiguang
fn resolve_plugin_directory(
    root: &Path,
    state: &kerminal_domain::plugins::PluginStoreState,
    id: &PluginId,
) -> Option<(PathBuf, bool)> {
    if let Some(dev_path) = state.dev_links.get(id)
        && dev_path.is_absolute()
    {
        return Some((dev_path.clone(), true));
    }
    let dir = layout::package_directory(root, id);
    if layout::exists(&dir).unwrap_or(false) {
        Some((dir, false))
    } else {
        None
    }
}

/// Test injection points: The installation flow test allows for simulating failures or synchronization issues at controlled interleaving points.
///
/// Due to `xtask architecture`, the use of the `#[cfg(test)]` item in `src/` is prohibited.
/// Therefore, `cfg_attr(not(test), allow(dead_code))` is retained here. During execution, if it is
/// not in a testing build, the function will immediately return with a short circuit.
#[cfg_attr(not(test), allow(dead_code))]
mod test_hooks {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, PoisonError};

    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    type Registry<T> = Mutex<Vec<(PathBuf, T)>>;
    type BeforeUnpackAction = Arc<dyn Fn(&Path) + Send + Sync>;
    type AfterMoveAction = Arc<dyn Fn(&mut Result<(), super::LayoutError>) + Send + Sync>;
    static BEFORE_UNPACK: Registry<BeforeUnpackAction> = Mutex::new(Vec::new());
    static AFTER_MOVE: Registry<AfterMoveAction> = Mutex::new(Vec::new());

    mod registry {
        use super::{Path, Registry, lock};

        pub(in crate::plugins::installer) fn set<T>(
            registry: &Registry<T>,
            root: &Path,
            action: T,
        ) {
            let mut actions = lock(registry);
            actions.retain(|(existing, _)| existing != root);
            actions.push((root.to_path_buf(), action));
        }

        pub(in crate::plugins::installer) fn clear<T>(registry: &Registry<T>, root: &Path) {
            let mut actions = lock(registry);
            actions.retain(|(existing, _)| existing != root);
        }

        pub(in crate::plugins::installer) fn lookup<T: Clone>(
            registry: &Registry<T>,
            root: &Path,
        ) -> Option<T> {
            let actions = lock(registry);
            actions
                .iter()
                .find(|(registered, _)| registered == root)
                .map(|(_, action)| action.clone())
        }
    }

    pub(in crate::plugins::installer) mod before_unpack {
        use super::registry;
        use super::{Arc, BEFORE_UNPACK, Path};

        pub(in crate::plugins::installer) fn set(
            root: &Path,
            action: Box<dyn Fn(&Path) + Send + Sync>,
        ) {
            registry::set(&BEFORE_UNPACK, root, Arc::new(action));
        }

        pub(in crate::plugins::installer) fn run(root: &Path, archive_path: &Path) {
            if !cfg!(test) {
                return;
            }
            let action = (archive_path.starts_with(root))
                .then(|| registry::lookup(&BEFORE_UNPACK, root))
                .flatten();
            if let Some(action) = action {
                action(archive_path);
            }
        }

        pub(in crate::plugins::installer) fn clear(root: &Path) {
            registry::clear(&BEFORE_UNPACK, root);
        }
    }

    pub(in crate::plugins::installer) mod after_move {
        use super::registry;
        use super::{AFTER_MOVE, Arc, Path};
        use crate::plugins::layout::LayoutError;

        type AfterMoveHook = Box<dyn Fn(&mut Result<(), LayoutError>) + Send + Sync>;

        pub(in crate::plugins::installer) fn set(root: &Path, action: AfterMoveHook) {
            registry::set(&AFTER_MOVE, root, Arc::from(action));
        }

        pub(in crate::plugins::installer) fn run(
            root: &Path,
            result: &mut Result<(), LayoutError>,
        ) {
            if !cfg!(test) {
                return;
            }
            let action = registry::lookup(&AFTER_MOVE, root);
            if let Some(action) = action {
                action(result);
            }
        }

        pub(in crate::plugins::installer) fn clear(root: &Path) {
            registry::clear(&AFTER_MOVE, root);
        }
    }
}

/// The Windows temporary file path includes a standardized extension prefix, and the mount point must also be standardized.
fn path_on_mount(path: &Path, mount: &Path) -> bool {
    #[cfg(windows)]
    {
        fs::canonicalize(mount).is_ok_and(|mount| path.starts_with(mount))
    }
    #[cfg(not(windows))]
    {
        path.starts_with(mount)
    }
}

/// Both Windows junction points and symbolic links cannot be used to access the release path.
fn safe_metadata(metadata: &fs::Metadata) -> bool {
    layout::safe_metadata(metadata)
}

/// Copy the offline package and be under cancel control; the user’s source files will never be modified.
fn copy_local(source: &Path, target: &Path, cancellation: &CancellationToken) -> AppResult<()> {
    let metadata = fs::symlink_metadata(source)
        .map_err(|e| AppError::infrastructure_with_source("读取本地插件包失败", e))?;
    if !metadata.is_file()
        || !safe_metadata(&metadata)
        || metadata.len() == 0
        || metadata.len() > MAX_LOCAL_PACKAGE_BYTES
    {
        return Err(AppError::invalid("本地插件包无效"));
    }
    let mut input = File::open(source)
        .map_err(|e| AppError::infrastructure_with_source("读取本地插件包失败", e))?;
    let mut output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(target)
        .map_err(|e| AppError::infrastructure_with_source("创建插件暂存失败", e))?;
    let mut copied = 0u64;
    let mut buffer = [0u8; 65536];
    loop {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件安装已取消"));
        }
        let read = input
            .read(&mut buffer)
            .map_err(|e| AppError::infrastructure_with_source("读取本地插件包失败", e))?;
        if read == 0 {
            break;
        }
        copied += read as u64;
        if copied > metadata.len() {
            return Err(AppError::conflict("本地插件包已更改"));
        }
        output
            .write_all(&buffer[..read])
            .map_err(|e| AppError::infrastructure_with_source("写入插件暂存失败", e))?;
    }
    if copied != metadata.len() {
        return Err(AppError::conflict("本地插件包已更改"));
    }
    output
        .sync_all()
        .map_err(|e| AppError::infrastructure_with_source("同步插件暂存失败", e))
}

const MAX_LOCAL_PACKAGE_BYTES: u64 = 512 * 1024 * 1024;

/// The fixed buffer is used to calculate the file summary, returning the number of bytes read during the same sequential operation, along with the hexadecimal summary.
fn file_digest(path: &Path, cancellation: &CancellationToken) -> AppResult<(u64, String)> {
    let mut file = File::open(path)
        .map_err(|e| AppError::infrastructure_with_source("读取插件暂存失败", e))?;
    let mut hasher = Sha256::new();
    let mut count = 0u64;
    let mut buffer = [0u8; 65536];
    loop {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件安装已取消"));
        }
        let read = file
            .read(&mut buffer)
            .map_err(|e| AppError::infrastructure_with_source("读取插件暂存失败", e))?;
        if read == 0 {
            break;
        }
        count = count
            .checked_add(read as u64)
            .ok_or_else(|| AppError::invalid("插件包大小无效"))?;
        if count > MAX_LOCAL_PACKAGE_BYTES {
            return Err(AppError::invalid("本地插件包无效"));
        }
        hasher.update(&buffer[..read]);
    }
    Ok((count, crate::encode_lower_hex(&hasher.finalize())))
}

/// Conflicting and unknown commit categories are retained; all other underlying errors remain in the diagnostic chain.
fn store_error(error: PluginStoreError) -> AppError {
    match error {
        PluginStoreError::Conflict => AppError::conflict("插件状态已更改"),
        error @ (PluginStoreError::OutcomeUnknown { .. }
        | PluginStoreError::RecoveryRequired { .. }
        | PluginStoreError::RecoveryPreparationUnknown { .. }
        | PluginStoreError::RecoveryCleanupFailed { .. }
        | PluginStoreError::RecoveryResolutionUnknown { .. }) => {
            AppError::outcome_unknown_with_source("插件状态需读回恢复", error)
        }
        PluginStoreError::Layout(error) => {
            AppError::infrastructure_with_source("插件目录布局操作失败", error)
        }
        error => AppError::infrastructure_with_source("插件存储操作失败", error),
    }
}

/// The layout error is now classified as a common error with a recovery function at the installation entry, without exposing the local path.
fn layout_app_error(error: LayoutError) -> AppError {
    match error {
        LayoutError::OutcomeUnknown { .. } => {
            AppError::outcome_unknown_with_source("插件目录变更结果未知", error)
        }
        LayoutError::Conflict(message) => AppError::conflict(message),
        LayoutError::Unsafe(message) | LayoutError::Missing(message) => AppError::invalid(message),
        error => AppError::infrastructure_with_source("插件目录布局操作失败", error),
    }
}

/// The restricted list detection only involves displaying the identity fields. It does not parse any views, execute any plugins, or write any changes back to the state.
struct DropInManifestProbe {
    id: String,
    version: String,
    runtime_kind: String,
    name: BTreeMap<String, String>,
    permissions: Vec<String>,
}

/// When reading the list, first check the metadata, then open it with no-follow. Also, verify the type and size of the handle.
fn probe_drop_in_manifest(directory: &Path) -> Option<DropInManifestProbe> {
    let path = directory.join(kerminal_plugin_protocol::MANIFEST_FILE_NAME);
    let metadata = fs::symlink_metadata(&path).ok()?;
    if !metadata.is_file()
        || !safe_metadata(&metadata)
        || metadata.len() == 0
        || metadata.len() > kerminal_plugin_protocol::MAX_MANIFEST_BYTES as u64
    {
        return None;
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
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(&path).ok()?;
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
    let name = match value.get("name") {
        Some(value) => value
            .as_object()?
            .iter()
            .map(|(locale, text)| Some((locale.clone(), text.as_str()?.to_owned())))
            .collect::<Option<BTreeMap<_, _>>>()?,
        None => BTreeMap::new(),
    };
    let permissions = match value.get("permissions") {
        Some(value) => value
            .as_array()?
            .iter()
            .map(|permission| permission.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()?,
        None => Vec::new(),
    };
    Some(DropInManifestProbe {
        id: value.get("id")?.as_str()?.to_owned(),
        version: value.get("version")?.as_str()?.to_owned(),
        runtime_kind: value.get("runtime")?.get("kind")?.as_str()?.to_owned(),
        name,
        permissions,
    })
}

/// Only read-only observation of individual directories that are not enabled: Disk missing, damaged, or outdated situations will be reported accurately, without any attempt to update the status.
///
/// @author kongweiguang
fn inspect_drop_in_directory(
    directory: &Path,
    id: &PluginId,
    enabled: bool,
) -> Option<DropInInspection> {
    let fallback_version = PluginVersion::parse("0.0.0").ok()?;
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => {
            return Some(DropInInspection {
                id: id.clone(),
                version: fallback_version,
                name: BTreeMap::new(),
                permissions: Vec::new(),
                fingerprint: None,
                enabled,
                status: PluginInstallStatus::Corrupt,
            });
        }
    };
    if !metadata.is_dir() || !safe_metadata(&metadata) {
        return Some(DropInInspection {
            id: id.clone(),
            version: fallback_version,
            name: BTreeMap::new(),
            permissions: Vec::new(),
            fingerprint: None,
            enabled,
            status: PluginInstallStatus::Corrupt,
        });
    }
    let fingerprint = layout::fingerprint_tree(directory).ok();
    let probe = probe_drop_in_manifest(directory);
    let version = probe
        .as_ref()
        .and_then(|probe| PluginVersion::parse(&probe.version).ok())
        .unwrap_or(fallback_version);
    let status = match (&fingerprint, &probe) {
        (Some(_), Some(probe)) if probe.id == id.as_str() => {
            if probe.runtime_kind == "script" {
                PluginInstallStatus::Unsupported {
                    reason: PluginUnsupportedReason::ScriptRemoved,
                }
            } else {
                PluginInstallStatus::Ready
            }
        }
        _ => PluginInstallStatus::Corrupt,
    };
    let (name, mut permissions, native_process) = match (&status, probe) {
        (PluginInstallStatus::Ready | PluginInstallStatus::Unsupported { .. }, Some(probe)) => (
            probe.name,
            probe.permissions,
            matches!(probe.runtime_kind.as_str(), "sidecar" | "oneshot"),
        ),
        _ => (BTreeMap::new(), Vec::new(), false),
    };
    if native_process && !permissions.iter().any(|value| value == "full-access") {
        permissions.push("full-access".into());
    }
    Some(DropInInspection {
        id: id.clone(),
        version,
        name,
        permissions,
        fingerprint: fingerprint.map(|value| value.as_str().to_owned()),
        enabled,
        status,
    })
}

/// Check each installed plugin listed in the directory (including version information and package validation). This information is used for overall inspection purposes, as well as for removing invalid plugins.
///
/// @author kongweiguang
fn inspect_installed_entry(
    directory: &Path,
    id: &PluginId,
    validator: &ProtocolBootValidator,
) -> (Option<PluginVersion>, PluginInstallStatus) {
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (None, PluginInstallStatus::Missing);
        }
        Err(_) => return (None, PluginInstallStatus::Corrupt),
    };
    if !metadata.is_dir() || !safe_metadata(&metadata) {
        return (None, PluginInstallStatus::Corrupt);
    }
    let Some(probed) = probe_manifest(directory) else {
        return (None, PluginInstallStatus::Corrupt);
    };
    let version = PluginVersion::parse(&probed.version).ok();
    if probed.runtime_kind == "script" {
        return (
            version,
            PluginInstallStatus::Unsupported {
                reason: PluginUnsupportedReason::ScriptRemoved,
            },
        );
    }
    let Some(parsed_version) = version.clone() else {
        return (None, PluginInstallStatus::Corrupt);
    };
    if probed.id != id.as_str() {
        return (Some(parsed_version), PluginInstallStatus::Corrupt);
    }
    match validator.validated_package(directory, id, &parsed_version, PluginSource::Local) {
        Ok(_) => (Some(parsed_version), PluginInstallStatus::Ready),
        Err(BootPackageError::Unsupported) => (
            Some(parsed_version),
            PluginInstallStatus::Unsupported {
                reason: PluginUnsupportedReason::ScriptRemoved,
            },
        ),
        Err(BootPackageError::Missing) => (Some(parsed_version), PluginInstallStatus::Missing),
        Err(_) => (Some(parsed_version), PluginInstallStatus::Corrupt),
    }
}

/// The removal of missing records is only performed after confirming that the directory does not exist within the lock. Record deletion does not affect private data.
///
/// @author kongweiguang
fn remove_missing_record(
    store: &PluginStore,
    expected: &crate::plugins::store::PluginStoreSnapshot,
    id: &PluginId,
) -> AppResult<ExtensionReceipt> {
    if !expected.state.enabled.contains_key(id) && !expected.state.dev_links.contains_key(id) {
        return Err(AppError::conflict("插件记录不存在或不可移除"));
    }
    if has_pending_operation(store.root(), id).map_err(layout_app_error)? {
        return Err(AppError::conflict("插件已有待处理操作"));
    }
    let directory = layout::package_directory(store.root(), id);
    let dev_link = expected.state.dev_links.get(id).cloned();
    if layout::exists(&directory).map_err(layout_app_error)?
        || dev_link
            .as_ref()
            .is_some_and(|path| layout::exists(path).unwrap_or(true))
    {
        return Err(AppError::conflict("插件记录不是目录缺失状态"));
    }
    let mut next = expected.state.clone();
    next.enabled.remove(id);
    next.dev_links.remove(id);
    let directory_for_publish = directory;
    store
        .publish_and_compare(expected, next, move || {
            match layout::exists(&directory_for_publish) {
                Ok(false) => Ok(()),
                Ok(true) => Err(PluginStoreError::Conflict),
                Err(error) => Err(PluginStoreError::Layout(error)),
            }
        })
        .map_err(store_error)?;
    Ok(ExtensionReceipt {
        restart_required: false,
        cleanup_warning: None,
    })
}

/// In `plugins/.pending/<id>.remove`, the atomic write marks are set to unmount.
///
/// @author kongweiguang
fn write_remove_marker(root: &Path, id: &PluginId) -> AppResult<()> {
    let pending_dir = layout::ensure_directory(
        root,
        &[layout::PLUGINS_DIRECTORY, layout::PENDING_DIRECTORY],
    )
    .map_err(layout_app_error)?;
    let target = layout::pending_remove_marker(root, id);
    let mut temporary = tempfile::NamedTempFile::new_in(&pending_dir)
        .map_err(|e| AppError::infrastructure_with_source("创建卸载标记失败", e))?;
    temporary
        .write_all(id.as_str().as_bytes())
        .map_err(|e| AppError::infrastructure_with_source("写入卸载标记失败", e))?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|e| AppError::infrastructure_with_source("同步卸载标记失败", e))?;
    let temporary = temporary.into_temp_path();
    commit_staged_file(&temporary, &target, CommitMode::CreateNew).map_err(|error| match error {
        AtomicCommitError::NotCommitted(source) => {
            AppError::infrastructure_with_source("提交卸载标记失败", source)
        }
        AtomicCommitError::CommitUnknown(source) => {
            AppError::outcome_unknown_with_source("卸载标记结果未知", source)
        }
    })
}

#[async_trait]
impl PluginPackageStore for PackageInstaller {
    /// Every time the package is rechecked based on the current disk directory, this prevents the display of an expired icon due to updates or errors.
    ///
    /// @author kongweiguang
    async fn icon(
        &self,
        id: &PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<Option<ExtensionIcon>> {
        let installer = self.clone();
        let id = id.clone();
        tokio::task::spawn_blocking(move || {
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("插件图标读取已取消"));
            }
            if is_reserved_plugin_id(id.as_str()) {
                return Ok(None);
            }
            let snapshot = installer.store.load().map_err(store_error)?;
            let Some((directory, _)) =
                resolve_plugin_directory(installer.store.root(), &snapshot.state, &id)
            else {
                return Ok(None);
            };
            let Some(probed) = probe_manifest(&directory) else {
                return Ok(None);
            };
            let Ok(version) = PluginVersion::parse(&probed.version) else {
                return Ok(None);
            };
            let validator = ProtocolBootValidator {
                host_api: installer.host_api,
                platform: installer.platform,
            };
            let package =
                validator.validated_package(&directory, &id, &version, PluginSource::Local);
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("插件图标读取已取消"));
            }
            let Ok(package) = package else {
                return Ok(None);
            };
            let Some(path) = package.manifest.icon.as_deref().or_else(|| {
                package
                    .manifest
                    .contributes
                    .tools
                    .iter()
                    .find_map(|tool| tool.icon.as_deref())
            }) else {
                return Ok(None);
            };
            let icon = match classify_icon_reference(path) {
                Ok(IconReference::Builtin) => Some(ExtensionIcon::Builtin(path.to_owned())),
                Ok(IconReference::PackagePath) if path.to_ascii_lowercase().ends_with(".svg") => {
                    package.files.get(path).and_then(|file| {
                        super::boot::read_snapshot_file(
                            &directory,
                            path,
                            file.size,
                            super::boot::MAX_UI_RESOURCE_BYTES,
                        )
                        .ok()
                        .filter(|bytes| super::catalog::valid_catalog_svg(bytes))
                        .map(|bytes| ExtensionIcon::Svg(Arc::from(bytes)))
                    })
                }
                _ => None,
            };
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("插件图标读取已取消"));
            }
            Ok(icon)
        })
        .await
        .map_err(|error| AppError::infrastructure_with_source("读取插件图标任务失败", error))?
    }

    /// Applications read data from the shared repository, without creating a second version of the state file.
    async fn state(&self) -> AppResult<kerminal_domain::plugins::PluginStoreState> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            store
                .load()
                .map(|snapshot| snapshot.state)
                .map_err(store_error)
        })
        .await
        .map_err(|e| AppError::infrastructure_with_source("读取插件状态任务失败", e))?
    }

    /// The projection results in the current authoritative `state.toml`, the disk installation directory, `dev_links`, `.pending/`. These results combine with the data from all sources.
    ///
    /// The orphan data takes the `[plugins.<id>]` table keys of `plugins/data/<id>` and
    /// `settings.toml`, along with the three sources from the Vault plugin namespace. This
    /// combination is then subtracted by the current `installed` value and the IDs of the retained
    /// plugins. This ensures that any remnants left after unmounting pure settings or pure
    /// credentials can be detected and cleaned up.
    ///
    /// @author kongweiguang
    async fn overview(&self) -> AppResult<ExtensionsOverview> {
        let installer = self.clone();
        let mut overview = tokio::task::spawn_blocking(move || {
            let snapshot = installer.store.load().map_err(store_error)?;
            let root = installer.store.root();
            let validator = ProtocolBootValidator {
                host_api: installer.host_api.clone(),
                platform: installer.platform,
            };

            let mut disk_dirs = BTreeMap::new();
            let plugins_dir = layout::plugin_root(root);
            if let Ok(entries) = fs::read_dir(&plugins_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let Some(name) = name.to_str() else {
                        continue;
                    };
                    if is_reserved_plugin_entry(name) || is_dev_reload_control_file(name) {
                        continue;
                    }
                    let Ok(id) = PluginId::parse(name) else {
                        continue;
                    };
                    if is_reserved_plugin_id(id.as_str()) {
                        continue;
                    }
                    disk_dirs.insert(id, (entry.path(), false));
                }
            }
            for (id, path) in &snapshot.state.dev_links {
                if path.is_absolute() && !is_reserved_plugin_id(id.as_str()) {
                    disk_dirs.insert(id.clone(), (path.clone(), true));
                }
            }

            let mut installed = BTreeMap::new();
            for (id, (directory, dev_link)) in &disk_dirs {
                let (version, status) = inspect_installed_entry(directory, id, &validator);
                let enabled = snapshot.state.enabled.get(id).copied().unwrap_or(false);
                installed.insert(
                    id.clone(),
                    InstalledPluginView {
                        version,
                        enabled,
                        dev_link: *dev_link,
                        status,
                    },
                );
            }

            let mut pending = BTreeMap::new();
            let pending_dir = layout::pending_root(root);
            if let Ok(entries) = fs::read_dir(&pending_dir) {
                for entry in entries.flatten() {
                    let file_name = entry.file_name();
                    let Some(name) = file_name.to_str() else {
                        continue;
                    };
                    if let Some(stem) = name.strip_suffix(layout::REMOVE_SUFFIX) {
                        if let Ok(id) = PluginId::parse(stem)
                            && !is_reserved_plugin_id(id.as_str())
                        {
                            pending.insert(id, PendingPluginOperation::Remove);
                        }
                        continue;
                    }
                    if let Ok(id) = PluginId::parse(name)
                        && !is_reserved_plugin_id(id.as_str())
                    {
                        let version = probe_manifest(&entry.path())
                            .and_then(|probed| PluginVersion::parse(&probed.version).ok());
                        let op = if installed.contains_key(&id) {
                            PendingPluginOperation::Update { version }
                        } else {
                            PendingPluginOperation::Install { version }
                        };
                        pending.insert(id, op);
                    }
                }
            }

            // The error is only reported when `state.enabled` is recorded, but there is no directory on the disk, and `.pending/<id>` items are pending installation.
            for (id, enabled) in &snapshot.state.enabled {
                if !is_reserved_plugin_id(id.as_str())
                    && !installed.contains_key(id)
                    && !matches!(
                        pending.get(id),
                        Some(PendingPluginOperation::Install { .. })
                    )
                {
                    installed.insert(
                        id.clone(),
                        InstalledPluginView {
                            version: None,
                            enabled: *enabled,
                            dev_link: snapshot.state.dev_links.contains_key(id),
                            status: PluginInstallStatus::Missing,
                        },
                    );
                }
            }

            // Scanned the orphan data directories located in `plugins/data/<id>` that are not currently listed in the installed directories. These directories will be used to provide cleaning options on the extension page.
            let mut orphan_data = BTreeSet::new();
            let data_root = layout::plugin_root(root).join(layout::DATA_DIRECTORY);
            if let Ok(metadata) = fs::symlink_metadata(&data_root)
                && metadata.is_dir()
                && layout::safe_metadata(&metadata)
                && let Ok(entries) = fs::read_dir(&data_root)
            {
                for entry in entries.flatten() {
                    let file_name = entry.file_name();
                    let Some(name) = file_name.to_str() else {
                        continue;
                    };
                    let Ok(id) = PluginId::parse(name) else {
                        continue;
                    };
                    if is_reserved_plugin_id(id.as_str()) || installed.contains_key(&id) {
                        continue;
                    }
                    let path = entry.path();
                    let Ok(entry_meta) = fs::symlink_metadata(&path) else {
                        continue;
                    };
                    if entry_meta.is_dir() && layout::safe_metadata(&entry_meta) {
                        orphan_data.insert(id);
                    }
                }
            }

            Ok::<_, AppError>(ExtensionsOverview {
                state: snapshot.state,
                installed,
                pending,
                orphan_data,
            })
        })
        .await
        .map_err(|e| AppError::infrastructure_with_source("读取插件总览任务失败", e))??;

        // Merged `settings.toml` with the remaining plugins in the Vault, and removed any already
        // installed or reserved IDs. If the configuration/READ-ONLY scanning in the Vault fails, a
        // masking warning will be generated, but the loading of the extension overview will
        // continue unaffected.
        match self.settings.list_stored_plugin_ids().await {
            Ok(stored_ids) => {
                for id in stored_ids {
                    if !is_reserved_plugin_id(id.as_str()) && !overview.installed.contains_key(&id)
                    {
                        overview.orphan_data.insert(id);
                    }
                }
            }
            Err(error) => {
                tracing::warn!(
                    event = "PLUGIN_ORPHAN_SCAN_PARTIAL_FAILED",
                    code = error.public_code().as_str(),
                );
            }
        }

        Ok(overview)
    }

    /// Enumerated the manually installed plugins that are not yet enabled. The status of each directory is determined based on current disk information; no changes are made to the status database.
    ///
    /// @author kongweiguang
    async fn inspect_drop_ins(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<DropInInspection>> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let snapshot = store.load().map_err(store_error)?;
            let plugins_dir = layout::plugin_root(store.root());
            let entries = match fs::read_dir(&plugins_dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Vec::new());
                }
                Err(error) => {
                    return Err(AppError::infrastructure_with_source(
                        "读取插件目录失败",
                        error,
                    ));
                }
            };
            let mut inspections = Vec::new();
            for entry in entries {
                if cancellation.is_cancelled() {
                    return Err(AppError::cancelled("手动放入插件检查已取消"));
                }
                let entry = entry
                    .map_err(|e| AppError::infrastructure_with_source("读取插件目录失败", e))?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if is_reserved_plugin_entry(name) || is_dev_reload_control_file(name) {
                    continue;
                }
                let Ok(id) = PluginId::parse(name) else {
                    continue;
                };
                if is_reserved_plugin_id(id.as_str()) || snapshot.state.dev_links.contains_key(&id)
                {
                    continue;
                }
                if snapshot.state.enabled.contains_key(&id) {
                    continue;
                }
                if let Some(inspection) = inspect_drop_in_directory(&entry.path(), &id, false) {
                    inspections.push(inspection);
                }
            }
            inspections.sort_by(|left, right| left.id.cmp(&right.id));
            Ok(inspections)
        })
        .await
        .map_err(|e| AppError::infrastructure_with_source("手动放入插件检查任务失败", e))?
    }

    /// Confirm that only the write enablement switch is activated. All checks and CAS operations will be performed within the working thread, thereby avoiding interference with the interface thread.
    async fn confirm_drop_in(
        &self,
        id: PluginId,
        expected_fingerprint: String,
    ) -> AppResult<ExtensionReceipt> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.confirm_drop_in_sync(&id, &expected_fingerprint))
            .await
            .map_err(|e| AppError::outcome_unknown_with_source("插件确认任务异常，请读回状态", e))?
    }

    /// The installation process always re-evaluates the current directory and verifies the selected identities, to prevent any changes in the directory contents after confirmation.
    async fn install_catalog(
        &self,
        selection: CatalogSelection,
        progress: tokio::sync::watch::Sender<InstallProgress>,
        cancellation: CancellationToken,
    ) -> AppResult<ExtensionReceipt> {
        let (asset, api) = self.selected_asset(&selection).await?;
        let this = self.clone();
        let size = asset.size;
        let stage = tokio::task::spawn_blocking(move || this.stage(size))
            .await
            .map_err(|e| AppError::infrastructure_with_source("创建插件暂存任务失败", e))??;
        if let Err(error) =
            download::download(&asset, &stage.archive(), false, &progress, &cancellation).await
        {
            let _ = tokio::task::spawn_blocking(move || stage.cleanup()).await;
            return Err(error);
        }
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let verified = archive::ArchiveExpectation {
                size: asset.size,
                sha256: asset.sha256.clone(),
            };
            let result = this.prepare_and_commit(
                &stage,
                PluginSource::Official,
                Some((&selection, &api)),
                &verified,
                &progress,
                &cancellation,
            );
            match result {
                Ok(receipt) => Ok(ExtensionReceipt {
                    cleanup_warning: stage.cleanup().err(),
                    ..receipt
                }),
                Err(error) => {
                    let _ = stage.cleanup();
                    Err(error)
                }
            }
        })
        .await
        .map_err(|e| AppError::outcome_unknown_with_source("插件安装任务异常，请读回状态", e))?
    }

    /// Use the same unpacking and host verification methods as during the official installation. The digest will be bound to this actual content for subsequent confirmation.
    async fn inspect_file(
        &self,
        path: PathBuf,
        cancellation: CancellationToken,
    ) -> AppResult<LocalPackageInspection> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let metadata = fs::symlink_metadata(&path)
                .map_err(|e| AppError::infrastructure_with_source("读取本地插件包失败", e))?;
            if !metadata.is_file()
                || !safe_metadata(&metadata)
                || metadata.len() == 0
                || metadata.len() > MAX_LOCAL_PACKAGE_BYTES
            {
                return Err(AppError::invalid("本地插件包无效"));
            }
            let stage = this.stage(metadata.len())?;
            let result = (|| {
                copy_local(&path, &stage.archive(), &cancellation)?;
                let (observed_size, digest_hex) = file_digest(&stage.archive(), &cancellation)?;
                let extracted = stage.directory.join("package");
                fs::create_dir(&extracted)
                    .map_err(|e| AppError::infrastructure_with_source("创建插件解压目录失败", e))?;
                let verified = archive::ArchiveExpectation {
                    size: observed_size,
                    sha256: digest_hex.clone(),
                };
                test_hooks::before_unpack::run(this.store.root(), &stage.archive());
                archive::unpack_verified(&stage.archive(), &extracted, &cancellation, &verified)?;
                let package = kerminal_plugin_protocol::validate_package(
                    &extracted,
                    ManifestPolicy::ThirdParty,
                )
                .map_err(|e| AppError::infrastructure_with_source("插件包校验失败", e))?;
                let id = PluginId::parse(&package.manifest.id)
                    .map_err(|_| AppError::invalid("插件包身份无效"))?;
                if is_reserved_plugin_id(id.as_str()) {
                    return Err(AppError::invalid("插件身份与内置单元冲突"));
                }
                let version = PluginVersion::parse(&package.manifest.version)
                    .map_err(|_| AppError::invalid("插件包版本无效"))?;
                ProtocolBootValidator {
                    host_api: this.host_api.clone(),
                    platform: this.platform,
                }
                .validate(&extracted, &id, &version, PluginSource::Local)
                .map_err(|_| AppError::invalid("插件包与当前宿主不兼容"))?;
                let mut permissions = package.manifest.permissions.clone();
                if package.manifest.runtime.runs_native_process()
                    && !permissions.iter().any(|value| value == "full-access")
                {
                    permissions.push("full-access".into());
                }
                Ok(LocalPackageInspection {
                    id,
                    version,
                    name: package.manifest.name.clone(),
                    permissions,
                    size: observed_size,
                    sha256: digest_hex,
                })
            })();
            match result {
                Ok(inspection) => Ok(inspection),
                Err(error) => {
                    let _ = stage.cleanup();
                    Err(error)
                }
            }
        })
        .await
        .map_err(|e| AppError::infrastructure_with_source("插件预检任务失败", e))?
    }

    /// The local installation is independent of the directory source, but the same package compatibility verification with the host is still performed.
    async fn install_file(
        &self,
        path: PathBuf,
        inspected: LocalPackageInspection,
        progress: tokio::sync::watch::Sender<InstallProgress>,
        cancellation: CancellationToken,
    ) -> AppResult<ExtensionReceipt> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let metadata = fs::symlink_metadata(&path)
                .map_err(|e| AppError::infrastructure_with_source("读取本地插件包失败", e))?;
            let stage = this.stage(metadata.len())?;
            let result = (|| {
                copy_local(&path, &stage.archive(), &cancellation)?;
                let verified = archive::ArchiveExpectation {
                    size: inspected.size,
                    sha256: inspected.sha256.clone(),
                };
                this.prepare_and_commit(
                    &stage,
                    PluginSource::Local,
                    None,
                    &verified,
                    &progress,
                    &cancellation,
                )
            })();
            match result {
                Ok(receipt) => Ok(ExtensionReceipt {
                    cleanup_warning: stage.cleanup().err(),
                    ..receipt
                }),
                Err(error) => {
                    let _ = stage.cleanup();
                    Err(error)
                }
            }
        })
        .await
        .map_err(|e| AppError::outcome_unknown_with_source("插件安装任务异常，请读回状态", e))?
    }

    /// The start and stop operations are directly written to `state.toml` through CAS (the restart takes effect after writing). The unmount operation is queued by creating `.pending/<id>.remove` atomically.
    ///
    /// @author kongweiguang
    async fn change(&self, change: ExtensionChange) -> AppResult<ExtensionReceipt> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let expected = this.store.load().map_err(store_error)?;
            let id = match &change {
                ExtensionChange::Enable(id)
                | ExtensionChange::Disable(id)
                | ExtensionChange::Uninstall(id)
                | ExtensionChange::RemoveMissingRecord(id) => id,
            };
            if is_reserved_plugin_id(id.as_str()) {
                return Err(AppError::invalid("保留插件身份不可操作"));
            }
            if let ExtensionChange::RemoveMissingRecord(id) = change {
                return remove_missing_record(&this.store, &expected, &id);
            }

            let root = this.store.root();
            if has_pending_operation(root, id).map_err(layout_app_error)? {
                return Err(AppError::conflict("插件已有待处理操作"));
            }

            let resolved_dir = resolve_plugin_directory(root, &expected.state, id);
            match change {
                ExtensionChange::Enable(id) => {
                    let (directory, _) =
                        resolved_dir.ok_or_else(|| AppError::not_found("插件未安装"))?;
                    // Disk directories that are not registered under `state.enabled` and `dev_links` are considered unconfirmed “drop-in” directories. Such directories must be verified using fingerprint authentication before they can be used.
                    if !expected.state.enabled.contains_key(&id)
                        && !expected.state.dev_links.contains_key(&id)
                    {
                        return Err(AppError::conflict("手动放入的插件需先确认指纹后再启用"));
                    }
                    if expected.state.enabled.get(&id) == Some(&true) {
                        return Err(AppError::conflict("插件已处于目标状态"));
                    }
                    let probed = probe_manifest(&directory)
                        .ok_or_else(|| AppError::invalid("插件清单损坏"))?;
                    let version = PluginVersion::parse(&probed.version)
                        .map_err(|_| AppError::invalid("插件版本无效"))?;
                    ProtocolBootValidator {
                        host_api: this.host_api.clone(),
                        platform: this.platform,
                    }
                    .validate(&directory, &id, &version, PluginSource::Local)
                    .map_err(|_| AppError::invalid("插件包与当前宿主不兼容"))?;

                    let mut next = expected.state.clone();
                    next.enabled.insert(id, true);
                    this.store
                        .compare_and_swap(&expected, next)
                        .map_err(store_error)?;
                    Ok(ExtensionReceipt {
                        restart_required: true,
                        cleanup_warning: None,
                    })
                }
                ExtensionChange::Disable(id) => {
                    if resolved_dir.is_none() && !expected.state.enabled.contains_key(&id) {
                        return Err(AppError::not_found("插件未安装"));
                    }
                    if expected.state.enabled.get(&id) == Some(&false) {
                        return Err(AppError::conflict("插件已处于目标状态"));
                    }
                    let mut next = expected.state.clone();
                    next.enabled.insert(id, false);
                    this.store
                        .compare_and_swap(&expected, next)
                        .map_err(store_error)?;
                    Ok(ExtensionReceipt {
                        restart_required: true,
                        cleanup_warning: None,
                    })
                }
                ExtensionChange::Uninstall(id) => {
                    if resolved_dir.is_none() && !expected.state.enabled.contains_key(&id) {
                        return Err(AppError::not_found("插件未安装"));
                    }
                    write_remove_marker(root, &id)?;
                    Ok(ExtensionReceipt {
                        restart_required: true,
                        cleanup_warning: None,
                    })
                }
                ExtensionChange::RemoveMissingRecord(_) => unreachable!(),
            }
        })
        .await
        .map_err(|e| AppError::outcome_unknown_with_source("插件状态任务异常，请读回状态", e))?
    }

    /// Before deletion, it is necessary to prevent the disabled plugins from remaining in `enabled = true` state or having active processes. This helps to avoid locking of the Windows working directory handle or writing dirty data back there.
    ///
    /// @author kongweiguang
    async fn delete_data(&self, id: PluginId) -> AppResult<()> {
        if is_reserved_plugin_id(id.as_str()) {
            return Err(AppError::invalid("保留插件身份不可删除数据"));
        }
        let store = self.store.clone();
        let check_id = id.clone();
        let enabled = tokio::task::spawn_blocking(move || {
            let snapshot = store.load().map_err(store_error)?;
            Ok::<_, AppError>(snapshot.state.enabled.get(&check_id) == Some(&true))
        })
        .await
        .map_err(|error| AppError::infrastructure_with_source("读取插件状态任务失败", error))??;
        if enabled {
            return Err(AppError::conflict(
                "插件仍处于启用状态，请先停用并重启后再删除数据",
            ));
        }
        self.settings
            .delete_data(&id, CancellationToken::new())
            .await
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/plugin_install_flow.rs"]
mod tests;
