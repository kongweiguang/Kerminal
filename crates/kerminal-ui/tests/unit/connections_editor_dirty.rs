//! Initialize the real connection form, cache the protocol, and close the protected GPUI context.
//!
//! @author kongweiguang

use std::{
    cell::RefCell,
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    rc::Rc,
    sync::{Arc, Mutex},
};

use gpui_kit::{AppContext as _, Context, Entity, TestAppContext, VisualTestContext, Window};
use kerminal_application::{
    AppResult, ApplicationTaskExecutor, ProfileService,
    connections::{
        RdpLaunchService,
        management::{
            HostAuthenticationMode, HostDocumentRevision, HostDraft, HostGroup,
            HostGroupDeletionReceipt, HostGroupDraft, HostGroupSnapshot, HostManagementRepository,
            HostManagementService, HostRouteSettings, HostSftpOptions, HostTerminalOptions,
            ManagedHost, RdpClientMode, RdpDisplayOptions, RdpSharedFolder,
        },
    },
    plugins::PluginRegistry,
    preferences::{
        DefaultLocalShellProvider, ProfileDraft, ProfileRepository, ProfileRevision,
        VersionedProfile,
    },
};
use kerminal_domain::{
    connections::{HostEndpoint, RemoteProtocol},
    identity::HostId,
    preferences::{ConfigRevision, ConfigurationMode, ConfigurationRecoveryState, TerminalProfile},
    sessions::LocalSessionTarget,
};
use tokio::{
    runtime::{Builder, Runtime},
    sync::Semaphore,
};
use tokio_util::sync::CancellationToken;

use super::{ConnectionsEditorKind, ConnectionsPanel, HostEditorSection};

type PortFuture<'a, T> = Pin<Box<dyn Future<Output = AppResult<T>> + Send + 'a>>;

/// The directory only provides a memory snapshot; any write operations immediately cause the test to fail, preventing the regression from secretly using the save path.
struct ReadOnlyHostDirectory {
    rows: Vec<ManagedHost>,
    groups: Vec<HostGroup>,
}

