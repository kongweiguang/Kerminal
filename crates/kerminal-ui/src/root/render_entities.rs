//! 工作区渲染实体保活、窗格投影、链接发现缓存与工具配置同步模块。
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// 仅向已挂载的独立终端窗格推送光标闪烁相位；全部活跃窗格均已托管时免除 Root 整树重绘。
    ///
    /// @author kongweiguang
    pub(super) fn notify_terminal_pane_views_blink(
        &self,
        blink_visible: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.terminal_pane_views.is_empty() {
            return false;
        }
        let mut all_covered = true;
        if let Some(agent_session_id) = self.agent_terminal_session_id.as_ref()
            && !self.terminal_pane_views.contains_key(agent_session_id)
        {
            all_covered = false;
        }
        for (_, pane) in self.workspace_runtime.panes() {
            if let Some(session_id) = pane.session_id.as_ref()
                && !self.terminal_pane_views.contains_key(session_id)
            {
                all_covered = false;
            }
        }
        for pane_view in self.terminal_pane_views.values() {
            pane_view.update(cx, |pane, cx| {
                pane.set_cursor_blink_visible(blink_visible, cx);
            });
        }
        all_covered
    }

    /// 仅向目标会话对应的独立终端窗格推送视觉响铃开关，未挂载时回退至 Root 通知。
    ///
    /// @author kongweiguang
    pub(super) fn notify_terminal_pane_view_visual_bell(
        &self,
        session_id: &SessionId,
        active: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(pane_view) = self.terminal_pane_views.get(session_id) else {
            return false;
        };
        pane_view.update(cx, |pane, cx| {
            pane.set_visual_bell_active(active, cx);
        });
        true
    }

    /// 每次 Root 渲染时先协调候选布局的群发栏，再补齐 renderer；Entity 按 TabId 保活以保留 resize 状态。
    ///
    /// @author kongweiguang
    pub(super) fn ensure_workspace_render_entities(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reconcile_split_target_picker(window, cx);
        self.reconcile_workspace_broadcast(window, cx);
        let live_panes = self
            .workspace_runtime
            .panes()
            .map(|(pane_id, _)| pane_id.clone())
            .collect::<HashSet<_>>();
        self.zmodem_ui.retain_panes(&live_panes);
        self.terminal_link_discovery_caches
            .retain(|pane_id, _| live_panes.contains(pane_id));
        let mut live_sessions = self
            .workspace_runtime
            .panes()
            .filter_map(|(_, pane)| pane.session_id.clone())
            .collect::<HashSet<_>>();
        if let Some(agent_session_id) = self.agent_terminal_session_id.as_ref() {
            live_sessions.insert(agent_session_id.clone());
        }
        self.terminal_pane_views
            .retain(|session_id, _| live_sessions.contains(session_id));
        // 仅在会话首次进入 ready 且尚无工具或独立窗格实体时执行一次性装配；
        // 稳态重绘不再触发 configure_terminal_tools / tools.update / input.update。
        let pending_workspace_sessions = self
            .workspace_runtime
            .panes()
            .filter_map(|(_, pane)| {
                let session_id = pane.session_id.as_ref()?;
                let snapshot = pane.snapshot.as_ref()?;
                if snapshot.session_id != *session_id {
                    return None;
                }
                let missing_tools = !self.workspace_tools.contains_key(session_id);
                let missing_pane_view = !self.terminal_pane_views.contains_key(session_id);
                (missing_tools || missing_pane_view).then(|| session_id.clone())
            })
            .collect::<Vec<_>>();
        for session_id in pending_workspace_sessions {
            let _ = self.ensure_workspace_tools_entity(&session_id, window, cx);
            self.sync_workspace_pane_view_by_session(&session_id, cx);
        }
        if let Some(session_id) = self.agent_terminal_session_id.clone()
            && self.agent_terminal_snapshot.is_some()
            && !self.terminal_pane_views.contains_key(&session_id)
        {
            self.sync_agent_pane_view(cx);
        }
        let Some(controller) = self.workspace_controller.as_ref() else {
            self.workspace_renders.clear();
            self.workspace_render_subscriptions.clear();
            return;
        };
        let snapshot = controller.snapshot().clone();
        let pending_split = self.pending_workspace_split_preview(cx);
        let mut live_tabs = std::collections::HashSet::new();
        let mut render_specs = Vec::new();
        for tab in &snapshot.terminal_tabs {
            let WorkspaceSessionTab::Terminal {
                id: tab_id, layout, ..
            } = tab
            else {
                continue;
            };
            let Some((view_layout, focused_pane, preview)) =
                Self::workspace_render_layout_projection(
                    &snapshot,
                    tab_id,
                    layout,
                    pending_split.as_ref(),
                )
            else {
                continue;
            };
            if !view_layout.contains_pane(&focused_pane) {
                continue;
            }
            let candidate_interaction_locked = preview
                .as_ref()
                .is_some_and(|preview| self.workspace_split_candidate_interaction_locked(preview));
            live_tabs.insert(tab_id.clone());
            render_specs.push((
                tab_id.clone(),
                view_layout.clone(),
                focused_pane,
                self.workspace_pane_projections(&view_layout, cx),
                preview,
                candidate_interaction_locked,
            ));
        }

        for (tab_id, layout, focused_pane, projections, preview, candidate_interaction_locked) in
            render_specs
        {
            let source_bounds = preview.as_ref().and_then(|preview| {
                self.workspace_renders.get(&tab_id).and_then(|render| {
                    render
                        .read(cx)
                        .measured_pane_bounds(&preview.source_pane_id, cx)
                })
            });
            let candidate = workspace_render::SplitCandidateRenderContext {
                preview,
                source_bounds,
                interaction_locked: candidate_interaction_locked,
            };
            let projection = workspace_render::WorkspaceRenderProjection {
                layout,
                focused_pane,
                panes: projections,
                candidate,
                host_picker: self.split_target_picker_projection(&tab_id, cx),
            };
            if let Some(render) = self.workspace_renders.get(&tab_id) {
                render.update(cx, |render, cx| {
                    render.set_projection(projection, cx);
                });
                continue;
            }

            let root = cx.weak_entity();
            let render_tab_id = tab_id.clone();
            let callback_tab_id = tab_id.clone();
            let render = cx.new(|cx| {
                workspace_render::WorkspaceRender::new(
                    render_tab_id,
                    projection,
                    move |projection, probe_context, window, pane_cx| match root.update(
                        pane_cx,
                        |root, cx| {
                            root.render_workspace_pane(
                                callback_tab_id.clone(),
                                projection.clone(),
                                probe_context,
                                window,
                                cx,
                            )
                        },
                    ) {
                        Ok(content) => content,
                        Err(_) => div().size_full().into_any_element(),
                    },
                    cx,
                )
            });
            let subscription =
                cx.subscribe_in(&render, window, |root, _render, event, window, cx| {
                    root.handle_workspace_render_event(event.clone(), window, cx);
                });
            self.workspace_renders.insert(tab_id.clone(), render);
            self.workspace_render_subscriptions
                .insert(tab_id, subscription);
        }

        self.workspace_renders
            .retain(|tab_id, _| live_tabs.contains(tab_id));
        self.workspace_render_subscriptions
            .retain(|tab_id, _| live_tabs.contains(tab_id));
    }

    /// 仅在当前可见终端 tab 的 Ready pane 接受版本一致的 Root 快照，避免隐藏或迟到数据替换链接索引。
    ///
    /// @author kongweiguang
    pub(super) fn update_terminal_link_discovery_cache(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        binding: &UiSessionBinding,
        snapshot: &RenderSnapshot,
        cx: &mut Context<Self>,
    ) {
        let is_visible_terminal_tab = self.center_panel == CenterPanel::Terminal
            && self
                .workspace_controller
                .as_ref()
                .and_then(|controller| controller.snapshot().active_tab_id.as_ref())
                == Some(tab_id);
        if !is_visible_terminal_tab
            || binding.session_id != snapshot.session_id
            || binding.owner
                != (SessionOwner::Ui {
                    tab_id: tab_id.clone(),
                    pane_id: pane_id.clone(),
                })
        {
            return;
        }

        let Some(runtime_pane) = self.workspace_runtime.pane(pane_id) else {
            return;
        };
        let Some(runtime_snapshot) = runtime_pane.snapshot.as_ref() else {
            return;
        };
        if runtime_pane.tab_id != *tab_id
            || runtime_pane.phase != RuntimePanePhase::Ready
            || runtime_pane.session_id.as_ref() != Some(&binding.session_id)
            || runtime_snapshot.session_id != snapshot.session_id
            || runtime_snapshot.revision != snapshot.revision
            || runtime_snapshot.scrollback_offset != snapshot.scrollback_offset
            || runtime_snapshot.size != snapshot.size
            || self
                .pane_input_handlers
                .get(&binding.session_id)
                .is_none_or(|registration| registration.binding != *binding)
        {
            return;
        }

        let previous = self
            .terminal_link_discovery_caches
            .get(pane_id)
            .and_then(TerminalLinkDiscoveryCache::snapshot)
            .cloned();
        let Some(updated) = self
            .terminal_link_discovery_caches
            .entry(pane_id.clone())
            .or_default()
            .update(binding, snapshot)
        else {
            return;
        };
        if previous
            .as_ref()
            .is_none_or(|previous| !Arc::ptr_eq(previous, &updated))
        {
            self.refresh_context_panel_projection(cx);
        }
    }

    /// 统一构造与 layout PaneId 一一对应的只读投影；群发页头只接受同 Tab 的有效输入绑定，候选仅占布局槽。
    /// Pending 不冒充错误，Close owner 单独投影以屏蔽错误恢复入口；目录未完成换代时保留分屏按钮槽位并禁用。
    ///
    /// @author kongweiguang
    pub(super) fn workspace_pane_projections(
        &self,
        layout: &TerminalLayoutNode,
        cx: &Context<RootView>,
    ) -> Vec<workspace_render::WorkspacePaneProjection> {
        let view_pane_count = layout.pane_ids().len();
        let focused_pane_id = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.snapshot().focused_pane_id.as_ref());
        let pending_operation = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_resource_operation());
        // 失败 ClosePane 的占位按钮需要知道可重试；仍在途的关闭不进入该状态。
        let failed_operation = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.retry_pending_resource_operation());
        layout
            .pane_ids()
            .into_iter()
            .map(|pane_id| {
                let runtime = self.workspace_runtime.pane(&pane_id);
                let status = workspace_render::workspace_pane_projection_status(
                    runtime.map(|runtime| runtime.phase),
                    runtime.and_then(|runtime| runtime.status.clone()),
                );
                let split_candidate_cancelable = self
                    .workspace_resource_operations
                    .get(&pane_id)
                    .is_some_and(|entry| {
                        matches!(
                            pending_operation,
                            Some(crate::features::workspace_controller::WorkspaceResourceOperation::CreatePane {
                                operation_id,
                                pane,
                                ..
                            }) if pane.id == pane_id
                                && entry.operation_id() == operation_id
                                && !entry.cancel_requested()
                                && !entry.split_measurement_started()
                        )
                    });
                workspace_render::WorkspacePaneProjection {
                    pane_id: pane_id.clone(),
                    title: self.workspace_pane_title(&pane_id, cx),
                    session_id: runtime.and_then(|runtime| runtime.session_id.clone()),
                    target: runtime.and_then(|runtime| runtime.target.clone()),
                    snapshot: runtime.and_then(|runtime| runtime.snapshot.clone()),
                    status,
                    is_closing: workspace_render::workspace_pane_is_closing(
                        runtime.map(|runtime| runtime.phase),
                    ),
                    split_candidate_cancelable,
                    close_operation_pending: workspace_render::close_operation_targets_pane(
                        pending_operation,
                        &pane_id,
                    ),
                    close_operation_failure: workspace_render::close_operation_failure_scope(
                        failed_operation.as_ref(),
                        &pane_id,
                    ),
                    split_enabled: self.workspace_pane_can_split(&pane_id),
                    session_action: self.session_action_projection(&pane_id),
                    session_disconnected: self.pane_session_disconnected(&pane_id),
                    broadcast: runtime
                        .map(|runtime| {
                            self.workspace_broadcast_header_projection(
                                &runtime.tab_id,
                                &pane_id,
                                view_pane_count,
                                focused_pane_id,
                                self.workspace_broadcast_input_binding(&runtime.tab_id, &pane_id)
                                    .is_some(),
                            )
                        })
                        .unwrap_or_default(),
                    recording: self.pane_recording_projection(&pane_id, cx),
                }
            })
            .collect()
    }

    /// 分屏继承只使用本代已确认的目录；重连尚未结束时即使首帧提前到达也不能复制中间态。
    ///
    /// @author kongweiguang
    pub(super) fn workspace_pane_can_split(&self, pane_id: &PaneId) -> bool {
        self.workspace_runtime.pane_directory_is_current(pane_id)
            && self
                .session_action_projection(pane_id)
                .is_none_or(|action| !action.busy)
    }

    /// 以用户自定义 pane 名优先，并把本地化自动 Tab 名视为默认值，让本地 pane 仍显示真实 shell。
    ///
    /// @author kongweiguang
    pub(super) fn workspace_pane_title(
        &self,
        pane_id: &PaneId,
        cx: &Context<RootView>,
    ) -> SharedString {
        let runtime = self.workspace_runtime.pane(pane_id);
        let target = runtime.and_then(|runtime| runtime.target.as_ref());
        if let Some(title) = runtime
            .map(|runtime| runtime.persisted.title.trim())
            .filter(|title| !title.is_empty() && !is_generated_terminal_pane_title(title, target))
        {
            return SharedString::from(title.to_owned());
        }

        match target {
            Some(SessionTarget::Ssh(target)) => self
                .host_navigation
                .as_ref()
                .and_then(|navigation| navigation.read(cx).display_name_for(&target.host_id))
                .unwrap_or_else(|| crate::locale::text("SSH 终端", "SSH terminal")),
            Some(SessionTarget::Local(target)) => {
                let shell = std::path::Path::new(&target.program)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| !name.is_empty());
                shell.map_or_else(
                    || crate::locale::text("本地终端", "Local terminal"),
                    |name| SharedString::from(name.to_owned()),
                )
            }
            Some(SessionTarget::Telnet(_)) => crate::locale::text("Telnet 终端", "Telnet terminal"),
            Some(SessionTarget::Serial(_)) => crate::locale::text("串口终端", "Serial terminal"),
            Some(SessionTarget::Container(target)) => target
                .host_id
                .as_ref()
                .and_then(|host_id| {
                    self.host_navigation
                        .as_ref()
                        .and_then(|navigation| navigation.read(cx).display_name_for(host_id))
                })
                .unwrap_or_else(|| crate::locale::text("容器终端", "Container terminal")),
            None => crate::locale::text("本地终端", "Local terminal"),
        }
    }

    /// 为新建或复用的工具实体应用 session 与当前偏好；规则校验提示由工具叶子去重显示。
    ///
    /// @author kongweiguang
    pub(super) fn configure_terminal_tools(
        &self,
        tools: &Entity<crate::features::terminal_tools::TerminalToolsView>,
        session_id: Option<SessionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let log_available = self.services.session_logs.is_some();
        let command_block_rail_visible = preferences::interaction_policy(self)
            .is_some_and(|policy| policy.command_block_rail_visible(true));
        let keyword_rules = self
            .settings_snapshot
            .as_ref()
            .map(|snapshot| snapshot.terminal.keyword_highlights.clone());
        let theme_mode = self.theme_mode;
        let appearance = window.appearance();
        tools.update(cx, |tools, cx| {
            tools.set_session(session_id, window, cx);
            tools.set_log_available(log_available, cx);
            tools.set_command_block_rail_visible(command_block_rail_visible, cx);
            if let Some(rules) = keyword_rules {
                // The leaf keeps the last valid matcher and owns its deduplicated safe notice.
                let _ = tools.update_keyword_rules(rules, theme_mode, appearance, cx);
            }
        });
    }

    /// 按会话惰性创建工作区工具实体，仅在新建时执行一次配置与命令块刷新，
    /// 避免在稳态 `render()` 中反复写入 `TerminalToolsView`。
    ///
    /// @author kongweiguang
    pub(super) fn ensure_workspace_tools_entity(
        &mut self,
        session_id: &SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<crate::features::terminal_tools::TerminalToolsView> {
        if let Some(tools) = self.workspace_tools.get(session_id) {
            return tools.clone();
        }
        let tools = cx.new(|cx| {
            crate::features::terminal_tools::TerminalToolsView::new(
                Some(session_id.clone()),
                window,
                cx,
            )
        });
        let subscription = cx.subscribe_in(&tools, window, |root, tools, event, window, cx| {
            if !command_blocks::handle_event_from(root, tools.clone(), event, window, cx) {
                root.handle_terminal_tools_event_from(tools.clone(), event, window, cx);
            }
        });
        self.workspace_tool_subscriptions
            .insert(session_id.clone(), subscription);
        self.workspace_tools
            .insert(session_id.clone(), tools.clone());
        self.configure_terminal_tools(&tools, Some(session_id.clone()), window, cx);
        command_blocks::refresh_from_event(self, tools.clone(), session_id.clone(), cx);
        tools
    }

    /// 在非渲染快照到达路径统一推进链接发现缓存、IME 投影与独立 `TerminalPaneView`。
    ///
    /// @author kongweiguang
    pub(super) fn sync_workspace_pane_snapshot_effects(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        session_id: &SessionId,
        cx: &mut Context<Self>,
    ) {
        let Some(snapshot) = self
            .workspace_runtime
            .pane(pane_id)
            .filter(|pane| pane.session_id.as_ref() == Some(session_id))
            .and_then(|pane| pane.snapshot.clone())
        else {
            return;
        };
        if snapshot.session_id != *session_id {
            return;
        }
        let owner = SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        };
        if let Some(input) = self
            .pane_input_handlers
            .get(session_id)
            .filter(|registration| registration.binding.owner == owner)
            .map(|registration| registration.entity.clone())
        {
            let binding = input.read(cx).binding().clone();
            self.update_terminal_link_discovery_cache(tab_id, pane_id, &binding, &snapshot, cx);
            let metrics = self.terminal_metrics.clone();
            let _ = input.update(cx, |handler, _| {
                handler.update_projection(
                    &binding,
                    &snapshot.session_id,
                    Some(snapshot.cursor),
                    snapshot.scrollback_offset,
                    snapshot.size.columns(),
                    metrics,
                )
            });
        }
        self.sync_workspace_pane_view_by_session(session_id, cx);
    }

    /// 在 Agent 快照到达的非渲染路径更新 IME 投影并推送独立 `TerminalPaneView`。
    ///
    /// @author kongweiguang
    pub(super) fn sync_agent_pane_snapshot_effects(
        &mut self,
        session_id: &SessionId,
        cx: &mut Context<Self>,
    ) {
        let Some(agent_session_id) = self.selected_agent_session_id.clone() else {
            return;
        };
        let Some(snapshot) = self.agent_terminal_snapshot.clone() else {
            return;
        };
        if self.agent_terminal_session_id.as_ref() != Some(session_id)
            || snapshot.session_id != *session_id
        {
            return;
        }
        let owner = SessionOwner::Agent { agent_session_id };
        if let Some(input) = self
            .pane_input_handlers
            .get(session_id)
            .filter(|registration| registration.binding.owner == owner)
            .map(|registration| registration.entity.clone())
        {
            let binding = input.read(cx).binding().clone();
            let metrics = self.terminal_metrics.clone();
            let _ = input.update(cx, |handler, _| {
                handler.update_projection(
                    &binding,
                    &snapshot.session_id,
                    Some(snapshot.cursor),
                    snapshot.scrollback_offset,
                    snapshot.size.columns(),
                    metrics,
                )
            });
        }
        self.sync_agent_pane_view(cx);
    }

    /// 按工作区会话当前状态同步对应 `TerminalPaneView`，工具或快照尚未就绪时安全跳过。
    ///
    /// @author kongweiguang
    pub(super) fn sync_workspace_pane_view_by_session(
        &mut self,
        session_id: &SessionId,
        cx: &mut Context<Self>,
    ) {
        let Some(tools) = self.workspace_tools.get(session_id).cloned() else {
            return;
        };
        let Some(pane_id) = self.workspace_runtime.pane_for_session(session_id).cloned() else {
            return;
        };
        let Some(runtime_pane) = self.workspace_runtime.pane(&pane_id) else {
            return;
        };
        let Some(snapshot) = runtime_pane.snapshot.clone() else {
            return;
        };
        if snapshot.session_id != *session_id {
            return;
        }
        let tab_id = runtime_pane.tab_id.clone();
        let target = runtime_pane.target.clone();
        let action_busy = self
            .session_action_projection(&pane_id)
            .is_some_and(|action| action.busy);
        self.sync_terminal_pane_view(
            &pane_id,
            session_id,
            SessionOwner::Ui {
                tab_id,
                pane_id: pane_id.clone(),
            },
            &snapshot,
            &tools,
            target.as_ref(),
            action_busy,
            cx,
        );
    }

    /// 同步 Agent 右栏内嵌终端的独立 `TerminalPaneView`；无选中会话或快照时安全跳过。
    ///
    /// @author kongweiguang
    pub(super) fn sync_agent_pane_view(&mut self, cx: &mut Context<Self>) {
        let (((session_id, snapshot), tools), agent_session_id) = match self
            .agent_terminal_session_id
            .clone()
            .zip(self.agent_terminal_snapshot.clone())
            .zip(self.agent_terminal_tools.clone())
            .zip(self.selected_agent_session_id.clone())
        {
            Some(parts) => parts,
            None => return,
        };
        if snapshot.session_id != session_id {
            return;
        }
        let pane_id = PaneId::new();
        self.sync_terminal_pane_view(
            &pane_id,
            &session_id,
            SessionOwner::Agent { agent_session_id },
            &snapshot,
            &tools,
            None,
            false,
            cx,
        );
    }

    /// 根据会话 ID 路由至工作区或 Agent 窗格同步，供输入实体观察器与绑定完成路径复用。
    ///
    /// @author kongweiguang
    pub(super) fn sync_terminal_pane_view_for_session(
        &mut self,
        session_id: &SessionId,
        cx: &mut Context<Self>,
    ) {
        if self.agent_terminal_session_id.as_ref() == Some(session_id) {
            self.sync_agent_pane_view(cx);
        } else {
            self.sync_workspace_pane_view_by_session(session_id, cx);
        }
    }

    /// 设置、缩放、关键词规则或临时复制/快速选择变化后统一刷新所有已挂载窗格实体。
    ///
    /// @author kongweiguang
    pub(super) fn sync_all_terminal_pane_views(&mut self, cx: &mut Context<Self>) {
        let session_ids = self
            .workspace_runtime
            .panes()
            .filter_map(|(_, pane)| pane.session_id.clone())
            .collect::<Vec<_>>();
        for session_id in session_ids {
            self.sync_workspace_pane_view_by_session(&session_id, cx);
        }
        self.sync_agent_pane_view(cx);
    }

    /// 将当前会话的快照与只读上下文同步至独立 `TerminalPaneView`；
    /// 仅在快照元数据或上下文实际变化时触发单次 `cx.notify()`，避免非快照更新无谓克隆整帧网格。
    ///
    /// @author kongweiguang
    #[allow(clippy::too_many_arguments)]
    fn sync_terminal_pane_view(
        &mut self,
        pane_id: &PaneId,
        session_id: &SessionId,
        owner: SessionOwner,
        snapshot: &RenderSnapshot,
        tools: &Entity<crate::features::terminal_tools::TerminalToolsView>,
        target: Option<&SessionTarget>,
        action_busy: bool,
        cx: &mut Context<Self>,
    ) {
        let overlays = tools.read(cx).render_overlays(snapshot);
        let input_handler = if action_busy {
            None
        } else {
            self.pane_input_handlers
                .get(session_id)
                .filter(|registration| registration.binding.owner == owner)
                .map(|registration| registration.entity.clone())
        };
        let (focus_handle, ime_preview) = if let Some(input) = input_handler.as_ref() {
            let input = input.read(cx);
            let preview = input
                .ime_preview()
                .map(|preview| (preview.text, preview.selection_bytes));
            (input.focus_handle(), preview)
        } else {
            (self.focus_handle.clone(), None)
        };
        let right_click_behavior = self
            .settings_snapshot
            .as_ref()
            .map(|settings| settings.terminal.right_click_behavior)
            .unwrap_or_default();
        #[cfg(target_os = "macos")]
        let mac_option_is_meta = preferences::interaction_policy(self)
            .map(|policy| policy.mac_option_is_meta())
            .unwrap_or_else(|| TerminalSettings::default().mac_option_is_meta);
        #[cfg(not(target_os = "macos"))]
        let mac_option_is_meta = false;
        let view_binding = self.terminal_view_bindings.get(session_id).cloned();
        let (quick_select_matches, quick_select_prefix) =
            self.quick_select_frame(view_binding.as_ref(), snapshot);
        let copy_mode_cursor = self.keyboard_copy_cursor(view_binding.as_ref());
        let on_external_files_dropped = if matches!(owner, SessionOwner::Ui { .. }) {
            match target {
                Some(SessionTarget::Local(_)) => self
                    .terminal_command_contexts
                    .get(session_id)
                    .filter(|cached| view_binding.as_ref() == Some(&cached.binding))
                    .map(|cached| ExternalFileDropHandler::Local(cached.context.shell_dialect)),
                Some(SessionTarget::Ssh(_)) => input_handler.as_ref().map(|input| {
                    ssh_file_drop::handler(cx.entity().downgrade(), input.clone(), tools.clone())
                }),
                _ => None,
            }
        } else {
            None
        };
        let update = crate::terminal_canvas::TerminalPaneContextUpdate {
            view_binding: view_binding.clone(),
            input_handler,
            tools: tools.clone(),
            focus_handle: focus_handle.clone(),
            right_click_behavior,
            ime_preview,
            mac_option_is_meta,
            metrics: self.terminal_metrics.clone(),
            overlays,
            quick_select_matches,
            quick_select_prefix,
            copy_mode_cursor,
            on_external_files_dropped,
        };
        let effective_snapshot =
            self.keyboard_copy_snapshot(view_binding.as_ref(), snapshot.clone());
        if let Some(pane_view) = self.terminal_pane_views.get(session_id).cloned() {
            let needs_snapshot = pane_view
                .read(cx)
                .snapshot()
                .is_none_or(|current| terminal_pane_snapshot_changed(current, &effective_snapshot));
            pane_view.update(cx, |pane, cx| {
                if needs_snapshot {
                    pane.set_snapshot_and_context(Some(Arc::new(effective_snapshot)), update, cx);
                } else {
                    pane.sync_context(update, cx);
                }
            });
            return;
        }
        let root = cx.weak_entity();
        let pane_id = pane_id.clone();
        let new_session_id = session_id.clone();
        let metrics = self.terminal_metrics.clone();
        let blink_visible = !self.cursor_blink_enabled || self.cursor_blink_phase_visible;
        let visual_bell_active = self.visual_bells.contains_key(session_id);
        let pane_view = cx.new(|cx| {
            let mut pane = crate::terminal_canvas::TerminalPaneView::new(
                pane_id,
                new_session_id,
                root,
                tools.clone(),
                focus_handle,
                metrics,
            );
            pane.set_cursor_blink_visible(blink_visible, cx);
            pane.set_visual_bell_active(visual_bell_active, cx);
            pane.set_snapshot_and_context(Some(Arc::new(effective_snapshot)), update, cx);
            pane
        });
        self.terminal_pane_views
            .insert(session_id.clone(), pane_view);
    }
}

/// 比较决定终端网格渲染结果的快照元数据，避免非快照上下文同步重复克隆整帧网格。
///
/// @author kongweiguang
fn terminal_pane_snapshot_changed(current: &RenderSnapshot, next: &RenderSnapshot) -> bool {
    current.session_id != next.session_id
        || current.revision != next.revision
        || current.scrollback_offset != next.scrollback_offset
        || current.size != next.size
        || current.grid_epoch != next.grid_epoch
        || current.cursor != next.cursor
        || current.selection != next.selection
        || current.palette != next.palette
}
