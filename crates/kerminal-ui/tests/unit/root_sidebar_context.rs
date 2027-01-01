//! The layout on the left rail is isolated from the data lifecycle on the right rail during regression; both files and session ports operate in memory.
//!
//! @author kongweiguang

use super::*;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::{cell::RefCell, rc::Rc};

use gpui_kit::{px, size};
use kerminal_application::plugins::{
    ContentDescriptor, ContentTypeId, PluginDescriptor, PluginId, PluginRegistryBuilder,
    ToolDescriptor, ToolId,
};
use kerminal_application::preferences::{ThemeMode, ToolRailPanelPlacement, ToolRailToolId};
use kerminal_domain::files::{DirectoryListing, FileEntryKind};

// The SharedCommandService fixture should be declared only once at the root level of the crate. Using the `use` directive here prevents duplicate loading of the component.
use crate::root_commands_service;

/// The host command "fixture" has many return components. Using aliases makes the function signatures more readable.
type CommandsFixture<'a> = (
    Runtime,
    Entity<RootView>,
    Arc<CapturingSessions>,
    Arc<TemporaryTargets>,
    &'a mut VisualTestContext,
    Arc<root_commands_service::CatalogCalls>,
);

/// Use the Memory Command Service to create actual CommandsView instances. During verification, the user directory is not used for reading data.
///
/// @author kongweiguang
fn fixture_with_commands(app: &mut TestAppContext) -> CommandsFixture<'_> {
    let calls = Rc::new(RefCell::new(None));
    let calls_slot = calls.clone();
    let fixture = fixture_with_configuration_and_services(
        app,
        Arc::new(SidebarConfiguration::default()),
        move |services| {
            let (commands, catalog_calls) =
                root_commands_service::empty_commands_service_with_calls(services.sessions.clone());
            *calls_slot.borrow_mut() = Some(catalog_calls);
            services
                .with_plugins(Arc::new(
                    kerminal_application::plugins::PluginRegistry::builtin().unwrap(),
                ))
                .with_commands(Arc::new(commands))
        },
    );
    let calls = calls
        .borrow_mut()
        .take()
        .expect("commands fixture attaches catalog counters");
    let (runtime, root, sessions, temporary, visual) = fixture;
    (runtime, root, sessions, temporary, visual, calls)
}

/// Create a real Root using a contribution directory with explicit start and stop operations; all
/// other core contributions remain statically registered under `kerminal`. This ensures that if a
/// fragment or tool's entry bypasses the gate, it will actually switch to the corresponding host,
/// rather than being masked due to missing services.
///
/// @author kongweiguang
fn fixture_with_disabled_contributions<'a>(
    app: &'a mut TestAppContext,
    disabled: &[&str],
) -> (Runtime, Entity<RootView>, &'a mut VisualTestContext) {
    let disabled_set: Vec<String> = disabled.iter().map(|item| (*item).to_owned()).collect();
    let fixture = fixture_with_configuration_and_services(
        app,
        Arc::new(SidebarConfiguration::default()),
        move |services| {
            let mut builder = PluginRegistryBuilder::new();
            let kerminal = PluginId::new("kerminal").expect("core provider id");
            let disabled_provider = PluginId::new("test.disabled").expect("disabled provider id");
            builder.register_provider(PluginDescriptor::builtin(
                kerminal.clone(),
                "Kerminal",
                false,
            ));
            builder.register_provider(PluginDescriptor::new(
                disabled_provider.clone(),
                "Disabled",
                false,
            ));
            let commands_provider = if disabled_set.iter().any(|item| item == "commands") {
                disabled_provider.clone()
            } else {
                kerminal.clone()
            };
            builder.register_content_type(ContentDescriptor::new(
                ContentTypeId::new("commands").expect("valid content id"),
                commands_provider,
                "Commands",
            ));
            for (id, name) in [
                ("agentLauncher", "Agent"),
                ("sftp", "SFTP"),
                ("snippets", "Snippets"),
                ("tmux", "tmux"),
                ("ports", "Port forwarding"),
                ("system", "System"),
                ("logs", "Logs"),
                ("containers", "Containers"),
                ("context", "Context"),
            ] {
                let provider = if disabled_set.iter().any(|item| item == id) {
                    disabled_provider.clone()
                } else {
                    kerminal.clone()
                };
                builder.register_tool(ToolDescriptor::new(
                    ToolId::new(id).expect("valid tool id"),
                    provider,
                    name,
                    None,
                ));
            }
            let registry = builder.freeze().expect("valid test registry");
            let (commands, _) =
                root_commands_service::empty_commands_service_with_calls(services.sessions.clone());
            services
                .with_plugins(Arc::new(registry))
                .with_commands(Arc::new(commands))
        },
    );
    let (runtime, root, _, _, visual) = fixture;
    (runtime, root, visual)
}

/// The segment directory is unrelated to terminal sessions. Switching terminals only rereads data related to the session, and the global directory should not be restarted.
///
/// @author kongweiguang
#[gpui_kit::test]
fn switching_terminal_does_not_reload_snippet_catalog(app: &mut TestAppContext) {
    let (runtime, root, _, _, visual, calls) = fixture_with_commands(app);
    // Initial construction has begun, and the segment directory is being read. We will wait for the actual acknowledgment before recording the baseline, to avoid miscounting the first load as part of a switching action.
    for _ in 0..10 {
        if calls.snippet_lists.load(Ordering::Acquire) > 0 {
            break;
        }
        settle(&runtime, visual);
    }
    let before = calls.snippet_lists.load(Ordering::Acquire);
    assert!(
        before > 0,
        "fixture must load the snippet catalog before switching terminals"
    );

    visual.update(|_, app| {
        root.update(app, |root, cx| {
            let commands = root.commands_view.clone().expect("commands view");
            commands.update(cx, |view, cx| view.set_session(Some(SessionId::new()), cx));
        });
    });
    settle(&runtime, visual);
    assert_eq!(
        calls.snippet_lists.load(Ordering::Acquire),
        before,
        "switching terminal must not reread the session-independent snippet catalog"
    );
}

/// The global workflow directory is only loaded when needed for the first time. Subsequent changes to terminals should avoid reloading the directory, to prevent any unnecessary synchronization operations in case the Workflows have no relevant content.
///
/// @author kongweiguang
#[gpui_kit::test]
fn switching_terminal_does_not_reload_global_catalogs(app: &mut TestAppContext) {
    let (runtime, root, _, _, visual, calls) = fixture_with_commands(app);
    // The segment directory is loaded during the panel construction process. The workflow directory is not yet available at this time, and it will be populated only when the terminal is switched between different modes for the first time.
    for _ in 0..10 {
        if calls.snippet_lists.load(Ordering::Acquire) > 0 {
            break;
        }
        settle(&runtime, visual);
    }
    let snippets_before = calls.snippet_lists.load(Ordering::Acquire);
    assert!(
        snippets_before > 0,
        "fixture must load the snippet catalog before switching terminals"
    );
    assert_eq!(
        calls.workflow_lists.load(Ordering::Acquire),
        0,
        "workflow catalog must not load before the panel has a session"
    );

    visual.update(|_, app| {
        root.update(app, |root, cx| {
            let commands = root.commands_view.clone().expect("commands view");
            commands.update(cx, |view, cx| view.set_session(Some(SessionId::new()), cx));
        });
    });
    settle(&runtime, visual);
    assert_eq!(
        calls.workflow_lists.load(Ordering::Acquire),
        1,
        "first session change must load the global workflow catalog once"
    );

    visual.update(|_, app| {
        root.update(app, |root, cx| {
            let commands = root.commands_view.clone().expect("commands view");
            commands.update(cx, |view, cx| view.set_session(Some(SessionId::new()), cx));
        });
    });
    settle(&runtime, visual);
    assert_eq!(
        calls.workflow_lists.load(Ordering::Acquire),
        1,
        "switching terminals must not reread the global workflow catalog"
    );
    assert_eq!(calls.snippet_lists.load(Ordering::Acquire), snippets_before);
}

