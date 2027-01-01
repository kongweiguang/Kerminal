//! Set up real-time GPUI mouse and keyboard interactions for the production panel, with persistent functionality.
//!
//! @author kongweiguang

#[path = "preferences_color_sampling.rs"]
mod color_sampling;

#[path = "preferences_mcp.rs"]
mod mcp;

#[path = "preferences_keyword_regressions.rs"]
mod keyword_regressions;

#[path = "preferences_initial_scroll.rs"]
mod initial_scroll;

#[path = "preferences_save_recovery.rs"]
mod save_recovery;

use std::{
    collections::BTreeMap,
    ffi::OsString,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use gpui_kit::{
    AppContext as _, Bounds, ElementId, Entity, MouseButton, Pixels, ScrollDelta, ScrollEvent,
    TestAppContext, VisualTestContext, hsla, point, px, size,
};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor,
    extensions::{
        CatalogSelection, CatalogSnapshot, CatalogSource, DEFAULT_PLUGIN_CATALOG_URL,
        DropInInspection, ExtensionChange, ExtensionIcon, ExtensionReceipt, ExtensionsService,
        InstallProgress, LocalPackageInspection, PluginPackageStore,
    },
    preferences::{
        ConfigurationGuideStatus, ConfigurationRepository, DefaultLocalShellProvider,
        KeybindingScope, PreferencesService, ProfileDraft, ProfileRepository, ProfileRevision,
        ProfileService, SettingsRepository, SettingsSnapshot, VersionedProfile, VersionedSettings,
    },
};
use kerminal_domain::{
    plugins::{PluginId, PluginStoreState},
    preferences::{
        ConfigDocument, ConfigDocumentPath, ConfigRevision, ConfigurationMode,
        ConfigurationRecoveryState,
    },
    sessions::LocalSessionTarget,
};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::render_desktop_about::{
    MAIN_SHORTCUT_PRESENTATIONS, display_repository_url, display_shortcut,
    main_settings_shortcut_visible, main_shortcut_order, main_shortcut_presentation,
    shortcut_display_scope,
};
use super::{KeyboardPlatform, PreferencesPanel, PreferencesPanelServices};

/// The expected list of additional actions is part of the regression input, and does not exist in the production render module. These constants are reserved for testing purposes only.
const GPUI_ONLY_SHORTCUT_ACTIONS: [&str; 5] = [
    "terminal.search",
    "workspace.quickOpen",
    "workspace.commandPalette",
    "application.quit",
    "terminal.paste",
];

#[derive(Clone)]
struct MemorySettingsRepository {
    state: Arc<Mutex<MemorySettingsState>>,
}

struct MemorySettingsState {
    settings: SettingsSnapshot,
    revision: Option<ConfigRevision>,
    next_revision: u64,
    save_count: usize,
    save_attempt_count: usize,
    fail_next_settings_save: bool,
    /// Specifies which attempt at actual saving failed. This is used to verify that any subsequent unsuccessful attempts were indeed due to issues with the source.
    fail_settings_save_attempt: Option<usize>,
    /// Suspend the next save until the test is completed. This ensures that any issues related to the saved requests can be reproduced reliably.
    hold_next_settings_save: Option<oneshot::Receiver<()>>,
    unknown_after_settings_save: bool,
    /// After writing, it returns an unknown result, but read-back is allowed. This is used to verify the confirmation branch for unknown results.
    unknown_after_settings_save_confirmable: bool,
    fail_next_settings_read: bool,
    settings_read_count: usize,
    /// The next read-back will return a source address different from that of the disk, which is used to ensure that the running source is not switched when the read-back results are inconsistent.
    override_next_read_url: Option<String>,
    profiles: Vec<VersionedProfile>,
    profile_saves: usize,
    unknown_after_profile_save: bool,
    unknown_after_default_save: bool,
}

impl MemorySettingsRepository {
    /// Create an isolated storage environment using the default settings. This ensures that the testing only covers the actual call chains between the panel and the application port.
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(MemorySettingsState {
                settings: SettingsSnapshot::default(),
                revision: None,
                next_revision: 1,
                save_count: 0,
                save_attempt_count: 0,
                fail_next_settings_save: false,
                fail_settings_save_attempt: None,
                hold_next_settings_save: None,
                unknown_after_settings_save: false,
                unknown_after_settings_save_confirmable: false,
                fail_next_settings_read: false,
                settings_read_count: 0,
                override_next_read_url: None,
                profiles: Vec::new(),
                profile_saves: 0,
                unknown_after_profile_save: false,
                unknown_after_default_save: false,
            })),
        }
    }

    /// Returns the confirmed value of the storage operation and the actual number of saves, thereby proving that the UI operations have successfully been persisted to the persistent storage.
    fn snapshot(&self) -> (SettingsSnapshot, usize) {
        let state = self.state.lock().expect("settings state is not poisoned");
        (state.settings.clone(), state.save_count)
    }

    /// Only allowing the next save request to fail, thereby verifying that the interface retains drafts and can be restored through retries.
    ///
    /// @author kongweiguang
    fn fail_next_settings_save(&self) {
        self.state.lock().unwrap().fail_next_settings_save = true;
    }

    /// Count both failed and successful requests together, to avoid misclassifying automatic retries or repeated clicks as actual submissions.
    ///
    /// @author kongweiguang
    fn save_attempt_count(&self) -> usize {
        self.state.lock().unwrap().save_attempt_count
    }

    /// Only cause the next read-back to fail, to distinguish between "saved but failed read-back" and save failure.
    ///
    /// @author kongweiguang
    fn fail_next_settings_read(&self) {
        self.state.lock().unwrap().fail_next_settings_read = true;
    }

    /// The number of read-back operations is used to prove that the authoritative settings were indeed reread before switching the operating source.
    ///
    /// @author kongweiguang
    fn settings_read_count(&self) -> usize {
        self.state.lock().unwrap().settings_read_count
    }

    /// The next read-back will return the specified source, simulating a situation where the disk content is inconsistent with the submitted value.
    ///
    /// @author kongweiguang
    fn override_next_settings_read_url(&self, url: &str) {
        self.state.lock().unwrap().override_next_read_url = Some(url.to_owned());
    }

    /// Suspend the next save operation and return the handle, allowing for the injection of source requests or editing during the actual saving process.
    ///
    /// Use oneshot instead of sleep: Save tasks outside the lock. Testing can ensure that they are
    /// released only after the Saving state is completed, thereby avoiding accidental passes caused
    /// by timer jitter.
    ///
    /// @author kongweiguang
    fn hold_next_settings_save(&self) -> oneshot::Sender<()> {
        let (sender, receiver) = oneshot::channel();
        self.state.lock().unwrap().hold_next_settings_save = Some(receiver);
        sender
    }

    /// This option allows for the failure of attempts to save at a specified sequence number. This ensures that only the follow-up operations fail, while the successful submissions from the original contributors remain intact.
    ///
    /// @author kongweiguang
    fn fail_settings_save_attempt(&self, attempt: usize) {
        self.state.lock().unwrap().fail_settings_save_attempt = Some(attempt);
    }

    /// The next save operation results in an unknown return value when written to the disk, but the read-back still succeeds. This is used to verify the unknown confirmation branch.
    ///
    /// @author kongweiguang
    fn return_unknown_after_next_save(&self) {
        self.state
            .lock()
            .unwrap()
            .unknown_after_settings_save_confirmable = true;
    }
}

#[async_trait]
impl SettingsRepository for MemorySettingsRepository {
    /// Return the unique test snapshot and CAS revision; reading back can fail independently and be counted, proving that the recovery does not involve replaying writes.
    async fn load_settings(&self) -> AppResult<VersionedSettings> {
        let mut state = self.state.lock().expect("settings state is not poisoned");
        state.settings_read_count += 1;
        if std::mem::take(&mut state.fail_next_settings_read) {
            return Err(AppError::infrastructure("模拟设置读回失败"));
        }
        let mut settings = state.settings.clone();
        if let Some(url) = state.override_next_read_url.take() {
            settings.plugin_catalog_url = url;
        }
        Ok(VersionedSettings {
            settings,
            revision: state.revision.clone(),
        })
    }

    /// For each request, the actual attempt is recorded first. Then, the submission is determined based on factors such as controllable errors and revisions. Unknown results may be accompanied by failures during the initial read-back process.
    ///
    /// The optional hold waits outside the lock, allowing for a deterministic window in which
    /// "actual progress" can be preserved. After releasing the hold, the revision is rechecked to
    /// prevent concurrent modifications during testing from overwriting the old snapshot.
    ///
    /// @author kongweiguang
    async fn save_settings(
        &self,
        settings: SettingsSnapshot,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedSettings> {
        let hold = {
            let mut state = self.state.lock().expect("settings state is not poisoned");
            state.save_attempt_count += 1;
            let attempt = state.save_attempt_count;
            if std::mem::take(&mut state.fail_next_settings_save) {
                return Err(AppError::infrastructure("模拟设置写入失败"));
            }
            if state.fail_settings_save_attempt == Some(attempt) {
                state.fail_settings_save_attempt = None;
                return Err(AppError::infrastructure("模拟后续设置写入失败"));
            }
            if state.revision != expected_revision {
                return Err(AppError::conflict("测试设置 revision 已变化"));
            }
            state.hold_next_settings_save.take()
        };
        if let Some(hold) = hold {
            let _ = hold.await;
        }
        let mut state = self.state.lock().expect("settings state is not poisoned");
        if state.revision != expected_revision {
            return Err(AppError::conflict("测试设置 revision 已变化"));
        }
        let revision = ConfigRevision::from_sha256(format!("settings-ui-{}", state.next_revision));
        state.next_revision += 1;
        state.save_count += 1;
        state.settings = settings.clone();
        state.revision = Some(revision.clone());
        if std::mem::take(&mut state.unknown_after_settings_save) {
            state.fail_next_settings_read = true;
            return Err(AppError::outcome_unknown("模拟设置提交结果未知"));
        }
        if std::mem::take(&mut state.unknown_after_settings_save_confirmable) {
            return Err(AppError::outcome_unknown("模拟设置提交结果未知"));
        }
        Ok(VersionedSettings {
            settings,
            revision: Some(revision),
        })
    }
}

#[async_trait]
impl ConfigurationRepository for MemorySettingsRepository {
    /// This storage facility is only used for isolation testing purposes. The default configuration allows for modifications, and it does not include any mechanisms for restoring the system to its normal state after testing.
    fn recovery_state(&self) -> ConfigurationRecoveryState {
        ConfigurationRecoveryState {
            mode: ConfigurationMode::ReadWrite,
            issues: Vec::new(),
        }
    }

    /// Set up interaction tests without editing the regular TOML documents, to avoid bypassing the typed settings for use cases.
    async fn read(&self, _path: ConfigDocumentPath) -> AppResult<Option<ConfigDocument>> {
        Err(AppError::unsupported("设置 UI fixture 不读取文档"))
    }

    /// The writing of configuration files is handled by the typed CAS system, which sets the appropriate ports. Document editing is not performed using this fixture.
    async fn write(
        &self,
        _path: ConfigDocumentPath,
        _source: String,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ConfigRevision> {
        Err(AppError::unsupported("设置 UI fixture 不写文档"))
    }

    /// Do not seed or update the external Agent guidelines. Keep the UI testing service scope limited to only setting snapshots.
    fn configuration_guide_status(&self) -> ConfigurationGuideStatus {
        ConfigurationGuideStatus::Current
    }
}

#[async_trait]
impl ProfileRepository for MemorySettingsRepository {
    /// Both reading interfaces share the same memory snapshot, ensuring that tests are isolated from the local host data on the machine.
    async fn list_profiles(&self) -> AppResult<Vec<kerminal_domain::preferences::TerminalProfile>> {
        Ok(self
            .list_versioned_profiles()
            .await?
            .into_iter()
            .map(|row| row.profile)
            .collect())
    }

    /// Returns the actual version from the isolated storage, which can be used by both the configuration page and the host interface for processing purposes.
    async fn list_versioned_profiles(&self) -> AppResult<Vec<VersionedProfile>> {
        Ok(self
            .state
            .lock()
            .expect("settings state is not poisoned")
            .profiles
            .clone())
    }

    /// Search for the same test warehouse by using the stable ID. This ensures that the testing path does not rely on another set of fake data.
    async fn get_profile(&self, id: &str) -> AppResult<Option<VersionedProfile>> {
        Ok(self
            .state
            .lock()
            .expect("settings state is not poisoned")
            .profiles
            .iter()
            .find(|row| row.profile.id == id)
            .cloned())
    }

    /// The simulated creation and modification of CASs occur after the actual memory snapshot is updated. Unknown acknowledgments occur after this process.
    async fn save_profile(
        &self,
        draft: ProfileDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedProfile> {
        let mut state = self.state.lock().expect("settings state is not poisoned");
        let id = draft
            .id
            .clone()
            .expect("profile editor supplies a stable ID");
        let index = state.profiles.iter().position(|row| row.profile.id == id);
        if index.map(|index| state.profiles[index].revision.clone()) != expected_revision {
            return Err(AppError::conflict("Profile revision changed"));
        }
        let is_default = index.is_some_and(|index| state.profiles[index].profile.is_default);
        state.next_revision += 1;
        state.profile_saves += 1;
        let row = VersionedProfile {
            profile: kerminal_domain::preferences::TerminalProfile {
                id,
                name: draft.name,
                shell: draft.shell,
                args: draft.args,
                cwd: draft.cwd,
                env: draft.env,
                is_default,
                sidebar_group_id: draft.sidebar_group_id,
                sort_order: draft.sort_order,
                created_at: "test".into(),
                updated_at: "test".into(),
            },
            revision: ConfigRevision::from_sha256(format!("profile-ui-{}", state.next_revision)),
        };
        if let Some(index) = index {
            state.profiles[index] = row.clone();
        } else {
            state.profiles.push(row.clone());
        }
        if std::mem::take(&mut state.unknown_after_profile_save) {
            return Err(AppError::outcome_unknown("Profile save outcome unknown"));
        }
        Ok(row)
    }

    /// Cancel the deletion of the isolated Profile according to the original revision, so that confirmation, cancellation, and actual results can follow the complete UI path.
    ///
    /// @author kongweiguang
    async fn delete_profile(&self, id: &str, expected_revision: ConfigRevision) -> AppResult<bool> {
        let mut state = self.state.lock().expect("settings state is not poisoned");
        let Some(index) = state.profiles.iter().position(|row| row.profile.id == id) else {
            return Ok(false);
        };
        if state.profiles[index].revision != expected_revision {
            return Err(AppError::conflict("Profile revision changed"));
        }
        state.profiles.remove(index);
        Ok(true)
    }

    /// Perform CAS operations on the complete list of revisions. After successful simulation, recoverable transactions with unknown receipts can be processed.
    async fn set_default_profile(
        &self,
        id: &str,
        expected_revisions: Vec<ProfileRevision>,
    ) -> AppResult<VersionedProfile> {
        let mut state = self.state.lock().expect("settings state is not poisoned");
        if expected_revisions.len() != state.profiles.len()
            || state.profiles.iter().any(|row| {
                !expected_revisions.iter().any(|revision| {
                    revision.profile_id == row.profile.id && revision.revision == row.revision
                })
            })
        {
            return Err(AppError::conflict("Profile revisions changed"));
        }
        if !state.profiles.iter().any(|row| row.profile.id == id) {
            return Err(AppError::not_found("Profile missing"));
        }
        for row in &mut state.profiles {
            row.profile.is_default = row.profile.id == id;
        }
        let row = state
            .profiles
            .iter()
            .find(|row| row.profile.id == id)
            .expect("validated profile")
            .clone();
        if std::mem::take(&mut state.unknown_after_default_save) {
            return Err(AppError::outcome_unknown("Default profile outcome unknown"));
        }
        Ok(row)
    }
}

struct TestDefaultShell;

impl DefaultLocalShellProvider for TestDefaultShell {
    /// This method is only called when the Profile page attempts to execute the default shell. The returned program is fictional and intended to prevent the detection of the actual machine.
    fn resolve_default(&self) -> AppResult<LocalSessionTarget> {
        Ok(LocalSessionTarget {
            program: OsString::from("kerminal-settings-test-shell"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        })
    }
}

/// Only the directory port for source switching is implemented; the directory contents are returned as empty, thereby avoiding the need to configure any network or caching-related dependencies during testing.
#[derive(Default)]
struct SourceOnlyCatalog {
    source_url: Mutex<String>,
}

#[async_trait]
impl CatalogSource for SourceOnlyCatalog {
    /// An empty string follows the official default output, which is consistent with the semantics of setting "Leave blank = Official" for snapshots.
    fn source_url(&self) -> String {
        let url = self.source_url.lock().unwrap().clone();
        if url.is_empty() {
            DEFAULT_PLUGIN_CATALOG_URL.to_owned()
        } else {
            url
        }
    }

    /// The switching results are accurately saved, and the application’s URL validation is reused. Illegal addresses result in an explicit failure.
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

    /// Set the source test to not display plugin icons, and always return an empty value to use as a placeholder on the page.
    ///
    /// @author kongweiguang
    async fn icon(
        &self,
        _id: &PluginId,
        _cancellation: CancellationToken,
    ) -> AppResult<Option<Arc<[u8]>>> {
        Ok(None)
    }

