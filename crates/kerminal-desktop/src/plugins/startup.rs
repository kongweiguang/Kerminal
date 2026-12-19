//! 单实例取得所有权后冻结插件版本；开发目录不进入正式安装状态。
//! @author kongweiguang

use std::{collections::BTreeMap, path::Path, sync::Arc};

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

// 宿主 API 版本权威值在 application 宿主侧（`kerminal_application::plugins::HOST_API_VERSION`），
// 这里重导出旧名 `HOST_API` 是为了保持 composition、dev_reload 与 assembly 等既有调用点
// 不感知常量迁移；三个维度（宿主能力契约、SDK crate 版本、JSON-RPC PROTOCOL_VERSION）
// 互不推导，禁止把 SDK 或 RPC 版本当宿主契约一起升级。
//
// @author kongweiguang
pub use kerminal_application::plugins::HOST_API_VERSION as HOST_API;

/// 同时保留权威启动记录和内存资源，关闭窗口不会意外丢失启动标记所有权。
pub struct StartupPlugins {
    pub store: PluginStore,
    pub snapshot: BootSnapshot<PreparedPlugin>,
    pub enabled: Vec<Arc<PreparedPlugin>>,
    /// 本次实际生效的选项：自动安全模式会打开 safe_mode 并抑制开发插件。
    pub options: PluginStartupOptions,
    /// 本次是否绕过插件写事务，仅加载内置能力；受保护布局或显式内置入口都会置位。
    pub builtin_only: bool,
    /// 用户显式请求的选项；受管重启据此恢复原意，不能把自动恢复固化成参数。
    requested_options: PluginStartupOptions,
}

impl StartupPlugins {
    /// 受管重启只重放用户显式请求的安全模式：自动安全模式是本次恢复状态，写成
    /// `--safe-mode` 会让一次误入跨重启永久保留。恢复期间开发插件目标继续省略，
    /// 因此从自动安全模式发起的重启不会带回原开发插件参数，需下次显式指定。
    ///
    /// @author kongweiguang
    pub fn restart_options(&self) -> PluginStartupOptions {
        let mut options = self.options.clone();
        options.safe_mode = self.requested_options.safe_mode;
        options
    }

    /// 声明先于配置扫描冻结；当前阶段的主机 codec 由同一启动目录装配，不能动态替换。
    pub fn catalogs(&self, locale: &str) -> AppResult<crate::plugin_catalogs::PluginCatalogs> {
        // 内置模式不读取、也不写 `.boot.toml` 或任何外部插件状态。
        if self.builtin_only {
            return crate::plugin_catalogs::builtin_catalogs();
        }
        // 开发插件覆盖相同身份的已安装版本；禁用包只为静态扫描提供声明。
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

    /// 调用前必须取得主实例身份；实际安全模式也冻结开发入口，防止崩溃恢复又加载同一开发插件。
    /// 失败保留状态文件，不能退回空目录继续写入。
    /// 该入口为测试、验收和离线工具自行创建协调器；正式启动使用 `load_with_storage`。
    #[cfg(any(test, feature = "right-rail-acceptance"))]
    pub fn load(root: &Path, options: PluginStartupOptions) -> AppResult<Self> {
        Self::load_with_storage(StorageCoordinator::new(root), options)
    }

    /// 正式启动由组合根先创建唯一存储协调器再传入，使插件启动事务与配置、vault、
    /// SQLite 共用同一把进程内根锁；否则同进程各协调器只能靠有等待上限的跨进程
    /// 锁重试衔接，首帧提交等后台写入可能被误报为锁不可用而留下过期的冻结标记。
    ///
    /// @author kongweiguang
    pub fn load_with_storage(
        storage: StorageCoordinator,
        mut options: PluginStartupOptions,
    ) -> AppResult<Self> {
        let requested_options = options.clone();
        let store = PluginStore::new(storage)
            .map_err(|source| AppError::infrastructure_with_source("初始化插件存储失败", source))?;
        // 未来 schema、分叉恢复记录或不安全目录必须在任何写事务前降级为内置模式。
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
            // 开发目录由用户显式选择，允许调试官方命名空间；它不会获得市场来源或写入 state。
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

    /// 明确进入真正内置模式：完全绕过 `PluginStore::begin_startup()`，不写
    /// `.staging/`、`.trash/`、`.pending/`、`state.toml` 或 `.boot.toml`，
    /// 只保留内置插件与 codec，供保护/未来插件布局下的桌面继续工作。
    ///
    /// @author kongweiguang
    pub fn start_builtin_only(root: &Path, options: PluginStartupOptions) -> AppResult<Self> {
        Self::start_builtin_only_with_storage(StorageCoordinator::new(root), options)
    }

    /// 与正式启动共享唯一存储协调器的内置模式入口；构造只校验路径，不触碰磁盘。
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

    /// 与 `start_builtin_only` 等价的兼容命名，方便调用方按 load 语义选择入口。
    ///
    /// @author kongweiguang
    #[allow(dead_code)]
    pub fn load_builtin_only(root: &Path, options: PluginStartupOptions) -> AppResult<Self> {
        Self::start_builtin_only(root, options)
    }

    /// 与 `start_builtin_only_with_storage` 等价的兼容命名。
    ///
    /// @author kongweiguang
    #[allow(dead_code)]
    pub fn load_builtin_only_with_storage(
        storage: StorageCoordinator,
        options: PluginStartupOptions,
    ) -> AppResult<Self> {
        Self::start_builtin_only_with_storage(storage, options)
    }

    /// 返回本次启动是否为真正内置模式，便于组合根记录降级事实。
    ///
    /// @author kongweiguang
    #[allow(dead_code)]
    pub fn is_builtin_only(&self) -> bool {
        self.builtin_only
    }

    /// 内置模式统一清空外部插件与开发目录目标，且不调用任何存储锁或启动事务。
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

/// 平台身份与包协议共用枚举，未知构建目标明确拒绝而不选择相近平台资产。
pub fn current_platform() -> AppResult<Platform> {
    Platform::current().ok_or_else(|| AppError::unsupported("当前平台不支持独立插件"))
}

#[cfg(test)]
#[path = "../../tests/support/plugin_startup_unit.rs"]
mod tests;