/// The page action waits for the test platform to submit a window activation callback, and then
/// initiates the process from the already drawn main workspace focus. This is consistent with the
/// real mouse entering the workspace. The production mode gate is retained, and it does not rely on
/// the active coverage provided by the acceptance build.
fn activate_commands_surface(root: &Entity<RootView>, visual: &mut VisualTestContext) {
    visual.update(|window, app| {
        window.activate_window();
        window.focus(&root.read(app).focus_handle.clone(), app);
    });
    visual.run_until_parked();
    visual.update(|window, app| {
        window.draw(app).clear(app);
        root.update(app, |root, cx| {
            assert!(
                !root.tool_panel_overlay_focus_is_blocked(window, cx),
                "command fixture must own input: active={}, preferences={}, connections={}, confirmation={}, prompt={}",
                window.is_window_active(),
                root.preferences_tab_is_selected(),
                root.connections_modal_open,
                root.root_confirmation_owner.is_some(),
                root.connection_prompt_modal_open,
            );
        });
    });
}

/// Verify the mounting of the text through actual accessible controls; ordinary ElementIds do not
/// belong to the debug_selector query domain of GPUI. Check the visible controls within the text to
/// avoid false passes where only the central routing status is correct, but the actual content is
/// empty.
fn assert_snippets_content_is_visible(visual: &mut VisualTestContext) {
    visual.update(|window, app| {
        window.draw(app).clear(app);
        let host: gpui_kit::ElementId = "command-snippets-view".into();
        assert!(
            gpui_kit::base::test_support::snapshots(window)
                .into_iter()
                .any(|node| node.visible() && node.path().contains(&host)),
            "snippet content must have a visible control in its actual host",
        );
    });
}

/// The testing platform does not have a system frame cycle. The next frame and rendering are
/// explicitly alternated, covering the host switching and bounded focus transitions. Only waiting
/// tasks cannot execute on_next_frame; neither do they allow the testing to set the focus for the
/// production path.
fn settle_snippets_host_frames(runtime: &Runtime, visual: &mut VisualTestContext) {
    for _ in 0..6 {
        visual.update(|window, app| {
            window.simulate_next_frame(app);
            window.draw(app).clear(app);
        });
        settle(runtime, visual);
    }
}

/// Normal page actions only target existing entities; explicit tool migrations and changes in window size do not require repeated mounting.
///
/// @author kongweiguang
#[gpui_kit::test]
fn snippets_navigation_keeps_one_entity_across_hosts_and_resize(app: &mut TestAppContext) {
    let (runtime, root, sessions, _, visual, _) = fixture_with_commands(app);
    settle(&runtime, visual);
    visual.simulate_resize(size(px(1500.), px(900.)));
    activate_commands_surface(&root, visual);
    let entity_id = visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.open_plugin_page("commands", window, cx).unwrap();
            let commands = root.commands_view.clone().expect("commands view");
            commands.update(cx, |view, cx| view.select_workflows(cx));
            root.open_plugin_page("commands", window, cx).unwrap();
            assert_eq!(root.center_panel, CenterPanel::Commands);
            commands.entity_id()
        })
    });
    settle(&runtime, visual);
    visual.update(|window, app| window.draw(app).clear(app));
    assert_snippets_content_is_visible(visual);

    for collapsed in [true, false] {
        visual.update(|_, app| {
            root.update(app, |root, cx| {
                root.set_host_sidebar_collapsed(collapsed, cx);
                assert_eq!(root.center_panel, CenterPanel::Commands);
                assert_eq!(root.commands_view.as_ref().unwrap().entity_id(), entity_id);
            });
        });
        settle(&runtime, visual);
        visual.update(|window, app| window.draw(app).clear(app));
        assert_snippets_content_is_visible(visual);
    }

    for width in [800., 1500.] {
        visual.simulate_resize(size(px(width), px(900.)));
        visual.update(|window, app| window.draw(app).clear(app));
        visual.update(|window, app| {
            root.update(app, |root, cx| {
                assert_eq!(root.center_panel, CenterPanel::Commands);
                assert_eq!(root.commands_view.as_ref().unwrap().entity_id(), entity_id);
                assert!(!root.snippets_mounted_in_tool_rail(window, cx));
            });
        });
    }

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.toggle_tool_rail_panel(ToolRailToolId::Snippets, window, cx);
            assert_eq!(root.center_panel, CenterPanel::Terminal);
            assert_eq!(root.commands_view.as_ref().unwrap().entity_id(), entity_id);
        });
    });
    settle(&runtime, visual);
    visual.update(|window, app| window.draw(app).clear(app));
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            assert!(root.snippets_mounted_in_tool_rail(window, cx));
            root.open_plugin_page("commands", window, cx).unwrap();
            assert_eq!(root.center_panel, CenterPanel::Terminal);
            assert_eq!(root.commands_view.as_ref().unwrap().entity_id(), entity_id);
            root.right_dock_collapsed = true;
            root.open_plugin_page("commands", window, cx).unwrap();
            assert!(!root.right_dock_collapsed);
            assert_eq!(root.commands_view.as_ref().unwrap().entity_id(), entity_id);
        });
    });
    visual.update(|window, app| window.draw(app).clear(app));
    assert_snippets_content_is_visible(visual);

    for width in [800., 1500.] {
        visual.simulate_resize(size(px(width), px(900.)));
        visual.update(|window, app| window.draw(app).clear(app));
        settle(&runtime, visual);
        visual.update(|window, app| {
            root.update(app, |root, cx| {
                assert_eq!(root.center_panel, CenterPanel::Terminal);
                assert_eq!(root.commands_view.as_ref().unwrap().entity_id(), entity_id);
                assert!(root.snippets_mounted_in_tool_rail(window, cx));
            });
        });
    }

    let target = SessionTarget::Ssh(SshSessionTarget {
        host_id: HostId::new(),
        working_directory: None,
        command: None,
    });
    *sessions.live.lock().unwrap() = Some(LiveSession::new(target.clone()));
    let pane_id = open_live_terminal(&root, visual, target);
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.open_plugin_page("commands", window, cx).unwrap();
            let tab_entity = root.commands_view.as_ref().unwrap().entity_id();
            assert_ne!(tab_entity, entity_id);
            assert_eq!(root.center_panel, CenterPanel::Terminal);
            assert_eq!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .snapshot()
                    .focused_pane_id
                    .as_ref(),
                Some(&pane_id),
            );
            root.open_plugin_page("commands", window, cx).unwrap();
            assert_eq!(root.commands_view.as_ref().unwrap().entity_id(), tab_entity);
        });
    });
}