impl HostManagementRepository for ReadOnlyHostDirectory {
    /// The test did not save the authorization, so attempting to access the gate is simply an error.
    /// @author kongweiguang
    fn ensure_host_writable<'a, 'f>(&'a self) -> PortFuture<'f, ()>
    where
        'a: 'f,
        Self: 'f,
    {
        panic!("关闭表单不应请求主机写门禁")
    }

    /// The production constructor will automatically reload, and return to the fixed memory directory to retain this actual path.
    /// @author kongweiguang
    fn list_hosts<'a, 'f>(&'a self) -> PortFuture<'f, std::sync::Arc<[ManagedHost]>>
    where
        'a: 'f,
        Self: 'f,
    {
        Box::pin(async { Ok(std::sync::Arc::from(self.rows.clone())) })
    }

    /// Even when editing an existing host, only the test snapshot is read, and the actual configuration root is not parsed.
    /// @author kongweiguang
    fn load_host<'a, 'b, 'f>(&'a self, id: &'b HostId) -> PortFuture<'f, Option<ManagedHost>>
    where
        'a: 'f,
        'b: 'f,
        Self: 'f,
    {
        Box::pin(async move { Ok(self.rows.iter().find(|host| &host.id == id).cloned()) })
    }

    /// It is prohibited to use this option to reset the form back to its initial state, in order to avoid situations where test results may mask underlying defects in the system’s logic.
    /// @author kongweiguang
    fn save_host<'a, 'f>(
        &'a self,
        _: HostId,
        _: HostDraft,
        _: Option<ConfigRevision>,
    ) -> PortFuture<'f, ManagedHost>
    where
        'a: 'f,
        Self: 'f,
    {
        panic!("关闭表单不应保存主机")
    }

    /// The test will only discard unsaved drafts, and does not allow the host to be deleted.
    /// @author kongweiguang
    fn delete_host<'a, 'b, 'c, 'f>(
        &'a self,
        _: &'b HostId,
        _: &'c ConfigRevision,
    ) -> PortFuture<'f, ManagedHost>
    where
        'a: 'f,
        'b: 'f,
        'c: 'f,
        Self: 'f,
    {
        panic!("关闭表单不应删除主机")
    }

    /// The pre-selected groups come from the same production reload snapshot, which helps avoid creating a baseline for HostEditor directly.
    /// @author kongweiguang
    fn load_groups<'a, 'f>(&'a self) -> PortFuture<'f, HostGroupSnapshot>
    where
        'a: 'f,
        Self: 'f,
    {
        Box::pin(async {
            Ok(HostGroupSnapshot {
                groups: self.groups.clone(),
                revision: None,
            })
        })
    }

    /// The results of the group selection should not be written back into the groups.toml file.
    /// @author kongweiguang
    fn save_group<'a, 'f>(
        &'a self,
        _: HostGroupDraft,
        _: Option<ConfigRevision>,
    ) -> PortFuture<'f, HostGroupSnapshot>
    where
        'a: 'f,
        Self: 'f,
    {
        panic!("关闭表单不应保存分组")
    }

    /// Closing the host in a draft state does not automatically trigger any related directory operations.
    /// @author kongweiguang
    fn delete_group_and_reassign<'a, 'f>(
        &'a self,
        _: String,
        _: Option<String>,
        _: ConfigRevision,
        _: Vec<HostDocumentRevision>,
    ) -> PortFuture<'f, HostGroupDeletionReceipt>
    where
        'a: 'f,
        Self: 'f,
    {
        panic!("关闭表单不应删除分组")
    }
}

/// Only the reading of the receipt for the default profile is delayed. During testing, it’s possible to control the order in which asynchronous data is populated and the user’s edits take effect.
struct DelayedProfileDirectory {
    release_default: Arc<Semaphore>,
    selected: Option<(Arc<Mutex<VersionedProfile>>, Arc<Semaphore>)>,
}

impl ProfileRepository for DelayedProfileDirectory {
    /// Retain the actual request status during the process of releasing the semaphore. This prevents the need to manually trigger UI notifications as a substitute for asynchronous processing.
    /// @author kongweiguang
    fn list_profiles<'a, 'f>(&'a self) -> PortFuture<'f, Vec<TerminalProfile>>
    where
        'a: 'f,
        Self: 'f,
    {
        Box::pin(async {
            self.release_default
                .acquire()
                .await
                .expect("测试回执门禁保持打开")
                .forget();
            Ok(vec![default_profile()])
        })
    }

    /// You can also choose to provide the same memory profile, or access the shared real-test repository by ID.
    /// @author kongweiguang
    fn list_versioned_profiles<'a, 'f>(&'a self) -> PortFuture<'f, Vec<VersionedProfile>>
    where
        'a: 'f,
        Self: 'f,
    {
        Box::pin(async {
            Ok(self
                .selected
                .as_ref()
                .map(|(profile, _)| vec![profile.lock().unwrap().clone()])
                .unwrap_or_default())
        })
    }

    /// When explicitly selecting the Profile, wait for the test to release before reading the latest value in the storage to verify the late receipt of the gate.
    /// @author kongweiguang
    fn get_profile<'a, 'b, 'f>(&'a self, id: &'b str) -> PortFuture<'f, Option<VersionedProfile>>
    where
        'a: 'f,
        'b: 'f,
        Self: 'f,
    {
        Box::pin(async move {
            let Some((profile, release)) = &self.selected else {
                panic!("未选择 Profile 时不得读取")
            };
            release.acquire().await.expect("Profile gate").forget();
            let current = profile.lock().unwrap().clone();
            Ok((current.profile.id == id).then_some(current))
        })
    }

    /// Neither the receipt generation nor the closure verification should trigger any persistence operations, to avoid implicitly saving data that could mask the dirty state.
    /// @author kongweiguang
    fn save_profile<'a, 'f>(
        &'a self,
        _: ProfileDraft,
        _: Option<ConfigRevision>,
    ) -> PortFuture<'f, VersionedProfile>
    where
        'a: 'f,
        Self: 'f,
    {
        panic!("本地表单关闭回归不得保存 Profile")
    }

    /// Deleting drafts without saving them will also delete the disk configuration.
    /// @author kongweiguang
    fn delete_profile<'a, 'b, 'f>(&'a self, _: &'b str, _: ConfigRevision) -> PortFuture<'f, bool>
    where
        'a: 'f,
        'b: 'f,
        Self: 'f,
    {
        panic!("本地表单关闭回归不得删除 Profile")
    }

    /// The default value is pre-set as a read-only option. There is no permission to change the default configuration.
    /// @author kongweiguang
    fn set_default_profile<'a, 'b, 'f>(
        &'a self,
        _: &'b str,
        _: Vec<ProfileRevision>,
    ) -> PortFuture<'f, VersionedProfile>
    where
        'a: 'f,
        'b: 'f,
        Self: 'f,
    {
        panic!("本地表单关闭回归不得切换默认 Profile")
    }
}

struct NoPlatformShellFallback;

impl DefaultLocalShellProvider for NoPlatformShellFallback {
    /// The default Profile in memory already includes all necessary information. No fallback to the OS environment is required during testing.
    /// @author kongweiguang
    fn resolve_default(&self) -> AppResult<LocalSessionTarget> {
        panic!("默认 Profile 回归不得探测系统 Shell")
    }
}

/// Returns the fictional path and values from non-secret environments. Only verification is performed during the execution phase; no actual programs are run, nor directories are read.
/// @author kongweiguang
fn default_profile() -> TerminalProfile {
    TerminalProfile {
        id: "fixture-default".into(),
        name: "默认终端".into(),
        shell: "C:\\fixture\\pwsh.exe".into(),
        args: vec!["-NoLogo".into()],
        cwd: Some("C:\\fixture".into()),
        env: BTreeMap::from([("FIXTURE".into(), "profile".into())]),
        is_default: true,
        sidebar_group_id: None,
        sort_order: 0,
        created_at: "1".into(),
        updated_at: "1".into(),
    }
}

/// The default settings are explained using the full application service. Semaphores only affect the timing of storage operations, without attempting to simulate UI interactions.
/// @author kongweiguang
fn delayed_profiles() -> (ProfileService, Arc<Semaphore>) {
    let release_default = Arc::new(Semaphore::new(0));
    let service = ProfileService::new(
        Arc::new(DelayedProfileDirectory {
            release_default: release_default.clone(),
            selected: None,
        }),
        Arc::new(NoPlatformShellFallback),
    );
    (service, release_default)
}

/// Real panel fixtures are shared within the connection module. Isolated runtime drivers are used for reload operations, and user directories are not read at all.
/// @author kongweiguang
pub(in crate::features::connections) fn fixture(
    app: &mut TestAppContext,
    rows: Vec<ManagedHost>,
    groups: Vec<HostGroup>,
) -> (Runtime, Entity<ConnectionsPanel>, &mut VisualTestContext) {
    fixture_with_profiles(app, rows, groups, None)
}

/// It is optional to inject the local ProfileService. The remote and local instances still share the same production panel and isolated runtime environment.
/// @author kongweiguang
fn fixture_with_profiles(
    app: &mut TestAppContext,
    rows: Vec<ManagedHost>,
    groups: Vec<HostGroup>,
    profiles: Option<ProfileService>,
) -> (Runtime, Entity<ConnectionsPanel>, &mut VisualTestContext) {
    fixture_with_services_and_profiles(app, rows, groups, None, None, profiles)
}

/// It is necessary to freeze the plugin configuration so that the same production panel assembly
/// can be reused when enabling views or RDP clients. This avoids the need to create a separate
/// initialization path for testing, thereby bypassing the default values set by the constructor.
///
/// @author kongweiguang
pub(in crate::features::connections) fn fixture_with_services(
    app: &mut TestAppContext,
    rows: Vec<ManagedHost>,
    groups: Vec<HostGroup>,
    plugins: Option<Arc<PluginRegistry>>,
    rdp: Option<Arc<RdpLaunchService>>,
) -> (Runtime, Entity<ConnectionsPanel>, &mut VisualTestContext) {
    fixture_with_services_and_profiles(app, rows, groups, plugins, rdp, None)
}

/// When it’s necessary to test the display of saved passwords and private keys, inject the read-only credential resolver into the same production panel.
/// @author kongweiguang
pub(in crate::features::connections) fn fixture_with_credential_resolver(
    app: &mut TestAppContext,
    rows: Vec<ManagedHost>,
    groups: Vec<HostGroup>,
    resolver: Arc<dyn kerminal_application::connections::CredentialResolver>,
) -> (Runtime, Entity<ConnectionsPanel>, &mut VisualTestContext) {
    fixture_with_services_profiles_and_resolver(app, rows, groups, None, None, None, Some(resolver))
}

fn fixture_with_services_and_profiles(
    app: &mut TestAppContext,
    rows: Vec<ManagedHost>,
    groups: Vec<HostGroup>,
    plugins: Option<Arc<PluginRegistry>>,
    rdp: Option<Arc<RdpLaunchService>>,
    profiles: Option<ProfileService>,
) -> (Runtime, Entity<ConnectionsPanel>, &mut VisualTestContext) {
    fixture_with_services_profiles_and_resolver(app, rows, groups, plugins, rdp, profiles, None)
}

fn fixture_with_services_profiles_and_resolver(
    app: &mut TestAppContext,
    rows: Vec<ManagedHost>,
    groups: Vec<HostGroup>,
    plugins: Option<Arc<PluginRegistry>>,
    rdp: Option<Arc<RdpLaunchService>>,
    profiles: Option<ProfileService>,
    resolver: Option<Arc<dyn kerminal_application::connections::CredentialResolver>>,
) -> (Runtime, Entity<ConnectionsPanel>, &mut VisualTestContext) {
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let hosts = HostManagementService::new(Arc::new(ReadOnlyHostDirectory { rows, groups }));
    let hosts = match plugins {
        Some(plugins) => hosts.with_plugins(plugins),
        None => hosts,
    };
    let hosts = match resolver {
        Some(resolver) => hosts.with_local_environment_resolver(resolver),
        None => hosts,
    };
    app.update(|app| {
        crate::init(app);
        app.set_reduce_motion(true);
    });
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let panel = cx.new(|cx| {
            let panel = ConnectionsPanel::new(
                hosts,
                rdp,
                executor,
                ConfigurationRecoveryState {
                    mode: ConfigurationMode::ReadWrite,
                    issues: Vec::new(),
                },
                window,
                cx,
            );
            if let Some(profiles) = profiles {
                panel.with_profiles(profiles, cx)
            } else {
                panel
            }
        });
        *mounted.borrow_mut() = Some(panel.clone());
        gpui_kit::base::Root::new(panel, window, cx)
    });
    let panel = slot.borrow_mut().take().expect("生产连接面板已挂载");
    pump_runtime(&runtime, visual);
    visual.update(|_, app| {
        assert!(!panel.read(app).loading, "生产目录 reload 必须完成");
        assert!(
            !panel.read(app).local_hosts.loading,
            "本地目录 reload 必须完成"
        );
        assert!(panel.read(app).status.is_none());
    });
    (runtime, panel, visual)
}

/// Alternately deactivating both GPUI and Tokio instant messaging services. Only when explicitly requested during testing will default notifications be displayed on the UI.
/// @author kongweiguang
fn pump_runtime(runtime: &Runtime, visual: &mut VisualTestContext) {
    for _ in 0..3 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    draw(visual);
}

/// The initial values entered for the controls may take some time to be applied. It is recommended to wait for two frames before deciding whether to close the results.
/// @author kongweiguang
fn draw(visual: &mut VisualTestContext) {
    visual.run_until_parked();
    visual.update(|window, app| window.draw(app).clear(app));
    visual.update(|window, app| window.draw(app).clear(app));
    visual.run_until_parked();
}

/// The tests within the connection module are carried out using actions defined in the production panel. This prevents misjudgments due to copying of state logic.
/// @author kongweiguang
pub(in crate::features::connections) fn update_panel(
    panel: &Entity<ConnectionsPanel>,
    visual: &mut VisualTestContext,
    action: impl FnOnce(&mut ConnectionsPanel, &mut Window, &mut Context<ConnectionsPanel>),
) {
    visual.update(|window, app| panel.update(app, |panel, cx| action(panel, window, cx)));
    draw(visual);
}

/// By effectively disabling the owner assertion, the entire unified editor is cleared, rather than just the underlying comparison function.
/// @author kongweiguang
fn close_clean_editor(panel: &Entity<ConnectionsPanel>, visual: &mut VisualTestContext) {
    update_panel(panel, visual, |panel, window, cx| {
        panel.cancel_editor(window, cx)
    });
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert!(panel.editor.is_none(), "未修改表单应直接关闭");
        assert!(panel.local_hosts.editor.is_none(), "本地草稿应同步关闭");
        assert!(!panel.pending_editor_discard, "未修改表单不应弹丢弃确认");
        assert!(!panel.editor_open());
        assert_eq!(panel.active_editor_kind, None);
    });
}

