//! Write-through in-memory config index: invalidated cooperatively by `ConfigurationStore` write paths and `ConfigurationChangeWatcher`.
//!
//! Design constraints:
//! - Use `arc_swap::ArcSwapOption` for lock-free read-only snapshot access; never hold a lock across `.await` or disk I/O;
//! - Only fully validated successful snapshots are cached; corrupt or unfinished-transaction states are never cached as success;
//! - CAS write validation always relies on raw on-disk bytes; the memory index only serves read-only directory/list/settings queries.
//!
//! @author kongweiguang

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use arc_swap::ArcSwapOption;

pub use kerminal_application::connections::management::HostCatalogSnapshot;
use kerminal_application::connections::management::HostGroupSnapshot;
use kerminal_application::preferences::{VersionedProfile, VersionedSettings};

/// Internal cache entry holding the `application`-authoritative, zero-clone, pre-sorted `Arc<HostCatalogSnapshot>` and consistent metadata stamps.
#[derive(Clone)]
pub(crate) struct CachedHostCatalog {
    pub(crate) snapshot: Arc<HostCatalogSnapshot>,
    /// In non-watcher mode, record `hosts/` directory mtime for cheap detection of external create/delete/rename.
    pub(crate) directory_modified: Option<SystemTime>,
    /// Whether an active watcher was observed when the cache entry was built (a quick re-check still runs without one).
    pub(crate) cached_with_watcher: bool,
}

impl CachedHostCatalog {
    /// Build a shared snapshot entry from one decode pass over the three host vectors, keeping only one pre-sorted slice in memory.
    pub(crate) fn from_snapshot(
        snapshot: HostCatalogSnapshot,
        directory_modified: Option<SystemTime>,
        cached_with_watcher: bool,
    ) -> Self {
        Self {
            snapshot: Arc::new(snapshot),
            directory_modified,
            cached_with_watcher,
        }
    }
}

/// Lightweight metadata stamp of a file or directory, used to detect external changes bypassing the repository when no watcher is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EntryStamp {
    pub(crate) len: u64,
    pub(crate) modified: Option<SystemTime>,
}

impl EntryStamp {
    /// Read the `symlink_metadata` stamp of the given path; return `None` if absent.
    pub(crate) fn read(path: &std::path::Path) -> Option<Self> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

/// Cached value with an optional no-watcher metadata stamp.
#[derive(Clone, Debug)]
pub(crate) struct StampedEntry<T> {
    pub(crate) value: Arc<T>,
    pub(crate) stamp: Option<EntryStamp>,
    pub(crate) cached_with_watcher: bool,
}

/// Lock-free write-through in-memory index bound to `ConfigurationStoreInner`.
///
/// Uses `arc_swap::ArcSwapOption` to store immutable `Arc` snapshots for each config slot, so read hot paths have
/// zero locks and zero write contention (just one atomic pointer load plus refcount increment).
/// When the active-watcher count (`active_watchers`) is 0, the read hot path still performs a lightweight
/// `.storage-transactions` existence check and metadata-stamp verification, covering direct file changes in standalone repositories/tests;
/// while a watcher runs, event-driven incremental invalidation is trusted directly, pushing 500–5,000 host directory queries into microseconds.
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
    /// Construct an empty index; all slots load lazily on demand, adding no startup blocking I/O.
    pub(crate) fn new() -> Self {
        Self {
            hosts: ArcSwapOption::empty(),
            groups: ArcSwapOption::empty(),
            profiles: ArcSwapOption::empty(),
            settings: ArcSwapOption::empty(),
            active_watchers: AtomicUsize::new(0),
        }
    }

    /// Register an active `ConfigurationChangeWatcher`, returning an RAII guard that automatically unregisters on drop.
    pub(crate) fn register_watcher(self: &Arc<Self>) -> WatcherRegistration {
        self.active_watchers.fetch_add(1, Ordering::Release);
        WatcherRegistration {
            index: Arc::clone(self),
        }
    }

    /// Whether at least one `ConfigurationChangeWatcher` is currently listening to the config directory.
    pub(crate) fn has_active_watcher(&self) -> bool {
        self.active_watchers.load(Ordering::Acquire) > 0
    }

    /// Read the current cached host catalog snapshot via lock-free `ArcSwapOption::load_full`, without touching disk.
    pub(crate) fn get_hosts(&self) -> Option<Arc<CachedHostCatalog>> {
        self.hosts.load_full()
    }

    /// Atomically replace the fully validated host catalog snapshot.
    pub(crate) fn set_hosts(&self, catalog: Arc<CachedHostCatalog>) {
        self.hosts.store(Some(catalog));
    }

    /// Read the current cached host-group snapshot (including build-time metadata stamps and watcher state).
    pub(crate) fn get_groups(&self) -> Option<Arc<StampedEntry<HostGroupSnapshot>>> {
        self.groups.load_full()
    }

    /// Write-through update of the host-group snapshot.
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

    /// Read the current cached versioned profile list.
    pub(crate) fn get_profiles(&self) -> Option<Arc<StampedEntry<Vec<VersionedProfile>>>> {
        self.profiles.load_full()
    }

    /// Write the fully validated versioned profile list.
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

    /// Read the current cached versioned settings snapshot.
    pub(crate) fn get_settings(&self) -> Option<Arc<StampedEntry<VersionedSettings>>> {
        self.settings.load_full()
    }

    /// Write-through update of the validated versioned settings snapshot.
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

    /// Precisely invalidate affected slots by changed relative path; clear all slots on transaction logs, directory-level events or `full_rescan`.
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

    /// Precisely invalidate the host cache (used by host write/delete/group-migration write-through paths).
    pub(crate) fn invalidate_hosts(&self) {
        self.hosts.store(None);
    }

    /// Precisely invalidate the group cache.
    pub(crate) fn invalidate_groups(&self) {
        self.groups.store(None);
    }

    /// Precisely invalidate the profile list cache.
    pub(crate) fn invalidate_profiles(&self) {
        self.profiles.store(None);
    }

    /// Precisely invalidate the settings cache.
    pub(crate) fn invalidate_settings(&self) {
        self.settings.store(None);
    }

    /// Clear every cache slot; called on entering read-only recovery or external rescan.
    pub(crate) fn invalidate_all(&self) {
        self.hosts.store(None);
        self.groups.store(None);
        self.profiles.store(None);
        self.settings.store(None);
    }
}

/// Registration handle bound to `ConfigurationChangeWatcher` lifetime; drop automatically decrements the active count.
pub(crate) struct WatcherRegistration {
    index: Arc<ConfigurationIndex>,
}

impl Drop for WatcherRegistration {
    /// When a listener stops or startup rolls back, automatically revoke the active mark so later queries resume lightweight disk verification.
    fn drop(&mut self) {
        self.index.active_watchers.fetch_sub(1, Ordering::Release);
    }
}
