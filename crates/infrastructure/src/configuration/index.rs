//! 写穿式内存配置索引：由 `ConfigurationStore` 写入路径与 `ConfigurationChangeWatcher` 协同失效。
//!
//! 设计约束：
//! - 使用 `arc_swap::ArcSwapOption` 实现无锁只读快照访问，绝不跨越 `.await` 或磁盘 I/O 持锁；
//! - 索引只缓存已通过完整校验的成功快照，任何损坏/事务未完成状态绝不作为成功缓存；
//! - 写入 CAS 校验永远以磁盘原始字节为准，内存索引只服务于只读目录/列表/设置查询。
//!
//! @author kongweiguang

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use arc_swap::ArcSwapOption;

use kerminal_application::connections::host_types::PluginHost;
use kerminal_application::connections::management::{
    HostCatalog, HostGroupSnapshot, ManagedHost, ManagedLocalHost,
};
use kerminal_application::preferences::{VersionedProfile, VersionedSettings};

/// 单次扫盘构建的完整主机目录投影，三类列表共用一次文件读取与一次 TOML 解析。
#[derive(Clone)]
pub(crate) struct CachedHostCatalog {
    pub(crate) catalog: HostCatalog,
    pub(crate) hosts: Vec<ManagedHost>,
    pub(crate) local_hosts: Vec<ManagedLocalHost>,
    pub(crate) plugin_hosts: Vec<PluginHost>,
    /// 非 watcher 模式下记录 `hosts/` 目录 mtime，用于廉价检测外部新建/删除/重命名。
    pub(crate) directory_modified: Option<SystemTime>,
    /// 缓存构建时是否观察到 `.storage-transactions` 不存在（无活跃 watcher 时仍会快速复核）。
    pub(crate) cached_with_watcher: bool,
}

impl CachedHostCatalog {
    /// 从单轮解码的 `HostCatalog` 构造共享快照，供四个批量读取入口零解析返回。
    pub(crate) fn from_catalog(
        catalog: HostCatalog,
        directory_modified: Option<SystemTime>,
        cached_with_watcher: bool,
    ) -> Self {
        let hosts = catalog.hosts.clone();
        let local_hosts = catalog.local_hosts.clone();
        let plugin_hosts = catalog.plugin_hosts.clone();
        Self {
            catalog,
            hosts,
            local_hosts,
            plugin_hosts,
            directory_modified,
            cached_with_watcher,
        }
    }
}

/// 文件或目录的轻量元数据戳；无活跃 watcher 时用于检测绕过仓储的外部变更。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EntryStamp {
    pub(crate) len: u64,
    pub(crate) modified: Option<SystemTime>,
}

impl EntryStamp {
    /// 读取指定路径的 `symlink_metadata` 戳；不存在时返回 `None`。
    pub(crate) fn read(path: &std::path::Path) -> Option<Self> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

/// 带有可选无-watcher 元数据戳的缓存值。
#[derive(Clone, Debug)]
pub(crate) struct StampedEntry<T> {
    pub(crate) value: Arc<T>,
    pub(crate) stamp: Option<EntryStamp>,
    pub(crate) cached_with_watcher: bool,
}

/// 绑定在 `ConfigurationStoreInner` 上的无锁写穿内存索引。
///
/// 采用 `arc_swap::ArcSwapOption` 存储各配置槽位的不可变 `Arc` 快照，只读热路径
/// 零锁、零写争用（仅一次原子指针加载 + 引用计数递增）。
/// 活性 watcher 计数（`active_watchers`）为 0 时，读取热路径仍会做一次轻量
/// `.storage-transactions` 存在性检查与元数据戳核对，以兼顾独立仓储/测试中的直接文件变更；
/// watcher 运行期间直接信任事件驱动的增量失效，把 500–5,000 台主机目录查询压入微秒级。
///
/// @author kongweiguang
pub(crate) struct ConfigurationIndex {
    hosts: ArcSwapOption<CachedHostCatalog>,
    groups: ArcSwapOption<StampedEntry<HostGroupSnapshot>>,
    profiles: ArcSwapOption<StampedEntry<Vec<VersionedProfile>>>,
    settings: ArcSwapOption<StampedEntry<VersionedSettings>>,
    active_watchers: AtomicUsize,
}

impl ConfigurationIndex {
    /// 构造空索引；所有槽位按需懒加载，不增加启动期阻塞 I/O。
    pub(crate) fn new() -> Self {
        Self {
            hosts: ArcSwapOption::empty(),
            groups: ArcSwapOption::empty(),
            profiles: ArcSwapOption::empty(),
            settings: ArcSwapOption::empty(),
            active_watchers: AtomicUsize::new(0),
        }
    }

    /// 登记一个活跃 `ConfigurationChangeWatcher`，返回 RAII 守卫在关闭时自动注销。
    pub(crate) fn register_watcher(self: &Arc<Self>) -> WatcherRegistration {
        self.active_watchers.fetch_add(1, Ordering::Release);
        WatcherRegistration {
            index: Arc::clone(self),
        }
    }

