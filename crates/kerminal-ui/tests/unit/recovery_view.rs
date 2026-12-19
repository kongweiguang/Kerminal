//! 启动恢复窗口的纯展示投影、键盘门禁与自愈摘要回归。
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc};

use gpui_kit::{
    ElementId, KeyDownEvent, KeyUpEvent, Keystroke, TestAppContext, VisualTestContext,
    base::test_support::find, px, size,
};
use kerminal_application::data_migration::{
    DataMigrationBlocker, DataMigrationInspection, DataMigrationIssue, DataMigrationReadiness,
    DataMigrationSubsystem, PluginLayoutReadiness, RecoveredItem, RecoveryAction, RecoveryImpact,
    StartupDisposition, StartupRecoverySummary,
};

use super::{
    StartupRecoveryBackupTarget, StartupRecoveryBusyState, StartupRecoveryDataState,
    StartupRecoveryEvent, StartupRecoveryPresentation, StartupRecoveryView, presentation,
};

/// 基线预检只放需要验证的阻断或问题，避免每个测试复制无关字段。
fn inspection(
    blockers: Vec<DataMigrationBlocker>,
    issues: Vec<DataMigrationIssue>,
    available_actions: Vec<RecoveryAction>,
) -> DataMigrationInspection {
    let empty = blockers.is_empty() && issues.is_empty();
    DataMigrationInspection {
        readiness: if empty {
            DataMigrationReadiness::Current
        } else {
            DataMigrationReadiness::Blocked
        },
        data_format: Some(9),
        migration_contract: Some(5),
        blockers,
        notices: Vec::new(),
        recovery_pending: false,
        plugin_layout: PluginLayoutReadiness::Current,
        disposition: if empty {
            StartupDisposition::Ready
        } else {
            StartupDisposition::RecoveryRequired
        },
        issues,
        available_actions,
    }
}

/// 构造完整展示输入；诊断 JSON 使用多行样本验证滚动块与剪贴板内容。
fn presentation(
    inspection: Option<DataMigrationInspection>,
    allow_backup_and_initialize: bool,
) -> StartupRecoveryPresentation {
    StartupRecoveryPresentation {
        data_root_display: "~/.kerminal".into(),
        inspection,
        headline_error: None,
        diagnostic_json: "{\n  \"safe\": true\n}".into(),
        allow_backup_and_initialize,
        data_state: StartupRecoveryDataState::Untouched,
        allow_isolated_workspace: false,
        preferred_theme_mode: None,
        preferred_language: None,
    }
}

/// 恢复文案断言必须同时接受两种语言的实际文案；
/// 进程级 locale 会被同测试二进制内的并行用例改写，不能只断言某一种语言。
fn is_untouched_reassurance(reassurance: &gpui_kit::SharedString) -> bool {
    reassurance.as_ref() == "原始文件未被修改，仍完整保留在数据目录中。"
        || reassurance.as_ref()
            == "Original files have not been modified and remain intact in the data folder."
}

fn assert_reassurance(reassurance: &gpui_kit::SharedString) {
    assert!(
        is_untouched_reassurance(reassurance),
        "unexpected reassurance: {reassurance:?}"
    );
}

/// 点击已绘制的真实按钮；缺失或不可点击都视为交互回归。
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

