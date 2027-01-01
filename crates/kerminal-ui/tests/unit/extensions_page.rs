//! For extended pages, it is recommended to use only those assets and semantic versions that are trusted by the current platform.
//! @author kongweiguang

use super::state::{ExtensionRow, ListEntry, RowGroup, detail_version_line};
use super::{
    CatalogPlugin, Confirmation, DropInState, EmptyStateKind, ExtensionsPage, Operation,
    RetryOperation, SelectedEntry, StoredActionsPolicy, WriteStage, drop_in_confirmable,
    drop_in_confirmation_operation, drop_in_state, empty_state_kind, finish_initial_load,
    is_registered_plugin, row_entry_indices, selection, stored_actions_policy, unconfirmed_drop_in,
};
use async_trait::async_trait;
use gpui_kit::{
    AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement,
    KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, ParentElement as _, Render, Role, Styled as _,
    TestAppContext, VisualTestContext, Window, div, px, size,
};
use kerminal_core::model::plugins::{
    PluginId, PluginInstallStatus, PluginStoreState, PluginVersion,
};
use kerminal_core::{
    AppError, AppResult, ApplicationTaskExecutor,
    extensions::{
        CatalogIdentity, CatalogSelection, CatalogSnapshot, CatalogSource,
        DEFAULT_PLUGIN_CATALOG_URL, DropInInspection, ExtensionChange, ExtensionIcon,
        ExtensionReceipt, ExtensionsOverview, ExtensionsService, InstallProgress,
        InstalledPluginView, LocalPackageInspection, PendingPluginOperation, PluginCatalog,
        PluginPackageStore,
    },
};
use kerminal_plugin_protocol::Platform;
use serde_json::json;
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::{
    runtime::{Builder, Runtime},
    sync::{oneshot, watch},
};
use tokio_util::sync::CancellationToken;

/// The test directory identity is only used to bind the selected items to a fixed snapshot; the summary content does not participate in the interface logic.
fn test_identity() -> CatalogIdentity {
    CatalogIdentity::new("test", 0, "a".repeat(64))
}

/// Rows no longer carry group fields. Groups are determined solely by the titles in the entry
/// sequence. Testing is performed based on the titles to restore groups, thereby avoiding the need
/// to save duplicate groups that could cause discrepancies with the render index.
fn rows_in_group(entries: &[ListEntry], group: RowGroup) -> Vec<&ExtensionRow> {
    let mut current = None;
    let mut rows = Vec::new();
    for entry in entries {
        match entry {
            ListEntry::Header { group: header, .. } => current = Some(*header),
            ListEntry::Row(row) if current == Some(group) => rows.push(row.as_ref()),
            ListEntry::Row(_) => {}
        }
    }
    rows
}

/// Newer incompatible versions cannot replace older versions that are still available on the current platform.
#[test]
fn selects_latest_compatible_asset_by_semver() {
    let entry: CatalogPlugin = serde_json::from_value(json!({
        "id":"acme.notes", "name":{"en":"Notes"}, "description":{"en":"Notes"},
        "publisher":"acme", "categories":[], "icon_url":null, "readme_url":null,
        "repository":"https://example.com", "permissions":[], "versions":[
            {"version":"1.9.0", "api":"^1.0", "published_at":"2026-01-01", "changelog_url":null,
             "assets":[{"platform":"any", "url":"https://example.com/a", "sha256":"a", "size":1}]},
            {"version":"1.10.0", "api":"^1.0", "published_at":"2026-01-02", "changelog_url":null,
             "assets":[{"platform":"any", "url":"https://example.com/b", "sha256":"b", "size":1}]},
            {"version":"2.0.0", "api":"^2.0", "published_at":"2026-01-03", "changelog_url":null,
             "assets":[{"platform":"any", "url":"https://example.com/c", "sha256":"c", "size":1}]}
        ]
    }))
    .unwrap();
    let selected = selection(&entry, "1.0.0", Some(&test_identity())).unwrap();
    assert_eq!(selected.version.to_string(), "1.10.0");
    assert_eq!(selected.platform, Platform::Any);
}

/// When there are no matching assets available, users cannot be allowed to initiate the installation process.
#[test]
fn missing_compatible_asset_disables_install() {
    let entry: CatalogPlugin = serde_json::from_value(json!({
        "id":"acme.notes", "name":{"en":"Notes"}, "description":{"en":"Notes"},
        "publisher":"acme", "categories":[], "icon_url":null, "readme_url":null,
        "repository":"https://example.com", "permissions":[], "versions":[]
    }))
    .unwrap();
    assert!(selection(&entry, "1.0.0", Some(&test_identity())).is_none());
}

/// Fixed fingerprints are only used for observation and verification purposes; they do not represent the actual directory contents.
fn fingerprint() -> String {
    format!("v1:{}", "a".repeat(64))
}

/// Construct a read-only observation that covers the state and fingerprints required for gate authentication.
fn drop_in_inspection(
    id: &str,
    status: PluginInstallStatus,
    fingerprint: Option<String>,
    enabled: bool,
) -> DropInInspection {
    DropInInspection {
        id: PluginId::parse(id).unwrap(),
        version: PluginVersion::parse("1.0.0").unwrap(),
        name: Default::default(),
        permissions: vec!["ui.notify".to_owned()],
        fingerprint,
        enabled,
        status,
    }
}

/// The application layer is configured to use a read-only view for plugins, which is shared among tests related to lists and operational strategies.
fn installed_view(
    enabled: bool,
    dev_link: bool,
    status: PluginInstallStatus,
) -> InstalledPluginView {
    InstalledPluginView {
        version: (status != PluginInstallStatus::Missing)
            .then(|| PluginVersion::parse("1.0.0").unwrap()),
        enabled,
        dev_link,
        status,
    }
}

/// The application layer has been constructed, and the installed version is `1.0.0`. It operates in read-only mode.
fn installed_record(status: PluginInstallStatus) -> InstalledPluginView {
    installed_view(false, false, status)
}

/// The order of items in the list is fixed as follows: Installed, To Be Restarted, Available for Installation. The same item will only appear once across different entries.
///
/// @author kongweiguang
#[gpui_kit::test]
fn unified_list_orders_groups_and_dedupes_identities(app: &mut TestAppContext) {
    let installed = PluginId::parse("acme.installed").unwrap();
    let pending = PluginId::parse("acme.pending").unwrap();
    let market = PluginId::parse("acme.market").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.installed.insert(
        installed.clone(),
        installed_record(PluginInstallStatus::Ready),
    );
    overview.pending.insert(
        pending.clone(),
        PendingPluginOperation::Install {
            version: Some(PluginVersion::parse("1.0.0").unwrap()),
        },
    );
    let snapshot = catalog_snapshot(vec![
        catalog_plugin(installed.as_str()),
        catalog_plugin(pending.as_str()),
        catalog_plugin(market.as_str()),
    ]);
    let (_, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(overview.clone(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
        let entries = page.read(app).list_entries(&snapshot.catalog.plugins, "");
        let headers: Vec<(RowGroup, usize)> = entries
            .iter()
            .filter_map(|entry| match entry {
                ListEntry::Header { group, count } => Some((*group, *count)),
                ListEntry::Row(_) => None,
            })
            .collect();
        assert_eq!(
            headers,
            vec![
                (RowGroup::External, 1),
                (RowGroup::Pending, 1),
                (RowGroup::Market, 1),
            ],
            "组顺序与计数必须来自同一份条目序列"
        );
        let count_selection = |selection: &SelectedEntry| {
            entries
                .iter()
                .filter(|entry| matches!(entry, ListEntry::Row(row) if &row.selection == selection))
                .count()
        };
        assert_eq!(
            count_selection(&SelectedEntry::Plugin(installed.clone())),
            1,
            "已安装身份不能在目录组重复"
        );
        assert_eq!(
            count_selection(&SelectedEntry::Plugin(pending.clone())),
            1,
            "待重启身份不能在目录组重复"
        );
        let market_rows = rows_in_group(&entries, RowGroup::Market);
        assert_eq!(market_rows.len(), 1);
        assert_eq!(market_rows[0].element_key, market.as_str());
    });
}

/// Unmounted drop-ins can only be confirmed if they are ready and have fingerprints. Missing or damaged items can only be unmounted or cleared; they cannot be confirmed as available.
///
/// @author kongweiguang
#[test]
fn drop_in_actions_require_ready_observation() {
    let id = "acme.notes";
    let ready = drop_in_inspection(id, PluginInstallStatus::Ready, Some(fingerprint()), false);
    assert!(drop_in_confirmable(&ready));
    let expected_fingerprint = fingerprint();
    match drop_in_confirmation_operation(&ready).expect("就绪观察应能构造确认") {
        Operation::ConfirmDropIn {
            id: target,
            fingerprint: frozen,
        } => {
            assert_eq!(target.as_str(), id);
            assert_eq!(frozen, expected_fingerprint);
        }
        _ => panic!("确认动作必须是确认 drop-in"),
    }

    let missing = drop_in_inspection(id, PluginInstallStatus::Missing, None, false);
    let corrupt = drop_in_inspection(id, PluginInstallStatus::Corrupt, Some(fingerprint()), false);
    assert!(!drop_in_confirmable(&missing));
    assert!(!drop_in_confirmable(&corrupt));
    assert!(drop_in_confirmation_operation(&missing).is_none());
    assert!(drop_in_confirmation_operation(&corrupt).is_none());

    let unconfirmed = installed_record(PluginInstallStatus::Ready);
    assert_eq!(
        drop_in_state(&unconfirmed, Some(&ready)),
        DropInState::PendingConfirmation
    );
    assert_eq!(
        stored_actions_policy(&unconfirmed, Some(&ready)),
        StoredActionsPolicy::ConfirmDropIn
    );
    assert_eq!(
        stored_actions_policy(&unconfirmed, Some(&missing)),
        StoredActionsPolicy::Unavailable
    );
    assert_eq!(
        stored_actions_policy(&unconfirmed, Some(&corrupt)),
        StoredActionsPolicy::Unavailable
    );
}

/// The plugin data is only for read-only observation purposes during manual deployment. Use memory records to verify the parameters actually carried out by the actions.
#[derive(Default)]
struct FakeCatalog {
    readme_calls: Arc<AtomicUsize>,
    /// Market entry icon; by default, it is not available. For testing purposes, you can inject a small segment of verified SVG data as needed.
    icon_bytes: Arc<Mutex<Option<Arc<[u8]>>>>,
    /// Explicit refresh requires a successful acknowledgment before the snapshot is injected; by default, failures cause the read-only activation path to remain in an offline state.
    refresh_snapshot: Arc<Mutex<Option<CatalogSnapshot>>>,
    /// Activate the cached snapshot for reading; this is used to prove that the directory is still accessible even when the status indicates failure.
    cached_snapshot: Arc<Mutex<Option<CatalogSnapshot>>>,
    /// Failed to read the directory cache, as well as failed attempts to read the status information. These errors should be able to be triggered independently of each other, ensuring that they do not interfere with each other.
    fail_cached: Arc<AtomicBool>,
    /// The one-time gate allows the test to continue during the reading process, without being classified as failed. This ensures that any late receipts are not written back onto the page.
    cached_gate: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    /// The one-time gate allows testing to freeze the README request. Verify that after switching options, old receipts are discarded by generation.
    readme_gate: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    /// Record the cancellation tokens for each README request. After leaving the category, the cancellation can be asserted directly.
    readme_tokens: Arc<Mutex<Vec<CancellationToken>>>,
    /// The network refresh mechanism is used to ensure that directory refreshes no longer occupy the write-intensive state. Local management can continue during the refresh process.
    refresh_gate: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    refresh_calls: Arc<AtomicUsize>,
    /// Current effective source; an empty string indicates the official default setting, which is consistent with the storage semantics of the snapshot.
    ///
    /// The test directory must accurately record the switching results: The page should only call
    /// `set_source_url` after the settings are successfully saved. A successful outcome without any
    /// effects may allow failed use cases to pass as valid.
    source_url: Arc<Mutex<String>>,
}

#[async_trait]
impl CatalogSource for FakeCatalog {
    /// By default, the system stores values as empty strings, and real constants are displayed directly. The page accordingly fills in the input fields with empty strings.
    fn source_url(&self) -> String {
        let url = self.source_url.lock().unwrap().clone();
        if url.is_empty() {
            DEFAULT_PLUGIN_CATALOG_URL.to_owned()
        } else {
            url
        }
    }

    /// The test directory must accurately reflect the effects of different source settings. Invalid addresses should result in explicit failures, and no successful results should be returned at all.
    fn set_source_url(&self, source_url: &str) -> AppResult<()> {
        let trimmed = source_url.trim();
        if !trimmed.is_empty() {
            // Public error messages can only come from constants in the source code. Tests also do not consider dynamic inputs when generating error messages.
            kerminal_plugin_protocol::validate_asset_url(trimmed)
                .map_err(|_| AppError::invalid("测试目录地址无效"))?;
        }
        *self.source_url.lock().unwrap() = trimmed.to_owned();
        Ok(())
    }

    /// The test page directly injects the directory snapshot; the cache reading remains empty to avoid triggering actual I/O.
    async fn cached(&self) -> AppResult<Option<CatalogSnapshot>> {
        let gate = self.cached_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        if self.fail_cached.load(Ordering::SeqCst) {
            return Err(AppError::infrastructure("测试目录缓存损坏"));
        }
        Ok(self.cached_snapshot.lock().unwrap().clone())
    }

    /// The count of README requests is the only evidence that the assertion “built-in and drop-in
    /// do not send network traffic”. It returns a text with an ID, allowing for identification of
    /// which specific request was ultimately processed.
    async fn readme(
        &self,
        id: &PluginId,
        cancellation: CancellationToken,
    ) -> AppResult<Option<String>> {
        self.readme_calls.fetch_add(1, Ordering::SeqCst);
        self.readme_tokens
            .lock()
            .unwrap()
            .push(cancellation.clone());
        let gate = self.readme_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        Ok(Some(format!("readme:{}", id.as_str())))
    }

    /// The icon reading also only returns the injected value; by default, it is set to None, allowing the page to use a unified placeholder without triggering any real network operations.
    ///
    /// @author kongweiguang
    async fn icon(
        &self,
        _id: &PluginId,
        _cancellation: CancellationToken,
    ) -> AppResult<Option<Arc<[u8]>>> {
        Ok(self.icon_bytes.lock().unwrap().clone())
    }

    /// Only the use case that injects a snapshot will succeed in the refresh process; by default,
    /// failing is better than creating a fake installation directory. During the waiting period, it
    /// is necessary to respond to the cancel token, in order to cooperate with the client’s
    /// cancellation of the contract based on the actual directory.
    ///
    /// @author kongweiguang
    async fn refresh(&self, cancellation: CancellationToken) -> AppResult<CatalogSnapshot> {
        self.refresh_calls.fetch_add(1, Ordering::SeqCst);
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("目录刷新已取消"));
        }
        let gate = self.refresh_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            tokio::select! {
                _ = cancellation.cancelled() => {
                    return Err(AppError::cancelled("目录刷新已取消"));
                }
                _ = gate => {}
            }
        }
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("目录刷新已取消"));
        }
        self.refresh_snapshot
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| AppError::invalid("测试不请求市场目录"))
    }
}

/// The cataloged orchestration final state: Batch testing successfully creates alarms for success,
/// failure, unknown, cancel, and cleanup in the order of calls. This allows for verification of
/// serial boundaries, without simulating real disks or signature directories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FakeInstallOutcome {
    Success,
    SuccessWithCleanupWarning,
    Failure,
    Conflict(&'static str),
    Unknown,
    Cancelled,
}

/// The manually placed read-only entries, along with their confirmation receipts, are all stored in memory. Testing allows us to observe the parameters used in each operation and the number of times data is read back.
struct FakeStore {
    overview: Arc<Mutex<ExtensionsOverview>>,
    /// The installed plugin icon has been displayed; identities that have not been injected are returned as None, causing the page to fall back to the fallback state.
    icons: Arc<Mutex<std::collections::BTreeMap<PluginId, ExtensionIcon>>>,
    inspections: Arc<Mutex<Vec<DropInInspection>>>,
    state_reads: Arc<AtomicUsize>,
    inspect_reads: Arc<AtomicUsize>,
    confirm_calls: Arc<Mutex<Vec<(PluginId, String)>>>,
    conflict_confirmation: Arc<AtomicBool>,
    /// Failed to read the status information. However, the market directory remains accessible for browsing.
    fail_state: Arc<AtomicBool>,
    /// The one-time gate allows for reading of test results in a frozen state, demonstrating that directory results can be processed independently.
    state_gate: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    /// The file pre-checking mechanism is used to ensure that old results cannot be displayed, thereby preventing any confirmation or release of new tasks.
    inspect_gate: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    inspect_calls: Arc<AtomicUsize>,
    change_calls: Arc<AtomicUsize>,
    /// After the write operation is successful, cause the next read-back operation to fail, thereby overwriting the entries that have been submitted but failed to be read-back.
    fail_state_after_change: Arc<AtomicBool>,
    /// The write operation itself returns an unknown result, overriding the policy of “read-back first, then decide whether to retry”.
    change_outcome_unknown: Arc<AtomicBool>,
    /// The directory installation processes scripts in the order they are called. If the queue runs out, the process will fail, preventing any seemingly successful tests from being carried out.
    install_outcomes: Arc<Mutex<VecDeque<FakeInstallOutcome>>>,
    /// Record the identity of each directory installation, ensuring that subsequent steps are not initiated if the operation fails or is canceled.
    install_calls: Arc<Mutex<Vec<PluginId>>>,
    /// Record the identity of each explicit deletion of extended data, to verify the end-to-end process of orphan data cleanup.
    delete_calls: Arc<Mutex<Vec<PluginId>>>,
    /// The one-time gate allows for observing the busy state rendering during the write operation in progress (`self.writing == true`).
    change_gate: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
}

impl FakeStore {
    /// Each fixture maintains its own independent state and counter, preventing parallel tests from sharing the same variable evidence.
    fn new(overview: ExtensionsOverview, inspections: Vec<DropInInspection>) -> Self {
        Self {
            overview: Arc::new(Mutex::new(overview)),
            icons: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
            inspections: Arc::new(Mutex::new(inspections)),
            state_reads: Arc::new(AtomicUsize::new(0)),
            inspect_reads: Arc::new(AtomicUsize::new(0)),
            confirm_calls: Arc::new(Mutex::new(Vec::new())),
            conflict_confirmation: Arc::new(AtomicBool::new(false)),
            fail_state: Arc::new(AtomicBool::new(false)),
            state_gate: Arc::new(Mutex::new(None)),
            inspect_gate: Arc::new(Mutex::new(None)),
            inspect_calls: Arc::new(AtomicUsize::new(0)),
            change_calls: Arc::new(AtomicUsize::new(0)),
            fail_state_after_change: Arc::new(AtomicBool::new(false)),
            change_outcome_unknown: Arc::new(AtomicBool::new(false)),
            install_outcomes: Arc::new(Mutex::new(VecDeque::new())),
            install_calls: Arc::new(Mutex::new(Vec::new())),
            delete_calls: Arc::new(Mutex::new(Vec::new())),
            change_gate: Arc::new(Mutex::new(None)),
        }
    }
}

#[async_trait]
impl PluginPackageStore for FakeStore {
    /// Counting each read-back to prove that the authoritative state is indeed read-back after a conflict.
    async fn state(&self) -> AppResult<PluginStoreState> {
        Ok(self.overview().await?.state)
    }

    /// Counting each read-back to prove that authoritative overview was indeed read-back after the conflict.
    async fn overview(&self) -> AppResult<ExtensionsOverview> {
        self.state_reads.fetch_add(1, Ordering::SeqCst);
        let gate = self.state_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        if self.fail_state.load(Ordering::SeqCst) {
            return Err(AppError::infrastructure("测试状态仓储不可读"));
        }
        Ok(self.overview.lock().unwrap().clone())
    }

    /// The directory installation returns to the final state in the order of the script; when
    /// successful, it synchronizes the records with those that are pending. This ensures that both
    /// the authoritative read-back of the batch paths and the assertion of “submitted and retained
    /// pending” have valid data available for reading.
    async fn install_catalog(
        &self,
        selection: CatalogSelection,
        _progress: watch::Sender<InstallProgress>,
        _cancellation: CancellationToken,
    ) -> AppResult<ExtensionReceipt> {
        self.install_calls
            .lock()
            .unwrap()
            .push(selection.id.clone());
        let outcome = self
            .install_outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(FakeInstallOutcome::Failure);
        match outcome {
            FakeInstallOutcome::Failure => Err(AppError::invalid("测试安装失败")),
            FakeInstallOutcome::Conflict(message) => Err(AppError::conflict(message)),
            FakeInstallOutcome::Unknown => Err(AppError::outcome_unknown("测试安装结果未知")),
            FakeInstallOutcome::Cancelled => Err(AppError::cancelled("测试安装已取消")),
            FakeInstallOutcome::Success | FakeInstallOutcome::SuccessWithCleanupWarning => {
                let mut overview = self.overview.lock().unwrap();
                let view = overview
                    .installed
                    .entry(selection.id.clone())
                    .or_insert_with(|| installed_record(PluginInstallStatus::Ready));
                view.version = Some(selection.version.clone());
                view.status = PluginInstallStatus::Ready;
                overview
                    .state
                    .enabled
                    .entry(selection.id.clone())
                    .or_insert(true);
                overview.pending.insert(
                    selection.id.clone(),
                    PendingPluginOperation::Update {
                        version: Some(selection.version.clone()),
                    },
                );
                drop(overview);
                // After each submission, make the next read-back fail, thereby overwriting the stop boundary of those submissions that failed during the read-back process.
                if self.fail_state_after_change.swap(false, Ordering::SeqCst) {
                    self.fail_state.store(true, Ordering::SeqCst);
                }
                Ok(ExtensionReceipt {
                    restart_required: true,
                    cleanup_warning: (outcome == FakeInstallOutcome::SuccessWithCleanupWarning)
                        .then(|| AppError::infrastructure("测试残留未清理")),
                })
            }
        }
    }