/// Use the real title bar to click between two hosts. Keep the query, entity, and focus intact, and reject any attempts to pass through the setting modal.
///
/// @author kongweiguang
#[gpui_kit::test]
fn snippet_host_buttons_preserve_view_and_respect_modal(app: &mut TestAppContext) {
    use crate::features::commands::SnippetHostMoveRequested;

    let (runtime, root, _, _, visual, _) = fixture_with_commands(app);
    settle(&runtime, visual);
    visual.simulate_resize(size(px(1500.), px(900.)));
    activate_commands_surface(&root, visual);
    let (entity_id, search_focus) = visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.open_plugin_page("commands", window, cx).unwrap();
            let commands = root.commands_view.clone().expect("commands view");
            commands.update(cx, |view, cx| {
                view.set_snippet_query("retained query".to_owned(), window, cx);
            });
            let focus = window.focused(cx).expect("snippet search focused");
            (commands.entity_id(), focus)
        })
    });
    settle(&runtime, visual);
    visual.update(|window, app| window.draw(app).clear(app));

    for width in [1500., 800.] {
        visual.simulate_resize(size(px(width), px(900.)));
        visual.update(|window, app| window.draw(app).clear(app));
        settle(&runtime, visual);
        click_root_button(visual, "commands-move-to-rail");
        settle_snippets_host_frames(&runtime, visual);
        visual.update(|window, app| {
            window.draw(app).clear(app);
            root.update(app, |root, cx| {
                assert_ne!(root.center_panel, CenterPanel::Commands);
                assert!(root.snippets_mounted_in_tool_rail(window, cx));
                assert_eq!(root.commands_view.as_ref().unwrap().entity_id(), entity_id);
                assert_eq!(window.focused(cx), Some(search_focus.clone()));
                root.open_plugin_page("commands", window, cx).unwrap();
                assert_ne!(root.center_panel, CenterPanel::Commands);
            });
        });
        settle(&runtime, visual);
        visual.update(|window, app| window.draw(app).clear(app));
        click_root_button(visual, "commands-move-to-center");
        settle_snippets_host_frames(&runtime, visual);
        visual.update(|window, app| {
            window.draw(app).clear(app);
            root.update(app, |root, cx| {
                assert_eq!(root.center_panel, CenterPanel::Commands);
                assert!(!root.snippets_mounted_in_tool_rail(window, cx));
                assert_eq!(root.commands_view.as_ref().unwrap().entity_id(), entity_id);
                assert_eq!(window.focused(cx), Some(search_focus.clone()));
            });
            let query_visible = gpui_kit::base::test_support::snapshots(window)
                .into_iter()
                .any(|node| node.value() == Some("retained query"));
            assert!(query_visible, "search value remains visible after moving");
        });
    }

    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.connections_modal_open = true;
            window.focus(&root.connections_modal_focus_handle, cx);
        });
        window.draw(app).clear(app);
        root.update(app, |root, cx| {
            let modal_focus = window.focused(cx);
            assert!(modal_focus.is_some());
            assert!(
                root.move_snippets_host(SnippetHostMoveRequested::ToolRail, window, cx)
                    .is_err()
            );
            assert_eq!(root.center_panel, CenterPanel::Commands);
            assert_eq!(root.commands_view.as_ref().unwrap().entity_id(), entity_id);
            assert_eq!(window.focused(cx), modal_focus);
        });
    });
}

/// When restoring the underlying host through re-projection, it is necessary to retain the modal focus and the identity of CommandsView.
///
/// @author kongweiguang
#[gpui_kit::test]
fn snippets_settings_remap_preserves_modal_focus(app: &mut TestAppContext) {
    let (runtime, root, _, _, visual, _) = fixture_with_commands(app);
    settle(&runtime, visual);
    visual.simulate_resize(size(px(1500.), px(900.)));
    activate_commands_surface(&root, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.open_plugin_page("commands", window, cx).unwrap();
            root.connections_modal_open = true;
            window.focus(&root.connections_modal_focus_handle, cx);
        });
        window.draw(app).clear(app);
    });
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let entity_id = root.commands_view.as_ref().unwrap().entity_id();
            let focused = window.focused(cx);
            assert!(focused.is_some());
            let mut settings = root.settings_snapshot.clone().expect("settings loaded");
            settings
                .tool_rail
                .panel_placements
                .insert(ToolRailToolId::Snippets, ToolRailPanelPlacement::Left);
            root.tool_rail_state
                .toggle(&settings.tool_rail, ToolRailToolId::Snippets);
            root.apply_settings_snapshot(settings, window, cx);
            assert_eq!(root.center_panel, CenterPanel::Terminal);
            assert!(root.connections_modal_open);
            assert_eq!(window.focused(cx), focused);
            assert_eq!(root.commands_view.as_ref().unwrap().entity_id(), entity_id);
        });
        window.draw(app).clear(app);
    });
}

/// The layout confirmation is stored in memory. The actual folding test does not trigger any irrelevant error messages due to the intentional refusal of authentication fixtures.
#[derive(Default)]
struct SidebarConfiguration {
    saves: AtomicUsize,
}

/// When moving segments from the central area, the currently active tags or empty terminal pages will continue to occupy that space. The identity of the tags and panes remains unchanged.
///
/// @author kongweiguang
#[gpui_kit::test]
fn opening_snippets_rail_restores_the_underlying_workspace(app: &mut TestAppContext) {
    let (runtime, root, sessions, _, visual) = fixture(app);
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.center_panel = CenterPanel::Commands;
            root.toggle_tool_rail_panel(ToolRailToolId::Snippets, window, cx);
            assert_eq!(root.center_panel, CenterPanel::Terminal);
            root.toggle_tool_rail_panel(ToolRailToolId::Snippets, window, cx);
        });
    });

    let target = SessionTarget::Ssh(SshSessionTarget {
        host_id: HostId::new(),
        working_directory: None,
        command: None,
    });
    *sessions.live.lock().unwrap() = Some(LiveSession::new(target.clone()));
    let pane_id = open_live_terminal(&root, visual, target);
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let before = root
                .workspace_controller
                .as_ref()
                .unwrap()
                .snapshot()
                .clone();
            root.center_panel = CenterPanel::Commands;
            root.toggle_tool_rail_panel(ToolRailToolId::Snippets, window, cx);
            let after = root.workspace_controller.as_ref().unwrap().snapshot();
            assert_eq!(root.center_panel, CenterPanel::Terminal);
            assert_eq!(after.active_tab_id, before.active_tab_id);
            assert_eq!(after.focused_pane_id.as_ref(), Some(&pane_id));
        });
    });
}

#[async_trait]
impl SettingsRepository for SidebarConfiguration {
    /// Maintain the initial settings consistent with the universal Root fixture. Do not read any user-configured settings.
    /// @author kongweiguang
    async fn load_settings(&self) -> AppResult<VersionedSettings> {
        EmptyConfiguration.load_settings().await
    }

    /// Confirm the snapshot submitted for testing, ensuring that the production notification for the layout is completed successfully.
    /// @author kongweiguang
    async fn save_settings(
        &self,
        settings: SettingsSnapshot,
        _: Option<ConfigRevision>,
    ) -> AppResult<VersionedSettings> {
        self.saves.fetch_add(1, Ordering::AcqRel);
        Ok(VersionedSettings {
            settings,
            revision: None,
        })
    }
}

#[async_trait]
impl ConfigurationRepository for SidebarConfiguration {
    /// Only the memory layout is saved; other configuration settings remain as they were in the original fixture.
    /// @author kongweiguang
    fn recovery_state(&self) -> ConfigurationRecoveryState {
        EmptyConfiguration.recovery_state()
    }

    /// No file configuration paths are provided, to avoid misreading the workspace or user data during testing.
    /// @author kongweiguang
    async fn read(&self, _: ConfigDocumentPath) -> AppResult<Option<ConfigDocument>> {
        unavailable()
    }

