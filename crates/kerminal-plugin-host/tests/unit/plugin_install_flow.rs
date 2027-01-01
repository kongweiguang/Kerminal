//! The installation is carried out through an isolated HTTP directory, and the real services are covered by this installation. This ensures that the state transition occurs after a restart.
//! @author kongweiguang

use super::*;
use kerminal_core::model::plugins::{PluginBootPhase, PluginStoreState};
use kerminal_core::{PublicErrorCode, extensions::CatalogIdentity, extensions::CatalogSource};
use kerminal_storage::plugin_store::boot::BootPackageError;
use kerminal_storage::plugin_store::layout::LayoutError;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::watch,
};

#[path = "plugin_install_recovery.rs"]
mod recovery;

/// Lightweight in-memory settings/state/vault doubles so plugin install flow unit tests stay fast
/// and deterministic without coupling to on-disk `kerminal-storage` configuration/vault files.
///
/// @author kongweiguang
mod test_support {
    use async_trait::async_trait;
    use kerminal_core::model::{plugins::PluginId, preferences::ConfigRevision};
    use kerminal_core::{
        AppError, AppResult,
        plugin_settings::{
            PluginSecretRepository, PluginSettingsRepository, PluginStateRepository,
            StoredPluginSettings,
        },
    };
    use kerminal_storage::storage::StorageCoordinator;
    use serde_json::Value;
    use std::{
        collections::{BTreeMap, BTreeSet},
        path::Path,
        sync::{Arc, Mutex},
    };
    use tokio_util::sync::CancellationToken;
    use zeroize::Zeroizing;

    #[derive(Clone)]
    pub struct TestConfigurationStore {
        coordinator: StorageCoordinator,
        settings: Arc<Mutex<BTreeMap<PluginId, Value>>>,
        state: Arc<Mutex<BTreeMap<PluginId, Value>>>,
        revision: Arc<Mutex<u64>>,
    }

    impl TestConfigurationStore {
        pub fn initialize(root: &Path) -> AppResult<Self> {
            std::fs::create_dir_all(root)
                .map_err(|err| AppError::infrastructure_with_source("创建测试根目录失败", err))?;
            Ok(Self {
                coordinator: StorageCoordinator::new(root),
                settings: Arc::new(Mutex::new(BTreeMap::new())),
                state: Arc::new(Mutex::new(BTreeMap::new())),
                revision: Arc::new(Mutex::new(0)),
            })
        }

        pub fn storage_coordinator(&self) -> StorageCoordinator {
            self.coordinator.clone()
        }

        fn bump_revision(&self) -> ConfigRevision {
            let mut rev = self.revision.lock().unwrap();
            *rev += 1;
            ConfigRevision::from_sha256(format!("{:064x}", *rev))
        }

        fn current_revision(&self) -> Option<ConfigRevision> {
            let rev = *self.revision.lock().unwrap();
            (rev > 0).then(|| ConfigRevision::from_sha256(format!("{rev:064x}")))
        }

        pub async fn write(
            &self,
            _path: kerminal_core::model::preferences::ConfigDocumentPath,
            raw: String,
            _expected: Option<ConfigRevision>,
        ) -> AppResult<ConfigRevision> {
            let parsed: toml::Value = toml::from_str(&raw)
                .map_err(|err| AppError::infrastructure_with_source("解析测试配置失败", err))?;
            let mut guard = self.settings.lock().unwrap();
            guard.clear();
            if let Some(plugins) = parsed.get("plugins").and_then(toml::Value::as_table) {
                for (key, value) in plugins {
                    if let Ok(id) = PluginId::parse(key) {
                        let json = serde_json::to_value(value).map_err(|err| {
                            AppError::infrastructure_with_source("转换测试配置失败", err)
                        })?;
                        guard.insert(id, json);
                    }
                }
            }
            drop(guard);
            Ok(self.bump_revision())
        }
    }

    #[async_trait]
    impl PluginSettingsRepository for TestConfigurationStore {
        async fn load(
            &self,
            plugin: &PluginId,
            _cancellation: CancellationToken,
        ) -> AppResult<StoredPluginSettings> {
            let values = self.settings.lock().unwrap().get(plugin).cloned();
            Ok(StoredPluginSettings {
                values,
                revision: self.current_revision(),
            })
        }

        async fn save(
            &self,
            plugin: &PluginId,
            values: Value,
            _expected: Option<ConfigRevision>,
            _cancellation: CancellationToken,
        ) -> AppResult<ConfigRevision> {
            self.settings.lock().unwrap().insert(plugin.clone(), values);
            Ok(self.bump_revision())
        }

        async fn delete(
            &self,
            plugin: &PluginId,
            _expected: Option<ConfigRevision>,
            _cancellation: CancellationToken,
        ) -> AppResult<Option<ConfigRevision>> {
            let removed = self.settings.lock().unwrap().remove(plugin).is_some();
            Ok(removed.then(|| self.bump_revision()))
        }

        async fn list_plugin_ids(&self) -> AppResult<BTreeSet<PluginId>> {
            Ok(self.settings.lock().unwrap().keys().cloned().collect())
        }
    }

    #[async_trait]
    impl PluginStateRepository for TestConfigurationStore {
        async fn get(
            &self,
            plugin: &PluginId,
            _cancellation: CancellationToken,
        ) -> AppResult<Option<Value>> {
            Ok(self.state.lock().unwrap().get(plugin).cloned())
        }

        async fn set(
            &self,
            plugin: &PluginId,
            state: Value,
            _cancellation: CancellationToken,
        ) -> AppResult<()> {
            self.state.lock().unwrap().insert(plugin.clone(), state);
            Ok(())
        }

        async fn delete_data(
            &self,
            plugin: &PluginId,
            _cancellation: CancellationToken,
        ) -> AppResult<()> {
            self.state.lock().unwrap().remove(plugin);
            let data_dir = self
                .coordinator
                .root()
                .join("plugins")
                .join("data")
                .join(plugin.as_str());
            if data_dir.exists() {
                std::fs::remove_dir_all(&data_dir).map_err(|err| {
                    AppError::infrastructure_with_source("删除测试插件数据目录失败", err)
                })?;
            }
            Ok(())
        }

        async fn list_plugin_ids(&self) -> AppResult<BTreeSet<PluginId>> {
            Ok(self.state.lock().unwrap().keys().cloned().collect())
        }
    }

    type SettingsSecretMap = BTreeMap<(PluginId, String, String), String>;

    #[derive(Clone)]
    pub struct TestVaultStore {
        secrets: Arc<Mutex<BTreeMap<(PluginId, String), String>>>,
        settings_secrets: Arc<Mutex<SettingsSecretMap>>,
        counter: Arc<Mutex<u64>>,
    }

    impl TestVaultStore {
        pub fn open(_coordinator: StorageCoordinator) -> Self {
            Self {
                secrets: Arc::new(Mutex::new(BTreeMap::new())),
                settings_secrets: Arc::new(Mutex::new(BTreeMap::new())),
                counter: Arc::new(Mutex::new(0)),
            }
        }
    }

    #[async_trait]
    impl PluginSecretRepository for TestVaultStore {
        async fn create_setting(
            &self,
            plugin: &PluginId,
            path: &str,
            secret: Zeroizing<String>,
            _cancellation: CancellationToken,
        ) -> AppResult<String> {
            let mut counter = self.counter.lock().unwrap();
            *counter += 1;
            let reference = format!("test-ref-{}", *counter);
            self.settings_secrets.lock().unwrap().insert(
                (plugin.clone(), path.to_owned(), reference.clone()),
                secret.as_str().to_owned(),
            );
            Ok(reference)
        }

        async fn read_setting(
            &self,
            plugin: &PluginId,
            path: &str,
            reference: &str,
            _cancellation: CancellationToken,
        ) -> AppResult<Zeroizing<String>> {
            self.settings_secrets
                .lock()
                .unwrap()
                .get(&(plugin.clone(), path.to_owned(), reference.to_owned()))
                .map(|value| Zeroizing::new(value.clone()))
                .ok_or_else(|| AppError::not_found("secret not found"))
        }

        async fn get(
            &self,
            plugin: &PluginId,
            slot: &str,
            _cancellation: CancellationToken,
        ) -> AppResult<Option<Zeroizing<String>>> {
            Ok(self
                .secrets
                .lock()
                .unwrap()
                .get(&(plugin.clone(), slot.to_owned()))
                .map(|value| Zeroizing::new(value.clone())))
        }

        async fn set(
            &self,
            plugin: &PluginId,
            slot: &str,
            secret: Zeroizing<String>,
            _cancellation: CancellationToken,
        ) -> AppResult<()> {
            self.secrets.lock().unwrap().insert(
                (plugin.clone(), slot.to_owned()),
                secret.as_str().to_owned(),
            );
            Ok(())
        }

        async fn delete(
            &self,
            plugin: &PluginId,
            slot: &str,
            _cancellation: CancellationToken,
        ) -> AppResult<bool> {
            Ok(self
                .secrets
                .lock()
                .unwrap()
                .remove(&(plugin.clone(), slot.to_owned()))
                .is_some())
        }

        async fn delete_all(
            &self,
            plugin: &PluginId,
            _cancellation: CancellationToken,
        ) -> AppResult<()> {
            self.secrets
                .lock()
                .unwrap()
                .retain(|(owner, _), _| owner != plugin);
            self.settings_secrets
                .lock()
                .unwrap()
                .retain(|(owner, _, _), _| owner != plugin);
            Ok(())
        }

        async fn list_plugin_ids(&self) -> AppResult<BTreeSet<PluginId>> {
            let mut ids: BTreeSet<PluginId> = self
                .secrets
                .lock()
                .unwrap()
                .keys()
                .map(|(owner, _)| owner.clone())
                .collect();
            ids.extend(
                self.settings_secrets
                    .lock()
                    .unwrap()
                    .keys()
                    .map(|(owner, _, _)| owner.clone()),
            );
            Ok(ids)
        }
    }
}

/// Use the minimal list of protocols to create a truly compressed package. This ensures that the installer can properly unpack the package and verify the contents.
fn package(version: &str) -> Vec<u8> {
    package_with_id("acme.notes", version)
}