    async fn inspect_file(
        &self,
        _path: PathBuf,
        _cancellation: CancellationToken,
    ) -> AppResult<LocalPackageInspection> {
        self.inspect_calls.fetch_add(1, Ordering::SeqCst);
        let gate = self.inspect_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        Ok(LocalPackageInspection {
            id: PluginId::parse("acme.local").unwrap(),
            version: PluginVersion::parse("1.0.0").unwrap(),
            name: Default::default(),
            permissions: Vec::new(),
            size: 1,
            sha256: "a".repeat(64),
        })
    }

    async fn install_file(
        &self,
        _path: PathBuf,
        _inspected: LocalPackageInspection,
        _progress: watch::Sender<InstallProgress>,
        _cancellation: CancellationToken,
    ) -> AppResult<ExtensionReceipt> {
        Err(AppError::invalid("测试不安装本地包"))
    }

    /// External plugins should be enabled or disabled to maintain the same authoritative state, so that the assertion restart can take effect.
    ///
    /// @author kongweiguang
    async fn change(&self, change: ExtensionChange) -> AppResult<ExtensionReceipt> {
        self.change_calls.fetch_add(1, Ordering::SeqCst);
        let gate = self.change_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        if self.change_outcome_unknown.load(Ordering::SeqCst) {
            return Err(AppError::outcome_unknown("测试未知提交"));
        }
        let mut overview = self.overview.lock().unwrap();
        match change {
            ExtensionChange::Enable(id) => {
                if let Some(view) = overview.installed.get_mut(&id) {
                    view.enabled = true;
                }
                overview.state.enabled.insert(id, true);
            }
            ExtensionChange::Disable(id) => {
                if let Some(view) = overview.installed.get_mut(&id) {
                    view.enabled = false;
                }
                overview.state.enabled.insert(id, false);
            }
            ExtensionChange::Uninstall(id) => {
                overview.pending.insert(id, PendingPluginOperation::Remove);
            }
            ExtensionChange::RemoveMissingRecord(id) => {
                overview.installed.remove(&id);
                overview.state.enabled.remove(&id);
                overview.state.dev_links.remove(&id);
            }
        }
        // Simulate "successful submission, followed by failed read-back": The next overview() will return an error. In this case, the page must stop writing and perform a read-back operation.
        if self.fail_state_after_change.swap(false, Ordering::SeqCst) {
            self.fail_state.store(true, Ordering::SeqCst);
        }
        Ok(ExtensionReceipt {
            restart_required: true,
            cleanup_warning: None,
        })
    }

    async fn inspect_drop_ins(
        &self,
        _cancellation: CancellationToken,
    ) -> AppResult<Vec<DropInInspection>> {
        self.inspect_reads.fetch_add(1, Ordering::SeqCst);
        Ok(self.inspections.lock().unwrap().clone())
    }

    /// After recording the parameters used in the call, press the test button to determine whether the operation is successful or involves any conflicts. If the operation is successful, both the recorded data and the observed results will be updated simultaneously.
    async fn confirm_drop_in(
        &self,
        id: PluginId,
        expected_fingerprint: String,
    ) -> AppResult<ExtensionReceipt> {
        self.confirm_calls
            .lock()
            .unwrap()
            .push((id.clone(), expected_fingerprint));
        if self.conflict_confirmation.load(Ordering::SeqCst) {
            return Err(AppError::conflict("插件状态已更改"));
        }
        let mut overview = self.overview.lock().unwrap();
        let view = overview
            .installed
            .get_mut(&id)
            .ok_or_else(|| AppError::not_found("测试插件不存在"))?;
        view.enabled = true;
        overview.state.enabled.insert(id.clone(), true);
        drop(overview);
        if let Some(inspection) = self
            .inspections
            .lock()
            .unwrap()
            .iter_mut()
            .find(|inspection| inspection.id == id)
        {
            inspection.enabled = true;
        }
        Ok(ExtensionReceipt {
            restart_required: true,
            cleanup_warning: None,
        })
    }

    async fn delete_data(&self, id: PluginId) -> AppResult<()> {
        self.delete_calls.lock().unwrap().push(id.clone());
        self.overview.lock().unwrap().orphan_data.remove(&id);
        Ok(())
    }

    /// The installed icons only return the content injected for testing purposes. If no content is
    /// injected, it means "no available icons are available". The page must fall back to a
    /// placeholder instead of treating the absence as an error.
    ///
    /// @author kongweiguang
    async fn icon(
        &self,
        id: &PluginId,
        _cancellation: CancellationToken,
    ) -> AppResult<Option<ExtensionIcon>> {
        Ok(self.icons.lock().unwrap().get(id).cloned())
    }
}

/// The empty directory snapshot serves to prove that the README request originates from the selection action, rather than from page construction or directory reading.
fn empty_catalog_snapshot() -> CatalogSnapshot {
    CatalogSnapshot {
        catalog: PluginCatalog {
            schema: 1,
            source_id: "test".to_owned(),
            sequence: 0,
            plugins: Vec::new(),
        },
        identity: test_identity(),
        stale: false,
        fetched_at: 0,
    }
}

/// The directory entries only retain the stable version and a installable version. The priority of test focus details is considered over the market contract.
fn catalog_plugin(id: &str) -> CatalogPlugin {
    serde_json::from_value(json!({
        "id": id,
        "name": {"en": id},
        "description": {"en": id},
        "publisher": "acme",
        "categories": [],
        "icon_url": null,
        "readme_url": null,
        "repository": "https://example.com",
        "permissions": [],
        "versions": [{
            "version": "1.0.0",
            "api": "^1.0",
            "published_at": "2026-01-01",
            "changelog_url": null,
            "assets": [{
                "platform": "any",
                "url": "https://example.com/package",
                "sha256": "a",
                "size": 1
            }]
        }]
    }))
    .expect("测试目录条目应可解析")
}

/// Snapshots with directory entries are used to ensure that the details of records with the same ID and the directory entries do not appear simultaneously.
fn catalog_snapshot(plugins: Vec<CatalogPlugin>) -> CatalogSnapshot {
    CatalogSnapshot {
        catalog: PluginCatalog {
            schema: 1,
            source_id: "test".to_owned(),
            sequence: 0,
            plugins,
        },
        identity: test_identity(),
        stale: false,
        fetched_at: 0,
    }
}

/// Mount the production extension page in the actual window; services and runtime only exist during the current headless testing.
fn page_fixture(
    app: &mut TestAppContext,
    store: Arc<FakeStore>,
    catalog: Arc<FakeCatalog>,
) -> (Runtime, Entity<ExtensionsPage>, &mut VisualTestContext) {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("测试运行时");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let service = Arc::new(ExtensionsService::new(catalog, store));
    app.update(|cx| {
        crate::init(cx);
        cx.set_reduce_motion(true);
    });
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let page =
            cx.new(|cx| ExtensionsPage::new(service, executor, "1.0.0".to_owned(), window, cx));
        *mounted.borrow_mut() = Some(page.clone());
        gpui_kit::base::Root::new(page, window, cx)
    });
    visual.simulate_resize(size(px(900.), px(600.)));
    let page = slot.borrow_mut().take().expect("扩展页已挂载");
    (runtime, page, visual)
}

/// Switch between GPUI and Tokio until both the page confirmation process and the rereading of observations are completed.
fn pump(runtime: &Runtime, visual: &mut VisualTestContext) {
    for _ in 0..6 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.run_until_parked();
    visual.update(|window, cx| window.draw(cx).clear(cx));
}

/// Read the label of the visible menu item in the current window; the entry assertion is coupled based on the text rather than the menu order.
///
/// @author kongweiguang
fn visible_menu_labels(visual: &mut VisualTestContext) -> Vec<String> {
    visual.update(|window, _| {
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter(|node| node.visible() && node.role() == Some(Role::MenuItem))
            .filter_map(|node| node.label().map(ToString::to_string))
            .collect()
    })
}

/// Click on the menu item based on the visible label; the menu content is generated only after it is opened, so it is necessary to take a real snapshot first.
///
/// @author kongweiguang
fn click_menu_item(visual: &mut VisualTestContext, label: &str) {
    let center = visual
        .update(|window, _| {
            gpui_kit::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.visible()
                        && node.role() == Some(Role::MenuItem)
                        && node.label().is_some_and(|value| value == label)
                })
                .map(|node| node.bounds().center())
        })
        .unwrap_or_else(|| panic!("菜单必须包含 {label}"));
    visual.simulate_click(center, Modifiers::default());
}

/// Button's keyboard activation depends on KeyDown and KeyUp within the same generation.
/// `simulate_keystrokes` only triggers KeyDown, and cannot override the actual Enter activation
/// path of buttons within the row.
fn press_enter(visual: &mut VisualTestContext) {
    let keystroke = Keystroke::parse("enter").expect("enter 键可解析");
    visual.simulate_event(KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    visual.simulate_event(KeyUpEvent { keystroke });
}

/// The outer probe only records the Escape events that occur without any consumption of the page; no second runtime is created.
struct EscapeProbe {
    page: Entity<ExtensionsPage>,
    escapes: Rc<Cell<usize>>,
}

impl Render for EscapeProbe {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, _| {
                if event.keystroke.key.eq_ignore_ascii_case("escape") {
                    this.escapes.set(this.escapes.get() + 1);
                }
            }))
            .child(self.page.clone())
    }
}

/// The same page assembly as page_fixture, but the page is enclosed within an outer button probe.
fn probe_fixture(
    app: &mut TestAppContext,
    store: Arc<FakeStore>,
    catalog: Arc<FakeCatalog>,
) -> (
    Runtime,
    Entity<ExtensionsPage>,
    Rc<Cell<usize>>,
    &mut VisualTestContext,
) {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("测试运行时");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let service = Arc::new(ExtensionsService::new(catalog, store));
    app.update(|cx| {
        crate::init(cx);
        cx.set_reduce_motion(true);
    });
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let escapes = Rc::new(Cell::new(0));
    let escapes_out = escapes.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let page =
            cx.new(|cx| ExtensionsPage::new(service, executor, "1.0.0".to_owned(), window, cx));
        *mounted.borrow_mut() = Some(page.clone());
        EscapeProbe { page, escapes }
    });
    visual.simulate_resize(size(px(900.), px(600.)));
    let page = slot.borrow_mut().take().expect("扩展页已挂载");
    (runtime, page, escapes_out, visual)
}

/// Selecting “drop-in” only allows for switching between details. Only ordinary directory entries will be sent to the README service for processing.
///
/// @author kongweiguang
#[gpui_kit::test]
fn selecting_drop_in_skips_readme(app: &mut TestAppContext) {
    let drop_in = drop_in_inspection(
        "acme.notes",
        PluginInstallStatus::Ready,
        Some(fingerprint()),
        false,
    );
    let mut overview = ExtensionsOverview::default();
    overview.installed.insert(
        drop_in.id.clone(),
        installed_record(PluginInstallStatus::Ready),
    );
    let store = Arc::new(FakeStore::new(overview.clone(), vec![drop_in.clone()]));
    let catalog = Arc::new(FakeCatalog::default());
    let calls = catalog.readme_calls.clone();
    let (runtime, page, visual) = page_fixture(app, store, catalog);

    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.overview = Some(overview.clone());
            page.drop_ins = vec![drop_in.clone()];
            page.catalog = Some(empty_catalog_snapshot());
            page.select(SelectedEntry::Plugin(drop_in.id.clone()), cx);
        });
    });
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Comparison: The parsed ordinary directory entries still point to the README path, indicating that the zero count mentioned above is not a false negative.
    let other = PluginId::parse("acme.other").unwrap();
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            // The README file is only applicable to those directory entries that have been parsed by the selected plugin. Entries that do not exist in the database will be skipped, based on their priority.
            page.catalog = Some(catalog_snapshot(vec![catalog_plugin(other.as_str())]));
            page.select(SelectedEntry::Plugin(other), cx)
        });
    });
    pump(&runtime, visual);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// Directory entries with the same ID cannot override unconfirmed placement records. Only those records with confirmation markers will be retained.
#[gpui_kit::test]
fn unconfirmed_drop_in_record_wins_over_same_id_catalog_entry(app: &mut TestAppContext) {
    let drop_in = drop_in_inspection(
        "acme.notes",
        PluginInstallStatus::Ready,
        Some(fingerprint()),
        false,
    );
    let mut overview = ExtensionsOverview::default();
    overview.installed.insert(
        drop_in.id.clone(),
        installed_record(PluginInstallStatus::Ready),
    );
    let store = Arc::new(FakeStore::new(overview.clone(), vec![drop_in.clone()]));
    let catalog = Arc::new(FakeCatalog::default());
    let readme_calls = catalog.readme_calls.clone();
    let snapshot = catalog_snapshot(vec![catalog_plugin("acme.notes")]);
    let (runtime, page, visual) = page_fixture(app, store, catalog);
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.drop_ins = vec![drop_in.clone()];
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
        // In the unified list, there is no distinction between “market” and “installed” categories.
        // Records with the same ID must be deduplicated; only those records with a valid entry
        // point should be retained. It is not allowed for two records with the same identity to
        // exist in the list.
        let rows = page.read(app).visible_rows(&snapshot.catalog.plugins, "");
        assert_eq!(rows.len(), 1, "目录行与记录行不能同时出现");
        assert_eq!(rows[0].element_key, drop_in.id.as_str());
        assert_eq!(
            stored_actions_policy(&overview.installed[&drop_in.id], Some(&drop_in)),
            StoredActionsPolicy::ConfirmDropIn
        );
    });
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.select(SelectedEntry::Plugin(drop_in.id.clone()), cx)
        });
        // The details of the directory have been replaced with the branch information. Please ensure that the entry is accessible, and avoid reading the README file manually.
        assert!(page.read(app).selected_plugin().is_none());
    });
    pump(&runtime, visual);
    assert_eq!(readme_calls.load(Ordering::SeqCst), 0);
}

/// When a confirmed drop-in has the same ID as a listed item in the market directory, the details
/// of that item will be taken over by the directory entry. However, the README file should still be
/// read from the signed directory. If the installation source is used directly, the
/// installationable items will have empty details.
///
/// @author kongweiguang
#[gpui_kit::test]
fn confirmed_drop_in_with_same_id_catalog_entry_requests_readme(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.notes").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.installed.insert(
        id.clone(),
        installed_view(true, false, PluginInstallStatus::Ready),
    );
    let catalog = Arc::new(FakeCatalog::default());
    let readme_calls = catalog.readme_calls.clone();
    let snapshot = catalog_snapshot(vec![catalog_plugin(id.as_str())]);
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(overview.clone(), Vec::new())),
        catalog,
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
        assert!(
            !page
                .read(app)
                .visible_rows(&snapshot.catalog.plugins, "")
                .is_empty()
        );
    });
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.select(SelectedEntry::Plugin(id.clone()), cx)
        });
        assert!(
            page.read(app).selected_plugin().is_some(),
            "同 ID 市场条目应接管已确认 drop-in 的详情"
        );
    });
    pump(&runtime, visual);
    assert_eq!(
        readme_calls.load(Ordering::SeqCst),
        1,
        "已解析目录条目必须请求 README"
    );
}

/// When a “drop-in” instance is in the state of being “busy”, it must be released immediately upon leaving the category. It can only be re-entered after being released, so that it can continue to function properly.
#[gpui_kit::test]
fn drop_in_reload_release_on_deactivate_allows_immediate_activate(app: &mut TestAppContext) {
    let drop_in = drop_in_inspection(
        "acme.notes",
        PluginInstallStatus::Ready,
        Some(fingerprint()),
        false,
    );
    let mut overview = ExtensionsOverview::default();
    overview.installed.insert(
        drop_in.id.clone(),
        installed_record(PluginInstallStatus::Ready),
    );
    let store = Arc::new(FakeStore::new(overview.clone(), vec![drop_in.clone()]));
    let state_reads = store.state_reads.clone();
    let catalog = Arc::new(FakeCatalog::default());
    let snapshot = empty_catalog_snapshot();
    *catalog.refresh_snapshot.lock().unwrap() = Some(snapshot.clone());
    let (runtime, page, visual) = page_fixture(app, store, catalog);
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.overview = Some(overview.clone());
            page.drop_ins = vec![drop_in.clone()];
            page.catalog = Some(snapshot.clone());
            page.active = true;
            page.reload_drop_in_state(cx);
        });
        page.update(app, |page, cx| page.deactivate(cx));
        assert!(!page.read(app).busy, "离开分类必须释放重读 busy");
        page.update(app, |page, cx| page.activate(cx));
        assert!(page.read(app).busy, "重新进入应启动新一次读取");
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.busy, "读取收尾后页面不能卡在 busy");
        assert!(state_reads.load(Ordering::SeqCst) >= 2);
        assert!(page.overview.is_some());
    });
}

/// The toolbar allows for refreshing and re-examining the disk status. After the files are repaired, you can confirm the results without having to leave the classification interface.
#[gpui_kit::test]
fn refresh_reloads_drop_in_observation_for_confirmation(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.notes").unwrap();
    let missing = drop_in_inspection("acme.notes", PluginInstallStatus::Missing, None, false);
    let mut overview = ExtensionsOverview::default();
    overview.state.enabled.insert(id.clone(), false);
    overview
        .installed
        .insert(id.clone(), installed_record(PluginInstallStatus::Ready));
    let store = Arc::new(FakeStore::new(overview.clone(), vec![missing.clone()]));
    let inspections = store.inspections.clone();
    let confirm_calls = store.confirm_calls.clone();
    let catalog = Arc::new(FakeCatalog::default());
    let snapshot = empty_catalog_snapshot();
    *catalog.refresh_snapshot.lock().unwrap() = Some(snapshot.clone());
    let (runtime, page, visual) = page_fixture(app, store, catalog);
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.drop_ins = vec![missing];
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
        assert_eq!(
            stored_actions_policy(&overview.installed[&id], page.read(app).drop_ins.first()),
            StoredActionsPolicy::Unavailable
        );
        // The simulated user has successfully repaired the disk files. The toolbar should now display new fingerprints. The previous observations cannot continue to cause any obstruction during the confirmation process.
        *inspections.lock().unwrap() = vec![drop_in_inspection(
            "acme.notes",
            PluginInstallStatus::Ready,
            Some(fingerprint()),
            false,
        )];
        page.update(app, |page, cx| page.refresh(cx));
    });
    pump(&runtime, visual);
    let operation = visual.update(|_, app| {
        let page = page.read(app);
        let inspection = page.drop_ins.first().expect("刷新后观察存在");
        assert!(drop_in_confirmable(inspection));
        assert_eq!(
            stored_actions_policy(&overview.installed[&id], Some(inspection)),
            StoredActionsPolicy::ConfirmDropIn
        );
        drop_in_confirmation_operation(inspection).expect("修好文件后应能确认")
    });
    visual.update(|_, app| {
        page.update(app, |page, cx| page.run_operation(operation.clone(), cx));
    });
    pump(&runtime, visual);
    assert_eq!(
        confirm_calls.lock().unwrap().as_slice(),
        &[(id.clone(), fingerprint())]
    );
}

/// If the confirmation fails due to conflicts, the old value will not be retried. Instead, an error message will be displayed, and the system will re-read the status and take another action.
#[gpui_kit::test]
fn stale_drop_in_confirmation_prompts_and_reloads_without_retry(app: &mut TestAppContext) {
    let drop_in = drop_in_inspection(
        "acme.notes",
        PluginInstallStatus::Ready,
        Some(fingerprint()),
        false,
    );
    let mut overview = ExtensionsOverview::default();
    overview.installed.insert(
        drop_in.id.clone(),
        installed_record(PluginInstallStatus::Ready),
    );
    let store = Arc::new(FakeStore::new(overview.clone(), vec![drop_in.clone()]));
    store.conflict_confirmation.store(true, Ordering::SeqCst);
    let state_reads = store.state_reads.clone();
    let inspect_reads = store.inspect_reads.clone();
    let (runtime, page, visual) = page_fixture(app, store, Arc::new(FakeCatalog::default()));
    let operation = drop_in_confirmation_operation(&drop_in).expect("就绪观察应能确认");
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.overview = Some(overview.clone());
            page.drop_ins = vec![drop_in.clone()];
            page.run_operation(operation.clone(), cx);
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.retry_operation.is_none(), "过期指纹不能保留重试入口");
        assert!(page.status_is_warning);
        assert_eq!(
            page.status.as_deref(),
            Some(
                crate::locale::text(
                    "状态已更改，请刷新",
                    "The state has changed; refresh to continue.",
                )
                .as_ref()
            )
        );
        assert!(state_reads.load(Ordering::SeqCst) >= 1);
        assert!(inspect_reads.load(Ordering::SeqCst) >= 1);
    });
}

