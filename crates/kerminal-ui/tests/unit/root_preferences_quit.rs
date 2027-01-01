//! Hide the settings for confirmation and cancellation when exiting the draft mode, as well as configure the tag lifecycle (singleton, dirty draft protection, host pop-up suspension recovery, and batch disabling).
//!
//! @author kongweiguang

use gpui_kit::TestAppContext;

use super::{fixture, settle};
use crate::{
    features::preferences::PreferencesEvent,
    root::{QuitIntent, RootConfirmationOwner, RootHostLifecycle},
};

/// Send a confirmation request for the hidden panel from the real subscription. Verify that canceling it will no longer occupy the exit intention or require the host to perform cleanup tasks.
///
/// @author kongweiguang
#[gpui_kit::test]
fn hidden_preferences_quit_confirmation_opens_and_cancel_keeps_app_running(
    app: &mut TestAppContext,
) {
    let (runtime, root, _, _, visual) = fixture(app);
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            assert!(!root.preferences_tab_open);
            root.pending_quit_intent = Some(QuitIntent::Exit);
            root.preferences_panel.update(cx, |_, cx| {
                cx.emit(PreferencesEvent::QuitConfirmationRequested);
            });
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            assert!(root.preferences_tab_open);
            assert!(root.preferences_tab_is_selected());
            assert_eq!(root.pending_quit_intent, Some(QuitIntent::Exit));
            assert_eq!(root.host_lifecycle, RootHostLifecycle::Running);
            assert!(!root.host_shutdown_requested);
            root.preferences_panel
                .update(cx, |panel, cx| panel.cancel_quit(cx));
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert!(root.preferences_tab_open);
            assert!(root.preferences_tab_is_selected());
            assert!(root.pending_quit_intent.is_none());
            assert!(!root.quit_ready_emitted);
            assert!(!root.host_shutdown_requested);
        });
    });
}

/// The connection mode cannot be preempted by the backend; canceling the original exit allows users to continue processing the current host form.
///
/// @author kongweiguang
#[gpui_kit::test]
fn blocked_preferences_quit_confirmation_releases_pending_intent(app: &mut TestAppContext) {
    let (runtime, root, _, _, visual) = fixture(app);
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            root.connections_modal_open = true;
            root.pending_quit_intent = Some(QuitIntent::Exit);
            root.preferences_panel.update(cx, |_, cx| {
                cx.emit(PreferencesEvent::QuitConfirmationRequested);
            });
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert!(root.connections_modal_open);
            assert!(!root.preferences_tab_open);
            assert!(root.pending_quit_intent.is_none());
            assert_eq!(root.host_lifecycle, RootHostLifecycle::Running);
            assert!(!root.quit_ready_emitted);
            assert!(!root.host_shutdown_requested);
            assert!(root.status.is_some());
        });
    });
}

/// The presentation of operations, files, authentication, segments, and Quick Open must be consistent with the keyboard priorities. There should be no hidden exit confirmations.
///
/// @author kongweiguang
#[gpui_kit::test]
fn existing_modal_owners_keep_preferences_quit_confirmation_hidden_and_cancel_exit(
    app: &mut TestAppContext,
) {
    #[derive(Clone, Copy, Debug)]
    enum ExistingModal {
        ConnectionPrompt,
        RootConfirmation(RootConfirmationOwner),
        Snippet,
        QuickOpen,
    }
    let (runtime, root, _, _, visual) = fixture(app);
    settle(&runtime, visual);
    for modal in [
        ExistingModal::ConnectionPrompt,
        ExistingModal::RootConfirmation(RootConfirmationOwner::Operations),
        ExistingModal::RootConfirmation(RootConfirmationOwner::FileDelete),
        ExistingModal::RootConfirmation(RootConfirmationOwner::Editor),
        ExistingModal::Snippet,
        ExistingModal::QuickOpen,
    ] {
        visual.update(|_, app| {
            root.update(app, |root, cx| {
                root.connection_prompt_modal_open = false;
                root.root_confirmation_owner = None;
                root.snippet_editor_modal_open = false;
                root.quick_open_modal_open = false;
                match modal {
                    ExistingModal::ConnectionPrompt => root.connection_prompt_modal_open = true,
                    ExistingModal::RootConfirmation(owner) => {
                        root.root_confirmation_owner = Some(owner);
                    }
                    ExistingModal::Snippet => root.snippet_editor_modal_open = true,
                    ExistingModal::QuickOpen => root.quick_open_modal_open = true,
                }
                root.pending_quit_intent = Some(QuitIntent::Exit);
                root.preferences_panel.update(cx, |_, cx| {
                    cx.emit(PreferencesEvent::QuitConfirmationRequested);
                });
            });
        });
        settle(&runtime, visual);
        visual.update(|_, app| {
            root.update(app, |root, _| {
                assert!(!root.preferences_tab_open, "{modal:?}");
                assert!(root.pending_quit_intent.is_none(), "{modal:?}");
                assert!(!root.host_shutdown_requested);
                assert!(!root.quit_ready_emitted);
                match modal {
                    ExistingModal::ConnectionPrompt => assert!(root.connection_prompt_modal_open),
                    ExistingModal::RootConfirmation(owner) => {
                        assert_eq!(root.root_confirmation_owner, Some(owner));
                    }
                    ExistingModal::Snippet => assert!(root.snippet_editor_modal_open),
                    ExistingModal::QuickOpen => assert!(root.quick_open_modal_open),
                }
            });
        });
    }
}

