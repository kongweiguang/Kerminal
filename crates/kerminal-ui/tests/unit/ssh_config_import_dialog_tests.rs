//! SSH Config import options, asynchronous acknowledgment, and handling of unknown results during regression.
//!
//! @author kongweiguang

use std::{
    collections::BTreeSet,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use gpui_kit::{Focusable as _, TestAppContext, component::WindowExt as _};
use kerminal_core::model::{
    connections::{HostEndpoint, RemoteProtocol},
    identity::HostId,
    preferences::ConfigRevision,
};
use kerminal_core::{
    AppError, AppResult,
    connections::{
        SshConfigImportConflict, SshConfigImportEntry, SshConfigImportFailure,
        SshConfigImportPreview, SshConfigImportReport, SshConfigImportService,
        management::{
            HostAuthenticationMode, HostGroup, HostManagementService, HostRouteSettings,
            HostSftpOptions, HostTerminalOptions, ManagedHost, RdpDisplayOptions,
        },
    },
};
use tokio::sync::Semaphore;

use super::super::panel::connections_editor_dirty_tests::{fixture, update_panel};
use super::{Phase, available, merge_selection_after_scan, resolve_import_path, selected_entries};

/// By using non-secret host data, it can be ensured that the alias and endpoint remain unchanged, regardless of any interface modifications.
/// @author kongweiguang
fn entry(name: &str) -> SshConfigImportEntry {
    SshConfigImportEntry {
        name: name.into(),
        endpoint: HostEndpoint {
            host: format!("{name}.example"),
            port: 22,
            username: "alice".into(),
        },
        identity_file: None,
        jump_hosts: Vec::new(),
        forward_agent: false,
        keepalive_interval_ms: Some(kerminal_core::model::connections::DEFAULT_SSH_KEEPALIVE_MS),
    }
}

/// The default configuration path is always determined by the backend system. Ordinary absolute paths will not be replaced with the user’s home directory.
/// @author kongweiguang
#[test]
fn ssh_config_import_default_and_explicit_paths_are_distinct() {
    assert_eq!(resolve_import_path("").expect("default"), None);
    assert_eq!(resolve_import_path("~/.ssh/config").expect("default"), None);
    assert_eq!(
        resolve_import_path("other-config").expect("explicit"),
        Some("other-config".into())
    );
    assert!(resolve_import_path("~other/.ssh/config").is_err());
}

/// Conflict entries will not be mistakenly submitted, even if they have the same name as the selected items.
/// @author kongweiguang
#[test]
fn ssh_config_import_selection_never_includes_conflicts() {
    let preview = SshConfigImportPreview {
        candidates: vec![entry("alpha"), entry("beta")],
        conflicts: vec![SshConfigImportConflict {
            entry: entry("conflict"),
            reason: "exists".into(),
        }],
        skipped: Vec::new(),
    };
    let selection = BTreeSet::from(["beta".to_owned(), "conflict".to_owned()]);
    assert_eq!(selected_entries(&preview, &selection), vec![entry("beta")]);
}

struct TestService {
    calls: Arc<Mutex<Vec<String>>>,
    unknown: bool,
    unknown_id: Option<HostId>,
}

#[async_trait::async_trait]
impl SshConfigImportService for TestService {
    /// The default path is represented by None, to avoid testing the actual SSH files of the host.
    /// @author kongweiguang
    async fn preview(
        &self,
        path: Option<&Path>,
        _existing: &[ManagedHost],
    ) -> AppResult<SshConfigImportPreview> {
        self.calls
            .lock()
            .expect("calls")
            .push(format!("preview:{:?}", path));
        Ok(SshConfigImportPreview {
            candidates: vec![entry("alpha"), entry("beta")],
            conflicts: vec![SshConfigImportConflict {
                entry: entry("conflict"),
                reason: "exists".into(),
            }],
            skipped: Vec::new(),
        })
    }

    /// If the simulation results are unknown, no file will be created. The verification interface will not allow blind playback of the results.
    /// @author kongweiguang
    async fn import(
        &self,
        entries: Vec<SshConfigImportEntry>,
        _: &HostManagementService,
        _: Option<String>,
    ) -> AppResult<SshConfigImportReport> {
        self.calls.lock().expect("calls").push(format!(
            "import:{}",
            entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>()
                .join(",")
        ));
        if let Some(id) = &self.unknown_id {
            Ok(SshConfigImportReport {
                failed: vec![SshConfigImportFailure {
                    name: "alpha".into(),
                    host_id: Some(id.clone()),
                    error: AppError::outcome_unknown("导入结果未知"),
                }],
                ..Default::default()
            })
        } else if self.unknown {
            Err(AppError::outcome_unknown("导入结果未知"))
        } else {
            Ok(SshConfigImportReport::default())
        }
    }
}

/// The entry point is hidden when the service is not enabled. Only panels that are available can be found in the same window after the service is activated.
/// @author kongweiguang
#[gpui_kit::test]
fn ssh_config_import_availability_follows_injection(app: &mut TestAppContext) {
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    let service = Arc::new(TestService {
        calls: Arc::new(Mutex::new(Vec::new())),
        unknown: false,
        unknown_id: None,
    });
    visual.update(|window, app| {
        assert!(!available(window, app));
        panel.update(app, |panel, _| panel.set_ssh_config_import_service(service));
        assert!(available(window, app));
    });
}

/// Verify that only the selected aliases are submitted when making choices on real panels, window modes, and shared executors.
/// @author kongweiguang
#[gpui_kit::test]
fn ssh_config_import_dialog_scans_and_submits_only_selected(app: &mut TestAppContext) {
    let (runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let service = Arc::new(TestService {
        calls: calls.clone(),
        unknown: false,
        unknown_id: None,
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.set_ssh_config_import_service(service);
        panel.open_ssh_config_import(window, cx);
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            let dialog = panel
                .ssh_config_import_dialog
                .as_ref()
                .expect("dialog")
                .clone();
            dialog.update(cx, |dialog, cx| {
                assert_eq!(dialog.phase, Phase::Idle);
                assert_eq!(dialog.selected.len(), 2);
                dialog.selected.remove("alpha");
                cx.notify();
            });
        });
    });
    visual.update(|window, app| window.draw(app).clear(app));
    let bounds = visual.update(|window, _| {
        window
            .debug_selector_bounds("ssh-config-import")
            .expect("import button is visible")
    });
    visual.simulate_click(bounds.center(), Default::default());
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    let calls = calls.lock().expect("calls").clone();
    assert!(calls.iter().any(|call| call == "preview:None"));
    assert!(calls.iter().any(|call| call == "import:beta"));
}

