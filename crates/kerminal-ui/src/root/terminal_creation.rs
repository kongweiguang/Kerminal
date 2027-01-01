//! Create a terminal session entry, target resolution, roll back the unpublished state, and create a home management module.
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// The use case is only called when the user explicitly creates a new terminal, and subscribes to merge notifications before the first snapshot.
    pub(super) fn create_local_terminal(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.create_terminal_for_target(TerminalTargetRequest::ProfileDefaultLocal, window, cx);
    }

    /// The name of the loaded directory is only used for initial labeling; by default, it falls
    /// back when the Profile is not ready or missing. The launch target is still determined by
    /// existing use cases. New creations are rejected before the reserved pane is created, to avoid
    /// leaving unfinished creation states after the use case is terminated. Asynchronous host
    /// pre-checks may be delayed compared to other creation requests. Copying local sessions also
    /// reuses the same resource gate and retains the confirmed actual target.
    ///
    /// @author kongweiguang
    pub(super) fn create_terminal_for_target(
        &mut self,
        target_request: TerminalTargetRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.host_shutdown_requested
            || self.pending_quit_intent.is_some()
            || self.quit_ready_intent.is_some()
        {
            return;
        }
        if self.workspace_load_pending {
            self.status = Some("正在读取工作区，请稍后再创建终端。".into());
            cx.notify();
            return;
        }
        if self.is_creating_session {
            self.status = Some(crate::locale::text(
                "正在创建终端，请稍后重试。",
                "A terminal is being created. Try again when it finishes.",
            ));
            cx.notify();
            return;
        }
        self.is_creating_session = true;
        self.pending_terminal_creation_owner = None;
        self.status = Some(
            match &target_request {
                TerminalTargetRequest::ProfileDefaultLocal
                | TerminalTargetRequest::DirectLocal { .. } => "正在启动本地终端…",
                TerminalTargetRequest::ProfileLocal { .. } => "正在启动本地主机…",
                TerminalTargetRequest::ExplicitHost { .. }
                | TerminalTargetRequest::RetryHost { .. } => "正在连接终端…",
            }
            .into(),
        );

        let recovery_reserved_height = recovery_banner_height(&self.configuration_recovery);
        let size =
            terminal_size_for_window(window, recovery_reserved_height, &self.terminal_metrics);
        let host_id = match &target_request {
            TerminalTargetRequest::ExplicitHost { host_id, .. }
            | TerminalTargetRequest::RetryHost { host_id, .. } => Some(host_id),
            _ => None,
        };
        let cached_host_display_name = match &target_request {
            TerminalTargetRequest::ProfileLocal { profile_id } => self
                .host_navigation
                .as_ref()
                .and_then(|navigation| navigation.read(cx).display_profile_name_for(profile_id)),
            TerminalTargetRequest::ProfileDefaultLocal
            | TerminalTargetRequest::DirectLocal { .. } => self
                .host_navigation
                .as_ref()
                .and_then(|navigation| navigation.read(cx).display_default_profile_name()),
            _ => host_id.and_then(|host_id| {
                self.host_navigation
                    .as_ref()
                    .and_then(|navigation| navigation.read(cx).display_name_for(host_id))
            }),
        };
        let tab_title = terminal_tab_title(&target_request, cached_host_display_name);
        let (target, pane, transient, retry_lease) = match target_request {
            TerminalTargetRequest::ProfileDefaultLocal => {
                let (pane, transient) = workspace_pane_for_terminal_target(None, &tab_title, None);
                (None, pane, transient, None)
            }
            TerminalTargetRequest::ProfileLocal { profile_id } => {
                let (mut pane, _) = workspace_pane_for_terminal_target(None, &tab_title, None);
                pane.profile_id = Some(profile_id.clone());
                pane.target = Some(WorkspaceTargetRef::Local {
                    profile_id: Some(profile_id),
                });
                (None, pane, false, None)
            }
            TerminalTargetRequest::DirectLocal { target } => {
                let target = SessionTarget::Local(target);
                let (pane, transient) =
                    workspace_pane_for_terminal_target(Some(&target), &tab_title, None);
                (Some(target), pane, transient, None)
            }
            TerminalTargetRequest::ExplicitHost { host_id, target } => {
                let (pane, transient) =
                    workspace_pane_for_terminal_target(Some(&target), &tab_title, Some(&host_id));
                (Some(target), pane, transient, None)
            }
            TerminalTargetRequest::RetryHost {
                host_id,
                target,
                lease,
            } => {
                let (pane, transient) =
                    workspace_pane_for_terminal_target(Some(&target), &tab_title, Some(&host_id));
                (Some(target), pane, transient || lease.is_some(), lease)
            }
        };
        let reservation = match self.reserve_new_workspace_terminal_tab(
            pane,
            tab_title.to_string(),
            size,
            transient,
            cx,
        ) {
            Ok(reservation) => reservation,
            Err(error) => {
                self.finish_unreserved_terminal_creation();
                self.status = Some(error);
                cx.notify();
                return;
            }
        };
        let pane_id = reservation.pane_id.clone();
        self.set_center_panel(CenterPanel::Terminal, window, cx);
        self.remember_new_workspace_pane_focus_intent(
            reservation.tab_id.clone(),
            pane_id.clone(),
            reservation.generation,
            window,
            cx,
        );
        if self
            .workspace_runtime
            .set_pending_size(&pane_id, size)
            .is_err()
        {
            self.cancel_workspace_restore(&pane_id);
            let _ = self.workspace_runtime.remove_empty_pane(&pane_id);
            self.workspace_runtime
                .remove_tab_layout(&reservation.tab_id);
            self.finish_unreserved_terminal_creation();
            self.status = Some("无法为终端 pane 保留窗口尺寸。".into());
            self.refresh_workspace_views(cx);
            cx.notify();
            return;
        }

        #[cfg(feature = "acceptance-metrics")]
        if target
            .as_ref()
            .is_none_or(|target| matches!(target, SessionTarget::Local(_)))
        {
            self.pending_fresh_terminal_probes
                .insert(pane_id.clone(), reservation.generation);
        }

        if let Some(target) = target {
            self.set_pending_terminal_creation_owner(
                reservation.tab_id.clone(),
                pane_id.clone(),
                reservation.generation,
            );
            if let Err(error) = self.open_workspace_terminal_pane(
                terminal_open::WorkspaceTerminalOpenRequest {
                    tab_id: reservation.tab_id.clone(),
                    pane_id: pane_id.clone(),
                    kind: WorkspaceTerminalOpenKind::Direct(target),
                    size,
                    lease: retry_lease,
                    transient: reservation.transient,
                    generation: reservation.generation,
                    cancellation: reservation.cancellation.clone(),
                },
                cx,
            ) {
                if !self.rollback_unpublished_terminal_creation(
                    &reservation.tab_id,
                    &pane_id,
                    reservation.generation,
                ) {
                    reservation.cancellation.cancel();
                    self.finish_pending_terminal_creation(
                        &reservation.tab_id,
                        &pane_id,
                        reservation.generation,
                    );
                }
                self.status = Some(error);
                self.refresh_workspace_views(cx);
                cx.notify();
            }
        } else {
            // By default, the profile can only be accessed through a unified resolver. The UI will not attempt to guess or copy the profile configuration.
            self.restore_workspace_pane(reservation.tab_id.clone(), reservation.pane, cx);
            let generation = self
                .workspace_restore_generations
                .get(&pane_id)
                .copied()
                .unwrap_or(reservation.generation);
            self.set_pending_terminal_creation_owner(reservation.tab_id, pane_id, generation);
        }
    }

    /// When creation fails, only the unpublished panes of the current generation are removed. This
    /// prevents late receipt notifications from re-binding those panes. For failures involving
    /// existing tabs, split panes, or real resources, only the precise creation gate is released;
    /// their lifecycle is not taken over.
    ///
    /// @author kongweiguang
    pub(super) fn rollback_unpublished_terminal_creation(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        generation: u64,
    ) -> bool {
        let has_workspace_resource_operation =
            self.workspace_resource_operations.contains_key(pane_id);
        let rolled_back = rollback_unpublished_terminal_creation_state(
            &mut self.workspace_runtime,
            self.workspace_controller.as_ref(),
            has_workspace_resource_operation,
            &mut self.workspace_restore_generations,
            &mut self.workspace_restore_cancellations,
            &mut self.pending_terminal_creation_owner,
            &mut self.is_creating_session,
            &mut self.pending_pane_focus_intent,
            #[cfg(feature = "acceptance-metrics")]
            &mut self.pending_fresh_terminal_probes,
            tab_id,
            pane_id,
            generation,
        );
        if rolled_back {
            self.container_exec_refresh_targets.remove(pane_id);
            self.terminal_link_discovery_caches.remove(pane_id);
        }
        rolled_back
    }

    /// After binding and restoring the generation, the late receipt from the old terminal cannot end the tab created later.
    ///
    /// @author kongweiguang
    pub(super) fn set_pending_terminal_creation_owner(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        generation: u64,
    ) {
        self.pending_terminal_creation_owner = Some(PendingTerminalCreationOwner {
            tab_id,
            pane_id,
            generation,
        });
    }

    /// Only ACKs that completely match the requested data will be accepted. This prevents the need to clear the busy status of new requests.
    ///
    /// @author kongweiguang
    pub(super) fn finish_pending_terminal_creation(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        generation: u64,
    ) -> bool {
        let owns_creation = self
            .pending_terminal_creation_owner
            .as_ref()
            .is_some_and(|owner| owner.matches(tab_id, pane_id, generation));
        if owns_creation {
            self.pending_terminal_creation_owner = None;
            self.is_creating_session = false;
        }
        owns_creation
    }

    /// Only those sync failures that have not yet reserved panes will be released. Requests that have been reserved must be finalized by the full owner.
    ///
    /// @author kongweiguang
    pub(super) fn finish_unreserved_terminal_creation(&mut self) {
        if self.pending_terminal_creation_owner.is_none() {
            self.is_creating_session = false;
        }
    }

    /// Canceling a pane will increase its generation. At the same time, the owner who created the pane needs to perform a cleanup to prevent it from remaining in a busy state indefinitely.
    ///
    /// @author kongweiguang
    /// Only the generation that is still in the current state will be released. This prevents the cancellation of the busy status for subsequent requests when cleaning up old receipts by pane.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_pending_terminal_creation_for_pane(
        &mut self,
        pane_id: &PaneId,
        generation: u64,
    ) {
        let owner = self
            .pending_terminal_creation_owner
            .as_ref()
            .filter(|owner| owner.pane_id == *pane_id && owner.generation == generation)
            .cloned();
        if let Some(owner) = owner {
            self.finish_pending_terminal_creation(&owner.tab_id, &owner.pane_id, owner.generation);
        }
    }
}
