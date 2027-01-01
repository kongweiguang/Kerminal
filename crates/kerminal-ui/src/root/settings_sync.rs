//! 应用执行器状态订阅、外部激活队列、设置快照同步、调色板与广播控制模块。
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// 订阅共享 executor 的关闭快照；它只撤下工作台，不启动或代替 host 的清理事务。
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

    /// executor intake 一旦关闭就单向屏蔽工作台；失败与成功仍由原 host lifecycle 回执决定。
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

    /// 从 controller 的活动终端布局与 Ready runtime pane 生成 Agent 首选目标候选；不从焦点外的 Tab 推断目标。
    /// 候选只用于新建或显式绑定，候选变化不重读历史；历史由会话归属 scope 筛选。
    /// 收尾及标签实体尚未换挂时不刷新旧面板，避免新标签目标清除旧标签的选择和历史筛选。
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

    /// 摘要描述整个 Tab 的首选上下文，与 Agent 会话绑定分离；分屏增减时即使候选未变也需刷新数量。
    /// 按 main 优先使用存活 pane 数，恢复尚未挂载 runtime 时回退到布局数量，不显示内部身份。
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

    /// 只投影活动 Terminal tab 中完整 Ready 的目标；相同 Pane/Tab 标题只去重显示，不改变绑定。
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

    /// 记录组合根确认的托盘 owner；没有真实 owner 时，窗口关闭必须经过退出门禁。
    pub fn set_tray_owner_installed(&mut self, installed: bool, _cx: &mut Context<Self>) {
        self.tray_owner_installed = installed;
    }

    /// 组合根只能回投已脱敏的运行态提示；正文不作为业务状态机输入。
    pub fn report_host_status(
        &mut self,
        safe_message: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.status = Some(safe_message.into());
        cx.notify();
    }

    /// MCP 自动恢复完成后刷新已挂载的设置，避免使用者须关闭重开才能看到结果。
    ///
    /// @author kongweiguang
    pub fn refresh_mcp_runtime(&mut self, cx: &mut Context<Self>) {
        if !self.host_shutdown_requested {
            self.preferences_panel
                .update(cx, |panel, cx| panel.refresh_mcp_runtime(cx));
        }
    }

    /// 把首次启动和单实例转发的 activation 送进同一应用用例，并合并尚未完成的完全相同请求。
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

    /// 启动参数先同步当前调色板，再串行重配已有会话，防止自动启动 CLI 首次查询到旧底色。
    /// 仅刷新可见搜索，避免主题变化遗留旧 revision 坐标。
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
                            // 调色板已推进绘制 revision；后续历史容量更新失败也必须刷新搜索坐标。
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

    /// 同一设置快照驱动画布与 OSC 色盘；尚未加载设置时保留既有预置色回退。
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

    /// 同一快照驱动工作台与命令建议预览；应用配色只刷新外观，保留输入、会话和建议上下文。
    /// 布局变化只同步几何与持久基线，不重配终端或刷新右栏；未确认手势继续由原布局 owner 管理。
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
        // 引擎具备 OSC 133 投影能力；子视图仍要求当前会话提供真实命令块才展示轨道。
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

    /// 按已加载的关键词规则刷新工具投影；规则编译失败时保留上一份有效匹配器。
    pub(super) fn refresh_terminal_keyword_rules(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        preferences::refresh_keyword_rules(self, window, cx);
    }

    /// 为广播目标校验创建新代次，并撤销旧代次尚未发送的输入。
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

    /// 只接受仍然最新的广播验证回执，避免 Stop 或新一轮 Start 被迟到结果覆盖。
    pub(super) fn broadcast_start_is_current(&self, generation: u64) -> bool {
        self.broadcast_generation == generation
            && self.pending_broadcast_generation == Some(generation)
            && self.session_commands.broadcast_start_is_current(generation)
    }

    /// 验证通过后固定目标的 UI owner/generation；队列与输入 CAS 共用这一份不可变绑定。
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

    /// 停止路由并撤销待发广播；仅 Root 子模块共享此入口，不向 crate 暴露队列内部统计类型。
    /// 正在进行的一次写入允许完成，避免把停止操作误报为已撤销 transport 写入。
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

    /// 返回该 session 当前运行时持有的快照，不从焦点或旧标签镜像推断。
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