    /// No file configuration write path; the layout only goes through SettingsRepository.
    /// @author kongweiguang
    async fn write(
        &self,
        _: ConfigDocumentPath,
        _: String,
        _: Option<ConfigRevision>,
    ) -> AppResult<ConfigRevision> {
        unavailable()
    }
}

/// When reading back the layout, it is necessary to restore the geometry. However, it is not possible to rerun the terminal color scheme, keywords, or command suggestions. The mixed settings remain unchanged during application operation.
///
/// @author kongweiguang
#[gpui_kit::test]
fn layout_settings_echo_preserves_terminal_configuration(app: &mut TestAppContext) {
    let (runtime, root, _, _, visual) =
        fixture_with_configuration(app, Arc::new(SidebarConfiguration::default()));
    settle(&runtime, visual);
    for theme_mode in [ThemeMode::Light, ThemeMode::Dark, ThemeMode::System] {
        visual.update(|window, app| {
            root.update(app, |root, cx| {
                let mut settings = root.settings_snapshot.clone().expect("settings loaded");
                assert!(
                    root.workbench_layout_intent.is_none(),
                    "initial layout saved"
                );
                settings.theme_mode = theme_mode;
                root.apply_settings_snapshot(settings.clone(), window, cx);
                let generation = root.palette_update_generation;
                settings.workbench_layout.host_sidebar_collapsed = !root.host_sidebar_collapsed;
                settings.workbench_layout.host_sidebar_width = 260;
                root.apply_settings_snapshot(settings.clone(), window, cx);
                assert_eq!(
                    root.palette_update_generation, generation,
                    "layout readback must not reconfigure terminal sessions"
                );
                assert_eq!(
                    root.host_sidebar_collapsed,
                    settings.workbench_layout.host_sidebar_collapsed
                );
                assert_eq!(root.settings_snapshot.as_ref(), Some(&settings));

                settings.terminal.font_size += 1;
                settings.workbench_layout.host_sidebar_collapsed = !root.host_sidebar_collapsed;
                root.apply_settings_snapshot(settings.clone(), window, cx);
                assert_ne!(
                    root.palette_update_generation, generation,
                    "a real terminal preference must still be applied"
                );
                let current_layout = settings.workbench_layout.clone();
                root.workbench_layout_intent =
                    Some(crate::root::workbench::PendingWorkbenchLayout {
                        request_id: 99,
                        layout: current_layout.clone(),
                    });
                settings.workbench_layout.host_sidebar_collapsed = !root.host_sidebar_collapsed;
                root.apply_settings_snapshot(settings, window, cx);
                assert_eq!(
                    root.host_sidebar_collapsed, current_layout.host_sidebar_collapsed,
                    "an older readback must not overwrite the pending layout intent"
                );
                assert_eq!(
                    root.workbench_layout_intent.as_ref().unwrap().layout,
                    current_layout
                );
                root.accept_workbench_layout_receipt(99, current_layout, cx);
                assert!(root.workbench_layout_intent.is_none());
            });
        });
        settle(&runtime, visual);
    }
}

/// The “Realize Folding” button goes through various processes: drawing, asynchronous notification, and re-expansion. The directory port count captures any implicit rereads that occur due to temporary unbinding.
///
/// @author kongweiguang
#[gpui_kit::test]
fn sftp_listing_survives_host_sidebar_toggle(app: &mut TestAppContext) {
    let configuration = Arc::new(SidebarConfiguration::default());
    let (runtime, root, sessions, _, visual) =
        fixture_with_configuration(app, configuration.clone());
    settle(&runtime, visual);
    visual.simulate_resize(size(px(1500.), px(900.)));
    visual.update(|window, _| window.activate_window());
    let host_id = HostId::new();
    let endpoint = FileEndpoint::remote(host_id.clone(), "/current").unwrap();
    let target = SessionTarget::Ssh(SshSessionTarget {
        host_id,
        working_directory: Some("/startup".into()),
        command: None,
    });
    let mut live = LiveSession::new(target.clone());
    live.engine
        .process_output(b"\x1b]7;file://fixture/current\x07");
    *sessions.live.lock().unwrap() = Some(live);
    let pane_id = open_live_terminal(&root, visual, target);
    settle(&runtime, visual);
    let (file_runtime, files, transfers, _, calls) = file_support::services();
    *calls.directory_listing.lock().unwrap() = Some(DirectoryListing {
        directory: endpoint.clone(),
        entries: vec![file_support::remote_entry(
            &endpoint,
            "retained.txt",
            FileEntryKind::File,
        )],
    });
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.services.files = Some(files);
            root.services.transfers = Some(transfers);
            root.services.initial_file_endpoint = Some(FileEndpoint::Local {
                path: "C:/fixture".into(),
            });
            root.toggle_tool_rail_panel(ToolRailToolId::Sftp, window, cx);
        })
    });
    settle(&runtime, visual);
    file_support::draw(visual);
    settle(&runtime, visual);
    let sftp = visual.update(|_, app| {
        root.read(app)
            .sftp_panel
            .clone()
            .expect("SFTP panel created")
    });
    let reads = calls.list_directory.load(Ordering::Acquire);
    assert!(reads > 0, "the fixture must load an actual SFTP listing");
    assert!(visual.debug_bounds("files-row-1-retained.txt").is_some());
    for (index, collapsed) in [true, false, true, false].into_iter().enumerate() {
        if index == 2 {
            visual.update(|_, app| {
                sftp.update(app, |files, cx| {
                    files.set_follow_terminal_directory(true, cx)
                })
            });
            settle(&runtime, visual);
        }
        let previous_columns = sessions
            .live
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .info
            .size
            .columns();
        click_root_button(visual, "workbench-toggle-host-sidebar");
        settle(&runtime, visual);
        file_support::draw(visual);
        settle(&runtime, visual);
        let current_columns = sessions
            .live
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .info
            .size
            .columns();
        assert!(
            if collapsed {
                current_columns > previous_columns
            } else {
                current_columns < previous_columns
            },
            "the actual terminal grid must resize after the sidebar toggle"
        );
        visual.update(|_, app| {
            let root = root.read(app);
            assert_eq!(root.host_sidebar_collapsed, collapsed);
            assert!(
                root.workbench_layout_intent.is_none(),
                "layout receipt is complete"
            );
            assert!(root.workbench_layout_save_error.is_none());
            assert_eq!(root.sftp_panel.as_ref(), Some(&sftp));
            assert_eq!(
                file_support::panel_endpoint(sftp.read(app), FilePaneSide::Right),
                endpoint
            );
            assert_eq!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .snapshot()
                    .focused_pane_id
                    .as_ref(),
                Some(&pane_id)
            );
        });
        assert_eq!(configuration.saves.load(Ordering::Acquire), index + 1);
        assert_eq!(
            calls.list_directory.load(Ordering::Acquire),
            reads,
            "left sidebar layout must not reread the SFTP directory"
        );
        assert!(visual.debug_bounds("files-row-1-retained.txt").is_some());
    }
    drop(file_runtime);
}

