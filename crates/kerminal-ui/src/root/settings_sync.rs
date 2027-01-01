//! Application executor status subscription, external activation queue, setting snapshot synchronization, palette and broadcast control module.
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// The snapshot of the subscribed shared executor is disabled. It only removes the workbench, without initiating or replacing the cleanup transactions of the host.
    ///
    /// @author kongweiguang
    pub(super) fn observe_application_executor(&mut self, cx: &mut Context<Self>) {
        let mut updates = self.services.executor.subscribe_state();
        let initial = *updates.borrow();
        self.apply_application_task_snapshot(initial, cx);
        cx.spawn(async move |this, cx| {
            loop {
                if updates.changed().await.is_err() {
                    return;
                }
                let snapshot = *updates.borrow();
                if this
                    .update(cx, |root, cx| {
                        root.apply_application_task_snapshot(snapshot, cx)
                    })
                    .is_err()
                {
                    return;
                }
            }
        })
        .detach();
    }

    /// Once the executor intake is closed, the workbench will be blocked in one-way mode. Whether it fails or succeeds will still be determined by the original host lifecycle notification system.
    ///
    /// @author kongweiguang
    pub(super) fn apply_application_task_snapshot(
        &mut self,
        snapshot: kerminal_application::executor::ApplicationTaskSnapshot,
        cx: &mut Context<Self>,
    ) {
        self.application_task_snapshot = snapshot;
        if !snapshot.accepting {
            self.cancel_plugin_host_open();
            self.plugin_commands.cancel();
            self.host_shutdown_requested = true;
            if self.host_lifecycle == RootHostLifecycle::Running {
                self.host_lifecycle = RootHostLifecycle::Stopping;
            }
        }
        cx.notify();
    }

    /// Generate candidate target options for the agent based on the layout of the controller’s
    /// active terminal and the Ready runtime pane. Do not infer targets from tabs outside the focus
    /// area. Candidate options are only used for new creations or explicit bindings. Changes to
    /// candidate options do not reload historical data; historical data is filtered by the
    /// session’s scope. The old panels are not refreshed when the cleanup and tag entities have not
    /// yet been updated, to avoid clearing old tag choices and historical filters with new tag
    /// targets.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_agent_target_candidate(&mut self, cx: &mut Context<Self>) {
        if self.host_shutdown_requested
            || self.agent_panel_tab_id
                != self
                    .workspace_controller
                    .as_ref()
                    .and_then(|controller| controller.snapshot().active_tab_id.clone())
        {
            return;
        }
        let candidate = self.current_agent_target_candidate();
        let candidate_changed = self.agent_target_candidate.0 != candidate;
        let summary = self.current_agent_target_summary();
        self.agent_target_candidate = CachedAgentTargetCandidate(candidate.clone());
        if let Some(panel) = self.agents_panel.clone() {
            panel.update(cx, |panel, cx| {
                if candidate_changed {
                    panel.set_target_candidate(candidate, cx);
                }
                panel.set_target_summary(Some(summary), cx);
            });
        }
    }

    /// The summary describes the preferred context of the entire Tab. It separates the binding with
    /// the Agent session; when the number of split panes changes, the count needs to be refreshed
    /// even if the candidates remain unchanged. The number of surviving panes is prioritized over
    /// the main pane. When the runtime has not been mounted yet, it reverts to the layout number,
    /// and internal identities are not displayed.
    ///
    /// @author kongweiguang
    pub(super) fn current_agent_target_summary(&self) -> String {
        let active_tab = self.workspace_controller.as_ref().and_then(|controller| {
            let snapshot = controller.snapshot();
            let active_tab_id = snapshot.active_tab_id.as_ref()?;
            snapshot
                .terminal_tabs
                .iter()
                .find(|tab| tab.id() == active_tab_id)
        });
        let Some(WorkspaceSessionTab::Terminal { title, layout, .. }) = active_tab else {
            return crate::locale::text("整个 Kerminal", "All of Kerminal").to_string();
        };
        let pane_ids = layout.pane_ids();
        let live_count = pane_ids
            .iter()
            .filter(|pane_id| self.workspace_runtime.pane(pane_id).is_some())
            .count();
        let count = if live_count > 0 {
            live_count
        } else {
            pane_ids.len().max(1)
        };
        let summary = crate::locale::text(
            format!("当前 Tab · {count} 个终端"),
            format!("Current tab · {count} terminals"),
        );
        let title = title.trim();
        if title.is_empty() {
            summary.to_string()
        } else {
            format!("{summary} · {title}")
        }
    }

    /// Only those targets that are marked as “Ready” in the active Terminal tab will be displayed. The same pane/tab headers will be shown again, but the bindings remain unchanged.
    pub(super) fn current_agent_target_candidate(
        &self,
    ) -> Option<crate::features::agents::AgentTargetCandidate> {
        let controller = self.workspace_controller.as_ref()?;
        let snapshot = controller.snapshot();
        let tab_id = snapshot.active_tab_id.as_ref()?;
        let Some(WorkspaceSessionTab::Terminal { title, layout, .. }) =
            snapshot.terminal_tabs.iter().find(|tab| tab.id() == tab_id)
        else {
            return None;
        };
        let pane_id = snapshot
            .focused_pane_id
            .as_ref()
            .filter(|pane_id| layout.contains_pane(pane_id))
            .cloned()
            .or_else(|| layout.pane_ids().into_iter().next())?;
        let pane = self.workspace_runtime.pane(&pane_id)?;
        if pane.tab_id != *tab_id || pane.phase != RuntimePanePhase::Ready {
            return None;
        }
        let session_id = pane.session_id.as_ref()?;
        let target = pane.target.as_ref()?;
        if !pane
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| &snapshot.session_id == session_id)
        {
            return None;
        }

        let (target_kind, target_ref) = match target {
            SessionTarget::Local(_) => ("local", None),
            SessionTarget::Ssh(target) => ("ssh", Some(target.host_id.as_str().to_owned())),
            SessionTarget::Telnet(target) => {
                ("telnet", Some(format!("{}:{}", target.host, target.port)))
            }
            SessionTarget::Serial(_) => ("serial", None),
            SessionTarget::Container(target) => ("container", Some(target.container_id.clone())),
        };
        let tab_title = title.trim();
        let pane_title = pane.persisted.title.trim();
        let label = if pane_title.is_empty() || pane_title == tab_title {
            title.clone()
        } else {
            format!("{tab_title} · {pane_title}")
        };
        Some(crate::features::agents::AgentTargetCandidate {
            binding: AgentTargetBinding {
                binding_id: None,
                generation: 0,
                pane_id: Some(pane_id),
                tab_id: Some(tab_id.clone()),
                terminal_session_id: Some(session_id.clone()),
                target_ref,
                target_kind: Some(target_kind.to_owned()),
                cwd: None,
                shell: None,
                live_status: AgentTargetLiveStatus::Ready,
                last_seen_at: None,
            },
            label,
        })
    }

    /// The tray that records the combination root confirmation of the tray owner; when there is no real owner, the window must be closed by exiting the gate.
    pub fn set_tray_owner_installed(&mut self, installed: bool, _cx: &mut Context<Self>) {
        self.tray_owner_installed = installed;
    }

    /// The combined root can only be used to return prompts related to the operational state of processes that have been masked. The text content is not considered part of the business state information.
    pub fn report_host_status(
        &mut self,
        safe_message: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.status = Some(safe_message.into());
        cx.notify();
    }

    /// After the automatic recovery is completed, the mounted settings will be refreshed to prevent users from having to close and reopen the application in order to see the results.
    ///
    /// @author kongweiguang
    pub fn refresh_mcp_runtime(&mut self, cx: &mut Context<Self>) {
        if !self.host_shutdown_requested {
            self.preferences_panel
                .update(cx, |panel, cx| panel.refresh_mcp_runtime(cx));
        }
    }

    /// Send the activation process for initial startup and single-instance forwarding to the same use case, and merge any unfinished requests that are identical to each other.
    ///
    /// @author kongweiguang
    pub fn queue_external_activation(
        &mut self,
        activation: ExternalActivation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.host_lifecycle != RootHostLifecycle::Running {
            self.status = Some(crate::locale::text(
                "应用正在停止，无法接收新的外部连接。",
                "The application is stopping and cannot accept another external connection.",
            ));
            cx.notify();
            return false;
        }
        if self.pending_external_activations.contains(&activation) {
            return true;
        }
        let Some(service) = self.services.external_launch.clone() else {
            self.status = Some(crate::locale::text(
                "外部启动服务未配置，未打开连接。",
                "External launch is unavailable; no connection was opened.",
            ));
            cx.notify();
            return false;
        };
        let Some(panel) = self.connections_panel.clone() else {
            self.status = Some(crate::locale::text(
                "主机连接面板不可用，未打开外部连接。",
                "The connection panel is unavailable; no external connection was opened.",
            ));
            cx.notify();
            return false;
        };

        self.pending_external_activations.push(activation.clone());
        self.set_center_panel(CenterPanel::Connections, window, cx);
        self.status = Some(crate::locale::text(
            "正在检查外部连接请求…",
            "Checking the external connection request…",
        ));
        let executor = self.services.executor.clone();
        let activation_for_task = activation.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    if cancellation.is_cancelled() {
                        return Err(AppError::cancelled("外部启动请求已取消"));
                    }
                    service.handle_activation(activation_for_task).await
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                root.pending_external_activations
                    .retain(|pending| pending != &activation);
                if root.host_lifecycle != RootHostLifecycle::Running {
                    return;
                }
                match result {
                    Ok(ExternalLaunchOutcome::Ignored) => {
                        root.status = None;
                    }
                    Ok(ExternalLaunchOutcome::UsernameRequired { request }) => {
                        panel.update(cx, |panel, cx| panel.request_external_username(request, cx));
                        root.status = None;
                    }
                    Ok(ExternalLaunchOutcome::PasswordRequired { target })
                    | Ok(ExternalLaunchOutcome::Ready { target }) => {
                        panel.update(cx, |panel, cx| panel.request_external_target(target, cx));
                        root.status = None;
                    }
                    Err(error) => {
                        root.status = Some(error.public_message().to_owned().into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    /// The startup parameter first synchronizes the current palette, and then serially reconfigures
    /// existing sessions. This prevents the automatic startup of the CLI from encountering old
    /// background colors during the initial query. Only the visible search results are refreshed to
    /// avoid leaving behind old revision coordinates due to changes in topics.
    ///
    /// @author kongweiguang
    pub(super) fn queue_terminal_palette_update(&mut self, cx: &mut Context<Self>) {
        let palette = self.current_terminal_palette();
        if let Some(panel) = self.agents_panel.clone() {
            panel.update(cx, |panel, cx| panel.set_terminal_palette(palette, cx));
        }
        self.palette_update_generation = self.palette_update_generation.wrapping_add(1).max(1);
        self.pending_palette_update = Some((
            self.current_terminal_palette(),
            self.terminal_scrollback,
            self.palette_update_generation,
        ));
        if self.palette_update_running {
            return;
        }
        self.palette_update_running = true;

        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let (palette, scrollback, generation) = match this.update(cx, |root, _| {
                    let Some(configuration) = root.pending_palette_update.take() else {
                        root.palette_update_running = false;
                        return None;
                    };
                    Some(configuration)
                }) {
                    Ok(Some(palette)) => palette,
                    Ok(None) | Err(_) => return,
                };

                let sessions_for_task = sessions.clone();
                let result = executor
                    .run(move |cancellation| async move {
                        let sessions = sessions_for_task.list(SessionFilter::default()).await?;
                        let mut updated_sessions = Vec::new();
                        let mut failures = Vec::new();
                        for session in sessions {
                            if cancellation.is_cancelled() {
                                return Err(AppError::cancelled("终端配色更新已取消"));
                            }
                            let session_id = session.session_id;
                            if let Err(error) = sessions_for_task
                                .set_palette(session_id.clone(), palette)
                                .await
                            {
                                failures.push(error.public_message().to_owned());
                                continue;
                            }
                            // The palette has been updated for the drawing revision. If subsequent historical data updates fail, it’s necessary to refresh the search coordinates as well.
                            updated_sessions.push(session_id.clone());
                            if let Err(error) = sessions_for_task
                                .set_scrollback_limit(session_id, scrollback)
                                .await
                            {
                                failures.push(error.public_message().to_owned());
                            }
                        }
                        Ok((updated_sessions, failures))
                    })
                    .await;

                let (updated_sessions, status) = match result {
                    Ok((updated_sessions, failures)) if failures.is_empty() => {
                        (updated_sessions, None)
                    }
                    Ok((updated_sessions, failures)) => (
                        updated_sessions,
                        Some(format!("部分终端未能应用新配色：{}", failures[0])),
                    ),
                    Err(error) => (Vec::new(), Some(error.public_message().to_owned())),
                };
                let _ = this.update(cx, |root, cx| {
                    if root.palette_update_generation != generation {
                        return;
                    }
                    for session_id in updated_sessions {
                        root.refresh_open_terminal_search_for_view_revision(&session_id, cx);
                    }
                    if let Some(status) = status {
                        root.status = Some(status.into());
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// The same settings are applied to the snapshot driver canvas and the OSC color palette; if the settings have not been loaded yet, the existing preset colors will remain as a fallback.
    ///
    /// @author kongweiguang
    pub(super) fn current_terminal_palette(&self) -> TerminalPalette {
        if let Some(settings) = self.settings_snapshot.as_ref() {
            terminal_palette_for_settings(
                self.window_appearance,
                self.theme_mode,
                &settings.terminal,
            )
        } else {
            terminal_palette_for_mode(
                self.window_appearance,
                self.theme_mode,
                self.terminal_color_scheme,
            )
        }
    }

    /// The same snapshot drives the workbench and command suggestions in preview mode; the applied
    /// color scheme only refreshes the appearance, while retaining the input, session, and
    /// suggestion context. Changes to the layout only synchronize the geometry and persistent
    /// baseline, without reconfiguring the terminal or refreshing the right rail; unconfirmed
    /// gestures continue to be managed by the original layout owner.
    ///
    /// @author kongweiguang
    pub(super) fn apply_settings_snapshot(
        &mut self,
        settings: SettingsSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if preferences::workbench_layout_only_update(self.settings_snapshot.as_ref(), &settings) {
            let layout = settings.workbench_layout.clone();
            let restore_layout = workbench::should_restore_workbench_layout_for_window(
                self.window_role,
                self.settings_snapshot
                    .as_ref()
                    .map(|settings| &settings.workbench_layout),
                &layout,
                self.workbench_layout_intent.is_some(),
                self.secondary_workbench_layout_customized,
            );
            self.settings_snapshot = Some(settings);
            if restore_layout {
                self.restore_workbench_layout(&layout, cx);
            }
            self.reconcile_snippets_host(window, cx);
            cx.notify();
            return;
        }
        if preferences::appearance_only_update(self.settings_snapshot.as_ref(), &settings) {
            preferences::apply_snapshot(self, settings, window, cx);
            self.refresh_tool_rail_panel_theme(cx);
            return;
        }
        if preferences::auto_check_updates_only_update(self.settings_snapshot.as_ref(), &settings) {
            preferences::sync_update_auto_check(self, &settings, cx);
            self.settings_snapshot = Some(settings);
            cx.notify();
            return;
        }
        if preferences::terminal_interaction_only_update(self.settings_snapshot.as_ref(), &settings)
        {
            let show_tab_numbers = settings.terminal.show_tab_numbers;
            let confirm_terminal_close = settings.terminal.confirm_close_tab;
            self.settings_snapshot = Some(settings);
            self.workspace_tabs_view.update(cx, |tabs, cx| {
                tabs.set_show_tab_numbers(show_tab_numbers, cx);
                tabs.set_confirm_terminal_close(confirm_terminal_close, cx);
            });
            cx.notify();
            return;
        }
        let layout = settings.workbench_layout.clone();
        let restore_layout = workbench::should_restore_workbench_layout_for_window(
            self.window_role,
            self.settings_snapshot
                .as_ref()
                .map(|settings| &settings.workbench_layout),
            &layout,
            self.workbench_layout_intent.is_some(),
            self.secondary_workbench_layout_customized,
        );
        let show_tab_numbers = settings.terminal.show_tab_numbers;
        let confirm_terminal_close = settings.terminal.confirm_close_tab;
        let suggestion_settings = settings.terminal.inline_suggestion.clone();
        let runtime_keybindings = crate::keybindings::merge_runtime_default_keybindings(
            &settings.keybindings,
            crate::keybindings::KeybindingPlatform::current(),
        );
        self.keybinding_runtime.update(&runtime_keybindings);
        self.install_plugin_command_bindings();
        if let Some(commands) = self.services.commands.as_ref() {
            commands.update_suggestion_settings(&suggestion_settings);
        }
        self.terminal_command_suggestions
            .set_settings(Some(suggestion_settings));
        preferences::apply_snapshot(self, settings, window, cx);
        self.refresh_active_suggestion_context(cx);
        self.workspace_tabs_view.update(cx, |tabs, cx| {
            tabs.set_show_tab_numbers(show_tab_numbers, cx);
            tabs.set_confirm_terminal_close(confirm_terminal_close, cx);
        });
        if restore_layout {
            self.restore_workbench_layout(&layout, cx);
        }
        self.remap_tool_rail_settings(window, cx);
        self.refresh_tool_rail_panel_theme(cx);
        self.refresh_context_panel_projection(cx);
        // The engine has the capability of OSC 133 projection; sub-views still require the current session to provide actual command blocks before displaying tracks.
        let command_block_rail_visible = preferences::interaction_policy(self)
            .is_some_and(|policy| policy.command_block_rail_visible(true));
        let tools = self
            .workspace_tools
            .values()
            .cloned()
            .chain(self.agent_terminal_tools.clone())
            .collect::<Vec<_>>();
        for tools in tools {
            tools.update(cx, |tools, cx| {
                tools.set_command_block_rail_visible(command_block_rail_visible, cx);
            });
        }
        self.sync_all_terminal_pane_views(cx);
    }

    /// Refresh the tool’s projection based on the loaded keyword rules. If the rule compilation fails, the previous valid matcher will be retained.
    pub(super) fn refresh_terminal_keyword_rules(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        preferences::refresh_keyword_rules(self, window, cx);
    }

    /// Create a new generation for the broadcast target verification, and cancel the inputs from the old generation that have not been sent yet.
    ///
    /// @author kongweiguang
    pub(super) fn begin_broadcast_start(&mut self) -> u64 {
        let (generation, dropped) = self.session_commands.begin_broadcast_start();
        self.broadcast_generation = generation;
        self.pending_broadcast_generation = Some(generation);
        self.broadcast_session_ids = None;
        if dropped.broadcast_events > 0 {
            self.status = Some(crate::locale::text(
                format!("已取消 {} 条旧广播输入。", dropped.broadcast_events),
                format!(
                    "Cancelled {} queued inputs from the previous broadcast.",
                    dropped.broadcast_events
                ),
            ));
        }
        generation
    }

    /// Only the most current broadcast verification receipts are accepted. This ensures that any delayed results from stops or new starts will not overwrite the latest valid records.
    pub(super) fn broadcast_start_is_current(&self, generation: u64) -> bool {
        self.broadcast_generation == generation
            && self.pending_broadcast_generation == Some(generation)
            && self.session_commands.broadcast_start_is_current(generation)
    }

    /// After verification, the UI owner/generation of the target is determined. This immutable binding between the queue and the input CAS is shared among all participants.
    pub(super) fn activate_broadcast(
        &mut self,
        generation: u64,
        targets: Vec<UiSessionBinding>,
    ) -> bool {
        if !self.broadcast_start_is_current(generation) || targets.is_empty() {
            return false;
        }
        if !self
            .session_commands
            .activate_broadcast(generation, targets.clone())
        {
            return false;
        }
        self.pending_broadcast_generation = None;
        self.broadcast_session_ids = Some(targets);
        true
    }

    /// Stop the routing process and cancel any pending broadcasts. This entry is shared only by the
    /// Root sub-module; no statistical data related to the queue is exposed to the crate. The
    /// ongoing write operations can be completed without causing confusion, ensuring that the
    /// “stop” operation isn’t mistakenly interpreted as an undo of the transport-related writes.
    ///
    /// @author kongweiguang
    pub(super) fn stop_broadcast(&mut self) -> session_queue::QueueDropSummary {
        self.broadcast_generation = self.broadcast_generation.wrapping_add(1).max(1);
        self.pending_broadcast_generation = None;
        self.broadcast_session_ids = None;
        let dropped = self.session_commands.stop_broadcast();
        self.on_root_broadcast_stopped();
        dropped
    }

    /// Return the snapshot currently held by the session during operation. It is not inferred from the focus or old tag images.
    pub(super) fn snapshot_for_session(&self, session_id: &SessionId) -> Option<&RenderSnapshot> {
        self.workspace_runtime
            .pane_for_session(session_id)
            .and_then(|pane_id| self.workspace_runtime.pane(pane_id))
            .and_then(|pane| pane.snapshot.as_ref())
            .or_else(|| {
                (self.agent_terminal_session_id.as_ref() == Some(session_id))
                    .then_some(self.agent_terminal_snapshot.as_ref())
                    .flatten()
            })
    }
}
