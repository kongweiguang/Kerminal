//! 工作台启动自愈提示的宿主回调、关闭与再次展示回归。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use gpui_kit::{ElementId, TestAppContext, VisualTestContext, base::test_support::find, px, size};
use kerminal_application::data_migration::{
    DataMigrationSubsystem, RecoveredItem, RecoveryImpact, StartupRecoverySummary,
};

use crate::recovery::StartupRecoveryBackupTarget;

/// 点击真实生产按钮；不存在时立即失败，避免只测内部状态。
fn click(visual: &mut VisualTestContext, id: &str) {
    let element_id: ElementId = id.to_owned().into();
    let position = visual.update(|window, app| {
        window.draw(app).clear(app);
        find(window, &[], &element_id)
            .unwrap_or_else(|| panic!("expected visible control {id}"))
            .bounds()
            .center()
    });
    visual.simulate_click(position, Default::default());
    visual.run_until_parked();
}

/// 只按已绘制控件树判断按钮是否可见。
fn visible(visual: &mut VisualTestContext, id: &str) -> bool {
    let element_id: ElementId = id.to_owned().into();
    visual.update(|window, app| {
        window.draw(app).clear(app);
        find(window, &[], &element_id).is_some()
    })
}

/// 普通 Div 没有 Button 的测试观察包装，几何断言必须使用生产 debug selector。
fn debug_visible(visual: &mut VisualTestContext, selector: &str) -> bool {
    visual.update(|window, app| {
        window.draw(app).clear(app);
        window.debug_selector_bounds(selector).is_some()
    })
}

/// 推进初始异步装配，避免首帧尚未稳定时误判控件不可见。
fn settle(runtime: &tokio::runtime::Runtime, visual: &mut VisualTestContext) {
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.run_until_parked();
}

/// 自愈提示浮层不改工作台布局，能打开具体备份目录、关闭，并在新摘要到来时重新出现。
#[gpui_kit::test]
fn self_healing_notice_opens_backup_directory_and_dismisses_cleanly(app: &mut TestAppContext) {
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    settle(&runtime, visual);
    visual.simulate_resize(size(px(1200.), px(800.)));
    visual.run_until_parked();

    let opened = Arc::new(Mutex::new(Vec::new()));
    let summary = StartupRecoverySummary {
        recovery_dir_relative_path: Some(".kerminal-recovery/20261218T143000Z".into()),
        items: vec![RecoveredItem {
            subsystem: DataMigrationSubsystem::Plugins,
            original_relative_path: "plugins/legacy-state.json".into(),
            backup_relative_path: ".kerminal-recovery/20261218T143000Z/plugins/legacy-state.json"
                .into(),
            reason_code: "plugin_legacy_residue".into(),
            impact: RecoveryImpact::FeatureUnavailable,
        }],
        degraded_subsystems: vec![DataMigrationSubsystem::Plugins],
        isolated_workspace: false,
        previous_root_backup_name: None,
    };
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            let opened = opened.clone();
            root.set_startup_recovery_notice(
                Some(summary),
                Some(Arc::new(move |target| {
                    opened.lock().unwrap().push(target);
                })),
                cx,
            );
        });
    });
    visual.run_until_parked();
    assert!(visible(visual, "startup-recovery-notice-open-directory"));
    assert!(visible(visual, "startup-recovery-notice-dismiss"));

    click(visual, "startup-recovery-notice-open-directory");
    assert_eq!(
        opened.lock().unwrap().as_slice(),
        [StartupRecoveryBackupTarget::RecoveryDirectory(
            ".kerminal-recovery/20261218T143000Z".into()
        )]
    );

    click(visual, "startup-recovery-notice-dismiss");
    assert!(!visible(visual, "startup-recovery-notice-open-directory"));
    assert!(!visible(visual, "startup-recovery-notice-dismiss"));

    visual.update(|_, app| {
        root.update(app, |root, cx| {
            root.set_startup_recovery_summary(
                Some(StartupRecoverySummary {
                    isolated_workspace: true,
                    ..Default::default()
                }),
                cx,
            );
        });
    });
    visual.run_until_parked();
    assert!(visible(visual, "startup-recovery-notice-dismiss"));
    assert!(
        !visible(visual, "startup-recovery-notice-open-directory"),
        "独立目录启动且无备份路径时不展示无效打开目录按钮"
    );

    visual.update(|_, app| {
        root.update(app, |root, cx| {
            root.set_startup_recovery_summary(None, cx);
        });
    });
    visual.run_until_parked();
    assert!(!visible(visual, "startup-recovery-notice-dismiss"));
}

/// 后台打开目录失败时，浮层内联显示失败并提供真实剪贴板复制；绝对路径缺失时回退摘要路径。
#[gpui_kit::test]
fn open_error_offers_copy_path_with_resolved_path_and_summary_fallback(app: &mut TestAppContext) {
    let (runtime, root, visual) =
        crate::root::external_auth::tests::host_file_workspace_fixture(app, |services| services);
    settle(&runtime, visual);
    visual.simulate_resize(size(px(1200.), px(800.)));
    visual.run_until_parked();

    let relative_path = ".kerminal-recovery/20261219T000000Z";
    let resolved_path = r"C:\Users\kong\.kerminal-recovery\20261219T000000Z";
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            root.set_startup_recovery_notice(
                Some(StartupRecoverySummary {
                    recovery_dir_relative_path: Some(relative_path.into()),
                    ..Default::default()
                }),
                None,
                cx,
            );
            root.set_startup_recovery_backup_display_path(Some(resolved_path.into()), cx);
            root.report_startup_recovery_open_error(Some("无法启动系统文件管理器".into()), cx);
        });
    });
    visual.run_until_parked();
    assert!(debug_visible(visual, "startup-recovery-notice-open-error"));
    assert!(visible(visual, "startup-recovery-notice-copy-path"));

    click(visual, "startup-recovery-notice-copy-path");
    let clipboard = visual.update(|_, app| app.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(clipboard.as_deref(), Some(resolved_path));

    visual.update(|_, app| {
        root.update(app, |root, cx| {
            root.set_startup_recovery_backup_display_path(None, cx);
        });
    });
    visual.run_until_parked();
    click(visual, "startup-recovery-notice-copy-path");
    let clipboard = visual.update(|_, app| app.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(clipboard.as_deref(), Some(relative_path));

    visual.update(|_, app| {
        root.update(app, |root, cx| {
            root.report_startup_recovery_open_error(None, cx);
        });
    });
    visual.run_until_parked();
    assert!(!debug_visible(visual, "startup-recovery-notice-open-error"));
    assert!(!visible(visual, "startup-recovery-notice-copy-path"));
}