/// The cancel effect remains in the placeholder state before it reaches the destination. New updates in the queue cannot start before the old cancel request is canceled.
///
/// @author kongweiguang
#[gpui_kit::test]
fn deferred_preferences_cancellation_keeps_original_quit_intent_until_its_receipt(
    app: &mut TestAppContext,
) {
    let (runtime, root, _, _, visual) = fixture(app);
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.connections_modal_open = true;
            root.pending_quit_intent = Some(QuitIntent::Exit);
            root.show_preferences_quit_confirmation(window, cx);
            assert_eq!(root.pending_quit_intent, Some(QuitIntent::Exit));
            assert!(!root.request_quit(
                QuitIntent::RestartForUpdate {
                    version: "queued-new-request".to_owned(),
                },
                cx,
            ));
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert!(root.pending_quit_intent.is_none());
            assert!(!root.quit_ready_emitted);
            assert!(!root.host_shutdown_requested);
        });
    });
}

/// Singleton tag settings: When opened repeatedly, no duplicate tags will be created; the original classification will remain intact. For inactive “dirty sheets”, the automatic switching back to the original setting will be disabled, and a confirmation screen will be displayed.
///
/// @author kongweiguang
#[gpui_kit::test]
fn settings_tab_singleton_preserves_section_and_guards_dirty_close(app: &mut TestAppContext) {
    use crate::{features::workspace_tabs::WorkspaceTabEvent, root::CenterPanel};

    let (runtime, root, _, _, visual) = fixture(app);
    settle(&runtime, visual);

    // 1. Open the Settings tab for the first time, and then switch to the “Toolbar” section.
    let prefs_tab_id = visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.open_preferences_tab(window, cx);
            assert!(root.preferences_tab_open);
            assert!(root.preferences_tab_is_selected());
            assert_eq!(root.center_panel, CenterPanel::Preferences);
            assert_eq!(
                root.visible_workspace_tab_id(),
                Some(root.preferences_tab_id.clone())
            );
            root.preferences_panel
                .update(cx, |panel, cx| panel.show_toolbar(cx));
            root.preferences_tab_id.clone()
        })
    });
    settle(&runtime, visual);

    // 2. Return to the terminal and re-activate the tags. Make sure that no duplicate tags are created, and keep the “Toolbar” category intact.
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.set_center_panel(CenterPanel::Terminal, window, cx);
            assert!(root.preferences_tab_open);
            assert!(!root.preferences_tab_is_selected());

            root.open_preferences_tab(window, cx);
            assert!(root.preferences_tab_is_selected());
            assert_eq!(root.preferences_tab_id, prefs_tab_id);
        });
        window.draw(app).clear(app);
        let selector = format!("workspace-tab-hitbox-{}", prefs_tab_id.as_str());
        assert!(
            window.debug_selector_bounds(&selector).is_some(),
            "设置标签必须在顶部标签栏中渲染"
        );
        let toolbar_section: gpui_kit::ElementId = "preferences-toolbar".into();
        assert!(
            gpui_kit::base::test_support::snapshots(window)
                .into_iter()
                .any(|node| node.path().contains(&toolbar_section)),
            "重复激活设置标签必须保留原「工具栏」分类而不重置回外观页"
        );
    });

    // 3. After the tag is removed, the setting will be disabled for items without any dirty versions. The item will be directly dismissed, without going back to the settings page.
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.set_center_panel(CenterPanel::Terminal, window, cx);
            root.handle_workspace_tab_event(
                &WorkspaceTabEvent::Close(prefs_tab_id.clone()),
                window,
                cx,
            );
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert!(!root.preferences_tab_open);
            assert_eq!(root.center_panel, CenterPanel::Terminal);
        });
    });

    // 4. Open the settings and enter the Profile section. If there is a draft saved in the “Profile” section, after returning to the terminal and closing the settings tab, the settings should automatically be restored, and a confirmation dialog box will appear.
    let create_button_center = visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.open_preferences_tab(window, cx);
            root.preferences_panel
                .update(cx, |panel, cx| panel.show_profiles(cx));
        });
        window.draw(app).clear(app);
        let create_id: gpui_kit::ElementId = "profile-create".into();
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| node.path().contains(&create_id))
            .expect("Profile 页面必须渲染新建按钮")
            .bounds()
            .center()
    });
    visual.simulate_click(create_button_center, gpui_kit::Modifiers::none());
    settle(&runtime, visual);

    let name_field_center = visual.update(|window, app| {
        window.draw(app).clear(app);
        window
            .debug_selector_bounds("profile-name-field")
            .expect("新建 Profile 后必须渲染名称输入框")
            .center()
    });
    visual.simulate_click(name_field_center, gpui_kit::Modifiers::none());
    visual.simulate_input("Dirty Profile");
    settle(&runtime, visual);

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.set_center_panel(CenterPanel::Terminal, window, cx);
            let tab_id = root.preferences_tab_id.clone();
            root.handle_workspace_tab_event(&WorkspaceTabEvent::Close(tab_id), window, cx);
            assert!(root.preferences_tab_open);
            assert!(root.preferences_tab_is_selected());
            assert!(root.preferences_panel.read(cx).has_leave_confirmation());
        });
    });
}