/// If the directory cache fails, only directory-related errors will be recorded. However, the installed records still need to be manageable.
///
/// @author kongweiguang
#[gpui_kit::test]
fn catalog_failure_does_not_block_installed_state(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.notes").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.state.enabled.insert(id.clone(), false);
    overview
        .installed
        .insert(id.clone(), installed_record(PluginInstallStatus::Ready));
    let store = Arc::new(FakeStore::new(overview, Vec::new()));
    let catalog = Arc::new(FakeCatalog::default());
    catalog.fail_cached.store(true, Ordering::SeqCst);
    let (runtime, page, visual) = page_fixture(app, store, catalog);
    visual.update(|_, app| {
        page.update(app, |page, cx| page.activate(cx));
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.overview.is_some(), "状态读取不能被目录失败阻断");
        assert!(page.catalog_error.is_some(), "目录失败必须单独记录");
        assert!(page.state_error.is_none());
        assert!(!page.busy);
        let rows = page.visible_rows(&[], "");
        assert!(
            rows.iter()
                .any(|row| row.selection == SelectedEntry::Plugin(id.clone())),
            "已安装记录必须保持可见"
        );
        assert_eq!(rows.len(), 1, "已安装记录必须保留可见");
    });
}

/// The failure of the authority status only records status errors; the signed directories can still be accessed, but write operations are disabled due to the status of the gate.
#[gpui_kit::test]
fn state_failure_does_not_block_catalog_browsing(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.notes").unwrap();
    let store = Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new()));
    store.fail_state.store(true, Ordering::SeqCst);
    let catalog = Arc::new(FakeCatalog::default());
    let snapshot = catalog_snapshot(vec![catalog_plugin(id.as_str())]);
    *catalog.cached_snapshot.lock().unwrap() = Some(snapshot.clone());
    *catalog.refresh_snapshot.lock().unwrap() = Some(snapshot.clone());
    let (runtime, page, visual) = page_fixture(app, store, catalog);
    visual.update(|_, app| {
        page.update(app, |page, cx| page.activate(cx));
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.catalog.is_some(), "目录读取不能被状态失败阻断");
        assert!(page.state_error.is_some(), "状态失败必须单独记录");
        assert!(page.catalog_error.is_none());
        assert!(!page.busy);
        assert!(
            page.visible_rows(&snapshot.catalog.plugins, "")
                .iter()
                .any(|row| row.selection == SelectedEntry::Plugin(id.clone())),
            "目录条目必须保持可见"
        );
    });
}

/// The directory and status are handled independently. When the status reading is frozen, the verified signatures in the directory should still be displayed on the page.
///
/// @author kongweiguang
#[gpui_kit::test]
fn catalog_result_lands_before_state_finishes(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.notes").unwrap();
    let store = Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new()));
    let (gate_tx, gate_rx) = oneshot::channel();
    *store.state_gate.lock().unwrap() = Some(gate_rx);
    let catalog = Arc::new(FakeCatalog::default());
    let snapshot = catalog_snapshot(vec![catalog_plugin(id.as_str())]);
    *catalog.cached_snapshot.lock().unwrap() = Some(snapshot.clone());
    let (runtime, page, visual) = page_fixture(app, store, catalog);
    visual.update(|_, app| {
        page.update(app, |page, cx| page.activate(cx));
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.catalog.is_some(), "目录结果必须先独立落地");
        assert!(page.overview.is_none(), "状态读取仍被冻结");
        assert!(page.busy, "任一侧未完成时页面仍应保持忙态");
        assert!(
            page.visible_rows(&snapshot.catalog.plugins, "")
                .iter()
                .any(|row| row.selection == SelectedEntry::Plugin(id.clone())),
            "目录条目无需等待状态即可浏览"
        );
    });
    let _ = gate_tx.send(());
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.overview.is_some(), "放行后状态结果落地");
        assert!(!page.busy, "两侧都结束后释放忙态");
    });
}

/// Leaving the category will advance the generation and cancel the reading; late catalog receipts cannot be written back to the pages that have already been left behind.
#[gpui_kit::test]
fn leaving_section_discards_late_catalog_result(app: &mut TestAppContext) {
    let store = Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new()));
    let catalog = Arc::new(FakeCatalog::default());
    let (gate_tx, gate_rx) = oneshot::channel();
    *catalog.cached_gate.lock().unwrap() = Some(gate_rx);
    let (runtime, page, visual) = page_fixture(app, store, catalog);
    visual.update(|_, app| {
        page.update(app, |page, cx| page.activate(cx));
        page.update(app, |page, cx| page.deactivate(cx));
        assert!(!page.read(app).busy, "离开分类必须释放只读加载忙态");
    });
    let _ = gate_tx.send(());
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.catalog.is_none(), "迟到目录回执不能写回页面");
        assert!(page.catalog_error.is_none(), "取消不能被写成错误");
        assert!(!page.busy);
    });
}

/// Confirm that the fingerprint carried during observation is successfully captured, and read-back the status to confirm the entry has been removed.
#[gpui_kit::test]
fn confirming_drop_in_uses_frozen_observation(app: &mut TestAppContext) {
    let drop_in = drop_in_inspection(
        "acme.notes",
        PluginInstallStatus::Ready,
        Some(fingerprint()),
        false,
    );
    let mut overview = ExtensionsOverview::default();
    overview.installed.insert(
        drop_in.id.clone(),
        installed_record(PluginInstallStatus::Ready),
    );
    let store = Arc::new(FakeStore::new(overview.clone(), vec![drop_in.clone()]));
    let confirm_calls = store.confirm_calls.clone();
    let (runtime, page, visual) = page_fixture(app, store, Arc::new(FakeCatalog::default()));
    let operation = drop_in_confirmation_operation(&drop_in).expect("就绪观察应能确认");
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.overview = Some(overview.clone());
            page.drop_ins = vec![drop_in.clone()];
            page.run_operation(operation.clone(), cx);
        });
    });
    pump(&runtime, visual);
    assert_eq!(
        confirm_calls.lock().unwrap().as_slice(),
        &[(drop_in.id.clone(), fingerprint())]
    );
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.status.is_none(), "确认成功不应留下错误提示");
        assert!(page.retry_operation.is_none());
        assert!(
            page.overview.as_ref().unwrap().installed[&drop_in.id].enabled,
            "确认成功后权威状态必须回读"
        );
        assert!(
            page.drop_ins
                .iter()
                .find(|inspection| inspection.id == drop_in.id)
                .is_some_and(|inspection| inspection.enabled),
            "观察也要刷新，详情不能继续显示确认入口"
        );
    });
}

/// In the empty state, it’s necessary to distinguish between situations where the status is
/// unknown, data reading is in progress, no matches were found during search, no matches were found
/// during classification, directory operations failed, and an empty list was returned. The unified
/// list does not have a “market/installed” category; priorities are determined by the same
/// function.
#[test]
fn empty_state_distinguishes_failure_filter_and_real_empty() {
    assert_eq!(
        empty_state_kind("", None, true, true, false, true, true),
        EmptyStateKind::StateUnknown
    );
    assert_eq!(
        empty_state_kind("", None, true, false, false, false, false),
        EmptyStateKind::StateReading
    );
    assert_eq!(
        empty_state_kind("x", None, true, true, false, true, false),
        EmptyStateKind::SearchNoMatch
    );
    assert_eq!(
        empty_state_kind("", None, false, true, true, true, false),
        EmptyStateKind::CatalogReading
    );
    assert_eq!(
        empty_state_kind("", None, false, true, false, true, false),
        EmptyStateKind::CatalogUnavailable
    );
    assert_eq!(
        empty_state_kind("", None, false, false, true, true, false),
        EmptyStateKind::CatalogReading
    );
    assert_eq!(
        empty_state_kind("", None, false, false, false, true, false),
        EmptyStateKind::CatalogUnavailable
    );
    assert_eq!(
        empty_state_kind("", Some("dev"), true, false, false, true, false),
        EmptyStateKind::CategoryEmpty("dev".to_owned())
    );
    assert_eq!(
        empty_state_kind("", None, true, false, false, true, false),
        EmptyStateKind::Empty
    );
}

/// When the status is unknown, the page header will only indicate “Unconfirmed”. Therefore, it’s not possible to use staticly defined quantities to represent the total number of installations.
#[gpui_kit::test]
fn header_status_marks_unknown_state(app: &mut TestAppContext) {
    let (_, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(ExtensionsOverview::default());
            page.state_error = Some("状态不可读".to_owned());
        });
        assert_eq!(
            page.read(app).header_status(),
            Some(crate::locale::text(
                "已安装状态未确认",
                "Installed state unconfirmed"
            ))
        );
        page.update(app, |page, _| page.state_error = None);
        assert!(page.read(app).header_status().is_none());
    });
}

/// During the first installation, only one submission fact will be retained after the system restarts. The message “Not installed/available version, takes effect after restart” will no longer appear.
#[test]
fn pending_first_install_status_is_single_submission_fact() {
    let plugin = catalog_plugin("acme.market-two");
    let available = selection(&plugin, "1.0.0", Some(&test_identity())).expect("可安装版本");
    let install = PendingPluginOperation::Install {
        version: Some(PluginVersion::parse("1.0.0").unwrap()),
    };
    let first = detail_version_line(Some(&available), None, Some(&install));
    assert!(
        first.contains("安装已提交") || first.contains("Installation submitted"),
        "{first}"
    );
    assert!(
        first.contains("重启后生效") || first.contains("Restart required"),
        "{first}"
    );
    assert!(
        !first.contains("未安装") && !first.contains("Not installed"),
        "{first}"
    );
    assert!(
        !first.contains("v1.0.0"),
        "首次安装待重启不再重复版本: {first}"
    );

    let mut installed = installed_record(PluginInstallStatus::Ready);
    installed.version = Some(PluginVersion::parse("0.9.0").unwrap());
    let update = PendingPluginOperation::Update {
        version: Some(PluginVersion::parse("1.1.0").unwrap()),
    };
    let update = detail_version_line(Some(&available), Some(&installed), Some(&update));
    assert!(update.contains("0.9.0"), "{update}");
    assert!(update.contains("1.1.0"), "{update}");
    assert!(
        !update.contains("v1.0.0"),
        "更新目标必须取 pending 记录而不是目录版本: {update}"
    );
    assert!(
        !update.contains("可用") && !update.contains("Available"),
        "更新待重启不再重复可用版本口径: {update}"
    );
}

/// The restart message should reflect the actual changes made; unmounting cannot be referred to as "updating to."
#[test]
fn pending_version_line_distinguishes_change_kind() {
    let plugin = catalog_plugin("acme.market-two");
    let available = selection(&plugin, "1.0.0", Some(&test_identity())).expect("可安装版本");
    let mut installed = installed_record(PluginInstallStatus::Ready);
    installed.version = Some(PluginVersion::parse("0.9.0").unwrap());

    let update = PendingPluginOperation::Update {
        version: Some(PluginVersion::parse("1.1.0").unwrap()),
    };
    let update_line = detail_version_line(Some(&available), Some(&installed), Some(&update));
    assert!(
        update_line.contains("当前 v0.9.0") || update_line.contains("Current v0.9.0"),
        "{update_line}"
    );
    assert!(
        update_line.contains("更新至 v1.1.0") || update_line.contains("Update to v1.1.0"),
        "{update_line}"
    );
    assert!(!update_line.contains("v1.0.0"), "{update_line}");
    assert!(
        !update_line.contains("安装已提交") && !update_line.contains("Installation submitted"),
        "{update_line}"
    );

    installed.version = Some(PluginVersion::parse("1.0.0").unwrap());
    let line = detail_version_line(
        Some(&available),
        Some(&installed),
        Some(&PendingPluginOperation::Remove),
    );
    assert!(
        line.contains("变更已提交") || line.contains("Change submitted"),
        "{line}"
    );
    assert!(
        !line.contains("更新至") && !line.contains("Update to"),
        "{line}"
    );
    assert!(
        !line.contains("安装已提交") && !line.contains("Installation submitted"),
        "{line}"
    );
}

#[gpui_kit::test]
fn detail_install_action_is_compact_and_left_aligned(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.aa").unwrap();
    let snapshot = catalog_snapshot(vec![catalog_plugin(id.as_str())]);
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
        page.update(app, |page, cx| {
            page.select(SelectedEntry::Plugin(id.clone()), cx)
        });
    });
    pump(&runtime, visual);
    let install = visual
        .debug_bounds("extension-install")
        .expect("安装按钮可见");
    let repository = visual
        .debug_bounds("extension-repository")
        .expect("仓库链接可见");
    let actions = visual
        .debug_bounds("extension-detail-actions")
        .expect("动作栏可见");
    assert!(
        install.size.width < px(240.),
        "主按钮不应撑满详情栏: {:?}",
        install.size
    );
    assert_eq!(
        install.origin.x, actions.origin.x,
        "主按钮应贴在动作栏左边缘，而不是被居中或拉满"
    );
    assert!(
        repository.origin.x >= install.origin.x
            && repository.origin.x < actions.origin.x + actions.size.width,
        "仓库链接应留在同一动作栏内: install={:?} repository={:?} actions={:?}",
        install.origin,
        repository.origin,
        actions
    );
}

/// The sources of products come from various stores, and they are displayed in a more comprehensive
/// manner on the menu. There is no need to switch between different widths; this does not affect
/// the layout of the pages at all. Additionally, frequent operations are not re-painted onto the
/// screen, thereby avoiding any issues related to excessive rendering or refresh/restart
/// requirements.
#[gpui_kit::test]
fn header_more_menu_lists_source_and_file_at_all_widths(app: &mut TestAppContext) {
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(empty_catalog_snapshot());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
    });
    pump(&runtime, visual);
    let source = crate::locale::text("商店来源…", "Store source…");
    let file = crate::locale::text("从文件安装…", "Install from file…");
    for stage in ["宽窗", "窄窗"] {
        if stage == "窄窗" {
            visual.simulate_resize(size(px(400.), px(600.)));
            pump(&runtime, visual);
        }
        let more = visual
            .debug_bounds("extensions-more")
            .unwrap_or_else(|| panic!("{stage}必须保留更多菜单入口"));
        assert!(
            visual.debug_bounds("extensions-source").is_none(),
            "{stage}不应再平铺商店来源文字按钮"
        );
        visual.simulate_click(more.center(), Modifiers::default());
        pump(&runtime, visual);
        let labels = visible_menu_labels(visual);
        assert!(
            labels.iter().any(|label| label == source.as_ref()),
            "{stage}更多菜单必须包含商店来源: {labels:?}"
        );
        assert!(
            labels.iter().any(|label| label == file.as_ref()),
            "{stage}更多菜单必须包含从文件安装: {labels:?}"
        );
        // After closing the menu, proceed to the next width setting. The Escape key-related actions are handled by the top-level menu of Kit.
        visual.simulate_keystrokes("escape");
        pump(&runtime, visual);
    }
}

/// Both wide and narrow versions of the store entrance must be accessed through the editor. It’s
/// not enough to simply verify that the menu text exists; the order of menu items doesn’t
/// matter—the positioning is determined by the text content.
#[gpui_kit::test]
fn catalog_source_menu_entry_opens_editor_at_all_widths(app: &mut TestAppContext) {
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(empty_catalog_snapshot());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
    });
    pump(&runtime, visual);
    let label = crate::locale::text("商店来源…", "Store source…");
    for stage in ["宽窗", "窄窗"] {
        if stage == "窄窗" {
            visual.simulate_resize(size(px(400.), px(600.)));
            pump(&runtime, visual);
        }
        let more = visual
            .debug_bounds("extensions-more")
            .unwrap_or_else(|| panic!("{stage}更多入口可见"));
        visual.simulate_click(more.center(), Modifiers::default());
        pump(&runtime, visual);
        click_menu_item(visual, label.as_ref());
        pump(&runtime, visual);
        assert!(
            visual.update(|_, app| page.read(app).source_dialog_open),
            "{stage}菜单项必须能打开来源编辑"
        );
        visual.update(|_, app| {
            page.update(app, |page, cx| page.close_source_dialog(cx));
        });
        pump(&runtime, visual);
    }
}

/// After removing the standalone toolbar exclamation mark, status and install errors must still retain their reason and recovery entry: moved into
/// the header subtitle, expanding the same retry/refresh buttons on click.
#[gpui_kit::test]
fn state_error_recovery_lives_in_header_instead_of_toolbar(app: &mut TestAppContext) {
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(empty_catalog_snapshot());
            page.overview = Some(ExtensionsOverview::default());
            page.state_error = Some("状态不可读".to_owned());
            page.active = true;
        });
    });
    pump(&runtime, visual);
    let status = visual
        .debug_bounds("extensions-status")
        .expect("状态错误必须保留可点击入口");
    let toolbar = visual
        .debug_bounds("extensions-search")
        .expect("工具栏搜索可见");
    assert!(
        status.origin.y + status.size.height <= toolbar.origin.y,
        "恢复入口应位于页头而不是工具栏: status={status:?} toolbar={toolbar:?}"
    );
    visual.simulate_click(status.center(), Modifiers::default());
    pump(&runtime, visual);
    assert!(
        visual.debug_bounds("extensions-status-retry").is_some(),
        "打开页头入口后必须出现刷新状态的恢复按钮"
    );
    // The text and status information for the entry come from the same page status. The fact that
    // the retry button is accessible indicates that the hidden “unique recovery path” isn’t the
    // only solution. The reason for the error remains visible in the popover, along with the error
    // message related to that status.
    visual.update(|_, app| {
        let page = page.read(app);
        assert_eq!(page.state_error.as_deref(), Some("状态不可读"));
    });
}

#[gpui_kit::test]
fn catalog_source_editor_prefills_and_focuses_input(app: &mut TestAppContext) {
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(empty_catalog_snapshot());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        page.update(app, |page, cx| page.open_source_editor(window, cx));
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        let input = page.read(app).source_input.clone();
        assert!(page.read(app).source_dialog_open);
        assert_eq!(input.read(app).value().to_string(), "");
        assert!(
            input.read(app).focus_handle(app).is_focused(window),
            "打开弹层后焦点必须交给 URL 输入"
        );
    });
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.service
                .set_source_url("https://mirror.example.com/catalog.json")
                .expect("测试来源可切换");
            page.close_source_dialog(cx);
        });
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        page.update(app, |page, cx| page.open_source_editor(window, cx));
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let input = page.read(app).source_input.clone();
        assert_eq!(
            input.read(app).value().to_string(),
            "https://mirror.example.com/catalog.json",
            "自定义来源必须回填实际地址"
        );
    });
}

/// The setting to wait for the confirmation message before switching to the new operating state has been successful. The old directory has been cleared, and the new source has been updated.
#[gpui_kit::test]
fn catalog_source_save_success_switches_source_and_refreshes(app: &mut TestAppContext) {
    let catalog = Arc::new(FakeCatalog::default());
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        catalog.clone(),
    );
    let old = "https://old.example.com/catalog.json";
    let new = "https://mirror.example.com/catalog.json";
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(empty_catalog_snapshot());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
            page.service.set_source_url(old).expect("旧来源可设置");
        });
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        page.update(app, |page, cx| page.open_source_editor(window, cx));
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        page.update(app, |page, cx| {
            page.source_input
                .update(cx, |input, cx| input.set_value(new, window, cx));
            page.request_source_save(cx);
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert_eq!(page.source_pending.as_deref(), Some(new));
        assert!(page.source_saving, "提交后必须进入保存中");
        assert_eq!(page.current_source_url(), old, "回执前不得提前切换来源");
    });
    visual.update(|_, app| {
        page.update(app, |page, cx| page.apply_catalog_source(new, cx));
    });
    pump(&runtime, visual);
    assert_eq!(
        catalog.refresh_calls.load(Ordering::SeqCst),
        1,
        "来源切换后必须刷新新目录"
    );
    visual.update(|_, app| {
        let page = page.read(app);
        assert_eq!(page.current_source_url(), new);
        assert!(!page.source_dialog_open);
        assert!(!page.source_saving);
        assert!(page.source_pending.is_none());
        assert!(page.catalog.is_none(), "旧来源目录必须整体失效");
    });
}

/// If the saving fails, the input parameters and the current effective sources will be retained. Only the reason for the failure will be displayed; no silent successful results will be returned.
#[gpui_kit::test]
fn catalog_source_save_failure_keeps_source_and_input(app: &mut TestAppContext) {
    let catalog = Arc::new(FakeCatalog::default());
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        catalog.clone(),
    );
    let old = "https://old.example.com/catalog.json";
    let new = "https://mirror.example.com/catalog.json";
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(empty_catalog_snapshot());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
            page.service.set_source_url(old).expect("旧来源可设置");
        });
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        page.update(app, |page, cx| page.open_source_editor(window, cx));
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        page.update(app, |page, cx| {
            page.source_input
                .update(cx, |input, cx| input.set_value(new, window, cx));
            page.request_source_save(cx);
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.fail_catalog_source_save("网络不可用".to_owned(), cx)
        });
    });
    pump(&runtime, visual);
    assert_eq!(catalog.refresh_calls.load(Ordering::SeqCst), 0);
    visual.update(|_, app| {
        let page = page.read(app);
        assert_eq!(page.current_source_url(), old, "失败不得切换当前来源");
        assert_eq!(page.source_error.as_deref(), Some("网络不可用"));
        assert!(page.source_dialog_open, "失败后弹层保持打开");
        assert!(!page.source_saving);
        assert!(page.source_pending.is_none());
        assert_eq!(
            page.source_input.read(app).value().to_string(),
            new,
            "失败必须保留用户输入"
        );
    });
}

