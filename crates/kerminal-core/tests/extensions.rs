//! The contract for manually inserting plugins on the extended page, enumerating built-in entries, and verifying their lifecycle.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use kerminal_core::model::plugins::{
    PluginId, PluginInstallStatus, PluginStoreState, PluginVersion,
};
use kerminal_core::{
    AppError, AppResult,
    extensions::{
        CatalogSelection, CatalogSnapshot, CatalogSource, DEFAULT_PLUGIN_CATALOG_URL,
        DropInInspection, ExtensionChange, ExtensionIcon, ExtensionReceipt, ExtensionsOverview,
        ExtensionsService, InstallProgress, LocalPackageInspection, PluginPackageStore,
    },
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// The directory ports are not included in this group of use cases. Explicit failures prevent tests from mistakenly assuming that the real directory has been refreshed.
struct UnavailableCatalog;

#[async_trait]
impl CatalogSource for UnavailableCatalog {
    /// The test directory does not contain any remote resources, to avoid irrelevant requests affecting the use cases.
    async fn icon(
        &self,
        _id: &PluginId,
        _cancellation: CancellationToken,
    ) -> AppResult<Option<Arc<[u8]>>> {
        Ok(None)
    }

    /// The test dummy has no available sources from which it can switch between different states. The official default address is used for rendering, maintaining the semantic integrity of the data.
    fn source_url(&self) -> String {
        DEFAULT_PLUGIN_CATALOG_URL.to_owned()
    }

    /// Instead of silently accepting failures, we should explicitly report them. This prevents the service layer from treating unimplemented changes as if they were already applied.
    fn set_source_url(&self, _source_url: &str) -> AppResult<()> {
        Err(AppError::unsupported("测试未配置插件目录"))
    }

    async fn cached(&self) -> AppResult<Option<CatalogSnapshot>> {
        Ok(None)
    }

    async fn readme(
        &self,
        _id: &PluginId,
        _cancellation: CancellationToken,
    ) -> AppResult<Option<String>> {
        Ok(None)
    }

    async fn refresh(&self, _cancellation: CancellationToken) -> AppResult<CatalogSnapshot> {
        Err(AppError::infrastructure("测试未配置插件目录"))
    }
}

/// Records the intentions actually transmitted by the service layer.
#[derive(Default)]
struct FakePackages {
    inspections: Vec<DropInInspection>,
    changes: Mutex<Vec<ExtensionChange>>,
    confirmations: Mutex<Vec<(PluginId, String)>>,
    deleted: Mutex<Vec<PluginId>>,
}

#[async_trait]
impl PluginPackageStore for FakePackages {
    /// The substitute character isn’t installed properly. The icon is displayed, but it seems that some resources are missing.
    async fn icon(
        &self,
        _id: &PluginId,
        _cancellation: CancellationToken,
    ) -> AppResult<Option<ExtensionIcon>> {
        Ok(None)
    }

    async fn state(&self) -> AppResult<PluginStoreState> {
        Ok(PluginStoreState::default())
    }

    async fn overview(&self) -> AppResult<ExtensionsOverview> {
        Ok(ExtensionsOverview::default())
    }

    async fn install_catalog(
        &self,
        _selection: CatalogSelection,
        _progress: watch::Sender<InstallProgress>,
        _cancellation: CancellationToken,
    ) -> AppResult<ExtensionReceipt> {
        Err(AppError::unsupported("测试不安装目录插件"))
    }

    async fn inspect_file(
        &self,
        _path: PathBuf,
        _cancellation: CancellationToken,
    ) -> AppResult<LocalPackageInspection> {
        Err(AppError::unsupported("测试不检查本地插件包"))
    }

    async fn install_file(
        &self,
        _path: PathBuf,
        _inspected: LocalPackageInspection,
        _progress: watch::Sender<InstallProgress>,
        _cancellation: CancellationToken,
    ) -> AppResult<ExtensionReceipt> {
        Err(AppError::unsupported("测试不安装本地插件包"))
    }

    async fn change(&self, change: ExtensionChange) -> AppResult<ExtensionReceipt> {
        self.changes.lock().unwrap().push(change);
        Ok(ExtensionReceipt {
            restart_required: true,
            cleanup_warning: None,
        })
    }

    async fn inspect_drop_ins(
        &self,
        _cancellation: CancellationToken,
    ) -> AppResult<Vec<DropInInspection>> {
        Ok(self.inspections.clone())
    }

    async fn confirm_drop_in(
        &self,
        id: PluginId,
        expected_fingerprint: String,
    ) -> AppResult<ExtensionReceipt> {
        self.confirmations
            .lock()
            .unwrap()
            .push((id, expected_fingerprint));
        Ok(ExtensionReceipt {
            restart_required: true,
            cleanup_warning: None,
        })
    }

    async fn delete_data(&self, id: PluginId) -> AppResult<()> {
        self.deleted.lock().unwrap().push(id);
        Ok(())
    }
}

/// The service and testing share the same fake storage. The assertion is forwarded, rather than the business logic being copied.
fn service(packages: &Arc<FakePackages>) -> ExtensionsService {
    ExtensionsService::new(Arc::new(UnavailableCatalog), packages.clone())
}

/// The directory fingerprint only needs to satisfy the requirements of the contract. The application layer does not parse its content; using a fixed v1 format makes it easier to make assertions.
fn fingerprint() -> String {
    format!("v1:{}", "ab".repeat(32))
}

/// The observed results cover all the regular items that have been identified, but not yet confirmed. The specific directory rules are covered by infrastructure testing.
fn inspection(id: &str) -> DropInInspection {
    DropInInspection {
        id: PluginId::parse(id).unwrap(),
        version: PluginVersion::parse("1.0.0").unwrap(),
        name: BTreeMap::from([("en".into(), "Notes".into())]),
        permissions: vec!["network:example.com".into()],
        fingerprint: Some(fingerprint()),
        enabled: false,
        status: PluginInstallStatus::Ready,
    }
}

/// It is necessary to forward the fingerprints exactly as they are, so that the storage side can verify the same directory content within the lock.
#[tokio::test]
async fn drop_in_inspection_and_confirmation_are_delegated() {
    let packages = Arc::new(FakePackages {
        inspections: vec![inspection("acme.notes")],
        ..Default::default()
    });
    let service = service(&packages);
    let id = PluginId::parse("acme.notes").unwrap();
    let inspections = service
        .inspect_drop_ins(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(inspections.len(), 1);
    assert_eq!(
        inspections[0].fingerprint.as_deref(),
        Some(fingerprint().as_str())
    );

    let receipt = service
        .confirm_drop_in(id.clone(), fingerprint())
        .await
        .unwrap();
    assert!(receipt.restart_required);
    assert_eq!(
        packages.confirmations.lock().unwrap().as_slice(),
        &[(id, fingerprint())]
    );
}

/// Deleting missing records is a standard CAS operation. The service layer does not perform any additional verifications, nor do they touch the data directory during this process.
#[tokio::test]
async fn missing_record_removal_is_forwarded() {
    let packages = Arc::new(FakePackages::default());
    let service = service(&packages);
    let id = PluginId::parse("acme.notes").unwrap();
    let receipt = service
        .change(ExtensionChange::RemoveMissingRecord(id.clone()))
        .await
        .unwrap();
    assert!(receipt.restart_required);
    let changes = packages.changes.lock().unwrap();
    assert!(
        matches!(changes.as_slice(), [ExtensionChange::RemoveMissingRecord(changed)] if changed == &id)
    );
}

/// The intention to start or stop external plugins is forwarded to the storage side as originally specified.
#[tokio::test]
async fn non_builtin_disable_is_still_forwarded() {
    let packages = Arc::new(FakePackages::default());
    let service = service(&packages);
    let id = PluginId::parse("acme.notes").unwrap();
    service
        .change(ExtensionChange::Disable(id.clone()))
        .await
        .unwrap();
    let changes = packages.changes.lock().unwrap();
    assert!(matches!(changes.as_slice(), [ExtensionChange::Disable(changed)] if changed == &id));
}

/// Rejection occurs if the deletion is not confirmed. After confirmation, the data must be forwarded to the storage port in its original form.
#[tokio::test]
async fn delete_data_requires_confirmation_and_delegates() {
    let packages = Arc::new(FakePackages::default());
    let service = service(&packages);
    let id = PluginId::parse("acme.notes").unwrap();
    assert!(service.delete_data(id.clone(), false).await.is_err());
    service.delete_data(id.clone(), true).await.unwrap();
    assert_eq!(packages.deleted.lock().unwrap().as_slice(), &[id]);
}