/// When the same SSH session remains in the original tab/pane and on the same SFTP panel, OSC 7
/// does not change ToolProjection after advancing the directory. The apply_tool_projection function
/// still needs to synchronize the new directory to the SFTP panel that is being followed, to avoid
/// being skipped by the needs_attempt gate.
///
/// @author kongweiguang
#[gpui_kit::test]
fn sftp_follow_tracks_same_session_osc7_cwd_change_without_reopening_panel(
    app: &mut TestAppContext,
) {
    let configuration = Arc::new(SidebarConfiguration::default());
    let (runtime, root, sessions, _, visual) =
        fixture_with_configuration(app, configuration.clone());
    settle(&runtime, visual);
    visual.simulate_resize(size(px(1500.), px(900.)));
    visual.update(|window, _| window.activate_window());
    let host_id = HostId::new();
    let initial_endpoint = FileEndpoint::remote(host_id.clone(), "/bxy/app").unwrap();
    let next_endpoint = FileEndpoint::remote(host_id.clone(), "/bxy/app/lingzhen").unwrap();
    let target = SessionTarget::Ssh(SshSessionTarget {
        host_id,
        working_directory: Some("/bxy/app".into()),
        command: None,
    });
    let mut live = LiveSession::new(target.clone());
    live.engine
        .process_output(b"\x1b]7;file://fixture/bxy/app\x07");
    *sessions.live.lock().unwrap() = Some(live);
    let _pane_id = open_live_terminal(&root, visual, target);
    settle(&runtime, visual);
    let (file_runtime, files, transfers, _, calls) = file_support::services();
    *calls.directory_listing.lock().unwrap() = Some(DirectoryListing {
        directory: initial_endpoint.clone(),
        entries: vec![file_support::remote_entry(
            &initial_endpoint,
            "app-file.txt",
            FileEntryKind::File,
        )],
    });
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.services.files = Some(files);
            root.services.transfers = Some(transfers);
            root.services.initial_file_endpoint = Some(FileEndpoint::Local {
                path: "C:/fixture".into(),
            });
            root.toggle_tool_rail_panel(ToolRailToolId::Sftp, window, cx);
        })
    });
    settle(&runtime, visual);
    file_support::draw(visual);
    settle(&runtime, visual);
    let sftp = visual.update(|_, app| {
        root.read(app)
            .sftp_panel
            .clone()
            .expect("SFTP panel created")
    });
    assert_eq!(
        visual.update(|_, app| file_support::panel_endpoint(sftp.read(app), FilePaneSide::Right)),
        initial_endpoint
    );
    assert!(visual.debug_bounds("files-row-1-app-file.txt").is_some());

    // Enable the feature of following objects, and ensure that the rendering is completed within one frame. This will prevent further occurrences of the “needs_attempt” event for new projections.
    visual.update(|_, app| {
        sftp.update(app, |files, cx| {
            files.set_follow_terminal_directory(true, cx)
        })
    });
    settle(&runtime, visual);
    file_support::draw(visual);
    settle(&runtime, visual);

    // In the same SSH session, after executing the `cd` command, only snapshots are updated through the OSC 7 push mechanism. There is no switching between Tab/Host, nor does the SFTP panel need to be reopened.
    *calls.directory_listing.lock().unwrap() = Some(DirectoryListing {
        directory: next_endpoint.clone(),
        entries: vec![file_support::remote_entry(
            &next_endpoint,
            "lingzhen.txt",
            FileEntryKind::File,
        )],
    });
    {
        let mut guard = sessions.live.lock().unwrap();
        let live = guard.as_mut().expect("live SSH session");
        live.engine
            .process_output(b"\x1b]7;file://fixture/bxy/app/lingzhen\x07");
        let revision = live.engine.revision();
        live.changes.send_replace(SessionChange {
            revision,
            kind: SessionChangeKind::Output,
        });
    }
    settle(&runtime, visual);
    file_support::draw(visual);
    settle(&runtime, visual);
    file_support::draw(visual);
    settle(&runtime, visual);

    assert_eq!(
        visual.update(|_, app| file_support::panel_endpoint(sftp.read(app), FilePaneSide::Right)),
        next_endpoint,
        "SFTP 面板开启跟随后必须随同会话 OSC 7 目录变化自动切换"
    );
    assert!(visual.debug_bounds("files-row-1-lingzhen.txt").is_some());
    drop(file_runtime);
}

/// After a tool is disabled, its icon, shortcut keys, and direct access points must all be removed.
/// It’s not enough to simply hide the tool using the list view; there should also be clear
/// shortcuts available for programmatic navigation.
///
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_operations_tools_reject_toggle_shortcut_and_compact(app: &mut TestAppContext) {
    let (runtime, root, visual) =
        fixture_with_disabled_contributions(app, &["tmux", "system", "containers", "ports"]);
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            for tool in [
                ToolRailToolId::Tmux,
                ToolRailToolId::System,
                ToolRailToolId::Containers,
                ToolRailToolId::Ports,
            ] {
                assert!(
                    !root.tool_rail_tool_enabled(tool),
                    "{tool:?} must follow its disabled tool state"
                );
                let settings = root.current_tool_rail_settings();
                let before = root.tool_rail_state.project(&settings).panels;
                let collapsed_before = root.right_dock_collapsed;

                root.toggle_tool_rail_panel(tool, window, cx);
                assert_eq!(
                    root.tool_rail_state.project(&settings).panels,
                    before,
                    "toggle must not open {tool:?} while disabled"
                );
                assert_eq!(root.right_dock_collapsed, collapsed_before);

                root.activate_tool_rail_panel_from_shortcut(tool, window, cx);
                assert!(
                    !root.compact_tool_drawer_open,
                    "shortcut must not open the compact drawer for {tool:?}"
                );
                assert_eq!(root.tool_rail_state.project(&settings).panels, before);

                root.show_compact_tool_panel(tool, window, cx);
                assert!(
                    !root.compact_tool_drawer_open,
                    "direct compact entry must not activate {tool:?}"
                );
                assert_eq!(root.tool_rail_state.project(&settings).panels, before);
            }

            for tool in [
                ToolRailToolId::Sftp,
                ToolRailToolId::Logs,
                ToolRailToolId::Snippets,
            ] {
                assert!(
                    root.tool_rail_tool_enabled(tool),
                    "{tool:?} remains enabled under kerminal"
                );
            }
        });
    });
}

/// After disabling the commands, it is recommended that the programmatic path for calling
/// OpenSnippetPanel in the terminal be returned at the entry point: The original central page
/// remains unchanged, and the snippet host will not be displayed in the toolbar.
///
/// @author kongweiguang
#[gpui_kit::test]
fn commands_disabled_snippet_entry_keeps_center_panel(app: &mut TestAppContext) {
    let (runtime, root, visual) = fixture_with_disabled_contributions(app, &["commands"]);
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            assert!(
                root.commands_view.is_some(),
                "fixture keeps the snippet host so only the gate can reject the call"
            );
            let before = root.center_panel;
            root.open_snippets_content(window, cx);
            assert_eq!(
                root.center_panel, before,
                "disabled commands must preserve the original center panel"
            );
            assert_ne!(root.center_panel, CenterPanel::Commands);
            assert!(!root.snippets_mounted_in_tool_rail(window, cx));
        });
    });
}

struct DrawerPluginView {
    input: Entity<gpui_kit::component::input::InputState>,
}

impl gpui_kit::Render for DrawerPluginView {
    /// Use the actual input control to verify whether the drawer is unmounted successfully and whether it has been edited, rather than just checking the boolean state.
    fn render(
        &mut self,
        _: &mut Window,
        _: &mut gpui_kit::Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        use gpui_kit::prelude::*;
        gpui_kit::div().size_full().child(
            gpui_kit::component::input::Input::new(&self.input)
                .id("drawer-plugin-input")
                .w_full(),
        )
    }
}