/// The installation package with a specified identity is used to override the retained identity
/// rejection. The publisher must match the identity; otherwise, the protocol verification will
/// first reject it as an inventory error, and it will be impossible to determine the identity of
/// the installer through the gate mechanism.
fn package_with_id(id: &str, version: &str) -> Vec<u8> {
    let publisher = id.split_once('.').map(|(value, _)| value).unwrap_or(id);
    let manifest = serde_json::json!({"schema":1,"id":id,"name":{"en":"Notes"},"description":{"en":"Notes"},"version":version,"api":"^1.0","publisher":publisher,"runtime":{"kind":"none"}}).to_string();
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(encoder);
    let mut header = tar::Header::new_gnu();
    header.set_size(manifest.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append_data(&mut header, "kerminal-plugin.json", manifest.as_bytes())
        .unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

/// The same lifecycle covers installation, restart state switching, and unmount operations; the fallback entry has been removed, and only explicit rejections are verified.
async fn catalog_lifecycle() {
    let root = tempfile::tempdir().unwrap();
    let config = test_support::TestConfigurationStore::initialize(root.path()).unwrap();
    let store = PluginStore::new(config.storage_coordinator()).unwrap();
    let settings = Arc::new(PluginSettingsService::new(
        Arc::new(config.clone()),
        Arc::new(config.clone()),
        Arc::new(test_support::TestVaultStore::open(
            config.storage_coordinator(),
        )),
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut routes = BTreeMap::new();
    let versions: Vec<_> = ["1.0.0", "1.1.0"].into_iter().map(|version| {
        let bytes = package(version);
        let path = format!("/{version}.kplugin");
        let sha = kerminal_storage::encode_lower_hex(&Sha256::digest(&bytes));
        let asset = serde_json::json!({"platform":"any","url":format!("http://{address}{path}"),"size":bytes.len(),"sha256":sha});
        routes.insert(path, bytes);
        serde_json::json!({"version":version,"api":"^1.0","published_at":"2026-01-01T00:00:00Z","assets":[asset]})
    }).collect();
    let raw = serde_json::json!({"schema":1,"source_id":"fixture","sequence":1,"plugins":[{"id":"acme.notes","name":{"en":"Notes"},"description":{"en":"Notes"},"publisher":"acme","categories":[],"repository":"https://github.com/acme/notes","permissions":[],"versions":versions}]}).to_string();
    routes.insert("/catalog.json".into(), raw.into_bytes());
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            while !bytes.ends_with(b"\r\n\r\n") {
                let mut part = [0u8; 1024];
                let n = stream.read(&mut part).await.unwrap();
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&part[..n]);
            }
            let request = String::from_utf8_lossy(&bytes);
            let path = request.split_whitespace().nth(1).unwrap_or("");
            let body = routes.get(path).expect("known route");
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            stream.write_all(body).await.unwrap();
        }
    });
    let catalog = Arc::new(CatalogClient::testing(
        config.storage_coordinator(),
        format!("http://{address}/catalog.json"),
        String::new(),
    ));
    catalog.refresh(CancellationToken::new()).await.unwrap();
    // The installation process must ensure that the directories visible to users are properly selected. It’s important to test the system by reading from the same cache, to avoid any issues related to manually generating summaries.
    let identity = catalog
        .cached_verified()
        .await
        .unwrap()
        .expect("目录缓存存在")
        .snapshot
        .identity;
    let platform = Platform::current().unwrap();
    let installer =
        PackageInstaller::new(store.clone(), catalog, settings, "1.0.0".into(), platform);
    let validator = ProtocolBootValidator {
        host_api: "1.0.0".into(),
        platform,
    };
    let id = PluginId::parse("acme.notes").unwrap();
    let data = root.path().join("plugins/data/acme.notes/keep");
    std::fs::create_dir_all(data.parent().unwrap()).unwrap();
    std::fs::write(&data, b"keep").unwrap();
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    for version in ["1.0.0", "1.1.0"] {
        installer
            .install_catalog(
                CatalogSelection {
                    id: id.clone(),
                    version: PluginVersion::parse(version).unwrap(),
                    platform: Platform::Any,
                    identity: identity.clone(),
                },
                progress.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(layout::pending_package_directory(root.path(), &id).is_dir());
        let boot = store.begin_startup(&validator, false).unwrap();
        assert_eq!(boot.plugins.len(), 1);
        assert_eq!(
            boot.plugins[0].version,
            PluginVersion::parse(version).unwrap()
        );
        store
            .mark_boot_phase(&boot.boot_id, PluginBootPhase::RegistryFrozen)
            .unwrap();
        store
            .mark_boot_phase(&boot.boot_id, PluginBootPhase::FirstFrame)
            .unwrap();
    }
    let overview = installer.overview().await.unwrap();
    assert!(overview.pending.is_empty());
    assert_eq!(
        overview.installed[&id].version,
        Some(PluginVersion::parse("1.1.0").unwrap())
    );
    installer
        .change(ExtensionChange::Uninstall(id))
        .await
        .unwrap();
    let boot = store.begin_startup(&validator, false).unwrap();
    assert!(boot.plugins.is_empty());
    assert_eq!(std::fs::read(data).unwrap(), b"keep");
    server.abort();
}

/// The status will only be changed when the system starts again. Unmounting will not delete the user data directory.
#[tokio::test]
async fn catalog_install_update_uninstall_survives_restart() {
    catalog_lifecycle().await;
}

/// The “drop-in” minimal list uses the same protocol fields as actual scanning processes, which facilitates the display of directory names, names, and permissions.
fn drop_in_manifest(version: &str) -> String {
    serde_json::json!({
        "schema": 1,
        "id": "acme.notes",
        "name": {"en": "Notes", "zh-CN": "便签"},
        "description": {"en": "Notes"},
        "version": version,
        "api": "^1.0",
        "publisher": "acme",
        "runtime": {"kind": "none"},
        "permissions": ["network:example.com"]
    })
    .to_string()
}

/// Each test uses a separate data root. The plugin directory is written to before initialization, simulating the situation where users directly copy folders onto the system.
struct DropInFixture {
    root: tempfile::TempDir,
    store: PluginStore,
    installer: PackageInstaller,
    validator: ProtocolBootValidator,
    id: PluginId,
}

/// By reusing the actual drop-in packets and state storage mechanisms, we can ensure that both the built-in names and the SVG elements within the packets are properly managed during the verification process.
#[tokio::test]
async fn installed_icon_reads_builtin_and_package_svg() -> Result<(), Box<dyn std::error::Error>> {
    for icon_name in ["terminal", "assets/icon.svg"] {
        let fixture = drop_in_fixture("1.0.0");
        let directory = fixture.root.path().join("plugins/acme.notes");
        let mut manifest: serde_json::Value = serde_json::from_str(&drop_in_manifest("1.0.0"))?;
        manifest["icon"] = serde_json::Value::String(icon_name.to_owned());
        std::fs::write(
            directory.join("kerminal-plugin.json"),
            serde_json::to_vec(&manifest)?,
        )?;
        if icon_name.ends_with(".svg") {
            std::fs::create_dir_all(directory.join("assets"))?;
            std::fs::write(directory.join(icon_name), b"<svg></svg>")?;
        }
        fixture.store.begin_startup(&fixture.validator, false)?;
        let icon = fixture
            .installer
            .icon(&fixture.id, CancellationToken::new())
            .await?;
        match icon {
            Some(ExtensionIcon::Builtin(name)) => assert_eq!(name, icon_name),
            Some(ExtensionIcon::Svg(bytes)) => assert_eq!(&*bytes, b"<svg></svg>"),
            None => return Err("expected installed icon".into()),
        }
    }
    Ok(())
}

fn drop_in_fixture(version: &str) -> DropInFixture {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("plugins/acme.notes");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("kerminal-plugin.json"),
        drop_in_manifest(version),
    )
    .unwrap();
    let config = test_support::TestConfigurationStore::initialize(root.path()).unwrap();
    let store = PluginStore::new(config.storage_coordinator()).unwrap();
    let settings = Arc::new(PluginSettingsService::new(
        Arc::new(config.clone()),
        Arc::new(config.clone()),
        Arc::new(test_support::TestVaultStore::open(
            config.storage_coordinator(),
        )),
    ));
    let catalog = Arc::new(CatalogClient::testing(
        config.storage_coordinator(),
        "http://127.0.0.1/catalog.json".into(),
        String::new(),
    ));
    let platform = Platform::current().unwrap();
    let installer =
        PackageInstaller::new(store.clone(), catalog, settings, "1.0.0".into(), platform);
    let validator = ProtocolBootValidator {
        host_api: "1.0.0".into(),
        platform,
    };
    DropInFixture {
        root,
        store,
        installer,
        validator,
        id: PluginId::parse("acme.notes").unwrap(),
    }
}

/// When rewriting the authoritative state during testing, it is necessary to use the same CAS. The revision should be consistent with that used for restoring the gate.
fn update_drop_in_state(store: &PluginStore, update: impl FnOnce(&mut PluginStoreState)) {
    let snapshot = store.load().unwrap();
    let mut next = snapshot.state.clone();
    update(&mut next);
    store.compare_and_swap(&snapshot, next).unwrap();
}

/// It is an installer that does not pre-set any plugin directories. It uses the existing branch of the installer’s configuration to override its own settings.
fn bare_installer() -> (tempfile::TempDir, PluginStore, PackageInstaller) {
    let root = tempfile::tempdir().unwrap();
    let config = test_support::TestConfigurationStore::initialize(root.path()).unwrap();
    let store = PluginStore::new(config.storage_coordinator()).unwrap();
    let settings = Arc::new(PluginSettingsService::new(
        Arc::new(config.clone()),
        Arc::new(config.clone()),
        Arc::new(test_support::TestVaultStore::open(
            config.storage_coordinator(),
        )),
    ));
    let catalog = Arc::new(CatalogClient::testing(
        config.storage_coordinator(),
        "http://127.0.0.1/catalog.json".into(),
        String::new(),
    ));
    let installer = PackageInstaller::new(
        store.clone(),
        catalog,
        settings,
        "1.0.0".into(),
        Platform::current().unwrap(),
    );
    (root, store, installer)
}

/// If the directory is missing and there are only residual switch records left, reinstallation is allowed. Enqueue `.pending/<id>`.
#[tokio::test]
async fn missing_record_same_version_reinstall_creates_pending() {
    let (root, store, installer) = bare_installer();
    let id = PluginId::parse("acme.notes").unwrap();
    update_drop_in_state(&store, |state| {
        state.enabled.insert(id.clone(), false);
    });
    let path = root.path().join("local.kplugin");
    std::fs::write(&path, package("1.0.0")).unwrap();
    let inspection = installer
        .inspect_file(path.clone(), CancellationToken::new())
        .await
        .unwrap();
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let receipt = installer
        .install_file(path, inspection, progress, CancellationToken::new())
        .await
        .unwrap();
    assert!(receipt.restart_required);
    let overview = installer.overview().await.unwrap();
    assert!(matches!(
        overview.pending.get(&id),
        Some(PendingPluginOperation::Install { version: Some(to) })
            if to == &PluginVersion::parse("1.0.0").unwrap()
    ));
}