    /// The source configuration specifies that no network access is required during testing. The failure results are sufficient to render the page in an offline operational state.
    async fn refresh(&self, _cancellation: CancellationToken) -> AppResult<CatalogSnapshot> {
        Err(AppError::invalid("测试不请求目录"))
    }
}

/// The source preservation test does not affect the installation process or the pre-checking of files. Only authoritative states and drop-in observations are involved in the activation process.
struct SourceOnlyStore;

#[async_trait]
impl PluginPackageStore for SourceOnlyStore {
    async fn state(&self) -> AppResult<PluginStoreState> {
        Ok(PluginStoreState::default())
    }

    async fn overview(&self) -> AppResult<kerminal_application::extensions::ExtensionsOverview> {
        Ok(kerminal_application::extensions::ExtensionsOverview::default())
    }

    async fn install_catalog(
        &self,
        _selection: CatalogSelection,
        _progress: watch::Sender<InstallProgress>,
        _cancellation: CancellationToken,
    ) -> AppResult<ExtensionReceipt> {
        Err(AppError::unsupported("来源测试不安装目录包"))
    }

    async fn inspect_file(
        &self,
        _path: std::path::PathBuf,
        _cancellation: CancellationToken,
    ) -> AppResult<LocalPackageInspection> {
        Err(AppError::unsupported("来源测试不预检文件"))
    }

    async fn install_file(
        &self,
        _path: std::path::PathBuf,
        _inspected: LocalPackageInspection,
        _progress: watch::Sender<InstallProgress>,
        _cancellation: CancellationToken,
    ) -> AppResult<ExtensionReceipt> {
        Err(AppError::unsupported("来源测试不安装文件"))
    }

    async fn change(&self, _change: ExtensionChange) -> AppResult<ExtensionReceipt> {
        Err(AppError::unsupported("来源测试不修改插件"))
    }

    async fn inspect_drop_ins(
        &self,
        _cancellation: CancellationToken,
    ) -> AppResult<Vec<DropInInspection>> {
        Ok(Vec::new())
    }

    async fn confirm_drop_in(
        &self,
        _id: PluginId,
        _expected_fingerprint: String,
    ) -> AppResult<ExtensionReceipt> {
        Err(AppError::unsupported("来源测试不确认 drop-in"))
    }

    async fn delete_data(&self, _id: PluginId) -> AppResult<()> {
        Err(AppError::unsupported("来源测试不删除数据"))
    }