struct DrawerPluginFactory {
    fail_next: Arc<std::sync::atomic::AtomicBool>,
}

impl crate::plugins::content::ContentFactory for DrawerPluginFactory {
    /// The fixed contribution identity ensures that both failures and retries occur within the same content type.
    fn content_id(&self) -> &str {
        "fixture.drawer-content"
    }

    /// The test only involves checking the persistence of tags, without creating any other aspects related to page lifecycle.
    fn supports(&self, kind: crate::plugins::content::ContentKind) -> bool {
        kind == crate::plugins::content::ContentKind::Tab
    }

    /// If the first attempt fails, keep the original state intact. Try again, using the same state to create the actual input entity.
    fn create(
        &self,
        _: &crate::plugins::content::ContentScope,
        state: Option<&crate::plugins::content::ContentSavedState>,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) -> AppResult<Box<dyn crate::plugins::content::ContentInstance>> {
        if self.fail_next.swap(false, Ordering::SeqCst) {
            return Err(AppError::infrastructure("fixture content unavailable"));
        }
        let text = state
            .and_then(|state| state.value.get("text"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| AppError::invalid("fixture text missing"))?
            .to_owned();
        let view = cx.new(|cx| DrawerPluginView {
            input: cx.new(|cx| {
                gpui_kit::component::input::InputState::new(window, cx).default_value(text)
            }),
        });
        Ok(Box::new(DrawerPluginContent { view }))
    }
}

struct DrawerPluginContent {
    view: Entity<DrawerPluginView>,
}

impl crate::plugins::content::ContentInstance for DrawerPluginContent {
    /// Retaining the same input entity ensures that the focus and draft remain unchanged, preventing them from being recreated upon repainting.
    fn view(&self) -> gpui_kit::AnyView {
        self.view.clone().into()
    }

    /// Generate snapshots based on the actual input, to prevent restoration tests from reading preset values and pretending to be edited by users.
    fn snapshot(
        &self,
        cx: &gpui_kit::App,
    ) -> AppResult<crate::plugins::content::ContentSavedState> {
        Ok(crate::plugins::content::ContentSavedState {
            version: 1,
            value: serde_json::json!({"text": self.view.read(cx).input.read(cx).value().to_string()}),
        })
    }

    /// Simulates the behavior of content plugins with an input focus. It checks whether closing a drawer does not cause the focus to be lost.
    fn focus(&mut self, window: &mut Window, cx: &mut gpui_kit::App) -> AppResult<()> {
        use gpui_kit::Focusable as _;
        let focus = self.view.read(cx).input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        Ok(())
    }

    /// The memory control has no backend resources, yet it still adheres to the host’s asynchronous shutdown contract.
    fn begin_close(
        &mut self,
        _: std::time::Instant,
        _: &mut gpui_kit::App,
    ) -> AppResult<crate::plugins::content::ContentCloseFuture> {
        Ok(Box::pin(async { Ok(()) }))
    }
}

/// After the host's content is processed, the narrow window mask is removed. The rejected items are no longer kept in the drawer. Any failed attempts to edit these items can be retried, while they remain with their original labels.
///
/// @author kongweiguang
#[gpui_kit::test]
fn compact_plugin_host_content_releases_drawer_and_preserves_recovery(app: &mut TestAppContext) {
    use kerminal_application::plugins::{
        ContentDescriptor, ContentTypeId, PluginDescriptor, PluginId, PluginRegistryBuilder,
    };

    let provider = PluginId::new("fixture.drawer-provider").unwrap();
    let mut registry = PluginRegistryBuilder::new();
    registry.register_provider(PluginDescriptor::new(provider.clone(), "Fixture", true));
    registry.register_content_type(ContentDescriptor::new(
        ContentTypeId::new("fixture.drawer-content").unwrap(),
        provider,
        "Fixture content",
    ));
    let registry = Arc::new(registry.freeze().unwrap());
    let fail_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let factory = Arc::new(DrawerPluginFactory {
        fail_next: fail_next.clone(),
    });
    let (runtime, root, _, _, visual) = fixture_with_configuration_and_services(
        app,
        Arc::new(EmptyConfiguration),
        move |services| {
            services
                .with_plugins(registry)
                .with_content_factories(vec![factory])
        },
    );
    settle(&runtime, visual);
    visual.simulate_resize(size(px(800.), px(600.)));
    visual.update(|window, app| {
        window.activate_window();
        root.update(app, |root, _| {
            root.workspace_controller = Some(WorkspaceController::from_missing().unwrap());
            root.workspace_load_pending = false;
        });
        window.draw(app).clear(app);
    });
    let request = crate::plugins::actions::OpenContentTab {
        content_id: "fixture.drawer-content".into(),
        title: "Fixture".into(),
        state_version: 1,
        state: serde_json::json!({"text": "host-value"}),
    };

    click_root_button(visual, "workbench-toggle-host-sidebar");
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            assert!(root.compact_host_drawer_open);
            assert!(
                root.open_plugin_host_content("other.provider", &request, window, cx)
                    .is_err()
            );
            assert!(root.compact_host_drawer_open);
            assert!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .snapshot()
                    .terminal_tabs
                    .is_empty()
            );
            let controller = root.workspace_controller.take().unwrap();
            assert!(
                root.open_plugin_host_content("fixture.drawer-provider", &request, window, cx)
                    .is_err()
            );
            assert!(root.compact_host_drawer_open);
            root.workspace_controller = Some(controller);
            root.open_plugin_host_content("fixture.drawer-provider", &request, window, cx)
                .unwrap();
            assert!(!root.compact_host_drawer_open);
        });
    });
    settle(&runtime, visual);
    visual.update(|window, app| {
        window.draw(app).clear(app);
        let root = root.read(app);
        let scope = root.active_content_scope.as_ref().unwrap();
        let view = root
            .content_host
            .view(scope)
            .unwrap()
            .downcast::<DrawerPluginView>()
            .unwrap();
        use gpui_kit::Focusable as _;
        assert!(
            view.read(app)
                .input
                .read(app)
                .focus_handle(app)
                .is_focused(window)
        );
    });
    assert!(
        visual
            .debug_bounds("workbench-compact-host-drawer-overlay")
            .is_none()
    );
    click_root_button(visual, "drawer-plugin-input");
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input("edited-value");
    visual.run_until_parked();
    root.read_with(visual, |root, app| {
        let scope = root.active_content_scope.as_ref().unwrap();
        assert_eq!(
            root.content_host.snapshot(scope, app).unwrap().value["text"],
            "edited-value"
        );
    });

    fail_next.store(true, Ordering::SeqCst);
    click_root_button(visual, "workbench-toggle-host-sidebar");
    let failed_scope = visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.open_plugin_host_content("fixture.drawer-provider", &request, window, cx)
                .unwrap();
            assert!(!root.compact_host_drawer_open);
            let scope = root.active_content_scope.clone().unwrap();
            assert!(root.content_failures.contains_key(&scope));
            scope
        })
    });
    settle(&runtime, visual);
    click_root_button(visual, "retry-plugin-content");
    settle(&runtime, visual);
    root.read_with(visual, |root, app| {
        assert_eq!(root.active_content_scope.as_ref(), Some(&failed_scope));
        assert!(!root.content_failures.contains_key(&failed_scope));
        assert_eq!(
            root.content_host
                .snapshot(&failed_scope, app)
                .unwrap()
                .value["text"],
            "host-value"
        );
    });
    click_root_button(visual, "drawer-plugin-input");
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input("recovered-value");
    visual.run_until_parked();
    root.read_with(visual, |root, app| {
        assert_eq!(
            root.content_host
                .snapshot(&failed_scope, app)
                .unwrap()
                .value["text"],
            "recovered-value"
        );
    });
}

