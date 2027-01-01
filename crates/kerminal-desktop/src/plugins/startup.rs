//! Freeze plugin versions after the single instance takes ownership; dev directories do not enter formal install state.
//! @author kongweiguang

#[cfg(any(test, feature = "right-rail-acceptance"))]
use std::path::Path;
use std::{collections::BTreeMap, sync::Arc};

use kerminal_application::{AppError, AppResult, external_contributions::PreparedPlugin};
use kerminal_domain::plugins::{PluginBootPhase, PluginId, PluginSource, PluginVersion};
use kerminal_infrastructure::{
    plugins::{
        boot::{BootPackageValidator, BootSnapshot, ProtocolBootValidator},
        store::PluginStore,
    },
    storage::StorageCoordinator,
};
use kerminal_plugin_protocol::Platform;

use super::arguments::PluginStartupOptions;

// The authoritative host API version lives on the application host side (`kerminal_application::plugins::HOST_API_VERSION`);
// re-exporting the legacy name `HOST_API` here keeps existing call sites in composition, dev_reload, and assembly
// unaware of the constant move; the three dimensions (host capability contract, SDK crate version, JSON-RPC PROTOCOL_VERSION)
// do not derive from each other; never upgrade the SDK or RPC version together with the host contract.
//
// @author kongweiguang
pub use kerminal_application::plugins::HOST_API_VERSION as HOST_API;

/// Retain both the authoritative startup record and in-memory resources so closing the window does not unexpectedly lose startup marker ownership.
pub struct StartupPlugins {
    pub store: PluginStore,
    pub snapshot: BootSnapshot<PreparedPlugin>,
    pub enabled: Vec<Arc<PreparedPlugin>>,
    /// Options actually effective this run: automatic safe mode turns on safe_mode and suppresses dev plugins.
    pub options: PluginStartupOptions,
    /// Whether this run bypasses the plugin write transaction and loads only built-in capabilities; set for protected layouts or explicit built-in entries.
    pub builtin_only: bool,
    /// Options explicitly requested by the user; managed restart restores them, never baking automatic recovery into arguments.
    requested_options: PluginStartupOptions,
}

impl StartupPlugins {
    /// Managed restart replays only the user's explicit safe-mode request: automatic safe mode is this run's recovery state, and writing
    /// `--safe-mode` would make one accidental entry persist across restarts. Dev plugin targets stay omitted during recovery,
    /// so a restart from automatic safe mode does not bring back the original dev plugin arguments; they must be specified explicitly next time.
    ///
    /// @author kongweiguang
    pub fn restart_options(&self) -> PluginStartupOptions {
        let mut options = self.options.clone();
        options.safe_mode = self.requested_options.safe_mode;
        options
    }

    /// Declarations freeze before config scanning; the current phase's host codec is assembled from the same startup catalog and cannot be swapped dynamically.
    pub fn catalogs(&self, locale: &str) -> AppResult<crate::plugin_catalogs::PluginCatalogs> {
        // Built-in mode neither reads nor writes `.boot.toml` or any external plugin state.
        if self.builtin_only {
            return crate::plugin_catalogs::builtin_catalogs();
        }
        // Dev plugins override installed versions with the same identity; disabled packages only provide declarations for static scanning.
        let mut plugins = self
            .snapshot
            .plugins
            .iter()
            .map(|plugin| (plugin.id.clone(), Arc::new(plugin.manifest.clone())))
            .collect::<BTreeMap<_, _>>();
        plugins.extend(
            self.enabled
                .iter()
                .map(|plugin| (plugin.id.clone(), plugin.clone())),
        );
        let (registry, hosts) = crate::plugin_catalogs::catalogs_for_plugins(
            &plugins.into_values().collect::<Vec<_>>(),
            &self.enabled,
            locale,
        )?;
        self.store
            .mark_boot_phase(&self.snapshot.boot_id, PluginBootPhase::RegistryFrozen)
            .map_err(|source| {
                AppError::infrastructure_with_source("保存插件冻结标记失败", source)
            })?;
        Ok((registry, hosts))
    }

    /// The primary instance identity must be acquired before calling; the effective safe mode also freezes dev entry to prevent crash recovery from loading the same dev plugin again.
    /// Keep state files on failure; never fall back to an empty directory and keep writing.
    /// This entry lets tests, acceptance, and offline tools create their own coordinator; formal startup uses `load_with_storage`.
    #[cfg(any(test, feature = "right-rail-acceptance"))]
    pub fn load(root: &Path, options: PluginStartupOptions) -> AppResult<Self> {
        Self::load_with_storage(StorageCoordinator::new(root), options)
    }