/// When navigating from the host editing interface to the settings section (Profile Management), the dialog box will be paused, and a return button will be displayed. After clicking the return button or closing the settings section, the dialog box will resume its normal state.
///
/// @author kongweiguang
#[gpui_kit::test]
fn connections_modal_suspends_for_settings_tab_and_resumes_on_return(app: &mut TestAppContext) {
    use crate::features::connections::ConnectionsEvent;

    let (runtime, root, _, _, visual) = fixture(app);
    settle(&runtime, visual);

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.connections_modal_open = true;
            assert!(root.connections_modal_is_active());
            crate::root::connections::handle_connections_event(
                root,
                &ConnectionsEvent::OpenProfileSettings,
                window,
                cx,
            );
            assert!(root.connections_modal_open);
            assert!(root.connections_modal_suspended_for_preferences);
            assert!(!root.connections_modal_is_active());
            assert!(root.preferences_tab_open);
            assert!(root.preferences_tab_is_selected());
        });
        window.draw(app).clear(app);
        let return_bar: gpui_kit::ElementId = "preferences-return-to-host-editor".into();
        let profiles_panel: gpui_kit::ElementId = "preferences-profiles".into();
        let snapshots = gpui_kit::base::test_support::snapshots(window);
        assert!(
            snapshots
                .iter()
                .any(|node| node.path().contains(&return_bar)),
            "从主机编辑跳转至设置页必须展示返回主机编辑上下文条"
        );
        assert!(
            snapshots
                .iter()
                .any(|node| node.path().contains(&profiles_panel)),
            "OpenProfileSettings 必须直接打开 Profiles 分类"
        );
    });
    settle(&runtime, visual);

    // Trigger ReturnToHostEditorRequested: Close all streams simultaneously, hide the settings panel, and restore the host editing dialog box.
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            root.preferences_panel.update(cx, |_, cx| {
                cx.emit(PreferencesEvent::ReturnToHostEditorRequested);
            });
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert!(!root.preferences_tab_open);
            assert!(root.connections_modal_open);
            assert!(!root.connections_modal_suspended_for_preferences);
            assert!(root.connections_modal_is_active());
        });
    });
}

/// When multiple temporary labels are deleted simultaneously, those labels that also match the shared SFTP workspace and those set as temporary tags will be removed together. In such cases, temporary labels cannot be used as anchors anymore.
///
/// @author kongweiguang
#[gpui_kit::test]
fn batch_close_handles_both_transient_tabs_and_rejects_transient_anchor(app: &mut TestAppContext) {
    use crate::features::workspace_tabs::{WorkspaceCloseBatchIntent, WorkspaceTabEvent};
    use kerminal_domain::identity::TabId;

    let (runtime, root, _, _, visual) = fixture(app);
    settle(&runtime, visual);

    let (sftp_id, prefs_id) = visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.sftp_workbench_tab_open = true;
            root.open_preferences_tab(window, cx);
            (
                root.sftp_workbench_tab_id.clone(),
                root.preferences_tab_id.clone(),
            )
        })
    });
    settle(&runtime, visual);

    // Temporary tags must be rejected as anchors. Two types of temporary tags remain open.
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let invalid = WorkspaceTabEvent::CloseBatch(WorkspaceCloseBatchIntent::Others {
                keep_tab_id: prefs_id.clone(),
                tab_ids: vec![sftp_id.clone()],
            });
            assert!(!root.handle_workspace_tab_event(&invalid, window, cx));
            assert!(root.sftp_workbench_tab_open);
            assert!(root.preferences_tab_open);
        });
    });

    // Batch disabling of SFTP workstations with only temporary tags is performed, along with the corresponding settings.
    let keep_id = TabId::new();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let batch = WorkspaceTabEvent::CloseBatch(WorkspaceCloseBatchIntent::Others {
                keep_tab_id: keep_id,
                tab_ids: vec![sftp_id.clone(), prefs_id.clone()],
            });
            root.handle_workspace_tab_event(&batch, window, cx);
        });
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            assert!(!root.sftp_workbench_tab_open);
            assert!(!root.preferences_tab_open);
        });
    });
}