/// The receipt of failed saves after leaving the category only exists in the popover state. When
/// reopening the editor, it is necessary to retain the reason for the failure, discard any old
/// pending tasks, and prevent the automatic replay or reuse of failed submissions.
#[gpui_kit::test]
fn catalog_source_reopen_keeps_background_failure_without_reusing_pending(
    app: &mut TestAppContext,
) {
    let catalog = Arc::new(FakeCatalog::default());
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        catalog,
    );
    let old = "https://old.example.com/catalog.json";
    let new = "https://mirror.example.com/catalog.json";
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(empty_catalog_snapshot());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
            page.service.set_source_url(old).expect("旧来源可设置");
        });
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        page.update(app, |page, cx| page.open_source_editor(window, cx));
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        page.update(app, |page, cx| {
            page.source_input
                .update(cx, |input, cx| input.set_value(new, window, cx));
            page.request_source_save(cx);
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            assert!(page.source_saving, "提交后必须进入保存中");
            // Simulate user departure by setting the popover to hide and saving the data in the background for continued read-back.
            page.close_source_dialog(cx);
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.fail_catalog_source_save("回读失败".to_owned(), cx)
        });
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        page.update(app, |page, cx| page.open_source_editor(window, cx));
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert_eq!(
            page.source_error.as_deref(),
            Some("回读失败"),
            "重开编辑器不能吞掉后台失败原因"
        );
        assert!(page.source_pending.is_none(), "重开不能复用失败提交");
        assert!(!page.source_saving);
        assert_eq!(page.current_source_url(), old, "失败回执不能切换当前来源");
        assert!(page.source_dialog_open);
    });
}

/// Resumed to using the default behavior, where empty strings are used for submission. After successful execution, the source value will be returned as part of the application’s official constants.
#[gpui_kit::test]
fn catalog_source_restore_default_applies_official_source(app: &mut TestAppContext) {
    let catalog = Arc::new(FakeCatalog::default());
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        catalog.clone(),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(empty_catalog_snapshot());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
            page.service
                .set_source_url("https://mirror.example.com/catalog.json")
                .expect("自定义来源可设置");
        });
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        page.update(app, |page, cx| page.open_source_editor(window, cx));
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        page.update(app, |page, cx| {
            page.source_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            page.request_source_save(cx);
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        page.update(app, |page, cx| page.apply_catalog_source("", cx));
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        assert_eq!(
            page.read(app).current_source_url(),
            DEFAULT_PLUGIN_CATALOG_URL,
            "空串必须回到官方来源"
        );
    });
}

/// During the writing process, the source editing cannot be opened. After it is closed, the popover cannot be reopened to restore its state. During saving, repeated submissions are not allowed.
#[gpui_kit::test]
fn catalog_source_editor_respects_gates_and_close_cancels_open(app: &mut TestAppContext) {
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|window, app| {
        page.update(app, |page, cx| {
            page.writing = true;
            page.open_source_editor(window, cx);
            assert!(!page.source_dialog_open, "写入期间不能打开来源编辑");
            page.writing = false;
            page.open_source_editor(window, cx);
            assert!(page.source_dialog_open);
            // Close the generation before actually executing it. The generation must cause the old callbacks to become ineffective.
            page.close_source_dialog(cx);
            page.source_saving = true;
            page.request_source_save(cx);
            assert!(page.source_pending.is_none(), "保存中不能重复提交");
        });
    });
    pump(&runtime, visual);
    assert!(
        !visual.update(|_, app| page.read(app).source_dialog_open),
        "关闭后延迟打开不能复活弹层"
    );
}

/// The narrow window return entry must maintain a fixed width and be positioned on the left side. It cannot be centered when the details panel fills the entire space.
#[gpui_kit::test]
fn narrow_back_to_list_stays_content_sized(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.aa").unwrap();
    let snapshot = catalog_snapshot(vec![catalog_plugin(id.as_str())]);
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
        page.update(app, |page, cx| {
            page.select(SelectedEntry::Plugin(id.clone()), cx)
        });
    });
    visual.simulate_resize(size(px(400.), px(600.)));
    pump(&runtime, visual);
    let back = visual
        .debug_bounds("extension-back-to-list")
        .expect("窄窗返回入口可见");
    assert!(
        back.size.width < px(200.),
        "返回入口不应被行容器拉满: {:?}",
        back.size
    );
}

/// The keyboard scroll index is directly reused for rendering entries: The group title occupies one sub-element sequence number, and folded groups only retain their titles.
#[test]
fn list_entries_keep_header_and_row_indices_aligned() {
    // The group affiliation is now indicated through adjacent header entries. The row structure no
    // longer carries information about the group to which it belongs. The retention of these
    // parameters is merely for clarity, so that the caller can easily determine which group the row
    // belongs to.
    fn row(_group: RowGroup, id: &str) -> ExtensionRow {
        ExtensionRow {
            element_key: id.to_owned(),
            selection: SelectedEntry::Plugin(PluginId::parse(id).unwrap()),
            icon: crate::plugins::tools::ToolIcon::builtin(gpui_kit::assets::IconName::Puzzle),
            name: id.to_owned(),
            description: String::new(),
            progress: None,
            status: None,
            action: None,
            installing: false,
            cancel_enabled: false,
            selected: false,
        }
    }
    let entries = vec![
        ListEntry::Header {
            group: RowGroup::External,
            count: 2,
        },
        ListEntry::Row(Box::new(row(RowGroup::External, "acme.cc"))),
        ListEntry::Row(Box::new(row(RowGroup::External, "acme.dd"))),
        ListEntry::Header {
            group: RowGroup::Market,
            count: 1,
        },
        ListEntry::Row(Box::new(row(RowGroup::Market, "acme.aa"))),
    ];
    assert_eq!(row_entry_indices(&entries), vec![1, 2, 4]);
}

/// Now, the system uses trusted directory metadata in case of line priority situations. It is not possible to display market plugins as mere IDs or indicating that the directory is unavailable.
#[gpui_kit::test]
fn installed_rows_prefer_catalog_metadata(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.notes").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.state.enabled.insert(id.clone(), false);
    overview
        .installed
        .insert(id.clone(), installed_record(PluginInstallStatus::Ready));
    let mut plugin = catalog_plugin(id.as_str());
    plugin.name.insert("en".to_owned(), "Notes".to_owned());
    plugin
        .description
        .insert("en".to_owned(), "Search your notes".to_owned());
    let snapshot = catalog_snapshot(vec![plugin]);
    let (_, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(overview.clone(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
        });
        let rows = page.read(app).visible_rows(&snapshot.catalog.plugins, "");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "Notes");
        assert_eq!(rows[0].description, "Search your notes");

        page.update(app, |page, _| page.catalog = None);
        let rows = page.read(app).visible_rows(&[], "");
        assert!(
            rows[0].description.contains("本地安装或目录中不可用")
                || rows[0].description.contains("unavailable in the catalog"),
            "{}",
            rows[0].description
        );
    });
}

/// The narrow window direction keys only highlight the selected item and keep the list visible; clicking or pressing Enter will open the details.
#[gpui_kit::test]
fn narrow_arrow_selection_keeps_list_visible(app: &mut TestAppContext) {
    let first = PluginId::parse("acme.aa").unwrap();
    let second = PluginId::parse("acme.bb").unwrap();
    let snapshot = catalog_snapshot(vec![
        catalog_plugin(first.as_str()),
        catalog_plugin(second.as_str()),
    ]);
    let (_, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
            page.content_width.set(Some(px(100.)));
        });
        page.update(app, |page, cx| {
            page.select_entry(SelectedEntry::Plugin(first.clone()), false, false, cx)
        });
        page.update(app, |page, cx| page.move_selection(1, false, cx));
        let page = page.read(app);
        assert_eq!(page.selected, Some(SelectedEntry::Plugin(second.clone())));
        assert!(page.back_to_list, "窄窗方向键不能立刻隐藏列表");
    });
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.select(SelectedEntry::Plugin(second.clone()), cx)
        });
        assert!(!page.read(app).back_to_list, "显式选择应打开详情");
    });
}

/// When the authority status is unknown, the central gate must reject any write operations from old frames, rather than relying solely on the button being disabled.
#[gpui_kit::test]
fn write_gate_blocks_operations_when_state_unknown(app: &mut TestAppContext) {
    let store = Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new()));
    let change_calls = store.change_calls.clone();
    let (_, page, visual) = page_fixture(app, store, Arc::new(FakeCatalog::default()));
    let sftp = PluginId::parse("kerminal.sftp").unwrap();
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.overview = Some(ExtensionsOverview::default());
            page.state_error = Some("状态不可读".to_owned());
            page.active = true;
            page.run_operation(Operation::Change(ExtensionChange::Enable(sftp.clone())), cx);
        });
        let page = page.read(app);
        assert!(!page.busy);
        assert!(!page.writing);
        assert!(page.status.is_none(), "门禁拒绝不应伪造错误");
    });
    assert_eq!(change_calls.load(Ordering::SeqCst), 0);

    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.overview = None;
            page.state_error = None;
            page.run_operation(Operation::Change(ExtensionChange::Enable(sftp.clone())), cx);
        });
    });
    assert_eq!(change_calls.load(Ordering::SeqCst), 0);
}

/// All write-in entries are disabled after submission, but when the read-back fails; they will be restored only after a successful secure read-back.
#[gpui_kit::test]
fn committed_readback_failure_blocks_writes_until_refresh(app: &mut TestAppContext) {
    let store = Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new()));
    store.fail_state_after_change.store(true, Ordering::SeqCst);
    let change_calls = store.change_calls.clone();
    let fail_state = store.fail_state.clone();
    let (runtime, page, visual) = page_fixture(app, store, Arc::new(FakeCatalog::default()));
    let sftp = PluginId::parse("kerminal.sftp").unwrap();
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
            page.run_operation(Operation::Change(ExtensionChange::Enable(sftp.clone())), cx);
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.state_error.is_some(), "回读失败必须停写");
        assert!(!page.busy);
        assert!(!page.writing);
        assert!(page.retry_operation.is_none(), "已提交事实不能变成重试");
        assert!(
            page.status
                .as_deref()
                .is_some_and(|status| status.contains("已提交") || status.contains("committed")),
            "{:?}",
            page.status
        );
    });
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.run_operation(
                Operation::Change(ExtensionChange::Disable(sftp.clone())),
                cx,
            );
        });
    });
    assert_eq!(
        change_calls.load(Ordering::SeqCst),
        1,
        "状态未知时第二次写入必须被门禁拒绝"
    );

    // Recovery path: After the status is restored in the storage, the status will be refreshed, and the gate will be released.
    fail_state.store(false, Ordering::SeqCst);
    visual.update(|_, app| page.update(app, |page, cx| page.activate(cx)));
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.state_error.is_none());
        assert!(page.overview.is_some());
    });
}

/// Re-entering the expanded category does not erase any pending cleanup warnings or retry attempts. The entry point should be reserved for user use.
#[gpui_kit::test]
fn activate_preserves_cleanup_warning_and_retry(app: &mut TestAppContext) {
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    let id = PluginId::parse("acme.notes").unwrap();
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.status = Some("插件包残留未清理".to_owned());
            page.status_is_warning = true;
            page.feedback_entry = Some(SelectedEntry::Plugin(id.clone()));
            page.retry_operation = Some(RetryOperation {
                operation: Operation::Change(ExtensionChange::Enable(id.clone())),
                feedback: Some(SelectedEntry::Plugin(id.clone())),
            });
            page.activate(cx);
        });
        let page = page.read(app);
        assert_eq!(page.status.as_deref(), Some("插件包残留未清理"));
        assert!(page.status_is_warning);
        assert_eq!(page.feedback_entry, Some(SelectedEntry::Plugin(id.clone())));
        assert!(page.retry_operation.is_some());
    });
    // The initial cleanup will trigger an on-demand refresh; the refresh operation only affects read-only directories, and it cannot automatically clean up unprocessed retry intentions.
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert_eq!(page.status.as_deref(), Some("插件包残留未清理"));
        assert!(page.status_is_warning);
        assert!(page.retry_operation.is_some());
    });
}

/// For unknown submission cases, do not retry blindly. After a successful read-back, clear the write-blocking gate, but keep the prompt.
#[gpui_kit::test]
fn outcome_unknown_reads_back_and_clears_retry(app: &mut TestAppContext) {
    let store = Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new()));
    store.change_outcome_unknown.store(true, Ordering::SeqCst);
    let change_calls = store.change_calls.clone();
    let state_reads = store.state_reads.clone();
    let (runtime, page, visual) = page_fixture(app, store, Arc::new(FakeCatalog::default()));
    let sftp = PluginId::parse("kerminal.sftp").unwrap();
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
            page.run_operation(Operation::Change(ExtensionChange::Enable(sftp.clone())), cx);
        });
    });
    pump(&runtime, visual);
    // The safe read-back after submission contains two tasks: status and drop-in. Proceeding
    // further, it is confirmed that the disk reading busy state has been released. Only when the
    // second write operation is completed can it be proven that the gate has truly been restored.
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.busy, "回读完成后读盘忙态必须释放");
        assert!(page.retry_operation.is_none(), "未知提交不能保留重试");
        assert!(page.state_error.is_none(), "安全回读成功后应解除停写门禁");
        assert!(page.status.is_some());
        assert!(state_reads.load(Ordering::SeqCst) >= 1);
    });
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.run_operation(
                Operation::Change(ExtensionChange::Disable(sftp.clone())),
                cx,
            );
        });
        assert!(page.read(app).busy, "回读成功后写入口应恢复");
    });
    pump(&runtime, visual);
    assert_eq!(
        change_calls.load(Ordering::SeqCst),
        2,
        "回读成功后写入口应恢复"
    );
}

/// The refresh operation of the market network only involves reading data, and does not require any write operations. The local management system can continue to function during the refresh process.
#[gpui_kit::test]
fn catalog_refresh_does_not_hold_write_busy(app: &mut TestAppContext) {
    let store = Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new()));
    let (state_tx, state_rx) = oneshot::channel();
    *store.state_gate.lock().unwrap() = Some(state_rx);
    let catalog = Arc::new(FakeCatalog::default());
    let snapshot = empty_catalog_snapshot();
    *catalog.refresh_snapshot.lock().unwrap() = Some(snapshot.clone());
    let (refresh_tx, refresh_rx) = oneshot::channel();
    *catalog.refresh_gate.lock().unwrap() = Some(refresh_rx);
    let refresh_calls = catalog.refresh_calls.clone();
    let (runtime, page, visual) = page_fixture(app, store, catalog);
    let sftp = PluginId::parse("kerminal.sftp").unwrap();
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(ExtensionsOverview::default());
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
        page.update(app, |page, cx| page.refresh(cx));
        let page = page.read(app);
        assert!(page.refreshing);
        assert!(!page.busy, "目录刷新不能占用写忙态");
    });
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.run_operation(Operation::Change(ExtensionChange::Enable(sftp.clone())), cx);
        });
        let page = page.read(app);
        assert!(page.busy);
        assert!(page.writing, "刷新期间本地写入应被允许");
    });
    let _ = refresh_tx.send(());
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.refreshing);
        assert!(page.busy, "刷新收尾不能释放正在写入的 busy");
        assert!(page.writing);
    });
    let _ = state_tx.send(());
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.busy);
        assert!(!page.writing);
        assert_eq!(
            page.overview
                .as_ref()
                .and_then(|overview| overview.state.enabled.get(&sftp)),
            Some(&true)
        );
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    });
}

/// After the directory refresh fails, the refresh button with the same fixed size will be tried
/// again immediately. If the attempt still fails, no new error messages will be displayed, and the
/// old directory and selected items will not be cleared. The position of the header and toolbar
/// remains unchanged. Additionally, the tooltip for the “Enter” button remains visible, ensuring
/// that the interface is accessible to all users.
#[gpui_kit::test]
fn catalog_refresh_failure_retries_from_same_button_without_moving_list(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.notes").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.state.enabled.insert(id.clone(), false);
    overview
        .installed
        .insert(id.clone(), installed_record(PluginInstallStatus::Ready));
    let catalog = Arc::new(FakeCatalog::default());
    let snapshot = catalog_snapshot(vec![catalog_plugin(id.as_str())]);
    *catalog.cached_snapshot.lock().unwrap() = Some(snapshot.clone());
    let refresh_calls = catalog.refresh_calls.clone();
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(overview.clone(), Vec::new())),
        catalog.clone(),
    );
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(overview.clone());
            page.active = true;
            page.select_entry(SelectedEntry::Plugin(id.clone()), false, false, cx);
        });
    });
    // Verifying fixed slots under the narrow window: If an error occurs, it is not possible to push the toolbar and the list below down.
    visual.simulate_resize(size(px(400.), px(600.)));
    pump(&runtime, visual);
    let search_before = visual
        .debug_bounds("extensions-search")
        .expect("工具栏搜索可见");
    let refresh_before = visual
        .debug_bounds("extensions-refresh")
        .expect("刷新按钮可见");
    visual.simulate_click(refresh_before.center(), Modifiers::default());
    pump(&runtime, visual);
    assert_eq!(
        refresh_calls.load(Ordering::SeqCst),
        1,
        "第一次点击必须真实请求目录"
    );
    let error = visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.refreshing, "失败后必须结束刷新忙态");
        assert!(!page.busy, "只读刷新失败不能留下页面忙态");
        assert!(page.catalog.is_some(), "失败不能清空旧目录");
        assert_eq!(
            page.selected,
            Some(SelectedEntry::Plugin(id.clone())),
            "失败不能丢掉当前选择"
        );
        page.catalog_error.clone().expect("失败必须记录原因")
    });
    let search_after = visual
        .debug_bounds("extensions-search")
        .expect("失败后工具栏搜索仍可见");
    let refresh_after = visual
        .debug_bounds("extensions-refresh")
        .expect("失败后刷新按钮仍可见");
    assert_eq!(
        (search_after.origin, search_after.size),
        (search_before.origin, search_before.size),
        "失败不能挤动工具栏或下方列表"
    );
    assert_eq!(
        (refresh_after.origin, refresh_after.size),
        (refresh_before.origin, refresh_before.size),
        "刷新按钮必须保持固定尺寸"
    );
    // Errors are only displayed as tooltips or alternative names for the same button. No additional exclamation marks or error messages are displayed.
    let expected = crate::locale::text(
        format!("刷新目录失败：{error}。点击重试"),
        format!("Catalog refresh failed: {error}. Click to retry."),
    );
    visual.update(|window, _| {
        let found = gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .any(|node| {
                node.visible()
                    && node.role() == Some(Role::Button)
                    && node.label().is_some_and(|label| label == expected.as_ref())
            });
        assert!(found, "刷新按钮的无障碍名必须包含失败原因与重试动作");
    });
    // Let the next refresh attempt succeed. By clicking the same button again, we can ensure that the same entry is used for the subsequent retry.
    *catalog.refresh_snapshot.lock().unwrap() = Some(snapshot.clone());
    visual.simulate_click(refresh_after.center(), Modifiers::default());
    pump(&runtime, visual);
    assert_eq!(
        refresh_calls.load(Ordering::SeqCst),
        2,
        "同一刷新按钮必须立即发起第二次请求"
    );
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.catalog_error.is_none(), "重试成功后必须清除目录错误");
        assert!(!page.refreshing);
        assert!(!page.busy);
        assert!(page.catalog.is_some());
        assert_eq!(
            page.selected,
            Some(SelectedEntry::Plugin(id.clone())),
            "重试成功仍应保留选择"
        );
    });
}

