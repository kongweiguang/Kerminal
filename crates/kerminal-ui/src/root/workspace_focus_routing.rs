//! 工作区窗格聚焦、标签页切换激活与渲染事件路由模块。
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// 点击 pane 后先同步 controller 的焦点身份，再把按键和 DECFocusReporting 发给该 SessionId。
    /// 返回本次是否执行过首绘前同步入口，供激活入口区分“焦点路径已同步”与“仅缓存恰好是当前标签”；
    /// 同步函数若因标签内容尚未就绪而主动 no-op，再次调用也不会把旧内容投影成新目标。
    ///
    /// @author kongweiguang
    pub(super) fn focus_workspace_pane(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let result = self.workspace_controller.as_mut().map(|controller| {
            controller.apply_pane_event(&tab_id, WorkspacePaneEvent::Activate(pane_id.clone()))
        });
        self.clear_pending_pane_focus();
        let focus_changed = matches!(&result, Some(Ok(WorkspaceControllerEffect::Changed { .. })));
        match result {
            Some(Ok(WorkspaceControllerEffect::Changed { .. })) => {
                self.focused_agent_terminal = false;
                self.cancel_visible_transfer_preparation(cx);
                self.center_panel = CenterPanel::Terminal;
                self.refresh_workspace_views(cx);
                self.persist_workspace_snapshot(cx);
            }
            Some(Ok(WorkspaceControllerEffect::Unchanged)) => {
                self.focused_agent_terminal = false;
                self.cancel_visible_transfer_preparation(cx);
                self.center_panel = CenterPanel::Terminal;
            }
            Some(Ok(WorkspaceControllerEffect::ResourceOperation(operation))) => {
                self.handle_workspace_resource_operation(operation, cx);
            }
            Some(Err(error)) => {
                self.status = Some(error.public_message().to_owned().into());
                cx.notify();
                return false;
            }
            None => return false,
        }
        self.pending_key_commits.clear();
        self.request_workspace_pane_focus(tab_id.clone(), pane_id.clone(), window, cx);
        self.cancel_unfocused_pane_compositions(window, cx);
        self.refresh_commands_session(cx);
        self.refresh_active_suggestion_context(cx);
        // 同一 pane 的重复 Activate 不改变代理目标，重读只会让面板无谓进入 busy；
        // 焦点真正切换到另一个 pane/session 时目标可能变化，仍需刷新。
        if focus_changed {
            self.refresh_proxy_panel(cx);
        }
        if self.workspace_runtime.pane(&pane_id).is_some() {
            self.request_workspace_pane_snapshot(tab_id, pane_id, cx);
        }
        // Controller 已提交新焦点，但右栏投影仍在上一帧；在事件阶段提交完整目标，
        // 才能在同一个 App update 的首个绘制帧就拒绝旧 pane 视图并挂载新视图。
        self.sync_tool_projection_before_first_draw(window, cx);
        cx.notify();
        true
    }

    /// 激活工作区 tab 后同步可见面板、pane 焦点和顶栏 active 投影，避免后台 controller active 泄漏到共享工作台。
    ///
    /// @author kongweiguang
    pub(super) fn activate_workspace_tab(
        &mut self,
        tab_id: &TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.activate_workspace_tab_surface(tab_id, true, window, cx);
    }

    /// 资源回执可同步已删除页面的后继，但焦点仍由用户或模态持有；显式点击才立即聚焦。
    /// 独立传输面板已受理后按目标 Tab 抑制窄窗工具遮罩，目录读取失败仍留在面板内重试。
    ///
    /// @author kongweiguang
    pub(super) fn activate_workspace_tab_surface(
        &mut self,
        tab_id: &TabId,
        request_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.workspace_controller.as_ref().and_then(|controller| {
            controller
                .snapshot()
                .terminal_tabs
                .iter()
                .find(|tab| tab.id() == tab_id)
                .cloned()
        });
        let Some(tab) = tab else {
            return;
        };
        self.sync_tool_rail_active_tab();
        let retains_visible_files = matches!(
            (&tab, &self.files_workspace_selection),
            (WorkspaceSessionTab::SftpTransfer { id, .. }, workspace_files::FilesWorkspaceSelection::TransferTab(current)) if id == current
        );
        if !retains_visible_files {
            self.cancel_visible_transfer_preparation(cx);
        }
        self.cancel_file_sftp_selections(cx);
        self.cancel_plugin_host_open();
        self.surface_navigation_generation = self.surface_navigation_generation.wrapping_add(1);
        self.clear_pending_pane_focus();
        self.clear_keybinding_chord();
        self.focused_agent_terminal = false;
        let mut tool_projection_synced = false;
        match tab {
            WorkspaceSessionTab::Terminal { layout, .. } => {
                self.center_panel = CenterPanel::Terminal;
                if request_focus && let Some(pane_id) = layout.pane_ids().into_iter().next() {
                    tool_projection_synced =
                        self.focus_workspace_pane(tab_id.clone(), pane_id, window, cx);
                } else {
                    let session_id = self.workspace_controller.as_ref().and_then(|controller| {
                        controller
                            .snapshot()
                            .focused_pane_id
                            .as_ref()
                            .filter(|id| layout.contains_pane(id))
                            .and_then(|id| self.workspace_runtime.session_for_pane(id))
                            .cloned()
                    });
                    self.set_reported_focus_session(session_id, cx);
                }
            }
            WorkspaceSessionTab::SftpTransfer { .. } => {
                self.center_panel = CenterPanel::Files;
                self.files_workspace_selection =
                    workspace_files::FilesWorkspaceSelection::TransferTab(tab_id.clone());
                self.ensure_workspace_file_tab(tab_id, window, cx);
                self.set_reported_focus_session(None, cx);
                let transfer_is_current =
                    self.workspace_controller
                        .as_ref()
                        .is_some_and(|controller| {
                            controller.snapshot().active_tab_id.as_ref() == Some(tab_id)
                        })
                        && self.workspace_files.files_pane(tab_id).is_some()
                        && matches!(
                            self.workspace_files.restore_state(tab_id),
                            Some(workspace_files::WorkspaceFileRestoreState::Ready)
                        );
                if transfer_is_current && self.tool_rail_rendered_compact.0 {
                    if request_focus && !self.tool_panel_overlay_focus_is_blocked(window, cx) {
                        self.tool_rail_state
                            .hide_compact_drawer_for_tab(Some(tab_id));
                        self.close_compact_drawer_for_center_navigation(window, cx);
                    } else if !request_focus
                        && !self.compact_host_drawer_open
                        && !self.compact_tool_drawer_open
                    {
                        // 后台回执不恢复旧抽屉焦点，也不能在下一帧自动抢走当前焦点。
                        self.tool_rail_state
                            .hide_compact_drawer_for_tab(Some(tab_id));
                    }
                }
            }
            WorkspaceSessionTab::FileWorkspace { .. } => {
                self.center_panel = CenterPanel::Editor;
                self.ensure_workspace_file_tab(tab_id, window, cx);
                self.activate_host_file_workspace(tab_id, window, cx);
                if request_focus
                    && !self.tool_panel_overlay_focus_is_blocked(window, cx)
                    && let Some(editor) = self.file_editor_workspace.clone()
                {
                    editor.update(cx, |editor, cx| {
                        editor.focus_active_editor(window, cx);
                    });
                }
                self.set_reported_focus_session(None, cx);
            }
            WorkspaceSessionTab::WorkspaceFile { .. } => {
                if let Some(editor) = self.file_editor_workspace.clone() {
                    editor.update(cx, |editor, cx| editor.set_embedded_navigation(false, cx));
                }
                self.center_panel = CenterPanel::Editor;
                self.ensure_workspace_file_tab(tab_id, window, cx);
                self.activate_workspace_file_tab(tab_id, cx);
                self.set_reported_focus_session(None, cx);
            }
            WorkspaceSessionTab::Extension {
                content_id,
                state_version,
                state,
                ..
            } => {
                let scope = crate::plugins::content::ContentScope::Tab(tab_id.clone());
                self.center_panel = CenterPanel::Contributed;
                self.active_content_scope = Some(scope.clone());
                self.set_reported_focus_session(None, cx);
                if let Err(error) = self.activate_plugin_tab_instance(
                    scope,
                    &content_id,
                    state_version,
                    state,
                    request_focus,
                    window,
                    cx,
                ) {
                    self.status = Some(error.public_message().to_owned().into());
                }
            }
            WorkspaceSessionTab::Unsupported { .. } => {
                self.center_panel = CenterPanel::Terminal;
                self.set_reported_focus_session(None, cx);
            }
        }
        if self.center_panel == CenterPanel::Terminal {
            self.request_visible_workspace_snapshots(cx);
        }
        self.cancel_unfocused_pane_compositions(window, cx);
        self.refresh_commands_session(cx);
        self.refresh_active_suggestion_context(cx);
        self.refresh_proxy_panel(cx);
        self.refresh_workspace_views(cx);
        // 只跳过本次确实由 `focus_workspace_pane` 执行过的同步：request_focus=false、
        // 标签无 pane 或焦点事件早退时，即使缓存标签恰好是当前标签也仍需在首绘前换挂目标。
        if !tool_projection_synced {
            self.sync_tool_projection_before_first_draw(window, cx);
        }
        cx.notify();
    }

    /// 处理递归布局事件；最后一个 pane 的关闭复用标签确认门禁，资源回收仍由 controller ACK 提交。
    /// 关闭按钮的瞬时键盘来源只在此核对并归一，controller 不持有焦点句柄，也不能据此跳过 modal/quit 门禁。
    /// 迟到的 RetryPane 事件对失败 ClosePane 复用同一关闭重试；仍在途的 ClosePane/CloseTab
    /// 只提示等待回执，不重开会话。Pane Close 对失败 ClosePane 同样回到该重试入口。
    /// 左键分屏在事件边界冻结明确来源 pane 的本代实时目录，换代同步中拒绝旧帧和旧启动目录回退。
    /// 右键另选目标不进入目录继承路径。
    ///
    /// @author kongweiguang
    pub(super) fn handle_workspace_render_event(
        &mut self,
        event: workspace_render::WorkspaceRenderEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            workspace_render::WorkspaceRenderEvent::RetryPane { tab_id, pane_id } => {
                let Some(pane) = self.workspace_runtime.pane(&pane_id) else {
                    self.status = Some(crate::locale::text(
                        "此分屏已不存在，不能重试。",
                        "This pane no longer exists and cannot be retried.",
                    ));
                    cx.notify();
                    return;
                };
                let pane_tab_id = pane.tab_id.clone();
                let pane_phase = pane.phase;
                let pane_has_session = pane.session_id.is_some();
                let runtime_persisted = pane.persisted.clone();
                if pane_tab_id != tab_id {
                    self.status = Some(crate::locale::text(
                        "分屏重试目标已变化。",
                        "The pane retry target has changed.",
                    ));
                    cx.notify();
                    return;
                }
                // failed ClosePane 的占位按钮必须回到同一失败关闭操作，而不是被
                // “不是分屏创建”挡回；仍等待回执的 ClosePane 继续走下面的等待提示。
                if let Some(operation) = self.retry_failed_close_pane_for_target(&tab_id, &pane_id)
                {
                    // 重试已派发但回执尚未返回时必须切换为等待态，隐藏 Retry/Keep，
                    // 否则用户会再次派发同一关闭或误保留仍在 Closing 的终端。
                    if let Some(controller) = self.workspace_controller.as_mut() {
                        controller.mark_resource_operation_retrying(operation.operation_id());
                    }
                    // 占位按钮没有键盘票据，仍须走可变 Window 入口捕获当前幸存焦点；
                    // 无窗口入口会静默丢掉焦点交接。
                    self.handle_workspace_resource_operation_from_window(
                        operation, None, window, cx,
                    );
                    return;
                }
                let failed_close_tab = self
                    .workspace_controller
                    .as_ref()
                    .and_then(|controller| controller.retry_pending_resource_operation())
                    .filter(|operation| {
                        matches!(
                            operation,
                            crate::features::workspace_controller::WorkspaceResourceOperation::CloseTab {
                                tab_id: pending_tab,
                                pane_ids,
                                ..
                            } if pending_tab == &tab_id && pane_ids.contains(&pane_id)
                        )
                    });
                if failed_close_tab.is_some() {
                    // 标签级失败不能退化成 pane 级等待提示；回到同一标签关闭重试，
                    // 由既有 CloseTab 意图在成功后继续关闭余下 pane。
                    self.handle_workspace_tab_event(
                        &WorkspaceTabEvent::Close(tab_id.clone()),
                        window,
                        cx,
                    );
                    return;
                }
                let pending_operation = self
                    .workspace_controller
                    .as_ref()
                    .and_then(|controller| controller.pending_resource_operation());
                if workspace_render::close_operation_targets_pane(pending_operation, &pane_id) {
                    self.status = Some(crate::locale::text(
                        "此 pane 的关闭仍待核对；请通过关闭或清理入口继续。",
                        "This pane has a pending close; continue through its close or cleanup action.",
                    ));
                    cx.notify();
                    return;
                }
                if let Some(entry) = self.workspace_resource_operations.get_mut(&pane_id) {
                    let operation = self
                        .workspace_controller
                        .as_ref()
                        .and_then(|controller| controller.retry_pending_resource_operation());
                    let Some(operation) = operation else {
                        self.status = Some(crate::locale::text(
                            "分屏仍在等待回执，或当前没有可安全重试的失败项。",
                            "The split is awaiting its receipt, or no safely retryable failure is available.",
                        ));
                        cx.notify();
                        return;
                    };
                    let (
                        operation_id,
                        pending_tab_id,
                        pending_pane_id,
                        pending_persisted,
                    ) = match &operation {
                        crate::features::workspace_controller::WorkspaceResourceOperation::CreatePane {
                            operation_id,
                            tab_id,
                            pane: candidate,
                            ..
                        } => (
                            operation_id.as_str(),
                            tab_id,
                            &candidate.id,
                            candidate.as_ref().clone(),
                        ),
                        crate::features::workspace_controller::WorkspaceResourceOperation::ClosePane { .. }
                        | crate::features::workspace_controller::WorkspaceResourceOperation::CloseTab { .. } => {
                            self.status = Some(crate::locale::text(
                                "当前失败项不是分屏创建，不能按 pane 重试。",
                                "The failed operation is not a split create and cannot be retried as a pane.",
                            ));
                            cx.notify();
                            return;
                        }
                    };
                    let exact_pending = pending_tab_id == &tab_id
                        && pending_pane_id == &pane_id
                        && entry.operation_id() == operation_id
                        && pending_persisted == runtime_persisted;
                    let has_runtime_owner =
                        self.workspace_runtime.session_for_pane(&pane_id).is_some()
                            || self
                                .workspace_runtime
                                .orphan_cleanup_for_pane(&pane_id)
                                .next()
                                .is_some();
                    if pane_phase != RuntimePanePhase::RestoreFailed
                        || pane_has_session
                        || !exact_pending
                        || entry.cancel_requested()
                        || has_runtime_owner
                        || !entry.reset_split_measurement_for_retry(operation_id)
                    {
                        self.status = Some(crate::locale::text(
                            "分屏资源归属或关闭状态未能核对，保留原记录且未重试。",
                            "Split resource ownership or close state could not be verified; the record is retained without retry.",
                        ));
                        cx.notify();
                        return;
                    }
                    if self
                        .workspace_runtime
                        .rearm_failed_split_for_measurement(&tab_id, &pending_persisted)
                        .is_err()
                    {
                        self.status = Some(crate::locale::text(
                            "失败分屏的目标或运行阶段已变化，未重新启动。",
                            "The failed pane target or runtime phase changed; it was not restarted.",
                        ));
                        cx.notify();
                        return;
                    }
                    // 重派发后立即清除失败标记，占位回到等待回执态，避免同一失败候选被重复启动。
                    if let Some(controller) = self.workspace_controller.as_mut() {
                        controller.mark_resource_operation_retrying(operation.operation_id());
                    }
                    self.handle_workspace_resource_operation(operation, cx);
                } else if pane_phase == RuntimePanePhase::RestoreFailed && !pane_has_session {
                    let pending_split_owns_pane = self
                        .workspace_controller
                        .as_ref()
                        .and_then(|controller| controller.pending_resource_operation())
                        .is_some_and(|operation| {
                            matches!(
                                operation,
                                crate::features::workspace_controller::WorkspaceResourceOperation::CreatePane {
                                    pane,
                                    ..
                                } if pane.id == pane_id
                            )
                        });
                    if pending_split_owns_pane {
                        self.status = Some(crate::locale::text(
                            "分屏操作记录缺失，不能绕过首尺寸核对直接重启。",
                            "The split operation owner is missing; it cannot bypass first-size validation.",
                        ));
                        cx.notify();
                        return;
                    }
                    self.restore_workspace_pane(tab_id, runtime_persisted, cx);
                } else {
                    self.status = Some(crate::locale::text(
                        "此分屏当前没有可重试的恢复操作。",
                        "This pane has no retryable restore action right now.",
                    ));
                    cx.notify();
                }
            }
            workspace_render::WorkspaceRenderEvent::KeepPane { tab_id, pane_id } => {
                self.keep_failed_close_operation(&tab_id, &pane_id, false, cx);
            }
            workspace_render::WorkspaceRenderEvent::KeepTab { tab_id, pane_id } => {
                self.keep_failed_close_operation(&tab_id, &pane_id, true, cx);
            }
            workspace_render::WorkspaceRenderEvent::ReconnectPane {
                tab_id,
                pane_id,
                binding,
            } => self.reconnect_workspace_pane(tab_id, pane_id, binding, window, cx),
            workspace_render::WorkspaceRenderEvent::CancelReconnect {
                tab_id,
                pane_id,
                binding,
                attempt_id,
            } => match attempt_id {
                Some(attempt_id) => {
                    self.cancel_session_reconnect(pane_id, binding, attempt_id, cx);
                }
                None => self.cancel_auto_reconnect(tab_id, pane_id, binding, cx),
            },
            workspace_render::WorkspaceRenderEvent::CancelSplitCandidate { preview } => {
                self.cancel_unadmitted_workspace_split(&preview, cx);
            }
            workspace_render::WorkspaceRenderEvent::TerminalAction {
                tab_id,
                pane_id,
                action,
            } => {
                if self.workspace_modal_active(window, cx)
                    || self.quit_ready_intent.is_some()
                    || gpui_kit::component::WindowExt::has_active_dialog(window, cx)
                    || window.has_active_prompt()
                    || self.center_panel != CenterPanel::Terminal
                    || self.visible_workspace_tab_id().as_ref() != Some(&tab_id)
                    || !self
                        .workspace_runtime
                        .pane(&pane_id)
                        .is_some_and(|pane| pane.tab_id == tab_id)
                {
                    return;
                }
                match action {
                    crate::features::workspace_panes::PaneMoreAction::OpenRecordings => {
                        self.open_recordings_panel(window, cx);
                    }
                    crate::features::workspace_panes::PaneMoreAction::ExportOutput => {
                        self.export_pane_terminal_output(tab_id, pane_id, window, cx);
                    }
                    crate::features::workspace_panes::PaneMoreAction::Reconnect => {
                        if let Some(projection) = self.session_action_projection(&pane_id)
                            && !projection.busy
                            && projection.attempt_id.is_none()
                        {
                            self.reconnect_workspace_pane(
                                tab_id,
                                pane_id,
                                projection.binding,
                                window,
                                cx,
                            );
                        }
                    }
                    crate::features::workspace_panes::PaneMoreAction::Keybinding(action) => {
                        if !self.focus_workspace_pane(tab_id.clone(), pane_id.clone(), window, cx) {
                            return;
                        }
                        let focused_matches =
                            self.workspace_controller
                                .as_ref()
                                .is_some_and(|controller| {
                                    let snapshot = controller.snapshot();
                                    snapshot.active_tab_id.as_ref() == Some(&tab_id)
                                        && snapshot.focused_pane_id.as_ref() == Some(&pane_id)
                                });
                        if !focused_matches {
                            return;
                        }
                        self.dispatch_keybinding_action(action, window, cx);
                    }
                }
            }
            workspace_render::WorkspaceRenderEvent::RecordingAction {
                tab_id,
                pane_id,
                action,
            } => {
                if self.workspace_modal_active(window, cx)
                    || self.quit_ready_intent.is_some()
                    || gpui_kit::component::WindowExt::has_active_dialog(window, cx)
                    || window.has_active_prompt()
                    || self.center_panel != CenterPanel::Terminal
                    || self.visible_workspace_tab_id().as_ref() != Some(&tab_id)
                    || !self
                        .workspace_runtime
                        .pane(&pane_id)
                        .is_some_and(|pane| pane.tab_id == tab_id)
                {
                    return;
                }
                self.handle_pane_recording_action(tab_id, pane_id, action, window, cx);
            }
            workspace_render::WorkspaceRenderEvent::Pane { tab_id, event } => {
                // 失败且没有 session/orphan 的候选只剩占位；其它 pane 的关闭或分屏
                // 不应被一个不存在清理回执的失败项挡住。激活等其他事件保持候选可见。
                if matches!(
                    &event,
                    WorkspacePaneEvent::Close(_)
                        | WorkspacePaneEvent::CloseFromKeyboard { .. }
                        | WorkspacePaneEvent::Split { .. }
                        | WorkspacePaneEvent::ChooseSplitTarget { .. }
                ) {
                    self.discard_unresourced_failed_split_candidate(cx);
                }
                if let WorkspacePaneEvent::CancelSplitTarget {
                    pane_id,
                    direction,
                    before,
                    request_generation,
                } = &event
                {
                    self.cancel_split_target_picker_request(
                        pane_id,
                        *direction,
                        *before,
                        *request_generation,
                        window,
                        cx,
                    );
                    return;
                }
                if matches!(
                    event,
                    WorkspacePaneEvent::ToggleBroadcastTarget { .. }
                        | WorkspacePaneEvent::ShowBroadcast { .. }
                ) {
                    self.handle_workspace_broadcast_header_event(&tab_id, event, window, cx);
                    return;
                }
                // 关闭按钮的原生键盘来源只在这个 UI 边界消费；controller 与资源 executor 仍只收到原 Close。
                let (event, keyboard_close_focus) = match event {
                    WorkspacePaneEvent::CloseFromKeyboard {
                        pane_id,
                        close_focus,
                    } => {
                        if !close_focus.is_focused(window) {
                            return;
                        }
                        (WorkspacePaneEvent::Close(pane_id), Some(close_focus))
                    }
                    event => (event, None),
                };
                if let WorkspacePaneEvent::ChooseSplitTarget {
                    pane_id,
                    direction,
                    before,
                } = &event
                {
                    self.open_split_target_picker(
                        tab_id.clone(),
                        pane_id.clone(),
                        *direction,
                        *before,
                        window,
                        cx,
                    );
                    return;
                }
                if let WorkspacePaneEvent::Activate(pane_id) = event {
                    self.focus_workspace_pane(tab_id, pane_id, window, cx);
                    return;
                }
                if let WorkspacePaneEvent::Close(pane_id) = &event {
                    // failed ClosePane 已放弃分屏但仍保留真实资源；再次点关闭必须重试同一
                    // ClosePane，并沿用按钮来源的焦点票据，不能落回被资源门禁拒绝的普通关闭。
                    if let Some(operation) =
                        self.retry_failed_close_pane_for_target(&tab_id, pane_id)
                    {
                        // 派发重试后立即清失败标记，避免在途回执期间仍显示 Retry/Keep。
                        if let Some(controller) = self.workspace_controller.as_mut() {
                            controller.mark_resource_operation_retrying(operation.operation_id());
                        }
                        // 键盘来源继续透传原票据；鼠标与占位重试都经由带窗口入口
                        // 捕获当前焦点，不能退化成后台资源入口。
                        let window_focus =
                            match close_retry_focus_source(keyboard_close_focus.as_ref()) {
                                CloseRetryFocusSource::Keyboard => keyboard_close_focus,
                                CloseRetryFocusSource::Pointer => None,
                            };
                        self.handle_workspace_resource_operation_from_window(
                            operation,
                            window_focus,
                            window,
                            cx,
                        );
                        return;
                    }
                    let committed_layout =
                        self.workspace_controller.as_ref().and_then(|controller| {
                            controller
                                .snapshot()
                                .terminal_tabs
                                .iter()
                                .find(|tab| tab.id() == &tab_id)
                                .and_then(|tab| tab.terminal_layout())
                        });
                    let closes_last_pane =
                        is_last_committed_workspace_pane(committed_layout, pane_id);
                    if closes_last_pane {
                        if self.defer_workspace_split_close_intent(
                            WorkspaceDeferredCloseIntent::Pane {
                                tab_id: tab_id.clone(),
                                pane_id: pane_id.clone(),
                            },
                            false,
                            keyboard_close_focus.as_ref(),
                            None,
                            window,
                            cx,
                        ) {
                            return;
                        }
                        self.request_workspace_tab_close_with_confirmation(
                            tab_id.clone(),
                            window,
                            cx,
                        );
                        return;
                    }
                    if self.defer_workspace_split_close_intent(
                        WorkspaceDeferredCloseIntent::Pane {
                            tab_id: tab_id.clone(),
                            pane_id: pane_id.clone(),
                        },
                        true,
                        keyboard_close_focus.as_ref(),
                        None,
                        window,
                        cx,
                    ) {
                        return;
                    }
                    let committed_layout =
                        self.workspace_controller.as_ref().and_then(|controller| {
                            controller
                                .snapshot()
                                .terminal_tabs
                                .iter()
                                .find(|tab| tab.id() == &tab_id)
                                .and_then(|tab| tab.terminal_layout())
                        });
                    if is_removed_uncommitted_workspace_pane(
                        committed_layout,
                        self.workspace_runtime.pane(pane_id).is_some(),
                        pane_id,
                    ) {
                        return;
                    }
                }
                if let WorkspacePaneEvent::Split { pane_id, .. } = &event
                    && !self.workspace_pane_can_split(pane_id)
                {
                    self.status = Some(crate::locale::text(
                        "终端正在同步当前目录，请稍后重试分屏。",
                        "The terminal directory is syncing. Try splitting again shortly.",
                    ));
                    self.request_workspace_pane_snapshot(tab_id, pane_id.clone(), cx);
                    cx.notify();
                    return;
                }
                let runtime = &self.workspace_runtime;
                let result = self
                    .workspace_controller
                    .as_mut()
                    .map(|controller| match event {
                        WorkspacePaneEvent::Split {
                            pane_id,
                            direction,
                            before,
                        } => {
                            let current_cwd = runtime
                                .pane(&pane_id)
                                .filter(|pane| {
                                    pane.tab_id == tab_id && pane.phase == RuntimePanePhase::Ready
                                })
                                .and_then(|pane| pane.current_working_directory.as_deref());
                            controller.begin_split(
                                &tab_id,
                                &pane_id,
                                direction,
                                before,
                                current_cwd,
                            )
                        }
                        event => controller.apply_pane_event(&tab_id, event),
                    });
                match result {
                    Some(Ok(WorkspaceControllerEffect::Unchanged)) => {}
                    Some(Ok(WorkspaceControllerEffect::Changed { .. })) => {
                        self.refresh_workspace_views(cx);
                        self.persist_workspace_snapshot(cx);
                    }
                    Some(Ok(WorkspaceControllerEffect::ResourceOperation(operation))) => {
                        if keyboard_close_focus.is_some() {
                            self.handle_workspace_resource_operation_from_window(
                                operation,
                                keyboard_close_focus,
                                window,
                                cx,
                            );
                        } else {
                            self.dispatch_split_resource_operation(operation, window, cx);
                        }
                    }
                    Some(Err(error)) => {
                        self.status = Some(error.public_message().to_owned().into());
                        cx.notify();
                    }
                    None => {
                        self.status = Some(crate::locale::text(
                            "工作区尚未就绪，无法更改分屏。",
                            "The workspace is not ready to change splits.",
                        ));
                        cx.notify();
                    }
                }
            }
        }
    }
}