/// “Escape” only closes the import dialog box and restores the focus to the original editing control. It does not attempt to discard any background host drafts.
/// @author kongweiguang
#[gpui_kit::test]
fn ssh_config_import_escape_restores_previous_focus(app: &mut TestAppContext) {
    let (runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    let service = Arc::new(TestService {
        calls: Arc::new(Mutex::new(Vec::new())),
        unknown: false,
        unknown_id: None,
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host(window, cx);
        panel.set_ssh_config_import_service(service);
    });
    let focus = visual.update(|window, app| {
        let focus = panel
            .read(app)
            .editor
            .as_ref()
            .expect("host editor")
            .inputs
            .name
            .read(app)
            .focus_handle(app);
        window.focus(&focus, app);
        focus
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.open_ssh_config_import(window, cx)
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    visual.update(|window, app| {
        let panel = panel.read(app);
        assert!(panel.ssh_config_import_dialog.is_none());
        assert!(panel.editor.is_some());
        assert!(focus.is_focused(window));
    });
}

/// Editing the path will make previous scans and selections ineffective. All new scans will use the path that the user has entered.
/// @author kongweiguang
#[gpui_kit::test]
fn ssh_config_import_path_edit_invalidates_preview(app: &mut TestAppContext) {
    let (runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let service = Arc::new(TestService {
        calls: calls.clone(),
        unknown: false,
        unknown_id: None,
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.set_ssh_config_import_service(service);
        panel.open_ssh_config_import(window, cx);
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|window, app| {
        panel.update(app, |panel, cx| {
            panel
                .ssh_config_import_dialog
                .as_ref()
                .expect("dialog")
                .update(cx, |dialog, cx| {
                    dialog.path.update(cx, |input, cx| {
                        input.replace_all("custom-config".to_owned(), window, cx)
                    });
                });
        })
    });
    visual.run_until_parked();
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel
                .ssh_config_import_dialog
                .as_ref()
                .expect("dialog")
                .update(cx, |dialog, cx| {
                    assert!(dialog.preview.is_none());
                    assert!(dialog.selected.is_empty());
                    dialog.scan(cx);
                });
        })
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    assert!(
        calls
            .lock()
            .expect("calls")
            .iter()
            .any(|call| call.contains("custom-config"))
    );
}

/// For unknown results where a stable HostId has been obtained, it is necessary to read the data back explicitly. Additionally, the read-back data should not be automatically replayed again.
/// @author kongweiguang
#[gpui_kit::test]
fn ssh_config_import_readback_clears_gate_without_replaying(app: &mut TestAppContext) {
    let (runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let id = HostId::new();
    let service = Arc::new(TestService {
        calls: calls.clone(),
        unknown: false,
        unknown_id: Some(id.clone()),
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.set_ssh_config_import_service(service);
        panel.open_ssh_config_import(window, cx);
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel
                .ssh_config_import_dialog
                .as_ref()
                .expect("dialog")
                .update(cx, |dialog, cx| dialog.import_selected(cx));
        })
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            assert!(panel.ssh_config_import_unknown);
            panel
                .ssh_config_import_dialog
                .as_ref()
                .expect("dialog")
                .update(cx, |dialog, cx| dialog.readback_unknown(cx));
        })
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert!(!panel.ssh_config_import_unknown);
        let dialog = panel
            .ssh_config_import_dialog
            .as_ref()
            .expect("dialog")
            .read(app);
        assert!(!dialog.unknown);
        assert!(
            dialog
                .status
                .as_deref()
                .is_some_and(|text| text.contains(&id.to_string()))
        );
    });
    assert_eq!(
        calls
            .lock()
            .expect("calls")
            .iter()
            .filter(|call| call.starts_with("import:"))
            .count(),
        1
    );
}

