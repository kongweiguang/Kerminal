//! The target selection, sending, and synchronization functions of the split pane broadcast toolbar are integrated with the regression process.
//!
//! @author kongweiguang

use kerminal_core::model::identity::PaneId;

use crate::features::workspace_broadcast::{
    WorkspaceBroadcastBarProjection, WorkspaceBroadcastTargetMode,
    WorkspaceBroadcastTargetProjection,
    toolbar::{
        target_mode_option_labels, target_mode_trigger_accessibility, target_mode_trigger_label,
    },
};

/// The fixture explicitly distinguishes between the sendable, current, and selected panes, preventing the layout count from being mistaken for the target count.
///
/// @author kongweiguang
fn target(
    id: &str,
    title: &str,
    current: bool,
    selected: bool,
    enabled: bool,
) -> WorkspaceBroadcastTargetProjection {
    WorkspaceBroadcastTargetProjection {
        pane_id: PaneId::parse(id).expect("valid pane id"),
        title: title.to_string(),
        detail: format!("{title} detail"),
        protocol: "SSH".to_string(),
        selected,
        enabled,
        current,
    }
}

/// The menu text describes three stable modes, based on the current number of panes and the number of targets that can be sent.
///
/// @author kongweiguang
#[test]
fn mode_menu_explains_current_target_and_effective_counts() {
    let projection = WorkspaceBroadcastBarProjection {
        pane_count: 3,
        selected_count: 1,
        // Only when one target is selected, the value “Custom” becomes consistent with selected_count. By default, “All” requires all targets to be selected.
        mode: WorkspaceBroadcastTargetMode::Custom,
        targets: vec![
            target("pane-current", "本地终端", true, true, true),
            target("pane-ready", "172.16.41.45", false, false, true),
            target("pane-offline", "离线主机", false, false, false),
        ],
        ..WorkspaceBroadcastBarProjection::default()
    };
    let options = target_mode_option_labels(&projection);

    assert_eq!(options[0].0, WorkspaceBroadcastTargetMode::Current);
    assert!(options[0].1.contains("当前分屏") || options[0].1.contains("Current pane"));
    assert_eq!(options[0].2, "本地终端");
    assert!(!options[0].1.contains("本地终端"));
    assert_eq!(options[1].0, WorkspaceBroadcastTargetMode::All);
    assert!(options[1].1.contains("全部分屏") || options[1].1.contains("All panes"));
    assert!(options[1].2.contains("2"));
    assert_eq!(options[2].0, WorkspaceBroadcastTargetMode::Custom);
    assert!(options[2].1.contains("自定义") || options[2].1.contains("Custom"));
    assert!(options[2].2.contains("1"));
}

/// When the title is triggered, only the number of split panes in the layout and the currently
/// selected number are displayed. The mode is determined by the popover selection state and the
/// prompt. Long host names are not included in the main row to avoid squeezing command input.
///
/// @author kongweiguang
#[test]
fn trigger_label_stays_compact_and_uses_pane_and_selection_counts() {
    let mut projection = WorkspaceBroadcastBarProjection {
        pane_count: 2,
        selected_count: 1,
        targets: vec![
            target(
                "pane-current",
                "an-extremely-long-host-name-that-would-expand-the-toolbar",
                true,
                true,
                true,
            ),
            target("pane-ready", "other", false, false, true),
        ],
        ..WorkspaceBroadcastBarProjection::default()
    };

    projection.mode = WorkspaceBroadcastTargetMode::Current;
    let current = target_mode_trigger_label(&projection);
    assert_eq!(
        current,
        crate::locale::text("分屏 2/1", "Panes 2/1").to_string()
    );
    assert!(!current.contains("extremely-long"));
    assert!(!current.contains("当前分屏"));
    assert!(!current.contains("Current pane"));
    let options = target_mode_option_labels(&projection);
    assert!(options[0].2.contains("an-extremely-long-host-name"));

    projection.mode = WorkspaceBroadcastTargetMode::Custom;
    assert_eq!(
        target_mode_trigger_label(&projection),
        crate::locale::text("分屏 2/1", "Panes 2/1").to_string()
    );

    projection.mode = WorkspaceBroadcastTargetMode::All;
    projection.selected_count = 2;
    // In production, the All mode will include all split panes that can be sent. Clamps are selected synchronously to maintain constant values.
    projection.targets[1].selected = true;
    assert_eq!(
        target_mode_trigger_label(&projection),
        crate::locale::text("分屏 2/2", "Panes 2/2").to_string()
    );
}