/// Valid package installations with the same version as the original installation should be rejected. This prevents unnecessary duplicate installations from occurring.
#[tokio::test]
async fn installed_same_version_is_still_rejected() {
    let fixture = drop_in_fixture("1.0.0");
    fixture
        .store
        .begin_startup(&fixture.validator, false)
        .unwrap();
    let path = fixture.root.path().join("local.kplugin");
    std::fs::write(&path, package("1.0.0")).unwrap();
    let inspection = fixture
        .installer
        .inspect_file(path.clone(), CancellationToken::new())
        .await
        .unwrap();
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = fixture
        .installer
        .install_file(path, inspection, progress, CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert!(!layout::pending_package_directory(fixture.root.path(), &fixture.id).exists());
}

/// The check only reports those observations that have not been registered in `state.enabled` yet. It is necessary to bind the directory fingerprint seen during the interface interaction.
#[tokio::test]
async fn drop_in_inspection_and_confirmation_bind_fingerprint() {
    let fixture = drop_in_fixture("1.0.0");
    let inspections = fixture
        .installer
        .inspect_drop_ins(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(inspections.len(), 1);
    let item = &inspections[0];
    assert_eq!(item.id, fixture.id);
    assert_eq!(item.version, PluginVersion::parse("1.0.0").unwrap());
    assert_eq!(item.name.get("zh-CN").map(String::as_str), Some("便签"));
    assert_eq!(item.permissions, vec!["network:example.com".to_string()]);
    assert!(!item.enabled);
    assert_eq!(item.status, PluginInstallStatus::Ready);
    let fingerprint = item.fingerprint.clone().expect("可读目录应有指纹");
    assert!(fingerprint.starts_with("v1:"));

    // If the fingerprint value does not match the displayed value, it indicates that the token has expired. Therefore, it cannot be used simply based on its ID.
    let stale = format!("v1:{}", "0".repeat(64));
    let error = fixture
        .installer
        .confirm_drop_in(fixture.id.clone(), stale)
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert!(
        !fixture
            .store
            .load()
            .unwrap()
            .state
            .enabled
            .contains_key(&fixture.id)
    );

    let receipt = fixture
        .installer
        .confirm_drop_in(fixture.id.clone(), fingerprint.clone())
        .await
        .unwrap();
    assert!(receipt.restart_required);
    let state = fixture.store.load().unwrap().state;
    assert_eq!(state.enabled.get(&fixture.id), Some(&true));

    // After confirmation, repeated confirmations must still be consistent and without any conflicts.
    let error = fixture
        .installer
        .confirm_drop_in(fixture.id.clone(), fingerprint.clone())
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);

    // The unknown ID cannot be forged or confirmed to be valid.
    let unknown = PluginId::parse("acme.unknown").unwrap();
    let error = fixture
        .installer
        .confirm_drop_in(unknown, fingerprint)
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::NotFound);
}

/// Upon verification, if it is found that the directory contents have been replaced, such changes must be rejected. Unchecked content should not be allowed to take effect.
#[tokio::test]
async fn drop_in_confirmation_rejects_changed_directory() {
    let fixture = drop_in_fixture("1.0.0");
    let item = fixture
        .installer
        .inspect_drop_ins(CancellationToken::new())
        .await
        .unwrap()
        .remove(0);
    let fingerprint = item.fingerprint.clone().unwrap();
    std::fs::write(
        fixture.root.path().join("plugins/acme.notes/extra.txt"),
        b"changed",
    )
    .unwrap();
    let error = fixture
        .installer
        .confirm_drop_in(fixture.id.clone(), fingerprint)
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    let state = fixture.store.load().unwrap().state;
    assert!(!state.enabled.contains_key(&fixture.id));
}

/// After confirmation, the system can be restarted to enable loading of the plugin. The plugin registered under `state.enabled` has been disabled, and will no longer be misidentified as not properly configured.
#[tokio::test]
async fn confirmed_drop_in_enables_after_restart_and_can_toggle() {
    let fixture = drop_in_fixture("1.0.0");
    let item = fixture
        .installer
        .inspect_drop_ins(CancellationToken::new())
        .await
        .unwrap()
        .remove(0);
    fixture
        .installer
        .confirm_drop_in(fixture.id.clone(), item.fingerprint.unwrap())
        .await
        .unwrap();
    let boot = fixture
        .store
        .begin_startup(&fixture.validator, false)
        .unwrap();
    assert!(
        boot.enabled_plugins()
            .any(|plugin| plugin.id == fixture.id && plugin.enabled)
    );

    fixture
        .installer
        .change(ExtensionChange::Disable(fixture.id.clone()))
        .await
        .unwrap();
    let boot = fixture
        .store
        .begin_startup(&fixture.validator, false)
        .unwrap();
    assert!(boot.enabled_plugins().all(|plugin| plugin.id != fixture.id));
    assert_eq!(boot.store.state.enabled.get(&fixture.id), Some(&false));
    assert!(
        fixture
            .installer
            .inspect_drop_ins(CancellationToken::new())
            .await
            .unwrap()
            .is_empty(),
        "已登记停用的正规插件不得被当成未确认 drop-in"
    );

    fixture
        .installer
        .change(ExtensionChange::Enable(fixture.id.clone()))
        .await
        .unwrap();
    let boot = fixture
        .store
        .begin_startup(&fixture.validator, false)
        .unwrap();
    assert!(
        boot.enabled_plugins()
            .any(|plugin| plugin.id == fixture.id && plugin.enabled)
    );
}