/// The submission result is unknown. The write lock on the dialog box and panel remains active, meaning even if the user clicks again, the result cannot be replayed.
/// @author kongweiguang
#[gpui_kit::test]
fn ssh_config_import_unknown_result_blocks_retry(app: &mut TestAppContext) {
    let (runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let service = Arc::new(TestService {
        calls: calls.clone(),
        unknown: true,
        unknown_id: None,
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.set_ssh_config_import_service(service);
        panel.open_ssh_config_import(window, cx);
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel
                .ssh_config_import_dialog
                .as_ref()
                .expect("dialog")
                .update(cx, |dialog, cx| dialog.import_selected(cx));
        })
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            assert!(panel.ssh_config_import_unknown);
            panel
                .ssh_config_import_dialog
                .as_ref()
                .expect("dialog")
                .update(cx, |dialog, cx| {
                    assert!(dialog.unknown);
                    assert!(dialog.unknown_unidentified);
                    dialog.readback_unknown(cx);
                    dialog.import_selected(cx);
                });
        })
    });
    assert_eq!(
        calls
            .lock()
            .expect("calls")
            .iter()
            .filter(|call| call.starts_with("import:"))
            .count(),
        1
    );
}

struct ControlledImportService {
    calls: Arc<Mutex<Vec<String>>>,
    preview_count: AtomicUsize,
    second_scan_gate: Option<Arc<Semaphore>>,
    succeed_with_hosts: bool,
}

#[async_trait::async_trait]
impl SshConfigImportService for ControlledImportService {
    /// It supports pausing the second scan and returning new entries after release, ensuring that old snapshots are not cleared during the scanning process.
    /// @author kongweiguang
    async fn preview(
        &self,
        path: Option<&Path>,
        _existing: &[ManagedHost],
    ) -> AppResult<SshConfigImportPreview> {
        let count = self.preview_count.fetch_add(1, Ordering::SeqCst);
        self.calls
            .lock()
            .expect("calls")
            .push(format!("preview:{:?}:{}", path, count));
        if count >= 1
            && let Some(gate) = &self.second_scan_gate
        {
            let _ = gate.acquire().await.expect("gate open");
        }
        let mut candidates = vec![entry("alpha"), entry("beta")];
        if count >= 1 {
            candidates.push(entry("gamma"));
        }
        Ok(SshConfigImportPreview {
            candidates,
            conflicts: vec![SshConfigImportConflict {
                entry: entry("conflict"),
                reason: "已有同名主机".into(),
            }],
            skipped: Vec::new(),
        })
    }