    /// Set the source test to not load installed icons; empty results allow the page to use a unified placeholder.
    ///
    /// @author kongweiguang
    async fn icon(
        &self,
        _id: &PluginId,
        _cancellation: CancellationToken,
    ) -> AppResult<Option<ExtensionIcon>> {
        Ok(None)
    }
}

/// Use the Production PreferencesPanel and isolated application repositories to create windows that cover event subscriptions and save receipts.
fn fixture(
    app: &mut TestAppContext,
) -> (
    Runtime,
    Entity<PreferencesPanel>,
    MemorySettingsRepository,
    &mut VisualTestContext,
) {
    fixture_with_mcp(app, None)
}

/// The runtime phase is explicitly injected during testing. The production panel and actual buttons are still used, ensuring that no interactions with the MCP listener on the user’s machine occur.
fn fixture_with_mcp(
    app: &mut TestAppContext,
    mcp_runtime: Option<Arc<dyn kerminal_application::mcp_runtime::McpRuntimeControl>>,
) -> (
    Runtime,
    Entity<PreferencesPanel>,
    MemorySettingsRepository,
    &mut VisualTestContext,
) {
    fixture_with_extensions_and_mcp(app, mcp_runtime, None)
}

/// Add additional isolation extension services to verify that the source storage is indeed set up with a draft, storage CAS, and authoritative read-back.
fn fixture_with_extensions(
    app: &mut TestAppContext,
) -> (
    Runtime,
    Entity<PreferencesPanel>,
    MemorySettingsRepository,
    Arc<SourceOnlyCatalog>,
    &mut VisualTestContext,
) {
    let catalog = Arc::new(SourceOnlyCatalog::default());
    let service = Arc::new(ExtensionsService::new(
        catalog.clone(),
        Arc::new(SourceOnlyStore),
    ));
    let (runtime, panel, repository, visual) =
        fixture_with_extensions_and_mcp(app, None, Some(service));
    (runtime, panel, repository, catalog, visual)
}

/// It’s the only way to modify the panel’s structure. Extended services are optional; it’s better to avoid creating additional plugin pages for all existing settings.
fn fixture_with_extensions_and_mcp(
    app: &mut TestAppContext,
    mcp_runtime: Option<Arc<dyn kerminal_application::mcp_runtime::McpRuntimeControl>>,
    extensions: Option<Arc<ExtensionsService>>,
) -> (
    Runtime,
    Entity<PreferencesPanel>,
    MemorySettingsRepository,
    &mut VisualTestContext,
) {
    app.update(crate::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("settings UI test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let repository = MemorySettingsRepository::new();
    let preferences = PreferencesService::new(Arc::new(repository.clone()));
    let profiles = ProfileService::new(Arc::new(repository.clone()), Arc::new(TestDefaultShell));
    let services = PreferencesPanelServices {
        preferences,
        profiles,
        vault_keys: None,
        configuration_sync: None,
        configuration_changes: None,
        external_protocol: None,
        configuration_directory: None,
        mcp_runtime_available: mcp_runtime.is_some(),
        mcp_runtime,
        executor,
    };
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let mounted_panel = mounted.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let panel = cx.new(|cx| {
            let panel = PreferencesPanel::new(services, window, cx);
            match extensions {
                Some(service) => panel.with_extensions(
                    Some(service),
                    kerminal_application::plugins::HOST_API_VERSION.into(),
                ),
                None => panel,
            }
        });
        *mounted_panel.borrow_mut() = Some(panel.clone());
        gpui_kit::base::Root::new(panel, window, cx)
    });
    let panel = mounted
        .borrow_mut()
        .take()
        .expect("production PreferencesPanel mounted");
    pump_runtime(&runtime, visual);
    (runtime, panel, repository, visual)
}

/// Enable the GPUI virtual clock to bypass the debounce period for autosave operations, and then alternately process notifications and application receipts.
fn pump_runtime(runtime: &Runtime, visual: &mut VisualTestContext) {
    for _ in 0..4 {
        visual
            .cx
            .background_executor
            .advance_clock(Duration::from_millis(400));
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
        draw(visual);
    }
}

/// Draw the entire frame to update the bounds and visibility of the control elements in the observation registry.
fn draw(visual: &mut VisualTestContext) {
    visual.run_until_parked();
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
}

/// In the snapshot, find the control by its stable ID. If necessary, select the closest input child control within the wrapper.
fn observed_element(
    visual: &mut VisualTestContext,
    selector: &str,
) -> gpui_kit::base::test_support::ElementSnapshot {
    draw(visual);
    let id: ElementId = selector.to_owned().into();
    visual.update(|window, _| {
        gpui_kit::base::test_support::find(window, &[], &id)
            .or_else(|| {
                gpui_kit::base::test_support::snapshots(window)
                    .into_iter()
                    .filter(|snapshot| snapshot.path().contains(&id))
                    .min_by_key(|snapshot| (snapshot.value().is_none(), snapshot.path().len()))
            })
            .unwrap_or_else(|| {
                let paths = gpui_kit::base::test_support::snapshots(window)
                    .iter()
                    .map(|snapshot| format!("{:?}", snapshot.path()))
                    .collect::<Vec<_>>()
                    .join(", ");
                panic!("production control {selector} has no observation snapshot; paths: {paths}")
            })
    })
}

/// The keyword control must fully occupy the corresponding scroll area to prevent the center click
/// from falling outside the clip area when the Kit is partially visible. Other controls retain
/// their snapshot semantics; when there is no snapshot, only the actual layout bounds of the
/// production debug selector are used.
///
/// @author kongweiguang
fn target_geometry(visual: &mut VisualTestContext, selector: &str) -> (Bounds<Pixels>, bool) {
    draw(visual);
    let id: ElementId = selector.to_owned().into();
    visual.update(|window, _| {
        let snapshot = gpui_kit::base::test_support::find(window, &[], &id).or_else(|| {
            gpui_kit::base::test_support::snapshots(window)
                .into_iter()
                .filter(|snapshot| snapshot.path().contains(&id))
                .min_by_key(|snapshot| snapshot.path().len())
        });
        if let Some(snapshot) = snapshot {
            let mut visible = snapshot.visible();
            for (container, selector) in [
                ("keyword-rule-list-scroll", "keyword-rule-list-viewport"),
                (
                    "keyword-rule-editor-content",
                    "keyword-rule-editor-viewport",
                ),
            ] {
                if snapshot.path().contains(&ElementId::from(container))
                    && let Some(clip) = window.debug_selector_bounds(selector)
                {
                    let clip = clip.intersect(&window.visual_viewport_bounds());
                    visible &= bounds_within_viewport(snapshot.bounds(), clip);
                }
            }
            return (snapshot.bounds(), visible);
        }

        let bounds = window.debug_selector_bounds(selector).unwrap_or_else(|| {
            panic!("production control {selector} has no snapshot or debug bounds")
        });
        let viewport = window.visual_viewport_bounds();
        (bounds, bounds_within_viewport(bounds, viewport))
    })
}

/// The comparison between the real selector bounds and the GPUI visible viewport takes into account slight rounding of the pixel-based layout.
///
/// @author kongweiguang
fn bounds_within_viewport(bounds: Bounds<Pixels>, viewport: Bounds<Pixels>) -> bool {
    const EDGE_EPSILON: f64 = 0.75;
    bounds.left().to_f64() + EDGE_EPSILON >= viewport.left().to_f64()
        && bounds.top().to_f64() + EDGE_EPSILON >= viewport.top().to_f64()
        && bounds.right().to_f64() <= viewport.right().to_f64() + EDGE_EPSILON
        && bounds.bottom().to_f64() <= viewport.bottom().to_f64() + EDGE_EPSILON
}

/// Distribute events based on the actual bounds of the production snapshot or debug selector, to
/// avoid creating alternative snapshots. After obtaining the bounds, do not repaint between
/// pressing/releasing, ensuring that the event coordinates always hit the hitbox of the same frame
/// as the geometric source. When global states such as process-level locales are changed by
/// parallel use cases, the layout displacement caused by repainting will not cause clicks to land
/// on other controls.
///
/// @author kongweiguang
fn click(visual: &mut VisualTestContext, selector: &str) {
    let (bounds, visible) = target_geometry(visual, selector);
    assert!(visible, "production control {selector} is visible");
    let position = bounds.center();
    visual.simulate_mouse_move(position, None, Default::default());
    visual.simulate_mouse_down(position, MouseButton::Left, Default::default());
    visual.simulate_mouse_up(position, MouseButton::Left, Default::default());
    draw(visual);
}

/// At each step, the cursor’s position is re-calculated based on the current frame, thereby avoiding the situation where the mouse continues to send events to old coordinates after scrolling. The scroll offset is not directly modified.
///
/// @author kongweiguang
fn scroll_until_visible(
    visual: &mut VisualTestContext,
    selector: &str,
    anchor: &str,
    delta_y: f32,
) {
    for _ in 0..32 {
        if target_geometry(visual, selector).1 {
            return;
        }
        let bounds = target_geometry(visual, anchor).0;
        let viewport = visual.update(|window, _| window.visual_viewport_bounds());
        let clipped = bounds.intersect(&viewport);
        let position = if clipped.size.width > px(0.) && clipped.size.height > px(0.) {
            clipped.center()
        } else {
            viewport.center()
        };
        visual.simulate_event(ScrollEvent {
            position,
            delta: ScrollDelta::Lines(point(0., delta_y)),
            ..Default::default()
        });
        draw(visual);
    }
    assert_rendered(visual, selector);
}

/// In Kit's snapshot, partial intersection is allowed. The layout and observation of the snapshot
/// may also be updated frame by frame after scrolling. Only when both frames are fully visible and
/// their positions are stable will a click step be taken. No additional wheel events will be sent
/// once the area has been clipped.
/// @author kongweiguang
fn scroll_target_fully_into_content_clip(
    visual: &mut VisualTestContext,
    panel: &Entity<PreferencesPanel>,
    selector: &str,
) -> (Bounds<Pixels>, Bounds<Pixels>) {
    let mut previous = None;
    for _ in 0..48 {
        let (bounds, visible) = target_geometry(visual, selector);
        let clip = visual.update(|_, cx| panel.read(cx).content_scroll.bounds());
        assert!(
            clip.size.width.to_f64() > 0. && clip.size.height.to_f64() > 0.,
            "preferences content clip must be laid out before scrolling {selector}: {clip:?}"
        );
        if bounds_within_viewport(bounds, clip) {
            if visible && previous == Some((bounds, clip)) {
                return (bounds, clip);
            }
            previous = visible.then_some((bounds, clip));
            continue;
        }

        previous = None;
        let direction = if bounds.top() < clip.top() { 1. } else { -1. };
        visual.simulate_event(ScrollEvent {
            position: clip.center(),
            delta: ScrollDelta::Lines(point(0., direction)),
            ..Default::default()
        });
        draw(visual);
    }

    let bounds = target_geometry(visual, selector).0;
    let clip = visual.update(|_, cx| panel.read(cx).content_scroll.bounds());
    panic!("{selector} did not fully enter content clip: bounds={bounds:?}, clip={clip:?}");
}

/// By entering the event replacement rule field; scrolling only occurs when the target is clipped, while the normal control focus path remains intact.
fn replace_keyword_field(
    visual: &mut VisualTestContext,
    selector: &str,
    anchor: &str,
    delta_y: f32,
    value: &str,
) {
    scroll_until_visible(visual, selector, anchor, delta_y);
    click(visual, selector);
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input(value);
    draw(visual);
}

/// Use the “Generate Rules” button and input controls to create saved rules. Make sure that testing covers all possible UI scenarios involving these new rules.
fn create_keyword_rule(
    runtime: &Runtime,
    visual: &mut VisualTestContext,
    pattern: &str,
    note: &str,
    previous_anchor: Option<&str>,
) {
    if let Some(anchor) = previous_anchor {
        scroll_until_visible(visual, "keyword-new", anchor, 8.);
    }
    click(visual, "keyword-new");
    replace_keyword_field(visual, "keyword-pattern-field", "keyword-new", -8., pattern);
    replace_keyword_field(
        visual,
        "keyword-note-field",
        "keyword-pattern-field",
        -8.,
        note,
    );
    scroll_until_visible(visual, "keyword-save", "keyword-note-field", -8.);
    click(visual, "keyword-save");
    pump_runtime(runtime, visual);
}

/// Assert the visible state of the clip, or that the actual debug bounds without a snapshot control are within the window viewport.
///
/// @author kongweiguang
fn assert_rendered(visual: &mut VisualTestContext, selector: &str) {
    let (_, visible) = target_geometry(visual, selector);
    assert!(
        visible,
        "expected production control {selector} to be visible"
    );
}

/// Confirmed that the target control and all its descendants have been removed from the current GPUI frame.
fn assert_not_rendered(visual: &mut VisualTestContext, selector: &str) {
    draw(visual);
    let id: ElementId = selector.to_owned().into();
    assert!(
        visual.update(|window, _| {
            !gpui_kit::base::test_support::snapshots(window)
                .iter()
                .any(|snapshot| snapshot.path().contains(&id))
        }),
        "expected production control {selector} to be absent"
    );
}

/// The real navigation button mounts all the settings pages in sequence. The Profile and other pages use the same scrolling area.
/// @author kongweiguang
#[gpui_kit::test]
fn production_navigation_opens_all_settings_pages(app: &mut TestAppContext) {
    let (_runtime, _panel, _repository, visual) = fixture(app);
    for (navigation, control) in [
        (
            "preferences-nav-appearance",
            "settings-interface-language-select",
        ),
        ("preferences-nav-terminal", "terminal-scheme-kerminal"),
        ("preferences-nav-profiles", "profile-create"),
        ("preferences-nav-keywords", "keyword-new"),
        ("preferences-nav-suggestions", "suggestions-enabled"),
        ("preferences-nav-sftp", "preferences-sftp-advanced"),
        ("preferences-nav-external-launch", "external-launch-enabled"),
        ("preferences-nav-mcp", "mcp-access-mode-stdio"),
        ("preferences-nav-sync", "workspace-sync-open-directory"),
        ("preferences-nav-desktop", "desktop-notifications-enabled"),
        (
            "preferences-nav-shortcuts",
            "settings-shortcut-platform-windows",
        ),
        ("preferences-nav-about", "settings-about-github"),
    ] {
        scroll_until_visible(visual, navigation, "preferences-navigation-viewport", -8.);
        click(visual, navigation);
        assert_rendered(visual, control);
    }
}

/// Users create and modify the same Profile through actual controls, then switch to the default setting. The service must read the complete new value accordingly.
///
/// @author kongweiguang
#[gpui_kit::test]
fn profile_page_creates_edits_and_selects_the_shared_default(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    click(visual, "preferences-nav-profiles");
    click(visual, "profile-create");
    click(visual, "profile-name-field");
    visual.simulate_input("Test PowerShell");
    click(visual, "profile-shell-field");
    visual.simulate_input("pwsh.exe");
    scroll_until_visible(
        visual,
        "profile-save",
        "preferences-profile-form-scroll",
        -8.,
    );
    click(visual, "profile-save");
    pump_runtime(&runtime, visual);
    let id = {
        let state = repository.state.lock().expect("test repository");
        assert_eq!(state.profiles.len(), 1);
        assert_eq!(state.profiles[0].profile.shell, "pwsh.exe");
        state.profiles[0].profile.id.clone()
    };
    scroll_until_visible(
        visual,
        "profile-set-default",
        "preferences-profile-form-scroll",
        -8.,
    );
    click(visual, "profile-set-default");
    pump_runtime(&runtime, visual);
    assert!(
        repository.state.lock().expect("test repository").profiles[0]
            .profile
            .is_default
    );

    scroll_until_visible(
        visual,
        "profile-name-field",
        "preferences-profile-form-scroll",
        8.,
    );
    click(visual, "profile-name-field");
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input("Updated PowerShell");
    scroll_until_visible(
        visual,
        "profile-save",
        "preferences-profile-form-scroll",
        -8.,
    );
    click(visual, "profile-save");
    pump_runtime(&runtime, visual);
    let profiles = ProfileService::new(Arc::new(repository.clone()), Arc::new(TestDefaultShell));
    let current = runtime
        .block_on(profiles.get_profile(&id))
        .expect("read Profile")
        .expect("saved Profile");
    assert_eq!(current.profile.name, "Updated PowerShell");
    assert!(current.profile.is_default);
    let target = runtime
        .block_on(profiles.default_local_session_target())
        .expect("resolve default");
    assert_eq!(target.program, OsString::from("pwsh.exe"));
    assert_eq!(
        visual.update(|_, cx| panel.read(cx).selected_profile_id.clone()),
        Some(id)
    );
}

/// The next frame focus callback for the popover is used to ensure that the assertion overrides the production focus assignment, rather than being directly assigned during testing.
///
/// @author kongweiguang
fn deliver_profile_confirmation_frame(visual: &mut VisualTestContext) {
    visual.run_until_parked();
    visual.update(|window, cx| {
        assert!(window.simulate_next_frame(cx) > 0);
        window.draw(cx).clear(cx);
    });
    visual.run_until_parked();
}

/// The two real buttons form a closed keyboard interface, ensuring that the focus cannot pass through the confirmation layer and thus reach the actual settings.
///
/// @author kongweiguang
fn assert_profile_confirmation_tab_cycle(
    visual: &mut VisualTestContext,
    cancel: &gpui_kit::FocusHandle,
    confirm: &gpui_kit::FocusHandle,
) {
    assert!(visual.update(|window, _| cancel.is_focused(window)));
    for (key, expected) in [
        ("tab", confirm),
        ("tab", cancel),
        ("shift-tab", confirm),
        ("shift-tab", cancel),
    ] {
        visual.simulate_keystrokes(key);
        draw(visual);
        assert!(
            visual.update(|window, _| expected.is_focused(window)),
            "{key}"
        );
    }
}

/// The switch confirmation is initiated by clicking the “OK” button. The “Escape” key restores the focus to its previous state, while retaining the entered “Profile” value.
///
/// @author kongweiguang
#[gpui_kit::test]
fn profile_switch_confirmation_traps_focus_and_preserves_draft(app: &mut TestAppContext) {
    let (_runtime, panel, _repository, visual) = fixture(app);
    click(visual, "preferences-nav-profiles");
    click(visual, "profile-create");
    click(visual, "profile-name-field");
    visual.simulate_input("Unfinished profile");
    draw(visual);
    click(visual, "profile-create");
    assert!(visual.update(|_, cx| panel.read(cx).profile_switch_confirmation));
    let previous = visual.update(|window, cx| window.focused(cx));
    deliver_profile_confirmation_frame(visual);
    let (cancel, confirm) = visual.update(|_, cx| {
        let focus = &panel.read(cx).profile_switch_confirmation_focus;
        (focus.keep_editing.clone(), focus.discard.clone())
    });
    assert_profile_confirmation_tab_cycle(visual, &cancel, &confirm);
    visual.simulate_keystrokes("escape");
    draw(visual);
    assert!(!visual.update(|_, cx| panel.read(cx).profile_switch_confirmation));
    assert_eq!(visual.update(|window, cx| window.focused(cx)), previous);
    assert_eq!(
        visual.update(|_, cx| panel
            .read(cx)
            .profile_draft
            .as_ref()
            .unwrap()
            .value()
            .name
            .clone()),
        "Unfinished profile"
    );
}

/// When removing a listening recipient, the current draft version should be retained. It is not allowed to discard the input data and then remain on the original page silently.
///
/// @author kongweiguang
#[gpui_kit::test]
fn profile_switch_preserves_draft_when_target_disappears(app: &mut TestAppContext) {
    let (runtime, panel, _repository, visual) = fixture(app);
    click(visual, "preferences-nav-profiles");
    click(visual, "profile-create");
    click(visual, "profile-name-field");
    visual.simulate_input("Target profile");
    click(visual, "profile-shell-field");
    visual.simulate_input("pwsh.exe");
    scroll_until_visible(
        visual,
        "profile-save",
        "preferences-profile-form-scroll",
        -8.,
    );
    click(visual, "profile-save");
    pump_runtime(&runtime, visual);
    let target_id = visual.update(|_, cx| panel.read(cx).selected_profile_id.clone().unwrap());

    click(visual, "profile-create");
    click(visual, "profile-name-field");
    visual.simulate_input("Preserved draft");
    click(visual, &format!("profile-select-{target_id}"));
    deliver_profile_confirmation_frame(visual);
    visual.update(|_, cx| {
        panel.update(cx, |panel, cx| {
            panel.profile_rows.retain(|row| row.profile.id != target_id);
            cx.notify();
        })
    });
    click(visual, "profile-switch-discard");
    assert!(!visual.update(|_, cx| panel.read(cx).profile_switch_confirmation));
    assert_eq!(
        visual.update(|_, cx| panel
            .read(cx)
            .profile_draft
            .as_ref()
            .unwrap()
            .value()
            .name
            .clone()),
        "Preserved draft"
    );
    assert!(visual.update(|_, cx| panel.read(cx).profile_draft.as_ref().unwrap().is_dirty()));
}

/// After the cancelation of the exit confirmation, it will return to the original draft state. When exiting confirmed, any invalid profile switching intentions will be cleared.
///
/// @author kongweiguang
#[gpui_kit::test]
fn quitting_over_profile_confirmation_restores_the_original_confirmation(app: &mut TestAppContext) {
    let (_runtime, panel, _repository, visual) = fixture(app);
    click(visual, "preferences-nav-profiles");
    click(visual, "profile-create");
    click(visual, "profile-name-field");
    visual.simulate_input("Unfinished profile");
    draw(visual);
    click(visual, "profile-create");
    deliver_profile_confirmation_frame(visual);

    visual.update(|_, cx| panel.update(cx, |panel, cx| panel.request_close(cx)));
    assert!(!visual.update(|_, cx| panel.read(cx).close_confirmation));
    assert!(!visual.update(|_, cx| panel.update(cx, |panel, cx| panel.request_quit(cx))));
    deliver_profile_confirmation_frame(visual);
    assert_not_rendered(visual, "profile-switch-cancel");
    let (cancel, confirm) = visual.update(|_, cx| {
        let focus = &panel.read(cx).quit_confirmation_focus;
        (focus.keep_editing.clone(), focus.discard.clone())
    });
    assert_profile_confirmation_tab_cycle(visual, &cancel, &confirm);

    visual.simulate_keystrokes("escape");
    draw(visual);
    assert!(!visual.update(|_, cx| panel.read(cx).quit_confirmation));
    assert!(visual.update(|_, cx| panel.read(cx).profile_switch_confirmation));
    assert_rendered(visual, "profile-switch-cancel");
    let original_cancel = visual.update(|_, cx| {
        panel
            .read(cx)
            .profile_switch_confirmation_focus
            .keep_editing
            .clone()
    });
    assert!(visual.update(|window, _| original_cancel.is_focused(window)));
    assert_eq!(
        visual.update(|_, cx| panel
            .read(cx)
            .profile_draft
            .as_ref()
            .unwrap()
            .value()
            .name
            .clone()),
        "Unfinished profile"
    );

    assert!(!visual.update(|_, cx| panel.update(cx, |panel, cx| panel.request_quit(cx))));
    deliver_profile_confirmation_frame(visual);
    click(visual, "preferences-quit-confirm");
    assert!(!visual.update(|_, cx| panel.read(cx).profile_switch_confirmation));
    assert!(visual.update(|_, cx| panel.read(cx).pending_profile_selection.is_none()));
    assert_not_rendered(visual, "profile-switch-cancel");
}

/// Rereading confirms that the draft will not be discarded after it is closed, and can be opened and canceled again from the original trigger.
///
/// @author kongweiguang
#[gpui_kit::test]
fn profile_reload_confirmation_preserves_draft_and_can_reopen(app: &mut TestAppContext) {
    let (_runtime, panel, _repository, visual) = fixture(app);
    click(visual, "preferences-nav-profiles");
    click(visual, "profile-create");
    click(visual, "profile-name-field");
    visual.simulate_input("Reload draft");
    draw(visual);
    for _ in 0..2 {
        click(visual, "profile-reload");
        assert!(visual.update(|_, cx| panel.read(cx).profile_reload_confirmation));
        deliver_profile_confirmation_frame(visual);
        let (cancel, confirm) = visual.update(|_, cx| {
            let focus = &panel.read(cx).profile_reload_confirmation_focus;
            (focus.keep_editing.clone(), focus.discard.clone())
        });
        assert_profile_confirmation_tab_cycle(visual, &cancel, &confirm);
        visual.simulate_keystrokes("escape");
        draw(visual);
        assert!(!visual.update(|_, cx| panel.read(cx).profile_reload_confirmation));
        assert_eq!(
            visual.update(|_, cx| panel
                .read(cx)
                .profile_draft
                .as_ref()
                .unwrap()
                .value()
                .name
                .clone()),
            "Reload draft"
        );
    }
}

/// When canceling, first set the focus to cancel. Do not submit changes when the target changes. Only after reconfirming will the original profile be deleted.
///
/// @author kongweiguang
#[gpui_kit::test]
fn profile_delete_confirmation_traps_focus_and_requires_explicit_confirmation(
    app: &mut TestAppContext,
) {
    let (runtime, panel, repository, visual) = fixture(app);
    click(visual, "preferences-nav-profiles");
    click(visual, "profile-create");
    click(visual, "profile-name-field");
    visual.simulate_input("Profile to delete");
    click(visual, "profile-shell-field");
    visual.simulate_input("pwsh.exe");
    scroll_until_visible(
        visual,
        "profile-save",
        "preferences-profile-form-scroll",
        -8.,
    );
    click(visual, "profile-save");
    pump_runtime(&runtime, visual);
    assert_eq!(repository.state.lock().unwrap().profiles.len(), 1);

    click(visual, "profile-delete");
    deliver_profile_confirmation_frame(visual);
    let (cancel, confirm) = visual.update(|_, cx| {
        let focus = &panel.read(cx).profile_delete_confirmation_focus;
        (focus.keep_editing.clone(), focus.discard.clone())
    });
    assert_profile_confirmation_tab_cycle(visual, &cancel, &confirm);
    visual.simulate_keystrokes("escape");
    draw(visual);
    assert_eq!(repository.state.lock().unwrap().profiles.len(), 1);

    let original_id = visual.update(|_, cx| panel.read(cx).selected_profile_id.clone());
    click(visual, "profile-delete");
    deliver_profile_confirmation_frame(visual);
    visual.update(|_, cx| {
        panel.update(cx, |panel, cx| {
            panel.selected_profile_id = Some("changed-profile".to_owned());
            cx.notify();
        });
    });
    click(visual, "profile-delete-confirm");
    assert!(!visual.update(|_, cx| panel.read(cx).profile_operation_running));
    assert_eq!(repository.state.lock().unwrap().profiles.len(), 1);
    assert_eq!(
        visual.update(|_, cx| panel.read(cx).status.clone()),
        Some(
            crate::locale::text(
                "Profile 已变化，请核对后重新删除。",
                "The profile changed. Review it before deleting again.",
            )
            .to_string()
        )
    );
    visual.update(|_, cx| {
        panel.update(cx, |panel, cx| {
            panel.selected_profile_id = original_id;
            cx.notify();
        });
    });

    click(visual, "profile-delete");
    deliver_profile_confirmation_frame(visual);
    click(visual, "profile-delete-confirm");
    pump_runtime(&runtime, visual);
    assert!(repository.state.lock().unwrap().profiles.is_empty());
    assert!(!visual.update(|_, cx| panel.read(cx).profile_delete_confirmation));
}

/// The unknown save receipts need to be read back by the user themselves. Once matches are confirmed, no further writes will be performed.
///
/// @author kongweiguang
#[gpui_kit::test]
fn profile_unknown_save_requires_matching_readback(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    click(visual, "preferences-nav-profiles");
    click(visual, "profile-create");
    click(visual, "profile-name-field");
    visual.simulate_input("Unknown result");
    click(visual, "profile-shell-field");
    visual.simulate_input("cmd.exe");
    repository
        .state
        .lock()
        .expect("test repository")
        .unknown_after_profile_save = true;
    scroll_until_visible(
        visual,
        "profile-save",
        "preferences-profile-form-scroll",
        -8.,
    );
    click(visual, "profile-save");
    pump_runtime(&runtime, visual);
    assert_eq!(
        visual.update(|_, cx| panel
            .read(cx)
            .profile_draft
            .as_ref()
            .map(|draft| draft.status())),
        Some(super::DraftStatus::OutcomeUnknown)
    );
    click(visual, "profile-reload");
    pump_runtime(&runtime, visual);
    assert_eq!(
        visual.update(|_, cx| panel
            .read(cx)
            .profile_draft
            .as_ref()
            .map(|draft| draft.status())),
        Some(super::DraftStatus::Ready)
    );
    assert_eq!(
        repository
            .state
            .lock()
            .expect("test repository")
            .profile_saves,
        1
    );
}

/// The search input remains unchanged. After selecting the SFTP results, navigate to the desired page, reset the filtering conditions, and clear them.
/// @author kongweiguang
#[gpui_kit::test]
fn search_changes_page_only_after_a_real_result_click(app: &mut TestAppContext) {
    let (_runtime, panel, _repository, visual) = fixture(app);
    assert_rendered(visual, "settings-interface-language-select");

    click(visual, "preferences-search");
    visual.simulate_input("SFTP");
    draw(visual);
    assert_rendered(visual, "settings-interface-language-select");
    assert_rendered(visual, "preferences-search-clear");

    click(visual, "preferences-search-clear");
    assert!(visual.update(|_, cx| { panel.read(cx).navigation_search_query.is_empty() }));
    click(visual, "preferences-search");
    visual.simulate_input("SFTP");
    draw(visual);
    assert_rendered(visual, "preferences-nav-settings-sftp-panel");

    click(visual, "preferences-nav-settings-sftp-panel");
    assert_rendered(visual, "preferences-sftp-advanced");
    assert_rendered(visual, "preferences-nav-appearance");
    assert!(visual.update(|_, cx| { panel.read(cx).navigation_search_query.is_empty() }));
}

/// It’s possible to choose a unified terminal theme for windows of different sizes. The old renderer controls are no longer displayed on production pages.
/// @author kongweiguang
#[gpui_kit::test]
fn terminal_theme_selector_works_without_renderer_disclosure(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);