/// The missing records need to be removed from the directory, and the directory must indeed be deleted without any pending items. Private data does not get deleted along with the records.
#[tokio::test]
async fn missing_record_removal_requires_missing_directory_without_pending() {
    let fixture = drop_in_fixture("1.0.0");
    let id = fixture.id.clone();
    update_drop_in_state(&fixture.store, |state| {
        state.enabled.insert(id.clone(), false);
    });
    fixture
        .store
        .begin_startup(&fixture.validator, false)
        .unwrap();
    let directory = fixture.root.path().join("plugins/acme.notes");
    let data = fixture.root.path().join("plugins/data/acme.notes/keep");
    std::fs::create_dir_all(data.parent().unwrap()).unwrap();
    std::fs::write(&data, b"keep").unwrap();

    // When the directory still exists, it cannot be removed using the “RemoveMissingRecord” command.
    let error = fixture
        .installer
        .change(ExtensionChange::RemoveMissingRecord(id.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);

    // When the directory is missing but there are still markers indicating queued unmounts, it will also be rejected.
    std::fs::remove_dir_all(&directory).unwrap();
    let remove_marker = layout::pending_remove_marker(fixture.root.path(), &id);
    std::fs::create_dir_all(remove_marker.parent().unwrap()).unwrap();
    std::fs::write(&remove_marker, b"acme.notes").unwrap();
    let error = fixture
        .installer
        .change(ExtensionChange::RemoveMissingRecord(id.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert!(
        fixture
            .store
            .load()
            .unwrap()
            .state
            .enabled
            .contains_key(&id)
    );

    // When the queue markers are cleared and the directory is confirmed to be missing, CAS deletes the records. `data/<id>` remains unchanged.
    std::fs::remove_file(&remove_marker).unwrap();
    let receipt = fixture
        .installer
        .change(ExtensionChange::RemoveMissingRecord(id.clone()))
        .await
        .unwrap();
    assert!(!receipt.restart_required);
    let state = fixture.store.load().unwrap().state;
    assert!(!state.enabled.contains_key(&id));
    assert_eq!(std::fs::read(&data).unwrap(), b"keep");
}

/// The permission has been confirmed to be bound to the actual package summary. After confirmation, attempting to install another version of the same content at the same path will fail.
#[tokio::test]
async fn local_inspection_rejects_replaced_package() {
    let root = tempfile::tempdir().unwrap();
    let config = test_support::TestConfigurationStore::initialize(root.path()).unwrap();
    let store = PluginStore::new(config.storage_coordinator()).unwrap();
    let settings = Arc::new(PluginSettingsService::new(
        Arc::new(config.clone()),
        Arc::new(config.clone()),
        Arc::new(test_support::TestVaultStore::open(
            config.storage_coordinator(),
        )),
    ));
    let catalog = Arc::new(CatalogClient::testing(
        config.storage_coordinator(),
        "http://127.0.0.1/catalog.json".into(),
        String::new(),
    ));
    let installer = PackageInstaller::new(
        store.clone(),
        catalog,
        settings,
        "1.0.0".into(),
        Platform::current().unwrap(),
    );
    let path = root.path().join("local.kplugin");
    std::fs::write(&path, package("1.0.0")).unwrap();
    let inspection = installer
        .inspect_file(path.clone(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(inspection.id, PluginId::parse("acme.notes").unwrap());
    assert_eq!(inspection.version, PluginVersion::parse("1.0.0").unwrap());
    assert!(inspection.permissions.is_empty());
    std::fs::write(&path, package("1.1.0")).unwrap();
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    assert!(
        installer
            .install_file(path, inspection, progress, CancellationToken::new())
            .await
            .is_err()
    );
    assert!(
        !layout::pending_package_directory(root.path(), &PluginId::parse("acme.notes").unwrap())
            .exists()
    );
    assert!(store.load().unwrap().state.enabled.is_empty());
}

/// The pre-fittings used in both the market and local installations are unified: they isolate the data root, the installer, and the progress channel.
struct FlowFixture {
    root: tempfile::TempDir,
    store: PluginStore,
    installer: PackageInstaller,
}

fn flow_fixture() -> FlowFixture {
    let root = tempfile::tempdir().unwrap();
    let config = test_support::TestConfigurationStore::initialize(root.path()).unwrap();
    let store = PluginStore::new(config.storage_coordinator()).unwrap();
    let settings = Arc::new(PluginSettingsService::new(
        Arc::new(config.clone()),
        Arc::new(config.clone()),
        Arc::new(test_support::TestVaultStore::open(
            config.storage_coordinator(),
        )),
    ));
    let catalog = Arc::new(CatalogClient::testing(
        config.storage_coordinator(),
        "http://127.0.0.1/catalog.json".into(),
        String::new(),
    ));
    let installer = PackageInstaller::new(
        store.clone(),
        catalog,
        settings,
        "1.0.0".into(),
        Platform::current().unwrap(),
    );
    FlowFixture {
        root,
        store,
        installer,
    }
}

/// Create another valid package with the same format as existing use cases. Ensure that both the identity and version of the new package are different, so that the content summaries will definitely be different.
fn package_other_version(version: &str) -> Vec<u8> {
    package_with_id("acme.other", version)
}

/// The serialize process involves two instantaneous operations: "register/revoke injection points."
/// It only protects the same write operation on the register table, without any isolation across
/// fixtures or waiting across installations. Isolation across fixtures is ensured by comparing the
/// configuration root of the action registration with the component prefix of the temporary storage
/// path. In case of lock poisoning, retrieving internal data should prevent the guard Drop from
/// causing another panic, which could disrupt the entire testing process.
fn lock_test_hooks<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

static UNPACK_HOOK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Injection guard: When the scope ends (including assertion failures), only the actions configured
/// for this fixture are cleared. This does not affect the actions registered by other parallel use
/// cases.
struct UnpackHookGuard {
    root: std::path::PathBuf,
}
impl Drop for UnpackHookGuard {
    fn drop(&mut self) {
        // The lock is only taken during the moment of cancellation. At that time, there are no locks held across await operations, so they won’t cause any blocking issues when used together with other locks.
        let _registration = lock_test_hooks(&UNPACK_HOOK_LOCK);
        test_hooks::before_unpack::clear(&self.root);
    }
}

/// After moving, the guard is injected into the system. This covers the entire installation process. Only the root action is canceled upon exit.
struct AfterMoveHookGuard {
    root: std::path::PathBuf,
}
impl Drop for AfterMoveHookGuard {
    fn drop(&mut self) {
        let _registration = lock_test_hooks(&UNPACK_HOOK_LOCK);
        test_hooks::after_move::clear(&self.root);
    }
}

/// It simulates the replacement of the temporary package during the period after
/// confirmation/download completion, before decompression. The replacement action is registered in
/// the configuration root of this fixture. The temporary archive must be located under this root
/// directory for it to be overwritten. The mechanism ensures that the replacement occurs throughout
/// the installation process. Only the actions related to this root directory are canceled upon
/// exit.
fn swap_stage_archive_before_unpack(
    fixture: &FlowFixture,
    replacement: Vec<u8>,
) -> UnpackHookGuard {
    let root = fixture.store.root().to_path_buf();
    {
        let _registration = lock_test_hooks(&UNPACK_HOOK_LOCK);
        test_hooks::before_unpack::set(
            &root,
            Box::new(move |archive_path: &std::path::Path| {
                // Saving the archive is a process related to the installer’s private files. There are no other parties who can access these files at this moment, so overwriting them in place is safe.
                std::fs::write(archive_path, &replacement).unwrap();
            }),
        );
    }
    UnpackHookGuard { root }
}

/// Injection actions for positive paths: These actions occur at the same time as replacement
/// injections. However, their content remains unchanged. They are used to demonstrate that the
/// rejection is due to the abstract binding, rather than the injection itself.
fn touch_stage_archive_before_unpack(fixture: &FlowFixture) -> UnpackHookGuard {
    let root = fixture.store.root().to_path_buf();
    {
        let _registration = lock_test_hooks(&UNPACK_HOOK_LOCK);
        test_hooks::before_unpack::set(&root, Box::new(|_: &std::path::Path| {}));
    }
    UnpackHookGuard { root }
}

/// Convert the success message for `move_directory` to the CommitUnknown format: “Renaming
/// completed, but directory synchronization failed”. Ensure that the installer marks the folder as
/// “moved” and continues to process it, rather than treating it as “not moved”. The protection
/// mechanism covers the entire installation process; only the root-level actions need to be undone
/// when exiting.
fn force_unknown_after_staging_move(fixture: &FlowFixture) -> AfterMoveHookGuard {
    let root = fixture.store.root().to_path_buf();
    {
        let _registration = lock_test_hooks(&UNPACK_HOOK_LOCK);
        test_hooks::after_move::set(
            &root,
            Box::new(|result: &mut Result<(), LayoutError>| {
                // The injection only affects the successful paths: The actual CommitUnknown operation only occurs after the renaming is completed.
                if result.is_ok() {
                    *result = Err(LayoutError::OutcomeUnknown {
                        operation_id: "test".into(),
                        source: std::io::Error::other("注入的目录同步失败"),
                    });
                }
            }),
        );
    }
    AfterMoveHookGuard { root }
}

/// Construct a temporary storage path for files of the same type: The installer only calls the
/// injection point under `<root>/plugins/.staging/_incoming/<op>/pkg.kplugin`; therefore,
/// regression must use this specific path instead of any arbitrary sub-path.
fn staged_archive_path(root: &std::path::Path) -> std::path::PathBuf {
    root.join("plugins")
        .join(".staging")
        .join("_incoming")
        .join("operation")
        .join("pkg.kplugin")
}

/// The injection actions are isolated according to the configuration for regression purposes: only
/// the temporary archives under root A are hit after registration; other tempdirs and sibling
/// directories with similar string prefixes are not hit. After clearing these, they will no longer
/// be hit either. This ensures that parallel-running use cases without injection do not overwrite
/// the temporary archives created by other use cases.
#[test]
fn unpack_hook_is_scoped_to_registered_data_root() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    // Sibling paths that share the same prefix as path A but differ by one character. It is important to verify the path itself, rather than just the string prefix.
    let sibling_name = format!(
        "{}x",
        first
            .path()
            .file_name()
            .expect("tempdir has a name")
            .to_string_lossy()
    );
    let sibling = first.path().with_file_name(sibling_name);

    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = hits.clone();
    {
        let _registration = lock_test_hooks(&UNPACK_HOOK_LOCK);
        test_hooks::before_unpack::set(
            first.path(),
            Box::new(move |_| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
        );
    }

    test_hooks::before_unpack::run(first.path(), &staged_archive_path(first.path()));
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "登记根下的暂存归档必须命中"
    );
    // Production invocation mode: Another installer uses its own root directory to invoke the `run(B, B archive)` function. Actions taken by A must not trigger any unnecessary processes.
    test_hooks::before_unpack::run(second.path(), &staged_archive_path(second.path()));
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "A 注册期间 run(B, B 归档) 不得触发 A 的动作"
    );
    test_hooks::before_unpack::run(first.path(), &staged_archive_path(second.path()));
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "以 A 根查询 B 的归档也不得命中"
    );
    test_hooks::before_unpack::run(first.path(), &staged_archive_path(&sibling));
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "前缀相近的兄弟目录不得命中"
    );

    test_hooks::before_unpack::clear(first.path());
    test_hooks::before_unpack::run(first.path(), &staged_archive_path(first.path()));
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "撤销后本根也不得再命中"
    );
}

/// RAII guards registered within threads: Whether returning normally or experiencing a panic, these guards only clean up the root object for which they were registered.
///
/// It can be used to replace the manual `clear` at the end of the thread, ensuring that if a thread
/// fails midway, the action will not be left to subsequent use cases. The main thread has its own
/// fallback mechanism for cleanup, but it will not be considered as evidence that the thread has
/// completed the cleanup.
struct ThreadRootGuard {
    root: std::path::PathBuf,
}
impl Drop for ThreadRootGuard {
    fn drop(&mut self) {
        let _registration = lock_test_hooks(&UNPACK_HOOK_LOCK);
        test_hooks::before_unpack::clear(&self.root);
    }
}

/// When both real temporary roots attempt to register their respective actions, the concurrent calls only hit each individual action respectively. Clearing one of them does not affect the other.
///
/// Synchronize the exclusive reception endpoint `mpsc::recv_timeout` for each thread in three steps
/// (register both ends → query both ends → clean up A). This replaces the sleep mechanism. If the
/// other end experiences a panic or a timeout, it will only cause the waiting side to fail within a
/// limited time, and the test process will not be permanently suspended. Each thread uses RAII to
/// clean up its own roots. The main thread first collects the join results and performs the
/// fallback cleanup, followed by the assertion.
#[test]
fn unpack_hook_isolates_concurrent_registrations_per_root() {
    use std::sync::mpsc;
    use std::time::Duration;

    /// It represents the phase of progress between two threads. Each thread has its own receiver, preventing the need for shared receivers.
    #[derive(Clone, Copy, Debug)]
    enum Stage {
        Registered,
        Queried,
    }

    // Limited waiting is used only to prevent threads from dying due to mutual interference. The normal process is advanced immediately by the peer’s signals, without any reliance on time duration.
    const SIGNAL_TIMEOUT: Duration = Duration::from_secs(10);

    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let first_root = first.path().to_path_buf();
    let second_root = second.path().to_path_buf();
    let first_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let second_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // There is one channel in each of the two directions: for A, there are read-only operations like to_a and write-only operations like to_b; for B, it's the opposite. The cleared operation only flows from A to B.
    let (to_a_tx, to_a_rx) = mpsc::channel::<Stage>();
    let (to_b_tx, to_b_rx) = mpsc::channel::<Stage>();
    let (cleared_tx, cleared_rx) = mpsc::channel::<()>();

    // Thread A: Register A → Notify B → Wait for B to register → Check A/A and A/B → Notify B →
    // Wait for B to complete the check → Clean up A (fallback) → Notify B that it has been cleaned
    // up.
    let thread_a = {
        let root = first_root.clone();
        let other = second_root.clone();
        let hits = first_hits.clone();
        // The sender directly moves into the thread or main thread without leaving any copies
        // behind. If A panes in advance, the receiver of B will be disconnected immediately,
        // instead of waiting for the timeout to occur.
        std::thread::spawn(move || {
            {
                let _registration = lock_test_hooks(&UNPACK_HOOK_LOCK);
                test_hooks::before_unpack::set(
                    &root,
                    Box::new(move |_| {
                        hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }),
                );
            }
            let guard = ThreadRootGuard { root: root.clone() };
            to_b_tx.send(Stage::Registered).expect("通知 B 登记");
            assert!(
                matches!(to_a_rx.recv_timeout(SIGNAL_TIMEOUT), Ok(Stage::Registered)),
                "应等到 B 完成登记"
            );
            test_hooks::before_unpack::run(&root, &staged_archive_path(&root));
            // Using the root node for querying other archives: This action cannot successfully execute.
            test_hooks::before_unpack::run(&root, &staged_archive_path(&other));
            to_b_tx.send(Stage::Queried).expect("通知 B 查询完成");
            assert!(
                matches!(to_a_rx.recv_timeout(SIGNAL_TIMEOUT), Ok(Stage::Queried)),
                "应等到 B 查询完成"
            );
            // Only the root node needs to be cleaned; the actions of the other nodes must remain effective. (Similarly, guards also only clean the root node.)
            {
                let _registration = lock_test_hooks(&UNPACK_HOOK_LOCK);
                test_hooks::before_unpack::clear(&root);
            }
            cleared_tx.send(()).expect("通知 B 已清理");
            drop(guard);
        })
    };

    // Thread B: Register with B → Notify A → Wait for A to register → Check whether B/B and B/A are
    // registered → Notify A again → Wait for A to complete the checking process → Wait for A to
    // clean up the resources → Only then, after A has cleaned up, check again whether B/B and A/A
    // are registered → Then exit. The guardian is responsible for cleaning up resources related to
    // B.
    let thread_b = {
        let root = second_root.clone();
        let other = first_root.clone();
        let hits = second_hits.clone();
        std::thread::spawn(move || {
            {
                let _registration = lock_test_hooks(&UNPACK_HOOK_LOCK);
                test_hooks::before_unpack::set(
                    &root,
                    Box::new(move |_| {
                        hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }),
                );
            }
            let _guard = ThreadRootGuard { root: root.clone() };
            to_a_tx.send(Stage::Registered).expect("通知 A 登记");
            assert!(
                matches!(to_b_rx.recv_timeout(SIGNAL_TIMEOUT), Ok(Stage::Registered)),
                "应等到 A 完成登记"
            );
            test_hooks::before_unpack::run(&root, &staged_archive_path(&root));
            // Using the root node for querying other archives: This action cannot successfully execute.
            test_hooks::before_unpack::run(&root, &staged_archive_path(&other));
            to_a_tx.send(Stage::Queried).expect("通知 A 查询完成");
            assert!(
                matches!(to_b_rx.recv_timeout(SIGNAL_TIMEOUT), Ok(Stage::Queried)),
                "应等到 A 查询完成"
            );
            // Wait for A to complete the cleanup. If the connection is disconnected or the timeout occurs, it will fail within a limited time, and there will be no permanent waiting.
            cleared_rx
                .recv_timeout(SIGNAL_TIMEOUT)
                .expect("应等到 A 完成清理");
            // A has been cleared: B’s actions still need to be successful. Additionally, any queries directed at A’s archives should not result in any successes.
            test_hooks::before_unpack::run(&root, &staged_archive_path(&root));
            test_hooks::before_unpack::run(&other, &staged_archive_path(&other));
        })
    };

    // First, collect the join results and clean them up. Then make the assertion: in case of failure, the cleaning process will not be skipped, and it will not be mistakenly considered as completed after cleaning.
    let result_a = thread_a.join();
    let result_b = thread_b.join();
    test_hooks::before_unpack::clear(&first_root);
    test_hooks::before_unpack::clear(&second_root);
    result_a.expect("第一个根的动作线程不应 panic");
    result_b.expect("第二个根的动作线程不应 panic");

    // A is hit only once during the concurrent query phase; B is hit once during both the concurrent query phase and after A has been cleared.
    assert_eq!(
        first_hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "第一个根只应命中自己的动作一次，清理后不得再命中"
    );
    assert_eq!(
        second_hits.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "清理第一个根不得影响第二个根的动作"
    );

    // Both threads have been cleaned up, and neither root node is still accessible anymore.
    test_hooks::before_unpack::run(&first_root, &staged_archive_path(&first_root));
    test_hooks::before_unpack::run(&second_root, &staged_archive_path(&second_root));
    assert_eq!(
        first_hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "线程清理后第一个根不得再命中"
    );
    assert_eq!(
        second_hits.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "线程清理后第二个根不得再命中"
    );
}