/// The SSH copy of SFTP must be a fresh, clean draft. It should be reused without modifying the source host or causing any changes to the data being saved.
/// @author kongweiguang
#[gpui_kit::test]
fn duplicate_sftp_as_ssh_preserves_endpoint_without_modifying_source(app: &mut TestAppContext) {
    let mut source = existing_host();
    source.protocol = RemoteProtocol::Sftp;
    let id = source.id.clone();
    let (_runtime, panel, visual) = fixture(app, vec![source.clone()], Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.duplicate_saved_host_as_ssh(&id, window, cx);
    });
    visual.update(|_, app| {
        let panel = panel.read(app);
        let editor = panel.editor.as_ref().expect("SSH copy editor");
        assert_eq!(editor.protocol, RemoteProtocol::Ssh);
        assert!(
            editor.original.is_none(),
            "the copy must not own source credentials or revision"
        );
        assert_eq!(
            editor.inputs.host.read(app).value().as_str(),
            source.endpoint.host
        );
        assert_eq!(
            editor.inputs.port.read(app).value().as_str(),
            source.endpoint.port.to_string()
        );
        assert_eq!(panel.rows[0].protocol, RemoteProtocol::Sftp);
    });
    close_clean_editor(&panel, visual);
    update_panel(&panel, visual, |panel, window, cx| {
        panel.duplicate_saved_host(&id, window, cx);
    });
    visual.update(|_, app| {
        assert_eq!(
            panel.read(app).editor.as_ref().unwrap().protocol,
            RemoteProtocol::Sftp
        )
    });
    close_clean_editor(&panel, visual);
}

/// The actual form description for the built-in RDP should describe the workspace and how credentials are saved. It also should indicate any changes that occur after switching between modes.
#[gpui_kit::test]
fn connections_rdp_client_mode_helper_matches_selected_mode(app: &mut TestAppContext) {
    use gpui_kit::ElementId;
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.create_host_with_protocol(RemoteProtocol::Rdp, window, cx);
    });
    let helper = |visual: &mut VisualTestContext| {
        visual.update(|window, _| {
            let id: ElementId = "rdp-client-mode-helper".into();
            gpui_kit::base::test_support::find(window, &[], &id)
                .expect("client mode helper")
                .label()
                .expect("accessible helper")
                .to_owned()
        })
    };
    assert_eq!(
        helper(visual),
        crate::locale::text(
            "在工作区标签页内直接连接远程桌面，自动复用保存的密码，支持跨平台。",
            "Open remote desktop inside a workspace tab with saved credentials across platforms.",
        )
        .as_ref()
    );
    update_panel(&panel, visual, |panel, _, cx| {
        panel.editor.as_mut().unwrap().rdp_client_mode = RdpClientMode::External;
        cx.notify();
    });
    assert_eq!(
        helper(visual),
        crate::locale::text(
            "通过系统远程桌面客户端连接。",
            "Connect with a system remote desktop client.",
        )
        .as_ref()
    );
}