    for window_size in [size(px(1440.), px(900.)), size(px(800.), px(600.))] {
        visual.simulate_resize(window_size);
        draw(visual);
        click(visual, "preferences-nav-appearance");
        click(visual, "preferences-nav-terminal");
        visual.update(|_, cx| panel.read(cx).content_scroll.scroll_to_top_of_item(0));
        draw(visual);

        assert_not_rendered(visual, "terminal-renderer-disclosure");
        scroll_target_fully_into_content_clip(visual, &panel, "terminal-scheme-github");
        click(visual, "terminal-scheme-github");
        pump_runtime(&runtime, visual);
        assert_eq!(
            repository.snapshot().0.terminal.color_scheme,
            kerminal_application::preferences::TerminalColorScheme::Github
        );
    }
}

/// Instead of simply comparing the final boolean values, also consider the events during the preview phase. This helps prevent situations where a switch triggers once per row, but the same value is written to both entries.
struct TerminalPreviewObserver {
    _subscription: gpui_kit::Subscription,
}

/// Debounce: Direct pointer clicks, row clicks, and keyboard activations can only generate one preview each time. The same settings are written to the storage after debouncing.
///
/// @author kongweiguang
#[gpui_kit::test]
fn terminal_selection_copy_switch_row_and_keyboard_activate_once(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    visual.simulate_resize(size(px(1440.), px(900.)));
    draw(visual);
    click(visual, "preferences-nav-terminal");
    scroll_target_fully_into_content_clip(visual, &panel, "terminal-selection-copy");

    let previews = std::rc::Rc::new(std::cell::Cell::new(0));
    let _observer = visual.update(|_, cx| {
        let previews = previews.clone();
        cx.new(|cx| {
            let subscription = cx.subscribe(
                &panel,
                move |_: &mut TerminalPreviewObserver, _, event: &super::PreferencesEvent, _| {
                    if matches!(event, super::PreferencesEvent::SettingsPreview(_)) {
                        previews.set(previews.get() + 1);
                    }
                },
            );
            TerminalPreviewObserver {
                _subscription: subscription,
            }
        })
    });

    let original = repository.snapshot().0.terminal.selection_copy;
    click(visual, "terminal-selection-copy");
    assert_eq!(previews.get(), 1, "switch click emits exactly one preview");
    assert_eq!(
        visual.update(|_, cx| panel
            .read(cx)
            .settings_snapshot()
            .unwrap()
            .terminal
            .selection_copy),
        !original
    );
    assert_eq!(
        observed_element(visual, "terminal-selection-copy").focused(),
        Some(true)
    );
    pump_runtime(&runtime, visual);
    assert_eq!(repository.snapshot().0.terminal.selection_copy, !original);

    // The switch is triggered when the Space key is released. It tests the entire key sequence and retains the actual focus path.
    let keystroke = gpui_kit::Keystroke::parse("space").unwrap();
    visual.simulate_event(gpui_kit::KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    visual.simulate_event(gpui_kit::KeyUpEvent { keystroke });
    draw(visual);
    assert_eq!(previews.get(), 2, "keyboard emits exactly one preview");
    assert_eq!(
        visual.update(|_, cx| panel
            .read(cx)
            .settings_snapshot()
            .unwrap()
            .terminal
            .selection_copy),
        original
    );
    pump_runtime(&runtime, visual);
    assert_eq!(repository.snapshot().0.terminal.selection_copy, original);

    let row = visual.update(|window, _| {
        window
            .debug_selector_bounds("terminal-selection-copy-row")
            .expect("selection copy row exposes its actual bounds")
    });
    let switch = target_geometry(visual, "terminal-selection-copy").0;
    let position = point(row.left() + px(8.), row.center().y);
    assert!(row.contains(&position) && !switch.contains(&position));
    visual.simulate_mouse_move(position, None, Default::default());
    draw(visual);
    visual.simulate_mouse_down(position, MouseButton::Left, Default::default());
    draw(visual);
    visual.simulate_mouse_up(position, MouseButton::Left, Default::default());
    draw(visual);
    assert_eq!(previews.get(), 3, "row click emits exactly one preview");
    assert_eq!(
        visual.update(|_, cx| panel
            .read(cx)
            .settings_snapshot()
            .unwrap()
            .terminal
            .selection_copy),
        !original
    );
    pump_runtime(&runtime, visual);
    assert_eq!(repository.snapshot().0.terminal.selection_copy, !original);
}

/// The cursor’s position and its flashing behavior must be within the same draft. This ensures that any consecutive changes do not overwrite each other due to premature saving of changes.
///
/// @author kongweiguang
#[gpui_kit::test]
fn terminal_cursor_choices_and_blink_share_persisted_draft(app: &mut TestAppContext) {
    use kerminal_application::preferences::TerminalCursorStyle;

    let (runtime, panel, repository, visual) = fixture(app);
    visual.simulate_resize(size(px(1440.), px(900.)));
    draw(visual);
    click(visual, "preferences-nav-terminal");
    let original_blink = repository.snapshot().0.terminal.cursor_blink;
    scroll_target_fully_into_content_clip(visual, &panel, "terminal-cursor-blink");
    click(visual, "terminal-cursor-blink");

    for (selector, style) in [
        ("terminal-cursor-block", TerminalCursorStyle::Block),
        ("terminal-cursor-bar", TerminalCursorStyle::Bar),
        ("terminal-cursor-underline", TerminalCursorStyle::Underline),
    ] {
        visual.update(|_, cx| panel.read(cx).content_scroll.scroll_to_top_of_item(0));
        draw(visual);
        scroll_target_fully_into_content_clip(visual, &panel, selector);
        click(visual, selector);
        let draft = visual.update(|_, cx| panel.read(cx).settings_snapshot().unwrap().terminal);
        assert_eq!(draft.cursor_style, style);
        assert_eq!(draft.cursor_blink, !original_blink);
        pump_runtime(&runtime, visual);
        let saved = repository.snapshot().0.terminal;
        assert_eq!(saved.cursor_style, style);
        assert_eq!(saved.cursor_blink, !original_blink);
    }
}

/// Both modes rely on the real-time configuration controls to store data in the shared repository, thereby ensuring that changes to the switch only affect the interface display, rather than the actual data state.
///
/// @author kongweiguang
#[gpui_kit::test]
fn sidebar_assistant_command_switch_persists_both_modes(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    visual.simulate_resize(size(px(1440.), px(900.)));
    draw(visual);
    click(visual, "preferences-nav-terminal");
    let switch = "terminal-agent-commands-in-terminal";
    assert!(repository.snapshot().0.terminal.agent_commands_in_terminal);

    for expected in [false, true] {
        scroll_target_fully_into_content_clip(visual, &panel, switch);
        click(visual, switch);
        pump_runtime(&runtime, visual);
        assert_eq!(
            repository.snapshot().0.terminal.agent_commands_in_terminal,
            expected
        );
    }
}

/// During read-only recovery mode, operations on terminal controls are prohibited, and any existing drafts remain intact. Only after the recovery process is completed and all edits have been performed can the changes be submitted again.
///
/// @author kongweiguang
#[gpui_kit::test]
fn terminal_switch_preserves_draft_during_read_only_recovery(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    visual.simulate_resize(size(px(1440.), px(900.)));
    draw(visual);
    click(visual, "preferences-nav-terminal");
    scroll_target_fully_into_content_clip(visual, &panel, "terminal-selection-copy");
    let original = repository.snapshot().0.terminal.selection_copy;
    click(visual, "terminal-selection-copy");

    visual.update(|_, cx| {
        panel.update(cx, |panel, cx| {
            panel.recovery.mode = ConfigurationMode::ReadOnlyRecovery;
            cx.notify();
        });
    });
    visual.update(|_, cx| panel.read(cx).content_scroll.scroll_to_top_of_item(0));
    draw(visual);
    scroll_target_fully_into_content_clip(visual, &panel, "terminal-selection-copy");
    click(visual, "terminal-selection-copy");
    assert_eq!(
        visual.update(|_, cx| panel
            .read(cx)
            .settings_snapshot()
            .unwrap()
            .terminal
            .selection_copy),
        !original
    );
    pump_runtime(&runtime, visual);
    assert_eq!(repository.snapshot().0.terminal.selection_copy, original);

    visual.update(|_, cx| {
        panel.update(cx, |panel, cx| {
            panel.recovery.mode = ConfigurationMode::ReadWrite;
            cx.notify();
        });
    });
    visual.update(|_, cx| panel.read(cx).content_scroll.scroll_to_top_of_item(0));
    draw(visual);
    scroll_target_fully_into_content_clip(visual, &panel, "terminal-selection-copy");
    click(visual, "terminal-selection-copy");
    click(visual, "terminal-selection-copy");
    pump_runtime(&runtime, visual);
    assert_eq!(repository.snapshot().0.terminal.selection_copy, !original);
}

/// The numerical control panel includes both add and subtract buttons, as well as an input field. By searching based on the parent ID, it’s possible to ensure that users avoid clicking on the step-up button.
///
/// @author kongweiguang
fn click_terminal_number_input(
    visual: &mut VisualTestContext,
    panel: &Entity<PreferencesPanel>,
    selector: &str,
) -> Bounds<Pixels> {
    visual.update(|_, cx| panel.read(cx).content_scroll.scroll_to_top_of_item(0));
    draw(visual);
    scroll_target_fully_into_content_clip(visual, panel, selector);
    let selector_id = ElementId::from(selector.to_owned());
    let bounds = visual.update(|window, _| {
        let inputs = gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter(|snapshot| {
                snapshot.path().contains(&selector_id)
                    && matches!(
                        snapshot.path().last(),
                        Some(ElementId::Name(name) | ElementId::NamedInteger(name, _))
                            if name.as_ref() == "input"
                    )
            })
            .collect::<Vec<_>>();
        assert_eq!(inputs.len(), 1, "{selector} must own one text input");
        assert!(inputs[0].visible());
        inputs[0].bounds()
    });
    let position = bounds.center();
    visual.simulate_mouse_move(position, None, Default::default());
    draw(visual);
    visual.simulate_mouse_down(position, MouseButton::Left, Default::default());
    draw(visual);
    visual.simulate_mouse_up(position, MouseButton::Left, Default::default());
    draw(visual);
    bounds
}

/// Both format errors and invalid values must be indicated next to the fields, so that submission can be prevented. Other settings that are corrected should also be saved together with the changes made.
///
/// @author kongweiguang
#[gpui_kit::test]
fn terminal_invalid_numbers_remain_visible_and_recover(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    visual.simulate_resize(size(px(1440.), px(900.)));
    draw(visual);
    click(visual, "preferences-nav-terminal");
    let (original, initial_saves) = repository.snapshot();
    scroll_target_fully_into_content_clip(visual, &panel, "terminal-selection-copy");
    click(visual, "terminal-selection-copy");

    let font_bounds = click_terminal_number_input(visual, &panel, "terminal-font-size");
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input("abc");
    draw(visual);
    assert!(visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_input_errors
            .contains_key("font_size")
    }));
    let error_bounds = visual.update(|window, _| {
        window
            .debug_selector_bounds("terminal-font_size-error")
            .expect("font-size error is rendered beside its input")
    });
    assert!(error_bounds.top() >= font_bounds.bottom());
    assert!(visual.update(|window, _| {
        window
            .debug_selector_bounds("terminal-save-status")
            .is_some()
    }));
    pump_runtime(&runtime, visual);
    let (saved, saves) = repository.snapshot();
    assert_eq!(saves, initial_saves);
    assert_eq!(
        saved.terminal.selection_copy,
        original.terminal.selection_copy
    );
    assert_eq!(saved.terminal.font_size, original.terminal.font_size);
    assert_eq!(
        visual.update(|_, cx| panel
            .read(cx)
            .settings_snapshot()
            .unwrap()
            .terminal
            .selection_copy),
        !original.terminal.selection_copy
    );

    visual.simulate_input("18");
    draw(visual);
    assert!(!visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_input_errors
            .contains_key("font_size")
    }));
    assert!(visual.update(|window, _| {
        window
            .debug_selector_bounds("terminal-font_size-error")
            .is_none()
    }));
    pump_runtime(&runtime, visual);
    let (saved, saves) = repository.snapshot();
    assert_eq!(saves, initial_saves + 1);
    assert_eq!(saved.terminal.font_size, 18);
    assert_eq!(
        saved.terminal.selection_copy,
        !original.terminal.selection_copy
    );

    let line_bounds = click_terminal_number_input(visual, &panel, "terminal-line-height");
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input("2.0");
    draw(visual);
    assert!(visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_issues
            .iter()
            .any(|issue| issue.kind == super::SettingsIssueKind::InvalidLineHeight)
    }));
    let error_bounds = visual.update(|window, _| {
        window
            .debug_selector_bounds("terminal-line_height-error")
            .expect("line-height error is rendered beside its input")
    });
    assert!(error_bounds.top() >= line_bounds.bottom());
    pump_runtime(&runtime, visual);
    let (still_saved, still_saves) = repository.snapshot();
    assert_eq!(still_saves, saves);
    assert_eq!(still_saved.terminal.line_height, saved.terminal.line_height);

    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input("1.5");
    draw(visual);
    assert!(visual.update(|window, _| {
        window
            .debug_selector_bounds("terminal-line_height-error")
            .is_none()
    }));
    pump_runtime(&runtime, visual);
    let (saved, final_saves) = repository.snapshot();
    assert_eq!(final_saves, saves + 1);
    assert_eq!(saved.terminal.line_height, 1.5);
}

/// If the simulation of the real warehouse environment fails, try again from the fixed state menu. It is necessary to keep the original draft file, and only submit it once more.
///
/// @author kongweiguang
#[gpui_kit::test]
fn terminal_failed_save_retains_draft_and_retry_persists(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    visual.simulate_resize(size(px(1440.), px(900.)));
    draw(visual);
    click(visual, "preferences-nav-terminal");
    scroll_target_fully_into_content_clip(visual, &panel, "terminal-selection-copy");
    let (original, initial_saves) = repository.snapshot();
    let initial_attempts = repository.save_attempt_count();
    repository.fail_next_settings_save();
    click(visual, "terminal-selection-copy");
    pump_runtime(&runtime, visual);

    assert_eq!(repository.save_attempt_count(), initial_attempts + 1);
    assert_eq!(repository.snapshot().1, initial_saves);
    assert_eq!(
        repository.snapshot().0.terminal.selection_copy,
        original.terminal.selection_copy
    );
    assert!(visual.update(|_, cx| {
        let panel = panel.read(cx);
        let draft = panel.settings.as_ref().expect("settings loaded");
        draft.status() == super::DraftStatus::Failed
            && draft.is_dirty()
            && draft.value().terminal.selection_copy != original.terminal.selection_copy
    }));
    assert_rendered(visual, "terminal-retry-save");

    click(visual, "terminal-retry-save");
    pump_runtime(&runtime, visual);
    assert_eq!(repository.save_attempt_count(), initial_attempts + 2);
    let (saved, final_saves) = repository.snapshot();
    assert_eq!(final_saves, initial_saves + 1);
    assert_eq!(
        saved.terminal.selection_copy,
        !original.terminal.selection_copy
    );
    assert!(visual.update(|_, cx| {
        let panel = panel.read(cx);
        let draft = panel.settings.as_ref().expect("settings loaded");
        draft.status() == super::DraftStatus::Ready && !draft.is_dirty()
    }));
    assert_not_rendered(visual, "terminal-retry-save");
}

/// The density items in the production view are arranged in three columns on the wide screen, and automatically stack vertically on the narrow screen, while maintaining a stable order throughout.
///
/// @author kongweiguang
#[gpui_kit::test]
fn appearance_density_options_stack_full_width_in_main_order(app: &mut TestAppContext) {
    let (_runtime, _panel, _repository, visual) = fixture(app);
    // In the default wide-screen viewport, there are three columns that are aligned horizontally and have equal widths. The order of these columns is: compact, comfortable, and loose.
    let wide_bounds = ["density-compact", "density-comfortable", "density-spacious"]
        .map(|selector| observed_element(visual, selector).bounds());
    assert!((wide_bounds[0].origin.y - wide_bounds[1].origin.y).abs() <= px(1.0));
    assert!((wide_bounds[1].origin.y - wide_bounds[2].origin.y).abs() <= px(1.0));
    assert!((wide_bounds[0].size.width - wide_bounds[1].size.width).abs() <= px(1.5));
    assert!((wide_bounds[1].size.width - wide_bounds[2].size.width).abs() <= px(1.5));
    assert!(wide_bounds[0].right() <= wide_bounds[1].left());
    assert!(wide_bounds[1].right() <= wide_bounds[2].left());

    // In narrow window viewsports, elements are automatically arranged in a single column that fills the entire width of the window. There is no cutting or overlapping of elements during this process.
    visual.simulate_resize(size(px(640.), px(600.)));
    draw(visual);
    let narrow_bounds = ["density-compact", "density-comfortable", "density-spacious"]
        .map(|selector| observed_element(visual, selector).bounds());
    assert!((narrow_bounds[0].origin.x - narrow_bounds[1].origin.x).abs() <= px(1.0));
    assert!((narrow_bounds[1].origin.x - narrow_bounds[2].origin.x).abs() <= px(1.0));
    assert!((narrow_bounds[0].size.width - narrow_bounds[1].size.width).abs() <= px(1.5));
    assert!((narrow_bounds[1].size.width - narrow_bounds[2].size.width).abs() <= px(1.5));
    assert!(narrow_bounds[0].bottom() <= narrow_bounds[1].top());
    assert!(narrow_bounds[1].bottom() <= narrow_bounds[2].top());
}

/// The appearance theme button first updates the production panel, and then the data is saved by the application CAS. The read-back from the warehouse must return the same value.
/// @author kongweiguang
#[gpui_kit::test]
fn appearance_theme_click_is_applied_and_persisted(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    click(visual, "theme-light");

    let in_memory = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_snapshot()
            .expect("settings loaded")
            .theme_mode
    });
    assert_eq!(in_memory, super::ThemeMode::Light);

    pump_runtime(&runtime, visual);
    let (persisted, saves) = repository.snapshot();
    assert!(saves >= 1, "the production save use case must be called");
    assert_eq!(persisted.theme_mode, super::ThemeMode::Light);
}

/// Continuously select the color palette to retain the last draft, and save it via the actual save port. Do not alter the existing terminal configuration.
///
/// @author kongweiguang
#[gpui_kit::test]
fn app_color_scheme_selection_autosaves_without_changing_terminal(app: &mut TestAppContext) {
    use kerminal_application::preferences::AppColorScheme;

    let (runtime, panel, repository, visual) = fixture(app);
    let terminal_before = repository.snapshot().0.terminal;
    for selector in ["app-color-fleet", "app-color-claude", "app-color-vscode"] {
        scroll_target_fully_into_content_clip(visual, &panel, selector);
        click(visual, selector);
    }

    assert_eq!(
        visual.update(|_, cx| panel.read(cx).settings_snapshot().unwrap().app_color_scheme),
        AppColorScheme::VsCode
    );
    pump_runtime(&runtime, visual);
    let (saved, saves) = repository.snapshot();
    assert!(saves >= 1);
    assert_eq!(saved.app_color_scheme, AppColorScheme::VsCode);
    assert_eq!(saved.terminal, terminal_before);
}