/// After simplifying the labels, the prompts and accessible descriptions still indicate the current
/// mode and two counts. This prevents the mode description from being reduced to just a popover. In
/// abnormal states, it is necessary to retain the same target description and add additional result
/// prompts. The entire text cannot be replaced with error messages.
///
/// @author kongweiguang
#[test]
fn trigger_accessibility_keeps_mode_and_counts() {
    let mut projection = WorkspaceBroadcastBarProjection {
        pane_count: 2,
        selected_count: 1,
        targets: vec![
            target("pane-current", "本地终端", true, true, true),
            target("pane-ready", "172.16.41.45", false, false, true),
        ],
        ..WorkspaceBroadcastBarProjection::default()
    };

    projection.mode = WorkspaceBroadcastTargetMode::Custom;
    assert_eq!(
        target_mode_trigger_accessibility(&projection, false),
        crate::locale::text(
            "发送目标：自定义 · 共 2 个分屏，已选 1 个",
            "Broadcast targets: Custom · 2 panes, 1 selected",
        )
    );

    // In the All mode, all available split panes will be selected for production, and the number of selected items will be updated accordingly.
    projection.mode = WorkspaceBroadcastTargetMode::All;
    projection.selected_count = 2;
    projection.targets[1].selected = true;
    assert_eq!(
        target_mode_trigger_accessibility(&projection, false),
        crate::locale::text(
            "发送目标：全部分屏 · 共 2 个分屏，已选 2 个",
            "Broadcast targets: All panes · 2 panes, 2 selected",
        )
    );
    assert_eq!(
        target_mode_trigger_accessibility(&projection, true),
        crate::locale::text(
            "发送目标：全部分屏 · 共 2 个分屏，已选 2 个；群发结果有异常，打开查看详情",
            "Broadcast targets: All panes · 2 panes, 2 selected; the last result has errors, open to review details",
        )
    );
}

/// When the focus is set, the number of items in the layout pane is fixed and cannot be reduced to
/// a sendable target number. When the focus is lost, the selected number should be reset to zero
/// and still be displayed properly. The mode and count are then handled by the prompt.
///
/// @author kongweiguang
#[test]
fn trigger_label_uses_layout_pane_count_not_enabled_target_count() {
    let mut projection = WorkspaceBroadcastBarProjection {
        pane_count: 3,
        selected_count: 2,
        mode: WorkspaceBroadcastTargetMode::All,
        targets: vec![
            target("pane-current", "本地终端", true, true, true),
            target("pane-ready", "172.16.41.45", false, true, true),
            target("pane-offline", "离线主机", false, false, false),
        ],
        ..WorkspaceBroadcastBarProjection::default()
    };

    // The layout has 3 panes, but only 2 of them can be used for sending messages; the tags must display as 3/2 instead of 2/2.
    assert_eq!(
        target_mode_trigger_label(&projection),
        crate::locale::text("分屏 3/2", "Panes 3/2").to_string()
    );
    assert_eq!(
        target_mode_trigger_accessibility(&projection, false),
        crate::locale::text(
            "发送目标：全部分屏 · 共 3 个分屏，已选 2 个",
            "Broadcast targets: All panes · 3 panes, 2 selected",
        )
    );

    // When the current focus pane becomes invalid, no selected targets are displayed for the generated projections. Both tags and accessibility settings are reduced to 3/0 accordingly.
    projection.mode = WorkspaceBroadcastTargetMode::Current;
    projection.selected_count = 0;
    assert_eq!(
        target_mode_trigger_label(&projection),
        crate::locale::text("分屏 3/0", "Panes 3/0").to_string()
    );
    assert_eq!(
        target_mode_trigger_accessibility(&projection, false),
        crate::locale::text(
            "发送目标：当前分屏 · 共 3 个分屏，已选 0 个",
            "Broadcast targets: Current pane · 3 panes, 0 selected",
        )
    );
}

