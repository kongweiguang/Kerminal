//! 验证保留身份与外部插件记录的启动边界（v3 模型）。
//! @author kongweiguang

use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

use kerminal_domain::plugins::{PluginId, PluginSource, PluginVersion};
use kerminal_infrastructure::{
    plugins::{
        boot::{BootPackageError, BootPackageValidator},
        layout,
        store::PluginStore,
    },
    storage::StorageCoordinator,
};

struct FixtureValidator;

impl BootPackageValidator for FixtureValidator {
    type Manifest = String;

    /// 只接受与目录身份一致的最小清单，避免目录存在被误认为可加载包。
    fn validate(
        &self,
        directory: &Path,
        id: &PluginId,
        version: &PluginVersion,
        _source: PluginSource,
    ) -> Result<String, BootPackageError> {
        let manifest = fs::read_to_string(directory.join("manifest"))
            .map_err(|_| BootPackageError::Corrupt)?;
        if manifest != format!("{id}@{version}") {
            return Err(BootPackageError::Corrupt);
        }
        Ok(manifest)
    }
}

struct CountingValidator(AtomicUsize);

impl BootPackageValidator for CountingValidator {
    type Manifest = ();

    /// 计数用于证明保留身份在读取包之前就被拒绝，而不是读取失败后归类。
    fn validate(
        &self,
        directory: &Path,
        _id: &PluginId,
        _version: &PluginVersion,
        _source: PluginSource,
    ) -> Result<(), BootPackageError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        fs::read(directory.join("manifest"))
            .map(|_| ())
            .map_err(|_| BootPackageError::Corrupt)
    }
}

/// 每个场景使用独立配置根，不接触用户真实插件状态。
fn store(root: &Path) -> PluginStore {
    PluginStore::new(StorageCoordinator::new(root)).unwrap()
}

fn version(value: &str) -> PluginVersion {
    PluginVersion::parse(value).unwrap()
}

/// 单目录夹具：在目标目录写入最小可用包。
fn write_package_at(directory: &Path, id: &PluginId, version: &PluginVersion) {
    fs::create_dir_all(directory).unwrap();
    fs::write(directory.join("manifest"), format!("{id}@{version}")).unwrap();
    fs::write(
        directory.join("kerminal-plugin.json"),
        serde_json::json!({
            "schema": 1,
            "id": id.as_str(),
            "version": version.to_string(),
            "runtime": {"kind": "none"}
        })
        .to_string(),
    )
    .unwrap();
}

/// 单目录夹具：`plugins/<id>/` 直接就是活动版本。
fn package(root: &Path, id: &PluginId, version: &PluginVersion) {
    write_package_at(&layout::package_directory(root, id), id, version);
}

/// 占用保留身份的 `.pending/<id>` 在启动收敛第 3 步会被直接拒绝清理，
/// 不得落入 `plugins/<id>` 或污染正常插件启动。
#[test]
fn reserved_pending_package_is_rejected_without_activating() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let reserved = PluginId::parse("kerminal.ssh").unwrap();
    let normal = PluginId::parse("acme.notes").unwrap();
    package(temp.path(), &normal, &version("1.0.0"));

    let pending_reserved = layout::pending_package_directory(temp.path(), &reserved);
    write_package_at(&pending_reserved, &reserved, &version("2.0.0"));

    let current = store.load().unwrap();
    let mut next = current.state.clone();
    next.enabled.insert(normal.clone(), true);
    store.compare_and_swap(&current, next).unwrap();

    let boot = store.begin_startup(&FixtureValidator, false).unwrap();
    assert_eq!(boot.rejected[&reserved], BootPackageError::Unsupported);
    assert!(!boot.store.state.enabled.contains_key(&reserved));
    assert!(!layout::package_directory(temp.path(), &reserved).exists());
    assert!(!pending_reserved.exists());
    assert_eq!(boot.plugins.len(), 1);
    assert_eq!(boot.plugins[0].id, normal);
}

/// 占用保留身份的 `.pending/<id>.remove` 在第 4 步同样拒绝删除保留目录，但会清理 marker 与记录。
#[test]
fn reserved_pending_remove_is_rejected_and_marker_cleaned() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let reserved = PluginId::parse("kerminal.core").unwrap();
    let directory = layout::package_directory(temp.path(), &reserved);
    write_package_at(&directory, &reserved, &version("1.0.0"));

    let marker = layout::pending_remove_marker(temp.path(), &reserved);
    fs::create_dir_all(marker.parent().unwrap()).unwrap();
    fs::write(&marker, b"").unwrap();

    let boot = store.begin_startup(&FixtureValidator, false).unwrap();
    assert_eq!(boot.rejected[&reserved], BootPackageError::Unsupported);
    assert!(!boot.store.state.enabled.contains_key(&reserved));
    assert!(directory.exists());
    assert!(!marker.exists());
}

