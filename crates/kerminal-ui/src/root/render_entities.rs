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
}