/// Kit Popover allows users to continuously select targets using the “Custom” option. The selected targets can be either displayed in the “Current” section or in the “All” section.
///
/// @author kongweiguang
#[cfg(test)]
mod toolbar_interaction_gpui {
    use super::*;
    use crate::features::workspace_broadcast::{WorkspaceBroadcastBar, WorkspaceBroadcastBarEvent};
    use gpui_kit as gpui;
    use gpui_kit::{
        AppContext as _, Context, Entity, IntoElement, MouseButton, ParentElement as _, Render,
        Styled as _, Subscription, TestAppContext, VisualTestContext, Window, div,
    };
    use std::{cell::RefCell, rc::Rc};

    struct BroadcastToolbarHarness {
        bar: Entity<WorkspaceBroadcastBar>,
        events: Rc<RefCell<Vec<WorkspaceBroadcastBarEvent>>>,
        _subscription: Subscription,
    }

    impl Render for BroadcastToolbarHarness {
        /// The interactive assertion goes through the generated Render tree, retaining the GPUI hitboxes and event handling mechanisms.
        ///
        /// @author kongweiguang
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.bar.clone())
        }
    }

    /// Create a real Kit Root and event subscriptions. Test by only observing the user intentions received by the Root.
    ///
    /// @author kongweiguang
    fn fixture(
        app: &mut TestAppContext,
        projection: WorkspaceBroadcastBarProjection,
    ) -> (Entity<BroadcastToolbarHarness>, &mut VisualTestContext) {
        app.update(|app| {
            gpui::init(app);
            app.set_reduce_motion(true);
        });
        let slot = Rc::new(RefCell::new(None));
        let returned = slot.clone();
        let (_, visual) = app.add_window_view(move |window, app| {
            let bar = app.new(|cx| WorkspaceBroadcastBar::new(window, cx));
            bar.update(app, |bar, cx| bar.set_projection(projection, window, cx));
            let events = Rc::new(RefCell::new(Vec::new()));
            let recorded_events = events.clone();
            let subscription = app.subscribe(&bar, move |_, _, event, _| {
                recorded_events.borrow_mut().push(event.clone());
            });
            let harness = app.new(|_| BroadcastToolbarHarness {
                bar,
                events,
                _subscription: subscription,
            });
            *returned.borrow_mut() = Some(harness.clone());
            gpui::base::Root::new(harness, window, app)
        });
        let harness = slot.borrow_mut().take().expect("broadcast toolbar mounted");
        draw(visual);
        (harness, visual)
    }

    /// Refresh the hitbox and handle any necessary updates to the controls, ensuring that the next mouse event targets the most current frame of data.
    ///
    /// @author kongweiguang
    fn draw(visual: &mut VisualTestContext) {
        visual.run_until_parked();
        visual.update(|window, app| window.draw(app).clear(app));
        visual.run_until_parked();
    }

    /// Click the controls in the current frame according to the order of GPUI mouse events.
    ///
    /// @author kongweiguang
    fn click(visual: &mut VisualTestContext, selector: &'static str) {
        let bounds = visual
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing rendered control {selector}"));
        let position = bounds.center();
        visual.simulate_mouse_move(position, None, Default::default());
        draw(visual);
        visual.simulate_mouse_down(position, MouseButton::Left, Default::default());
        draw(visual);
        visual.simulate_mouse_up(position, MouseButton::Left, Default::default());
        draw(visual);
    }

    /// Read the subscription events of real components, and ensure that only one action is submitted for each user operation.
    ///
    /// @author kongweiguang
    fn events(
        harness: &Entity<BroadcastToolbarHarness>,
        visual: &mut VisualTestContext,
    ) -> Vec<WorkspaceBroadcastBarEvent> {
        visual.update(|_, app| harness.read_with(app, |harness, _| harness.events.borrow().clone()))
    }

    /// Only one event can be sent at a time; empty drafts, busy states, and events without a target location will not be sent.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn send_button_emits_once_and_rejects_invalid_states(cx: &mut TestAppContext) {
        let tab_id = kerminal_core::model::identity::TabId::new();
        let projection = WorkspaceBroadcastBarProjection {
            tab_id: Some(tab_id.clone()),
            pane_count: 2,
            selected_count: 2,
            targets: vec![
                target("pane-one", "本地主机", true, true, true),
                target("pane-two", "172.16.41.45", false, true, true),
            ],
            draft: "echo hello".to_owned(),
            ..WorkspaceBroadcastBarProjection::default()
        };
        let (harness, visual) = fixture(cx, projection.clone());
        let bar = visual.update(|_, app| harness.read_with(app, |harness, _| harness.bar.clone()));

        click(visual, "workspace-broadcast-send-button");
        let send = WorkspaceBroadcastBarEvent::SendCommand {
            tab_id: tab_id.clone(),
        };
        assert_eq!(events(&harness, visual), vec![send.clone()]);

        let mut invalid = projection.clone();
        invalid.draft.clear();
        visual.update(|window, app| {
            bar.update(app, |bar, cx| bar.set_projection(invalid, window, cx))
        });
        click(visual, "workspace-broadcast-send-button");
        assert_eq!(events(&harness, visual), vec![send.clone()]);

        let mut invalid = projection.clone();
        invalid.execution_busy = true;
        visual.update(|window, app| {
            bar.update(app, |bar, cx| bar.set_projection(invalid, window, cx))
        });
        click(visual, "workspace-broadcast-send-button");
        assert_eq!(events(&harness, visual), vec![send.clone()]);

        for draft in [
            " ".to_owned(),
            "x".repeat(16 * 1024 + 1),
            "echo\0unsafe".to_owned(),
        ] {
            let mut invalid = projection.clone();
            invalid.draft = draft;
            visual.update(|window, app| {
                bar.update(app, |bar, cx| bar.set_projection(invalid, window, cx))
            });
            draw(visual);
            click(visual, "workspace-broadcast-send-button");
            assert_eq!(events(&harness, visual), vec![send.clone()]);
        }
        let mut invalid = projection;
        invalid.selected_count = 0;
        invalid.targets.clear();
        visual.update(|window, app| {
            bar.update(app, |bar, cx| bar.set_projection(invalid, window, cx))
        });
        click(visual, "workspace-broadcast-send-button");
        assert_eq!(events(&harness, visual), vec![send]);
    }

    /// The trigger area is fixed at a height of 36 units from the bottom. The target subtitles and their quantities are always located directly next to the target list.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn mode_trigger_and_target_heading_follow_main_geometry(cx: &mut TestAppContext) {
        let projection = WorkspaceBroadcastBarProjection {
            tab_id: Some(kerminal_core::model::identity::TabId::new()),
            pane_count: 2,
            selected_count: 2,
            targets: vec![
                target("pane-one", "本地主机", true, true, true),
                target("pane-two", "172.16.41.45", false, true, true),
            ],
            ..WorkspaceBroadcastBarProjection::default()
        };
        let (_, visual) = fixture(cx, projection);
        draw(visual);
        let trigger = visual
            .debug_bounds("workspace-broadcast-mode-trigger")
            .expect("mode trigger visible");
        assert_eq!(trigger.size.height, gpui::px(36.));

        click(visual, "workspace-broadcast-mode-trigger");
        assert!(
            visual
                .debug_bounds("workspace-broadcast-target-heading")
                .is_some()
        );
        assert!(
            visual
                .debug_bounds("workspace-broadcast-target-count")
                .is_some()
        );
        let option = visual
            .debug_bounds("workspace-broadcast-mode-option-Current")
            .expect("current mode visible");
        let label = visual
            .debug_bounds("workspace-broadcast-mode-label-Current")
            .expect("mode label visible");
        let detail = visual
            .debug_bounds("workspace-broadcast-mode-detail-Current")
            .expect("mode detail visible");
        assert!(label.right() <= detail.left());
        assert!(detail.right() <= option.right());
    }

    /// After completing the selection for “Current/All”, the menu can be hidden. If chosen as “Custom”, the menu will remain expanded, allowing for sequential selection of targets.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn target_mode_dismissal_matches_selection_workflow(cx: &mut TestAppContext) {
        let tab_id = kerminal_core::model::identity::TabId::new();
        let projection = WorkspaceBroadcastBarProjection {
            tab_id: Some(tab_id.clone()),
            pane_count: 2,
            selected_count: 2,
            targets: vec![
                target("pane-one", "本地主机", true, true, true),
                target("pane-two", "172.16.41.45", false, true, true),
            ],
            ..WorkspaceBroadcastBarProjection::default()
        };
        let (harness, visual) = fixture(cx, projection);

        click(visual, "workspace-broadcast-mode-trigger");
        assert!(
            visual
                .debug_bounds("workspace-broadcast-target-heading")
                .is_some()
        );
        click(visual, "workspace-broadcast-mode-option-Current");
        assert!(
            visual
                .debug_bounds("workspace-broadcast-mode-option-Custom")
                .is_none()
        );

        click(visual, "workspace-broadcast-mode-trigger");
        click(visual, "workspace-broadcast-mode-option-Custom");
        assert!(
            visual
                .debug_bounds("workspace-broadcast-mode-option-All")
                .is_some()
        );

        click(visual, "workspace-broadcast-mode-option-All");
        assert!(
            visual
                .debug_bounds("workspace-broadcast-mode-option-Custom")
                .is_none()
        );
        assert_eq!(
            events(&harness, visual),
            vec![
                WorkspaceBroadcastBarEvent::SetMode {
                    tab_id: tab_id.clone(),
                    mode: WorkspaceBroadcastTargetMode::Current,
                },
                WorkspaceBroadcastBarEvent::SetMode {
                    tab_id: tab_id.clone(),
                    mode: WorkspaceBroadcastTargetMode::Custom,
                },
                WorkspaceBroadcastBarEvent::SetMode {
                    tab_id,
                    mode: WorkspaceBroadcastTargetMode::All,
                },
            ],
        );
    }

    /// After removing duplicate targets through wide windows, the trigger areas, elastic command inputs, and right-side actions will still be displayed on the same line, without any overlap between them.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn wide_window_keeps_trigger_input_and_actions_in_bounds(cx: &mut TestAppContext) {
        let projection = WorkspaceBroadcastBarProjection {
            tab_id: Some(kerminal_core::model::identity::TabId::new()),
            pane_count: 2,
            selected_count: 2,
            targets: vec![
                target("pane-one", "本地主机", true, true, true),
                target("pane-two", "172.16.41.45", false, true, true),
            ],
            draft: "echo hello".to_owned(),
            ..WorkspaceBroadcastBarProjection::default()
        };
        let (_, visual) = fixture(cx, projection);
        visual.simulate_resize(gpui::size(gpui::px(1440.), gpui::px(400.)));
        draw(visual);

        let trigger = visual
            .debug_bounds("workspace-broadcast-mode-trigger")
            .expect("mode trigger visible at wide width");
        let input = visual
            .debug_bounds("workspace-broadcast-draft-input-slot")
            .expect("input visible at wide width");
        let actions = visual
            .debug_bounds("workspace-broadcast-actions")
            .expect("actions visible at wide width");
        assert!(trigger.size.width >= gpui::px(64.));
        assert!(trigger.right() <= input.left());
        assert!(input.size.width >= gpui::px(80.));
        assert!(input.right() <= actions.left());
        assert!(actions.right() <= gpui::px(1440.));
        // In this system, only a uniform gap is used to connect the target selection, input, and
        // action components. If the “N targets” tab is placed between the input and action
        // components, the spacing between them will no longer be equal.
        let trigger_to_input = (input.left() - trigger.right()).to_f64();
        let input_to_actions = (actions.left() - input.right()).to_f64();
        assert!(
            (trigger_to_input - input_to_actions).abs() <= 1.,
            "inconsistent row gaps: trigger-input={trigger_to_input}, input-actions={input_to_actions}"
        );
    }

    /// Open the target popover to view detailed information about all exceptions. The main row input and sending locations are retained for both the three themes and the narrow window mode.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn delivery_feedback_keeps_input_usable_in_all_themes(cx: &mut TestAppContext) {
        use crate::features::workspace_broadcast::WorkspaceBroadcastDeliveryProjection;
        use kerminal_core::preferences::ThemeMode;
        let projection = WorkspaceBroadcastBarProjection {
            tab_id: Some(kerminal_core::model::identity::TabId::new()),
            pane_count: 64,
            selected_count: 64,
            draft: "echo hello".to_owned(),
            result_summary: Some("已发送 32/64；其余目标未发送或结果未知。".to_owned()),
            result_details: (0..64)
                .map(|index| WorkspaceBroadcastDeliveryProjection {
                    title: format!("long-target-name-{index}"),
                    state: "未发送".to_owned(),
                })
                .collect(),
            ..WorkspaceBroadcastBarProjection::default()
        };
        let (harness, visual) = fixture(cx, projection);
        let bar = visual.update(|_, app| harness.read_with(app, |harness, _| harness.bar.clone()));
        click(visual, "workspace-broadcast-mode-trigger");
        draw(visual);
        for mode in [ThemeMode::Light, ThemeMode::Dark, ThemeMode::System] {
            for width in [900., 480.] {
                visual.simulate_resize(gpui::size(gpui::px(width), gpui::px(400.)));
                visual.update(|window, app| {
                    bar.update(app, |_, cx| {
                        crate::theme::apply_theme_mode(mode, window.appearance(), cx);
                    })
                });
                draw(visual);
                let input = visual
                    .debug_bounds("workspace-broadcast-draft-input-slot")
                    .expect("input visible");
                let actions = visual
                    .debug_bounds("workspace-broadcast-actions")
                    .expect("actions visible");
                let details = visual
                    .debug_bounds("workspace-broadcast-deliveries")
                    .expect("details visible");
                assert!(
                    visual
                        .debug_bounds("workspace-broadcast-result-summary")
                        .is_some()
                );
                assert!(input.size.width >= gpui::px(80.));
                assert!(input.right() <= actions.left());
                assert!(actions.right() <= gpui::px(width));
                assert!(details.size.height <= gpui::px(96.));
            }
        }
    }

    /// A complete success will not generate a persistent prompt; the target popover can still be opened and the optional split pane can be viewed.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn successful_result_does_not_show_a_delivery_notice(cx: &mut TestAppContext) {
        let projection = WorkspaceBroadcastBarProjection {
            tab_id: Some(kerminal_core::model::identity::TabId::new()),
            pane_count: 2,
            selected_count: 2,
            draft: "echo hello".to_owned(),
            ..WorkspaceBroadcastBarProjection::default()
        };
        let (_, visual) = fixture(cx, projection);
        draw(visual);
        click(visual, "workspace-broadcast-mode-trigger");
        draw(visual);
        assert!(
            visual
                .debug_bounds("workspace-broadcast-result-summary")
                .is_none()
        );
        assert!(
            visual
                .debug_bounds("workspace-broadcast-deliveries")
                .is_none()
        );
    }

    /// During the cleanup process of sending messages to other tabs, the button is disabled to prevent users from repeatedly sending commands.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn pending_and_busy_broadcasts_reject_repeat_send(cx: &mut TestAppContext) {
        let initial = WorkspaceBroadcastBarProjection {
            tab_id: Some(kerminal_core::model::identity::TabId::new()),
            pane_count: 2,
            selected_count: 2,
            draft: "echo hello".to_owned(),
            ..WorkspaceBroadcastBarProjection::default()
        };
        let (harness, visual) = fixture(cx, initial.clone());
        let bar = visual.update(|_, app| harness.read_with(app, |harness, _| harness.bar.clone()));
        for (pending, busy) in [(true, true), (false, true)] {
            let mut projection = initial.clone();
            projection.command_pending = pending;
            projection.execution_busy = busy;
            visual.update(|window, app| {
                bar.update(app, |bar, cx| bar.set_projection(projection, window, cx));
            });
            draw(visual);
            click(visual, "workspace-broadcast-send-button");
        }
        assert!(
            events(&harness, visual)
                .iter()
                .all(|event| !matches!(event, WorkspaceBroadcastBarEvent::SendCommand { .. }))
        );
    }

    /// Entering in combined text will not trigger any actions; pressing Tab will clear the combined markers, and both the draft text and any subsequent messages will be moved to a new tab.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn composition_enter_and_tab_switch_do_not_send_stale_draft(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler as _;
        let first = kerminal_core::model::identity::TabId::new();
        let projection = WorkspaceBroadcastBarProjection {
            tab_id: Some(first),
            pane_count: 2,
            selected_count: 2,
            draft: "echo old".to_owned(),
            ..WorkspaceBroadcastBarProjection::default()
        };
        let (harness, visual) = fixture(cx, projection.clone());
        let bar = visual.update(|_, app| harness.read_with(app, |harness, _| harness.bar.clone()));
        visual.update(|window, app| {
            bar.update(app, |bar, cx| {
                bar.focus_draft(window, cx);
                bar.draft.update(cx, |input, cx| {
                    input.replace_and_mark_text_in_range(None, "组合文本", None, window, cx);
                });
            })
        });
        draw(visual);
        visual.update(|window, app| {
            bar.update(app, |bar, cx| {
                bar.draft.update(cx, |input, cx| {
                    assert!(input.marked_text_range(window, cx).is_some());
                });
            });
        });
        visual.simulate_keystrokes("enter");
        assert!(
            !events(&harness, visual)
                .iter()
                .any(|event| matches!(event, WorkspaceBroadcastBarEvent::SendCommand { .. }))
        );
        let second = kerminal_core::model::identity::TabId::new();
        let mut next = projection;
        next.tab_id = Some(second.clone());
        next.draft = "echo new".to_owned();
        visual.update(|window, app| {
            bar.update(app, |bar, cx| {
                bar.set_projection(next, window, cx);
                bar.draft.update(cx, |input, cx| {
                    assert!(input.marked_text_range(window, cx).is_none());
                    assert_eq!(input.value().as_ref(), "echo new");
                });
            })
        });
        draw(visual);
        click(visual, "workspace-broadcast-send-button");
        let sends = events(&harness, visual)
            .into_iter()
            .filter(|event| matches!(event, WorkspaceBroadcastBarEvent::SendCommand { .. }))
            .collect::<Vec<_>>();
        assert_eq!(
            sends,
            vec![WorkspaceBroadcastBarEvent::SendCommand { tab_id: second }]
        );
    }

    /// When the sync switch is pressed, the focus of the draft text should not be moved.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn sync_switch_preserves_draft_focus_and_emits_once(cx: &mut TestAppContext) {
        let tab_id = kerminal_core::model::identity::TabId::new();
        let projection = WorkspaceBroadcastBarProjection {
            tab_id: Some(tab_id.clone()),
            pane_count: 2,
            selected_count: 2,
            targets: vec![
                target("pane-one", "本地主机", true, true, true),
                target("pane-two", "172.16.41.45", false, true, true),
            ],
            draft: "echo hello".to_owned(),
            ..WorkspaceBroadcastBarProjection::default()
        };
        let (harness, visual) = fixture(cx, projection);
        let bar = visual.update(|_, app| harness.read_with(app, |harness, _| harness.bar.clone()));
        visual.update(|window, app| bar.update(app, |bar, cx| bar.focus_draft(window, cx)));
        draw(visual);
        let focus_before = visual.update(|window, app| window.focused(app));
        assert!(focus_before.is_some());

        click(visual, "workspace-broadcast-sync-toggle");

        assert_eq!(
            visual.update(|window, app| window.focused(app)),
            focus_before
        );
        assert_eq!(
            events(&harness, visual),
            vec![WorkspaceBroadcastBarEvent::ToggleSync { tab_id }],
        );
    }
}

/// Budget submissions are processed in UTF-8 byte format. Empty characters will result in submission being rejected. Multibyte drafts within the specified boundary can still be submitted.
///
/// @author kongweiguang
#[test]
fn draft_validation_uses_utf8_budget_without_truncating_text() {
    use crate::features::workspace_broadcast::broadcast_draft_error;
    assert!(broadcast_draft_error(&"x".repeat(16 * 1024)).is_none());
    assert!(broadcast_draft_error(&"x".repeat(16 * 1024 + 1)).is_some());
    assert!(broadcast_draft_error(&"中".repeat(5461)).is_none());
    assert!(broadcast_draft_error(&"中".repeat(5462)).is_some());
    assert!(broadcast_draft_error("echo\0unsafe").is_some());
}