/// The assertion indicates that the failed installation did not generate any status or residual
/// data: no queuing, no release, no remaining data after _incoming, and the slots grouped by ID do
/// not exist.
fn assert_no_state_or_staging_left(fixture: &FlowFixture) {
    let state = fixture.store.load().unwrap().state;
    assert!(state.enabled.is_empty());
    assert!(
        !layout::pending_package_directory(
            fixture.root.path(),
            &PluginId::parse("acme.notes").unwrap()
        )
        .exists()
    );
    assert!(
        !layout::pending_package_directory(
            fixture.root.path(),
            &PluginId::parse("acme.other").unwrap()
        )
        .exists()
    );
    let staging = layout::staging_root(fixture.root.path());
    if staging.exists() {
        assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0);
    }
}

/// Market installation: After the download is completed, any temporary packages that have been
/// replaced during the decompression process must be rejected by the comparison function. The
/// expected content comes from the selected assets in the directory, and it is processed
/// simultaneously with the actual decompressed data. The replaced packages are not added to the
/// queue, nor are they released, and no temporary files are left behind after the decompression
/// process.
#[tokio::test]
async fn catalog_install_rejects_package_swapped_before_unpack() {
    let root = tempfile::tempdir().unwrap();
    let config = test_support::TestConfigurationStore::initialize(root.path()).unwrap();
    let store = PluginStore::new(config.storage_coordinator()).unwrap();
    let settings = Arc::new(PluginSettingsService::new(
        Arc::new(config.clone()),
        Arc::new(config.clone()),
        Arc::new(test_support::TestVaultStore::open(
            config.storage_coordinator(),
        )),
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let original = package("1.0.0");
    let sha = kerminal_storage::encode_lower_hex(&Sha256::digest(&original));
    let asset = serde_json::json!({"platform":"any","url":format!("http://{address}/a.kplugin"),"size":original.len(),"sha256":sha});
    let raw = serde_json::json!({"schema":1,"source_id":"fixture","sequence":1,"plugins":[{"id":"acme.notes","name":{"en":"Notes"},"description":{"en":"Notes"},"publisher":"acme","categories":[],"repository":"https://github.com/acme/notes","permissions":[],"versions":[{"version":"1.0.0","api":"^1.0","published_at":"2026-01-01T00:00:00Z","assets":[asset]}]}]}).to_string();
    let mut routes = BTreeMap::new();
    routes.insert("/catalog.json".to_string(), raw.into_bytes());
    routes.insert("/a.kplugin".to_string(), original.clone());
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            while !bytes.ends_with(b"\r\n\r\n") {
                let mut part = [0u8; 1024];
                let n = stream.read(&mut part).await.unwrap();
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&part[..n]);
            }
            let request = String::from_utf8_lossy(&bytes);
            let path = request.split_whitespace().nth(1).unwrap_or("");
            let body = routes.get(path).expect("known route");
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            stream.write_all(body).await.unwrap();
        }
    });
    let catalog = Arc::new(CatalogClient::testing(
        config.storage_coordinator(),
        format!("http://{address}/catalog.json"),
        String::new(),
    ));
    catalog.refresh(CancellationToken::new()).await.unwrap();
    let identity = catalog
        .cached_verified()
        .await
        .unwrap()
        .expect("目录缓存存在")
        .snapshot
        .identity;
    let installer = PackageInstaller::new(
        store.clone(),
        catalog,
        settings,
        "1.0.0".into(),
        Platform::current().unwrap(),
    );
    let fixture = FlowFixture {
        root,
        store,
        installer,
    };
    // The replaced package is a valid archive, but it does not exist in the directory. Therefore, the comparison of the extracted file’s contents must fail.
    let _hook = swap_stage_archive_before_unpack(&fixture, package_other_version("9.9.9"));
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = fixture
        .installer
        .install_catalog(
            CatalogSelection {
                id: PluginId::parse("acme.notes").unwrap(),
                version: PluginVersion::parse("1.0.0").unwrap(),
                platform: Platform::Any,
                identity: identity.clone(),
            },
            progress,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    drop(_hook);
    server.abort();
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    assert_no_state_or_staging_left(&fixture);
}

/// After confirmation, the directory will be updated to the new sequence. The installer must ensure
/// that any frozen old identities are rejected before the download process begins. If the operation
/// fails, no asset requests will be initiated, and neither temporary storage nor incoming materials
/// will be retained.
#[tokio::test]
async fn catalog_install_rejects_refreshed_identity_before_download() {
    let root = tempfile::tempdir().unwrap();
    let config = test_support::TestConfigurationStore::initialize(root.path()).unwrap();
    let store = PluginStore::new(config.storage_coordinator()).unwrap();
    let settings = Arc::new(PluginSettingsService::new(
        Arc::new(config.clone()),
        Arc::new(config.clone()),
        Arc::new(test_support::TestVaultStore::open(
            config.storage_coordinator(),
        )),
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let bytes = package("1.0.0");
    let sha = kerminal_storage::encode_lower_hex(&Sha256::digest(&bytes));
    let asset = serde_json::json!({"platform":"any","url":format!("http://{address}/a.kplugin"),"size":bytes.len(),"sha256":sha});
    let raw1 = serde_json::json!({"schema":1,"source_id":"fixture","sequence":1,"plugins":[{"id":"acme.notes","name":{"en":"Notes"},"description":{"en":"Notes"},"publisher":"acme","categories":[],"repository":"https://github.com/acme/notes","permissions":[],"versions":[{"version":"1.0.0","api":"^1.0","published_at":"2026-01-01T00:00:00Z","assets":[asset]}]}]}).to_string();
    let raw2 = serde_json::json!({"schema":1,"source_id":"fixture","sequence":2,"plugins":[{"id":"acme.notes","name":{"en":"Notes"},"description":{"en":"Notes v2"},"publisher":"acme","categories":[],"repository":"https://github.com/acme/notes","permissions":[],"versions":[{"version":"1.0.0","api":"^1.0","published_at":"2026-01-01T00:00:00Z","assets":[asset]}]}]}).to_string();
    let routes = Arc::new(Mutex::new(BTreeMap::new()));
    {
        let mut routes = routes.lock().unwrap();
        routes.insert("/catalog.json".to_string(), raw1.into_bytes());
        routes.insert("/a.kplugin".to_string(), bytes.clone());
    }
    let asset_requests = Arc::new(AtomicUsize::new(0));
    let server = {
        let routes = routes.clone();
        let asset_requests = asset_requests.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut part = [0u8; 1024];
                    let n = stream.read(&mut part).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&part[..n]);
                }
                let request = String::from_utf8_lossy(&request);
                let path = request.split_whitespace().nth(1).unwrap_or("");
                if path == "/a.kplugin" {
                    asset_requests.fetch_add(1, Ordering::SeqCst);
                }
                let body = {
                    let routes = routes.lock().unwrap();
                    routes.get(path).cloned().expect("known route")
                };
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                stream.write_all(&body).await.unwrap();
            }
        })
    };
    let catalog = Arc::new(CatalogClient::testing(
        config.storage_coordinator(),
        format!("http://{address}/catalog.json"),
        String::new(),
    ));
    catalog.refresh(CancellationToken::new()).await.unwrap();
    let identity = catalog
        .cached_verified()
        .await
        .unwrap()
        .expect("目录缓存存在")
        .snapshot
        .identity;
    // The same data was refreshed to sequence 2. The installation options still freeze at the identities from sequence 1.
    {
        let mut routes = routes.lock().unwrap();
        routes.insert("/catalog.json".to_string(), raw2.into_bytes());
    }
    catalog.refresh(CancellationToken::new()).await.unwrap();
    let refreshed = catalog
        .cached_verified()
        .await
        .unwrap()
        .expect("刷新后缓存存在")
        .snapshot
        .identity;
    assert_ne!(identity, refreshed);
    let installer = PackageInstaller::new(
        store.clone(),
        catalog,
        settings,
        "1.0.0".into(),
        Platform::current().unwrap(),
    );
    let fixture = FlowFixture {
        root,
        store,
        installer,
    };
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = fixture
        .installer
        .install_catalog(
            CatalogSelection {
                id: PluginId::parse("acme.notes").unwrap(),
                version: PluginVersion::parse("1.0.0").unwrap(),
                platform: Platform::Any,
                identity: identity.clone(),
            },
            progress,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    server.abort();
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(
        asset_requests.load(Ordering::SeqCst),
        0,
        "身份冲突必须在下载前拒绝"
    );
    assert_no_state_or_staging_left(&fixture);
}