/// The fallback is the old cache that remains after a network failure. It isn’t a successful
/// refresh: it retains the directory being viewed, the selected options, and no additional retry
/// options. Only the fixed refresh button will report an error in place; no additional subheaders
/// or second retry options are added.
#[gpui_kit::test]
fn catalog_stale_fallback_keeps_state_and_retries_from_same_button(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.notes").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.state.enabled.insert(id.clone(), false);
    overview
        .installed
        .insert(id.clone(), installed_record(PluginInstallStatus::Ready));
    let catalog = Arc::new(FakeCatalog::default());
    let fresh = {
        let mut snapshot = catalog_snapshot(vec![catalog_plugin(id.as_str())]);
        snapshot.fetched_at = 1_700_000_000;
        snapshot
    };
    let mut stale = fresh.clone();
    stale.stale = true;
    // The cached data and the directory being viewed on the interface are not the same. The `fetched_at` value only changes when the actual replacement occurs.
    stale.fetched_at = 42;
    *catalog.cached_snapshot.lock().unwrap() = Some(fresh.clone());
    *catalog.refresh_snapshot.lock().unwrap() = Some(stale);
    let refresh_calls = catalog.refresh_calls.clone();
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(overview.clone(), Vec::new())),
        catalog.clone(),
    );
    let retry = RetryOperation {
        operation: Operation::Change(ExtensionChange::Enable(id.clone())),
        feedback: Some(SelectedEntry::Plugin(id.clone())),
    };
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.catalog = Some(fresh.clone());
            page.overview = Some(overview.clone());
            page.active = true;
            page.select_entry(SelectedEntry::Plugin(id.clone()), false, false, cx);
            page.retry_operation = Some(retry);
        });
    });
    // Similar to the actual failure path, the narrow window validation for fixed slots also results in “stale” status, without any additional subtitles or errors being generated.
    visual.simulate_resize(size(px(400.), px(600.)));
    pump(&runtime, visual);
    let search_before = visual
        .debug_bounds("extensions-search")
        .expect("工具栏搜索可见");
    let refresh_before = visual
        .debug_bounds("extensions-refresh")
        .expect("刷新按钮可见");
    visual.simulate_click(refresh_before.center(), Modifiers::default());
    pump(&runtime, visual);
    assert_eq!(
        refresh_calls.load(Ordering::SeqCst),
        1,
        "第一次点击必须真实请求目录"
    );
    let (error, header) = visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.refreshing, "stale 回退后必须结束刷新忙态");
        assert!(!page.busy, "只读刷新不能留下页面忙态");
        assert!(page.offline, "stale 回退必须阻止基于过期目录更新");
        assert_eq!(
            page.catalog.as_ref().map(|snapshot| snapshot.fetched_at),
            Some(1_700_000_000),
            "stale 回退不能替换正在查看的目录"
        );
        assert_eq!(
            page.selected,
            Some(SelectedEntry::Plugin(id.clone())),
            "stale 回退不能丢掉当前选择"
        );
        assert!(
            matches!(
                &page.retry_operation,
                Some(RetryOperation {
                    operation: Operation::Change(ExtensionChange::Enable(retry_id)),
                    ..
                }) if retry_id == &id
            ),
            "目录失败不能清掉非目录操作的重试"
        );
        (
            page.catalog_error.clone().expect("stale 回退必须记录原因"),
            page.header_status(),
        )
    });
    assert!(header.is_none(), "stale 回退不能新增“离线缓存”等页头副标题");
    let search_after = visual
        .debug_bounds("extensions-search")
        .expect("stale 回退后工具栏搜索仍可见");
    let refresh_after = visual
        .debug_bounds("extensions-refresh")
        .expect("stale 回退后刷新按钮仍可见");
    assert_eq!(
        (search_after.origin, search_after.size),
        (search_before.origin, search_before.size),
        "stale 回退不能挤动工具栏或下方列表"
    );
    assert_eq!(
        (refresh_after.origin, refresh_after.size),
        (refresh_before.origin, refresh_before.size),
        "刷新按钮必须保持固定尺寸与位置"
    );
    let expected = crate::locale::text(
        format!("刷新目录失败：{error}。点击重试"),
        format!("Catalog refresh failed: {error}. Click to retry."),
    );
    visual.update(|window, _| {
        let found = gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .any(|node| {
                node.visible()
                    && node.role() == Some(Role::Button)
                    && node.label().is_some_and(|label| label == expected.as_ref())
            });
        assert!(found, "刷新按钮必须承载 stale 原因与重试动作");
    });
    // Just click the same button again to retry over the real network. If successful, you will be reconnected to the online state, and any previous issues will be resolved.
    *catalog.refresh_snapshot.lock().unwrap() = Some(fresh.clone());
    visual.simulate_click(refresh_after.center(), Modifiers::default());
    pump(&runtime, visual);
    assert_eq!(
        refresh_calls.load(Ordering::SeqCst),
        2,
        "同一刷新按钮必须立即发起第二次请求"
    );
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.offline, "成功刷新后必须恢复在线");
        assert!(page.catalog_error.is_none(), "成功刷新后必须清除目录错误");
        assert!(
            page.retry_operation.is_none(),
            "显式刷新成功后旧的非目录重试入口应清掉"
        );
        assert_eq!(
            page.selected,
            Some(SelectedEntry::Plugin(id.clone())),
            "重试成功仍应保留选择"
        );
        assert_eq!(
            page.catalog.as_ref().map(|snapshot| snapshot.fetched_at),
            Some(fresh.fetched_at)
        );
    });
}

/// The fallback content is the only available option when the page does not yet have a directory
/// structure. It must be directly displayed, without showing an old list that does not exist. The
/// selected items and those that are not in the directory will remain unchanged.
#[gpui_kit::test]
fn catalog_stale_fallback_adopts_cache_when_page_has_no_catalog(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.notes").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.state.enabled.insert(id.clone(), false);
    overview
        .installed
        .insert(id.clone(), installed_record(PluginInstallStatus::Ready));
    let catalog = Arc::new(FakeCatalog::default());
    let mut stale = catalog_snapshot(vec![catalog_plugin(id.as_str())]);
    stale.stale = true;
    stale.fetched_at = 42;
    *catalog.refresh_snapshot.lock().unwrap() = Some(stale.clone());
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(overview.clone(), Vec::new())),
        catalog,
    );
    let retry = RetryOperation {
        operation: Operation::Change(ExtensionChange::Enable(id.clone())),
        feedback: Some(SelectedEntry::Plugin(id.clone())),
    };
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.catalog = None;
            page.overview = Some(overview.clone());
            page.active = true;
            page.select_entry(SelectedEntry::Plugin(id.clone()), false, false, cx);
            page.retry_operation = Some(retry);
        });
    });
    pump(&runtime, visual);
    let refresh = visual
        .debug_bounds("extensions-refresh")
        .expect("刷新按钮可见");
    visual.simulate_click(refresh.center(), Modifiers::default());
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.offline, "stale 回退必须标记离线");
        assert_eq!(
            page.catalog.as_ref().map(|snapshot| snapshot.fetched_at),
            Some(42),
            "页面没有目录时同源 stale 缓存必须补上"
        );
        assert_eq!(
            page.selected,
            Some(SelectedEntry::Plugin(id.clone())),
            "补缓存不能清掉已安装选择"
        );
        assert!(page.retry_operation.is_some(), "目录失败不能清掉非目录重试");
        assert!(
            page.catalog_error
                .as_deref()
                .is_some_and(|message| message.contains("缓存") || message.contains("cached")),
            "提示必须说明展示的是缓存而不是旧目录"
        );
        assert!(
            page.header_status().is_none(),
            "stale 回退不能新增页头副标题"
        );
    });
}

/// When the render fails and there are no other groups available for rendering on the entire page,
/// an error summary should be displayed. In the empty state, there should be options to refresh the
/// page or restore the source of the product. While refreshing, it is important to switch to the
/// loading state immediately, so that the page won’t remain stuck with outdated, unavailable
/// content.
#[gpui_kit::test]
fn catalog_unavailable_empty_state_shows_error_and_recovery_actions(app: &mut TestAppContext) {
    let catalog = Arc::new(FakeCatalog::default());
    let snapshot = catalog_snapshot(vec![catalog_plugin("acme.recovered")]);
    *catalog.refresh_snapshot.lock().unwrap() = Some(snapshot);
    let (gate_tx, gate_rx) = oneshot::channel();
    *catalog.refresh_gate.lock().unwrap() = Some(gate_rx);
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        catalog,
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = None;
            page.catalog_error = Some("目录服务超时".to_owned());
            page.overview = Some(ExtensionsOverview::default());
            page.state_error = None;
            page.active = true;
        });
    });
    pump(&runtime, visual);
    assert!(
        visual
            .debug_bounds("extensions-empty-catalog-error")
            .is_some(),
        "目录不可用空态必须展示具体的 catalog_error 摘要"
    );
    let refresh_btn = visual
        .debug_bounds("extensions-empty-refresh")
        .expect("空态必须提供刷新目录按钮");
    assert!(
        visual.debug_bounds("extensions-empty-source").is_some(),
        "空态必须提供商店来源恢复按钮"
    );
    visual.simulate_click(refresh_btn.center(), Modifiers::default());
    pump(&runtime, visual);
    assert!(
        visual
            .debug_bounds("extensions-empty-catalog-reading")
            .is_some(),
        "正在刷新目录时必须优先展示加载中态"
    );
    let _ = gate_tx.send(());
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.catalog.is_some());
        assert!(page.catalog_error.is_none());
    });
}

/// The directory error already has a fixed refresh button, so it’s not possible to repeatedly introduce it into the popover list of status changes.
#[gpui_kit::test]
fn catalog_error_is_not_repeated_in_status_popover(app: &mut TestAppContext) {
    let (_, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog_error = Some("目录刷新失败".to_owned());
            page.status = Some("安装失败".to_owned());
            page.status_is_warning = false;
        });
        let messages = page.read(app).status_messages();
        assert!(
            messages
                .iter()
                .all(|(_, message)| message != "目录刷新失败"),
            "目录错误不能混进状态弹层"
        );
        assert!(
            messages.iter().any(|(_, message)| message == "安装失败"),
            "操作失败仍必须保留在状态弹层"
        );
    });
}

/// The initial cache read does not have a cancel parameter, so the interface cannot display an actual cancel button. The cancel operation can only be performed during the network refresh phase.
#[gpui_kit::test]
fn initial_catalog_load_does_not_offer_fake_cancel(app: &mut TestAppContext) {
    let store = Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new()));
    let catalog = Arc::new(FakeCatalog::default());
    let snapshot = empty_catalog_snapshot();
    *catalog.cached_snapshot.lock().unwrap() = Some(snapshot.clone());
    *catalog.refresh_snapshot.lock().unwrap() = Some(snapshot.clone());
    let (cached_tx, cached_rx) = oneshot::channel();
    *catalog.cached_gate.lock().unwrap() = Some(cached_rx);
    let (refresh_tx, refresh_rx) = oneshot::channel();
    *catalog.refresh_gate.lock().unwrap() = Some(refresh_rx);
    let (runtime, page, visual) = page_fixture(app, store, catalog);
    visual.update(|_, app| {
        page.update(app, |page, cx| page.activate(cx));
        let page = page.read(app);
        assert!(page.initial_catalog_loading);
        assert!(
            !page.can_cancel_catalog_refresh(),
            "初始缓存读取不能提供假取消"
        );
    });
    let _ = cached_tx.send(());
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.initial_catalog_loading);
        assert!(page.can_cancel_catalog_refresh(), "网络刷新阶段应提供取消");
    });
    let _ = refresh_tx.send(());
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.can_cancel_catalog_refresh());
        assert!(!page.refreshing);
    });
}

/// Even if the old pre-check result is returned as “Ok” after leaving the category, it still cannot be used to open confirmation processes or trigger a new round of reading operations.
#[gpui_kit::test]
fn late_preflight_after_reactivate_is_discarded(app: &mut TestAppContext) {
    let store = Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new()));
    let (inspect_tx, inspect_rx) = oneshot::channel();
    *store.inspect_gate.lock().unwrap() = Some(inspect_rx);
    let inspect_calls = store.inspect_calls.clone();
    let (state_tx, state_rx) = oneshot::channel();
    *store.state_gate.lock().unwrap() = Some(state_rx);
    let catalog = Arc::new(FakeCatalog::default());
    let snapshot = empty_catalog_snapshot();
    *catalog.cached_snapshot.lock().unwrap() = Some(snapshot.clone());
    let (cached_tx, cached_rx) = oneshot::channel();
    *catalog.cached_gate.lock().unwrap() = Some(cached_rx);
    let (runtime, page, visual) = page_fixture(app, store, catalog);
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(ExtensionsOverview::default());
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
        page.update(app, |page, cx| {
            page.inspect_file(PathBuf::from("local.kplugin"), cx)
        });
        let page = page.read(app);
        assert!(page.busy);
        assert!(page.inspecting);
    });
    visual.update(|_, app| {
        page.update(app, |page, cx| page.deactivate(cx));
        let page = page.read(app);
        assert!(!page.busy);
        assert!(!page.inspecting);
    });
    visual.update(|_, app| {
        page.update(app, |page, cx| page.activate(cx));
        assert!(page.read(app).busy, "重新进入应启动新一轮读取");
    });
    let _ = inspect_tx.send(());
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.confirmation.is_none(), "旧预检不能弹出确认");
        assert!(!page.inspecting);
        assert!(page.busy, "旧回执不能释放新一轮读取的 busy");
    });
    let _ = cached_tx.send(());
    let _ = state_tx.send(());
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.busy);
        assert!(page.confirmation.is_none());
        assert_eq!(inspect_calls.load(Ordering::SeqCst), 1);
    });
}

/// The busy status of ongoing writes cannot be overwritten by the initial cleanup or exit from the category. Otherwise, the writing operation will remain pending indefinitely.
#[gpui_kit::test]
fn writing_busy_survives_initial_load_and_deactivate(app: &mut TestAppContext) {
    let (_, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.writing = true;
            page.busy = true;
            page.generation = 7;
            page.catalog_error = Some("测试不刷新".to_owned());
            page.deactivate(cx);
        });
        let page = page.read(app);
        assert!(page.writing);
        assert!(page.busy);
        assert_eq!(page.generation, 7, "在途写入代次不能被离开分类作废");
    });
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            let pending = std::cell::Cell::new(1);
            finish_initial_load(page, &pending, cx);
        });
        let page = page.read(app);
        assert!(page.busy, "初始读取收尾不能释放写入 busy");
        assert!(page.writing);
    });
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.writing = false;
            page.busy = true;
            let pending = std::cell::Cell::new(1);
            finish_initial_load(page, &pending, cx);
        });
        assert!(!page.read(app).busy, "无写入时初始读取收尾应释放 busy");
    });
}

/// When using the narrow window mode, after pressing Enter to open details, the focus must be moved
/// to the displayed details. Pressing Escape will return to the list and restore the list focus.
/// During window-level confirmation, the details cannot be interrupted by pressing Escape.
#[gpui_kit::test]
fn narrow_detail_focus_handles_escape_without_closing_settings(app: &mut TestAppContext) {
    let first = PluginId::parse("acme.aa").unwrap();
    let second = PluginId::parse("acme.bb").unwrap();
    let snapshot = catalog_snapshot(vec![
        catalog_plugin(first.as_str()),
        catalog_plugin(second.as_str()),
    ]);
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|window, app| {
        page.update(app, |page, _| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
        page.update(app, |page, cx| {
            page.select_entry(SelectedEntry::Plugin(first.clone()), false, false, cx)
        });
        let list_focus = page.read(app).list_focus.clone();
        window.focus(&list_focus, app);
    });
    // The column threshold is based on actual measured widths. First, the window is reduced to a
    // single column width; then, the drawing is written into the content_width property. Otherwise,
    // the test window, which defaults to 900px in width, will be treated as a wide window for
    // column-based layout. When the Enter key is pressed, the focus will not be moved to the
    // details section.
    visual.simulate_resize(size(px(400.), px(600.)));
    pump(&runtime, visual);
    visual.simulate_keystrokes("down enter");
    pump(&runtime, visual);
    visual.update(|window, app| {
        let back_to_list = page.read(app).back_to_list;
        let detail_focused = page.read(app).detail_focus.is_focused(window);
        let list_focused = page.read(app).list_focus.is_focused(window);
        assert!(!back_to_list);
        assert!(detail_focused, "Enter 打开详情后焦点应落到实际挂载的详情");
        assert!(!list_focused, "不能保留已卸载列表的焦点");
        // Confirm that when the popover is opened, the focus belongs to the top layer of the Kit. Details cannot be swallowed by Escape.
        page.update(app, |page, _| {
            page.confirmation = Some(Confirmation::Install(
                selection(&catalog_plugin("acme.bb"), "1.0.0", Some(&test_identity())).unwrap(),
            ));
            page.dialog_open = true;
        });
    });
    visual.simulate_keystrokes("escape");
    visual.update(|_, app| {
        assert!(
            !page.read(app).back_to_list,
            "确认弹层的 Escape 不能被详情吞掉"
        );
        page.update(app, |page, _| {
            page.confirmation = None;
            page.dialog_open = false;
        });
    });
    visual.simulate_keystrokes("escape");
    visual.update(|window, app| {
        let state = page.read(app);
        assert!(state.back_to_list);
        assert!(
            state.list_focus.is_focused(window),
            "Escape 返回列表并恢复列表焦点"
        );
    });
}

/// The direction keys corresponding to the narrow windows are highlighted for easy identification, but detailed information is not displayed. Pressing Enter will open the details before making a request. If the same item is already listed, pressing Enter will avoid re-posting it.
#[gpui_kit::test]
fn readme_loads_only_when_detail_visible_and_dedupes(app: &mut TestAppContext) {
    let first = PluginId::parse("acme.aa").unwrap();
    let second = PluginId::parse("acme.bb").unwrap();
    let snapshot = catalog_snapshot(vec![
        catalog_plugin(first.as_str()),
        catalog_plugin(second.as_str()),
    ]);
    let catalog = Arc::new(FakeCatalog::default());
    let calls = catalog.readme_calls.clone();
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        catalog,
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
            page.content_width.set(Some(px(100.)));
        });
        page.update(app, |page, cx| {
            page.select_entry(SelectedEntry::Plugin(first.clone()), false, false, cx)
        });
        page.update(app, |page, cx| page.move_selection(1, false, cx));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "详情不可见时不应请求 README"
        );
        page.update(app, |page, cx| {
            page.select(SelectedEntry::Plugin(second.clone()), cx)
        });
        page.update(app, |page, cx| {
            page.select(SelectedEntry::Plugin(second.clone()), cx)
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "同一项重复 Enter 不应重复请求"
        );
        assert_eq!(page.read(app).readme.as_deref(), Some("readme:acme.bb"));
    });
}

/// When switching selections, the old README request is canceled. The late receipt cannot overwrite the text of the new selection.
#[gpui_kit::test]
fn readme_switch_discards_previous_request(app: &mut TestAppContext) {
    let first = PluginId::parse("acme.aa").unwrap();
    let second = PluginId::parse("acme.bb").unwrap();
    let snapshot = catalog_snapshot(vec![
        catalog_plugin(first.as_str()),
        catalog_plugin(second.as_str()),
    ]);
    let catalog = Arc::new(FakeCatalog::default());
    let (gate_tx, gate_rx) = oneshot::channel();
    *catalog.readme_gate.lock().unwrap() = Some(gate_rx);
    let calls = catalog.readme_calls.clone();
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        catalog,
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
        page.update(app, |page, cx| {
            page.select(SelectedEntry::Plugin(first.clone()), cx)
        });
    });
    // Only when the first request actually enters the system and then the selection is changed, can we observe the cancel and late receipt notifications.
    pump(&runtime, visual);
    visual.update(|_, app| {
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        page.update(app, |page, cx| {
            page.select(SelectedEntry::Plugin(second.clone()), cx)
        });
    });
    pump(&runtime, visual);
    visual.update(|_, _| {
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    });
    let _ = gate_tx.send(());
    pump(&runtime, visual);
    visual.update(|_, app| {
        assert_eq!(
            page.read(app).readme.as_deref(),
            Some("readme:acme.bb"),
            "旧选择迟到的 README 不能覆盖新选择"
        );
    });
}

/// Both the individual update button and the batch update function use the same criteria for determining whether an update is necessary. When the status is unknown, both options will be disabled.
#[gpui_kit::test]
fn update_action_and_batch_share_eligibility(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.notes").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.state.enabled.insert(id.clone(), false);
    overview
        .installed
        .insert(id.clone(), installed_record(PluginInstallStatus::Ready));
    let mut plugin = catalog_plugin(id.as_str());
    plugin.versions[0].version = PluginVersion::parse("2.0.0").unwrap();
    let snapshot = catalog_snapshot(vec![plugin]);
    let (_, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(overview.clone(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
        });
        let rows = page.read(app).visible_rows(&snapshot.catalog.plugins, "");
        assert_eq!(rows.len(), 1, "已安装行仍应可见");
        let action = rows[0].action.as_ref().expect("可更新行必须保留更新按钮");
        assert!(!action.disabled);
        assert_eq!(page.read(app).update_candidates().len(), 1);
        assert!(page.read(app).update_selection(&id).is_some());

        page.update(app, |page, _| {
            page.state_error = Some("状态不可读".to_owned());
        });
        let rows = page.read(app).visible_rows(&snapshot.catalog.plugins, "");
        assert!(
            rows[0].action.is_none(),
            "状态未知时不能留下可点击的更新入口"
        );
        assert!(page.read(app).update_candidates().is_empty());
        assert!(page.read(app).update_selection(&id).is_none());
    });
}