/// Kit 按钮的键盘激活依赖同一焦点代次内的 KeyDown 与 KeyUp；
/// `simulate_keystrokes` 只派发 KeyDown，不能覆盖真实 Enter 激活路径。
fn press_enter(visual: &mut VisualTestContext) {
    let keystroke = Keystroke::parse("enter").expect("enter key parses");
    visual.simulate_event(KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    visual.simulate_event(KeyUpEvent { keystroke });
}

/// 按生产控件树判断按钮是否可见，不把内部状态映射冒充界面断言。
fn visible(visual: &mut VisualTestContext, id: &str) -> bool {
    let element_id: ElementId = id.to_owned().into();
    visual.update(|window, app| {
        window.draw(app).clear(app);
        find(window, &[], &element_id).is_some()
    })
}

/// 主按钮严格服从预检建议；备份重置被策略禁止时回退到下一个可用安全动作。
#[test]
fn primary_and_secondary_actions_respect_recommendation_and_backup_guard() {
    let issue = DataMigrationIssue {
        code: "future_data_format".into(),
        subsystem: DataMigrationSubsystem::FormatMarker,
        impact: RecoveryImpact::RootProtected,
        relative_path: None,
        auto_recoverable: false,
        detail: None,
        suggested_actions: vec![RecoveryAction::BackupAndInitialize],
    };
    let mut allow_backup = presentation(
        Some(inspection(
            Vec::new(),
            vec![issue.clone()],
            vec![
                RecoveryAction::BackupAndInitialize,
                RecoveryAction::OpenIsolatedWorkspace,
            ],
        )),
        true,
    );
    allow_backup.allow_isolated_workspace = true;
    assert_eq!(
        presentation::primary_action(&allow_backup),
        RecoveryAction::BackupAndInitialize
    );
    let secondary =
        presentation::secondary_actions(&allow_backup, RecoveryAction::BackupAndInitialize);
    assert_eq!(
        secondary,
        vec![
            RecoveryAction::Exit,
            RecoveryAction::Retry,
            RecoveryAction::OpenIsolatedWorkspace,
        ]
    );

    allow_backup.allow_backup_and_initialize = false;
    assert_eq!(
        presentation::primary_action(&allow_backup),
        RecoveryAction::OpenIsolatedWorkspace
    );
    let secondary =
        presentation::secondary_actions(&allow_backup, RecoveryAction::OpenIsolatedWorkspace);
    assert_eq!(
        secondary,
        vec![RecoveryAction::Exit, RecoveryAction::Retry],
        "未确认归属时不能提供备份重置出口"
    );

    let mut inspect_failed = presentation(None, true);
    inspect_failed.allow_isolated_workspace = true;
    assert_eq!(
        presentation::primary_action(&inspect_failed),
        RecoveryAction::Retry
    );
    let secondary = presentation::secondary_actions(&inspect_failed, RecoveryAction::Retry);
    assert_eq!(
        secondary,
        vec![
            RecoveryAction::Exit,
            RecoveryAction::OpenIsolatedWorkspace,
            RecoveryAction::BackupAndInitialize,
        ]
    );
}

/// 只有未变更状态能使用“原始文件未修改”文案；部分变更与旧根备份必须展示真实位置。
#[test]
fn data_state_copy_never_claims_untouched_after_mutation() {
    let mut presentation = presentation(None, false);
    let untouched = presentation::headline(&presentation);
    assert_reassurance(&untouched.reassurance);

    let backup_location = r"C:\Users\kong\.kerminal-recovery\20261219T000000Z";
    presentation.data_state = StartupRecoveryDataState::PartialMutation {
        backup_location: Some(backup_location.into()),
    };
    let partial = presentation::headline(&presentation);
    assert!(!is_untouched_reassurance(&partial.reassurance));
    assert!(partial.reassurance.contains(backup_location));
    assert!(partial.body.contains("中间状态") || partial.body.contains("intermediate"));

    presentation.data_state = StartupRecoveryDataState::PartialMutation {
        backup_location: None,
    };
    let unknown_location = presentation::headline(&presentation);
    assert!(!is_untouched_reassurance(&unknown_location.reassurance));
    assert!(!unknown_location.reassurance.contains(backup_location));

    let backup_name = ".kerminal-backup-20261219T000000Z";
    presentation.data_state = StartupRecoveryDataState::PreviousRootBackedUp {
        backup_directory_name: backup_name.into(),
    };
    let backed_up = presentation::headline(&presentation);
    assert!(!is_untouched_reassurance(&backed_up.reassurance));
    assert!(backed_up.reassurance.contains(backup_name));
    assert!(backed_up.body.contains("备份") || backed_up.body.contains("backup"));
}

/// 宿主允许独立目录时，即使预检只声明重试/打开目录，也必须保留这一安全出口。
#[test]
fn isolated_workspace_is_offered_when_allowed_even_if_inspection_omits_it() {
    let mut presentation = presentation(
        Some(inspection(
            Vec::new(),
            Vec::new(),
            vec![RecoveryAction::Retry, RecoveryAction::OpenDataDirectory],
        )),
        false,
    );
    presentation.allow_isolated_workspace = true;
    let primary = presentation::primary_action(&presentation);
    let secondary = presentation::secondary_actions(&presentation, primary);
    assert!(secondary.contains(&RecoveryAction::OpenIsolatedWorkspace));
    assert!(!secondary.contains(&RecoveryAction::BackupAndInitialize));

    presentation.allow_isolated_workspace = false;
    let primary = presentation::primary_action(&presentation);
    let secondary = presentation::secondary_actions(&presentation, primary);
    assert!(!secondary.contains(&RecoveryAction::OpenIsolatedWorkspace));
}

/// 旧阻断与未知问题码都转成安抚性人话，技术详情只展示净化后的相对路径。
#[test]
fn technical_details_translate_blockers_and_sanitize_paths() {
    let blocked = inspection(
        vec![
            DataMigrationBlocker::PendingLegacyTransaction {
                relative_path: "../../escape".into(),
            },
            DataMigrationBlocker::ManagedDataInvalid {
                relative_path: "plugins/state.json".into(),
            },
        ],
        Vec::new(),
        Vec::new(),
    );
    let rows = presentation::issue_rows(&blocked);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].relative_path, None);
    assert_eq!(rows[1].relative_path.as_deref(), Some("plugins/state.json"));
    for row in &rows {
        assert!(!row.description.is_empty());
        assert!(!row.description.contains("PendingLegacyTransaction"));
        assert!(!row.description.contains("ManagedDataInvalid"));
    }

    let unknown_issue = DataMigrationIssue {
        code: "internal_secret_code".into(),
        subsystem: DataMigrationSubsystem::Plugins,
        impact: RecoveryImpact::FeatureUnavailable,
        relative_path: Some("C:\\absolute\\path.json".into()),
        auto_recoverable: false,
        detail: Some("raw internal detail".into()),
        suggested_actions: Vec::new(),
    };
    let description = presentation::issue_description(&unknown_issue);
    assert!(!description.is_empty());
    assert!(!description.contains("internal_secret_code"));
    assert_eq!(
        presentation::sanitize_relative_path("C:\\absolute\\path.json"),
        None
    );
    assert_eq!(
        presentation::sanitize_relative_path("data/command.sqlite").as_deref(),
        Some("data/command.sqlite")
    );

    let mut presentation = presentation(
        Some(inspection(Vec::new(), vec![unknown_issue], Vec::new())),
        true,
    );
    let headline = presentation::headline(&presentation);
    assert_eq!(headline.tone, presentation::RecoveryTone::Warning);
    assert!(!headline.title.contains("internal_secret_code"));
    assert_reassurance(&headline.reassurance);
    presentation.inspection = None;
    presentation.headline_error = Some("目录正被另一个进程占用。".into());
    let headline = presentation::headline(&presentation);
    assert_eq!(headline.tone, presentation::RecoveryTone::Error);
    assert!(headline.body.contains("占用"));
    assert_reassurance(&headline.reassurance);
}