/// RDP replicas must retain access to clients and shared directories, even after the source host or credentials are no longer available.
/// @author kongweiguang
#[gpui_kit::test]
fn connections_rdp_duplicate_preserves_display_options(app: &mut TestAppContext) {
    let mut source = existing_host();
    source.protocol = RemoteProtocol::Rdp;
    source.endpoint.port = 3389;
    source.authentication = None;
    source.rdp_display.client_mode = RdpClientMode::Embedded;
    source.rdp_display.fullscreen = true;
    source.rdp_display.width = Some(1440);
    source.rdp_display.height = Some(900);
    source.rdp_display.shared_folders = vec![RdpSharedFolder {
        name: "Docs".into(),
        path: std::env::current_dir().expect("absolute path"),
        read_only: true,
    }];
    let id = source.id.clone();
    let (_runtime, panel, visual) = fixture(app, vec![source.clone()], Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.duplicate_saved_host(&id, window, cx);
    });
    update_panel(&panel, visual, |panel, _, cx| {
        let editor = panel.editor.as_ref().expect("copy editor");
        assert!(editor.original.is_none());
        assert_eq!(
            editor.to_draft(&[], cx).expect("RDP draft").rdp_display,
            source.rdp_display
        );
    });
}

/// After switching to the new draft protocol, the RDP mode and selected directory will be retained. If the directory selection is canceled or the receipt expires, the draft cannot be overwritten.
/// @author kongweiguang
#[gpui_kit::test]
fn connections_rdp_picker_and_protocol_draft(app: &mut TestAppContext) {
    use super::HostFilePickerTarget;
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.create_host_with_protocol(RemoteProtocol::Rdp, window, cx);
    });
    update_panel(&panel, visual, |panel, window, cx| {
        assert_eq!(
            panel.editor.as_ref().unwrap().rdp_client_mode,
            RdpClientMode::Embedded
        );
        let generation = panel
            .request_host_file_picker(HostFilePickerTarget::RdpSharedFolder, cx)
            .expect("picker");
        assert!(panel.set_host_file_path(
            generation,
            HostFilePickerTarget::RdpSharedFolder,
            None,
            window,
            cx
        ));
        assert!(panel.editor.as_ref().unwrap().rdp_shared_folders.is_empty());
        let generation = panel
            .request_host_file_picker(HostFilePickerTarget::RdpSharedFolder, cx)
            .expect("picker");
        let path = std::env::current_dir().expect("absolute path");
        assert!(panel.set_host_file_path(
            generation,
            HostFilePickerTarget::RdpSharedFolder,
            Some(path.clone()),
            window,
            cx
        ));
        assert_eq!(
            panel.editor.as_ref().unwrap().rdp_shared_folders[0].path,
            path
        );
        assert!(!panel.set_host_file_path(
            generation,
            HostFilePickerTarget::RdpSharedFolder,
            Some(path),
            window,
            cx
        ));
        assert!(panel.editor.as_ref().unwrap().is_dirty(cx));
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.activate_remote_protocol(RemoteProtocol::Ssh, window, cx);
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.activate_remote_protocol(RemoteProtocol::Rdp, window, cx);
    });
    visual.update(|_, app| {
        let editor = panel.read(app).editor.as_ref().unwrap();
        assert_eq!(editor.rdp_client_mode, RdpClientMode::Embedded);
        assert_eq!(editor.rdp_shared_folders.len(), 1);
    });
}

/// External clients only accept projects that are not hidden or illegal. However, drafts are still retained when returning to the built-in mode.
/// @author kongweiguang
#[gpui_kit::test]
fn connections_rdp_external_ignores_invalid_hidden_folder_draft(app: &mut TestAppContext) {
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.create_host_with_protocol(RemoteProtocol::Rdp, window, cx);
    });
    update_panel(&panel, visual, |panel, _, cx| {
        let editor = panel.editor.as_mut().expect("RDP editor");
        editor.rdp_shared_folders.push(RdpSharedFolder {
            name: "invalid/name".into(),
            path: "relative".into(),
            read_only: false,
        });
        editor.rdp_client_mode = RdpClientMode::External;
        let draft = editor.to_draft(&[], cx).expect("external save projection");
        assert!(draft.rdp_display.shared_folders.is_empty());
        assert!(draft.rdp_display.validate().is_ok());
        editor.rdp_client_mode = RdpClientMode::Embedded;
        assert_eq!(editor.rdp_shared_folders.len(), 1);
    });
}

/// By clicking on the control's name, users can select options such as “Single Selection”, “Read-Only”, or “Remove”. This allows them to confirm the controlled state and disable any detection mechanisms.
/// @author kongweiguang
#[gpui_kit::test]
fn connections_rdp_controls_update_draft_and_reset_probe(app: &mut TestAppContext) {
    use super::HostFilePickerTarget;
    use kerminal_application::connections::probe::{
        ConnectionProbeOutcome, ProbeVerificationLevel,
    };

    /// Use real control semantics to locate the target when clicking, avoiding guessing the layout based on fixed pixels.
    fn click_label(visual: &mut VisualTestContext, label: gpui_kit::SharedString) {
        let bounds = visual.update(|window, _| {
            gpui_kit::base::test_support::snapshots(window)
                .into_iter()
                .find(|item| item.label() == Some(label.as_ref()))
                .expect("accessible control")
                .bounds()
        });
        visual.simulate_click(bounds.center(), Default::default());
        draw(visual);
    }
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    visual.simulate_resize(gpui_kit::size(gpui_kit::px(1200.), gpui_kit::px(1200.)));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.create_host_with_protocol(RemoteProtocol::Rdp, window, cx);
        panel.probe_outcome = Some(ConnectionProbeOutcome::Verified(
            ProbeVerificationLevel::TelnetTransportConnected,
        ));
    });
    click_label(visual, crate::locale::text("外部客户端", "External client"));
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert_eq!(
            panel.editor.as_ref().unwrap().rdp_client_mode,
            RdpClientMode::External
        );
        assert!(panel.probe_outcome.is_none());
    });
    click_label(visual, crate::locale::text("内置客户端", "Built-in client"));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.select_editor_section(HostEditorSection::Display, window, cx);
        let generation = panel
            .request_host_file_picker(HostFilePickerTarget::RdpSharedFolder, cx)
            .expect("picker");
        let path = std::env::current_dir().expect("absolute path");
        assert!(panel.set_host_file_path(
            generation,
            HostFilePickerTarget::RdpSharedFolder,
            Some(path),
            window,
            cx
        ));
    });
    let name = visual.update(|_, app| {
        panel.read(app).editor.as_ref().unwrap().rdp_shared_folders[0]
            .name
            .clone()
    });
    click_label(
        visual,
        crate::locale::text(format!("{name} 只读"), format!("{name} read-only")),
    );
    visual.update(|_, app| {
        assert!(panel.read(app).editor.as_ref().unwrap().rdp_shared_folders[0].read_only)
    });
    click_label(
        visual,
        crate::locale::text(format!("移除 {name}"), format!("Remove {name}")),
    );
    visual.update(|_, app| {
        assert!(
            panel
                .read(app)
                .editor
                .as_ref()
                .unwrap()
                .rdp_shared_folders
                .is_empty()
        )
    });
}

