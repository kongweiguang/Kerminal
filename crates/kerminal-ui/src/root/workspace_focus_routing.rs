//! Workspace pane focusing, tab-switch activation and render event routing module.
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// After a pane click, first synchronizes the controller's focus identity, then sends keystrokes and DECFocusReporting to that SessionId.
    /// Returns whether the pre-first-paint synchronization entry ran this time, so the activation entry can distinguish "focus path already synced" from "cache merely happens to be the current tab";
    /// if the sync function deliberately no-ops because tab content is not ready yet, calling it again will not project stale content onto the new target.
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
        // A repeated Activate for the same pane does not change the agent target — re-reading only makes the panel busy for nothing;
        // when focus genuinely switches to another pane/session the target may change, so a refresh is still needed.
        if focus_changed {
            self.refresh_proxy_panel(cx);
        }
        if self.workspace_runtime.pane(&pane_id).is_some() {
            self.request_workspace_pane_snapshot(tab_id, pane_id, cx);
        }
        // The controller has already committed the new focus, but the right-rail projection is still one frame behind; committing the full target during the event phase
        // lets the first paint frame of the same App update already reject the old pane view and mount the new one.
        self.sync_tool_projection_before_first_draw(window, cx);
        cx.notify();
        true
    }

    /// After activating a workspace tab, synchronizes visible panels, pane focus and the toolbar active projection, so a background controller's active state cannot leak into the shared workbench.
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

    /// A resource receipt may synchronize the successor of a deleted page, but focus remains held by the user or modal; only an explicit click focuses immediately.
    /// Once the standalone transfer panel is accepted, the narrow-window tool scrim is suppressed for the target tab; directory read failures stay retryable inside the panel.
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
                        // A background receipt neither restores the old drawer focus nor may steal the current focus on the next frame.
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
        // Only skips synchronization that `focus_workspace_pane` actually performed this time: with request_focus=false,
        // a tab without panes, or a focus event that exits early, the target must still be remounted before first paint even if the cached tab happens to be the current one.
        if !tool_projection_synced {
            self.sync_tool_projection_before_first_draw(window, cx);
        }
        cx.notify();
    }

    /// Handles recursive layout events; closing the last pane reuses the tab confirmation gate, and resource teardown is still submitted through the controller ACK.
    /// The close button's transient keyboard provenance is only verified and normalized here — the controller holds no focus handle and cannot use it to skip modal/quit gates.
    /// A late RetryPane event reuses the same close retry for a failed ClosePane; an in-flight ClosePane/CloseTab
    /// only prompts to wait for the receipt and never reopens the session. Pane Close likewise returns to this retry entry for a failed ClosePane.
    /// Left-click splitting freezes the explicit source pane's current-generation live directory at the event boundary, rejecting stale frames and falling back to the old startup directory during generation-change synchronization.
    /// Right-clicking a different target does not enter the directory inheritance path.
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
                // The placeholder button of a failed ClosePane must return to the same failed close operation instead of being
                // bounced off by "not a split creation"; a ClosePane still awaiting its receipt continues to the waiting prompt below.
                if let Some(operation) = self.retry_failed_close_pane_for_target(&tab_id, &pane_id)
                {
                    // Once a retry is dispatched but the receipt has not returned, the state must switch to waiting with Retry/Keep hidden,
                    // otherwise the user would dispatch the same close again or mistakenly keep a terminal still in Closing.
                    if let Some(controller) = self.workspace_controller.as_mut() {
                        controller.mark_resource_operation_retrying(operation.operation_id());
                    }
                    // The placeholder button carries no keyboard ticket and must still go through the mutable Window entry to capture the current surviving focus;
                    // the windowless entry would silently lose the focus handoff.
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
                    // A tab-level failure must not degrade into a pane-level waiting prompt; it returns to the same tab-close retry,
                    // and the existing CloseTab intent continues closing the remaining panes after success.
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
                    // The failure flag is cleared immediately after re-dispatch, returning the placeholder to the awaiting-receipt state, so the same failed candidate cannot be started twice.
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
                // A failed candidate with no session/orphan is only a placeholder; other panes' closes or splits
                // must not be blocked by a failed item that will never produce a cleanup receipt. Activation and other events keep the candidate visible.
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
                // The close button's native keyboard provenance is consumed only at this UI boundary; the controller and resource executor still receive the original Close.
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
                    // A failed ClosePane has abandoned the split but still holds real resources; clicking close again must retry the same
                    // ClosePane while reusing the button-provenance focus ticket — it must not fall back to a plain close that the resource gate would reject.
                    if let Some(operation) =
                        self.retry_failed_close_pane_for_target(&tab_id, pane_id)
                    {
                        // The failure flag is cleared immediately after dispatching the retry, so Retry/Keep is not displayed while the receipt is in flight.
                        if let Some(controller) = self.workspace_controller.as_mut() {
                            controller.mark_resource_operation_retrying(operation.operation_id());
                        }
                        // Keyboard provenance keeps passing the original ticket through; mouse and placeholder retries both go through the windowed entry
                        // to capture the current focus and must not degrade into the background resource entry.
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