    /// Record the target group and return the actually constructed imported host. If the operation is successful, the end-to-end process will automatically terminate.
    /// @author kongweiguang
    async fn import(
        &self,
        entries: Vec<SshConfigImportEntry>,
        _: &HostManagementService,
        group_id: Option<String>,
    ) -> AppResult<SshConfigImportReport> {
        self.calls.lock().expect("calls").push(format!(
            "import:{}:{:?}",
            entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>()
                .join(","),
            group_id
        ));
        let imported = if self.succeed_with_hosts {
            entries
                .into_iter()
                .map(|item| ManagedHost {
                    id: HostId::new(),
                    group_id: group_id.clone(),
                    name: item.name,
                    note: None,
                    protocol: RemoteProtocol::Ssh,
                    endpoint: item.endpoint,
                    authentication: None,
                    authentication_mode: HostAuthenticationMode::Agent,
                    rdp_password: None,
                    route: HostRouteSettings::default(),
                    serial: None,
                    tags: Vec::new(),
                    sort_order: 0,
                    connect_timeout_ms: 30_000,
                    keepalive_interval_ms: None,
                    terminal_options: HostTerminalOptions::default(),
                    sftp_options: HostSftpOptions::default(),
                    rdp_display: RdpDisplayOptions::default(),
                    created_at: "1".into(),
                    updated_at: "1".into(),
                    revision: ConfigRevision::from_sha256("imported-rev".into()),
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(SshConfigImportReport {
            imported,
            ..Default::default()
        })
    }
}

/// During the same-path re-scroll process, the old preview will be retained, and users can cancel the selection. The list will not be cleared; newly appearing candidates will be selected by default.
/// @author kongweiguang
#[gpui_kit::test]
fn ssh_config_import_rescan_preserves_preview_and_selection_without_clearing(
    app: &mut TestAppContext,
) {
    let (runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let gate = Arc::new(Semaphore::new(0));
    let service = Arc::new(ControlledImportService {
        calls: calls.clone(),
        preview_count: AtomicUsize::new(0),
        second_scan_gate: Some(gate.clone()),
        succeed_with_hosts: false,
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.set_ssh_config_import_service(service);
        panel.open_ssh_config_import(window, cx);
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            let dialog = panel
                .ssh_config_import_dialog
                .as_ref()
                .expect("dialog")
                .clone();
            dialog.update(cx, |dialog, cx| {
                assert_eq!(
                    dialog.selected,
                    BTreeSet::from(["alpha".into(), "beta".into()])
                );
                dialog.toggle_candidate("alpha", false, cx);
                dialog.scan(cx);
                assert_eq!(dialog.phase, Phase::Scanning);
                assert!(dialog.preview.is_some());
                assert_eq!(dialog.selected, BTreeSet::from(["beta".into()]));
            });
        });
    });
    visual.run_until_parked();
    visual.update(|_, app| {
        let dialog = panel
            .read(app)
            .ssh_config_import_dialog
            .as_ref()
            .expect("dialog")
            .read(app);
        assert_eq!(dialog.phase, Phase::Scanning);
        assert_eq!(dialog.preview.as_ref().map(|p| p.candidates.len()), Some(2));
        assert_eq!(dialog.selected, BTreeSet::from(["beta".into()]));
    });
    gate.add_permits(1);
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|_, app| {
        let dialog = panel
            .read(app)
            .ssh_config_import_dialog
            .as_ref()
            .expect("dialog")
            .read(app);
        assert_eq!(dialog.phase, Phase::Idle);
        assert_eq!(dialog.preview.as_ref().map(|p| p.candidates.len()), Some(3));
        assert_eq!(
            dialog.selected,
            BTreeSet::from(["beta".into(), "gamma".into()])
        );
    });
}

/// Select the new snapshot for the path merging policy. Keep the existing preferences for the same-path merging policy, and check the newly added items.
/// @author kongweiguang
#[test]
fn ssh_config_import_merge_selection_distinguishes_same_and_different_source() {
    let previous = SshConfigImportPreview {
        candidates: vec![entry("alpha"), entry("beta")],
        ..Default::default()
    };
    let next = SshConfigImportPreview {
        candidates: vec![entry("alpha"), entry("beta"), entry("gamma")],
        ..Default::default()
    };
    let previous_selected = BTreeSet::from(["beta".to_owned()]);
    assert_eq!(
        merge_selection_after_scan(Some(&previous), &previous_selected, &next, true),
        BTreeSet::from(["beta".to_owned(), "gamma".to_owned()])
    );
    assert_eq!(
        merge_selection_after_scan(Some(&previous), &previous_selected, &next, false),
        BTreeSet::from(["alpha".to_owned(), "beta".to_owned(), "gamma".to_owned()])
    );
}

/// When all selected items are successfully imported, the target group is passed through, the pop-up window automatically closes, and the panel is unbound, allowing it to be reopened later.
/// @author kongweiguang
#[gpui_kit::test]
fn ssh_config_import_successful_import_passes_group_and_closes_dialog(app: &mut TestAppContext) {
    let group = HostGroup {
        id: "prod".into(),
        name: "生产环境".into(),
        sort_order: 0,
        created_at: "1".into(),
        updated_at: "1".into(),
    };
    let (runtime, panel, visual) = fixture(app, Vec::new(), vec![group]);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let service = Arc::new(ControlledImportService {
        calls: calls.clone(),
        preview_count: AtomicUsize::new(0),
        second_scan_gate: None,
        succeed_with_hosts: true,
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.set_ssh_config_import_service(service);
        panel.open_ssh_config_import(window, cx);
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            let dialog = panel
                .ssh_config_import_dialog
                .as_ref()
                .expect("dialog")
                .clone();
            dialog.update(cx, |dialog, cx| {
                dialog.target_group_id = Some("prod".into());
                dialog.import_selected(cx);
            });
        });
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|window, app| {
        assert!(!window.has_active_dialog(app));
        let panel = panel.read(app);
        assert!(panel.ssh_config_import_dialog.is_none());
        assert!(panel.can_open_ssh_config_import());
    });
    assert!(
        calls
            .lock()
            .expect("calls")
            .iter()
            .any(|call| call == "import:alpha,beta:Some(\"prod\")")
    );
}