/// 工作台自愈摘要覆盖隔离文件、独立目录、备份重启与降级子系统，并解析打开目录目标。
#[test]
fn workbench_notice_summarizes_self_healing_and_backup_target() {
    let summary = StartupRecoverySummary {
        recovery_dir_relative_path: Some(".kerminal-recovery/20261218T143000Z".into()),
        items: vec![
            RecoveredItem {
                subsystem: DataMigrationSubsystem::Plugins,
                original_relative_path: "plugins/legacy-state.json".into(),
                backup_relative_path:
                    ".kerminal-recovery/20261218T143000Z/plugins/legacy-state.json".into(),
                reason_code: "plugin_legacy_residue".into(),
                impact: RecoveryImpact::FeatureUnavailable,
            },
            RecoveredItem {
                subsystem: DataMigrationSubsystem::Configuration,
                original_relative_path: "settings.toml".into(),
                backup_relative_path: ".kerminal-recovery/20261218T143000Z/settings.toml".into(),
                reason_code: "corrupt_settings".into(),
                impact: RecoveryImpact::ConfigurationReadOnly,
            },
        ],
        degraded_subsystems: vec![
            DataMigrationSubsystem::Plugins,
            DataMigrationSubsystem::CommandHistory,
        ],
        isolated_workspace: false,
        previous_root_backup_name: None,
    };
    let notice = presentation::workbench_notice(&summary);
    assert!(
        notice
            .lines
            .iter()
            .any(|line| line.contains('2')
                && (line.contains("隔离") || line.contains("Quarantined")))
    );
    assert!(notice.degraded.is_some());
    assert_eq!(
        notice.backup_target,
        Some(StartupRecoveryBackupTarget::RecoveryDirectory(
            ".kerminal-recovery/20261218T143000Z".into()
        ))
    );

    let isolated = StartupRecoverySummary {
        isolated_workspace: true,
        ..Default::default()
    };
    let notice = presentation::workbench_notice(&isolated);
    assert!(
        notice
            .lines
            .iter()
            .any(|line| line.contains("独立") || line.contains("separate"))
    );
    assert!(
        notice
            .lines
            .iter()
            .all(|line| !line.contains("未被修改") && !line.contains("untouched")),
        "独立目录提示不能假装原目录只读或完全未修改"
    );
    assert_eq!(notice.backup_target, None);

    let backup = StartupRecoverySummary {
        previous_root_backup_name: Some(".kerminal-backup-20261218T143000Z".into()),
        ..Default::default()
    };
    let notice = presentation::workbench_notice(&backup);
    assert_eq!(
        notice.backup_target,
        Some(StartupRecoveryBackupTarget::PreviousRootBackup(
            ".kerminal-backup-20261218T143000Z".into()
        ))
    );
    assert_eq!(
        notice.backup_name.as_deref(),
        Some(".kerminal-backup-20261218T143000Z")
    );
    assert!(
        notice
            .lines
            .iter()
            .any(|line| line.contains("备份") || line.contains("backed up"))
    );
}