/// Local installation confirmation: The summary of the pre-checking process is linked to the actual
/// extracted files. After confirmation, the temporary storage package should be replaced without
/// allowing it to enter the processing state. Failure categories, store/pending status, and related
/// cleanup operations follow the same semantics as those in the market framework.
#[tokio::test]
async fn local_install_rejects_package_swapped_after_inspection() {
    let fixture = flow_fixture();
    let original = package("1.0.0");
    let path = fixture.root.path().join("local.kplugin");
    std::fs::write(&path, &original).unwrap();
    let inspection = fixture
        .installer
        .inspect_file(path.clone(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(inspection.size, original.len() as u64);
    assert_eq!(
        inspection.sha256,
        kerminal_storage::encode_lower_hex(&Sha256::digest(&original))
    );
    let _hook = swap_stage_archive_before_unpack(&fixture, package_other_version("9.9.9"));
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = fixture
        .installer
        .install_file(path, inspection, progress, CancellationToken::new())
        .await
        .unwrap_err();
    drop(_hook);
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    assert_no_state_or_staging_left(&fixture);
}

/// Local pre-check: The replacement package, which is stored for archiving purposes after the
/// summary observation but before decompression, must cause the pre-check to fail. The size and
/// summary returned by the pre-check will always match those displayed in the list (including
/// details about the package’s identity and version). There is no situation where “Package A is
/// listed with a summary corresponding to Package B” occurs.
#[tokio::test]
async fn inspect_file_binds_displayed_digest_to_actual_unpack_stream() {
    let fixture = flow_fixture();
    let path = fixture.root.path().join("local.kplugin");
    std::fs::write(&path, package("1.0.0")).unwrap();
    let _hook = swap_stage_archive_before_unpack(&fixture, package_other_version("9.9.9"));
    let error = fixture
        .installer
        .inspect_file(path, CancellationToken::new())
        .await
        .unwrap_err();
    drop(_hook);
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    // The pre-checking mode is read-only and does not support writing. No temporary storage of data is also required.
    assert_no_state_or_staging_left(&fixture);
}

/// Forwarding path: The injection point is triggered at the actual time, but does not change the
/// content. Decompression proceeds as usual, and the complete package is successfully added to the
/// queue. It can be proven that rejects are only issued due to issues with the digest binding, not
/// directly related to the injection mechanism itself. After successful submission, no warnings are
/// issued during cleanup.
#[tokio::test]
async fn local_install_succeeds_with_verified_expectation_binding() {
    let fixture = flow_fixture();
    let original = package("1.0.0");
    let path = fixture.root.path().join("local.kplugin");
    std::fs::write(&path, &original).unwrap();
    let inspection = fixture
        .installer
        .inspect_file(path.clone(), CancellationToken::new())
        .await
        .unwrap();
    let _hook = touch_stage_archive_before_unpack(&fixture);
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let receipt = fixture
        .installer
        .install_file(path, inspection, progress, CancellationToken::new())
        .await
        .unwrap();
    drop(_hook);
    assert!(receipt.restart_required);
    assert!(receipt.cleanup_warning.is_none());
    let overview = fixture.installer.overview().await.unwrap();
    let id = PluginId::parse("acme.notes").unwrap();
    assert!(matches!(
        overview.pending.get(&id),
        Some(PendingPluginOperation::Install { version: Some(to) })
            if to == &PluginVersion::parse("1.0.0").unwrap()
    ));
    assert!(layout::pending_package_directory(fixture.root.path(), &id).is_dir());
    let staging = layout::staging_root(fixture.root.path());
    if staging.exists() {
        assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0);
    }
}

/// Summary: Before the observation, the source file is replaced as a whole package. The content
/// detected during the pre-check corresponds to the replaced content. The displayed size, summary,
/// and identity must accurately reflect the actual package. Therefore, the pre-check information
/// will not be outdated snapshot data.
#[tokio::test]
async fn inspect_file_reports_current_content_of_source_package() {
    let fixture = flow_fixture();
    let path = fixture.root.path().join("local.kplugin");
    std::fs::write(&path, package("1.0.0")).unwrap();
    let replaced = package_other_version("9.9.9");
    std::fs::write(&path, &replaced).unwrap();
    let inspection = fixture
        .installer
        .inspect_file(path, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        inspection.sha256,
        kerminal_storage::encode_lower_hex(&Sha256::digest(&replaced))
    );
    assert_eq!(inspection.size, replaced.len() as u64);
    assert_eq!(
        inspection.id,
        PluginId::parse("acme.other").unwrap(),
        "预检展示的身份必须来自实际解压流对应的包"
    );
}

/// After the pre-check confirms everything is correct, the source file is added to the installation
/// process. The installation process will verify the actual extracted files against the confirmed
/// values. Any files that exceed the predefined size limit will be rejected immediately, ensuring
/// that additional files cannot be mixed in with the installed files.
#[tokio::test]
async fn install_file_rejects_source_grown_after_inspection() {
    let fixture = flow_fixture();
    let original = package("1.0.0");
    let path = fixture.root.path().join("local.kplugin");
    std::fs::write(&path, &original).unwrap();
    let inspection = fixture
        .installer
        .inspect_file(path.clone(), CancellationToken::new())
        .await
        .unwrap();
    let mut grown = original;
    grown.extend_from_slice(b"appended-after-inspection");
    std::fs::write(&path, &grown).unwrap();
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = fixture
        .installer
        .install_file(path, inspection, progress, CancellationToken::new())
        .await
        .unwrap_err();
    // When the actual amount of data exceeds the expected limit by 1, the decompression process fails immediately. This constitutes a data error.
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    assert_no_state_or_staging_left(&fixture);
}

/// The third-party pre-check is rejected by the official namespace rules first; identity verification remains the second line of defense during the submission process.
#[tokio::test]
async fn inspect_file_rejects_builtin_namespace_package() {
    let (root, _store, installer) = bare_installer();
    let path = root.path().join("reserved.kplugin");
    std::fs::write(&path, package_with_id("kerminal.core", "1.0.0")).unwrap();
    let error = installer
        .inspect_file(path, CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Infrastructure);
    assert!(
        !layout::pending_package_directory(root.path(), &PluginId::parse("kerminal.core").unwrap())
            .exists()
    );
}

/// Even if the results of the pre-check are manipulated to fake positive outcomes, the submission
/// phase still needs to be rejected before any temporary storage is performed. Additionally, the
/// exclusive temporary directory used during this process must be cleared thoroughly, so that no
/// remnants remain that could be mistaken for valid entries in future runs.
#[tokio::test]
async fn install_file_rejects_forged_builtin_namespace_before_commit() {
    let (root, store, installer) = bare_installer();
    let path = root.path().join("reserved.kplugin");
    let bytes = package_with_id("kerminal.core", "1.0.0");
    std::fs::write(&path, &bytes).unwrap();
    let id = PluginId::parse("kerminal.core").unwrap();
    let inspection = LocalPackageInspection {
        id: id.clone(),
        version: PluginVersion::parse("1.0.0").unwrap(),
        name: BTreeMap::new(),
        permissions: Vec::new(),
        size: bytes.len() as u64,
        sha256: kerminal_storage::encode_lower_hex(&Sha256::digest(&bytes)),
    };
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = installer
        .install_file(path, inspection, progress, CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Infrastructure);
    assert!(store.load().unwrap().state.enabled.is_empty());
    assert!(!root.path().join("plugins/kerminal.core").exists());
    assert!(!layout::pending_package_directory(root.path(), &id).exists());
    let staging = layout::staging_root(root.path());
    if staging.exists() {
        assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0);
    }
}

/// It has been confirmed that this entry point serves only external requests. Identities must be rejected before they can be read from the directory.
#[tokio::test]
async fn confirm_drop_in_rejects_reserved_identity() {
    let (_root, store, installer) = bare_installer();
    let before = store.load().unwrap().state;
    let error = installer
        .confirm_drop_in(
            PluginId::parse("kerminal.core").unwrap(),
            "bad-fingerprint".into(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    assert_eq!(store.load().unwrap().state, before);
}

/// The identity should not be used to start, stop, or unmount as an external plugin; unknown plugins remain as "NotFound".
#[tokio::test]
async fn reserved_identity_changes_are_rejected_and_unknown_is_not_found() {
    let (_root, store, installer) = bare_installer();
    let ssh = PluginId::parse("kerminal.ssh").unwrap();
    let before = store.load().unwrap().state;

    for change in [
        ExtensionChange::Enable(ssh.clone()),
        ExtensionChange::Disable(ssh.clone()),
        ExtensionChange::Uninstall(ssh.clone()),
        ExtensionChange::RemoveMissingRecord(ssh),
    ] {
        let error = installer.change(change).await.unwrap_err();
        assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    }
    assert_eq!(store.load().unwrap().state, before);

    let unknown = PluginId::parse("acme.unknown").unwrap();
    let error = installer
        .change(ExtensionChange::Enable(unknown))
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::NotFound);
}

/// During the submission phase, even after unpacking and complete verification, the independent
/// identity gate still exists. Even if the official directory package passes the namespace rules,
/// the built-in identity cannot be installed as an external plugin, and no `.pending/` slot will be
/// generated.
#[test]
fn prepare_rejects_reserved_identity_before_staging_move() {
    let (root, store, installer) = bare_installer();
    let operation_id = uuid::Uuid::new_v4().to_string();
    let directory = layout::staging_root(root.path()).join(&operation_id);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("pkg.kplugin"),
        package_with_id("kerminal.core", "1.0.0"),
    )
    .unwrap();
    let stage = Stage {
        directory: directory.clone(),
        operation_id,
    };
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let (size, digest_hex) = file_digest(&stage.archive(), &CancellationToken::new()).unwrap();
    let verified = archive::ArchiveExpectation {
        size,
        sha256: digest_hex,
    };
    let selection = CatalogSelection {
        id: PluginId::parse("kerminal.core").unwrap(),
        version: PluginVersion::parse("1.0.0").unwrap(),
        platform: Platform::Any,
        identity: CatalogIdentity::new("official", 1, "0".repeat(64))
            .with_source_url(DEFAULT_PLUGIN_CATALOG_URL),
    };
    let error = installer
        .prepare_and_commit(
            &stage,
            PluginSource::Official,
            Some((&selection, "^1.0")),
            &verified,
            &progress,
            &CancellationToken::new(),
        )
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    assert_eq!(error.to_string(), "插件身份与内置单元冲突");
    assert!(store.load().unwrap().state.enabled.is_empty());
    assert!(!root.path().join("plugins/kerminal.core").exists());
    assert!(
        !layout::pending_package_directory(root.path(), &PluginId::parse("kerminal.core").unwrap())
            .exists()
    );
    assert!(directory.join("package").exists());
    stage.cleanup().unwrap();
}

