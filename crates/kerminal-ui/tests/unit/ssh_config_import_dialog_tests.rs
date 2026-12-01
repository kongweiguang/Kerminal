//! SSH Config 导入选择、异步回执与未知结果门禁回归。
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
use kerminal_application::{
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
use kerminal_domain::{
    connections::{HostEndpoint, RemoteProtocol},
    identity::HostId,
    preferences::ConfigRevision,
};
use tokio::sync::Semaphore;

use super::super::panel::connections_editor_dirty_tests::{fixture, update_panel};
use super::{Phase, available, merge_selection_after_scan, resolve_import_path, selected_entries};

/// 使用非秘密主机数据，验证别名与端点不会被界面选择改变。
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
        keepalive_interval_ms: Some(kerminal_domain::connections::DEFAULT_SSH_KEEPALIVE_MS),
    }
}

/// 默认配置路径始终由后端定位；普通绝对路径不会被替换成用户主目录。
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

/// 冲突条目即使与选择集同名也不会被误提交。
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
    /// 默认路径用 None 表示，避免测试读取宿主真实 SSH 文件。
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

    /// 模拟结果未知时不写文件，验证界面不会允许盲目重放。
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

/// 未注入服务时隐藏入口；注入后只在同一窗口查询到可用的面板。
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

/// 在真实面板、窗口模态和共享执行器上验证选择后只提交所勾选别名。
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

/// Escape 只关闭导入弹框并恢复原编辑控件焦点，不能丢弃背景主机草稿。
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

/// 编辑路径会使旧扫描和勾选失效，重新扫描只使用用户刚填写的路径。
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

/// 已取得稳定 HostId 的未知结果必须先定向读回，且读回不自动重放导入。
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

/// 未知提交结果保持对话框及面板的写入封锁，即使用户再次点击也不能重放。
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
    /// 支持挂起第二次扫描并在放行后返回新增条目，验证扫描期间不清空旧快照。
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

    /// 记录目标分组并返回真实构造的已导入主机，覆盖成功自动关闭闭环。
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

/// 同路径重扫期间保留旧预览与用户取消勾选，不清空列表；新出现的候选默认勾选。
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

/// 换路径合并策略全选新快照，同路径合并策略保留既有偏好并勾选新增项。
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

/// 全部选中项导入成功时透传目标分组、自动关闭弹框并解绑 panel，允许后续再次打开。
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

/// 筛选可见集的全选/取消全选只作用可见主机，不破坏被筛选隐藏主机的勾选态。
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

/// 在路径输入框按 Enter 立即触发对应路径的扫描。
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