/// 备份重置必须先打开内联确认条；Escape 取消不产生事件，确认后才派发原始动作。
#[gpui_kit::test]
fn backup_requires_inline_confirmation_and_escape_cancels(app: &mut TestAppContext) {
    app.update(crate::init);
    let issue = DataMigrationIssue {
        code: "future_data_format".into(),
        subsystem: DataMigrationSubsystem::FormatMarker,
        impact: RecoveryImpact::RootProtected,
        relative_path: None,
        auto_recoverable: false,
        detail: None,
        suggested_actions: vec![RecoveryAction::BackupAndInitialize],
    };
    let (view, visual) = app.add_window_view(|window, cx| {
        StartupRecoveryView::new(
            presentation(
                Some(inspection(
                    Vec::new(),
                    vec![issue],
                    vec![
                        RecoveryAction::BackupAndInitialize,
                        RecoveryAction::OpenIsolatedWorkspace,
                    ],
                )),
                true,
            ),
            window,
            cx,
        )
    });
    let events = Rc::new(RefCell::new(Vec::new()));
    let _subscription = visual.update(|_, app| {
        let events = events.clone();
        app.subscribe(&view, move |_, event: &StartupRecoveryEvent, _| {
            events.borrow_mut().push(event.clone());
        })
    });
    visual.simulate_resize(size(px(860.), px(720.)));
    visual.update(|window, app| {
        window.activate_window();
        window.draw(app).clear(app);
        assert!(
            window.focused(app).is_some(),
            "恢复窗口应在首帧后持有可见键盘焦点"
        );
    });
    visual.run_until_parked();

    press_enter(visual);
    visual.run_until_parked();
    assert!(
        view.read_with(visual, |view, _| view.is_backup_confirmation_open()),
        "初始焦点主按钮回车只打开确认条"
    );
    assert!(events.borrow().is_empty(), "打开确认条不能发出写意图");
    assert!(visible(visual, "startup-recovery-backup-confirm"));

    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    assert!(!view.read_with(visual, |view, _| view.is_backup_confirmation_open()));
    assert!(events.borrow().is_empty());
    assert!(!visible(visual, "startup-recovery-backup-confirm"));

    click(visual, "startup-recovery-action-backup");
    assert!(view.read_with(visual, |view, _| view.is_backup_confirmation_open()));
    click(visual, "startup-recovery-backup-confirm");
    assert!(matches!(
        events.borrow().as_slice(),
        [StartupRecoveryEvent::ActionRequested(
            RecoveryAction::BackupAndInitialize
        )]
    ));
}