/// The batch range only includes actual, updatable installed records. Pending and those that are
/// already the latest versions do not belong to this range. Searching, sorting, and collapsing
/// functions do not affect the range. Items with unknown statuses are completely excluded from the
/// range.
#[gpui_kit::test]
fn batch_scope_excludes_pending_unsupported_and_unknown_state(app: &mut TestAppContext) {
    let updatable = PluginId::parse("acme.updatable").unwrap();
    let up_to_date = PluginId::parse("acme.current").unwrap();
    let pending = PluginId::parse("acme.pending").unwrap();
    let unsupported = PluginId::parse("acme.unsupported").unwrap();
    let unconfirmed = PluginId::parse("acme.dropin").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.state.enabled.insert(updatable.clone(), false);
    overview.state.enabled.insert(up_to_date.clone(), false);
    overview.state.enabled.insert(unsupported.clone(), false);
    overview.installed.insert(
        updatable.clone(),
        installed_record(PluginInstallStatus::Ready),
    );
    overview.installed.insert(
        unconfirmed.clone(),
        installed_record(PluginInstallStatus::Ready),
    );
    let mut current = installed_record(PluginInstallStatus::Ready);
    current.version = Some(PluginVersion::parse("2.0.0").unwrap());
    overview.installed.insert(up_to_date.clone(), current);
    overview.installed.insert(
        unsupported.clone(),
        installed_record(PluginInstallStatus::Unsupported {
            reason: kerminal_core::model::plugins::PluginUnsupportedReason::ScriptRemoved,
        }),
    );
    overview.pending.insert(
        pending.clone(),
        PendingPluginOperation::Install {
            version: Some(PluginVersion::parse("2.0.0").unwrap()),
        },
    );
    let plugins: Vec<CatalogPlugin> = [
        &updatable,
        &up_to_date,
        &pending,
        &unsupported,
        &unconfirmed,
    ]
    .into_iter()
    .map(|id| {
        let mut plugin = catalog_plugin(id.as_str());
        plugin.versions[0].version = PluginVersion::parse("2.0.0").unwrap();
        plugin
    })
    .collect();
    let snapshot = catalog_snapshot(plugins);
    let (_, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(overview.clone(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|window, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
        let candidates = page.read(app).update_candidates();
        assert_eq!(
            candidates
                .iter()
                .map(|item| item.id.clone())
                .collect::<Vec<_>>(),
            vec![updatable.clone()],
            "只有已安装且目录版本更高的记录进入批量范围"
        );

        // Search and sorting only affect the way items are displayed, without changing the size of the batch range.
        page.update(app, |page, cx| {
            page.filter.category = Some("不存在".to_owned());
            page.search.update(cx, |input, cx| {
                input.set_value("zzz".to_owned(), window, cx)
            });
        });
        assert_eq!(page.read(app).update_candidates().len(), 1);

        page.update(app, |page, cx| page.open_batch_update(cx));
        let confirmation = page.read(app).confirmation.clone();
        let Some(Confirmation::BatchUpdate(plan)) = confirmation else {
            panic!("批量更新必须打开一次确认");
        };
        assert_eq!(plan.items.len(), 1);
        assert_eq!(plan.items[0].id, updatable);
        assert_eq!(plan.items[0].from, "1.0.0");
        assert_eq!(plan.items[0].selection.version.to_string(), "2.0.0");
        assert!(!plan.items[0].full_access);

        page.update(app, |page, _| {
            page.confirmation = None;
            page.state_error = Some("状态不可读".to_owned());
        });
        page.update(app, |page, cx| page.open_batch_update(cx));
        assert!(
            page.read(app).confirmation.is_none(),
            "状态未知时不能打开批量确认"
        );
        assert!(page.read(app).update_candidates().is_empty());
    });
}

/// Batch failures are stopped at the safety boundary: The submitted counts, unprocessed quantities, and retry entries are retained, and the authoritative status is read-back.
#[gpui_kit::test]
fn batch_failure_reports_partial_and_allows_replan(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.notes").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.state.enabled.insert(id.clone(), false);
    overview
        .installed
        .insert(id.clone(), installed_record(PluginInstallStatus::Ready));
    let mut plugin = catalog_plugin(id.as_str());
    plugin.versions[0].version = PluginVersion::parse("2.0.0").unwrap();
    let snapshot = catalog_snapshot(vec![plugin]);
    let store = Arc::new(FakeStore::new(overview.clone(), Vec::new()));
    let state_reads = store.state_reads.clone();
    let (runtime, page, visual) = page_fixture(app, store, Arc::new(FakeCatalog::default()));
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
        page.update(app, |page, cx| page.open_batch_update(cx));
        let plan = match page.read(app).confirmation.clone() {
            Some(Confirmation::BatchUpdate(plan)) => plan,
            _ => panic!("批量确认应已打开"),
        };
        page.update(app, |page, cx| {
            page.finish_confirmation(Some(Operation::BatchUpdate(plan)), cx)
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.busy, "失败后必须释放写忙态");
        assert!(page.batch.is_none(), "失败后不能残留批量进度");
        assert!(page.retry_batch, "失败后必须提供重新规划入口");
        assert!(
            page.status.as_deref().is_some_and(|status| status.contains(
                &crate::locale::text("批量更新已停止", "The batch update stopped").to_string()
            )),
            "反馈必须说明批量在失败处停止: {:?}",
            page.status
        );
        assert!(state_reads.load(Ordering::SeqCst) >= 1, "必须回读权威状态");
    });
}

/// Two installed records and a higher directory version: Batch testing only concerns the serial order and final state, without copying the directory contract.
fn batch_state_and_snapshot(ids: &[&str]) -> (ExtensionsOverview, CatalogSnapshot) {
    let mut overview = ExtensionsOverview::default();
    let mut plugins = Vec::new();
    for id in ids {
        let id = PluginId::parse(*id).unwrap();
        overview.state.enabled.insert(id.clone(), false);
        overview
            .installed
            .insert(id.clone(), installed_record(PluginInstallStatus::Ready));
        let mut plugin = catalog_plugin(id.as_str());
        plugin.versions[0].version = PluginVersion::parse("2.0.0").unwrap();
        plugins.push(plugin);
    }
    (overview, catalog_snapshot(plugins))
}

/// Enable batch processing by using the actual entry point. This ensures that testing covers both frozen plans and serial executions, rather than simply invoking internal loops.
fn start_batch(page: &Entity<ExtensionsPage>, app: &mut gpui_kit::App) {
    page.update(app, |page, cx| page.open_batch_update(cx));
    let plan = match page.read(app).confirmation.clone() {
        Some(Confirmation::BatchUpdate(plan)) => plan,
        _ => panic!("批量确认应已打开"),
    };
    page.update(app, |page, cx| {
        page.finish_confirmation(Some(Operation::BatchUpdate(plan)), cx)
    });
}

/// After one task is completed successfully, the subsequent tasks will no longer be executed. All submitted tasks remain in the “pending” state. Feedback will clearly indicate whether the tasks were successful or failed.
#[gpui_kit::test]
fn batch_stops_after_failure_and_keeps_committed_pending(app: &mut TestAppContext) {
    let first = PluginId::parse("acme.aa").unwrap();
    let second = PluginId::parse("acme.bb").unwrap();
    let (overview, snapshot) = batch_state_and_snapshot(&["acme.aa", "acme.bb"]);
    let store = Arc::new(FakeStore::new(overview.clone(), Vec::new()));
    store
        .install_outcomes
        .lock()
        .unwrap()
        .extend([FakeInstallOutcome::Success, FakeInstallOutcome::Failure]);
    let install_calls = store.install_calls.clone();
    let (runtime, page, visual) =
        page_fixture(app, store.clone(), Arc::new(FakeCatalog::default()));
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
        start_batch(&page, app);
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.busy, "失败后必须释放写忙态");
        assert!(page.batch.is_none(), "失败后不能残留批量进度");
        assert!(page.retry_batch, "失败后必须允许重新规划剩余项");
        assert!(
            page.status.as_deref().is_some_and(|status| status.contains(
                &crate::locale::text("批量更新已停止", "The batch update stopped").to_string()
            )),
            "反馈必须说明批量在失败处停止: {:?}",
            page.status
        );
        assert!(
            page.status.as_deref().is_some_and(|status| status
                .contains(&crate::locale::text("已更新 1 个", "1 updated").to_string())),
            "反馈必须准确报告部分完成: {:?}",
            page.status
        );
        assert_eq!(
            install_calls.lock().unwrap().as_slice(),
            vec![first.clone(), second],
            "失败项之后的扩展不能启动安装"
        );
        let pending = store.overview.lock().unwrap().pending.clone();
        assert_eq!(pending.len(), 1, "只有已提交项保留 pending");
        assert!(matches!(
            pending.get(&first),
            Some(PendingPluginOperation::Update { .. })
        ));
    });
}

/// After a successful read-back, the result is unknown: it stops at the safe boundary and reads-back. It cannot continue or replay based on incorrect data.
#[gpui_kit::test]
fn batch_stops_after_unknown_and_requires_readback(app: &mut TestAppContext) {
    let first = PluginId::parse("acme.aa").unwrap();
    let (overview, snapshot) = batch_state_and_snapshot(&["acme.aa", "acme.bb"]);
    let store = Arc::new(FakeStore::new(overview.clone(), Vec::new()));
    store
        .install_outcomes
        .lock()
        .unwrap()
        .extend([FakeInstallOutcome::Success, FakeInstallOutcome::Unknown]);
    let install_calls = store.install_calls.clone();
    let state_reads = store.state_reads.clone();
    let (runtime, page, visual) =
        page_fixture(app, store.clone(), Arc::new(FakeCatalog::default()));
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
        start_batch(&page, app);
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.busy);
        assert!(page.retry_batch, "回读成功后应允许重新规划");
        assert!(
            page.status.as_deref().is_some_and(|status| status
                .contains(&crate::locale::text("结果未知", "is unknown").to_string())),
            "反馈必须说明结果未知: {:?}",
            page.status
        );
        assert_eq!(install_calls.lock().unwrap().len(), 2);
        assert!(
            state_reads.load(Ordering::SeqCst) >= 2,
            "未知结果必须回读权威状态"
        );
        let pending = store.overview.lock().unwrap().pending.clone();
        assert_eq!(pending.len(), 1);
        assert!(matches!(
            pending.get(&first),
            Some(PendingPluginOperation::Update { .. })
        ));
    });
}

/// Cancel between the two items: The submitted items will remain pending, and the unstarted items will not be submitted. Additionally, the re-planning process will be retained.
#[gpui_kit::test]
fn batch_cancel_between_items_keeps_committed_pending(app: &mut TestAppContext) {
    let (overview, snapshot) = batch_state_and_snapshot(&["acme.aa", "acme.bb"]);
    let store = Arc::new(FakeStore::new(overview.clone(), Vec::new()));
    store
        .install_outcomes
        .lock()
        .unwrap()
        .extend([FakeInstallOutcome::Success, FakeInstallOutcome::Success]);
    let install_calls = store.install_calls.clone();
    let state_reads = store.state_reads.clone();
    // Freeze the authoritative read-back after the first submission, allowing the test to have the opportunity to cancel between the two options.
    let (gate_tx, gate_rx) = oneshot::channel();
    *store.state_gate.lock().unwrap() = Some(gate_rx);
    let (runtime, page, visual) =
        page_fixture(app, store.clone(), Arc::new(FakeCatalog::default()));
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
        start_batch(&page, app);
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        assert_eq!(
            state_reads.load(Ordering::SeqCst),
            1,
            "第一项提交后应开始权威回读"
        );
        assert_eq!(install_calls.lock().unwrap().len(), 1);
        page.update(app, |page, _| page.cancel());
    });
    let _ = gate_tx.send(());
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.busy);
        assert!(page.batch.is_none());
        assert!(page.retry_batch, "仍有未处理项时应允许重新规划");
        assert!(
            page.status.as_deref().is_some_and(|status| status.contains(
                &crate::locale::text("已取消批量更新", "Batch update cancelled").to_string()
            )),
            "反馈必须说明取消与已提交数量: {:?}",
            page.status
        );
        assert_eq!(
            install_calls.lock().unwrap().len(),
            1,
            "取消后不能启动第二项"
        );
        assert_eq!(
            store.overview.lock().unwrap().pending.len(),
            1,
            "已提交项必须保留 pending，未开始项不能提交"
        );
    });
}

/// The installation of the current item has been canceled: There are no submitted items. The remaining items will not be started, but re-planning is still allowed.
#[gpui_kit::test]
fn batch_cancel_during_item_reports_uncommitted(app: &mut TestAppContext) {
    let (overview, snapshot) = batch_state_and_snapshot(&["acme.aa", "acme.bb"]);
    let store = Arc::new(FakeStore::new(overview.clone(), Vec::new()));
    store
        .install_outcomes
        .lock()
        .unwrap()
        .extend([FakeInstallOutcome::Cancelled, FakeInstallOutcome::Success]);
    let install_calls = store.install_calls.clone();
    let (runtime, page, visual) =
        page_fixture(app, store.clone(), Arc::new(FakeCatalog::default()));
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
        start_batch(&page, app);
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.busy);
        assert!(page.retry_batch, "取消后仍允许重新规划未处理项");
        assert!(
            page.status.as_deref().is_some_and(|status| status.contains(
                &crate::locale::text("已取消批量更新", "Batch update cancelled").to_string()
            )),
            "反馈必须说明取消: {:?}",
            page.status
        );
        assert_eq!(
            install_calls.lock().unwrap().len(),
            1,
            "当前项取消后不能启动后续项"
        );
        assert!(
            store.overview.lock().unwrap().pending.is_empty(),
            "取消项不能留下 pending"
        );
    });
}

/// Read-back failed despite successful submission: Write operations are stopped, the submitted facts are reported, and direct retries are prohibited.
#[gpui_kit::test]
fn batch_committed_but_readback_failure_blocks_retry(app: &mut TestAppContext) {
    let (overview, snapshot) = batch_state_and_snapshot(&["acme.aa"]);
    let store = Arc::new(FakeStore::new(overview.clone(), Vec::new()));
    store
        .install_outcomes
        .lock()
        .unwrap()
        .push_back(FakeInstallOutcome::Success);
    store.fail_state_after_change.store(true, Ordering::SeqCst);
    let (runtime, page, visual) =
        page_fixture(app, store.clone(), Arc::new(FakeCatalog::default()));
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
        start_batch(&page, app);
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.busy);
        assert!(!page.retry_batch, "状态未知时不能直接重试");
        assert!(page.state_error.is_some(), "回读失败必须进入可恢复错误态");
        assert!(
            page.status.as_deref().is_some_and(|status| status.contains(
                &crate::locale::text(
                    "已提交，但读取状态失败",
                    "was committed, but its state could not be read",
                )
                .to_string()
            )),
            "反馈必须说明已提交但回读失败: {:?}",
            page.status
        );
        assert_eq!(
            store.overview.lock().unwrap().pending.len(),
            1,
            "已提交项仍保留 pending"
        );
    });
}

/// Cleaning up residual files is a necessary step for maintaining the integrity of the disk: Even if the batch operation is successful, the results must be reflected in the final feedback.
#[gpui_kit::test]
fn batch_surfaces_cleanup_warnings(app: &mut TestAppContext) {
    let (overview, snapshot) = batch_state_and_snapshot(&["acme.aa"]);
    let store = Arc::new(FakeStore::new(overview.clone(), Vec::new()));
    store
        .install_outcomes
        .lock()
        .unwrap()
        .push_back(FakeInstallOutcome::SuccessWithCleanupWarning);
    let (runtime, page, visual) = page_fixture(app, store, Arc::new(FakeCatalog::default()));
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
        start_batch(&page, app);
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.retry_batch);
        assert!(
            page.status.as_deref().is_some_and(|status| status.contains(
                &crate::locale::text("已更新 1 个扩展", "Updated 1 extensions").to_string()
            )),
            "成功路径仍应报告更新数量: {:?}",
            page.status
        );
        assert!(
            page.status.as_deref().is_some_and(|status| status.contains(
                &crate::locale::text("残留未清理", "left unremoved staging material").to_string()
            )),
            "清理告警不能被成功文案吞掉: {:?}",
            page.status
        );
    });
}

/// Empty batch notifications refer to entire pages of information. They cannot be attached to the details of old objects, nor can they incorporate individual restoration entries that are still available.
#[gpui_kit::test]
fn empty_batch_feedback_clears_stale_owner_but_keeps_retry(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.aa").unwrap();
    let (_, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(ExtensionsOverview::default());
            page.catalog = Some(empty_catalog_snapshot());
            page.active = true;
            // This simulates the process of recovering ownership and reopening the entry point
            // after a previous attempt failed. There are no candidates or new objects to handle in
            // this case; only the ownership information needs to be cleared.
            page.feedback_entry = Some(SelectedEntry::Plugin(id.clone()));
            page.retry_operation = Some(RetryOperation {
                operation: Operation::Delete(id.clone()),
                feedback: Some(SelectedEntry::Plugin(id.clone())),
            });
        });
        page.update(app, |page, cx| page.open_batch_update(cx));
    });
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(
            page.status.as_deref().is_some_and(|status| status.contains(
                &crate::locale::text("没有可更新的扩展", "No updates available").to_string()
            )),
            "空批量必须给出明确反馈: {:?}",
            page.status
        );
        assert!(page.feedback_entry.is_none(), "整页提示不能挂到旧对象详情");
        assert!(
            page.retry_operation.is_some(),
            "空批量不能吞掉仍可用的单项恢复入口"
        );
        assert!(!page.retry_batch, "没有候选时批量重试入口必须消失");
    });
}

/// Batch operations do not support the exclusion of certain records. Additionally, details related to such updates are not displayed at all. This approach ensures that any attempted updates will inevitably fail.
#[gpui_kit::test]
fn detail_blocks_update_for_unsupported_package(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.unsupported").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.installed.insert(
        id.clone(),
        installed_record(PluginInstallStatus::Unsupported {
            reason: kerminal_core::model::plugins::PluginUnsupportedReason::ScriptRemoved,
        }),
    );
    let mut plugin = catalog_plugin(id.as_str());
    plugin.versions[0].version = PluginVersion::parse("2.0.0").unwrap();
    let snapshot = catalog_snapshot(vec![plugin]);
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(overview.clone(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
        page.update(app, |page, cx| {
            page.select(SelectedEntry::Plugin(id.clone()), cx)
        });
    });
    pump(&runtime, visual);
    assert!(
        visual.debug_bounds("extension-install").is_none(),
        "不支持的包不能显示必然失败的更新按钮"
    );
    assert!(
        visual.debug_bounds("extension-update-blocked").is_some(),
        "必须说明为何没有市场更新入口"
    );
}

/// The list container must be a real tab docking point: the list can be reached solely using the tab sequence from the search position.
#[gpui_kit::test]
fn tab_reaches_list_from_search(app: &mut TestAppContext) {
    let (_, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|window, app| {
        page.update(app, |page, _| {
            page.catalog = Some(empty_catalog_snapshot());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
        let search = page.read(app).search.clone();
        let handle = search.read(app).focus_handle(app);
        window.focus(&handle, app);
    });
    let mut reached = false;
    for _ in 0..20 {
        visual.simulate_keystrokes("tab");
        reached = visual.update(|window, app| page.read(app).list_focus.is_focused(window));
        if reached {
            break;
        }
    }
    assert!(reached, "从搜索按 Tab 必须能到达列表容器");
}

/// The Enter key for inline buttons cannot be overwritten by list navigation; the Tab-focused button should execute its own installation actions after that.
#[gpui_kit::test]
fn row_action_button_enter_executes_its_action(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.aa").unwrap();
    let snapshot = catalog_snapshot(vec![catalog_plugin(id.as_str())]);
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|window, app| {
        page.update(app, |page, _| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
        let search = page.read(app).search.clone();
        let handle = search.read(app).focus_handle(app);
        window.focus(&handle, app);
    });
    // Just use the Tab key to navigate through the list. Avoid pressing the Enter key on the toolbar buttons.
    let mut on_list = false;
    for _ in 0..20 {
        visual.simulate_keystrokes("tab");
        on_list = visual.update(|window, app| page.read(app).list_focus.is_focused(window));
        if on_list {
            break;
        }
    }
    assert!(on_list, "Tab 必须先到达列表");
    // Then use the Tab key to navigate to the button within the row, and press Enter. The button should then trigger the installation confirmation process.
    let mut confirmed = false;
    for _ in 0..4 {
        visual.simulate_keystrokes("tab");
        press_enter(visual);
        confirmed = visual.update(|_, app| {
            let confirmation = page.read(app).confirmation.clone();
            matches!(
                confirmation,
                Some(Confirmation::Install(selection)) if selection.id == id
            )
        });
        if confirmed {
            break;
        }
    }
    assert!(confirmed, "行内按钮 Enter 必须执行自身安装动作");
    pump(&runtime, visual);
}

/// Clicking the button for installing items within a row does not trigger a full-row selection operation. In narrow windows, the list will be replaced with detailed information.
#[gpui_kit::test]
fn row_action_click_does_not_open_detail(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.aa").unwrap();
    let snapshot = catalog_snapshot(vec![catalog_plugin(id.as_str())]);
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
        // Simulated wide-keyboard selection: Highlight the first item in the list, while keeping the list view intact.
        page.update(app, |page, cx| {
            page.select_entry(SelectedEntry::Plugin(id.clone()), false, true, cx)
        });
    });
    // The element layout will only have inline buttons after the drawing is completed. First, let the previous update process complete and then automatically redraw the layout.
    let bounds = visual.update(|window, _| {
        let selector: gpui::ElementId = format!("extension-action-{}", id.as_str()).into();
        gpui_kit::base::test_support::find(window, &[], &selector)
            .expect("行内安装按钮应已渲染")
            .bounds()
    });
    visual.simulate_click(bounds.center(), Modifiers::default());
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.back_to_list, "点击行内动作不能冒泡成整行选择");
        assert!(
            matches!(
                page.confirmation,
                Some(Confirmation::Install(ref selection)) if selection.id == id
            ),
            "行内按钮应打开自己的安装确认"
        );
    });
    pump(&runtime, visual);
}

/// After the narrow window toolbar is displayed horizontally, the “Search” and “Update All” functions must still be accessible. There is no longer any need for mode switching between different lists.
#[gpui_kit::test]
fn narrow_toolbar_keeps_search_and_update_all_reachable(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.notes").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.state.enabled.insert(id.clone(), false);
    overview
        .installed
        .insert(id.clone(), installed_record(PluginInstallStatus::Ready));
    let mut plugin = catalog_plugin(id.as_str());
    plugin.versions[0].version = PluginVersion::parse("2.0.0").unwrap();
    let snapshot = catalog_snapshot(vec![plugin]);
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(overview.clone(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(overview.clone());
            page.active = true;
        });
    });
    visual.simulate_resize(size(px(400.), px(600.)));
    pump(&runtime, visual);
    assert!(
        visual.debug_bounds("extensions-search").is_some(),
        "窄窗搜索必须可达"
    );
    assert!(
        visual.debug_bounds("extensions-update-all").is_some(),
        "窄窗全部更新必须可达"
    );
}

