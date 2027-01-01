//! The RootView window-level initialization involves interactions with the service/entity/subcription assembly module.
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// Assemble window-level entities and layout states; the right rail and the central file
    /// browsing state are independent, but they share the same service, transmission queue, and
    /// executor. The font uses the GPUI installed list, and temporary drawers and dividers are
    /// saved along with the Root lifecycle. Animation timing is handled by independent entities.
    /// The host’s cleanup state is initially empty to avoid mistaking the cancelable preparation
    /// phase for a service that has stopped. SFTP navigation and creation processes start from an
    /// empty identity, and persistent workpaces cannot restore asynchronous user intentions that
    /// have become invalid. Exit confirmation in hidden settings must be reopened through its modal
    /// interface; it cannot be simply kept as an invisible draft gate. The event of showing or
    /// hiding confirmation causes the parent container to synchronize the focus switch, not just
    /// repainting the panel subtree. When the window is reactivated, the actual displayed Agent
    /// snapshot is retrieved to avoid implicit reading caused by regular repainting.
    ///
    /// @author kongweiguang
    pub fn new(services: AppServices, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_for_window(services, WindowRole::Primary, None, None, window, cx)
    }

    /// The secondary window skips loading the disk workspace and creates a separate memory
    /// controller for the window-level state. The option `initial_settings` allows for aligning the
    /// themes, font sizes, language settings, and initial layout of the main window directly before
    /// the first frame of the secondary window. This prevents flickering at the first frame and
    /// unnecessary recalculations of terminal dimensions, while also not resetting the global
    /// locale settings.
    ///
    /// @author kongweiguang
    pub fn new_for_window(
        services: AppServices,
        window_role: WindowRole,
        initial_theme: Option<ThemeMode>,
        initial_settings: Option<SettingsSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // External plugin instances and UI bridging are only associated with the main window; sub-windows still share sessions, settings, and other application services.
        let mut services = services;
        if matches!(window_role, WindowRole::Secondary { .. }) {
            let mut external_content_ids = HashSet::new();
            let mut external_tool_ids = HashSet::new();
            for plugin in &services.external_plugins {
                let prefix = plugin.id.as_str();
                for tab in &plugin.package.manifest.contributes.tabs {
                    external_content_ids.insert(format!("{prefix}/{}", tab.id));
                }
                for tool in &plugin.package.manifest.contributes.tools {
                    external_tool_ids.insert(format!("{prefix}/{}", tool.id));
                }
            }
            services
                .content_factories
                .retain(|factory| !external_content_ids.contains(factory.content_id()));
            services
                .tool_factories
                .retain(|factory| !external_tool_ids.contains(factory.tool_id()));
            services.plugin_ui = None;
            services.external_plugin_runtime = None;
            services.external_plugin_views = None;
            services.external_plugin_settings = None;
            services.external_plugins.clear();
            services.plugin_events = None;
            services.extensions = None;
            services.plugin_hosts = None;
            services.host_form_factories = Arc::default();
        }
        let mut content_host = crate::plugins::content::ContentHost::default();
        let mut plugin_tools = crate::plugins::tools::PluginTools::default();
        let mut content_registration_error = None;
        if let Some(sessions) = &services.rdp_sessions
            && !services.content_factories.iter().any(|factory| {
                factory.content_id() == crate::features::rdp::content::RDP_SESSION_CONTENT_ID
            })
        {
            let factory = crate::features::rdp::content::RdpContentFactory::new(
                sessions.clone(),
                services.hosts.clone(),
                services.executor.clone(),
            )
            .with_rdp_clipboard(services.rdp_clipboard.clone());
            if let Err(error) = content_host.register(Arc::new(factory)) {
                content_registration_error
                    .get_or_insert_with(|| error.public_message().to_owned().into());
            }
        }
        for factory in &services.content_factories {
            let result = if services
                .plugins
                .content_type(factory.content_id())
                .is_none()
            {
                Err(kerminal_application::AppError::invalid(
                    "内容工厂缺少贡献声明",
                ))
            } else {
                content_host.register(factory.clone())
            };
            if let Err(error) = result {
                content_registration_error
                    .get_or_insert_with(|| error.public_message().to_owned().into());
            }
        }
        let initial_appearance = window.appearance();
        for factory in &services.tool_factories {
            if let Err(error) = plugin_tools.register(&services.plugins, factory.clone()) {
                content_registration_error
                    .get_or_insert_with(|| error.public_message().to_owned().into());
            }
        }
        let initial_theme_mode = initial_settings
            .as_ref()
            .map(|settings| settings.theme_mode)
            .or(initial_theme)
            .unwrap_or(ThemeMode::Dark);
        if let Some(settings) = initial_settings.as_ref() {
            cx.set_global(crate::theme::BackgroundMaterialSettings::from_snapshot(
                settings,
            ));
        }
        apply_theme_mode(initial_theme_mode, initial_appearance, cx);
        preferences::apply_window_background_appearance(
            window,
            ThemeTokens::current(window, cx).materials,
        );
        let appearance_subscription = cx.observe_window_appearance(window, |view, window, cx| {
            view.window_appearance = window.appearance();
            apply_theme_mode(view.theme_mode, view.window_appearance, cx);
            view.refresh_terminal_keyword_rules(window, cx);
            view.queue_terminal_palette_update(cx);
            cx.notify();
        });
        let focus_handle = cx.focus_handle();
        let compact_drawer_focus_handle = cx.focus_handle();
        let connections_modal_focus_handle = cx.focus_handle();
        let snippet_editor_modal_focus_handle = cx.focus_handle();
        let focus_in_subscription = cx.on_focus(&focus_handle, window, |view, _, cx| {
            let session_id = view.focused_terminal_session_id();
            view.set_reported_focus_session(session_id, cx);
            cx.notify();
        });
        let focus_out_subscription = cx.on_blur(&focus_handle, window, |view, _, cx| {
            view.set_reported_focus_session(None, cx);
            cx.notify();
        });
        let floating_drag_focus_lost_subscription = cx.on_focus_lost(window, |view, _, cx| {
            if view.tool_rail_state.finish_floating_drag() {
                cx.notify();
            }
        });
        let configuration_recovery = services.preferences.recovery_state();
        let workbench_motion = cx.new(|_| workbench_motion::WorkbenchMotion::default());
        let workbench_sidebar_resizable_state = cx.new(|_| ResizableState::default());
        // The Resized event of ResizableState is triggered when the dragging process is completed or when there are any changes to the layout dimensions. This prevents the need for frequent polling at each frame, thereby avoiding the need to synchronize the position of the separator lines in the title bar every time.
        let workbench_sidebar_resize_subscription = cx.subscribe(
            &workbench_sidebar_resizable_state,
            |_, _, _: &ResizablePanelEvent, cx| cx.notify(),
        );
        let workbench_dock_resizable_state = cx.new(|_| ResizableState::default());
        let workbench_left_tool_resizable_state = cx.new(|_| ResizableState::default());
        let workbench_top_resizable_state = cx.new(|_| ResizableState::default());
        let workbench_bottom_resizable_state = cx.new(|_| ResizableState::default());
        // Only the main window initializes its global locale based on the system language before
        // the first configuration. The secondary windows continue to use the current global
        // language. This prevents pop-up windows from temporarily resetting the user’s selected
        // non-system language, thereby avoiding issues where text in the main window may become
        // unclear due to these changes.
        if window_role == WindowRole::Primary {
            crate::locale::apply_interface_language(
                InterfaceLanguage::System,
                services.system_locale.as_deref().unwrap_or("en-US"),
            );
        }
        let files_pane = Self::new_files_panel(&services, cx);
        if let Some(pane) = files_pane.as_ref() {
            // Only the shared central workspace allows for the selection of hosts; the right rail and individual transfer labels continue to maintain their respective target bindings.
            pane.update(cx, |pane, cx| pane.set_host_picker_enabled(true, cx));
        }
        // The right rail only holds the browsing status of the current terminal. Services and queues are shared, and the central workspace remains unchanged even when switching tabs or changing directories.
        let sftp_panel = Self::new_files_panel(&services, cx);
        let preferences_panel = {
            let preferences = services.preferences.clone();
            let profiles = services.profiles.clone();
            let hosts = services.hosts.clone();
            let vault_keys = services.vault_keys.clone();
            let configuration_sync = services.configuration_sync.clone();
            let configuration_directory = services.configuration_directory.clone();
            let configuration_changes = services.configuration_changes.clone();
            let external_protocol = services.external_protocol.clone();
            let mcp_runtime_available = services.mcp_runtime.is_some();
            let executor = services.executor.clone();
            let external_plugins = services.external_plugins.clone();
            let external_plugin_settings = services.external_plugin_settings.clone();
            let external_plugin_views = services.external_plugin_views.clone();
            // The extended page is created alongside the setting pop-up. The services and compatible APIs are still frozen at the composite level before being injected into the system.
            let extensions = services.extensions.clone();
            let mcp_stdio_launch = services.mcp_stdio_launch.clone();
            let theme_import_loader = services.theme_import_loader.clone();
            cx.new(|cx| {
                let services = PreferencesPanelServices {
                    preferences,
                    profiles,
                    vault_keys,
                    configuration_sync,
                    configuration_directory,
                    configuration_changes,
                    external_protocol,
                    mcp_runtime_available,
                    mcp_runtime: services.mcp_runtime.clone(),
                    executor,
                };
                let panel = PreferencesPanel::new(services, window, cx)
                    .with_mcp_stdio_launch(mcp_stdio_launch)
                    .with_external_plugin_settings(
                        external_plugins,
                        external_plugin_settings,
                        external_plugin_views,
                    )
                    // The page header compatibility with the API must be consistent with the actual
                    // version of the application that was released. If the old version is used,
                    // directories that support version 1.1 will be mistakenly identified as not
                    // supporting it, resulting in the entire page becoming unavailable after the
                    // source is changed.
                    .with_extensions(
                        extensions,
                        kerminal_application::plugins::HOST_API_VERSION.into(),
                    );
                let panel = match theme_import_loader {
                    Some(loader) => panel.with_theme_import_loader(loader),
                    None => panel,
                };
                match hosts {
                    Some(hosts) => panel.with_host_management_service(hosts),
                    None => panel,
                }
            })
        };
        let initial_plugin_tools = registered_plugin_tool_presentations(&plugin_tools);
        if !initial_plugin_tools.is_empty() {
            preferences_panel.update(cx, |panel, cx| {
                panel.set_registered_plugin_tools(initial_plugin_tools, cx);
            });
        }
        let preferences_event_subscription = cx.subscribe_in(
            &preferences_panel,
            window,
            |root, _panel, event, window, cx| match event {
                PreferencesEvent::ProfilesChanged => {
                    preferences::refresh_profile_directory(root, cx);
                    cx.emit(RootViewEvent::HostDirectoryCommitted);
                }
                PreferencesEvent::SettingsLoaded(settings) => {
                    root.pending_tool_rail_placement_focus = None;
                    root.apply_settings_snapshot(settings.clone(), window, cx);
                }
                PreferencesEvent::SettingsSaved(settings) => {
                    root.apply_settings_snapshot(settings.clone(), window, cx);
                    root.complete_tool_rail_placement_focus(window, cx);
                    cx.emit(RootViewEvent::PreferencesCommitted);
                }
                PreferencesEvent::SettingsPreview(settings) => {
                    root.apply_settings_snapshot(settings.clone(), window, cx);
                }
                PreferencesEvent::CloseRequested => {
                    root.close_preferences_tab(window, cx);
                }
                PreferencesEvent::ReturnToHostEditorRequested => {
                    root.request_close_preferences_tab(window, cx);
                }
                PreferencesEvent::ExtensionsRestartRequested => {
                    root.begin_extensions_restart(window, cx);
                }
                PreferencesEvent::QuitConfirmationRequested => {
                    root.show_preferences_quit_confirmation(window, cx);
                }
                PreferencesEvent::LeaveConfirmationChanged => cx.notify(),
                PreferencesEvent::QuitConfirmed => {
                    root.handle_preferences_quit_result(true, cx);
                }
                PreferencesEvent::QuitCancelled => {
                    root.handle_preferences_quit_result(false, cx);
                }
                PreferencesEvent::QuitDeferred { message } => {
                    root.pending_quit_intent = None;
                    root.status = Some(message.clone().into());
                    cx.notify();
                }
                PreferencesEvent::WorkbenchLayoutPersisted { request_id, layout } => {
                    root.accept_workbench_layout_receipt(*request_id, layout.clone(), cx);
                    cx.emit(RootViewEvent::PreferencesCommitted);
                }
                PreferencesEvent::WorkbenchLayoutSaveFailed { message, .. } => {
                    // Even if the old A fails, the blocking still continues; it’s not possible to ignore the failure of the owner based on the request_id.
                    root.workbench_layout_save_error = Some(message.clone().into());
                    root.pending_quit_intent = None;
                    root.open_preferences_tab(window, cx);
                    cx.notify();
                }
                PreferencesEvent::AgentLauncherSaved(settings) => {
                    root.apply_custom_agent_manager_outcome(
                        crate::features::agents::CustomAgentManagerWriteOutcome::Confirmed(
                            settings.clone(),
                        ),
                        window,
                        cx,
                    );
                    cx.emit(RootViewEvent::PreferencesCommitted);
                }
                PreferencesEvent::AgentLauncherSaveFailed { code, message } => {
                    use crate::features::agents::CustomAgentManagerWriteOutcome as Outcome;
                    let outcome = match code {
                        kerminal_application::PublicErrorCode::Conflict => {
                            Outcome::Conflict(message.clone())
                        }
                        kerminal_application::PublicErrorCode::OutcomeUnknown => {
                            Outcome::OutcomeUnknown(message.clone())
                        }
                        _ => Outcome::Failed(message.clone()),
                    };
                    root.apply_custom_agent_manager_outcome(outcome, window, cx);
                }
                PreferencesEvent::AgentLauncherReadBack {
                    settings,
                    retry_allowed,
                } => {
                    if root
                        .preferences_panel
                        .read(cx)
                        .agent_launcher_settings_for_manager()
                        .is_ok()
                        && let Some(snapshot) = root.preferences_panel.read(cx).settings_snapshot()
                    {
                        root.apply_settings_snapshot(snapshot, window, cx);
                    }
                    root.apply_custom_agent_manager_outcome(
                        crate::features::agents::CustomAgentManagerWriteOutcome::ReadBack {
                            settings: settings.clone(),
                            retry_allowed: *retry_allowed,
                        },
                        window,
                        cx,
                    );
                }
                PreferencesEvent::AgentLauncherReadBackFailed { message } => {
                    root.apply_custom_agent_manager_outcome(
                        crate::features::agents::CustomAgentManagerWriteOutcome::ReadBackFailed(
                            message.clone(),
                        ),
                        window,
                        cx,
                    );
                }
            },
        );
        let file_editor_workspace = services.file_editor.clone().map(|service| {
            let executor = services.executor.clone();
            let target_name_lookup = crate::features::files::FileTargetNameLookup::new(
                services.hosts.clone(),
                services.operations.clone(),
            );
            cx.new(|cx| FileEditorWorkspace::new(service, executor, target_name_lookup, window, cx))
        });
        let commands_view = Self::create_commands_view(&services, window, cx);
        let (
            snippet_editor_visibility_subscription,
            snippet_terminal_fill_subscription,
            snippet_current_command_subscription,
            snippet_host_move_subscription,
        ) = Self::subscribe_commands_view(commands_view.as_ref(), window, cx);
        let connections_panel = services.hosts.clone().map(|hosts| {
            let rdp = services.rdp_launcher.clone();
            let rdp_status = services.rdp_launch_status.clone();
            let serial_ports = services.serial_ports.clone();
            let connection_probe = services.connection_probe.clone();
            let external_launch = services.external_launch.clone();
            let profiles = services.profiles.clone();
            let executor = services.executor.clone();
            let recovery = configuration_recovery.clone();
            let configuration_changes = services.configuration_changes.clone();
            cx.new(|cx| {
                let mut panel = crate::features::connections::ConnectionsPanel::new(
                    hosts, rdp, executor, recovery, window, cx,
                )
                .with_profiles(profiles, cx)
                .with_host_form_factories(services.host_form_factories.clone());
                // The desktop service is injected only after the setter methods provided by the parallel wizard are called. If certain capabilities are missing, the original connection panel will remain intact.
                if let Some(service) = services.ssh_config_import.as_ref() {
                    panel.set_ssh_config_import_service(service.clone());
                }
                let panel = match services.known_hosts.clone() {
                    Some(known_hosts) => panel.with_known_hosts(known_hosts),
                    None => panel,
                };
                let panel = match services.plugin_hosts.clone() {
                    Some(service) => panel.with_plugin_hosts(service),
                    None => panel,
                };
                let panel = match external_launch {
                    Some(service) => panel.with_external_launch_service(service),
                    None => panel,
                };
                let panel = match configuration_changes {
                    Some(changes) => panel.with_configuration_changes(changes),
                    None => panel,
                };
                let panel = match serial_ports {
                    Some(service) => panel.with_serial_port_service(service),
                    None => panel,
                };
                let panel = match connection_probe {
                    Some(service) => panel.with_connection_probe_service(service),
                    None => panel,
                };
                let mut panel = match rdp_status {
                    Some(service) => panel.with_rdp_launch_status_service(service),
                    None => panel,
                };
                // Even if the blank connection page has not been mounted yet, configuration changes should be subscribed to in real time. This ensures that the revision value when deleting items in the right column of the left sidebar is up-to-date compared to the number of hosts within the group.
                panel.start_configuration_watch(cx);
                panel
            })
        });
        let host_navigation = services.hosts.clone().map(|hosts| {
            let executor = services.executor.clone();
            let profiles = services.profiles.clone();
            let recovery = configuration_recovery.clone();
            let configuration_changes = services.configuration_changes.clone();
            cx.new(|cx| {
                let navigation =
                    HostNavigation::new(hosts, Some(profiles), executor, recovery, window, cx);
                match configuration_changes {
                    Some(changes) => navigation.with_configuration_changes(changes),
                    None => navigation,
                }
            })
        });
        let host_navigation_event_subscription = host_navigation.as_ref().map(|navigation| {
            cx.subscribe_in(
                navigation,
                window,
                |root, _navigation, event, window, cx| {
                    connections::handle_host_navigation_event(root, event, window, cx);
                },
            )
        });
        let split_target_picker = cx.new(|cx| {
            split_target_picker::SplitTargetPicker::new(host_navigation.clone(), window, cx)
        });
        let split_target_picker_event_subscription = cx.subscribe_in(
            &split_target_picker,
            window,
            |root, _picker, event, window, cx| {
                root.handle_split_target_picker_event(event.clone(), window, cx);
            },
        );
        let proxy_panel = services.operations.as_ref().and_then(|operations| {
            operations.terminal_proxy().map(|_| {
                cx.new(|_| {
                    crate::features::operations::proxy_panel::ProxyApplicationPanel::new(
                        crate::features::operations::proxy_panel::ProxyPanelProjection::default(),
                    )
                })
            })
        });
        let proxy_panel_event_subscription = proxy_panel.as_ref().map(|panel| {
            cx.subscribe_in(panel, window, |root, source, event, _, cx| {
                root.handle_proxy_panel_event(source.clone(), event, cx);
            })
        });
        let operations_view = services.operations.clone().map(|operations| {
            let executor = services.executor.clone();
            let proxy_panel = proxy_panel.clone();
            cx.new(|_| {
                let view = crate::features::operations::OperationsView::new(operations, executor);
                match proxy_panel {
                    Some(panel) => view.with_proxy_panel(panel),
                    None => view,
                }
            })
        });
        let operations_event_subscription = operations_view.as_ref().map(|operations| {
            cx.subscribe_in(
                operations,
                window,
                |root, operations_view, event, window, cx| {
                    let panes_before = root
                        .workspace_runtime
                        .panes()
                        .map(|(pane_id, _)| pane_id.clone())
                        .collect::<Vec<_>>();
                    if let crate::features::operations::OperationsEvent::RootConfirmationChanged =
                        event
                    {
                        let active = operations_view.read(cx).root_confirmation_active();
                        root.sync_operations_root_confirmation(
                            operations_view.clone(), active, window, cx,
                        );
                    } else if let crate::features::operations::OperationsEvent::ContainerExecRequested {
                        target,
                        ..
                    } = event
                    {
                        let target = target.clone();
                        operations::handle_operations_event(root, event, operations_view, window, cx);
                        if let Some((pane_id, _)) =
                            root.workspace_runtime.panes().find(|(pane_id, pane)| {
                                !panes_before.contains(pane_id)
                                    && pane.phase == RuntimePanePhase::RestorePending
                            })
                        {
                            root.container_exec_refresh_targets.insert(
                                pane_id.clone(),
                                ContainerExecRefreshTarget {
                                    operations: operations_view.clone(),
                                    host_id: target.host_id,
                                    runtime: target.runtime,
                                },
                            );
                        }
                    } else {
                        operations::handle_operations_event(root, event, operations_view, window, cx);
                    }
                },
            )
        });
        let agents_panel = services.agents.clone().map(|agents| {
            let executor = services.executor.clone();
            cx.new(|cx| {
                crate::features::agents::AgentsPanel::new(
                    agents,
                    executor,
                    AgentSessionScope::Global,
                    window,
                    cx,
                )
            })
        });
        let context_panel = Some(cx.new(|_| {
            crate::features::context::ContextPanel::new(
                services.agents.clone(),
                services.executor.clone(),
            )
            .with_sessions(services.sessions.clone())
        }));
        let context_panel_event_subscription = context_panel.as_ref().map(|panel| {
            cx.subscribe_in(panel, window, |root, _panel, event, window, cx| {
                root.handle_context_panel_event(event.clone(), window, cx);
            })
        });
        let logs_view = Self::create_logs_view(&services, window, cx);
        let logs_fill_subscription = Self::subscribe_logs_view(logs_view.as_ref(), window, cx);
        let mcp_runtime_panel = services.mcp_runtime.clone().map(|runtime| {
            let executor = services.executor.clone();
            cx.new(|_| crate::features::mcp_runtime::McpRuntimePanel::new(runtime, executor))
        });
        let updates_panel = cx.new(|_| {
            crate::features::updates::UpdatesPanel::with_notifications(
                services.update_service.clone(),
                services.executor.clone(),
                services.notifications.clone(),
            )
        });
        preferences_panel.update(cx, |panel, cx| {
            panel.attach_inline_updates(updates_panel.clone(), cx);
            panel.attach_notifications(services.notifications.clone());
            panel.attach_screen_color_sampler(services.screen_color_sampler.clone());
        });
        let updates_event_subscription =
            cx.subscribe_in(&updates_panel, window, |root, _panel, event, window, cx| {
                root.handle_updates_event(event, window, cx)
            });
        let updates_observer_subscription = cx.observe(&updates_panel, |_, _, cx| cx.notify());
        let quick_open_view = Some(cx.new(|cx| {
            crate::features::quick_open::QuickOpenView::new(services.clone(), window, cx)
        }));
        let quick_open_event_subscription = quick_open_view.as_ref().map(|view| {
            cx.subscribe_in(view, window, |root, _view, event, window, cx| {
                root.handle_quick_open_event(event, window, cx);
            })
        });
        let workspace_orphan_cleanup_panel =
            Some(cx.new(|_| workspace_orphan_cleanup::WorkspaceOrphanCleanupPanel::new()));
        let workspace_orphan_cleanup_subscription =
            workspace_orphan_cleanup_panel.as_ref().map(|panel| {
                cx.subscribe_in(panel, window, |root, _panel, event, _, cx| {
                    root.handle_workspace_orphan_cleanup_event(event.clone(), cx);
                })
            });
        let agent_terminal_tools = services.agents.as_ref().map(|_| {
            cx.new(|cx| crate::features::terminal_tools::TerminalToolsView::new(None, window, cx))
        });
        let agent_terminal_tools_event_subscription = agent_terminal_tools.as_ref().map(|tools| {
            cx.subscribe_in(tools, window, |root, tools, event, window, cx| {
                if !command_blocks::handle_event_from(root, tools.clone(), event, window, cx) {
                    root.handle_terminal_tools_event_from(tools.clone(), event, window, cx);
                }
                if let crate::features::terminal_tools::TerminalToolsEvent::CloseSearch {
                    session_id,
                    restore_focus: true,
                    ..
                } = event
                    && root.agent_terminal_session_id.as_ref() == Some(session_id)
                    && root.agent_terminal_lifecycle == Some(SessionLifecycle::Running)
                    && let Some(input) = root.pane_input_handlers.get(session_id)
                {
                    root.focus_agent_terminal(input.entity.clone(), window, cx);
                }
            })
        });
        let agent_terminal_tools_observer_subscription =
            agent_terminal_tools.as_ref().map(|tools| {
                cx.observe(tools, |root, _, cx| {
                    root.sync_agent_pane_view(cx);
                    cx.notify();
                })
            });
        let workspace_tabs_view = cx.new(|_| WorkspaceTabs::new(Vec::new()));
        let workspace_tabs_root = cx.weak_entity();
        workspace_tabs_view.update(cx, |tabs, cx| {
            tabs.set_secondary_window(matches!(window_role, WindowRole::Secondary { .. }));
            tabs.set_host_navigation(host_navigation.clone(), cx);
            let root = workspace_tabs_root.clone();
            tabs.set_close_confirmation_focus_hook(
                Some(std::rc::Rc::new(
                    move |phase, target, request_id, window, tabs_cx| {
                        let _ = root.update(tabs_cx, |root, cx| {
                            root.handle_workspace_tab_close_confirmation_focus(
                                phase,
                                target.clone(),
                                request_id,
                                window,
                                cx,
                            );
                        });
                    },
                )),
                cx,
            );
            let can_disable_panel = preferences_panel.downgrade();
            let disable_panel = preferences_panel.downgrade();
            tabs.set_close_confirmation_preference_hook(
                Some(
                    crate::features::workspace_tabs::WorkspaceTabCloseConfirmationPreferenceHook {
                        can_disable: std::rc::Rc::new(move |app| {
                            can_disable_panel
                                .upgrade()
                                .is_some_and(|panel| panel.read(app).can_edit_settings())
                        }),
                        disable: std::rc::Rc::new(move |app| {
                            if let Some(panel) = disable_panel.upgrade() {
                                panel.update(app, |panel, cx| {
                                    panel.set_confirm_close_tab(false, cx);
                                });
                            }
                        }),
                    },
                ),
                cx,
            );
        });
        let workspace_tabs_create_subscription = cx.subscribe_in(
            &workspace_tabs_view,
            window,
            |root, _tabs, event: &WorkspaceTabsCreateEvent, window, cx| {
                root.handle_workspace_tabs_create_event(event, window, cx);
            },
        );
        // First, the Controller needs to confirm the intention to activate it. If the request is rejected, no callback is allowed to change the visible pane of the Root component.
        let workspace_tabs_subscription = cx.subscribe_in(
            &workspace_tabs_view,
            window,
            |root, _tabs, event, window, cx| {
                let activation_accepted = root.handle_workspace_tab_event(event, window, cx);
                if activation_accepted && let WorkspaceTabEvent::Activate(tab_id) = event {
                    root.activate_workspace_tab(tab_id, window, cx);
                }
            },
        );
        let workspace_tabs_observer_subscription =
            cx.observe_in(&workspace_tabs_view, window, |_root, _tabs, _window, cx| {
                cx.notify()
            });
        let connections_event_subscription = connections_panel.as_ref().map(|panel| {
            cx.subscribe_in(
                panel,
                window,
                |root, _panel, event, window, cx| {
                    if !connections::handle_connections_event(root, event, window, cx) {
                        // The external target supports RAII leasing mechanism. Currently, the Root
                        // node has not provided a workspace consumer. Therefore, this scope is
                        // explicitly rejected and released, preventing any “unprocessed” tasks from
                        // being falsely reported as successfully connected.
                        root.status = Some(
                            crate::locale::text(
                                "外部终端目标目前无法打开，临时连接已取消。",
                                "This external terminal target cannot be opened yet; its temporary connection was cancelled.",
                            )
                        );
                        cx.notify();
                    }
                },
            )
        });
        let connections_editor_observer = connections_panel.as_ref().map(|panel| {
            cx.observe_in(panel, window, |root, panel, window, cx| {
                let (preflight_changed, catalog_loaded, editor_open, prompt_open) = {
                    let panel = panel.read(cx);
                    (
                        sidebar_containers::sync_preflight(root, panel),
                        panel.catalog_loaded(),
                        panel.editor_open(),
                        panel.root_confirmation_active(),
                    )
                };
                let selection_cleared = catalog_loaded
                    && connections::reconcile_selected_host_with_catalog(root, &panel, cx);
                if preflight_changed || selection_cleared {
                    cx.notify();
                }
                root.sync_connection_editor_modal(editor_open, prompt_open, window, cx);
            })
        });
        let agent_event_subscription = agents_panel
            .as_ref()
            .map(|panel| Self::subscribe_agent_panel(panel, window, cx));
        let files_pane_subscriptions = files_pane
            .as_ref()
            .map(|pane| Self::subscribe_files_pane_events(pane, window, cx));
        let sftp_panel_subscriptions = sftp_panel
            .as_ref()
            .map(|pane| Self::subscribe_files_pane_events(pane, window, cx));
        let editor_event_subscription = file_editor_workspace.as_ref().map(|editor| {
            cx.subscribe_in(
                editor,
                window,
                |root, editor, event, window, cx| match event {
                    FileEditorWorkspaceEvent::QuitReady => {
                        let _ = window;
                        root.emit_quit_ready(cx);
                    }
                    FileEditorWorkspaceEvent::QuitCancelled => {
                        root.cancel_pending_update_install(cx);
                        root.pending_quit_intent = None;
                        root.quit_preparation_failure = None;
                        root.cancel_secondary_close(cx);
                        let projection = editor.read(cx).workspace_projection();
                        root.push_editor_workspace_projection(projection, window, cx);
                    }
                    FileEditorWorkspaceEvent::WorkspaceProjectionChanged => {
                        let projection = editor.read(cx).workspace_projection();
                        root.push_editor_workspace_projection(projection, window, cx);
                    }
                    FileEditorWorkspaceEvent::WorkspaceGroupClosePrepared { operation_id } => {
                        root.handle_workspace_file_group_prepared(operation_id.clone(), window, cx);
                    }
                    FileEditorWorkspaceEvent::WorkspaceGroupCloseResolved {
                        operation_id,
                        closed,
                    } => {
                        root.handle_workspace_file_group_close_result(
                            operation_id.clone(),
                            *closed,
                            window,
                            cx,
                        );
                    }
                    FileEditorWorkspaceEvent::WorkspaceTabCloseResolved {
                        operation_id,
                        endpoint,
                        closed,
                    } => root.handle_workspace_file_close_result(
                        operation_id.clone(),
                        endpoint.clone(),
                        *closed,
                        window,
                        cx,
                    ),
                },
            )
        });
        let editor_confirmation_observer = file_editor_workspace.as_ref().map(|editor| {
            cx.observe_in(editor, window, |root, editor, window, cx| {
                let active = editor.read(cx).root_confirmation_active();
                root.sync_editor_root_confirmation(editor.clone(), active, window, cx);
            })
        });
        let terminal_activation_subscription =
            cx.observe_window_activation(window, |root, window, cx| {
                root.content_window_active = window.is_window_active();
                // Counting for native acceptance checks: In the second top-level window, when the
                // main window is truly deactivated/activated, the driver can then verify that the
                // events observed indeed occurred. This prevents the workspace being treated as an
                // inter-window activity.
                if cfg!(any(test, feature = "right-rail-acceptance")) {
                    if window.is_window_active() {
                        root.acceptance_activation_events =
                            root.acceptance_activation_events.saturating_add(1);
                    } else {
                        root.acceptance_deactivation_events =
                            root.acceptance_deactivation_events.saturating_add(1);
                    }
                }
                root.sync_plugin_content_visibility(cx);
                if !window.is_window_active() {
                    // The loose key may end up reaching other windows. After becoming inoperative, it will no longer be able to use the original shortcut keys, or press the key repeatedly.
                    root.clear_keybinding_chord();
                    // When an application is deactivated, any ongoing drag operations and edge scrolling will be stopped immediately. The GPUI will not attempt to clean up the `active_drag` state of the application.
                    root.cancel_workbench_drag(window, cx);
                }
                // Both bidirectional activation changes are submitted during the event phase. The
                // complete tool projection includes: using the first frame directly when
                // deactivated (false), and using the first frame directly when activated (true).
                // This prevents either direction from drawing the placeholder as "unavailable"
                // before deferring the restoration. This is similar to the gate mechanism for
                // Tab/Pane switching; the reconciliation of the same Tab will be delayed, without
                // re-creating the panel or terminal entity.
                root.sync_tool_projection_before_first_draw(window, cx);
                if window.is_window_active() && root.agent_tool_panel_is_visible() {
                    root.request_agent_snapshot(cx);
                }
                root.cancel_unfocused_pane_compositions(window, cx);
                cx.notify();
            });
        let window_bounds_subscription = cx.observe_window_bounds(window, |root, window, cx| {
            root.reconcile_rdp_fullscreen(window, cx);
            root.reconcile_snippets_host(window, cx);
        });
        let root_entity = cx.entity();
        window.on_window_should_close(cx, move |window, cx| {
            root_entity.update(cx, |root, cx| {
                root.cancel_workbench_drag(window, cx);
                root.handle_window_close_request(window, cx);
            });
            // Hide the window when there is a tray; otherwise, exit through the unified gate. Never bypass the protection mechanism for dirty states.
            false
        });
        let initial_color_scheme = TerminalColorScheme::Kerminal;
        let initial_workspace_sessions = match window_role {
            WindowRole::Primary => services.workspace_sessions.clone(),
            WindowRole::Secondary { .. } => None,
        };
        let workspace_load_pending = initial_workspace_sessions.is_some();
        let workspace_executor = services.executor.clone();
        cx.spawn(async move |this, cx| {
            let Some(workspace_sessions) = initial_workspace_sessions else {
                return;
            };
            let workspace_result = workspace_executor
                .run(move |cancellation| async move { workspace_sessions.load(cancellation).await })
                .await;
            let _ = this.update(cx, |root, cx| {
                match workspace_result {
                    Ok(load) => {
                        let initial_install = root.workspace_load_pending;
                        root.install_workspace_load(load, cx);
                        root.workspace_load_pending = false;
                        root.request_startup_workspace_focus(initial_install, cx);
                    }
                    Err(error) => {
                        root.workspace_session_state = None;
                        root.workspace_session_error =
                            Some(error.public_message().to_owned().into());
                        root.workspace_load_pending = false;
                    }
                }
                cx.notify();
            });
        })
        .detach();
        let workspace_broadcast = Self::init_workspace_broadcast(window, cx);
        let (initial_controller, memory_error) = match window_role {
            WindowRole::Primary => (None, None),
            WindowRole::Secondary { .. } => match WorkspaceController::from_memory() {
                Ok(controller) => (Some(controller), None),
                Err(error) => (
                    None,
                    Some(SharedString::from(error.public_message().to_owned())),
                ),
            },
        };
        let mut root = Self {
            window_handle: window.window_handle(),
            window_role,
            window_coordinator: None,
            window_transfer_preparing: None,
            pending_window_transfer: None,
            secondary_close: None,
            services,
            tray_owner_installed: false,
            is_creating_session: false,
            pending_terminal_creation_owner: None,
            status: memory_error.or(content_registration_error),
            status_toast_revision: 0,
            status_toast_observed: None,
            configuration_recovery,
            settings_snapshot: None,
            window_appearance: initial_appearance,
            session_commands: session_queue::SessionCommandQueues::default(),
            terminal_wheels: terminal_wheel::TerminalWheelState::default(),
            quick_select: None,
            copy_mode: None,
            serial_toolbars: HashMap::new(),
            serial_requests: Default::default(),
            keyword_triggers: keyword_triggers::KeywordTriggerRuntime::default(),
            pending_ssh_drop: None,
            host_key_generation: 0,
            session_watch_cancellations: HashMap::new(),
            zmodem_ui: zmodem::ZmodemUiState::default(),
            pane_input_handlers: HashMap::new(),
            terminal_view_bindings: HashMap::new(),
            pane_input_binding_requests: HashMap::new(),
            pane_input_binding_failures: HashSet::new(),
            pane_input_binding_request_generation: 0,
            pending_pane_focus_intent: None,
            pane_focus_intent_generation: 0,
            pending_tool_rail_placement_focus: None,
            tool_rail_rendered_compact: (false, None),
            #[cfg(feature = "right-rail-acceptance")]
            right_rail_acceptance_active_override: false,
            broadcast_session_ids: None,
            broadcast_generation: 0,
            pending_broadcast_generation: None,
            workspace_broadcast,
            pending_key_commits: VecDeque::new(),
            key_commit_generation: 0,
            keybinding_runtime: {
                let mut runtime = keybindings::RootKeybindingRuntime::default();
                let defaults = crate::keybindings::merge_runtime_default_keybindings(
                    &[],
                    crate::keybindings::KeybindingPlatform::current(),
                );
                runtime.update(&defaults);
                runtime
            },
            plugin_commands: plugin_commands::PluginCommandState::default(),
            keybinding_focus: keybinding_focus::KeybindingFocusTracker::default(),
            terminal_command_suggestions: command_suggestions::TerminalCommandSuggestionBridge::new(
            ),
            pending_suggestion_snapshot: None,
            terminal_command_contexts: HashMap::new(),
            command_line_projection: command_line_projection::CommandLineProjection::default(),
            suggestion_menu: None,
            suggestion_menu_binding: None,
            _suggestion_menu_subscription: None,
            focus_handle,
            compact_drawer_focus_handle,
            compact_drawer_return_focus: None,
            compact_host_drawer_open: false,
            compact_tool_drawer_open: false,
            preferences_tab_id: TabId::new(),
            preferences_tab_open: false,
            preferences_tab_generation: 0,
            preferences_close_after_batch: None,
            preferences_return_to_sftp_workbench: false,
            connections_modal_focus_handle,
            connections_modal_open: false,
            connections_modal_suspended_for_preferences: false,
            connection_prompt_modal_open: false,
            connections_modal_return_focus: None,
            connections_modal_generation: 0,
            group_rename_return_surface: None,
            root_confirmation_owner: None,
            root_confirmation_operations_view: None,
            root_confirmation_file_pane: None,
            root_confirmation_editor: None,
            root_confirmation_return_focus: None,
            root_confirmation_generation: 0,
            snippet_editor_modal_focus_handle,
            snippet_editor_modal_open: false,
            snippet_editor_modal_return_focus: None,
            snippet_editor_modal_generation: 0,
            custom_agent_manager: None,
            custom_agent_manager_subscription: None,
            custom_agent_manager_return_focus: None,
            reported_focus_session: None,
            _focus_in_subscription: focus_in_subscription,
            _focus_out_subscription: focus_out_subscription,
            _floating_drag_focus_lost_subscription: floating_drag_focus_lost_subscription,
            center_panel: CenterPanel::Terminal,
            theme_mode: initial_theme_mode,
            terminal_metrics: TerminalMetrics::from_settings(
                &TerminalSettings::default(),
                &window.text_system().all_font_names(),
            ),
            terminal_scrollback: usize::try_from(TerminalSettings::default().scrollback)
                .unwrap_or(5_000),
            files_pane,
            sftp_panel,
            preferred_files_view_mode: crate::features::files::FilesViewMode::default(),
            preferences_panel,
            file_editor_workspace,
            _editor_confirmation_observer: editor_confirmation_observer,
            commands_view,
            _snippet_editor_visibility_subscription: snippet_editor_visibility_subscription,
            _snippet_terminal_fill_subscription: snippet_terminal_fill_subscription,
            _snippet_current_command_subscription: snippet_current_command_subscription,
            _snippet_host_move_subscription: snippet_host_move_subscription,
            connections_panel,
            operations_view,
            _operations_event_subscription: operations_event_subscription,
            proxy_panel,
            _proxy_panel_event_subscription: proxy_panel_event_subscription,
            proxy_runtime: proxy_runtime::ProxyRuntime::default(),
            initial_proxy_notice: None,
            container_exec_refresh_targets: HashMap::new(),
            agents_panel,
            agent_panel_tab_id: None,
            retained_agent_panels: HashMap::new(),
            agent_target_candidate: CachedAgentTargetCandidate(None),
            right_dock_collapsed: false,
            agent_terminal_tools,
            _agent_terminal_tools_event_subscription: agent_terminal_tools_event_subscription,
            _agent_terminal_tools_observer_subscription: agent_terminal_tools_observer_subscription,
            terminal_tools_runtime: terminal_tools_runtime::TerminalToolsRuntime::default(),
            command_block_runtime: command_blocks::CommandBlockRuntime::default(),
            selected_agent_session_id: None,
            agent_terminal_session_id: None,
            agent_terminal_snapshot: None,
            agent_terminal_size: None,
            agent_terminal_lifecycle: None,
            pending_agent_resizes: HashMap::new(),
            failed_session_resizes: HashMap::new(),
            focused_agent_terminal: false,
            agent_terminal_visible: false,
            pending_agent_focus_intent: None,
            agent_watch_generation: 0,
            agent_watch_cancellation: CancellationToken::new(),
            agent_needs_snapshot: false,
            selected_host_id: None,
            selected_plugin_host_id: None,
            _files_pane_subscriptions: files_pane_subscriptions,
            _sftp_panel_subscriptions: sftp_panel_subscriptions,
            _editor_event_subscription: editor_event_subscription,
            _preferences_event_subscription: preferences_event_subscription,
            _connections_event_subscription: connections_event_subscription,
            _connections_editor_observer: connections_editor_observer,
            host_navigation,
            _host_navigation_event_subscription: host_navigation_event_subscription,
            split_target_picker,
            split_target_picker_generation: 0,
            split_open_batch: None,
            split_batch_abort_status: None,
            _split_target_picker_event_subscription: split_target_picker_event_subscription,
            _agent_event_subscription: agent_event_subscription,
            updates_panel,
            _updates_observer_subscription: updates_observer_subscription,
            quick_open_view,
            quick_open_modal_open: false,
            quick_open_return_focus: None,
            _quick_open_event_subscription: quick_open_event_subscription,
            mcp_runtime_panel,
            _updates_event_subscription: updates_event_subscription,
            workspace_session_state: None,
            workspace_session_error: None,
            workspace_persistence_error: None,
            workspace_persistence_notice_dismissed: false,
            workspace_persistence_readback_in_flight: false,
            rdp_fullscreen: None,
            rdp_fullscreen_generation: 0,
            rdp_detached: std::collections::HashMap::new(),
            rdp_detaching: std::collections::HashMap::new(),
            workspace_controller: initial_controller,
            workspace_runtime: WorkspaceRuntime::default(),
            workspace_files: workspace_files::WorkspaceFileRuntime::default(),
            editor_navigation_sync_pending: false,
            files_workspace_selection: workspace_files::FilesWorkspaceSelection::default(),
            sftp_workbench_tab_id: TabId::new(),
            sftp_workbench_tab_open: false,
            sftp_workbench_close_after_batch: None,
            surface_navigation_generation: 0,
            pending_sidebar_container: None,
            pending_sftp_navigation: None,
            pending_plugin_host_open: None,
            latest_sftp_request_id: None,
            pending_sftp_transfer_navigation: None,
            pending_sftp_host_creation: None,
            pending_file_sftp_selections: VecDeque::new(),
            active_file_sftp_selection: None,
            workspace_orphan_cleanup_panel,
            _workspace_orphan_cleanup_subscription: workspace_orphan_cleanup_subscription,
            workspace_tabs_view,
            _workspace_tabs_subscription: workspace_tabs_subscription,
            _workspace_tabs_create_subscription: workspace_tabs_create_subscription,
            _workspace_tabs_observer_subscription: workspace_tabs_observer_subscription,
            workbench_motion,
            workbench_sidebar_resizable_state,
            _workbench_sidebar_resize_subscription: workbench_sidebar_resize_subscription,
            workbench_sidebar_restore_width: None,
            workbench_dock_restore_width: None,
            workbench_sidebar_restore_pending: false,
            workbench_dock_restore_pending: false,
            workbench_layout_restore_generation: 0,
            workbench_layout_intent: None,
            workbench_layout_save_error: None,
            workbench_top_restore_height: None,
            workbench_top_restore_pending: false,
            workbench_bottom_restore_height: None,
            workbench_bottom_restore_pending: false,
            host_sidebar_collapsed: false,
            secondary_workbench_layout_customized: false,
            workbench_dock_resizable_state,
            workbench_left_tool_resizable_state,
            workbench_top_resizable_state,
            workbench_bottom_resizable_state,
            tool_rail_state: workbench::ToolRailPanelState::default(),
            create_host_menu_open: false,
            suppress_next_create_host_click: false,
            create_host_menu: None,
            active_toolbar_drag: None,
            context_panel,
            _context_panel_event_subscription: context_panel_event_subscription,
            logs_view,
            _logs_fill_subscription: logs_fill_subscription,
            export_in_flight: HashSet::new(),
            projected_logs_target_for_test: None,
            tool_rail_operations_views: BTreeMap::new(),
            _tool_rail_operations_subscriptions: BTreeMap::new(),
            runtime_tmux_attachments: HashMap::new(),
            tool_rail_proxy_panels: BTreeMap::new(),
            _tool_rail_proxy_panel_subscriptions: BTreeMap::new(),
            tab_tool_contents_tab_id: None,
            retained_tab_tool_contents: HashMap::new(),
            session_reconnect: session_reconnect::SessionReconnectController::default(),
            workspace_renders: HashMap::new(),
            content_host,
            extensions_restart_pending: false,
            plugin_tools,
            plugin_tab_close_deadlines: BTreeMap::new(),
            active_content_scope: None,
            content_window_active: window.is_window_active(),
            acceptance_activation_events: 0,
            acceptance_deactivation_events: 0,
            content_failures: BTreeMap::new(),
            ready_content_pages: HashSet::new(),
            workspace_render_subscriptions: HashMap::new(),
            workspace_tools: HashMap::new(),
            workspace_tool_subscriptions: HashMap::new(),
            terminal_link_discovery_caches: HashMap::new(),
            workspace_restore_generations: HashMap::new(),
            #[cfg(feature = "acceptance-metrics")]
            pending_fresh_terminal_probes: HashMap::new(),
            workspace_restore_cancellations: HashMap::new(),
            workspace_resource_operations: HashMap::new(),
            pending_close_tab_confirmation_focus: None,
            pending_close_batch_confirmation_focus: None,
            pending_close_batch_focus: None,
            transfer_close_guard_generation: 0,
            pending_transfer_close_guard: None,
            workspace_load_pending,
            pending_external_activations: Vec::new(),
            external_ssh_attempts: HashMap::new(),
            pending_external_password_offers: VecDeque::new(),
            pending_external_password_retry: None,
            pending_quit_intent: None,
            quit_preparation_failure: None,
            quit_ready_emitted: false,
            quit_ready_intent: None,
            host_lifecycle: RootHostLifecycle::Running,
            host_shutdown_requested: false,
            host_shutdown_view_shown: false,
            host_failure_message: None,
            application_task_snapshot: kerminal_application::executor::ApplicationTaskSnapshot {
                accepting: true,
                active_tasks: 0,
            },
            failed_quit_intent: None,
            update_install_guard: UpdateInstallGuard::default(),
            pending_update_install: None,
            delegated_update_install: false,
            terminal_color_scheme: initial_color_scheme,
            cursor_blink_enabled: TerminalSettings::default().cursor_blink,
            cursor_blink_phase_visible: true,
            host_signal_task: None,
            visual_bells: HashMap::new(),
            visual_bell_generation: 0,
            terminal_pane_views: HashMap::new(),
            cursor_blink_task: None,
            plugin_ui_task: None,
            pending_palette_update: None,
            palette_update_running: false,
            palette_update_generation: 0,
            _appearance_subscription: appearance_subscription,
            _terminal_activation_subscription: terminal_activation_subscription,
            _window_bounds_subscription: window_bounds_subscription,
        };
        root.refresh_agent_target_candidate(cx);
        root.refresh_context_panel_projection(cx);
        root.refresh_proxy_panel(cx);
        root.refresh_workspace_orphan_cleanup(cx);
        root.observe_application_executor(cx);
        root.start_cursor_blink_clock(window, cx);
        root.start_host_signal_listener(window, cx);
        if window_role == WindowRole::Primary
            && let Some(bridge) = root.services.plugin_ui.clone()
        {
            match root.install_plugin_ui(&bridge, window, cx) {
                Ok(task) => root.plugin_ui_task = Some(task),
                Err(error) => root.status = Some(error.public_message().into()),
            }
        }
        if matches!(window_role, WindowRole::Secondary { .. }) {
            if let Some(settings) = initial_settings {
                root.apply_settings_snapshot(settings, window, cx);
            }
            root.refresh_workspace_views(cx);
        }
        root
    }
}
