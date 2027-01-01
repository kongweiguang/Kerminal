//! Write regression tests for memory configuration indexes, selective invalidation due to external changes, and storage lock condition awakenings.
//!
//! @author kongweiguang

use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use kerminal_application::connections::management::{
    HostAuthenticationMode, HostDraft, HostGroupDraft, HostManagementRepository,
};
use kerminal_application::preferences::{ProfileDraft, ProfileRepository, SettingsRepository};
use kerminal_domain::connections::{HostEndpoint, RemoteProtocol};
use kerminal_domain::identity::HostId;
use kerminal_infrastructure::configuration::ConfigurationStore;
use kerminal_infrastructure::configuration_changes::ConfigurationChangeWatcher;
use kerminal_infrastructure::connections::management::HostConfigurationRepository;
use kerminal_infrastructure::storage::StorageCoordinator;
use tempfile::tempdir;

/// Verify that the write-through memory index remains consistent immediately after saving/deleting/grouping/profile/settings operations, and no outdated snapshots are returned.
///
/// @author kongweiguang
#[tokio::test]
async fn configuration_index_stays_consistent_across_write_through_mutations() {
    let root = tempdir().expect("创建临时配置根");
    let store = ConfigurationStore::initialize(root.path()).expect("初始化配置仓储");
    let repo = HostConfigurationRepository::new(store.clone());

    // Preheat all index slots.
    assert!(repo.list_hosts().await.expect("初始远程列表").is_empty());
    assert!(
        repo.list_catalog()
            .await
            .expect("初始目录")
            .hosts
            .is_empty()
    );
    assert!(
        repo.load_groups()
            .await
            .expect("初始分组")
            .groups
            .is_empty()
    );
    assert!(
        store
            .list_profiles()
            .await
            .expect("初始 profile")
            .is_empty()
    );
    assert!(
        store
            .load_settings()
            .await
            .expect("初始设置")
            .revision
            .is_none()
    );

    // 1. The group-based storage mechanism should be disabled immediately, and the group cache should become available for reading right away.
    let groups = repo
        .save_group(
            HostGroupDraft {
                id: Some("group-a".to_owned()),
                name: "Group A".to_owned(),
                sort_order: 1,
            },
            None,
        )
        .await
        .expect("创建分组");
    assert_eq!(groups.groups.len(), 1);
    assert_eq!(
        repo.load_groups().await.expect("再次读取分组").groups[0].name,
        "Group A"
    );

    // 2. When saving or deleting hosts, it is necessary to update the index of the host directory to ensure its validity.
    let host_id = HostId::parse("idx-host-1").expect("合法主机 ID");
    let saved_host = repo
        .save_host(
            host_id.clone(),
            HostDraft {
                id: Some(host_id.clone()),
                group_id: Some("group-a".to_owned()),
                name: "Indexed Host".to_owned(),
                note: None,
                protocol: RemoteProtocol::Ssh,
                endpoint: HostEndpoint {
                    host: "198.51.100.10".to_owned(),
                    port: 22,
                    username: "ops".to_owned(),
                },
                authentication: None,
                authentication_mode: HostAuthenticationMode::Agent,
                rdp_password: None,
                route: Default::default(),
                serial: None,
                tags: Vec::new(),
                sort_order: 1,
                connect_timeout_ms: 15_000,
                keepalive_interval_ms: Some(30_000),
                terminal_options: Default::default(),
                sftp_options: Default::default(),
                rdp_display: Default::default(),
            },
            None,
        )
        .await
        .expect("保存主机");
    let listed = repo.list_hosts().await.expect("读取新增后主机列表");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "Indexed Host");
    let catalog = repo.list_catalog().await.expect("读取目录");
    assert_eq!(catalog.hosts.len(), 1);
    let snap_a = repo.list_catalog().await.expect("零克隆读取目录 A");
    let snap_b = repo.list_catalog().await.expect("零克隆读取目录 B");
    assert!(
        std::sync::Arc::ptr_eq(&snap_a, &snap_b),
        "稳态连续读取必须零克隆复用同一 Arc<HostCatalogSnapshot>"
    );
    let hosts_arc = repo.list_hosts().await.expect("零克隆读取远程切片");
    assert_eq!(hosts_arc.len(), 1);
    assert_eq!(hosts_arc[0].name, "Indexed Host");
    assert!(
        repo.list_local_hosts()
            .await
            .expect("零克隆本地")
            .is_empty()
    );
    assert!(
        repo.list_plugin_hosts()
            .await
            .expect("零克隆插件")
            .is_empty()
    );

    repo.delete_host(&host_id, &saved_host.revision)
        .await
        .expect("删除主机");
    assert!(repo.list_hosts().await.expect("删除后主机列表").is_empty());

    // 3. The save and deletion of profiles should be done by setting the expiration date for the corresponding profile index.
    let saved_profile = store
        .save_profile(
            ProfileDraft {
                id: Some("prof-1".to_owned()),
                name: "Shell".to_owned(),
                shell: "pwsh".to_owned(),
                args: Vec::new(),
                cwd: None,
                env: Default::default(),
                sidebar_group_id: None,
                sort_order: 1,
            },
            None,
        )
        .await
        .expect("保存 profile");
    assert_eq!(
        store
            .list_profiles()
            .await
            .expect("读取 profile 列表")
            .len(),
        1
    );
    assert!(
        store
            .delete_profile("prof-1", saved_profile.revision)
            .await
            .expect("删除 profile")
    );
    assert!(
        store
            .list_profiles()
            .await
            .expect("删除后 profile 列表")
            .is_empty()
    );

    // 4. When saving settings, it is necessary to update the memory index and ensure that the CAS revision is accurate.
    let loaded = store.load_settings().await.expect("读取默认设置");
    let mut next = loaded.settings;
    next.auto_check_updates = false;
    let saved = store
        .save_settings(next, loaded.revision)
        .await
        .expect("保存设置");
    let reloaded = store.load_settings().await.expect("读取已保存设置");
    assert_eq!(reloaded.revision, saved.revision);
    assert!(!reloaded.settings.auto_check_updates);

    // 5. The outdated revision CAS must be rejected by VersionedTomlStore, and no changes should be applied to it.
    let stale_err = store
        .save_settings(reloaded.settings.clone(), None)
        .await
        .expect_err("陈旧 revision 必须触发冲突");
    assert_eq!(
        stale_err.public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );
}