/// Use real scroll events to verify both wide and narrow layouts, ensuring that the scroll bar track does not move along with the content.
#[gpui_kit::test]
fn extension_list_scrollbar_stays_at_viewport_edge(app: &mut TestAppContext) {
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    let snapshot = catalog_snapshot(
        (0..30)
            .map(|index| catalog_plugin(&format!("acme.extension-{index}")))
            .collect(),
    );
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.catalog = Some(snapshot);
            page.overview = Some(ExtensionsOverview::default());
            cx.notify();
        });
    });

    for width in [900., 400.] {
        visual.simulate_resize(size(px(width), px(600.)));
        visual.update(|_, app| {
            page.update(app, |page, cx| {
                page.list_scroll.set_offset(gpui_kit::point(px(0.), px(0.)));
                cx.notify();
            });
        });
        pump(&runtime, visual);
        let viewport = visual.update(|_, app| page.read(app).list_scroll.bounds());
        assert!(viewport.size.height > px(0.));
        assert_eq!(visual.debug_bounds("scrollbar-overlay"), Some(viewport));

        visual.simulate_event(gpui_kit::ScrollEvent {
            position: viewport.center(),
            delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-240.))),
            ..Default::default()
        });
        pump(&runtime, visual);
        assert!(visual.update(|_, app| page.read(app).list_scroll.offset().y) < px(0.));
        assert_eq!(visual.debug_bounds("scrollbar-overlay"), Some(viewport));
    }
}

/// The titles of the three categories share the same left-side border line with the icons at the beginning of each list item. All text in these items is strictly aligned horizontally.
///
/// @author kongweiguang
#[gpui_kit::test]
fn group_headers_share_left_spine(app: &mut TestAppContext) {
    let installed = PluginId::parse("acme.installed").unwrap();
    let pending = PluginId::parse("acme.pending").unwrap();
    let market = PluginId::parse("acme.market").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.installed.insert(
        installed.clone(),
        installed_record(PluginInstallStatus::Ready),
    );
    overview.pending.insert(
        pending.clone(),
        PendingPluginOperation::Install {
            version: Some(PluginVersion::parse("1.0.0").unwrap()),
        },
    );
    let snapshot = catalog_snapshot(vec![
        catalog_plugin(installed.as_str()),
        catalog_plugin(pending.as_str()),
        catalog_plugin(market.as_str()),
    ]);
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(overview.clone(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
    });
    pump(&runtime, visual);

    let title_selectors = [
        "extensions-group-title-installed",
        "extensions-group-title-pending",
        "extensions-group-title-market",
    ];
    let titles: Vec<_> = title_selectors
        .iter()
        .map(|&selector| {
            visual
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("组标题 {selector} 应渲染"))
        })
        .collect();
    let spine = titles[0].origin.x;
    for (selector, title) in title_selectors.iter().zip(&titles) {
        assert!(
            (title.origin.x - spine).abs() < gpui::px(0.5),
            "{selector} 组标题必须贴同一条左侧脊线: {title:?}"
        );
    }

    // The icon slots for each row are aligned with the group titles; also, the text columns of all three types of rows are strictly aligned with each other.
    let row_selectors = [
        (
            "extension-row-icon-acme.installed",
            "extension-row-content-acme.installed",
        ),
        (
            "extension-row-icon-acme.pending",
            "extension-row-content-acme.pending",
        ),
        (
            "extension-row-icon-acme.market",
            "extension-row-content-acme.market",
        ),
    ];
    for (selector, _) in row_selectors {
        let icon = visual
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} 行图标槽应渲染"));
        assert!(
            (icon.origin.x - spine).abs() < gpui::px(0.5),
            "{selector} 行图标槽必须与组标题同脊线: {icon:?}"
        );
    }
    let contents: Vec<_> = row_selectors
        .iter()
        .map(|&(_, selector)| {
            visual
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} 行文字应渲染"))
        })
        .collect();
    let content_spine = contents[0].origin.x;
    assert!(content_spine > spine, "图标槽必须为文字让出固定宽度");
    for content in &contents {
        assert!(
            (content.origin.x - content_spine).abs() < gpui::px(0.5),
            "所有行文字必须严格同缘: {content:?}"
        );
    }
}

/// The icon slots at the top of the row always have a fixed size of 32px. Whether there are
/// built-in icons, missing icons, or unknown names for the icons, it doesn’t affect the slot size
/// or the text displayed in those slots.
#[gpui_kit::test]
fn extension_rows_render_fixed_icon_slot(app: &mut TestAppContext) {
    let good = PluginId::parse("acme.good").unwrap();
    let bad = PluginId::parse("acme.bad").unwrap();
    let market = PluginId::parse("acme.market").unwrap();
    let mut overview = ExtensionsOverview::default();
    for id in [&good, &bad] {
        overview
            .installed
            .insert(id.clone(), installed_record(PluginInstallStatus::Ready));
    }
    let snapshot = catalog_snapshot(vec![
        catalog_plugin(good.as_str()),
        catalog_plugin(bad.as_str()),
        catalog_plugin(market.as_str()),
    ]);
    let store = Arc::new(FakeStore::new(overview.clone(), Vec::new()));
    store
        .icons
        .lock()
        .unwrap()
        .insert(good.clone(), ExtensionIcon::Builtin("globe".to_owned()));
    // The unknown built-in name must be safely fallbacked. This also ensures that the entire row will not disappear due to parsing failures.
    store.icons.lock().unwrap().insert(
        bad.clone(),
        ExtensionIcon::Builtin("not-a-kit-icon".to_owned()),
    );
    let (runtime, page, visual) = page_fixture(app, store, Arc::new(FakeCatalog::default()));
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
        });
    });
    pump(&runtime, visual);
    for selector in [
        "extension-row-icon-acme.good",
        "extension-row-icon-acme.bad",
        "extension-row-icon-acme.market",
    ] {
        let icon = visual
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} 行图标槽应渲染"));
        assert!(
            (icon.size.width.as_f32() - 32.0).abs() < 0.5
                && (icon.size.height.as_f32() - 32.0).abs() < 0.5,
            "{selector} 图标槽必须固定 32px: {icon:?}"
        );
    }
}

/// When the list becomes visible, the “Escape” element will no longer be hidden by the page itself. The outer listener must receive the bubbling event accordingly.
#[gpui_kit::test]
fn escape_in_visible_list_bubbles_to_parent(app: &mut TestAppContext) {
    let (runtime, page, escapes, visual) = probe_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|window, app| {
        page.update(app, |page, _| {
            page.catalog = Some(empty_catalog_snapshot());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
        let list_focus = page.read(app).list_focus.clone();
        window.focus(&list_focus, app);
    });
    visual.simulate_resize(size(px(400.), px(600.)));
    pump(&runtime, visual);
    visual.simulate_keystrokes("escape");
    visual.update(|_, app| {
        assert_eq!(escapes.get(), 1, "列表 Escape 必须冒泡到 Root");
        assert!(!page.read(app).back_to_list, "列表 Escape 不应伪造详情状态");
    });
}

/// After searching for hidden items that were previously highlighted, pressing Enter will not allow you to open those items, as they are not visible in the list.
#[gpui_kit::test]
fn enter_ignores_selection_hidden_by_filter(app: &mut TestAppContext) {
    let first = PluginId::parse("acme.aa").unwrap();
    let second = PluginId::parse("acme.bb").unwrap();
    let snapshot = catalog_snapshot(vec![
        catalog_plugin(first.as_str()),
        catalog_plugin(second.as_str()),
    ]);
    let (_, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|window, app| {
        page.update(app, |page, _| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
        page.update(app, |page, cx| {
            page.select_entry(SelectedEntry::Plugin(first.clone()), false, false, cx)
        });
        page.update(app, |page, cx| {
            page.search
                .update(cx, |input, cx| input.set_value("bb".to_owned(), window, cx));
        });
        let list_focus = page.read(app).list_focus.clone();
        window.focus(&list_focus, app);
    });
    visual.simulate_keystrokes("enter");
    visual.update(|_, app| {
        assert!(page.read(app).back_to_list, "Enter 不能打开被搜索筛掉的项");
        assert_eq!(
            page.read(app).selected,
            Some(SelectedEntry::Plugin(first.clone()))
        );
    });
}

/// The details of the narrow window direction keys are not displayed when they are highlighted; only after the window becomes wider, the details become visible, at which point they should be read again.
#[gpui_kit::test]
fn hidden_highlight_reads_readme_when_detail_becomes_visible(app: &mut TestAppContext) {
    let first = PluginId::parse("acme.aa").unwrap();
    let snapshot = catalog_snapshot(vec![catalog_plugin(first.as_str())]);
    let catalog = Arc::new(FakeCatalog::default());
    let calls = catalog.readme_calls.clone();
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        catalog,
    );
    visual.simulate_resize(size(px(400.), px(600.)));
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.content_width.set(Some(px(100.)));
            page.catalog = Some(snapshot.clone());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
        page.update(app, |page, cx| {
            page.select_entry(SelectedEntry::Plugin(first.clone()), false, false, cx)
        });
    });
    pump(&runtime, visual);
    visual.update(|_, _| {
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "窄窗列表高亮不读被遮住的详情"
        );
    });
    visual.simulate_resize(size(px(900.), px(600.)));
    for _ in 0..8 {
        pump(&runtime, visual);
        if calls.load(Ordering::SeqCst) >= 1 {
            break;
        }
    }
    visual.update(|_, _| {
        assert_eq!(calls.load(Ordering::SeqCst), 1, "详情可见后应补读 README");
    });
}

/// When leaving the category, it is necessary to cancel the README and reset the deduplication process. When re-entering, the details should be read again.
#[gpui_kit::test]
fn deactivate_cancels_readme_and_reentry_reads_again(app: &mut TestAppContext) {
    let first = PluginId::parse("acme.aa").unwrap();
    let snapshot = catalog_snapshot(vec![catalog_plugin(first.as_str())]);
    let catalog = Arc::new(FakeCatalog::default());
    let (gate_tx, gate_rx) = oneshot::channel();
    *catalog.readme_gate.lock().unwrap() = Some(gate_rx);
    let calls = catalog.readme_calls.clone();
    let tokens = catalog.readme_tokens.clone();
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        catalog,
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
        page.update(app, |page, cx| {
            page.select(SelectedEntry::Plugin(first.clone()), cx)
        });
    });
    pump(&runtime, visual);
    let token = visual.update(|_, app| {
        let page_token = page
            .read(app)
            .readme_cancel
            .clone()
            .expect("页面持有取消令牌");
        let service_token = tokens
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("README 已发起");
        page.update(app, |page, cx| page.deactivate(cx));
        assert!(
            page_token.is_cancelled(),
            "离开分类必须取消页面 README 令牌"
        );
        let page = page.read(app);
        assert!(!page.readme_attempted, "取消后必须复位去重标记");
        assert!(page.readme_cancel.is_none());
        assert!(!page.active);
        service_token
    });
    for _ in 0..10 {
        runtime.block_on(async {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        });
    }
    assert!(token.is_cancelled(), "取消必须传播到业务请求");
    pump(&runtime, visual);
    visual.update(|_, _| {
        assert!(calls.load(Ordering::SeqCst) >= 2, "重入后应重新读取 README");
    });
    let _ = gate_tx.send(());
    pump(&runtime, visual);
}

/// When the wide window list is focused and then narrowed down, the list will be unmounted. The focus must be moved to the visible details. Reverting back to the list also follows the same principle.
#[gpui_kit::test]
fn focus_hands_over_when_layout_swaps_mounted_surface(app: &mut TestAppContext) {
    let first = PluginId::parse("acme.aa").unwrap();
    let snapshot = catalog_snapshot(vec![catalog_plugin(first.as_str())]);
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|window, app| {
        page.update(app, |page, _| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
        page.update(app, |page, cx| {
            page.select(SelectedEntry::Plugin(first.clone()), cx)
        });
        let list_focus = page.read(app).list_focus.clone();
        window.focus(&list_focus, app);
    });
    pump(&runtime, visual);
    visual.simulate_resize(size(px(400.), px(600.)));
    pump(&runtime, visual);
    visual.update(|window, app| {
        assert!(
            page.read(app).detail_focus.is_focused(window),
            "缩窄后焦点应交给详情"
        );
        assert!(!page.read(app).list_focus.is_focused(window));
    });
    visual.update(|_, app| {
        page.update(app, |page, _| page.back_to_list = true);
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        assert!(
            page.read(app).list_focus.is_focused(window),
            "返回列表后焦点应回到列表"
        );
        assert!(!page.read(app).detail_focus.is_focused(window));
    });
}

/// The popover from the store source can be saved by pressing Enter, without having to close or
/// lock it in advance. If the save fails, you can cancel and reopen it again. After successful
/// saving, it will be closed by `apply_catalog_source` and the directory will be refreshed.
///
/// @author kongweiguang
#[gpui_kit::test]
fn catalog_source_enter_submits_without_locking_and_closes_on_apply(app: &mut TestAppContext) {
    let catalog = Arc::new(FakeCatalog::default());
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        catalog.clone(),
    );
    let new_url = "https://mirror.example.com/catalog.json";
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(empty_catalog_snapshot());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
        });
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        page.update(app, |page, cx| page.open_source_editor(window, cx));
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        page.update(app, |page, cx| {
            page.source_input
                .update(cx, |input, cx| input.set_value(new_url, window, cx));
        });
    });
    press_enter(visual);
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.source_saving, "按 Enter 必须触发来源保存");
        assert!(page.source_dialog_open, "保存完成前弹层应保持打开");
        assert_eq!(page.source_pending.as_deref(), Some(new_url));
    });

    // Even if the save operation fails, you can still close the application using the Escape key. The application will not be locked once it is reopened.
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.fail_catalog_source_save("保存失败".to_owned(), cx);
        });
    });
    pump(&runtime, visual);
    visual.simulate_keystrokes("escape");
    pump(&runtime, visual);
    visual.update(|window, app| {
        assert!(
            !page.read(app).source_dialog_open,
            "Escape 关闭后必须重置 source_dialog_open"
        );
        page.update(app, |page, cx| page.open_source_editor(window, cx));
    });
    pump(&runtime, visual);
    visual.update(|window, app| {
        assert!(
            page.read(app).source_dialog_open,
            "关闭后必须能重新打开来源弹层"
        );
        page.update(app, |page, cx| {
            page.source_input
                .update(cx, |input, cx| input.set_value(new_url, window, cx));
        });
    });
    press_enter(visual);
    pump(&runtime, visual);
    visual.update(|_, app| {
        page.update(app, |page, cx| page.apply_catalog_source(new_url, cx));
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.source_dialog_open, "保存成功后弹层必须关闭");
        assert_eq!(page.current_source_url(), new_url);
    });
}

/// In `state.enabled`, the markets registered as `false` remain in a “disabled” state. It is
/// important not to mistakenly assume that these are unconfirmed drop-ins. The market plugins still
/// display the README file, three tabs, a repository section, an update button, and an “enable”
/// button.
///
/// @author kongweiguang
#[gpui_kit::test]
fn registered_disabled_extension_is_not_treated_as_drop_in(app: &mut TestAppContext) {
    let market_id = PluginId::parse("acme.market-disabled").unwrap();
    let local_id = PluginId::parse("acme.local-disabled").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.installed.insert(
        market_id.clone(),
        installed_view(false, false, PluginInstallStatus::Ready),
    );
    overview.state.enabled.insert(market_id.clone(), false);
    overview.installed.insert(
        local_id.clone(),
        installed_view(false, false, PluginInstallStatus::Ready),
    );
    overview.state.enabled.insert(local_id.clone(), false);

    let snapshot = catalog_snapshot(vec![catalog_plugin(market_id.as_str())]);
    let catalog = Arc::new(FakeCatalog::default());
    let readme_calls = catalog.readme_calls.clone();
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(overview.clone(), Vec::new())),
        catalog,
    );
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
            page.select(SelectedEntry::Plugin(market_id.clone()), cx);
        });
        let page_ref = page.read(app);
        assert!(is_registered_plugin(Some(&overview), &market_id));
        assert!(unconfirmed_drop_in(Some(&overview), &market_id).is_none());
        assert!(unconfirmed_drop_in(Some(&overview), &local_id).is_none());
        assert!(
            page_ref.selected_plugin().is_some(),
            "已登记但停用的市场插件必须由目录条目接管详情"
        );
        let rows = page_ref.visible_rows(&snapshot.catalog.plugins, "");
        let disabled_label = crate::locale::text("已禁用", "Disabled");
        assert!(
            rows.iter().all(|row| {
                row.status
                    .as_ref()
                    .is_some_and(|(label, _)| label == &disabled_label)
            }),
            "已登记停用扩展列表状态必须显示已禁用而非待确认"
        );
    });
    pump(&runtime, visual);
    assert_eq!(
        readme_calls.load(Ordering::SeqCst),
        1,
        "已登记停用的市场插件必须正常读取 README"
    );
    visual.update(|window, _| {
        let labels: Vec<String> = gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter(|node| node.visible())
            .filter_map(|node| node.label().map(ToString::to_string))
            .collect();
        let enable = crate::locale::text("启用", "Enable");
        let confirm_drop_in = crate::locale::text("确认并启用", "Confirm and enable");
        assert!(
            labels.iter().any(|label| label == enable.as_ref()),
            "已登记停用市场扩展必须显示启用按钮: {labels:?}"
        );
        assert!(
            !labels.iter().any(|label| label == confirm_drop_in.as_ref()),
            "不得误显示确认并启用按钮: {labels:?}"
        );
    });

    // It is important to avoid misclassifying purely local, registered plugins that have been disabled as having been manually added/activated.
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.select(SelectedEntry::Plugin(local_id.clone()), cx);
        });
    });
    pump(&runtime, visual);
    visual.update(|window, _| {
        let labels: Vec<String> = gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter(|node| node.visible())
            .filter_map(|node| node.label().map(ToString::to_string))
            .collect();
        let enable = crate::locale::text("启用", "Enable");
        let confirm_drop_in = crate::locale::text("确认并启用", "Confirm and enable");
        assert!(
            labels.iter().any(|label| label == enable.as_ref()),
            "已登记停用本地扩展必须显示启用按钮: {labels:?}"
        );
        assert!(
            !labels.iter().any(|label| label == confirm_drop_in.as_ref()),
            "不得误显示确认并启用按钮: {labels:?}"
        );
    });
}

/// orphan data is exposed in both the independent group and market catalog details, with the
/// "cleanup residual extension data..." process completed and the `Confirmation::DeleteData`
/// end-to-end process finished; extensions that are still installed/unmounted are protected by the
/// lifecycle mechanism and cannot be deleted.
///
/// @author kongweiguang
#[gpui_kit::test]
fn orphan_data_cleanup_flow_and_installed_delete_protection(app: &mut TestAppContext) {
    let orphan_local = PluginId::parse("acme.orphan-local").unwrap();
    let orphan_market = PluginId::parse("acme.orphan-market").unwrap();
    let installed_id = PluginId::parse("acme.installed").unwrap();

    let mut overview = ExtensionsOverview::default();
    overview.orphan_data.insert(orphan_local.clone());
    overview.orphan_data.insert(orphan_market.clone());
    overview.installed.insert(
        installed_id.clone(),
        installed_view(true, false, PluginInstallStatus::Ready),
    );
    overview.state.enabled.insert(installed_id.clone(), true);

    let snapshot = catalog_snapshot(vec![catalog_plugin(orphan_market.as_str())]);
    let store = Arc::new(FakeStore::new(overview.clone(), Vec::new()));
    let delete_calls = store.delete_calls.clone();
    let (runtime, page, visual) = page_fixture(app, store, Arc::new(FakeCatalog::default()));
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
            page.select(SelectedEntry::Plugin(orphan_market.clone()), cx);
        });
        let entries = page.read(app).list_entries(&snapshot.catalog.plugins, "");
        let orphan_rows = rows_in_group(&entries, RowGroup::OrphanData);
        assert_eq!(orphan_rows.len(), 1);
        assert_eq!(orphan_rows[0].element_key, orphan_local.as_str());
    });
    pump(&runtime, visual);
    assert!(
        visual.debug_bounds("extension-clean-orphan-data").is_some(),
        "从目录条目打开孤儿数据扩展详情也必须暴露清理残留扩展数据入口"
    );

    // Select the orphan data entries that are not listed in the market directory, click the “Cleanup” button, and confirm the completion of the cleanup process.
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.select(SelectedEntry::Plugin(orphan_local.clone()), cx);
        });
    });
    pump(&runtime, visual);
    let clean_btn = visual
        .debug_bounds("extension-clean-orphan-data")
        .expect("孤儿数据详情必须暴露清理按钮");
    visual.simulate_click(clean_btn.center(), Modifiers::default());
    pump(&runtime, visual);
    visual.update(|_, app| {
        assert!(matches!(
            &page.read(app).confirmation,
            Some(Confirmation::DeleteData(id)) if id == &orphan_local
        ));
    });
    let confirm_center = visual
        .update(|window, _| {
            gpui_kit::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.visible()
                        && node.role() == Some(Role::Button)
                        && node
                            .label()
                            .is_some_and(|l| l == "删除数据" || l == "Delete data")
                })
                .map(|node| node.bounds().center())
        })
        .expect("确认删除数据按钮应可见");
    visual.simulate_click(confirm_center, Modifiers::default());
    pump(&runtime, visual);
    assert_eq!(
        delete_calls.lock().unwrap().as_slice(),
        std::slice::from_ref(&orphan_local)
    );
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(
            !page
                .overview
                .as_ref()
                .unwrap()
                .orphan_data
                .contains(&orphan_local),
            "清理后回读应从 orphan_data 移除"
        );
    });

    // For those extensions that are still installed, protection measures must be taken to prevent their deletion. Clear reasons should also be provided for such actions.
    let (disabled, reason) =
        super::detail_sections::delete_data_protection(false, false, true, false);
    assert!(disabled);
    assert!(reason.is_some());
    let (disabled_pending, reason_pending) =
        super::detail_sections::delete_data_protection(false, false, true, true);
    assert!(disabled_pending);
    assert!(reason_pending.is_some());
}