/// Even if the custom directory uses the same source as the official ones, it still cannot be verified through the inventory system and installed using the official namespace.
#[test]
fn custom_source_cannot_install_official_namespace_package() {
    let (root, store, installer) = bare_installer();
    let operation_id = uuid::Uuid::new_v4().to_string();
    let directory = layout::staging_root(root.path()).join(&operation_id);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("pkg.kplugin"),
        package_with_id("kerminal.core", "1.0.0"),
    )
    .unwrap();
    let stage = Stage {
        directory,
        operation_id,
    };
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let (size, digest_hex) = file_digest(&stage.archive(), &CancellationToken::new()).unwrap();
    let verified = archive::ArchiveExpectation {
        size,
        sha256: digest_hex,
    };
    let selection = CatalogSelection {
        id: PluginId::parse("kerminal.core").unwrap(),
        version: PluginVersion::parse("1.0.0").unwrap(),
        platform: Platform::Any,
        identity: CatalogIdentity::new("fixture", 1, "0".repeat(64))
            .with_source_url("http://127.0.0.1:8080/catalog.json"),
    };
    let error = installer
        .prepare_and_commit(
            &stage,
            PluginSource::Official,
            Some((&selection, "^1.0")),
            &verified,
            &progress,
            &CancellationToken::new(),
        )
        .unwrap_err();
    assert_eq!(error.to_string(), "插件包校验失败");
    assert!(store.load().unwrap().state.enabled.is_empty());
    assert!(!root.path().join("plugins/kerminal.core").exists());
    assert!(
        !layout::pending_package_directory(root.path(), &PluginId::parse("kerminal.core").unwrap())
            .exists()
    );
    stage.cleanup().unwrap();
}

/// Error message: "OutcomeUnknown" during directory synchronization. The actual error should be
/// "CommitUnknown": The installer must continue processing the installation as if the directory has
/// been moved. Once the installation is successful, the result will be stored in the
/// `.pending/<id>` queue.
#[tokio::test]
async fn install_succeeds_when_directory_sync_outcome_is_unknown() {
    let fixture = flow_fixture();
    let path = fixture.root.path().join("local.kplugin");
    std::fs::write(&path, package("1.0.0")).unwrap();
    let inspection = fixture
        .installer
        .inspect_file(path.clone(), CancellationToken::new())
        .await
        .unwrap();
    let _hook = force_unknown_after_staging_move(&fixture);
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let receipt = fixture
        .installer
        .install_file(path, inspection, progress, CancellationToken::new())
        .await
        .unwrap();
    drop(_hook);
    assert!(receipt.restart_required);
    assert!(receipt.cleanup_warning.is_none());
    let id = PluginId::parse("acme.notes").unwrap();
    let overview = fixture.installer.overview().await.unwrap();
    assert!(matches!(
        overview.pending.get(&id),
        Some(PendingPluginOperation::Install { version: Some(to) })
            if to == &PluginVersion::parse("1.0.0").unwrap()
    ));
    assert!(layout::pending_package_directory(fixture.root.path(), &id).is_dir());
}

/// After the name change is successful, cancel it (triggering simultaneously when returning from mobile): Installation failed. Reclaim the path `.pending/<id>` and the temporary directory.
#[tokio::test]
async fn cancel_after_move_reclaims_pending_and_staging() {
    let fixture = flow_fixture();
    let path = fixture.root.path().join("local.kplugin");
    std::fs::write(&path, package("1.0.0")).unwrap();
    let inspection = fixture
        .installer
        .inspect_file(path.clone(), CancellationToken::new())
        .await
        .unwrap();
    let cancellation = CancellationToken::new();
    let root = fixture.store.root().to_path_buf();
    let cancel = cancellation.clone();
    let guard = {
        let _registration = lock_test_hooks(&UNPACK_HOOK_LOCK);
        test_hooks::after_move::set(
            &root,
            Box::new(move |result: &mut Result<(), LayoutError>| {
                if result.is_ok() {
                    cancel.cancel();
                }
            }),
        );
        AfterMoveHookGuard { root }
    };
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = fixture
        .installer
        .install_file(path, inspection, progress, cancellation)
        .await
        .unwrap_err();
    drop(guard);
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    let id = PluginId::parse("acme.notes").unwrap();
    assert!(!layout::pending_package_directory(fixture.root.path(), &id).exists());
    let staging = layout::staging_root(fixture.root.path());
    if staging.exists() {
        assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0);
    }
}

/// The injection operation should not cause any registry locks or panics. After a panic occurs,
/// other threads’ registration, hit counts, and cleanup processes (including the use of RAII-based
/// guards for resource management) must continue to function normally. The testing process should
/// not be disrupted by a single failed operation.
#[test]
fn hook_action_panic_does_not_poison_registry_lock() {
    let poisoned = tempfile::tempdir().unwrap();
    // 1) Actions performed outside the lock trigger a panic condition. The caller of the “run”
    // function handles this situation according to their own semantics. It can be proven that the
    // panic condition is propagated, but it does not cause any damage to the lock registry (after
    // unwinding, the lock remains intact).
    test_hooks::before_unpack::set(
        poisoned.path(),
        Box::new(|_: &std::path::Path| panic!("注入动作本身失败")),
    );
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        test_hooks::before_unpack::run(poisoned.path(), &staged_archive_path(poisoned.path()));
    }));
    assert!(panicked.is_err(), "动作 panic 应如实传播给调用方");
    test_hooks::before_unpack::clear(poisoned.path());

    // 2) After the panic event, all parallel threads are properly registered, hit, and cleaned up. The “guard Drop” mechanism also operates without any failures due to poisoning issues.
    let healthy = tempfile::tempdir().unwrap();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = hits.clone();
    let root = healthy.path().to_path_buf();
    let handle = std::thread::spawn(move || {
        {
            let _registration = lock_test_hooks(&UNPACK_HOOK_LOCK);
            test_hooks::before_unpack::set(
                &root,
                Box::new(move |_| {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }),
            );
        }
        let guard = ThreadRootGuard { root: root.clone() };
        test_hooks::before_unpack::run(&root, &staged_archive_path(&root));
        {
            let _registration = lock_test_hooks(&UNPACK_HOOK_LOCK);
            test_hooks::before_unpack::clear(&root);
        }
        drop(guard);
    });
    handle
        .join()
        .expect("panic 后并行登记/清理线程必须正常完成");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "panic 后其他根的动作必须照常命中一次"
    );
    // After being guarded and explicitly cleaned up, they no longer trigger any events.
    test_hooks::before_unpack::run(healthy.path(), &staged_archive_path(healthy.path()));
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// When scanning `plugins/data/<id>`, only those valid, non-reserved directories that are not
/// listed in `installed` will be included in `orphan_data`. Additionally, it will be ensured that
/// the `dev-reload.json` control file is not misidentified as a plugin by `overview` or
/// `inspect_drop_ins`.
///
/// @author kongweiguang
#[tokio::test]
async fn overview_collects_orphan_data_and_ignores_dev_reload_control_files() {
    let fixture = drop_in_fixture("1.0.0");
    fixture
        .store
        .begin_startup(&fixture.validator, false)
        .unwrap();

    // Data directories where plugins have been installed are not considered “orphaned” data directories. Data directories where plugins have not been installed, however, are marked as “orphan_data”. Files with invalid names, or those that still retain their original status, are skipped during the processing step.
    let data_root = fixture.root.path().join("plugins/data");
    std::fs::create_dir_all(data_root.join("acme.notes")).unwrap();
    std::fs::write(data_root.join("acme.notes/state.json"), b"{}").unwrap();
    std::fs::create_dir_all(data_root.join("acme.orphan")).unwrap();
    std::fs::write(data_root.join("acme.orphan/state.json"), b"{}").unwrap();
    std::fs::create_dir_all(data_root.join("kerminal.core")).unwrap();
    std::fs::create_dir_all(data_root.join("not-a-plugin-id")).unwrap();
    std::fs::write(data_root.join("acme.file"), b"not-a-dir").unwrap();

    // The dev-reload command ensures that the files are not identified as corrupted or invalid.
    std::fs::write(fixture.root.path().join("plugins/dev-reload.json"), b"{}").unwrap();
    std::fs::write(
        fixture.root.path().join("plugins/dev-reload-result.json"),
        b"{}",
    )
    .unwrap();

    let overview = fixture.installer.overview().await.unwrap();
    let orphan_id = PluginId::parse("acme.orphan").unwrap();
    assert_eq!(overview.orphan_data, BTreeSet::from([orphan_id.clone()]));
    assert!(!overview.installed.contains_key(&orphan_id));
    assert!(
        !overview
            .installed
            .contains_key(&PluginId::parse("dev-reload.json").unwrap())
    );
    let drop_ins = fixture
        .installer
        .inspect_drop_ins(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        drop_ins
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>(),
        vec!["acme.notes"],
        "未确认 drop-in 应保留可见，且 dev-reload 控制文件不得混入"
    );

    // Orphan data can be explicitly deleted and will no longer appear in the next overview.
    fixture.installer.delete_data(orphan_id).await.unwrap();
    let after = fixture.installer.overview().await.unwrap();
    assert!(after.orphan_data.is_empty());
}

struct StubProcessStates {
    states: Mutex<BTreeMap<PluginId, kerminal_core::model::plugins::PluginRuntimeState>>,
    events: tokio::sync::broadcast::Sender<kerminal_core::plugin_ports::PluginProcessMessage>,
}

#[async_trait]
impl PluginProcessPort for StubProcessStates {
    fn register_host_router(
        &self,
        _: std::sync::Weak<dyn kerminal_core::plugin_ports::PluginHostRouter>,
    ) -> AppResult<()> {
        Ok(())
    }
    fn state(
        &self,
        plugin: &PluginId,
    ) -> AppResult<kerminal_core::model::plugins::PluginRuntimeState> {
        self.states
            .lock()
            .unwrap()
            .get(plugin)
            .cloned()
            .ok_or_else(|| AppError::not_found("进程不存在"))
    }
    async fn activate(&self, _: &PluginId, _: std::time::Instant) -> AppResult<u64> {
        Ok(1)
    }
    async fn call(
        &self,
        _: &PluginId,
        _: u64,
        _: &str,
        _: serde_json::Value,
        _: std::time::Instant,
        _: CancellationToken,
    ) -> AppResult<serde_json::Value> {
        Ok(serde_json::json!({}))
    }
    async fn notify(
        &self,
        _: &PluginId,
        _: u64,
        _: &str,
        _: serde_json::Value,
        _: std::time::Instant,
    ) -> AppResult<()> {
        Ok(())
    }
    fn subscribe(
        &self,
    ) -> tokio::sync::broadcast::Receiver<kerminal_core::plugin_ports::PluginProcessMessage> {
        self.events.subscribe()
    }
    async fn shutdown_until(&self, _: std::time::Instant) -> AppResult<()> {
        Ok(())
    }
}