/// When pressing the direction keys within a production radio group, it will be verified that the focus moves to the next item in the list, and this process repeats until the first item is reached again.
///
/// @author kongweiguang
#[gpui_kit::test]
fn app_color_scheme_keyboard_navigation_changes_selection(app: &mut TestAppContext) {
    use kerminal_application::preferences::AppColorScheme;

    let (_runtime, panel, _repository, visual) = fixture(app);
    // The Space key for the Base option is submitted when the key is released. dispatch_keystroke only triggers the press action; it is necessary to ensure that the entire physical sequence of events is carried out properly.
    let press = |visual: &mut VisualTestContext, key: &'static str| {
        let keystroke = gpui_kit::Keystroke::parse(key).unwrap();
        visual.simulate_event(gpui_kit::KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        visual.simulate_event(gpui_kit::KeyUpEvent { keystroke });
        draw(visual);
    };
    let radio_focused = |visual: &mut VisualTestContext, name: &str| {
        draw(visual);
        visual.update(|window, _| {
            gpui_kit::base::test_support::snapshots(window)
                .iter()
                .any(|snapshot| {
                    snapshot.role() == Some(gpui_kit::Role::RadioButton)
                        && snapshot.label().is_some_and(|label| label.ends_with(name))
                        && snapshot.focused() == Some(true)
                })
        })
    };

    // The independent panel fixture does not have a window-level initial focus point. You need to click on the actual input element first, then use the Tab key to move the focus along its dispatch path.
    click(visual, "preferences-search");
    // gpui-base 1.2.0 The RadioGroup now uses ARIA technology, featuring a single tab-based navigation interface. The tab is directly located next to the currently selected item (Kerminal). Within the group, users can switch between options using arrow keys.
    let mut reached_kerminal = false;
    for _ in 0..128 {
        if radio_focused(visual, "Kerminal") {
            reached_kerminal = true;
            break;
        }
        press(visual, "tab");
    }
    assert!(
        reached_kerminal,
        "Tab must reach the checked Kerminal radio"
    );
    press(visual, "right");
    draw(visual);
    assert!(radio_focused(visual, "JetBrains"));
    assert_eq!(
        visual.update(|_, cx| panel.read(cx).settings_snapshot().unwrap().app_color_scheme),
        AppColorScheme::JetBrains
    );

    press(visual, "right");
    draw(visual);
    assert!(radio_focused(visual, "Fleet"));
    assert_eq!(
        visual.update(|_, cx| panel.read(cx).settings_snapshot().unwrap().app_color_scheme),
        AppColorScheme::Fleet
    );

    press(visual, "right");
    press(visual, "right");
    draw(visual);
    assert!(radio_focused(visual, "Claude"));
    assert_eq!(
        visual.update(|_, cx| panel.read(cx).settings_snapshot().unwrap().app_color_scheme),
        AppColorScheme::Claude
    );

    press(visual, "right");
    draw(visual);
    assert!(radio_focused(visual, "VS Code"));
    assert_eq!(
        visual.update(|_, cx| panel.read(cx).settings_snapshot().unwrap().app_color_scheme),
        AppColorScheme::VsCode
    );

    press(visual, "right");
    draw(visual);
    assert!(radio_focused(visual, "Kerminal"));
    assert_eq!(
        visual.update(|_, cx| panel.read(cx).settings_snapshot().unwrap().app_color_scheme),
        AppColorScheme::Kerminal
    );

    press(visual, "left");
    draw(visual);
    assert!(radio_focused(visual, "VS Code"));
    assert_eq!(
        visual.update(|_, cx| panel.read(cx).settings_snapshot().unwrap().app_color_scheme),
        AppColorScheme::VsCode
    );

    press(visual, "tab");
    draw(visual);
    assert!(!radio_focused(visual, "VS Code"));
    assert!(!radio_focused(visual, "Kerminal"));
    assert!(!radio_focused(visual, "JetBrains"));
}

/// The thumbnail image is divided into three columns and two rows, with the text in each column arranged evenly. The thumbnail should not extend beyond the sides of the content area, and the last column should align with the right border of all controls.
///
/// @author kongweiguang
#[gpui_kit::test]
fn app_color_scheme_choices_fit_the_settings_content_width(app: &mut TestAppContext) {
    let (_runtime, panel, _repository, visual) = fixture(app);
    for window_size in [size(px(720.), px(600.)), size(px(1440.), px(900.))] {
        visual.simulate_resize(window_size);
        draw(visual);
        let clip = visual.update(|_, cx| panel.read(cx).content_scroll.bounds());
        // For each row of the form, take the left edge of the first control (language selection box) as the left boundary, and the right edge of the last control (system-themed cards) as the right boundary.
        let leading = target_geometry(visual, "settings-interface-language-select").0;
        let trailing = target_geometry(visual, "theme-system").0;
        let row_left = leading.left().to_f64();
        let row_right = trailing.right().to_f64();
        let mut widest_right = f64::MIN;
        let mut leftmost = f64::MAX;
        let mut widths = Vec::new();
        let mut rows = Vec::new();
        for selector in [
            "app-color-kerminal",
            "app-color-jetbrains",
            "app-color-fleet",
            "app-color-xcode",
            "app-color-claude",
            "app-color-vscode",
        ] {
            let bounds = target_geometry(visual, selector).0;
            assert!(
                bounds.left().to_f64() + 0.75 >= clip.left().to_f64()
                    && bounds.right().to_f64() <= clip.right().to_f64() + 0.75,
                "{selector} exceeds the content width at {window_size:?}: {bounds:?}, {clip:?}"
            );
            widest_right = widest_right.max(bounds.right().to_f64());
            leftmost = leftmost.min(bounds.left().to_f64());
            widths.push(bounds.size.width.to_f64());
            let top = bounds.top().to_f64();
            if !rows.iter().any(|row: &f64| (row - top).abs() <= 0.75) {
                rows.push(top);
            }
        }
        // Divide the remaining width evenly among the three columns. The rightmost column must be
        // positioned right next to the right boundary of the container; otherwise, there will be
        // empty space on the right side of the card, causing it to be misaligned with the controls
        // above it.
        assert!(
            (leftmost - row_left).abs() <= 0.75 && (widest_right - row_right).abs() <= 0.75,
            "palette columns do not fill the row at {window_size:?}: left {leftmost} (expected {row_left}), right {widest_right} (expected {row_right})"
        );
        // The six color panels are arranged in three columns and two rows. This arrangement ensures that the last column doesn’t become too narrow, avoiding any awkward visual effects.
        let narrowest = widths.iter().copied().fold(f64::MAX, f64::min);
        let widest = widths.iter().copied().fold(f64::MIN, f64::max);
        assert!(
            rows.len() == 2 && widest - narrowest <= 0.75,
            "palette columns are uneven at {window_size:?}: widths {widths:?}, rows {rows:?}"
        );
    }
}

/// The “main” option retains the configuration settings after the background is turned off. The switch between different modes still takes effect immediately, and the actual settings are written back to the corresponding ports.
/// @author kongweiguang
#[gpui_kit::test]
fn background_controls_remain_available_and_toggle_persists(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    let initial_enabled = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_snapshot()
            .expect("settings loaded")
            .background_enabled
    });
    assert!(
        !initial_enabled,
        "fixture starts with the background disabled"
    );

    for selector in [
        "background-path-control",
        "preferences-choose-background",
        "background-opacity-control",
        "background-fit-controls",
        "fit-cover",
        "fit-contain",
        "fit-tile",
    ] {
        assert_rendered(visual, selector);
    }

    click(visual, "preferences-background-enabled");
    pump_runtime(&runtime, visual);
    assert!(repository.snapshot().0.background_enabled);

    click(visual, "preferences-background-enabled");
    pump_runtime(&runtime, visual);
    assert!(!repository.snapshot().0.background_enabled);
    for selector in [
        "background-path-control",
        "preferences-choose-background",
        "background-opacity-control",
        "background-fit-controls",
    ] {
        assert_rendered(visual, selector);
    }
}

/// The window background effect can be preset even when set to 100% opacity. Whether the background is blurred or completely transparent, the settings will be retained indefinitely.
/// @author kongweiguang
#[gpui_kit::test]
fn window_backdrop_choices_render_and_persist_without_blocking_opaque_preset(
    app: &mut TestAppContext,
) {
    let (runtime, panel, repository, visual) = fixture(app);
    let initial_backdrop = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_snapshot()
            .expect("settings loaded")
            .window_backdrop
    });
    assert_eq!(
        initial_backdrop,
        kerminal_application::preferences::WindowBackdrop::Blurred
    );

    for selector in [
        "window-backdrop-controls",
        "backdrop-blurred",
        "backdrop-transparent",
    ] {
        assert_rendered(visual, selector);
    }

    click(visual, "backdrop-transparent");
    pump_runtime(&runtime, visual);
    assert_eq!(
        repository.snapshot().0.window_backdrop,
        kerminal_application::preferences::WindowBackdrop::Transparent
    );

    click(visual, "backdrop-blurred");
    pump_runtime(&runtime, visual);
    assert_eq!(
        repository.snapshot().0.window_backdrop,
        kerminal_application::preferences::WindowBackdrop::Blurred
    );
}

/// The command prompt toggle switch, remote read-only policies, and Provider-related switches should all be synchronized to the same draft state and become persistent.
/// @author kongweiguang
#[gpui_kit::test]
fn command_suggestion_policy_and_provider_changes_persist(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    click(visual, "preferences-nav-suggestions");
    assert_rendered(visual, "suggestions-enabled");

    click(visual, "suggestions-enabled");
    click(visual, "suggestion-remote-probe");
    click(visual, "suggestion-provider-git");

    let edited = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_snapshot()
            .expect("settings loaded")
            .terminal
            .inline_suggestion
    });
    assert!(!edited.enabled);
    assert_eq!(
        edited.presentation,
        kerminal_application::preferences::TerminalCommandSuggestionPresentation::Off
    );
    assert!(!edited.remote_probe_enabled);
    assert_eq!(
        edited.remote_refresh,
        kerminal_application::preferences::TerminalCommandSuggestionRemoteRefresh::Off
    );
    assert!(!edited.providers.git);

    pump_runtime(&runtime, visual);
    let persisted = repository.snapshot().0.terminal.inline_suggestion;
    assert!(!persisted.enabled);
    assert_eq!(
        persisted.presentation,
        kerminal_application::preferences::TerminalCommandSuggestionPresentation::Off
    );
    assert!(!persisted.remote_probe_enabled);
    assert_eq!(
        persisted.remote_refresh,
        kerminal_application::preferences::TerminalCommandSuggestionRemoteRefresh::Off
    );
    assert!(!persisted.providers.git);
}

/// There are three command prompts. “Select” confirms the selected options based on actual keyboard events, and the values are saved back to the settings repository.
/// @author kongweiguang
#[gpui_kit::test]
fn command_suggestion_selects_update_and_persist_values(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    click(visual, "preferences-nav-suggestions");

    click(visual, "suggestion-presentation");
    visual.simulate_keystrokes("down enter");
    draw(visual);
    let presentation = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_snapshot()
            .expect("settings loaded")
            .terminal
            .inline_suggestion
    });
    assert_eq!(
        presentation.presentation,
        kerminal_application::preferences::TerminalCommandSuggestionPresentation::Inline
    );
    assert!(presentation.enabled);

    click(visual, "suggestion-accept-key");
    visual.simulate_keystrokes("down enter");
    draw(visual);
    let accept_key = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_snapshot()
            .expect("settings remain loaded")
            .terminal
            .inline_suggestion
            .accept_key
    });
    assert_eq!(
        accept_key,
        kerminal_application::preferences::TerminalInlineSuggestionAcceptKey::Disabled
    );

    click(visual, "suggestion-remote-refresh");
    visual.simulate_keystrokes("down enter");
    draw(visual);
    let remote_refresh = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_snapshot()
            .expect("settings remain loaded")
            .terminal
            .inline_suggestion
    });
    assert_eq!(
        remote_refresh.remote_refresh,
        kerminal_application::preferences::TerminalCommandSuggestionRemoteRefresh::Off
    );
    assert!(!remote_refresh.remote_probe_enabled);

    pump_runtime(&runtime, visual);
    let persisted = repository.snapshot().0.terminal.inline_suggestion;
    assert_eq!(
        persisted.presentation,
        kerminal_application::preferences::TerminalCommandSuggestionPresentation::Inline
    );
    assert!(persisted.enabled);
    assert_eq!(
        persisted.accept_key,
        kerminal_application::preferences::TerminalInlineSuggestionAcceptKey::Disabled
    );
    assert_eq!(
        persisted.remote_refresh,
        kerminal_application::preferences::TerminalCommandSuggestionRemoteRefresh::Off
    );
    assert!(!persisted.remote_probe_enabled);
}

/// The keyword rules should be edited in the page draft first; cancel should not save the unsaved rules into the settings snapshot.
/// @author kongweiguang
#[gpui_kit::test]
fn keyword_editor_cancel_discards_only_the_local_rule_draft(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    let initial_rules = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_snapshot()
            .expect("settings loaded")
            .terminal
            .keyword_highlights
            .rules
            .len()
    });
    let (_, initial_saves) = repository.snapshot();

    click(visual, "preferences-nav-keywords");
    click(visual, "keyword-new");
    assert_rendered(visual, "keyword-pattern-field");
    click(visual, "keyword-pattern-field");
    visual.simulate_input("settings-test-pattern");
    draw(visual);
    click(visual, "keyword-cancel");

    let rules_after_cancel = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_snapshot()
            .expect("settings remain loaded")
            .terminal
            .keyword_highlights
            .rules
            .len()
    });
    assert_eq!(rules_after_cancel, initial_rules);
    assert_eq!(repository.snapshot().1, initial_saves);

    click(visual, "keyword-new");
    click(visual, "keyword-pattern-field");
    visual.simulate_input("settings-test-pattern");
    draw(visual);
    click(visual, "keyword-save");
    pump_runtime(&runtime, visual);

    let (persisted, saves) = repository.snapshot();
    assert_eq!(saves, initial_saves + 1);
    assert_eq!(
        persisted.terminal.keyword_highlights.rules.len(),
        initial_rules + 1
    );
}

/// After the first rule is deleted, the actual input values entered by the editor must still correspond to all remaining rules when they are saved later.
/// @author kongweiguang
#[gpui_kit::test]
fn deleting_keyword_rule_syncs_remaining_inputs_before_the_next_save(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    click(visual, "preferences-nav-keywords");

    let first_pattern = "delete-regression-first";
    let first_note = "first rule note";
    let remaining_pattern = "delete-regression-remaining";
    let remaining_note = "remaining rule note";
    let edited_pattern = "delete-regression-edited";
    let edited_note = "edited remaining rule note";
    create_keyword_rule(&runtime, visual, first_pattern, first_note, None);
    create_keyword_rule(
        &runtime,
        visual,
        remaining_pattern,
        remaining_note,
        Some("keyword-save"),
    );

    let saved_rules = repository.snapshot().0.terminal.keyword_highlights.rules;
    assert_eq!(saved_rules.len(), 2);
    let first_id = saved_rules
        .iter()
        .find(|rule| rule.pattern == first_pattern)
        .expect("first rule was saved")
        .id
        .clone();
    let remaining_id = saved_rules
        .iter()
        .find(|rule| rule.pattern == remaining_pattern)
        .expect("remaining rule was saved")
        .id
        .clone();

    let first_row = format!("keyword-rule-{first_id}");
    scroll_until_visible(visual, &first_row, "keyword-save", 8.);
    click(visual, &first_row);
    scroll_until_visible(visual, "keyword-delete", &first_row, -8.);
    click(visual, "keyword-delete");

    let displayed_pattern = observed_element(visual, "keyword-pattern-field");
    let displayed_note = observed_element(visual, "keyword-note-field");
    assert_eq!(displayed_pattern.value(), Some(remaining_pattern));
    assert_eq!(displayed_note.value(), Some(remaining_note));

    pump_runtime(&runtime, visual);
    let after_delete = repository.snapshot().0.terminal.keyword_highlights.rules;
    assert_eq!(after_delete.len(), 1);
    assert_eq!(after_delete[0].id, remaining_id);

    replace_keyword_field(
        visual,
        "keyword-pattern-field",
        "keyword-delete",
        8.,
        edited_pattern,
    );
    replace_keyword_field(
        visual,
        "keyword-note-field",
        "keyword-pattern-field",
        -8.,
        edited_note,
    );
    scroll_until_visible(visual, "keyword-save", "keyword-note-field", -8.);
    click(visual, "keyword-save");
    pump_runtime(&runtime, visual);

    let final_rules = repository.snapshot().0.terminal.keyword_highlights.rules;
    assert_eq!(final_rules.len(), 1);
    assert_eq!(final_rules[0].id, remaining_id);
    assert_eq!(final_rules[0].pattern, edited_pattern);
    assert_eq!(final_rules[0].note, edited_note);
    assert!(!final_rules.iter().any(|rule| rule.id == first_id));
    let panel_rules = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_snapshot()
            .expect("settings remain loaded")
            .terminal
            .keyword_highlights
            .rules
            .clone()
    });
    assert_eq!(panel_rules, final_rules);
}