/// The five newly created protocols can be closed directly after their initialization is complete in the actual input controls.
/// @author kongweiguang
#[gpui_kit::test]
fn untouched_remote_editors_close_without_discard_after_frames(app: &mut TestAppContext) {
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    for protocol in [
        RemoteProtocol::Ssh,
        RemoteProtocol::Sftp,
        RemoteProtocol::Telnet,
        RemoteProtocol::Rdp,
        RemoteProtocol::Serial,
    ] {
        update_panel(&panel, visual, |panel, window, cx| {
            panel.create_host_with_protocol(protocol, window, cx);
        });
        visual.update(|_, app| {
            assert_eq!(panel.read(app).editor.as_ref().unwrap().protocol, protocol)
        });
        close_clean_editor(&panel, visual);
    }
}

/// Remote protocol switching, partition navigation, and group entry selection all belong to initial or default settings, and do not require modification by the user.
/// @author kongweiguang
#[gpui_kit::test]
fn untouched_protocol_navigation_and_group_preselection_stay_clean(app: &mut TestAppContext) {
    let group = HostGroup {
        id: "fixture-group".into(),
        name: "测试分组".into(),
        sort_order: 0,
        created_at: "1".into(),
        updated_at: "1".into(),
    };
    let (_runtime, panel, visual) = fixture(app, Vec::new(), vec![group]);
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host_in_group(Some("fixture-group"), window, cx);
    });
    for protocol in [
        RemoteProtocol::Sftp,
        RemoteProtocol::Rdp,
        RemoteProtocol::Serial,
        RemoteProtocol::Telnet,
        RemoteProtocol::Ssh,
    ] {
        update_panel(&panel, visual, |panel, window, cx| {
            panel.activate_remote_protocol(protocol, window, cx);
        });
        for section in HostEditorSection::for_protocol(protocol) {
            update_panel(&panel, visual, |panel, window, cx| {
                panel.select_editor_section(*section, window, cx)
            });
        }
    }
    visual.update(|_, app| {
        assert_eq!(
            panel
                .read(app)
                .editor
                .as_ref()
                .unwrap()
                .selected_group
                .as_deref(),
            Some("fixture-group")
        );
    });
    close_clean_editor(&panel, visual);
}

/// For the “Create New Host” option, the default grouping used is based on the group selected
/// previously. If you create a new host from an individual row (including those that are not part
/// of any group), the selection will be based on the desired target. Both options default to clean
/// states; therefore, no confirmation dialog will appear when deciding whether to discard the newly
/// created host.
/// @author kongweiguang
#[gpui_kit::test]
fn new_host_defaults_to_last_explicitly_selected_group(app: &mut TestAppContext) {
    let group = HostGroup {
        id: "fixture-group".into(),
        name: "测试分组".into(),
        sort_order: 0,
        created_at: "1".into(),
        updated_at: "1".into(),
    };
    let (_runtime, panel, visual) = fixture(app, Vec::new(), vec![group]);

    // The first time a new item is created, there are no previous selections, and it remains ungrouped. The ungrouped target is still displayed at the bottom level of the left column.
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host(window, cx);
    });
    visual.update(|_, app| {
        assert_eq!(
            panel.read(app).editor.as_ref().unwrap().selected_group,
            None
        );
    });
    close_clean_editor(&panel, visual);

    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host_in_group(Some("fixture-group"), window, cx);
    });
    close_clean_editor(&panel, visual);

    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host(window, cx);
    });
    visual.update(|_, app| {
        assert_eq!(
            panel
                .read(app)
                .editor
                .as_ref()
                .unwrap()
                .selected_group
                .as_deref(),
            Some("fixture-group")
        );
    });
    close_clean_editor(&panel, visual);

    // The specific actions will be determined based on whether they match the target criteria. Rows that were not grouped cannot be modified by the group selected in the previous step.
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host_in_group(None, window, cx);
    });
    visual.update(|_, app| {
        assert_eq!(
            panel.read(app).editor.as_ref().unwrap().selected_group,
            None
        );
    });
    close_clean_editor(&panel, visual);

    // Not grouping also constitutes an explicit choice. In this case, the background entry will follow the same policy as without grouping, rather than returning to the earlier grouped state.
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host(window, cx);
    });
    visual.update(|_, app| {
        assert_eq!(
            panel.read(app).editor.as_ref().unwrap().selected_group,
            None
        );
    });
    close_clean_editor(&panel, visual);
}

/// Names and labels can share the same controls across different protocols. After restoring the original values, any residual marks related to old protocols must be removed.
/// @author kongweiguang
#[gpui_kit::test]
fn shared_inputs_reverted_after_protocol_switch_close_without_discard(app: &mut TestAppContext) {
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    for change_tags in [false, true] {
        update_panel(&panel, visual, |panel, window, cx| {
            panel.begin_create_host(window, cx);
            let inputs = &panel.editor.as_ref().unwrap().inputs;
            let input = if change_tags {
                &inputs.tags
            } else {
                &inputs.name
            };
            input.update(cx, |input, cx| input.replace_all("临时值", window, cx));
        });
        update_panel(&panel, visual, |panel, window, cx| {
            panel.activate_remote_protocol(RemoteProtocol::Rdp, window, cx);
        });
        update_panel(&panel, visual, |panel, window, cx| {
            let inputs = &panel.editor.as_ref().unwrap().inputs;
            let input = if change_tags {
                &inputs.tags
            } else {
                &inputs.name
            };
            input.update(cx, |input, cx| input.replace_all("", window, cx));
        });
        close_clean_editor(&panel, visual);
    }
}

/// The default values for authentication and group restoration are reversible edits. The comparison should reflect the final result, rather than the number of interactions involved.
/// @author kongweiguang
#[gpui_kit::test]
fn reverted_authentication_and_group_close_without_discard(app: &mut TestAppContext) {
    let group = HostGroup {
        id: "fixture-group".into(),
        name: "测试分组".into(),
        sort_order: 0,
        created_at: "1".into(),
        updated_at: "1".into(),
    };
    let (_runtime, panel, visual) = fixture(app, Vec::new(), vec![group]);
    for field in 0..2 {
        update_panel(&panel, visual, |panel, window, cx| {
            panel.begin_create_host(window, cx)
        });
        update_panel(&panel, visual, |panel, window, cx| match field {
            0 => panel.set_authentication_mode(HostAuthenticationMode::Agent, window, cx),
            _ => panel.select_editor_group(Some("fixture-group".into()), cx),
        });
        update_panel(&panel, visual, |panel, window, cx| match field {
            0 => panel.set_authentication_mode(HostAuthenticationMode::Password, window, cx),
            _ => panel.select_editor_group(None, cx),
        });
        close_clean_editor(&panel, visual);
    }
}