    /// Formal startup has the composition root create the sole storage coordinator first and pass it in so plugin startup transactions share one in-process root lock with config, vault,
    /// and SQLite; otherwise separate coordinators in the same process can only coordinate through cross-process
    /// lock retries with wait limits, and background writes like first-frame commits may be misreported as lock unavailable, leaving stale frozen markers.
    ///
    /// @author kongweiguang
    pub fn load_with_storage(
        storage: StorageCoordinator,
        mut options: PluginStartupOptions,
    ) -> AppResult<Self> {
        let requested_options = options.clone();
        let store = PluginStore::new(storage)
            .map_err(|source| AppError::infrastructure_with_source("初始化插件存储失败", source))?;
        // Future schemas, forked recovery records, or unsafe directories must degrade to built-in mode before any write transaction.
        let layout = kerminal_infrastructure::data_migration::plugins::inspect(store.root())
            .map_err(|source| AppError::infrastructure_with_source("检查插件布局失败", source))?;
        if layout.requires_builtin_only() {
            return Ok(Self::builtin_only_from_store(store, options));
        }
        let validator = ProtocolBootValidator {
            host_api: HOST_API.into(),
            platform: current_platform()?,
        };
        let snapshot = store
            .begin_startup(&validator, options.safe_mode)
            .map_err(|source| AppError::infrastructure_with_source("插件启动事务失败", source))?;
        if snapshot.safe_mode {
            options.safe_mode = true;
            options.dev_plugin = None;
        }
        let mut enabled = snapshot
            .enabled_plugins()
            .map(|plugin| (plugin.id.clone(), Arc::new(plugin.manifest.clone())))
            .collect::<BTreeMap<_, _>>();
        if let Some(directory) = &options.dev_plugin {
            let bytes =
                std::fs::read(directory.join("kerminal-plugin.json")).map_err(|source| {
                    AppError::infrastructure_with_source("读取开发插件清单失败", source)
                })?;
            // Dev directories are explicitly chosen by the user and may debug the official namespace; they gain no marketplace source and write no state.
            let manifest = kerminal_plugin_protocol::parse_manifest(
                &bytes,
                kerminal_plugin_protocol::ManifestPolicy::Official,
            )
            .map_err(|source| AppError::infrastructure_with_source("开发插件清单无效", source))?;
            let id = PluginId::parse(manifest.id).map_err(|source| {
                AppError::infrastructure_with_source("开发插件身份无效", source)
            })?;
            let version = PluginVersion::parse(&manifest.version).map_err(|source| {
                AppError::infrastructure_with_source("开发插件版本无效", source)
            })?;
            let prepared = validator
                .validate(directory, &id, &version, PluginSource::Official)
                .map_err(|_| AppError::invalid("开发插件包、平台或 API 不兼容"))?;
            enabled.insert(id, Arc::new(prepared));
        }
        Ok(Self {
            store,
            snapshot,
            enabled: enabled.into_values().collect(),
            options,
            builtin_only: false,
            requested_options,
        })
    }

    /// Built-in mode entry sharing the sole storage coordinator with formal startup; construction only validates paths and does not touch disk.
    ///
    /// @author kongweiguang
    pub fn start_builtin_only_with_storage(
        storage: StorageCoordinator,
        options: PluginStartupOptions,
    ) -> AppResult<Self> {
        let store = PluginStore::new(storage)
            .map_err(|source| AppError::infrastructure_with_source("初始化插件存储失败", source))?;
        Ok(Self::builtin_only_from_store(store, options))
    }

    /// Built-in mode uniformly clears external plugins and dev directory targets and calls no storage lock or startup transaction.
    ///
    /// @author kongweiguang
    fn builtin_only_from_store(store: PluginStore, mut options: PluginStartupOptions) -> Self {
        let requested_options = options.clone();
        let snapshot = store.builtin_only_snapshot::<PreparedPlugin>(options.safe_mode);
        options.dev_plugin = None;
        Self {
            store,
            snapshot,
            enabled: Vec::new(),
            options,
            builtin_only: true,
            requested_options,
        }
    }
}

/// Platform identity and package protocol share one enum; unknown build targets are explicitly rejected instead of choosing a similar platform asset.
pub fn current_platform() -> AppResult<Platform> {
    Platform::current().ok_or_else(|| AppError::unsupported("当前平台不支持独立插件"))
}

#[cfg(test)]
#[path = "../../tests/support/plugin_startup_unit.rs"]
mod tests;