/// The dragging height of the upper docking panel is recorded, and the layout is restored to symmetry through writing and restoration `top_panel_height`.
///
/// @author kongweiguang
#[gpui_kit::test]
fn top_panel_height_records_and_restores_layout_intent(app: &mut TestAppContext) {
    use kerminal_application::preferences::{ToolRailPanelPlacement, ToolRailToolId};

    let (runtime, root, _, _, visual) = fixture(app);
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let mut settings = root.current_tool_rail_settings();
            settings
                .panel_placements
                .insert(ToolRailToolId::Logs, ToolRailPanelPlacement::Top);
            if let Some(snapshot) = root.settings_snapshot.as_mut() {
                snapshot.tool_rail = settings.clone();
            }
            root.tool_rail_state.toggle(&settings, ToolRailToolId::Logs);
            root.record_user_top_height(ToolRailToolId::Logs, gpui_kit::px(310.0), cx);
            assert_eq!(root.current_workbench_layout_intent().top_panel_height, 310);

            let mut restored = root.current_workbench_layout_intent();
            restored.top_panel_height = 260;
            root.restore_workbench_layout(&restored, cx);
            assert_eq!(root.workbench_top_restore_height, Some(gpui_kit::px(260.0)));
            assert!(root.workbench_top_restore_pending);

            let panels = root.tool_rail_state.project(&settings).panels;
            assert_eq!(panels.top, Some(ToolRailToolId::Logs));
            let _ = window;
        });
    });
}

/// After the host editor’s suspension settings are modified: try disabling these settings again to
/// open the host editor. In this case, a suspension dialog box should appear instead of an
/// immediate rejection. If you open the settings from the shared SFTP interface and disable them,
/// `CenterPanel::Files` should be restored instead of being forcibly reset to the terminal state.
///
/// @author kongweiguang
#[gpui_kit::test]
fn suspended_host_editor_restores_on_reentry_and_preserves_non_terminal_center(
    app: &mut TestAppContext,
) {
    use crate::features::connections::ConnectionsEvent;
    use crate::root::CenterPanel;

    let (runtime, root, _, _, visual) = fixture(app);
    settle(&runtime, visual);

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            // 1. Activate the background of the shared SFTP interface. Then, simulate the host editing modal and navigate to the “Settings” section to modify the profile settings.
            root.sftp_workbench_tab_open = true;
            root.files_workspace_selection =
                crate::root::workspace_files::FilesWorkspaceSelection::Workbench;
            root.center_panel = CenterPanel::Files;
            root.connections_modal_open = true;
            crate::root::connections::handle_connections_event(
                root,
                &ConnectionsEvent::OpenProfileSettings,
                window,
                cx,
            );
            assert!(root.connections_modal_suspended_for_preferences);
            assert!(root.preferences_tab_is_selected());

            // 2. When users return directly without closing the settings, the pop-up window for the suspended host will reappear. The system will still keep the “Files” option available (for shared SFTP access), rather than forcing the user back to the Terminal interface.
            root.close_preferences_tab(window, cx);
            assert!(!root.preferences_tab_open);
            assert!(root.connections_modal_is_active());
            assert!(
                root.center_panel == CenterPanel::Files || root.files_pane.is_none(),
                "当存在共享 SFTP 工作台时返回主机编辑不应强行覆盖中心页为 Terminal"
            );

            // 3. After suspending again, if the user returns to the terminal and triggers prepare_connection_editor_modal once more, the suspended dialog box should be displayed again, rather than remaining unresponsive.
            crate::root::connections::handle_connections_event(
                root,
                &ConnectionsEvent::OpenProfileSettings,
                window,
                cx,
            );
            assert!(root.connections_modal_suspended_for_preferences);
            root.set_center_panel(CenterPanel::Terminal, window, cx);
            assert!(!root.prepare_connection_editor_modal(window, cx));
            assert!(!root.connections_modal_suspended_for_preferences);
            assert!(root.connections_modal_is_active());
            assert!(root.status.is_some());
        });
    });
}