/// Data deletion is prohibited while there are still active Sidecar/OneShot processes running in `enabled = true` mode. This prevents Windows `cwd` locks or dirty writes from occurring.
///
/// @author kongweiguang
#[tokio::test]
async fn delete_data_blocks_enabled_or_active_sidecar_and_oneshot_plugins() {
    use kerminal_core::model::plugins::PluginRuntimeState;

    let (root, store, installer) = bare_installer();
    let sidecar_id = PluginId::parse("acme.sidecar").unwrap();
    let oneshot_id = PluginId::parse("acme.oneshot").unwrap();
    let (tx, _) = tokio::sync::broadcast::channel(8);
    let process = Arc::new(StubProcessStates {
        states: Mutex::new(BTreeMap::from([
            (
                sidecar_id.clone(),
                PluginRuntimeState::Ready { generation: 1 },
            ),
            (
                oneshot_id.clone(),
                PluginRuntimeState::Ready { generation: 0 },
            ),
        ])),
        events: tx,
    });
    let installer = installer.with_process_port(process.clone());

    for id in [&sidecar_id, &oneshot_id] {
        let dir = root.path().join("plugins/data").join(id.as_str());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("keep.txt"), b"important").unwrap();
    }

    // 1. If `state.enabled` is still enabled, the request will be rejected directly.
    update_drop_in_state(&store, |state| {
        state.enabled.insert(sidecar_id.clone(), true);
        state.enabled.insert(oneshot_id.clone(), false);
    });
    let enabled_err = installer.delete_data(sidecar_id.clone()).await.unwrap_err();
    assert_eq!(enabled_err.public_code(), PublicErrorCode::Conflict);
    assert!(
        root.path()
            .join("plugins/data/acme.sidecar/keep.txt")
            .exists()
    );

    // 2. Even if the waiting for restart feature is disabled, requests will still be rejected as long as the Sidecar or OneShot process is still active.
    update_drop_in_state(&store, |state| {
        state.enabled.insert(sidecar_id.clone(), false);
    });
    let sidecar_err = installer.delete_data(sidecar_id.clone()).await.unwrap_err();
    assert_eq!(sidecar_err.public_code(), PublicErrorCode::Conflict);
    let oneshot_err = installer.delete_data(oneshot_id.clone()).await.unwrap_err();
    assert_eq!(oneshot_err.public_code(), PublicErrorCode::Conflict);

    // 3. Only after the process has completely terminated (idle) can the data be cleaned up.
    {
        let mut states = process.states.lock().unwrap();
        states.insert(sidecar_id.clone(), PluginRuntimeState::Idle);
        states.insert(oneshot_id.clone(), PluginRuntimeState::Idle);
    }
    installer.delete_data(sidecar_id).await.unwrap();
    installer.delete_data(oneshot_id).await.unwrap();
    assert!(!root.path().join("plugins/data/acme.sidecar").exists());
    assert!(!root.path().join("plugins/data/acme.oneshot").exists());
}

/// Plugins that have the `dev_links` module active cannot be queued for installation or update operations. It is necessary to prompt users to remove the development link before proceeding with the installation/update process.
///
/// @author kongweiguang
#[tokio::test]
async fn install_rejects_plugin_with_active_dev_link() {
    let (root, store, installer) = bare_installer();
    let id = PluginId::parse("acme.notes").unwrap();
    let dev_dir = root.path().join("dev-plugin");
    std::fs::create_dir_all(&dev_dir).unwrap();
    update_drop_in_state(&store, |state| {
        state.dev_links.insert(id.clone(), dev_dir);
    });

    let pkg_path = root.path().join("local.kplugin");
    std::fs::write(&pkg_path, package("1.0.0")).unwrap();
    let inspection = installer
        .inspect_file(pkg_path.clone(), CancellationToken::new())
        .await
        .unwrap();
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    let error = installer
        .install_file(pkg_path, inspection, progress, CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert!(!layout::pending_package_directory(root.path(), &id).exists());
}

/// `overview().orphan_data` takes the union of `plugins/data/` and `settings.toml` with Vault, and
/// subtracts the installed and retained IDs. This ensures that any residual components from pure
/// configuration or pure Vault credential-based uninstallations are detected and cleared after
/// being explicitly specified in `delete_data`.
///
/// @author kongweiguang
#[tokio::test]
async fn overview_discovers_and_cleans_settings_only_and_vault_only_orphan_data() {
    use kerminal_core::model::preferences::ConfigDocumentPath;
    use zeroize::Zeroizing;

    let root = tempfile::tempdir().unwrap();
    let installed_dir = root.path().join("plugins/acme.notes");
    std::fs::create_dir_all(&installed_dir).unwrap();
    std::fs::write(
        installed_dir.join("kerminal-plugin.json"),
        drop_in_manifest("1.0.0"),
    )
    .unwrap();

    let config = test_support::TestConfigurationStore::initialize(root.path()).unwrap();
    let store = PluginStore::new(config.storage_coordinator()).unwrap();
    let vault = Arc::new(test_support::TestVaultStore::open(
        config.storage_coordinator(),
    ));
    let settings = Arc::new(PluginSettingsService::new(
        Arc::new(config.clone()),
        Arc::new(config.clone()),
        vault,
    ));
    let catalog = Arc::new(CatalogClient::testing(
        config.storage_coordinator(),
        "http://127.0.0.1/catalog.json".into(),
        String::new(),
    ));
    let platform = Platform::current().unwrap();
    let installer = PackageInstaller::new(
        store.clone(),
        catalog,
        settings.clone(),
        "1.0.0".into(),
        platform,
    );
    let validator = ProtocolBootValidator {
        host_api: "1.0.0".into(),
        platform,
    };
    store.begin_startup(&validator, false).unwrap();

    let installed_id = PluginId::parse("acme.notes").unwrap();
    let settings_only = PluginId::parse("acme.settings-only").unwrap();
    let vault_only = PluginId::parse("acme.vault-only").unwrap();

    // 1. Add the information about installed plugins, pure configuration-related plugins, and identity sections that remain unmodified (without any plugins/data directories) to the settings.toml file.
    let raw_settings = r#"schema_version = 1

[plugins."acme.notes"]
enabled = true

[plugins."acme.settings-only"]
endpoint = "https://example.invalid"

[plugins."kerminal.core"]
reserved = true
"#;
    config
        .write(ConfigDocumentPath::Settings, raw_settings.to_owned(), None)
        .await
        .unwrap();

    // 2. Write entries for installed plugins and pure credential-related plugins in the Vault (without the plugins/data directory or the settings.toml section).
    settings
        .secret_set(
            &installed_id,
            "api_key",
            Zeroizing::new("installed-secret".into()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    settings
        .secret_set(
            &vault_only,
            "api_key",
            Zeroizing::new("orphan-vault-secret".into()),
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert!(!root.path().join("plugins/data/acme.settings-only").exists());
    assert!(!root.path().join("plugins/data/acme.vault-only").exists());

    // 3. It’s necessary to identify both pure configurations and “Vault-orphans” simultaneously, while eliminating any installed versions of acme.notes, as well as those retained versions of kerminal.core.
    let overview = installer.overview().await.unwrap();
    assert_eq!(
        overview.orphan_data,
        BTreeSet::from([settings_only.clone(), vault_only.clone()])
    );

    // 4. After the explicit deletion of `delete_data`, all purely procedural data and those related to the “Vault orphans” are cleared. As a result, the `overview.orphan_data` field becomes empty, but the plugin data remains intact.
    installer.delete_data(settings_only.clone()).await.unwrap();
    installer.delete_data(vault_only.clone()).await.unwrap();
    let after = installer.overview().await.unwrap();
    assert!(after.orphan_data.is_empty());
    assert_eq!(
        settings
            .secret_get(&installed_id, "api_key", CancellationToken::new())
            .await
            .unwrap()
            .as_deref()
            .map(String::as_str),
        Some("installed-secret")
    );
}

#[tokio::test]
/// In the first startup phase, it is strictly prohibited to secretly register unverified drop-ins
/// in `state.enabled`. Normal Enable operations must be rejected, and drop-ins in OneShot native
/// process format must explicitly indicate their presence via `full-access` markers.
///
/// @author kongweiguang
async fn boot_preserves_unconfirmed_drop_in_and_marks_oneshot_full_access() {
    let root = tempfile::tempdir().unwrap();
    let config = test_support::TestConfigurationStore::initialize(root.path()).unwrap();
    let store = PluginStore::new(config.storage_coordinator()).unwrap();
    let id = PluginId::parse("acme.oneshot-dropin").unwrap();
    let dir = layout::package_directory(root.path(), &id);
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    let platform = Platform::current().unwrap();
    let exe_rel = if cfg!(windows) {
        "bin/plugin.exe"
    } else {
        "bin/plugin"
    };
    std::fs::write(dir.join(exe_rel), b"binary").unwrap();
    let platform_key = serde_json::to_value(platform)
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
    std::fs::write(
        dir.join("kerminal-plugin.json"),
        serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "id": id.as_str(),
            "name": { "en": "Oneshot Drop-in" },
            "version": "1.0.0",
            "api": "^1.0.0",
            "runtime": {
                "kind": "oneshot",
                "main": { platform_key: exe_rel }
            },
            "permissions": [],
            "contributes": {}
        }))
        .unwrap(),
    )
    .unwrap();

    let validator = ProtocolBootValidator {
        host_api: "1.1.0".into(),
        platform,
    };
    let boot = store.begin_startup(&validator, false).unwrap();
    assert_eq!(
        boot.store.state.enabled.get(&id),
        None,
        "启动收敛不得将未确认 drop-in 写入 state.enabled"
    );

    let vault = Arc::new(test_support::TestVaultStore::open(
        config.storage_coordinator(),
    ));
    let settings = Arc::new(PluginSettingsService::new(
        Arc::new(config.clone()),
        Arc::new(config.clone()),
        vault,
    ));
    let catalog = Arc::new(CatalogClient::testing(
        config.storage_coordinator(),
        "http://127.0.0.1/catalog.json".into(),
        String::new(),
    ));
    let installer = PackageInstaller::new(store, catalog, settings, "1.1.0".into(), platform);
    let drop_ins = installer
        .inspect_drop_ins(CancellationToken::new())
        .await
        .unwrap();
    let item = drop_ins
        .iter()
        .find(|entry| entry.id == id)
        .expect("启动后仍应保持未确认 drop-in 可发现");
    assert!(
        item.permissions.iter().any(|p| p == "full-access"),
        "Oneshot drop-in 必须包含 full-access 安全披露标记"
    );

    let bypass = installer
        .change(ExtensionChange::Enable(id.clone()))
        .await
        .expect_err("未确认 drop-in 禁止直接通过 Enable 绕过指纹确认");
    assert_eq!(bypass.public_code(), PublicErrorCode::Conflict);
}