/// The option to select all or deselect all the visible hosts only affects the visible hosts. It does not affect the selected status of the hidden hosts that have been filtered out.
/// @author kongweiguang
#[gpui_kit::test]
fn ssh_config_import_filter_preserves_hidden_selection_and_visible_select_all(
    app: &mut TestAppContext,
) {
    let (runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    let service = Arc::new(TestService {
        calls: Arc::new(Mutex::new(Vec::new())),
        unknown: false,
        unknown_id: None,
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.set_ssh_config_import_service(service);
        panel.open_ssh_config_import(window, cx);
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|window, app| {
        panel.update(app, |panel, cx| {
            let dialog = panel
                .ssh_config_import_dialog
                .as_ref()
                .expect("dialog")
                .clone();
            dialog.update(cx, |dialog, cx| {
                dialog.filter.update(cx, |input, cx| {
                    input.set_value("alpha", window, cx);
                });
                dialog.toggle_visible_selection(vec!["alpha".into()], false, cx);
                assert_eq!(dialog.selected, BTreeSet::from(["beta".into()]));
            });
        });
    });
}

/// Press Enter in the path input field to immediately start scanning the specified path.
/// @author kongweiguang
#[gpui_kit::test]
fn ssh_config_import_press_enter_triggers_scan(app: &mut TestAppContext) {
    let (runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let service = Arc::new(TestService {
        calls: calls.clone(),
        unknown: false,
        unknown_id: None,
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.set_ssh_config_import_service(service);
        panel.open_ssh_config_import(window, cx);
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|window, app| {
        panel.update(app, |panel, cx| {
            let dialog = panel
                .ssh_config_import_dialog
                .as_ref()
                .expect("dialog")
                .clone();
            dialog.update(cx, |dialog, cx| {
                let focus = dialog.path.read(cx).focus_handle(cx);
                window.focus(&focus, cx);
                dialog.path.update(cx, |input, cx| {
                    input.replace_all("enter-config", window, cx);
                });
            });
        });
    });
    visual.run_until_parked();
    visual.simulate_keystrokes("enter");
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    assert!(
        calls
            .lock()
            .expect("calls")
            .iter()
            .any(|call| call.contains("enter-config"))
    );
}