/// 次级页脚打开备份确认时，Cancel 与 Escape 都必须回到同一个触发按钮，而不是根视图。
#[gpui_kit::test]
fn secondary_backup_trigger_regets_focus_on_cancel_and_escape(app: &mut TestAppContext) {
    app.update(crate::init);
    let (view, visual) = app.add_window_view(|window, cx| {
        StartupRecoveryView::new(presentation(None, true), window, cx)
    });
    visual.simulate_resize(size(px(860.), px(720.)));
    visual.run_until_parked();
    assert!(visible(visual, "startup-recovery-action-backup"));
    view.read_with(visual, |view, _| {
        assert_ne!(
            presentation::primary_action(view.presentation()),
            RecoveryAction::BackupAndInitialize
        );
    });
    let trigger = view.read_with(visual, |view, _| view.backup_trigger_focus_handle.clone());

    click(visual, "startup-recovery-action-backup");
    assert!(view.read_with(visual, |view, _| view.is_backup_confirmation_open()));
    click(visual, "startup-recovery-backup-cancel");
    let focused = visual.update(|window, app| window.focused(app));
    assert_eq!(focused.as_ref(), Some(&trigger));

    click(visual, "startup-recovery-action-backup");
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    let focused = visual.update(|window, app| window.focused(app));
    assert_eq!(focused.as_ref(), Some(&trigger));
}

/// 超长宿主错误只能在固定反馈槽内滚动，不能把居中的底部动作区向下推或来回跳动。
#[gpui_kit::test]
fn long_inline_feedback_scrolls_without_moving_footer(app: &mut TestAppContext) {
    app.update(crate::init);
    let (view, visual) = app.add_window_view(|window, cx| {
        StartupRecoveryView::new(presentation(None, false), window, cx)
    });
    visual.simulate_resize(size(px(820.), px(640.)));
    visual.run_until_parked();
    let footer_before = visual.update(|window, app| {
        window.draw(app).clear(app);
        window
            .debug_selector_bounds("startup-recovery-footer")
            .expect("footer is laid out")
    });

    let long_message = format!("{}{}", "重试失败：", "x".repeat(600));
    view.update(visual, |view, cx| {
        view.set_inline_feedback(
            Some(super::StartupRecoveryFeedback::error(long_message)),
            cx,
        );
    });
    visual.run_until_parked();
    let (feedback_height, footer_after) = visual.update(|window, app| {
        window.draw(app).clear(app);
        (
            window
                .debug_selector_bounds("startup-recovery-feedback-slot")
                .expect("feedback slot is laid out")
                .size
                .height,
            window
                .debug_selector_bounds("startup-recovery-footer")
                .expect("footer is laid out"),
        )
    });
    assert!(
        feedback_height <= px(64.),
        "feedback slot must stay bounded, got {feedback_height:?}"
    );
    assert!(
        (footer_after.origin.y - footer_before.origin.y).abs() <= px(1.),
        "long feedback moved the footer: before={footer_before:?}, after={footer_after:?}"
    );
}