/// The existing configuration includes both advanced settings and multiple lines of remarks. This ensures that the displayed baseline data comes from real inputs, rather than being empty or artificially created.
/// @author kongweiguang
fn existing_host() -> ManagedHost {
    ManagedHost {
        id: HostId::new(),
        group_id: None,
        name: "已保存主机".into(),
        note: Some("第一行\n第二行".into()),
        protocol: RemoteProtocol::Ssh,
        endpoint: HostEndpoint {
            host: "fixture.example.test".into(),
            port: 2222,
            username: "tester".into(),
        },
        authentication: None,
        authentication_mode: HostAuthenticationMode::Agent,
        rdp_password: None,
        route: HostRouteSettings::default(),
        serial: None,
        tags: vec!["fixture".into()],
        sort_order: 10,
        connect_timeout_ms: 12_000,
        keepalive_interval_ms: Some(30_000),
        terminal_options: HostTerminalOptions::default(),
        sftp_options: HostSftpOptions::default(),
        rdp_display: RdpDisplayOptions::default(),
        created_at: "1".into(),
        updated_at: "2".into(),
        revision: ConfigRevision::from_sha256("fixture-revision".into()),
    }
}

struct BuiltinProviderTestCodec;

impl kerminal_application::connections::host_types::HostConfigurationCodec
    for BuiltinProviderTestCodec
{
    /// This test only verifies the execution of tasks, without converting or persisting configurations.
    fn decode(&self, _: u32, value: &toml::Value) -> AppResult<toml::Value> {
        Ok(value.clone())
    }

    /// Maintain encoding/decoding symmetry to avoid introducing another set of configuration semantics into the test directory.
    fn encode(&self, _: u32, value: &toml::Value) -> AppResult<toml::Value> {
        Ok(value.clone())
    }
}

struct GatedBuiltinProvider {
    calls: std::sync::atomic::AtomicUsize,
    cancellations: std::sync::atomic::AtomicUsize,
    release: Semaphore,
}

#[async_trait::async_trait]
impl kerminal_application::connections::host_types::HostTypeProvider for GatedBuiltinProvider {
    /// The extended host does not belong to this built-in connection regression.
    async fn test(
        &self,
        _: &kerminal_application::connections::host_types::PluginHost,
        _: CancellationToken,
    ) -> AppResult<()> {
        panic!("内置连接不应测试扩展主机")
    }

    /// Extended hosts cannot be accessed through the testing interface.
    async fn open(
        &self,
        _: &kerminal_application::connections::host_types::PluginHost,
        _: CancellationToken,
    ) -> AppResult<kerminal_application::connections::host_types::PluginHostOpenIntent> {
        panic!("内置连接不应打开扩展主机")
    }

    /// Keep the original request in progress to verify the cancellation of the target switch and the reconnection of the container.
    async fn open_builtin(
        &self,
        host: &kerminal_application::connections::host_types::BuiltinHost,
        cancel: CancellationToken,
    ) -> AppResult<kerminal_application::connections::host_types::PluginHostOpenIntent> {
        use kerminal_application::connections::host_types::{
            BuiltinHostOpenIntent, PluginHostOpenIntent,
        };
        use std::sync::atomic::Ordering;
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::select! {
            _ = cancel.cancelled() => {
                self.cancellations.fetch_add(1, Ordering::SeqCst);
                return Err(kerminal_application::AppError::cancelled("测试请求已取消"));
            }
            permit = self.release.acquire() => permit.expect("测试门禁保持打开").forget(),
        }
        Ok(PluginHostOpenIntent::Builtin(BuiltinHostOpenIntent {
            host_id: host.id().clone(),
            configuration_type: host.configuration_type().to_owned(),
        }))
    }
}

/// The container entrance only performs synchronous host verification before sending connections; the general built-in connections are still provided by the provider and can be canceled when switching targets.
#[gpui_kit::test]
fn container_intent_is_synchronous_and_builtin_provider_cancellation_still_works(
    app: &mut TestAppContext,
) {
    use kerminal_application::connections::host_types::{
        HostConfigurationCatalog, HostConfigurationType, PluginHostService,
    };
    use std::sync::atomic::Ordering;

    let host = existing_host();
    let id = host.id.clone();
    let provider = Arc::new(GatedBuiltinProvider {
        calls: std::sync::atomic::AtomicUsize::new(0),
        cancellations: std::sync::atomic::AtomicUsize::new(0),
        release: Semaphore::new(0),
    });
    let entry = HostConfigurationType::new("kerminal", "ssh", Arc::new(BuiltinProviderTestCodec))
        .expect("合法测试类型")
        .with_provider(provider.clone());
    let catalog = Arc::new(HostConfigurationCatalog::new([entry]).expect("测试目录"));
    let (runtime, panel, visual) = fixture(app, vec![host], Vec::new());
    update_panel(&panel, visual, |panel, _, cx| {
        panel.plugin_hosts = Some(PluginHostService::new(panel.hosts.clone(), catalog));
        assert!(panel.request_connect_host_for_container(&id, "first".to_owned(), cx));
        assert!(panel.sidebar_container_intent_is_current("first"));
    });
    pump_runtime(&runtime, visual);
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        0,
        "容器请求不再等待提供方预检"
    );
    update_panel(&panel, visual, |panel, _, cx| {
        panel.select_host(HostId::new(), cx);
    });
    visual.update(|_, app| {
        assert!(!panel.read(app).sidebar_container_intent_is_current("first"));
    });

    update_panel(&panel, visual, |panel, _, cx| {
        panel.select_host(id.clone(), cx);
        panel.connect_selected(false, cx);
    });
    pump_runtime(&runtime, visual);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    update_panel(&panel, visual, |panel, _, cx| {
        panel.select_host(HostId::new(), cx);
    });
    pump_runtime(&runtime, visual);
    assert_eq!(provider.cancellations.load(Ordering::SeqCst), 1);
}

/// If the configuration remains unchanged, or if the fields are reset to their original values, both options must be disabled, and a confirmation message for discarding the changes should not be displayed.
/// @author kongweiguang
#[gpui_kit::test]
fn saved_host_and_reverted_input_close_without_discard(app: &mut TestAppContext) {
    let host = existing_host();
    let id = host.id.clone();
    let (_runtime, panel, visual) = fixture(app, vec![host], Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.edit_host(&id, window, cx)
    });
    close_clean_editor(&panel, visual);
    update_panel(&panel, visual, |panel, window, cx| {
        panel.edit_host(&id, window, cx)
    });
    for value in ["临时修改", "已保存主机"] {
        update_panel(&panel, visual, |panel, window, cx| {
            panel
                .editor
                .as_ref()
                .unwrap()
                .inputs
                .name
                .update(cx, |input, cx| {
                    input.replace_all(value, window, cx);
                });
        });
    }
    close_clean_editor(&panel, visual);
}