/// Verified that external edits under `ConfigurationChangeWatcher` can be selectively disabled and synchronized to the memory index.
///
/// @author kongweiguang
#[tokio::test]
async fn configuration_index_refreshes_on_external_watcher_invalidation() {
    let root = tempdir().expect("创建临时配置根");
    let hosts_dir = root.path().join("hosts");
    fs::create_dir_all(&hosts_dir).expect("创建 hosts 目录");
    let store = ConfigurationStore::initialize(root.path()).expect("初始化配置仓储");
    let mut watcher = ConfigurationChangeWatcher::start(store.clone()).expect("启动 watcher");
    let repo = HostConfigurationRepository::new(store.clone());

    assert!(repo.list_hosts().await.expect("预热空列表").is_empty());

    // Bypass the storage layer and directly write data to the host file. Then, use refresh_external_changes to trigger precise invalidation of the data.
    let host_source = "schema_version = 3\n\
                       protocol = \"ssh\"\n\
                       id = \"ext-host\"\n\
                       name = \"External\"\n\
                       host = \"198.51.100.20\"\n\
                       port = 22\n\
                       username = \"ext\"\n\
                       auth_type = \"agent\"\n\
                       sort_order = 1\n\
                       created_at = \"1\"\n\
                       updated_at = \"1\"\n";
    fs::write(hosts_dir.join("ext-host.toml"), host_source).expect("写入外部主机");
    // Before becoming invalid (before receiving any notifications from the watcher), the zero-level scanning cache remains intact.
    assert!(repo.list_hosts().await.expect("失效前缓存").is_empty());

    store
        .refresh_external_changes(vec!["hosts/ext-host.toml".to_owned()], false)
        .expect("触发选择性失效");
    let refreshed = repo.list_hosts().await.expect("失效后重扫");
    assert_eq!(refreshed.len(), 1);
    assert_eq!(refreshed[0].id.as_str(), "ext-host");

    // Corrupting settings.toml directly within the active watcher debounce window must still be intercepted immediately by EntryStamp and refuse to return stale values.
    let initial_settings = store.load_settings().await.expect("读取初始设置");
    let saved_settings = store
        .save_settings(initial_settings.settings, initial_settings.revision)
        .await
        .expect("写入合法 settings.toml");
    assert!(saved_settings.revision.is_some());
    fs::write(root.path().join("settings.toml"), b"[invalid =").expect("直接写入损坏设置");
    assert!(
        store.load_settings().await.is_err(),
        "活跃 watcher 尚未触发失效时也必须检测 settings.toml 损坏"
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    watcher
        .shutdown_until(deadline)
        .await
        .expect("关闭 watcher");
}

/// Verifies that when different `StorageCoordinator` instances in the same process contend, releasing the lock wakes waiters quickly via the condition variable instead of blindly sleeping 10ms.
///
/// @author kongweiguang
#[test]
fn storage_coordinator_wakes_in_process_waiter_via_condvar() {
    let root = tempdir().expect("创建临时根");
    let coord_a = StorageCoordinator::new(root.path());
    let coord_b = StorageCoordinator::new(root.path());
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let releaser = thread::spawn(move || {
        // For StorageLock, it is denoted as “!Send”. The object can be acquired and released directly within the thread that holds it.
        let guard = coord_a.lock().expect("先取得锁");
        locked_tx.send(()).expect("通知主线程已持锁");
        thread::sleep(Duration::from_millis(25));
        drop(guard);
    });
    locked_rx.recv().expect("等待持有线程拿到锁");
    let started = Instant::now();
    let waiter_guard = coord_b.lock().expect("等待者应快速获取锁");
    let elapsed = started.elapsed();
    drop(waiter_guard);
    releaser.join().expect("释放线程正常结束");
    assert!(
        elapsed < Duration::from_millis(500),
        "同进程锁竞争唤醒耗时异常偏高: {elapsed:?}"
    );
}