/// In the empty category view, there is a “Clear Filters” button. Clicking on this button allows you to reset both the categories and search conditions with just one click.
///
/// @author kongweiguang
#[gpui_kit::test]
fn category_empty_state_clears_filter_and_search(app: &mut TestAppContext) {
    let snapshot = catalog_snapshot(vec![catalog_plugin("acme.one")]);
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(ExtensionsOverview::default());
            page.filter.category = Some("missing-category".to_owned());
            page.active = true;
        });
    });
    pump(&runtime, visual);
    let clear_btn = visual
        .debug_bounds("extensions-clear-category")
        .expect("分类空态必须显示清除筛选按钮");
    visual.simulate_click(clear_btn.center(), Modifiers::default());
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.filter.category.is_none(), "点击清除筛选必须复位分类");
        assert!(
            !page.visible_rows(&snapshot.catalog.plugins, "").is_empty(),
            "复位后目录条目应重新可见"
        );
    });
}

/// The height of the page header remains constant regardless of the current loading status, errors,
/// or warnings. The toolbar and list below the header do not get compressed. In cases where
/// retrying is not necessary, a “Close” button is provided for the notification bubble. Upon
/// clicking this button, `self.status` will be cleared, and the notification bubble will disappear.
///
/// @author kongweiguang
#[gpui_kit::test]
fn header_height_stays_constant_and_status_dismiss_clears_status(app: &mut TestAppContext) {
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.simulate_resize(size(px(400.), px(600.)));
    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = None;
            page.catalog = Some(empty_catalog_snapshot());
            page.active = true;
        });
    });
    pump(&runtime, visual);
    let toolbar_loading = visual
        .debug_bounds("extensions-search")
        .expect("加载中工具栏搜索可见");

    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.overview = Some(ExtensionsOverview::default());
        });
    });
    pump(&runtime, visual);
    let toolbar_ready = visual
        .debug_bounds("extensions-search")
        .expect("加载后工具栏搜索可见");
    assert_eq!(
        toolbar_loading.origin.y, toolbar_ready.origin.y,
        "overview 加载前后页头不得挤动工具栏位置"
    );

    visual.update(|_, app| {
        page.update(app, |page, _| {
            page.status = Some("已更新 1 个扩展 · 重启后生效".to_owned());
            page.status_is_warning = true;
        });
    });
    pump(&runtime, visual);
    let toolbar_status = visual
        .debug_bounds("extensions-search")
        .expect("状态提示出现后工具栏搜索可见");
    assert_eq!(
        toolbar_ready.origin.y, toolbar_status.origin.y,
        "状态提示出现时页头不得挤动工具栏位置"
    );

    let status_btn = visual
        .debug_bounds("extensions-status")
        .expect("状态提示触发器可见");
    visual.simulate_click(status_btn.center(), Modifiers::default());
    pump(&runtime, visual);
    let dismiss_btn = visual
        .debug_bounds("extensions-status-dismiss")
        .expect("无重试提示的气泡必须提供关闭按钮");
    visual.simulate_click(dismiss_btn.center(), Modifiers::default());
    pump(&runtime, visual);
    visual.update(|_, app| {
        assert!(page.read(app).status.is_none(), "关闭后必须清除 status");
    });
    assert!(
        visual.debug_bounds("extensions-status").is_none(),
        "清除后页头状态触发器应消失"
    );
    assert!(
        visual.debug_bounds("extensions-status-dismiss").is_none(),
        "点击关闭后气泡必须关闭"
    );
}

/// The reading and matching of the README files associated with the currently selected plugins have been completed. These files are stored in `deactivate` for later use. When returning to the extended page, there will be no interruptions or redundant downloads.
///
/// @author kongweiguang
#[gpui_kit::test]
fn deactivate_preserves_cached_readme_until_selection_changes(app: &mut TestAppContext) {
    let first = PluginId::parse("acme.aa").unwrap();
    let snapshot = catalog_snapshot(vec![catalog_plugin(first.as_str())]);
    let catalog = Arc::new(FakeCatalog::default());
    let calls = catalog.readme_calls.clone();
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        catalog,
    );
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
            page.select(SelectedEntry::Plugin(first.clone()), cx);
        });
    });
    pump(&runtime, visual);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    visual.update(|_, app| {
        page.update(app, |page, cx| page.deactivate(cx));
        let page_ref = page.read(app);
        assert!(
            page_ref.readme.is_some(),
            "已加载的匹配 README 缓存不能在 deactivate 时丢失"
        );
        assert!(page_ref.readme_attempted, "已缓存 README 应保持去重标记");
    });
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.active = true;
            cx.notify();
        });
    });
    pump(&runtime, visual);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "切回扩展页不得重复拉取已缓存的 README"
    );
}

/// During `self.writing`, a busy indicator is displayed at the details section during the write phase. This indicator is cleared after the read-back operation is completed.
///
/// @author kongweiguang
#[gpui_kit::test]
fn writing_state_exposes_stage_indicator_and_clears_on_finish(app: &mut TestAppContext) {
    let id = PluginId::parse("acme.notes").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.installed.insert(
        id.clone(),
        installed_view(true, false, PluginInstallStatus::Ready),
    );
    overview.state.enabled.insert(id.clone(), true);
    let snapshot = catalog_snapshot(vec![catalog_plugin(id.as_str())]);
    let store = Arc::new(FakeStore::new(overview.clone(), Vec::new()));
    let (gate_tx, gate_rx) = oneshot::channel();
    *store.change_gate.lock().unwrap() = Some(gate_rx);
    let (runtime, page, visual) = page_fixture(app, store, Arc::new(FakeCatalog::default()));
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
            page.select(SelectedEntry::Plugin(id.clone()), cx);
            page.run_operation(Operation::Change(ExtensionChange::Disable(id.clone())), cx);
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.writing);
        assert_eq!(
            page.active_write.as_ref().map(|w| w.stage),
            Some(WriteStage::Disabling)
        );
    });
    assert!(
        visual.debug_bounds("extension-writing-indicator").is_some(),
        "写操作在途期间详情头部必须展示阶段忙态指示"
    );
    let _ = gate_tx.send(());
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.writing);
        assert!(page.active_write.is_none());
    });
    assert!(
        visual.debug_bounds("extension-writing-indicator").is_none(),
        "写操作完成后忙态指示必须消失"
    );
}

/// If the address is empty or invalid, the "Repository" button will not be rendered. In the case of a wide window direction key selection, the state will be set to `back_to_list = false`, just like when clicking.
///
/// @author kongweiguang
#[gpui_kit::test]
fn empty_or_invalid_repository_omits_button_and_wide_arrow_unifies_back_to_list(
    app: &mut TestAppContext,
) {
    let mut first = catalog_plugin("acme.norepo");
    first.repository = String::new();
    let mut second = catalog_plugin("acme.badrepo");
    second.repository = "javascript:alert(1)".to_owned();
    let snapshot = catalog_snapshot(vec![first.clone(), second.clone()]);
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.catalog = Some(snapshot.clone());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
            page.select(SelectedEntry::Plugin(first.id.clone()), cx);
        });
    });
    pump(&runtime, visual);
    assert!(
        visual.debug_bounds("extension-repository").is_none(),
        "空 repository 地址不能渲染无用仓库按钮"
    );
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.move_selection(1, true, cx);
        });
        let page = page.read(app);
        assert_eq!(
            page.selected,
            Some(SelectedEntry::Plugin(second.id.clone()))
        );
        assert!(
            !page.back_to_list,
            "宽窗方向键选中应与点击统一保持 back_to_list = false"
        );
    });
    pump(&runtime, visual);
    assert!(
        visual.debug_bounds("extension-repository").is_none(),
        "无效 repository 地址不能渲染无用仓库按钮"
    );
}

/// After canceling the first network directory refresh, it is not possible to remain stuck in “Reading market directory…” permanently. The system must return to the recovery state where refreshing and changing sources are possible.
///
/// @author kongweiguang
#[gpui_kit::test]
fn cancelling_initial_catalog_refresh_falls_back_to_recoverable_empty_state(
    app: &mut TestAppContext,
) {
    let store = Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new()));
    let catalog = Arc::new(FakeCatalog::default());
    let (_gate_tx, gate_rx) = oneshot::channel();
    *catalog.refresh_gate.lock().unwrap() = Some(gate_rx);
    let (runtime, page, visual) = page_fixture(app, store, catalog);

    visual.update(|_, app| {
        page.update(app, |page, cx| page.activate(cx));
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.catalog.is_none());
        assert!(page.refreshing);
        assert!(page.can_cancel_catalog_refresh());
    });
    assert!(
        visual
            .debug_bounds("extensions-empty-catalog-reading")
            .is_some(),
        "刷新进行中应显示正在读取目录"
    );

    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.cancel_refresh();
            cx.notify();
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(!page.refreshing);
        assert!(page.catalog.is_none());
        assert!(page.catalog_error.is_none());
    });
    assert!(
        visual
            .debug_bounds("extensions-empty-catalog-reading")
            .is_none(),
        "取消首次刷新后不得继续卡在读取提示"
    );
    assert!(
        visual.debug_bounds("extensions-empty-refresh").is_some(),
        "取消首次刷新后必须提供刷新目录恢复按钮"
    );
    assert!(
        visual.debug_bounds("extensions-empty-source").is_some(),
        "取消首次刷新后必须提供商店来源恢复按钮"
    );
}

/// `dev_link` development-related extensions must be skipped in `update_selection` and
/// `update_candidates`. Details regarding how to resolve these issues can be found on the relevant
/// pages. For errors that are not due to drop-in conflicts, the specific reason for
/// `error.public_message()` must be retained.
///
/// @author kongweiguang
#[gpui_kit::test]
fn dev_link_excluded_from_updates_and_conflict_preserves_specific_reason(app: &mut TestAppContext) {
    let dev_id = PluginId::parse("acme.devlink").unwrap();
    let normal_id = PluginId::parse("acme.normal").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.installed.insert(
        dev_id.clone(),
        installed_view(true, true, PluginInstallStatus::Ready),
    );
    overview.installed.insert(
        normal_id.clone(),
        installed_view(true, false, PluginInstallStatus::Ready),
    );
    overview.state.enabled.insert(dev_id.clone(), true);
    overview.state.enabled.insert(normal_id.clone(), true);

    let mut dev_plugin = catalog_plugin(dev_id.as_str());
    dev_plugin.versions[0].version = PluginVersion::parse("2.0.0").unwrap();
    let mut normal_plugin = catalog_plugin(normal_id.as_str());
    normal_plugin.versions[0].version = PluginVersion::parse("2.0.0").unwrap();
    let snapshot = catalog_snapshot(vec![dev_plugin.clone(), normal_plugin.clone()]);

    let store = Arc::new(FakeStore::new(overview.clone(), Vec::new()));
    store
        .install_outcomes
        .lock()
        .unwrap()
        .push_back(FakeInstallOutcome::Conflict("当前为开发链接，无法直接覆盖"));
    let (runtime, page, visual) = page_fixture(app, store, Arc::new(FakeCatalog::default()));

    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
            assert!(
                page.update_selection(&dev_id).is_none(),
                "dev_link 扩展不得被判定为可市场更新"
            );
            assert!(page.update_selection(&normal_id).is_some());
            let candidates = page.update_candidates();
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].id, normal_id);
            page.select(SelectedEntry::Plugin(dev_id.clone()), cx);
        });
    });
    pump(&runtime, visual);
    assert!(
        visual.debug_bounds("extension-install").is_none(),
        "dev_link 详情不得展示必败的更新按钮"
    );
    assert!(
        visual.debug_bounds("extension-update-blocked").is_some(),
        "dev_link 详情必须展示解除开发链接说明"
    );

    // It is necessary to specify the specific business reasons for any non-drop-in Conflict errors.
    let target = selection(&normal_plugin, "1.0.0", Some(&snapshot.identity)).unwrap();
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.run_operation(Operation::Install(target.clone()), cx);
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.status_is_warning);
        assert_eq!(
            page.status.as_deref(),
            Some("当前为开发链接，无法直接覆盖"),
            "Conflict 必须保留具体错误文案而不是吞掉"
        );
    });
}

/// Even if no `overview.pending` is written, as long as `restart_required == true` is returned, the
/// "Restart Now" button must be displayed immediately at the page header. Additionally, for entries
/// that are damaged in `render_catalog_detail`, only the unmount entry will be displayed.
///
/// @author kongweiguang
#[gpui_kit::test]
fn restart_required_shows_header_restart_and_corrupt_catalog_entry_hides_toggle(
    app: &mut TestAppContext,
) {
    let ok_id = PluginId::parse("acme.toggleable").unwrap();
    let corrupt_id = PluginId::parse("acme.corrupt").unwrap();
    let mut overview = ExtensionsOverview::default();
    overview.installed.insert(
        ok_id.clone(),
        installed_view(true, false, PluginInstallStatus::Ready),
    );
    overview.installed.insert(
        corrupt_id.clone(),
        installed_view(true, false, PluginInstallStatus::Corrupt),
    );
    overview.state.enabled.insert(ok_id.clone(), true);
    overview.state.enabled.insert(corrupt_id.clone(), true);
    let snapshot = catalog_snapshot(vec![
        catalog_plugin(ok_id.as_str()),
        catalog_plugin(corrupt_id.as_str()),
    ]);
    let store = Arc::new(FakeStore::new(overview.clone(), Vec::new()));
    let (runtime, page, visual) = page_fixture(app, store, Arc::new(FakeCatalog::default()));

    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.overview = Some(overview.clone());
            page.catalog = Some(snapshot.clone());
            page.active = true;
            page.select(SelectedEntry::Plugin(corrupt_id.clone()), cx);
        });
    });
    pump(&runtime, visual);
    assert!(
        visual.debug_bounds("extensions-restart").is_none(),
        "初始无重启需求时不展示立即重启按钮"
    );
    assert!(
        visual.debug_bounds("extension-manage").is_none(),
        "损坏目录条目不得展示无效启停按钮"
    );
    assert!(
        visual
            .debug_bounds("extension-uninstall-unavailable")
            .is_some(),
        "损坏目录条目必须展示卸载入口"
    );

    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.run_operation(
                Operation::Change(ExtensionChange::Disable(ok_id.clone())),
                cx,
            );
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(
            page.overview
                .as_ref()
                .is_some_and(|ov| ov.pending.is_empty())
        );
        assert!(
            page.restart_required,
            "启停回执 restart_required=true 后必须置位页面重启标记"
        );
    });
    assert!(
        visual.debug_bounds("extensions-restart").is_some(),
        "启停返回 restart_required=true 后页头必须展示立即重启按钮"
    );
}

/// If the save operation in the source editor fails, cancel it and reopen the editor. The old `source_error` must be cleared to prevent any residual data from remaining.
///
/// @author kongweiguang
#[gpui_kit::test]
fn catalog_source_cancel_and_reopen_clears_stale_source_error(app: &mut TestAppContext) {
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    visual.update(|window, app| {
        page.update(app, |page, cx| {
            page.catalog = Some(empty_catalog_snapshot());
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
            page.open_source_editor(window, cx);
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.fail_catalog_source_save("旧来源校验失败".to_owned(), cx);
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        assert_eq!(
            page.read(app).source_error.as_deref(),
            Some("旧来源校验失败")
        );
    });

    // Escape closes the popover and exits the clear_source_dialog. Old errors should be cleared immediately, and no remnants will remain after reopening.
    visual.simulate_keystrokes("escape");
    pump(&runtime, visual);
    visual.update(|window, app| {
        assert!(page.read(app).source_error.is_none());
        page.update(app, |page, cx| page.open_source_editor(window, cx));
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let page = page.read(app);
        assert!(page.source_dialog_open);
        assert!(
            page.source_error.is_none(),
            "取消后重开商店来源弹层不得残留旧报错"
        );
    });
}

/// The expansion details container must ensure that long introductions and Markdown-formatted
/// README texts are wrapped automatically within the width of the right-side details panel. It is
/// important to avoid horizontal cutting of the content due to insufficient space for `min_w(0)` to
/// expand beyond the boundaries of the flex panel.
///
/// @author kongweiguang
#[gpui_kit::test]
fn detail_body_wraps_long_overview_and_readme_within_pane(app: &mut TestAppContext) {
    let (runtime, page, visual) = page_fixture(
        app,
        Arc::new(FakeStore::new(ExtensionsOverview::default(), Vec::new())),
        Arc::new(FakeCatalog::default()),
    );
    let long_description = "在本机选择共享目录，用浏览器在同一局域网内浏览、上传与下载文件。HTTP 明文传输，请只在受信任的局域网内使用，并确认右侧正文在窄窗下不会水平裁切。".repeat(3);
    let long_readme = format!(
        "# 局域网文件传输\n\n{}\n\n- 市场安装（推荐）：打开 Kerminal，进入「设置 → 扩展」，搜索局域网文件传输并点击安装，重启后即可在右侧工具栏直接开启共享服务。",
        "局域网文件传输 (LAN File Transfer) 是一款 Kerminal 外部插件 (Rust Sidecar)，支持在 Kerminal 内一键选择本机目录并生成局域网二维码访问链接。".repeat(3)
    );
    let mut snapshot = catalog_snapshot(vec![catalog_plugin("kongweiguang.lan-transfer")]);
    snapshot.catalog.plugins[0]
        .description
        .insert("zh-CN".to_owned(), long_description);
    let id = snapshot.catalog.plugins[0].id.clone();

    visual.update(|_, app| {
        page.update(app, |page, cx| {
            page.catalog = Some(snapshot);
            page.overview = Some(ExtensionsOverview::default());
            page.active = true;
            page.selected = Some(SelectedEntry::Plugin(id.clone()));
            page.readme_plugin = Some(id);
            page.readme = Some(long_readme);
            cx.notify();
        });
    });
    pump(&runtime, visual);

    visual.update(|_, app| {
        let scroll = &page.read(app).detail_scroll;
        let viewport = scroll.bounds();
        let max_offset = scroll.max_offset();
        assert!(
            viewport.size.width > px(100.) && viewport.size.width <= px(700.),
            "详情正文视口宽度必须受限于右侧详情栏，实际: {:?}",
            viewport.size
        );
        assert!(
            max_offset.x <= px(1.),
            "详情正文不得因长文本横向撑出裁切，max_offset: {:?}",
            max_offset
        );
    });
}

/// Testing and acceptance processes involve reading the currently effective source. In the running state, only through proper configuration can a record be saved; no variable entries are allowed.
///
/// The accessor only serves the assertion, and it is placed in the test module. There is no need to reserve an entry for testing in the production source code.
///
/// @author kongweiguang
impl ExtensionsPage {
    pub(crate) fn current_source_url(&self) -> String {
        self.service.source_url()
    }

    /// Testing and acceptance phase: verifying that the sources for reading data are still being processed, and there are no pending acknowledgments. In the running state, no mutable entries should be exposed.
    ///
    /// @author kongweiguang
    pub(crate) fn catalog_source_saving(&self) -> bool {
        self.source_saving
    }

    /// Failed to save test and acceptance data sources. Returns None if there are no errors.
    ///
    /// @author kongweiguang
    pub(crate) fn catalog_source_error(&self) -> Option<&str> {
        self.source_error.as_deref()
    }

    /// The test involves submitting requests from real-page entries, ensuring that the panel’s storage path matches the status of the pages being verified.
    ///
    /// Only used for UI testing: The production path must be triggered by the user clicking the save button; it cannot bypass the busy gate.
    ///
    /// @author kongweiguang
    pub(crate) fn submit_source_url_for_test(
        &mut self,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.source_input
            .update(cx, |input, cx| input.set_value(url, window, cx));
        self.request_source_save(cx);
    }

    /// It can be seen that the row projection is reserved for testing assertions; the production render and keyboard navigation use the full sequence of entries.
    ///
    /// The production path no longer consumes this data, thereby preventing another divergence of
    /// the two indexes. Therefore, this implementation is kept in the test module. Only one copy of
    /// the source code remains, which actually represents the true projection of `list_entries`.
    ///
    /// @author kongweiguang
    fn visible_rows(&self, plugins: &[CatalogPlugin], query: &str) -> Vec<ExtensionRow> {
        self.list_entries(plugins, query)
            .into_iter()
            .filter_map(|entry| match entry {
                ListEntry::Row(row) => Some(*row),
                ListEntry::Header { .. } => None,
            })
            .collect()
    }
}