/// After verifying that the four theme color fields are isolated from each other through actual input, color picker status events, and button resets, they can be persisted and read back again.
///
/// @author kongweiguang
#[gpui_kit::test]
fn keyword_custom_colors_route_hex_picker_and_reset_to_distinct_targets(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    let initial_saves = repository.snapshot().1;
    click(visual, "preferences-nav-keywords");
    click(visual, "keyword-new");
    replace_keyword_field(
        visual,
        "keyword-pattern-field",
        "keyword-new",
        -8.,
        "color-routing-test",
    );
    replace_keyword_field(
        visual,
        "keyword-note-field",
        "keyword-pattern-field",
        -8.,
        "independent theme colors",
    );
    scroll_until_visible(visual, "keyword-mode-WholeWord", "keyword-note-field", -8.);
    click(visual, "keyword-mode-WholeWord");
    click(visual, "keyword-case-sensitive");
    scroll_until_visible(
        visual,
        "keyword-style-Custom",
        "keyword-case-sensitive",
        -8.,
    );
    click(visual, "keyword-style-Custom");

    replace_keyword_field(
        visual,
        "keyword-color-field-light-foreground",
        "keyword-style-Custom",
        -8.,
        "#112233",
    );
    replace_keyword_field(
        visual,
        "keyword-color-field-light-background",
        "keyword-color-field-light-foreground",
        -8.,
        "#445566",
    );
    replace_keyword_field(
        visual,
        "keyword-color-field-dark-foreground",
        "keyword-color-field-light-background",
        -8.,
        "#778899",
    );

    let dark_background_picker = visual.update(|_, cx| {
        panel
            .read(cx)
            .keyword_editor
            .colors
            .iter()
            .find(|field| field.target.id_part() == "dark-background")
            .expect("dark background ColorPicker exists")
            .picker
            .clone()
    });
    scroll_until_visible(
        visual,
        "keyword-color-picker-dark-background",
        "keyword-color-field-dark-foreground",
        -8.,
    );
    click(visual, "keyword-color-picker-dark-background");
    assert!(visual.update(|_, cx| dark_background_picker.read(cx).is_open()));
    let picker_color = hsla(0., 1., 0.5, 1.);
    visual.update(|window, cx| {
        dark_background_picker.update(cx, |picker, cx| {
            picker.select_color(picker_color, window, cx);
        });
    });
    draw(visual);
    let dark_background_value = visual.update(|_, cx| {
        panel
            .read(cx)
            .keyword_editor
            .colors
            .iter()
            .find(|field| field.target.id_part() == "dark-background")
            .expect("dark background color input exists")
            .input
            .read(cx)
            .value()
    });
    assert_eq!(dark_background_value, "#FF0000");

    scroll_until_visible(
        visual,
        "keyword-color-reset-light-foreground",
        "keyword-color-field-dark-background",
        8.,
    );
    click(visual, "keyword-color-reset-light-foreground");
    let draft = visual.update(|_, cx| {
        panel
            .read(cx)
            .keyword_editor
            .session
            .as_ref()
            .expect("rule editor remains open")
            .draft
            .clone()
    });
    let draft_colors = draft.custom_colors.as_ref().expect("custom colors exist");
    assert_eq!(draft_colors.light.foreground, None);
    assert_eq!(draft_colors.light.background.as_deref(), Some("#445566"));
    assert_eq!(draft_colors.dark.foreground.as_deref(), Some("#778899"));
    assert_eq!(draft_colors.dark.background.as_deref(), Some("#FF0000"));

    scroll_until_visible(
        visual,
        "keyword-save",
        "keyword-color-field-light-foreground",
        -8.,
    );
    click(visual, "keyword-save");
    pump_runtime(&runtime, visual);

    let (persisted, save_count) = repository.snapshot();
    assert_eq!(save_count, initial_saves + 1);
    let rules = &persisted.terminal.keyword_highlights.rules;
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].pattern, "color-routing-test");
    assert_eq!(
        rules[0].match_mode,
        kerminal_application::preferences::TerminalKeywordHighlightMatchMode::WholeWord
    );
    assert!(rules[0].case_sensitive);
    assert_eq!(
        rules[0].style,
        kerminal_application::preferences::TerminalKeywordHighlightStyle::Custom
    );
    let saved_colors = rules[0]
        .custom_colors
        .as_ref()
        .expect("saved custom colors");
    assert_eq!(saved_colors.light.foreground, None);
    assert_eq!(saved_colors.light.background.as_deref(), Some("#445566"));
    assert_eq!(saved_colors.dark.foreground.as_deref(), Some("#778899"));
    assert_eq!(saved_colors.dark.background.as_deref(), Some("#FF0000"));
}

/// When the Escape option has focus in the color picker, only the topmost popover will be closed, while the unsaved keyword editing draft remains intact.
///
/// @author kongweiguang
#[gpui_kit::test]
fn escape_dismisses_keyword_color_picker_without_cancelling_rule_editor(app: &mut TestAppContext) {
    let (_runtime, panel, repository, visual) = fixture(app);
    let initial_saves = repository.snapshot().1;
    click(visual, "preferences-nav-keywords");
    click(visual, "keyword-new");
    replace_keyword_field(
        visual,
        "keyword-pattern-field",
        "keyword-new",
        -8.,
        "escape-preserves-draft",
    );
    scroll_until_visible(visual, "keyword-style-Custom", "keyword-pattern-field", -8.);
    click(visual, "keyword-style-Custom");
    replace_keyword_field(
        visual,
        "keyword-color-field-light-foreground",
        "keyword-style-Custom",
        -8.,
        "#AABBCC",
    );

    let dark_background_picker = visual.update(|_, cx| {
        panel
            .read(cx)
            .keyword_editor
            .colors
            .iter()
            .find(|field| field.target.id_part() == "dark-background")
            .expect("dark background ColorPicker exists")
            .picker
            .clone()
    });
    scroll_until_visible(
        visual,
        "keyword-color-picker-dark-background",
        "keyword-color-field-light-foreground",
        -8.,
    );
    click(visual, "keyword-color-picker-dark-background");
    assert!(visual.update(|_, cx| dark_background_picker.read(cx).is_open()));

    visual.simulate_keystrokes("escape");
    draw(visual);

    assert!(!visual.update(|_, cx| dark_background_picker.read(cx).is_open()));
    let draft = visual.update(|_, cx| {
        panel
            .read(cx)
            .keyword_editor
            .session
            .as_ref()
            .expect("Escape must leave the rule editor open")
            .draft
            .clone()
    });
    assert_eq!(draft.pattern, "escape-preserves-draft");
    assert_eq!(
        draft
            .custom_colors
            .as_ref()
            .and_then(|colors| colors.light.foreground.as_deref()),
        Some("#AABBCC")
    );
    assert_eq!(repository.snapshot().1, initial_saves);
    assert!(
        repository
            .snapshot()
            .0
            .terminal
            .keyword_highlights
            .rules
            .is_empty()
    );
}

/// The three platform tags share the same recording functionality. Each tag only stores its own data, and resetting to the default setting will not overwrite the data from other platforms.
/// @author kongweiguang
#[gpui_kit::test]
fn shortcut_platform_tabs_record_and_reset_their_own_binding(app: &mut TestAppContext) {
    let (runtime, _panel, repository, visual) = fixture(app);
    click(visual, "preferences-nav-shortcuts");
    for platform in ["windows", "linux", "macos"] {
        assert_rendered(visual, &format!("settings-shortcut-platform-{platform}"));
    }

    let settings_open = |persisted: &SettingsSnapshot| {
        persisted
            .keybindings
            .iter()
            .find(|binding| binding.action == "settings.open")
            .cloned()
            .expect("settings.open binding exists")
    };
    let defaults = SettingsSnapshot::default();
    let default_settings_open = settings_open(&defaults);

    for platform in ["linux", "macos"] {
        let platform_selector = format!("settings-shortcut-platform-{platform}");
        let record = format!("shortcut-record-settings.open-{platform}");
        let confirm = format!("shortcut-confirm-settings.open-{platform}");
        scroll_until_visible(visual, &platform_selector, "settings-shortcut-header", -8.);
        click(visual, &platform_selector);
        let before = settings_open(&repository.snapshot().0);
        scroll_until_visible(visual, &record, &platform_selector, -8.);
        assert_rendered(visual, &record);
        click(visual, &record);
        visual.simulate_keystrokes("ctrl-shift-f12");
        draw(visual);
        click(visual, &confirm);
        pump_runtime(&runtime, visual);

        let recorded = settings_open(&repository.snapshot().0);
        match platform {
            "linux" => {
                assert_eq!(recorded.linux_binding.as_deref(), Some("ctrl-shift-f12"));
                assert_eq!(recorded.windows_binding, before.windows_binding);
                assert_eq!(recorded.mac_binding, before.mac_binding);
            }
            _ => {
                assert_eq!(recorded.mac_binding, "ctrl-shift-f12");
                assert_eq!(recorded.windows_binding, before.windows_binding);
                assert_eq!(recorded.linux_binding, before.linux_binding);
            }
        }
    }
    assert!(repository.snapshot().1 >= 2);

    for platform in ["linux", "macos"] {
        let platform_selector = format!("settings-shortcut-platform-{platform}");
        scroll_until_visible(visual, &platform_selector, "settings-shortcut-header", -8.);
        click(visual, &platform_selector);
        let before_reset = settings_open(&repository.snapshot().0);
        click(visual, "shortcut-reset-settings.open");
        pump_runtime(&runtime, visual);
        let reset = settings_open(&repository.snapshot().0);
        match platform {
            "linux" => {
                assert_eq!(reset.linux_binding, default_settings_open.linux_binding);
                assert_eq!(reset.mac_binding, before_reset.mac_binding);
            }
            _ => {
                assert_eq!(reset.mac_binding, default_settings_open.mac_binding);
                assert_eq!(reset.linux_binding, before_reset.linux_binding);
            }
        }
        assert_eq!(reset.windows_binding, before_reset.windows_binding);
    }

    scroll_until_visible(
        visual,
        "settings-shortcut-platform-windows",
        "settings-shortcut-header",
        8.,
    );
    click(visual, "settings-shortcut-platform-windows");
    assert_rendered(visual, "shortcut-record-settings.open-windows");
}

/// The recording and addition of chords are only written after confirmation; the Escape function retains the last effective binding even after cancellation.
///
/// @author kongweiguang
#[gpui_kit::test]
fn shortcut_recording_confirms_chords_and_preserves_binding_on_cancel(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    click(visual, "preferences-nav-shortcuts");
    let (platform, first, second) = if cfg!(target_os = "macos") {
        ("macos", "cmd-shift-f12", "cmd-shift-f11")
    } else if cfg!(target_os = "linux") {
        ("linux", "ctrl-shift-f12", "ctrl-shift-f11")
    } else {
        ("windows", "ctrl-shift-f12", "ctrl-shift-f11")
    };
    let record = format!("shortcut-record-settings.open-{platform}");
    let add = format!("shortcut-add-stroke-settings.open-{platform}");
    let confirm = format!("shortcut-confirm-settings.open-{platform}");
    scroll_until_visible(visual, &record, "settings-shortcut-header", -8.);
    click(visual, &record);
    visual.simulate_keystrokes(first);
    draw(visual);
    assert!(visual.update(|_, cx| {
        panel
            .read(cx)
            .shortcut_capture
            .as_ref()
            .is_some_and(|capture| !capture.recording)
    }));
    assert_eq!(
        repository.snapshot().1,
        0,
        "recording is not a settings edit"
    );
    click(visual, &add);
    visual.simulate_keystrokes(second);
    draw(visual);
    click(visual, &confirm);
    pump_runtime(&runtime, visual);
    let selected_binding = |settings: &SettingsSnapshot| {
        let binding = settings
            .keybindings
            .iter()
            .find(|binding| binding.action == "settings.open")
            .unwrap();
        match platform {
            "macos" => binding.mac_binding.clone(),
            "linux" => binding.linux_binding.clone().unwrap_or_default(),
            _ => binding.windows_binding.clone(),
        }
    };
    let expected = format!("{first} {second}");
    assert_eq!(selected_binding(&repository.snapshot().0), expected);

    scroll_until_visible(visual, &record, "settings-shortcut-header", -8.);
    click(visual, &record);
    visual.simulate_keystrokes(first);
    visual.simulate_keystrokes("tab");
    assert!(visual.update(|_, cx| panel.read(cx).shortcut_capture.is_some()));
    visual.simulate_keystrokes("escape");
    draw(visual);
    assert!(visual.update(|_, cx| panel.read(cx).shortcut_capture.is_none()));
    assert_eq!(selected_binding(&repository.snapshot().0), expected);
}

/// The conflict combination only displays errors and retains the old bindings. It will not be displayed in the preview section, nor will it trigger any automatic saves.
///
/// @author kongweiguang
#[gpui_kit::test]
fn shortcut_recording_rejects_existing_binding_without_saving(app: &mut TestAppContext) {
    let (_runtime, panel, repository, visual) = fixture(app);
    click(visual, "preferences-nav-shortcuts");
    let (platform, conflict) = if cfg!(target_os = "macos") {
        ("macos", "cmd-shift-t")
    } else if cfg!(target_os = "linux") {
        ("linux", "ctrl-shift-t")
    } else {
        ("windows", "ctrl-shift-t")
    };
    let record = format!("shortcut-record-settings.open-{platform}");
    let confirm = format!("shortcut-confirm-settings.open-{platform}");
    scroll_until_visible(visual, &record, "settings-shortcut-header", -8.);
    click(visual, &record);
    visual.simulate_keystrokes(conflict);
    draw(visual);
    click(visual, &confirm);
    assert!(visual.update(|_, cx| {
        panel
            .read(cx)
            .shortcut_capture
            .as_ref()
            .is_some_and(|capture| capture.error.is_some())
    }));
    assert_eq!(repository.snapshot().1, 0);
}

/// Known actions must be arranged according to their actual scope of application. Actions specific to GPUI also need to appear in the editable list.
/// @author kongweiguang
#[gpui_kit::test]
fn shortcut_list_matches_main_catalog_and_preserves_gpui_bindings(app: &mut TestAppContext) {
    let (_runtime, panel, _repository, visual) = fixture(app);
    click(visual, "preferences-nav-shortcuts");

    let expected_order = [
        "settings.open",
        "settings.keybindings",
        "terminal.focus",
        "tool.agentLauncher",
        "tool.system",
        "tool.sftp",
        "tool.ports",
        "tool.snippets",
        "tool.logs",
        "terminal.closePane",
        "terminal.newTab",
        "terminal.closeTab",
        "terminal.splitHorizontal",
        "terminal.splitVertical",
        "terminal.previousTab",
        "terminal.nextTab",
    ];
    let row_tops = expected_order
        .iter()
        .map(|action| {
            observed_element(visual, &format!("shortcut-row-{action}"))
                .bounds()
                .top()
                .to_f64()
        })
        .collect::<Vec<_>>();
    assert!(
        row_tops.windows(2).all(|pair| pair[0] < pair[1]),
        "main shortcut rows follow grouped catalog order"
    );

    for action in GPUI_ONLY_SHORTCUT_ACTIONS {
        let _ = observed_element(visual, &format!("shortcut-row-{action}"));
    }
    let configured_actions = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_snapshot()
            .expect("settings loaded")
            .keybindings
            .iter()
            .map(|binding| binding.action.clone())
            .collect::<Vec<_>>()
    });
    assert!(GPUI_ONLY_SHORTCUT_ACTIONS.iter().all(|action| {
        configured_actions
            .iter()
            .any(|configured| configured.as_str() == *action)
    }));
}

/// The action descriptions for “main” elements remain in their original order. Both GPUI-specific and custom actions are allowed to be displayed on the page.
/// @author kongweiguang
#[test]
fn main_shortcut_projection_preserves_catalog_and_runtime_actions() {
    let expected = [
        "settings.open",
        "settings.keybindings",
        "terminal.focus",
        "terminal.newTab",
        "terminal.closeTab",
        "terminal.closePane",
        "terminal.splitHorizontal",
        "terminal.splitVertical",
        "terminal.previousTab",
        "terminal.nextTab",
        "tool.agentLauncher",
        "tool.system",
        "tool.sftp",
        "tool.ports",
        "tool.snippets",
        "tool.logs",
    ];
    let actual = MAIN_SHORTCUT_PRESENTATIONS
        .iter()
        .map(|presentation| presentation.action)
        .collect::<Vec<_>>();

    assert_eq!(actual, expected.to_vec());
    for (index, action) in expected.iter().copied().enumerate() {
        assert_eq!(main_shortcut_order(action), Some(index));
    }
    for action in GPUI_ONLY_SHORTCUT_ACTIONS {
        assert!(main_settings_shortcut_visible(action));
        assert!(
            SettingsSnapshot::default()
                .keybindings
                .iter()
                .any(|binding| binding.action == action)
        );
    }
    assert!(main_settings_shortcut_visible("custom.provider.action"));
    assert_eq!(main_shortcut_order("custom.provider.action"), None);

    let agent_launcher =
        main_shortcut_presentation("tool.agentLauncher").expect("main includes Agent Launcher");
    assert_eq!(agent_launcher.label_zh, "打开 Agent Launcher");
    assert_eq!(agent_launcher.description_zh, "打开 Agent Launcher。");
    let command_history =
        main_shortcut_presentation("tool.logs").expect("main includes command history");
    assert_eq!(command_history.label_zh, "打开命令历史");
    assert_eq!(command_history.description_zh, "打开当前终端的命令历史。");
}

