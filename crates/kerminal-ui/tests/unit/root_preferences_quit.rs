//! 隐藏设置草稿请求退出时的可见确认与取消回归，以及设置标签生命周期（单例、脏稿守卫、主机弹框挂起恢复与批量关闭）。
//!
//! @author kongweiguang

use gpui_kit::TestAppContext;

use super::{fixture, settle};
use crate::{
    features::preferences::PreferencesEvent,
    root::{QuitIntent, RootConfirmationOwner, RootHostLifecycle},
};

/// 从真实订阅发出隐藏面板的确认请求，验证取消后不再占用退出意图或派发宿主收尾。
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

/// 连接模态不能被后台确认抢占；取消原退出后允许用户继续处理当前主机表单。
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

/// 运维、文件、认证、片段和 Quick Open 的呈现与键盘优先级必须一致，不能留下隐藏退出确认。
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

/// 取消 effect 到达前仍由旧退出请求占位，队列中的新更新请求不能先开始再被旧取消撤销。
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

/// 单例设置标签：重复打开不创建重复标签且保留原分类；非活动脏稿关闭自动切回设置展示确认卡。
///
/// @author kongweiguang
#[gpui_kit::test]
fn settings_tab_singleton_preserves_section_and_guards_dirty_close(app: &mut TestAppContext) {
    use crate::{features::workspace_tabs::WorkspaceTabEvent, root::CenterPanel};

    let (runtime, root, _, _, visual) = fixture(app);
    settle(&runtime, visual);

    // 1. 首次打开设置标签并切到「工具栏」分类。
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

    // 2. 切回终端再重新激活设置标签：不重复建标签且保留「工具栏」分类。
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

    // 3. 切离设置标签后对无脏稿的设置标签触发关闭，直接收起而不切回设置页。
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

    // 4. 打开设置并进入 Profile 表单制造未保存草稿，切回终端后关闭设置标签应自动切回设置并弹出确认卡。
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

/// 从主机编辑弹框跳转至设置（Profile 管理）时挂起弹框并展示返回条；点击返回或关闭设置后无缝恢复弹框。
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

    // 触发 ReturnToHostEditorRequested：走统一关闭流，收起设置标签并恢复主机编辑弹框。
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

/// 批量关闭同时命中共享 SFTP 工作台与设置临时标签时，统一收起两类临时标签并拒绝临时标签作为锚点。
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

    // 临时设置标签作为锚点时必须被拒绝，两类临时标签保持打开。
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

    // 仅含临时标签的批量关闭直接收起 SFTP 工作台与设置标签。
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

/// 上边停靠面板的拖动高度记录与布局恢复对称写入和还原 `top_panel_height`。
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

/// 主机编辑挂起跳转设置后：切离设置再尝试打开主机编辑器应恢复挂起弹框而非静默拒绝；
/// 从共享 SFTP 工作台打开设置并关闭时应还原 `CenterPanel::Files` 而非强行重置为终端。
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
            // 1. 激活共享 SFTP 工作台背景，再模拟主机编辑模态打开并跳转到设置 Profile。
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

            // 2. 用户不关设置直接返回并关闭设置时，挂起的主机弹框恢复且底层保留 Files（共享 SFTP）而非强行改回 Terminal。
            root.close_preferences_tab(window, cx);
            assert!(!root.preferences_tab_open);
            assert!(root.connections_modal_is_active());
            assert!(
                root.center_panel == CenterPanel::Files || root.files_pane.is_none(),
                "当存在共享 SFTP 工作台时返回主机编辑不应强行覆盖中心页为 Terminal"
            );

            // 3. 再次挂起后，若用户切回终端并再次触发 prepare_connection_editor_modal，应主动恢复展示挂起弹框而非静默无响应。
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