/// The actual changes to the hidden protocol still need to be intercepted and disabled. Canceling the confirmation will retain the entity and secrets, while confirming will clear all cached secrets.
/// @author kongweiguang
#[gpui_kit::test]
fn hidden_dirty_protocol_requires_discard_and_preserves_cancelled_draft(app: &mut TestAppContext) {
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host(window, cx);
        let inputs = &panel.editor.as_ref().unwrap().inputs;
        inputs
            .name
            .update(cx, |input, cx| input.replace_all("未保存 SSH", window, cx));
        inputs.secret.update(cx, |input, cx| {
            input.replace_all("fixture-secret", window, cx)
        });
    });
    let (name, secret) = visual.update(|_, app| {
        let editor = panel.read(app).editor.as_ref().unwrap();
        (editor.inputs.name.clone(), editor.inputs.secret.clone())
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.activate_remote_protocol(RemoteProtocol::Rdp, window, cx);
        panel.cancel_editor(window, cx);
    });
    visual.update(|_, app| {
        assert!(panel.read(app).pending_editor_discard);
        assert!(panel.read(app).editor.is_some());
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.keep_editor_open(window, cx)
    });
    visual.update(|_, app| {
        assert!(!panel.read(app).pending_editor_discard);
        assert_eq!(
            panel.read(app).active_editor_kind,
            Some(ConnectionsEditorKind::Remote)
        );
        assert_eq!(name.read(app).value().as_str(), "未保存 SSH");
        assert!(!secret.read(app).value().is_empty());
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.cancel_editor(window, cx)
    });
    visual.update(|_, app| assert!(panel.read(app).pending_editor_discard));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.confirm_discard_editor(window, cx)
    });
    visual.update(|_, app| {
        assert!(panel.read(app).editor.is_none());
        assert!(!panel.read(app).pending_editor_discard);
        assert!(!panel.read(app).editor_open());
        assert!(
            secret.read(app).value().is_empty(),
            "隐藏协议秘密应在确认丢弃后清理"
        );
    });
}

/// If the local draft is not filled in, the process can be terminated immediately. If navigation between Local/Remote modes occurs, the same draft will be retained, and no modifications will be made.
/// @author kongweiguang
#[gpui_kit::test]
fn untouched_local_and_local_remote_roundtrip_close_without_discard(app: &mut TestAppContext) {
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_local_host(None, window, cx);
    });
    close_clean_editor(&panel, visual);

    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_local_host(None, window, cx);
    });
    let profile_id = visual.update(|_, app| {
        panel
            .read(app)
            .local_hosts
            .editor
            .as_ref()
            .unwrap()
            .profile_id
            .clone()
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.activate_remote_protocol(RemoteProtocol::Sftp, window, cx);
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.activate_local_host_editor(window, cx);
    });
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert_eq!(panel.active_editor_kind, Some(ConnectionsEditorKind::Local));
        assert_eq!(
            panel.local_hosts.editor.as_ref().unwrap().profile_id,
            profile_id
        );
        assert!(!panel.local_host_is_dirty(app));
    });
    close_clean_editor(&panel, visual);
}

/// The name will revert to its original text once it is displayed again. A single “Change” event cannot permanently corrupt the name.
/// @author kongweiguang
#[gpui_kit::test]
fn reverted_local_name_closes_without_discard(app: &mut TestAppContext) {
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_local_host(None, window, cx);
    });
    let original_name = visual.update(|_, app| {
        panel
            .read(app)
            .local_hosts
            .editor
            .as_ref()
            .unwrap()
            .name
            .read(app)
            .value()
            .to_string()
    });
    for value in ["临时本地主机".to_owned(), original_name] {
        update_panel(&panel, visual, |panel, window, cx| {
            panel
                .local_hosts
                .editor
                .as_ref()
                .unwrap()
                .name
                .update(cx, |input, cx| {
                    input.replace_all(value, window, cx);
                });
        });
    }
    close_clean_editor(&panel, visual);
}

/// Local real modifications require confirmation after exiting. Cancel the retention of the environment settings. Confirming this will clear any potential secrets and terminate the draft.
/// @author kongweiguang
#[gpui_kit::test]
fn dirty_local_discard_keeps_then_clears_environment(app: &mut TestAppContext) {
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_local_host(None, window, cx);
        panel
            .local_hosts
            .editor
            .as_ref()
            .unwrap()
            .env
            .update(cx, |input, cx| {
                input.replace_all("FIXTURE_ENV=manual", window, cx);
            });
    });
    let env = visual.update(|_, app| {
        panel
            .read(app)
            .local_hosts
            .editor
            .as_ref()
            .unwrap()
            .env
            .clone()
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.cancel_editor(window, cx)
    });
    visual.update(|_, app| {
        assert!(panel.read(app).pending_editor_discard);
        assert!(panel.read(app).local_hosts.editor.is_some());
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.keep_editor_open(window, cx)
    });
    visual.update(|_, app| {
        assert!(!panel.read(app).pending_editor_discard);
        assert!(panel.read(app).local_host_is_dirty(app));
        assert!(!env.read(app).value().is_empty());
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.cancel_editor(window, cx)
    });
    visual.update(|_, app| assert!(panel.read(app).pending_editor_discard));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.confirm_discard_editor(window, cx)
    });
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert!(panel.local_hosts.editor.is_none());
        assert!(panel.local_hosts.pending_action.is_none());
        assert!(!panel.pending_editor_discard);
        assert!(!panel.editor_open());
        assert!(env.read(app).value().is_empty());
    });
}

/// By default, the profile settings are automatically set to draft status. This option can be disabled if desired. However, if a receipt is generated after the deadline, it will become invalid. Even so, the receipt remains clean and organized after being generated.
/// @author kongweiguang
#[gpui_kit::test]
fn local_default_receipt_keeps_pristine_and_cannot_reopen_closed_editor(app: &mut TestAppContext) {
    let (profiles, release) = delayed_profiles();
    let (runtime, panel, visual) =
        fixture_with_profiles(app, Vec::new(), Vec::new(), Some(profiles));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_local_host(None, window, cx);
    });
    pump_runtime(&runtime, visual);
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert!(
            panel
                .local_hosts
                .editor
                .as_ref()
                .unwrap()
                .shell
                .read(app)
                .value()
                .is_empty()
        );
        assert!(!panel.local_host_is_dirty(app));
    });
    close_clean_editor(&panel, visual);
    release.add_permits(1);
    pump_runtime(&runtime, visual);
    visual.update(|_, app| {
        assert!(
            panel.read(app).local_hosts.editor.is_none(),
            "迟到回执不得重新打开编辑器"
        );
        assert!(!panel.read(app).editor_open());
    });

    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_local_host(None, window, cx);
    });
    release.add_permits(1);
    pump_runtime(&runtime, visual);
    visual.update(|_, app| {
        let panel = panel.read(app);
        let editor = panel.local_hosts.editor.as_ref().unwrap();
        assert_eq!(
            editor.shell.read(app).value().as_str(),
            default_profile().shell
        );
        assert_eq!(editor.cwd.read(app).value().as_str(), "C:\\fixture");
        assert_eq!(editor.args.read(app).value().as_str(), "-NoLogo");
        assert!(!editor.env.read(app).value().is_empty());
        assert!(
            !panel.local_host_is_dirty(app),
            "默认回执必须同步更新干净基线"
        );
    });
    close_clean_editor(&panel, visual);
}