/// 复制诊断写入真实剪贴板并显示短暂确认；技术详情默认折叠且诊断块高度受限。
#[gpui_kit::test]
fn diagnostics_copy_details_disclosure_and_bounded_block(app: &mut TestAppContext) {
    app.update(crate::init);
    let presentation = presentation(
        Some(inspection(
            vec![DataMigrationBlocker::FutureDataFormat { data_format: 9 }],
            Vec::new(),
            Vec::new(),
        )),
        true,
    );
    let (view, visual) =
        app.add_window_view(|window, cx| StartupRecoveryView::new(presentation, window, cx));
    visual.simulate_resize(size(px(820.), px(640.)));
    visual.run_until_parked();

    assert!(!view.read_with(visual, |view, _| view.is_details_expanded()));
    assert!(!visible(visual, "startup-recovery-diagnostic"));

    click(visual, "startup-recovery-details-toggle");
    assert!(view.read_with(visual, |view, _| view.is_details_expanded()));
    let diagnostic_height = visual.update(|window, app| {
        window.draw(app).clear(app);
        window
            .debug_selector_bounds("startup-recovery-diagnostic")
            .expect("expanded diagnostic block is laid out")
            .size
            .height
    });
    assert!(
        diagnostic_height <= px(192.),
        "diagnostic block must stay bounded at default rem, got {diagnostic_height:?}"
    );

    click(visual, "startup-recovery-copy-diagnostics");
    let clipboard = visual.update(|_, app| app.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(clipboard.as_deref(), Some("{\n  \"safe\": true\n}"));
    assert!(view.read_with(visual, |view, _| view.copied));

    click(visual, "startup-recovery-details-toggle");
    assert!(!view.read_with(visual, |view, _| view.is_details_expanded()));
    assert!(!visible(visual, "startup-recovery-diagnostic"));
}

/// 在途操作阻止重入点击且保留原内容；进入忙态收起确认条与旧错误，空闲后可继续操作。
#[gpui_kit::test]
fn busy_state_blocks_reentrant_actions_and_feedback_is_stable(app: &mut TestAppContext) {
    app.update(crate::init);
    let presentation = presentation(
        Some(inspection(
            vec![DataMigrationBlocker::CorruptMigrationJournal],
            Vec::new(),
            Vec::new(),
        )),
        true,
    );
    let (view, visual) =
        app.add_window_view(|window, cx| StartupRecoveryView::new(presentation, window, cx));
    let events = Rc::new(RefCell::new(Vec::new()));
    let _subscription = visual.update(|_, app| {
        let events = events.clone();
        app.subscribe(&view, move |_, event: &StartupRecoveryEvent, _| {
            events.borrow_mut().push(event.clone());
        })
    });
    visual.simulate_resize(size(px(820.), px(640.)));
    visual.run_until_parked();

    view.update(visual, |view, cx| {
        view.set_inline_feedback(
            Some(super::StartupRecoveryFeedback::error("重试失败样本")),
            cx,
        );
        view.set_busy(StartupRecoveryBusyState::Retrying, cx);
    });
    assert!(view.read_with(visual, |view, _| view.inline_feedback().is_none()));
    click(visual, "startup-recovery-action-retry");
    assert!(events.borrow().is_empty(), "重试在途时不能重复提交");

    view.update(visual, |view, cx| {
        view.set_busy(StartupRecoveryBusyState::Idle, cx);
        view.set_inline_feedback(
            Some(super::StartupRecoveryFeedback::error("重试失败样本")),
            cx,
        );
    });
    visual.run_until_parked();
    click(visual, "startup-recovery-action-retry");
    assert!(matches!(
        events.borrow().as_slice(),
        [StartupRecoveryEvent::ActionRequested(RecoveryAction::Retry)]
    ));
}

/// 小窗口仍能完整渲染并保留外层滚动入口，详情块独立限高不把按钮挤到不可达。
#[gpui_kit::test]
fn small_window_keeps_recovery_controls_reachable(app: &mut TestAppContext) {
    app.update(crate::init);
    let presentation = presentation(
        Some(inspection(
            vec![DataMigrationBlocker::UnknownNonEmptyRoot],
            Vec::new(),
            Vec::new(),
        )),
        false,
    );
    let (view, visual) =
        app.add_window_view(|window, cx| StartupRecoveryView::new(presentation, window, cx));
    visual.simulate_resize(size(px(380.), px(320.)));
    visual.run_until_parked();
    assert!(visible(visual, "startup-recovery-action-retry"));
    assert!(visible(visual, "startup-recovery-action-exit"));
    assert!(!visible(visual, "startup-recovery-action-backup"));
    let _ = view;
}

/// 浅色、深色与跟随系统切换时恢复窗口使用当前语义令牌并保持同一实体。
#[gpui_kit::test]
fn appearance_modes_reuse_the_same_recovery_view(app: &mut TestAppContext) {
    use gpui_kit::component::Theme as KitTheme;
    use kerminal_application::preferences::{AppColorScheme, ThemeMode};

    app.update(crate::init);
    let (view, visual) = app.add_window_view(|window, cx| {
        StartupRecoveryView::new(presentation(None, false), window, cx)
    });
    visual.run_until_parked();
    let entity_id = view.entity_id();
    for mode in [ThemeMode::Light, ThemeMode::Dark, ThemeMode::System] {
        visual.update(|window, cx| {
            view.update(cx, |_, cx| {
                crate::theme::apply_app_theme(
                    mode,
                    AppColorScheme::Kerminal,
                    window.appearance(),
                    cx,
                );
            });
            window.draw(cx).clear(cx);
            assert!(cx.try_global::<KitTheme>().is_some());
        });
    }
    assert_eq!(view.entity_id(), entity_id);
}
