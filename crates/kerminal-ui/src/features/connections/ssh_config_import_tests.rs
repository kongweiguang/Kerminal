//! SSH Config 导入选择、异步回执与未知结果门禁回归。
//!
//! @author kongweiguang

use std::{
    collections::BTreeSet,
    path::Path,
    sync::{Arc, Mutex},
};

use gpui_kit::{Focusable as _, TestAppContext};
use kerminal_application::{
    AppError, AppResult,
    connections::{
        SshConfigImportConflict, SshConfigImportEntry, SshConfigImportFailure,
        SshConfigImportPreview, SshConfigImportReport, SshConfigImportService,
        management::{HostManagementService, ManagedHost},
    },
};
use kerminal_domain::{connections::HostEndpoint, identity::HostId};

use super::super::panel::connections_editor_dirty_tests::{fixture, update_panel};
use super::{Phase, available, resolve_import_path, selected_entries};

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