    /// 当前是否有至少一个 `ConfigurationChangeWatcher` 正在监听配置目录。
    pub(crate) fn has_active_watcher(&self) -> bool {
        self.active_watchers.load(Ordering::Acquire) > 0
    }

    /// 读取当前缓存的主机目录快照；无锁 `ArcSwapOption::load_full`，不触碰磁盘。
    pub(crate) fn get_hosts(&self) -> Option<Arc<CachedHostCatalog>> {
        self.hosts.load_full()
    }

    /// 原子替换经完整校验的主机目录快照。
    pub(crate) fn set_hosts(&self, catalog: Arc<CachedHostCatalog>) {
        self.hosts.store(Some(catalog));
    }

    /// 读取当前缓存的主机分组快照（含构建时的元数据戳与 watcher 状态）。
    pub(crate) fn get_groups(&self) -> Option<Arc<StampedEntry<HostGroupSnapshot>>> {
        self.groups.load_full()
    }

    /// 写穿更新主机分组快照。
    pub(crate) fn set_groups(
        &self,
        groups: Arc<HostGroupSnapshot>,
        stamp: Option<EntryStamp>,
        cached_with_watcher: bool,
    ) {
        self.groups.store(Some(Arc::new(StampedEntry {
            value: groups,
            stamp,
            cached_with_watcher,
        })));
    }

    /// 读取当前缓存的版本化 profile 列表。
    pub(crate) fn get_profiles(&self) -> Option<Arc<StampedEntry<Vec<VersionedProfile>>>> {
        self.profiles.load_full()
    }

    /// 写入经完整校验的版本化 profile 列表。
    pub(crate) fn set_profiles(
        &self,
        profiles: Arc<Vec<VersionedProfile>>,
        stamp: Option<EntryStamp>,
        cached_with_watcher: bool,
    ) {
        self.profiles.store(Some(Arc::new(StampedEntry {
            value: profiles,
            stamp,
            cached_with_watcher,
        })));
    }

    /// 读取当前缓存的版本化设置快照。
    pub(crate) fn get_settings(&self) -> Option<Arc<StampedEntry<VersionedSettings>>> {
        self.settings.load_full()
    }

    /// 写穿更新已验证的版本化设置快照。
    pub(crate) fn set_settings(
        &self,
        settings: Arc<VersionedSettings>,
        stamp: Option<EntryStamp>,
        cached_with_watcher: bool,
    ) {
        self.settings.store(Some(Arc::new(StampedEntry {
            value: settings,
            stamp,
            cached_with_watcher,
        })));
    }

    /// 按变更相对路径精准失效受影响槽位；出现事务日志、目录级事件或 `full_rescan` 时清空全部。
    pub(crate) fn invalidate_paths(&self, relative_paths: &[String], full_rescan: bool) {
        if full_rescan {
            self.invalidate_all();
            return;
        }
        for path in relative_paths {
            let normalized = path.replace('\\', "/");
            if normalized == "settings.toml" {
                self.settings.store(None);
            } else if normalized == "hosts/groups.toml" {
                self.groups.store(None);
            } else if normalized == "hosts" || normalized.starts_with("hosts/") {
                self.hosts.store(None);
            } else if normalized == "profiles" || normalized.starts_with("profiles/") {
                self.profiles.store(None);
            } else if normalized.starts_with(".storage-transactions") {
                self.invalidate_all();
                return;
            }
        }
    }

    /// 精确失效主机缓存（供主机写/删/分组迁移写穿路径调用）。
    pub(crate) fn invalidate_hosts(&self) {
        self.hosts.store(None);
    }

    /// 精确失效分组缓存。
    pub(crate) fn invalidate_groups(&self) {
        self.groups.store(None);
    }

    /// 精确失效 profile 列表缓存。
    pub(crate) fn invalidate_profiles(&self) {
        self.profiles.store(None);
    }

    /// 精确失效设置缓存。
    pub(crate) fn invalidate_settings(&self) {
        self.settings.store(None);
    }

    /// 清空所有缓存槽位；进入只读恢复或外部重扫时调用。
    pub(crate) fn invalidate_all(&self) {
        self.hosts.store(None);
        self.groups.store(None);
        self.profiles.store(None);
        self.settings.store(None);
    }
}

/// 绑定 `ConfigurationChangeWatcher` 生命周期的注册句柄；drop 时自动扣减活跃计数。
pub(crate) struct WatcherRegistration {
    index: Arc<ConfigurationIndex>,
}

impl Drop for WatcherRegistration {
    /// 监听器停止或启动失败回滚时自动撤销活跃标记，后续查询立即恢复轻量磁盘复核。
    fn drop(&mut self) {
        self.index.active_watchers.fetch_sub(1, Ordering::Release);
    }
}