/// The button labels on the display layer are standardized. The persistent values still follow the GPUI format.
/// @author kongweiguang
#[test]
fn shortcut_display_uses_consistent_platform_notation() {
    assert_eq!(
        display_shortcut("ctrl-shift-f12", KeyboardPlatform::Windows),
        "Ctrl+Shift+F12"
    );
    assert_eq!(
        display_shortcut("Cmd+Shift+[", KeyboardPlatform::Mac),
        "Cmd+Shift+["
    );
    assert_eq!(
        display_shortcut("ctrl-alt-down", KeyboardPlatform::Linux),
        "Ctrl+Alt+Down"
    );
    assert_eq!(
        display_shortcut("Option+F12", KeyboardPlatform::Mac),
        "Option+F12"
    );
    assert_eq!(
        display_shortcut("ctrl-space", KeyboardPlatform::Windows),
        "Ctrl+Space"
    );
    assert_eq!(
        display_shortcut("ctrl-shift-f11 ctrl-shift-f12", KeyboardPlatform::Windows),
        "Ctrl+Shift+F11 Ctrl+Shift+F12"
    );
    assert_eq!(
        display_shortcut("not-a-key", KeyboardPlatform::Windows),
        "not-a-key"
    );
}

/// Both known and custom actions are grouped based on the configuration scope they actually use during execution.
/// @author kongweiguang
#[test]
fn shortcut_scope_projection_only_overrides_catalogued_actions() {
    assert!(matches!(
        shortcut_display_scope("terminal.newTab", KeybindingScope::Global),
        KeybindingScope::Global
    ));
    assert!(matches!(
        shortcut_display_scope("custom.provider.action", KeybindingScope::Terminal),
        KeybindingScope::Terminal
    ));
}

/// The text in the repository retains the HTTPS prefix, while the “Git clone” suffix is removed.
/// @author kongweiguang
#[test]
fn repository_label_hides_transport_and_clone_suffix() {
    assert_eq!(
        display_repository_url("https://github.com/kongweiguang/Kerminal.git"),
        "https://github.com/kongweiguang/Kerminal"
    );
}

/// The three switches for desktop notifications should be saved in real time. The thresholds for the expansion and collapse in the advanced section must correspond to the lifecycle of throttle input.
/// @author kongweiguang
#[gpui_kit::test]
fn desktop_notification_controls_and_advanced_disclosure_work(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    click(visual, "preferences-nav-desktop");
    assert_rendered(visual, "desktop-notifications-enabled");
    assert_not_rendered(visual, "desktop-duration-threshold");

    click(visual, "desktop-policy-row-desktop-notifications-enabled");
    click(visual, "desktop-notifications-background-only");
    click(visual, "desktop-notifications-important-only");
    click(visual, "desktop-notifications-advanced-toggle");
    assert_rendered(visual, "desktop-duration-threshold");
    assert_rendered(visual, "desktop-event-throttle");

    let edited = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_snapshot()
            .expect("settings loaded")
            .desktop_notifications
    });
    assert!(edited.enabled);
    assert!(!edited.background_only);
    assert!(edited.important_only);

    pump_runtime(&runtime, visual);
    let persisted = repository.snapshot().0.desktop_notifications;
    assert!(persisted.enabled);
    assert!(!persisted.background_only);
    assert!(persisted.important_only);

    click(visual, "desktop-notifications-advanced-toggle");
    assert_not_rendered(visual, "desktop-duration-threshold");
    assert_not_rendered(visual, "desktop-event-throttle");
}

/// SFTP concurrent inputs are updated and persisted through real-time controls. The advanced disclosure option can be turned off once it is displayed.
/// @author kongweiguang
#[gpui_kit::test]
fn sftp_numeric_input_persists_and_advanced_controls_toggle(app: &mut TestAppContext) {
    let (runtime, panel, repository, visual) = fixture(app);
    click(visual, "preferences-nav-sftp");

    click(visual, "sftp-global-transfers");
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input("6");
    draw(visual);
    let global_transfers = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_snapshot()
            .expect("settings loaded")
            .sftp
            .global_transfers
    });
    assert_eq!(global_transfers, 6);

    pump_runtime(&runtime, visual);
    assert_eq!(repository.snapshot().0.sftp.global_transfers, 6);

    click(visual, "preferences-sftp-advanced");
    assert_rendered(visual, "sftp-pipeline-depth");
    click(visual, "sftp-packet-bytes");
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input("0.125");
    draw(visual);
    let packet_bytes = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_snapshot()
            .expect("settings remain loaded")
            .sftp
            .packet_bytes
    });
    assert_eq!(packet_bytes, 131_072);

    pump_runtime(&runtime, visual);
    assert_eq!(repository.snapshot().0.sftp.packet_bytes, 131_072);

    click(visual, "preferences-sftp-advanced");
    assert_not_rendered(visual, "sftp-pipeline-depth");
}

/// The store source must be saved by setting up a draft and a storage CAS, and the running source can only be switched after a real read-back confirmation is completed.
#[gpui_kit::test]
fn catalog_source_save_uses_settings_cas_and_reads_back_before_switch(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let url = "https://mirror.example.com/catalog.json";
    let saves_before = repository.snapshot().1;
    let reads_before = repository.settings_read_count();
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    let (saved, saves_after) = repository.snapshot();
    assert_eq!(saved.plugin_catalog_url, url, "来源必须写入权威设置快照");
    assert_eq!(saves_after, saves_before + 1);
    assert!(
        repository.settings_read_count() > reads_before,
        "切换运行源前必须真实回读设置"
    );
    assert_eq!(catalog.source_url(), url, "回读一致后才切换运行态来源");
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert_eq!(page.current_source_url(), url);
        assert!(!page.catalog_source_saving());
        assert!(page.catalog_source_error().is_none());
    });
}

/// It is not allowed to switch the source when saving fails, nor should the failure be disguised as a success or turned into a read-back situation.
#[gpui_kit::test]
fn catalog_source_save_failure_keeps_effective_source(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let original = catalog.source_url();
    let reads_before = repository.settings_read_count();
    repository.fail_next_settings_save();
    let url = "https://broken.example.com/catalog.json";
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    let (saved, _) = repository.snapshot();
    assert_eq!(saved.plugin_catalog_url, "", "失败不得写入仓储");
    assert_eq!(
        repository.settings_read_count(),
        reads_before,
        "保存失败不得进入回读"
    );
    assert_eq!(catalog.source_url(), original, "失败不得切换运行态来源");
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert_eq!(page.current_source_url(), original);
        assert!(page.catalog_source_error().is_some(), "失败必须显示原因");
        assert!(!page.catalog_source_saving());
    });
    // The failed addresses only exist in the popover input. The draft must be returned to the baseline to avoid unnecessary saves and persistent persistence to disk in the future.
    let draft_url = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings
            .as_ref()
            .expect("settings loaded")
            .value()
            .plugin_catalog_url
            .clone()
    });
    assert_eq!(draft_url, "", "失败后草稿来源字段必须恢复基线");
    // Simulate an unrelated setting, make changes, and save it. If there are still failed addresses in the draft folder, they will be silently persisted.
    visual.update(|_, cx| {
        panel.update(cx, |panel, _| {
            let draft = panel.settings.as_mut().expect("settings loaded");
            let mut value = draft.value().clone();
            value.sftp.global_transfers = 6;
            draft
                .replace_value(value)
                .expect("ready draft accepts edit");
        });
    });
    assert!(visual.update(|_, cx| panel.update(cx, |panel, cx| panel.save_settings(cx))));
    pump_runtime(&runtime, visual);
    let (saved_after, _) = repository.snapshot();
    assert_eq!(
        saved_after.plugin_catalog_url, "",
        "无关保存不得静默写入失败来源"
    );
    assert_eq!(saved_after.sftp.global_transfers, 6);
}

/// The old running source must be retained if the read-back fails, and it should be clearly indicated as a read-back failure rather than a save failure.
#[gpui_kit::test]
fn catalog_source_readback_failure_keeps_effective_source(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let original = catalog.source_url();
    let reads_before = repository.settings_read_count();
    repository.fail_next_settings_read();
    let url = "https://mirror.example.com/catalog.json";
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    let (saved, _) = repository.snapshot();
    assert_eq!(saved.plugin_catalog_url, url, "保存本身必须成功");
    assert!(
        repository.settings_read_count() > reads_before,
        "必须尝试回读"
    );
    assert_eq!(catalog.source_url(), original, "回读失败不得切换运行源");
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert_eq!(page.current_source_url(), original);
        assert!(!page.catalog_source_saving());
        let error = page.catalog_source_error().expect("回读失败必须显示原因");
        assert!(
            error.contains("回读") || error.contains("read"),
            "文案必须区分已保存但回读失败: {error}"
        );
    });
    // The save operation was successful. The disk baseline is now the submission address. If the read-back fails, it cannot be returned to the old source.
    let draft_url = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings
            .as_ref()
            .expect("settings loaded")
            .value()
            .plugin_catalog_url
            .clone()
    });
    assert_eq!(draft_url, url, "回读失败不得回退已成功保存的磁盘基线");
}

/// When the read-back value does not match the submission address, the running source should not be switched, even if the receipt indicates success.
#[gpui_kit::test]
fn catalog_source_readback_mismatch_keeps_effective_source(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let original = catalog.source_url();
    repository.override_next_settings_read_url("https://other.example.com/catalog.json");
    let url = "https://mirror.example.com/catalog.json";
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    let (saved, _) = repository.snapshot();
    assert_eq!(saved.plugin_catalog_url, url, "保存本身必须成功");
    assert_eq!(catalog.source_url(), original, "回读不一致不得切换运行源");
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert_eq!(page.current_source_url(), original);
        assert!(!page.catalog_source_saving());
        let error = page.catalog_source_error().expect("不一致必须显示原因");
        assert!(
            error.contains("不一致") || error.contains("differs"),
            "文案必须说明回读不一致: {error}"
        );
    });
}

/// Clean-ready: Retries only for read-back purposes, without any duplicate writes. Reading back is still a necessary condition for switching the operation source.
#[gpui_kit::test]
fn catalog_source_clean_ready_retry_reads_back_without_rewrite(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let url = "https://mirror.example.com/catalog.json";
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    assert_eq!(catalog.source_url(), url, "首次保存回读后切换");
    let saves_after_first = repository.snapshot().1;
    let reads_after_first = repository.settings_read_count();
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    assert_eq!(
        repository.snapshot().1,
        saves_after_first,
        "clean-ready 重试不得盲重写设置"
    );
    assert!(
        repository.settings_read_count() > reads_after_first,
        "clean-ready 分支仍必须真实回读"
    );
    assert_eq!(catalog.source_url(), url);
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert!(!page.catalog_source_saving());
        assert!(page.catalog_source_error().is_none());
    });
}

/// When saving without starting the process (other fields are entered incorrectly), the source field must be restored to its baseline state, and no read-back should occur.
#[gpui_kit::test]
fn catalog_source_save_not_started_restores_field(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.simulate_resize(size(px(1440.), px(900.)));
    draw(visual);
    click(visual, "preferences-nav-terminal");
    let _ = click_terminal_number_input(visual, &panel, "terminal-font-size");
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input("abc");
    draw(visual);
    assert!(visual.update(|_, cx| {
        panel
            .read(cx)
            .settings_input_errors
            .contains_key("font_size")
    }));

    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let saves_before = repository.snapshot().1;
    let reads_before = repository.settings_read_count();
    let url = "https://mirror.example.com/catalog.json";
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);

    assert_eq!(
        repository.snapshot().1,
        saves_before,
        "输入错误时不得启动保存"
    );
    assert_eq!(
        repository.settings_read_count(),
        reads_before,
        "未保存不得进入回读"
    );
    assert_eq!(catalog.source_url(), DEFAULT_PLUGIN_CATALOG_URL);
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert!(
            page.catalog_source_error().is_some(),
            "必须显示未能启动的原因"
        );
        assert!(!page.catalog_source_saving());
    });
    let draft_url = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings
            .as_ref()
            .expect("settings loaded")
            .value()
            .plugin_catalog_url
            .clone()
    });
    assert_eq!(draft_url, "", "保存未启动时来源字段必须恢复基线");
}

/// When the replacement results in the draft returning exactly to the baseline, only a read-back is performed. There is no empty write, and no false reports of NoChanges are generated.
#[gpui_kit::test]
fn catalog_source_replace_to_baseline_reads_back_without_write(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let url = "https://mirror.example.com/catalog.json";
    // Create a state indicating "Last write failed, draft entries not persisted to disk": The value contains "X", and the baseline remains from an official source.
    visual.update(|_, cx| {
        panel.update(cx, |panel, _| {
            let draft = panel.settings.as_mut().expect("settings loaded");
            let mut value = draft.value().clone();
            value.plugin_catalog_url = url.to_owned();
            draft
                .replace_value(value)
                .expect("ready draft accepts value");
            draft.begin_save().expect("dirty draft starts save");
            draft.save_failed().expect("simulated known failure");
        });
    });
    let saves_before = repository.snapshot().1;
    let reads_before = repository.settings_read_count();
    // The user has changed the source back to the official source that was previously saved. As a result, the draft version has now become “clean”.
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test("", window, cx)
        });
    });
    pump_runtime(&runtime, visual);

    assert_eq!(repository.snapshot().1, saves_before, "回到基线不得空写");
    assert!(
        repository.settings_read_count() > reads_before,
        "必须真实回读"
    );
    assert_eq!(catalog.source_url(), DEFAULT_PLUGIN_CATALOG_URL);
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert!(!page.catalog_source_saving());
        assert!(page.catalog_source_error().is_none(), "不得误报 NoChanges");
    });
}

/// Do not revert the source fields without knowing the storage results, and do not switch the running source either.
#[gpui_kit::test]
fn catalog_source_unknown_result_does_not_rollback_field(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let original = catalog.source_url();
    repository
        .state
        .lock()
        .expect("test repository")
        .unknown_after_settings_save = true;
    let url = "https://mirror.example.com/catalog.json";
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);

    let (status, draft_url) = visual.update(|_, cx| {
        let draft = panel.read(cx).settings.as_ref().expect("settings loaded");
        (draft.status(), draft.value().plugin_catalog_url.clone())
    });
    assert_eq!(status, super::DraftStatus::OutcomeUnknown);
    assert_eq!(draft_url, url, "未知结果不得擅自回退来源字段");
    assert_eq!(catalog.source_url(), original, "未知结果不得切换运行源");
    // When the recovery read operation fails due to unknown reasons, it is necessary to explicitly terminate the original intent and indicate the reason for the failure. No permanent saving of the data is allowed.
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert!(
            !page.catalog_source_saving(),
            "回读失败必须结束来源 pending"
        );
        assert!(page.catalog_source_error().is_some(), "回读失败必须可见");
    });
}

/// In the case of a CAS conflict, do not arbitrarily fall back to the original field, nor switch the running source.
#[gpui_kit::test]
fn catalog_source_conflict_does_not_rollback_field(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let original = catalog.source_url();
    // The external write operation advances the revision, causing a CAS conflict between the source
    // and the target. At the same time, the read operation after the conflict fails, fixing the
    // draft in a conflicting state. This prevents asynchronous third-party merges from changing the
    // assertion object.
    repository.state.lock().expect("test repository").revision = Some(ConfigRevision::from_sha256(
        "external-settings-revision".to_owned(),
    ));
    repository.fail_next_settings_read();
    let url = "https://mirror.example.com/catalog.json";
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);

    let (status, draft_url) = visual.update(|_, cx| {
        let draft = panel.read(cx).settings.as_ref().expect("settings loaded");
        (draft.status(), draft.value().plugin_catalog_url.clone())
    });
    assert_eq!(status, super::DraftStatus::ExternalConflict);
    assert_eq!(draft_url, url, "冲突不得擅自回退来源字段");
    assert_eq!(catalog.source_url(), original, "冲突不得切换运行源");
}