/// The default target response message can only fill in fields that have not been modified. Names, Shells, parameters, and environment variables that are edited during the request process must be retained.
/// @author kongweiguang
#[gpui_kit::test]
fn late_local_defaults_preserve_user_inputs_and_dirty_close_guard(app: &mut TestAppContext) {
    let (profiles, release) = delayed_profiles();
    let (runtime, panel, visual) =
        fixture_with_profiles(app, Vec::new(), Vec::new(), Some(profiles));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_local_host(None, window, cx);
    });
    pump_runtime(&runtime, visual);
    update_panel(&panel, visual, |panel, window, cx| {
        let editor = panel.local_hosts.editor.as_ref().unwrap();
        editor
            .name
            .update(cx, |input, cx| input.replace_all("手动名称", window, cx));
        editor.shell.update(cx, |input, cx| {
            input.replace_all("C:\\manual\\shell.exe", window, cx)
        });
        editor
            .args
            .update(cx, |input, cx| input.replace_all("--manual", window, cx));
        editor.env.update(cx, |input, cx| {
            input.replace_all("FIXTURE_ENV=manual", window, cx)
        });
    });
    release.add_permits(1);
    pump_runtime(&runtime, visual);
    visual.update(|_, app| {
        let panel = panel.read(app);
        let editor = panel.local_hosts.editor.as_ref().unwrap();
        assert_eq!(editor.name.read(app).value().as_str(), "手动名称");
        assert_eq!(
            editor.shell.read(app).value().as_str(),
            "C:\\manual\\shell.exe"
        );
        assert_eq!(editor.args.read(app).value().as_str(), "--manual");
        assert!(editor.env.read(app).value().as_str() == "FIXTURE_ENV=manual");
        assert_eq!(editor.cwd.read(app).value().as_str(), "C:\\fixture");
        assert!(panel.local_host_is_dirty(app));
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.cancel_editor(window, cx)
    });
    visual.update(|_, app| {
        assert!(panel.read(app).pending_editor_discard);
        assert!(panel.read(app).local_hosts.editor.is_some());
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.confirm_discard_editor(window, cx)
    });
    visual.update(|_, app| {
        assert!(panel.read(app).local_hosts.editor.is_none());
        assert!(!panel.read(app).pending_editor_discard);
        assert!(!panel.read(app).editor_open());
    });
}

/// The local host menu only displays the saved profiles. When a click is made, the latest version of the profile is retrieved, and any inputs made during the process are protected.
///
/// @author kongweiguang
#[gpui_kit::test]
fn local_host_picker_applies_latest_shared_profile_without_losing_edits(app: &mut TestAppContext) {
    let release_default = Arc::new(Semaphore::new(0));
    let release_selected = Arc::new(Semaphore::new(0));
    let mut profile = default_profile();
    profile.id = "stored-profile".into();
    profile.name = "Stored Profile".into();
    profile.is_default = false;
    let row = Arc::new(Mutex::new(VersionedProfile {
        profile,
        revision: ConfigRevision::from_sha256("stored-revision".into()),
    }));
    let profiles = ProfileService::new(
        Arc::new(DelayedProfileDirectory {
            release_default: release_default.clone(),
            selected: Some((row.clone(), release_selected.clone())),
        }),
        Arc::new(NoPlatformShellFallback),
    );
    let (runtime, panel, visual) =
        fixture_with_profiles(app, Vec::new(), Vec::new(), Some(profiles));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_local_host(None, window, cx)
    });
    pump_runtime(&runtime, visual);
    let picker = visual.update(|window, _| {
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| {
                node.path()
                    .iter()
                    .any(|id| id == &gpui_kit::ElementId::from("connections-local-profile-picker"))
            })
            .expect("local Profile picker")
            .bounds()
            .center()
    });
    visual.simulate_click(picker, Default::default());
    draw(visual);
    let item = visual.update(|window, _| {
        let items = gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter(|node| node.visible() && node.role() == Some(gpui_kit::Role::MenuItem))
            .collect::<Vec<_>>();
        assert_eq!(items.len(), 1, "菜单只能包含配置中的 Profile");
        assert_eq!(items[0].label(), Some("Stored Profile"));
        items[0].bounds().center()
    });
    visual.simulate_click(item, Default::default());
    draw(visual);
    row.lock().unwrap().profile.shell = "C:\\updated\\pwsh.exe".into();
    update_panel(&panel, visual, |panel, window, cx| {
        panel
            .local_hosts
            .editor
            .as_ref()
            .unwrap()
            .cwd
            .update(cx, |input, cx| {
                input.replace_all("C:\\user-change", window, cx)
            });
    });
    release_selected.add_permits(1);
    pump_runtime(&runtime, visual);
    visual.update(|_, app| {
        let editor = panel.read(app).local_hosts.editor.as_ref().unwrap();
        assert_eq!(
            editor.shell.read(app).value().as_str(),
            "C:\\updated\\pwsh.exe"
        );
        assert_eq!(editor.cwd.read(app).value().as_str(), "C:\\user-change");
        assert_eq!(editor.args.read(app).value().as_str(), "-NoLogo");
        assert_eq!(editor.env.read(app).value().as_str(), "FIXTURE=profile");
    });
    release_default.add_permits(1);
    pump_runtime(&runtime, visual);
    visual.update(|_, app| {
        assert_eq!(
            panel
                .read(app)
                .local_hosts
                .editor
                .as_ref()
                .unwrap()
                .shell
                .read(app)
                .value()
                .as_str(),
            "C:\\updated\\pwsh.exe"
        )
    });
}

#[path = "connections_editor_interactions.rs"]
mod interaction_tests;

/// The container entry will send a connection after the host/protocol verification is passed. Canceling the operation will release the intended connection without leaving any unacceptable old IDs behind.
/// @author kongweiguang
#[gpui_kit::test]
fn sidebar_container_cancel_releases_intent(app: &mut TestAppContext) {
    let host = existing_host();
    let (runtime, panel, visual) = fixture(app, vec![host.clone()], Vec::new());
    update_panel(&panel, visual, |panel, _, cx| {
        assert!(panel.request_connect_host_for_container(&host.id, "container-a".into(), cx));
        assert!(panel.sidebar_container_intent_is_current("container-a"));
        panel.cancel_connection_request(cx);
        assert!(!panel.sidebar_container_intent_is_current("container-a"));
        assert!(!panel.request_connect_host_for_container(&HostId::new(), "missing".into(), cx));
    });
    pump_runtime(&runtime, visual);
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert!(!panel.sidebar_container_intent_is_current("container-a"));
    });
}

#[path = "connections_probe_lifecycle.rs"]
mod probe_lifecycle_tests;

#[path = "connections_protocol_gating.rs"]
mod protocol_gating_tests;

#[path = "connections_editor_scroll.rs"]
mod scroll_tests;