struct SidebarTestSshConfigImportService;

#[async_trait::async_trait]
impl kerminal_application::connections::SshConfigImportService
    for SidebarTestSshConfigImportService
{
    /// The memory simulation does not read the host `~/.ssh/config`, only verifying that the bottom menu can open the real import dialog box.
    ///
    /// @author kongweiguang
    async fn preview(
        &self,
        _path: Option<&std::path::Path>,
        _existing: &[kerminal_application::connections::management::ManagedHost],
    ) -> kerminal_application::AppResult<kerminal_application::connections::SshConfigImportPreview>
    {
        Ok(kerminal_application::connections::SshConfigImportPreview::default())
    }

    /// The menu integration test only verifies the process of opening the import dialog box, without actually performing any actual writes to the system.
    ///
    /// @author kongweiguang
    async fn import(
        &self,
        _entries: Vec<kerminal_application::connections::SshConfigImportEntry>,
        _hosts: &kerminal_application::connections::management::HostManagementService,
        _group_id: Option<String>,
    ) -> kerminal_application::AppResult<kerminal_application::connections::SshConfigImportReport>
    {
        Ok(kerminal_application::connections::SshConfigImportReport::default())
    }
}

/// Collect the text of menu items visible in the current window and sort them by visual vertical order. Also, take into account the stability of assertions and the order of items above and below each other.
///
/// @author kongweiguang
fn visible_menu_item_labels(visual: &mut VisualTestContext) -> Vec<String> {
    visual.update(|window, app| {
        window.draw(app).clear(app);
        let mut items = gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter(|node| node.visible() && node.role() == Some(gpui_kit::Role::MenuItem))
            .filter_map(|node| Some((node.bounds().origin.y.as_f32(), node.label()?.to_owned())))
            .collect::<Vec<_>>();
        items.sort_by(|left, right| left.0.total_cmp(&right.0));
        items.into_iter().map(|(_, label)| label).collect()
    })
}

/// Click on the menu item with the specified text in the current menu. This will reproduce the actual pointer-clicking path.
///
/// @author kongweiguang
fn click_visible_menu_item(visual: &mut VisualTestContext, label: &str) {
    let target = visual.update(|window, app| {
        window.draw(app).clear(app);
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| {
                node.visible()
                    && node.role() == Some(gpui_kit::Role::MenuItem)
                    && node.label() == Some(label)
            })
            .unwrap_or_else(|| panic!("menu item `{label}` is not visible"))
            .bounds()
            .center()
    });
    visual.simulate_click(target, Default::default());
}

/// At the bottom of the menu, there is a unified section for creating new hosts, adding new local hosts, creating new groups, and importing SSH configurations. The import icon is no longer displayed in the top bar.
///
/// @author kongweiguang
#[gpui_kit::test]
fn sidebar_add_menu_exposes_create_and_ssh_import_actions(app: &mut TestAppContext) {
    let (runtime, root, _, _, visual) = fixture_with_configuration_and_services(
        app,
        Arc::new(SidebarConfiguration::default()),
        |services| services.with_ssh_config_import(Arc::new(SidebarTestSshConfigImportService)),
    );
    settle(&runtime, visual);

    // The button to import SSH Config is no longer rendered in the top bar.
    let header_import_id: gpui_kit::ElementId = "host-navigation-import-ssh-config".into();
    let header_has_import = visual.update(|window, app| {
        window.draw(app).clear(app);
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .any(|node| node.visible() && node.path().contains(&header_import_id))
    });
    assert!(!header_has_import, "顶栏不应再显示导入 SSH Config 按钮");

    let new_host = crate::locale::text("新建主机…", "New host…").to_string();
    let new_local = crate::locale::text("新建本地主机…", "New local host…").to_string();
    let new_group = crate::locale::text("新建分组…", "New group…").to_string();
    let import_ssh = crate::locale::text("导入 SSH Config…", "Import SSH Config…").to_string();

    // Right-click on `+` at the bottom. The Create/Import menu will pop up, with all four options clearly visible.
    click_root_button(visual, "workbench-create-host");
    let labels = visible_menu_item_labels(visual);
    assert_eq!(
        labels,
        vec![
            new_host.clone(),
            new_local.clone(),
            new_group.clone(),
            import_ssh.clone(),
        ]
    );

    // When the menu is open, press the `+` button again. Make sure to close it smoothly, and avoid reopening the menu immediately after releasing the button.
    let plus_center = visual
        .update(|window, app| {
            window.draw(app).clear(app);
            window.debug_selector_bounds("workbench-create-host")
        })
        .expect("workbench-create-host bounds")
        .center();
    visual.simulate_mouse_down(
        plus_center,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::none(),
    );
    visual.simulate_mouse_up(
        plus_center,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::none(),
    );
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(
            !root.create_host_menu_open,
            "再次点击已展开的 + 按钮应关闭新建/导入菜单"
        );
    });
    assert!(
        visible_menu_item_labels(visual).is_empty(),
        "再次点击 + 按钮收起后菜单项应不可见"
    );

    // After clicking `+` for the third time, the menu was reopened, and all subsequent operations worked as expected.
    click_root_button(visual, "workbench-create-host");
    assert_eq!(
        visible_menu_item_labels(visual),
        vec![
            new_host.clone(),
            new_local.clone(),
            new_group.clone(),
            import_ssh.clone(),
        ]
    );

    // 1. Create New Host… -> Open the host editing modal, then press Escape to close it.
    click_visible_menu_item(visual, &new_host);
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(
            root.connections_modal_open,
            "点击新建主机应打开主机编辑模态"
        );
    });
    visual.simulate_keystrokes("escape");
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(
            !root.connections_modal_open,
            "Escape 应关闭未脏的新建主机模态"
        );
    });

    // 2. Create a new local host… -> Open the local host editing interface, then press Escape to close it.
    click_root_button(visual, "workbench-create-host");
    click_visible_menu_item(visual, &new_local);
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(
            root.connections_modal_open,
            "点击新建本地主机应打开本地主机编辑模态"
        );
    });
    visual.simulate_keystrokes("escape");
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(!root.connections_modal_open);
    });

    // 3. Create a new group… -> Enter the group editor and return to the workspace.
    click_root_button(visual, "workbench-create-host");
    click_visible_menu_item(visual, &new_group);
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert_eq!(root.center_panel, CenterPanel::Connections);
        assert!(
            root.group_rename_return_surface.is_some(),
            "新建分组应记录原中心面板返回点"
        );
    });
    // Cancel the group editing, restore the original work area, and then verify the SSH import entry.
    visual.update(|window, app| {
        let panel = root.read(app).connections_panel.clone().unwrap();
        panel.update(app, |panel, cx| panel.cancel_group_rename(window, cx));
        root.update(app, |root, cx| {
            root.group_rename_return_surface = None;
            root.set_center_panel(CenterPanel::Terminal, window, cx);
        });
    });
    settle(&runtime, visual);

    // 4. Import SSH Config… -> Open the dialog box for actual import process. Use Escape key to cancel the operation.
    click_root_button(visual, "workbench-create-host");
    click_visible_menu_item(visual, &import_ssh);
    settle(&runtime, visual);
    let import_dialog_visible = visual.update(|window, app| {
        window.draw(app).clear(app);
        window.debug_selector_bounds("ssh-config-import").is_some()
    });
    assert!(import_dialog_visible, "点击导入 SSH Config 应打开导入弹框");
    visual.simulate_keystrokes("escape");
    settle(&runtime, visual);
    let import_dialog_closed = visual.update(|window, app| {
        window.draw(app).clear(app);
        window.debug_selector_bounds("ssh-config-import").is_none()
    });
    assert!(import_dialog_closed, "Escape 应关闭 SSH Config 导入弹框");
}