/// 磁盘出现保留身份目录名时，第 5 步直接拒绝激活且从 `enabled` / `dev_links` 中剔除，
/// 目录保留原样，避免影响其他插件加载。
#[test]
fn reserved_external_directory_is_rejected_and_not_activated() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let reserved = PluginId::parse("kerminal.core").unwrap();
    let normal = PluginId::parse("acme.notes").unwrap();
    package(temp.path(), &normal, &version("1.0.0"));
    package(temp.path(), &reserved, &version("1.0.0"));
    let reserved_directory = layout::package_directory(temp.path(), &reserved);

    let current = store.load().unwrap();
    let mut next = current.state.clone();
    next.enabled.insert(normal.clone(), true);
    next.enabled.insert(reserved.clone(), true);
    store.compare_and_swap(&current, next).unwrap();

    let boot = store.begin_startup(&FixtureValidator, false).unwrap();
    assert_eq!(boot.rejected[&reserved], BootPackageError::Unsupported);
    assert!(boot.plugins.iter().all(|plugin| plugin.id != reserved));
    assert!(boot.plugins.iter().any(|plugin| plugin.id == normal));
    assert!(!boot.store.state.enabled.contains_key(&reserved));
    assert!(reserved_directory.exists());
}

/// 离线快照同样在读取包之前拒绝保留身份；计数器为零是“未探测目录”的直接证据。
#[test]
fn static_snapshot_rejects_reserved_identity_without_reading_package() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let reserved = PluginId::parse("kerminal.logs").unwrap();
    let normal = PluginId::parse("acme.notes").unwrap();
    package(temp.path(), &reserved, &version("1.0.0"));
    package(temp.path(), &normal, &version("1.0.0"));
    let current = store.load().unwrap();
    let mut next = current.state.clone();
    next.enabled.insert(reserved.clone(), true);
    next.enabled.insert(normal.clone(), true);
    store.compare_and_swap(&current, next).unwrap();

    let validator = CountingValidator(AtomicUsize::new(0));
    let (plugins, rejected) = store.read_static_plugins(&validator).unwrap();
    assert_eq!(rejected[&reserved], BootPackageError::Unsupported);
    assert!(plugins.iter().all(|plugin| plugin.id != reserved));
    assert!(plugins.iter().any(|plugin| plugin.id == normal));
    assert_eq!(validator.0.load(Ordering::SeqCst), 1);
}

/// 保留身份目录名不能被自动激活；所有保留目录被记录到 `rejected` 且原目录保留不动。
#[test]
fn discover_skips_reserved_drop_in_directories() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    for name in ["kerminal.core", "kerminal.logs", "kerminal.ssh"] {
        let id = PluginId::parse(name).unwrap();
        write_package_at(
            &temp.path().join("plugins").join(name),
            &id,
            &version("1.0.0"),
        );
    }

    let boot = store.begin_startup(&FixtureValidator, false).unwrap();
    assert!(boot.store.state.enabled.is_empty());
    assert!(boot.plugins.is_empty());
    for name in ["kerminal.core", "kerminal.logs", "kerminal.ssh"] {
        let id = PluginId::parse(name).unwrap();
        assert_eq!(boot.rejected[&id], BootPackageError::Unsupported);
        assert!(temp.path().join("plugins").join(name).exists());
    }
}

/// 损坏的 drop-in 目录在第 5 步被拒绝加载，且随后删除该目录后，`state.toml` 中自动清理其记录。
#[test]
fn broken_drop_in_record_is_cleaned_after_directory_removal() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let broken = PluginId::parse("acme.broken").unwrap();
    let directory = temp.path().join("plugins/acme.broken");
    fs::create_dir_all(&directory).unwrap();

    let first = store.begin_startup(&FixtureValidator, false).unwrap();
    assert_eq!(first.store.state.enabled.get(&broken), Some(&false));
    assert_eq!(first.rejected[&broken], BootPackageError::Corrupt);

    fs::remove_dir_all(&directory).unwrap();
    let second = store.begin_startup(&FixtureValidator, false).unwrap();
    assert!(!second.store.state.enabled.contains_key(&broken));
    assert!(!second.rejected.contains_key(&broken));
}

/// 无头只读快照绝不写入桌面启动标记或改写 `state.toml` 状态文件。
///
/// @author kongweiguang
#[test]
fn read_static_catalog_remains_strictly_read_only() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let normal = PluginId::parse("acme.notes").unwrap();
    package(temp.path(), &normal, &version("1.0.0"));

    let loaded = store.load().unwrap();
    let mut next = loaded.state.clone();
    next.enabled.insert(normal.clone(), true);
    store.compare_and_swap(&loaded, next).unwrap();

    let state_path = temp.path().join("plugins/state.toml");
    let raw_before = fs::read(&state_path).unwrap();

    let snapshot = store.read_static_catalog(&FixtureValidator).unwrap();
    assert_eq!(snapshot.plugins.len(), 1);
    assert_eq!(snapshot.plugins[0].id, normal);
    assert_eq!(
        fs::read(&state_path).unwrap(),
        raw_before,
        "read_static_catalog must remain strictly read-only"
    );
    assert!(!temp.path().join("plugins/.boot.toml").exists());
}
