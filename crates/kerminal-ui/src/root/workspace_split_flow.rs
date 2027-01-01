//! 工作区分屏预览、准入、回执提交与失败回滚流程模块。
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// 仅为当前可见 CreatePane 暴露未提交布局预览；焦点锁在来源 pane，持久快照保持原样。
    ///
    /// @author kongweiguang
    pub(super) fn pending_workspace_split_preview(
        &self,
        cx: &Context<RootView>,
    ) -> Option<(SplitCandidatePreview, TerminalLayoutNode, PaneId)> {
        if self.host_shutdown_requested
            || self.center_panel != CenterPanel::Terminal
            || logical_input_modal_blocked(
                self.connections_modal_is_active(),
                self.snippet_editor_modal_open || self.custom_agent_manager.is_some(),
                self.root_confirmation_owner.is_some(),
                self.pending_quit_intent.is_some() || self.quit_ready_intent.is_some(),
            )
            || self.connection_prompt_modal_open
            || self.split_target_picker.read(cx).is_open()
            || self
                .workspace_tabs_view
                .read(cx)
                .is_create_target_picker_open()
        {
            return None;
        }
        let controller = self.workspace_controller.as_ref()?;
        let snapshot = controller.snapshot();
        let crate::features::workspace_controller::WorkspaceResourceOperation::CreatePane {
            operation_id,
            tab_id,
            source_pane_id,
            pane,
        } = controller.pending_resource_operation()?
        else {
            return None;
        };
        let owner = self.workspace_resource_operations.get(&pane.id)?;
        if owner.operation_id() != operation_id || owner.cancel_requested() {
            return None;
        }
        if snapshot.active_tab_id.as_ref() != Some(tab_id) {
            return None;
        }
        let candidate = controller.pending_create_pane_candidate(operation_id)?;
        if candidate.active_tab_id.as_ref() != Some(tab_id) {
            return None;
        }
        let layout = candidate
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == tab_id)
            .and_then(|tab| tab.terminal_layout())
            .cloned()?;
        if !layout.contains_pane(source_pane_id)
            || !layout.contains_pane(&pane.id)
            || !candidate
                .terminal_panes
                .iter()
                .any(|candidate_pane| candidate_pane.id == pane.id)
        {
            return None;
        }
        Some((
            SplitCandidatePreview {
                operation_id: operation_id.clone(),
                tab_id: tab_id.clone(),
                source_pane_id: source_pane_id.clone(),
                pane_id: pane.id.clone(),
            },
            layout,
            source_pane_id.clone(),
        ))
    }

    /// 只在候选仍由精确、未取消的操作持有且空 pane 正待启动时屏蔽鼠标，失败后立即恢复重试入口。
    ///
    /// @author kongweiguang
    pub(super) fn workspace_split_candidate_interaction_locked(
        &self,
        preview: &SplitCandidatePreview,
    ) -> bool {
        let owned = self
            .workspace_resource_operations
            .get(&preview.pane_id)
            .is_some_and(|entry| {
                entry.operation_id() == preview.operation_id && !entry.cancel_requested()
            });
        let pending = self
            .workspace_runtime
            .pane(&preview.pane_id)
            .is_some_and(|pane| {
                pane.tab_id == preview.tab_id
                    && pane.phase == RuntimePanePhase::RestorePending
                    && pane.session_id.is_none()
            });
        let has_orphan = self
            .workspace_runtime
            .orphan_cleanup_for_pane(&preview.pane_id)
            .next()
            .is_some();
        owned && pending && !has_orphan
    }

    /// 两个 Root 投影入口共用同一布局/焦点选择，防止临时候选泄漏进持久快照或换走来源焦点。
    ///
    /// @author kongweiguang
    pub(super) fn workspace_render_layout_projection(
        snapshot: &WorkspaceSessionSnapshot,
        tab_id: &TabId,
        committed_layout: &TerminalLayoutNode,
        pending_split: Option<&(SplitCandidatePreview, TerminalLayoutNode, PaneId)>,
    ) -> Option<(TerminalLayoutNode, PaneId, Option<SplitCandidatePreview>)> {
        if let Some((preview, candidate_layout, source_pane_id)) =
            pending_split.filter(|(preview, _, _)| &preview.tab_id == tab_id)
        {
            if snapshot.active_tab_id.as_ref() != Some(tab_id)
                || !candidate_layout.contains_pane(source_pane_id)
                || !candidate_layout.contains_pane(&preview.pane_id)
            {
                return None;
            }
            return Some((
                candidate_layout.clone(),
                source_pane_id.clone(),
                Some(preview.clone()),
            ));
        }

        let pane_ids = committed_layout.pane_ids();
        let focused = snapshot
            .focused_pane_id
            .as_ref()
            .filter(|pane_id| pane_ids.contains(pane_id))
            .cloned()
            .or_else(|| pane_ids.first().cloned())?;
        Some((committed_layout.clone(), focused, None))
    }

    /// 为 CreatePane 资源操作注册唯一候选 pane，并沿用 workspace restore 的目标解析与 open 管线。
    ///
    /// 候选布局由 controller 持有，在真实 session Ready ACK 前不发布到运行态布局或标签投影。
    ///
    /// @author kongweiguang
    pub(super) fn begin_workspace_split(
        &mut self,
        operation: crate::features::workspace_controller::WorkspaceResourceOperation,
        cx: &mut Context<RootView>,
    ) {
        let crate::features::workspace_controller::WorkspaceResourceOperation::CreatePane {
            operation_id,
            tab_id,
            source_pane_id,
            pane,
        } = operation
        else {
            self.status = Some("工作区资源操作类型无效。".into());
            cx.notify();
            return;
        };
        let pane = *pane;

        let Some(source) = self.workspace_runtime.pane(&source_pane_id) else {
            self.fail_workspace_split_admission(
                &operation_id,
                &pane.id,
                "分屏来源已失效，无法启动新 pane。".into(),
                cx,
            );
            return;
        };
        if source.tab_id != tab_id
            || source.phase != self::workspace_runtime::RuntimePanePhase::Ready
            || source.session_id.is_none()
        {
            self.fail_workspace_split_admission(
                &operation_id,
                &pane.id,
                "分屏来源尚未就绪，无法启动新 pane。".into(),
                cx,
            );
            return;
        }
        match self.workspace_runtime.pane(&pane.id) {
            Some(existing)
                if existing.tab_id == tab_id
                    && existing.persisted == pane
                    && existing.session_id.is_none()
                    && matches!(
                        existing.phase,
                        self::workspace_runtime::RuntimePanePhase::RestorePending
                    ) => {}
            Some(_) => {
                self.fail_workspace_split_admission(
                    &operation_id,
                    &pane.id,
                    "分屏 pane 身份已被其它资源占用。".into(),
                    cx,
                );
                return;
            }
            None => {
                if self
                    .workspace_runtime
                    .register_pending_pane(tab_id.clone(), pane.clone())
                    .is_err()
                {
                    self.fail_workspace_split_admission(
                        &operation_id,
                        &pane.id,
                        "分屏 pane 运行态注册失败。".into(),
                        cx,
                    );
                    return;
                }
            }
        }

        if self
            .workspace_runtime
            .orphan_cleanup_for_pane(&pane.id)
            .next()
            .is_some()
        {
            self.fail_workspace_split_admission(
                &operation_id,
                &pane.id,
                "分屏仍有未核对的资源归属，不能安全重试。".into(),
                cx,
            );
            return;
        }

        match self.workspace_resource_operations.get(&pane.id) {
            Some(entry) if entry.operation_id() == operation_id && entry.cancel_requested() => {
                self.status = Some(crate::locale::text(
                    "分屏关闭仍在等待资源清理，不能重新启动。",
                    "The split is still waiting for resource cleanup and cannot be restarted.",
                ));
                self.refresh_workspace_views(cx);
                cx.notify();
                return;
            }
            Some(entry) if entry.operation_id() == operation_id => {}
            Some(_) => {
                self.fail_workspace_split_admission(
                    &operation_id,
                    &pane.id,
                    "分屏 pane 仍由另一资源操作持有。".into(),
                    cx,
                );
                return;
            }
            None => {
                self.workspace_resource_operations.insert(
                    pane.id.clone(),
                    self::workspace_close::WorkspaceResourceOperationEntry::new(
                        operation_id.clone(),
                    ),
                );
            }
        }
        self.status = Some(crate::locale::text(
            "正在创建分屏终端…",
            "Creating split terminal…",
        ));
        self.refresh_workspace_views(cx);
    }

    /// 只有 session 首帧成功后才提交 CreatePane 候选，并以 controller 的真实布局更新运行态。
    /// Split 候选已保留用户标签元数据，ACK 后直接沿 CAS 保存该快照，不能再从 pane 标题重建标签。
    ///
    /// @author kongweiguang
    pub(super) fn complete_workspace_split_after_open_ack(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        generation: u64,
        cx: &mut Context<RootView>,
    ) {
        if !self.workspace_restore_is_current(pane_id, generation) {
            return;
        }
        let Some(entry) = self.workspace_resource_operations.get(pane_id) else {
            self.set_workspace_split_ack_error(
                pane_id,
                "分屏资源已就绪，但没有匹配的工作区操作记录。".into(),
                cx,
            );
            return;
        };
        let operation_id = entry.operation_id().to_owned();
        if entry.cancel_requested() {
            self.set_workspace_split_ack_error(
                pane_id,
                "分屏关闭正在等待资源清理回执；不能提交已取消的候选。".into(),
                cx,
            );
            return;
        }
        let pending_matches = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_resource_operation())
            .is_some_and(|operation| {
                matches!(
                    operation,
                    crate::features::workspace_controller::WorkspaceResourceOperation::CreatePane {
                        operation_id: pending_id,
                        tab_id: pending_tab,
                        pane,
                        ..
                    } if pending_id == &operation_id && pending_tab == tab_id && pane.id == *pane_id
                )
            });
        if !pending_matches {
            self.set_workspace_split_ack_error(
                pane_id,
                "分屏资源回执与当前工作区操作不匹配；终端仍由运行态保留。".into(),
                cx,
            );
            return;
        }

        let completion = self
            .workspace_controller
            .as_mut()
            .map(|controller| controller.complete_resource_operation(&operation_id, Ok(())));
        if !matches!(
            completion,
            Some(Ok(WorkspaceControllerEffect::Changed { .. }))
        ) {
            self.set_workspace_split_ack_error(
                pane_id,
                "分屏资源已就绪，但工作区候选提交失败；终端仍由运行态保留。".into(),
                cx,
            );
            return;
        }

        let layout = self.workspace_controller.as_ref().and_then(|controller| {
            controller
                .snapshot()
                .terminal_tabs
                .iter()
                .find(|tab| tab.id() == tab_id)
                .and_then(WorkspaceSessionTab::terminal_layout)
                .filter(|layout| layout.contains_pane(pane_id))
                .cloned()
        });
        let Some(layout) = layout else {
            self.set_workspace_split_ack_error(
                pane_id,
                "分屏候选已提交，但 controller 未提供包含该 pane 的布局。".into(),
                cx,
            );
            return;
        };
        self.workspace_runtime
            .register_tab_layout(tab_id.clone(), layout);
        self.workspace_resource_operations.remove(pane_id);
        if self.status.as_ref().is_some_and(|status| {
            matches!(
                status.as_ref(),
                "正在创建分屏终端…" | "Creating split terminal…"
            )
        }) {
            self.status = None;
        }
        self.refresh_workspace_views(cx);
        self.refresh_proxy_panel(cx);
        self.persist_workspace_snapshot(cx);
        // 会话真正 Ready 后才推进批量队列，失败路径不会误把排队目标算作已打开。
        self.note_split_batch_pane_opened(pane_id, cx);
        cx.notify();
    }

    /// 准入失败没有可重试的真实资源；精确丢弃本次 pending，并只清理本次注册且无
    /// session/orphan owner 的空候选，避免把失败项永久留在资源槽并锁死新终端。
    pub(super) fn fail_workspace_split_admission(
        &mut self,
        operation_id: &str,
        pane_id: &PaneId,
        message: SharedString,
        cx: &mut Context<RootView>,
    ) {
        let candidate = self.workspace_controller.as_ref().and_then(|controller| {
            let crate::features::workspace_controller::WorkspaceResourceOperation::CreatePane {
                operation_id: pending_id,
                tab_id,
                pane,
                ..
            } = controller.pending_resource_operation()?
            else {
                return None;
            };
            (pending_id == operation_id && pane.id == *pane_id)
                .then(|| (tab_id.clone(), pane.as_ref().clone()))
        });
        if let Some(controller) = self.workspace_controller.as_mut() {
            controller.discard_pending_resource_operation_if(operation_id);
        }
        if let Some((tab_id, pane)) = candidate {
            let no_other_owner = self
                .workspace_resource_operations
                .get(pane_id)
                .is_none_or(|entry| entry.operation_id() == operation_id);
            let runtime_matches = self.workspace_runtime.pane(pane_id).is_some_and(|runtime| {
                runtime.tab_id == tab_id
                    && runtime.persisted == pane
                    && runtime.session_id.is_none()
            });
            let no_resources = self.workspace_runtime.has_no_session_or_orphan(pane_id);
            if no_other_owner && runtime_matches && no_resources {
                self.cancel_workspace_restore(pane_id);
                if matches!(self.workspace_runtime.remove_empty_pane(pane_id), Ok(true)) {
                    self.workspace_resource_operations.remove(pane_id);
                }
            }
        }
        if self.workspace_runtime.pane(pane_id).is_some() {
            let _ = self
                .workspace_runtime
                .set_status(pane_id, Some(message.clone()));
        }
        self.status = Some(message.clone());
        // 当前候选无法准入时整批停止；摘要保留已打开数量并附上本 pane 的具体原因。
        self.abort_split_batch_for_pane(pane_id, Some(message), cx);
        self.refresh_workspace_views(cx);
        cx.notify();
    }

    /// 将迟到或无法匹配的成功 ACK 留作可见 pane 资源状态，禁止用虚构布局掩盖失配。
    pub(super) fn set_workspace_split_ack_error(
        &mut self,
        pane_id: &PaneId,
        message: SharedString,
        cx: &mut Context<RootView>,
    ) {
        if self.workspace_runtime.pane(pane_id).is_some() {
            let _ = self
                .workspace_runtime
                .set_status(pane_id, Some(message.clone()));
        }
        self.status = Some(message.clone());
        self.abort_split_batch_for_pane(pane_id, Some(message), cx);
        self.refresh_workspace_views(cx);
        cx.notify();
    }
}