/// When the import service is not enabled, the import items will not be displayed; when the configuration is in read-only recovery mode, the `+` button at the bottom will be disabled, and no empty menu will appear.
///
/// @author kongweiguang
#[gpui_kit::test]
fn sidebar_add_menu_hides_ssh_import_without_service_and_disables_in_readonly(
    app: &mut TestAppContext,
) {
    let (runtime, root, _, _, visual) = fixture_with_configuration_and_services(
        app,
        Arc::new(SidebarConfiguration::default()),
        |services| services,
    );
    settle(&runtime, visual);

    let new_host = crate::locale::text("新建主机…", "New host…").to_string();
    let new_local = crate::locale::text("新建本地主机…", "New local host…").to_string();
    let new_group = crate::locale::text("新建分组…", "New group…").to_string();
    let import_ssh = crate::locale::text("导入 SSH Config…", "Import SSH Config…").to_string();

    click_root_button(visual, "workbench-create-host");
    let labels = visible_menu_item_labels(visual);
    assert_eq!(labels, vec![new_host, new_local, new_group]);
    assert!(!labels.contains(&import_ssh));
    visual.simulate_keystrokes("escape");
    settle(&runtime, visual);

    // After switching to read-only recovery mode, the `+` option at the bottom will be disabled. Clicking on it will no longer trigger any additional menus.
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            root.configuration_recovery.mode =
                kerminal_domain::preferences::ConfigurationMode::ReadOnlyRecovery;
            cx.notify();
        });
    });
    settle(&runtime, visual);

    click_root_button(visual, "workbench-create-host");
    settle(&runtime, visual);
    assert!(
        visible_menu_item_labels(visual).is_empty(),
        "只读恢复模式下底部 + 应禁用且不得打开菜单"
    );
}

/// In the narrow workspace, the main drawer can reuse the same sidebar `+` for menus. Before creating a new group or importing data, please close the drawer to avoid blocking the target workspace.
///
/// @author kongweiguang
#[gpui_kit::test]
fn compact_host_drawer_shares_sidebar_add_menu_and_dismisses_on_action(app: &mut TestAppContext) {
    let (runtime, root, _, _, visual) = fixture_with_configuration_and_services(
        app,
        Arc::new(SidebarConfiguration::default()),
        |services| services.with_ssh_config_import(Arc::new(SidebarTestSshConfigImportService)),
    );
    visual.simulate_resize(size(px(800.), px(640.)));
    settle(&runtime, visual);

    click_root_button(visual, "workbench-toggle-host-sidebar");
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(
            root.compact_host_drawer_open,
            "窄窗点击侧栏切换应打开主机抽屉"
        );
    });

    let new_host = crate::locale::text("新建主机…", "New host…").to_string();
    let new_local = crate::locale::text("新建本地主机…", "New local host…").to_string();
    let new_group = crate::locale::text("新建分组…", "New group…").to_string();
    let import_ssh = crate::locale::text("导入 SSH Config…", "Import SSH Config…").to_string();

    click_root_button(visual, "workbench-create-host");
    assert_eq!(
        visible_menu_item_labels(visual),
        vec![new_host, new_local, new_group.clone(), import_ssh]
    );

    click_visible_menu_item(visual, &new_group);
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(
            !root.compact_host_drawer_open,
            "紧凑抽屉内触发新建分组后应先收起抽屉，避免遮挡分组编辑器"
        );
        assert_eq!(root.center_panel, CenterPanel::Connections);
        assert!(root.group_rename_return_surface.is_some());
    });
}

/// Right-click on the blank space. Share it with the `+` section in the sidebar using
/// `ImportSshConfigRequested`. Before opening the import window, please close the host drawer.
/// However, if there is already a setting that blocks this function, then the import will be
/// rejected, and the original position of the drawer will remain unchanged. After rereading the
/// directory, all selected hosts that have expired will also be removed.
///
/// @author kongweiguang
#[gpui_kit::test]
fn ssh_import_navigation_event_respects_modal_guard_drawer_and_catalog_selection_cleanup(
    app: &mut TestAppContext,
) {
    let (runtime, root, _, _, visual) = fixture_with_configuration_and_services(
        app,
        Arc::new(SidebarConfiguration::default()),
        |services| services.with_ssh_config_import(Arc::new(SidebarTestSshConfigImportService)),
    );
    visual.simulate_resize(size(px(800.), px(640.)));
    settle(&runtime, visual);

    // 1. When the real mode (such as the Host Editor) is active, any pop-ups that occur due to delayed import events should not be displayed simultaneously. Also, the already open compact drawer windows should not be closed accidentally.
    click_root_button(visual, "workbench-toggle-host-sidebar");
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| root.connections_modal_open = true);
        let navigation = root.read(app).host_navigation.clone().unwrap();
        navigation.update(app, |_, cx| {
            cx.emit(crate::features::connections::HostNavigationEvent::ImportSshConfigRequested);
        });
    });
    settle(&runtime, visual);
    visual.update(|window, app| {
        window.draw(app).clear(app);
        assert!(
            window.debug_selector_bounds("ssh-config-import").is_none(),
            "模态激活时不得叠开 SSH Config 导入弹框"
        );
        assert!(
            root.read(app).compact_host_drawer_open,
            "导入被模态门禁拒绝时必须保留原紧凑抽屉状态"
        );
    });

    // 2. After the modal is closed, trigger the import event again: first collapse the compact drawer, then open the import dialog box.
    visual.update(|_, app| {
        root.update(app, |root, _| root.connections_modal_open = false);
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        let navigation = root.read(app).host_navigation.clone().unwrap();
        navigation.update(app, |_, cx| {
            cx.emit(crate::features::connections::HostNavigationEvent::ImportSshConfigRequested);
        });
    });
    settle(&runtime, visual);
    visual.update(|window, app| {
        window.draw(app).clear(app);
        assert!(
            !root.read(app).compact_host_drawer_open,
            "获准打开导入弹框后应先收起紧凑抽屉"
        );
        assert!(
            window.debug_selector_bounds("ssh-config-import").is_some(),
            "空白右键与底栏共享的导入事件应打开真实导入弹框"
        );
    });
    visual.simulate_keystrokes("escape");
    settle(&runtime, visual);

    // 3. When the ConnectionsPanel asynchronously rereads the directory, and the target host is no longer in the directory, the Root observer automatically clears any outstanding selections.
    visual.update(|_, app| {
        root.update(app, |root, _| {
            root.selected_host_id = Some(HostId::new());
        });
        let panel = root.read(app).connections_panel.clone().unwrap();
        panel.update(app, |panel, cx| panel.reload(cx));
    });
    settle(&runtime, visual);
    root.read_with(visual, |root, _| {
        assert!(
            root.selected_host_id.is_none(),
            "异步目录刷新后已不存在的主机必须从 Root selected_host_id 自动清理"
        );
    });
}