/// Only those URLs that are actually in transit can be saved. URLs that cannot be saved due to certain conditions must be revoked; they cannot be taken away by unauthorized users.
#[gpui_kit::test]
fn catalog_source_request_during_saving_with_input_error_withdraws_field(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let original = catalog.source_url();
    let release = repository.hold_next_settings_save();
    // Initiate a setting process that has nothing to do with the source, and save it. Keep this setting active throughout the process.
    visual.update(|_, cx| {
        panel.update(cx, |panel, _| {
            let draft = panel.settings.as_mut().expect("settings loaded");
            let mut value = draft.value().clone();
            value.sftp.global_transfers = 6;
            draft
                .replace_value(value)
                .expect("ready draft accepts edit");
        });
    });
    assert!(visual.update(|_, cx| panel.update(cx, |panel, cx| panel.save_settings(cx))));
    pump_runtime(&runtime, visual);
    let status = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings
            .as_ref()
            .expect("settings loaded")
            .status()
    });
    assert_eq!(status, super::DraftStatus::Saving, "保存必须真正在途");
    assert_eq!(repository.save_attempt_count(), 1);
    // Error occurred during saving: The source request failed to start saving. All unsubmitted fields must be retracted instead.
    visual.update(|_, cx| {
        panel.update(cx, |panel, _| {
            panel
                .settings_input_errors
                .insert("font_size", "invalid".to_owned());
        });
    });
    let url = "https://mirror.example.com/catalog.json";
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert!(
            page.catalog_source_error().is_some(),
            "必须显示未能启动的原因"
        );
        assert!(!page.catalog_source_saving());
    });
    let draft_url = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings
            .as_ref()
            .expect("settings loaded")
            .value()
            .plugin_catalog_url
            .clone()
    });
    assert_eq!(draft_url, "", "未提交的 URL 必须从草稿撤回");
    // Allowing in-transit saving: It uses the old snapshot (with an empty URL) successfully. No failed addresses should be included.
    release.send(()).expect("release held save");
    pump_runtime(&runtime, visual);
    assert_eq!(
        repository.snapshot().0.plugin_catalog_url,
        "",
        "在途保存不得写入失败来源"
    );
    // After clearing the input errors, perform a backup of the relevant files. This ensures that the failed addresses will not be overwritten by any subsequent autosaves.
    visual.update(|_, cx| {
        panel.update(cx, |panel, _| {
            panel.settings_input_errors.clear();
            let draft = panel.settings.as_mut().expect("settings loaded");
            let mut value = draft.value().clone();
            value.sftp.global_transfers = 8;
            draft
                .replace_value(value)
                .expect("draft accepts edit after save");
        });
    });
    assert!(visual.update(|_, cx| panel.update(cx, |panel, cx| panel.save_settings(cx))));
    pump_runtime(&runtime, visual);
    let (saved, _) = repository.snapshot();
    assert_eq!(saved.plugin_catalog_url, "", "无关保存不得静默写入失败来源");
    assert_eq!(saved.sftp.global_transfers, 8);
    assert_eq!(catalog.source_url(), original);
}

/// It has been confirmed that the retry for the confirmed URL only performs read-back operations. The entire configuration is not rewritten due to dirty values in other fields or input errors.
#[gpui_kit::test]
fn catalog_source_confirmed_url_reads_back_without_rewriting_dirty_draft(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let url = "https://mirror.example.com/catalog.json";
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    assert_eq!(catalog.source_url(), url);
    let saves_after_first = repository.snapshot().1;
    let reads_after_first = repository.settings_read_count();
    // Other fields are corrupted, and there are input errors. Retrying the same saved URL should not result in the entire configuration being overwritten.
    visual.update(|_, cx| {
        panel.update(cx, |panel, _| {
            let draft = panel.settings.as_mut().expect("settings loaded");
            let mut value = draft.value().clone();
            value.sftp.global_transfers = 6;
            draft
                .replace_value(value)
                .expect("ready draft accepts edit");
            panel
                .settings_input_errors
                .insert("font_size", "invalid".to_owned());
        });
    });
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    assert_eq!(
        repository.snapshot().1,
        saves_after_first,
        "已确认 URL 重试不得重写无关设置"
    );
    assert!(
        repository.settings_read_count() > reads_after_first,
        "必须真实回读"
    );
    assert_eq!(catalog.source_url(), url);
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert!(!page.catalog_source_saving());
        assert!(page.catalog_source_error().is_none());
    });
    let (draft_url, transfers, has_error) = visual.update(|_, cx| {
        let panel = panel.read(cx);
        let draft = panel.settings.as_ref().expect("settings loaded");
        (
            draft.value().plugin_catalog_url.clone(),
            draft.value().sftp.global_transfers,
            panel.settings_input_errors.contains_key("font_size"),
        )
    });
    assert_eq!(draft_url, url);
    assert_eq!(transfers, 6, "其它脏字段必须保留");
    assert!(has_error, "其它输入错误必须保留");
}

/// After the source is successfully canceled, the follow-up information fails to pass the verification. Therefore, it is not possible to cancel the source intention or lose the more recent edits.
#[gpui_kit::test]
fn catalog_source_follow_up_validation_rejection_keeps_source_intent(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let release = repository.hold_next_settings_save();
    let url = "https://mirror.example.com/catalog.json";
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    assert_eq!(
        visual.update(|_, cx| {
            panel
                .read(cx)
                .settings
                .as_ref()
                .expect("settings loaded")
                .status()
        }),
        super::DraftStatus::Saving
    );
    // During the saving process, the real editing interface generates newer edits. The debounce timer then schedules these edits to be processed in the single-flight queue.
    visual.update(|_, cx| {
        panel.update(cx, |panel, cx| {
            panel.edit_settings(|settings| settings.sftp.global_transfers = 6, cx);
        });
    });
    pump_runtime(&runtime, visual);
    // After the queue is established, if there are any input errors, the follow-up requests will indeed be rejected.
    visual.update(|_, cx| {
        panel.update(cx, |panel, _| {
            panel
                .settings_input_errors
                .insert("font_size", "invalid".to_owned());
        });
    });
    release.send(()).expect("release held save");
    pump_runtime(&runtime, visual);
    assert_eq!(
        repository.save_attempt_count(),
        1,
        "输入错误应阻止 follow-up 启动"
    );
    let (saved, _) = repository.snapshot();
    assert_eq!(saved.plugin_catalog_url, url);
    assert_eq!(
        catalog.source_url(),
        url,
        "来源成功后 follow-up 失败不得取消切源"
    );
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert!(!page.catalog_source_saving());
        assert!(
            page.catalog_source_error().is_none(),
            "follow-up 失败不是来源失败"
        );
    });
    let (status, transfers, has_error) = visual.update(|_, cx| {
        let panel = panel.read(cx);
        let draft = panel.settings.as_ref().expect("settings loaded");
        (
            draft.status(),
            draft.value().sftp.global_transfers,
            panel.settings_input_errors.contains_key("font_size"),
        )
    });
    assert_eq!(status, super::DraftStatus::Ready, "输入错误不改变草稿状态");
    assert_eq!(transfers, 6, "较新编辑必须保留");
    assert!(has_error, "输入错误必须保留");
}

/// After a source operation is successful, any subsequent failures should be considered as failed attempts. Do not mistake unrelated failures for successful operations.
#[gpui_kit::test]
fn catalog_source_follow_up_known_failure_keeps_source_intent(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let release = repository.hold_next_settings_save();
    repository.fail_settings_save_attempt(2);
    let url = "https://mirror.example.com/catalog.json";
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    assert_eq!(
        visual.update(|_, cx| {
            panel
                .read(cx)
                .settings
                .as_ref()
                .expect("settings loaded")
                .status()
        }),
        super::DraftStatus::Saving
    );
    // During the saving process, the real editing interface generates newer edits. The debounce timer then schedules these edits to be processed in the single-flight queue.
    visual.update(|_, cx| {
        panel.update(cx, |panel, cx| {
            panel.edit_settings(|settings| settings.sftp.global_transfers = 6, cx);
        });
    });
    pump_runtime(&runtime, visual);
    release.send(()).expect("release held save");
    pump_runtime(&runtime, visual);
    assert_eq!(repository.save_attempt_count(), 2, "必须尝试 follow-up");
    let (saved, _) = repository.snapshot();
    assert_eq!(saved.plugin_catalog_url, url, "首次保存已写入来源");
    assert_eq!(
        catalog.source_url(),
        url,
        "follow-up 已知失败不得取消已确认来源"
    );
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert!(!page.catalog_source_saving());
        assert!(page.catalog_source_error().is_none());
    });
    let (status, transfers) = visual.update(|_, cx| {
        let draft = panel.read(cx).settings.as_ref().expect("settings loaded");
        (draft.status(), draft.value().sftp.global_transfers)
    });
    assert_eq!(
        status,
        super::DraftStatus::Failed,
        "follow-up 失败仍在草稿中可见"
    );
    assert_eq!(transfers, 6, "较新编辑必须保留");
}

/// To restore the conflict, it is necessary to perform the existing three-step merging and continuation process. After confirmation, the source should be switched accordingly.
#[gpui_kit::test]
fn catalog_source_conflict_recovery_resaves_and_switches(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    repository.state.lock().expect("test repository").revision = Some(ConfigRevision::from_sha256(
        "external-settings-revision".to_owned(),
    ));
    let url = "https://mirror.example.com/catalog.json";
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    pump_runtime(&runtime, visual);
    assert_eq!(repository.save_attempt_count(), 2, "冲突后必须重写一次");
    let (saved, _) = repository.snapshot();
    assert_eq!(saved.plugin_catalog_url, url, "冲突合并后必须写入来源");
    assert_eq!(catalog.source_url(), url, "冲突恢复确认后必须切换来源");
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert!(!page.catalog_source_saving());
        assert!(
            page.catalog_source_error().is_none(),
            "成功恢复不得显示来源错误"
        );
    });
    let (status, dirty) = visual.update(|_, cx| {
        let draft = panel.read(cx).settings.as_ref().expect("settings loaded");
        (draft.status(), draft.is_dirty())
    });
    assert_eq!(status, super::DraftStatus::Ready);
    assert!(!dirty, "恢复后草稿应与写入一致");
}

/// After confirming the unknown result through a consistent read-back, it is necessary to switch the source. It cannot remain in an unknown state.
#[gpui_kit::test]
fn catalog_source_unknown_confirmation_switches_source(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    repository.return_unknown_after_next_save();
    let url = "https://mirror.example.com/catalog.json";
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    pump_runtime(&runtime, visual);
    let (saved, _) = repository.snapshot();
    assert_eq!(saved.plugin_catalog_url, url);
    assert_eq!(
        catalog.source_url(),
        url,
        "未知结果经一致回读确认后必须切换"
    );
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert!(!page.catalog_source_saving());
        assert!(page.catalog_source_error().is_none());
    });
    let (status, dirty) = visual.update(|_, cx| {
        let draft = panel.read(cx).settings.as_ref().expect("settings loaded");
        (draft.status(), draft.is_dirty())
    });
    assert_eq!(status, super::DraftStatus::Ready);
    assert!(!dirty);
}

/// When the read-back results are inconsistent with the unknown results, it must fail. It is not possible to blindly rewrite the data without switching the source of the data.
#[gpui_kit::test]
fn catalog_source_unknown_mismatch_fails_visibly(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let original = catalog.source_url();
    repository.return_unknown_after_next_save();
    repository.override_next_settings_read_url("https://other.example.com/catalog.json");
    let url = "https://mirror.example.com/catalog.json";
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    pump_runtime(&runtime, visual);
    assert_eq!(catalog.source_url(), original, "未知未确认不得切换");
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert!(!page.catalog_source_saving(), "失败必须结束来源 pending");
        let error = page.catalog_source_error().expect("必须显示可恢复错误");
        assert!(!error.is_empty());
    });
    let status = visual.update(|_, cx| {
        panel
            .read(cx)
            .settings
            .as_ref()
            .expect("settings loaded")
            .status()
    });
    assert_eq!(
        status,
        super::DraftStatus::OutcomeUnknown,
        "不一致时草稿保持未知"
    );
}

/// Make the same external settings trigger UI save verification on each platform, to avoid conflicts caused by differences in host shortcuts.
///
/// Copy the effective fields based on the default actions. This maintains the semantic consistency between Linux and Windows configurations.
///
/// @author kongweiguang
fn make_ui_blocked_shortcut_collision(settings: &mut SettingsSnapshot) {
    let open = settings
        .keybindings
        .iter()
        .find(|binding| binding.action == "settings.open")
        .cloned()
        .expect("默认设置必须包含 settings.open");
    let search = settings
        .keybindings
        .iter_mut()
        .find(|binding| binding.action == "terminal.search")
        .expect("默认设置必须包含 terminal.search");
    search.binding = open.binding;
    search.windows_binding = open.windows_binding;
    search.mac_binding = open.mac_binding;
    search.linux_binding = open.linux_binding;
}

/// When attempts to resume the conflict resolution process are rejected by the UI, it is necessary to indicate that the attempt failed, rather than permanently saving the state.
///
/// For external settings, shortcuts that require UI blocking should be handled by the application.
/// When merging from third-party sources, conflicts with local values should be preserved. However,
/// due to UI validation issues, the process may fail. Sources that have not been submitted must be
/// retracted, and any failures should be indicated clearly. After blocking occurs, retrying is
/// still possible. Failed addresses cannot be used in unrelated save operations.
///
/// @author kongweiguang
#[gpui_kit::test]
fn catalog_source_conflict_resave_blocked_by_ui_validation_fails_visibly(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let original = catalog.source_url();
    {
        let mut state = repository.state.lock().expect("test repository");
        let mut external = state.settings.clone();
        make_ui_blocked_shortcut_collision(&mut external);
        state.settings = external;
        state.revision = Some(ConfigRevision::from_sha256(
            "external-ui-blocked".to_owned(),
        ));
    }
    let url = "https://mirror.example.com/catalog.json";
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    pump_runtime(&runtime, visual);
    assert_eq!(catalog.source_url(), original, "续写未启动不得切源");
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert!(!page.catalog_source_saving(), "必须结束来源 saving");
        let error = page.catalog_source_error().expect("必须显示来源失败原因");
        assert!(!error.is_empty());
    });
    let (draft_url, has_collision) = visual.update(|_, cx| {
        let panel = panel.read(cx);
        let draft = panel.settings.as_ref().expect("settings loaded");
        (
            draft.value().plugin_catalog_url.clone(),
            draft.value().keybindings.iter().any(|binding| {
                binding.action == "terminal.search" && binding.windows_binding == "Ctrl+Alt+S"
            }),
        )
    });
    assert_eq!(draft_url, "", "未提交来源必须撤回");
    assert!(has_collision, "外部冲突值必须保留");
    // Fixed the issue where UI blocking occurred, ensuring that only one unrelated save operation is performed at a time. Failed URLs must not be used for saving data.
    visual.update(|_, cx| {
        panel.update(cx, |panel, cx| {
            panel.edit_settings(
                |settings| {
                    settings.keybindings = SettingsSnapshot::default().keybindings;
                    settings.sftp.global_transfers = 8;
                },
                cx,
            );
        });
    });
    assert!(visual.update(|_, cx| panel.update(cx, |panel, cx| panel.save_settings(cx))));
    pump_runtime(&runtime, visual);
    let (saved, _) = repository.snapshot();
    assert_eq!(saved.plugin_catalog_url, "", "无关保存不得带入失败来源");
    assert_eq!(saved.sftp.global_transfers, 8);
    // After resolving the blockage issue, you can try accessing the source again.
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    pump_runtime(&runtime, visual);
    assert_eq!(catalog.source_url(), url, "修复阻塞后重试必须切源");
    assert_eq!(repository.snapshot().0.plugin_catalog_url, url);
}

/// When the conflict recovery process is blocked by the UI, but the source data is already in the remote baseline, it is necessary to perform a read-back to confirm the situation, rather than assuming an error occurred.
///
/// The remote settings already include the source X, and there is a shortcut conflict with UI
/// blocking. There are also dirty fields locally. After merging with third parties, the subsequent
/// write operation cannot be initiated. The source has been included in the baseline, and it cannot
/// be cleared. It must be read-back to confirm and retain the local dirty values.
///
/// @author kongweiguang
#[gpui_kit::test]
fn catalog_source_conflict_resave_blocked_with_baseline_url_reads_back(app: &mut TestAppContext) {
    let (runtime, panel, repository, catalog, visual) = fixture_with_extensions(app);
    visual.update(|window, cx| {
        panel.update(cx, |panel, cx| panel.open_extensions_section(window, cx));
    });
    pump_runtime(&runtime, visual);
    let url = "https://mirror.example.com/catalog.json";
    {
        let mut state = repository.state.lock().expect("test repository");
        let mut external = state.settings.clone();
        external.plugin_catalog_url = url.to_owned();
        make_ui_blocked_shortcut_collision(&mut external);
        state.settings = external;
        state.revision = Some(ConfigRevision::from_sha256(
            "external-baseline-source".to_owned(),
        ));
    }
    visual.update(|_, cx| {
        panel.update(cx, |panel, cx| {
            panel.edit_settings(|settings| settings.sftp.global_transfers = 6, cx);
        });
    });
    visual.update(|window, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        page.update(cx, |page, cx| {
            page.submit_source_url_for_test(url, window, cx)
        });
    });
    pump_runtime(&runtime, visual);
    pump_runtime(&runtime, visual);
    assert_eq!(catalog.source_url(), url, "基线已确认来源必须切换");
    visual.update(|_, cx| {
        let page = panel.read(cx).extensions_page().expect("扩展页面已创建");
        let page = page.read(cx);
        assert!(!page.catalog_source_saving());
        assert!(
            page.catalog_source_error().is_none(),
            "基线已确认不得误报来源失败"
        );
    });
    let (draft_url, transfers, has_collision) = visual.update(|_, cx| {
        let panel = panel.read(cx);
        let draft = panel.settings.as_ref().expect("settings loaded");
        (
            draft.value().plugin_catalog_url.clone(),
            draft.value().sftp.global_transfers,
            draft.value().keybindings.iter().any(|binding| {
                binding.action == "terminal.search" && binding.windows_binding == "Ctrl+Alt+S"
            }),
        )
    });
    assert_eq!(draft_url, url);
    assert_eq!(transfers, 6, "本地脏字段必须保留");
    assert!(has_collision, "外部冲突值必须保留");
}
