//! Restore the persistent workspace and connect the established terminal resources to the Root operating state.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

use gpui_kit::{AppContext as _, Context, SharedString};
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::{
        host_types::{PluginHostOpenIntent, PluginHostService},
        management::HostManagementService,
    },
    plugins::PluginRegistry,
    preferences::ProfileService,
    workspace::{
        WorkspaceContainerRuntime, WorkspacePaneMode, WorkspaceSessionLoad, WorkspaceSessionPane,
        WorkspaceSessionTab, WorkspaceTargetRef, WorkspaceTargetUnavailableReason,
        WorkspaceTmuxBinding,
    },
};
use kerminal_domain::{
    connections::RemoteProtocol,
    files::ContainerRuntime,
    identity::{PaneId, TabId},
    operations::{ContainerTarget, TmuxTarget},
    sessions::{
        ContainerSessionTarget, LocalSessionTarget, SessionTarget, SshInitialCommand,
        SshSessionTarget, TelnetSessionTarget, TerminalSize,
    },
    workspace::TerminalLayoutNode,
};
use tokio_util::sync::CancellationToken;

use super::{
    CenterPanel, RootView, WorkspaceTerminalOpenKind,
    workspace_runtime::{RuntimePanePhase, WorkspaceRuntime},
};
use crate::features::workspace_controller::{
    WorkspaceController, WorkspaceControllerEffect, WorkspacePersistenceState,
    WorkspaceRestoreFailure, WorkspaceRestoreItemId,
};

/// A resource reservation receipt for use by the operations/UI owner; the ID and recovery generation are generated once within the Root.
pub(super) struct WorkspaceTerminalReservation {
    pub tab_id: TabId,
    pub pane_id: PaneId,
    pub pane: WorkspaceSessionPane,
    pub layout: TerminalLayoutNode,
    pub size: TerminalSize,
    pub generation: u64,
    pub cancellation: CancellationToken,
    pub transient: bool,
}

impl RootView {
    /// First, register the stable generation identity and return to the unique generation to avoid
    /// parallel functions maintaining their own temporary session registries. The workbench
    /// acceptance only records status tags and operation identities when admission is denied,
    /// without outputting workspace content or changing the return path.
    ///
    /// @author kongweiguang
    pub(super) fn reserve_new_workspace_terminal_tab(
        &mut self,
        mut pane: WorkspaceSessionPane,
        title: String,
        size: TerminalSize,
        transient: bool,
        cx: &mut Context<RootView>,
    ) -> Result<WorkspaceTerminalReservation, SharedString> {
        if self.workspace_load_pending {
            return Err(crate::locale::text(
                "正在读取工作区，请稍后再创建终端。",
                "The workspace is still loading. Try creating a terminal again shortly.",
            ));
        }
        // The split pane candidates that have been abandoned and no longer exist are left with only
        // placeholder positions. They should be discarded precisely at this stage; otherwise, a
        // failure due to the absence of a resource receipt will permanently prevent new terminals
        // from connecting.
        self.discard_unresourced_failed_split_candidate(cx);
        let Some(controller) = self.workspace_controller.as_ref() else {
            return Err(crate::locale::text(
                "工作区处于只读恢复状态；请先解决配置问题或显式迁移后再创建终端。",
                "The workspace is in read-only recovery. Resolve or explicitly migrate it before creating a terminal.",
            ));
        };
        if controller.pending_resource_operation().is_some()
            || matches!(
                controller.persistence_state(),
                WorkspacePersistenceState::Conflict { .. }
                    | WorkspacePersistenceState::OutcomeUnknown { .. }
                    | WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. }
            )
        {
            #[cfg(feature = "right-rail-acceptance")]
            if std::env::var_os("KERMINAL_WORKBENCH_ACCEPTANCE").as_deref()
                == Some(std::ffi::OsStr::new("1"))
            {
                use std::io::Write as _;

                let (persistence, pending_resource) =
                    self.workbench_acceptance_workspace_admission_state();
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "workbench terminal creation admission rejected: persistence={persistence}, pending_resource={pending_resource:?}"
                );
            }
            return Err(crate::locale::text(
                "工作区有未完成的资源或保存冲突；请先处理后再创建终端。",
                "The workspace has a pending resource change or save conflict. Resolve it before creating a terminal.",
            ));
        }

        let tab_id = TabId::new();
        let pane_id = PaneId::new();
        pane.id = pane_id.clone();
        pane.title = title;
        let layout = self.services.workspace.new_terminal_layout(pane_id.clone());
        self.services
            .workspace
            .validate_layout(&layout)
            .map_err(|error| SharedString::from(error.public_message().to_owned()))?;
        self.workspace_runtime
            .register_pending_pane(tab_id.clone(), pane.clone())
            .map_err(|_| SharedString::from("终端 pane 身份已被占用。"))?;
        self.workspace_runtime
            .register_tab_layout(tab_id.clone(), layout.clone());
        let (generation, cancellation) = self.begin_workspace_restore(&pane_id);
        self.refresh_workspace_views(cx);
        Ok(WorkspaceTerminalReservation {
            tab_id,
            pane_id,
            pane,
            layout,
            size,
            generation,
            cancellation,
            transient,
        })
    }
}

/// When loading for the first time, persistent non-terminal tags are projected; the extension type
/// is handled by the window content host, without inferring terminal capabilities. This prevents
/// asynchronous recovery from overwriting explicit navigation during startup; resources remain
/// under the original TabId’s file recovery process, without creating sessions or guessing targets.
///
/// @author kongweiguang
fn initial_workspace_file_center_panel(
    initial_install: bool,
    pane_focus_intent_generation: u64,
    current_center_panel: CenterPanel,
    active_tab: Option<&WorkspaceSessionTab>,
) -> Option<CenterPanel> {
    if !initial_install
        || pane_focus_intent_generation != 0
        || current_center_panel != CenterPanel::Terminal
    {
        return None;
    }

    match active_tab? {
        WorkspaceSessionTab::SftpTransfer { .. } => Some(CenterPanel::Files),
        WorkspaceSessionTab::FileWorkspace { .. } | WorkspaceSessionTab::WorkspaceFile { .. } => {
            Some(CenterPanel::Editor)
        }
        WorkspaceSessionTab::Extension { .. } => Some(CenterPanel::Contributed),
        WorkspaceSessionTab::Terminal { .. } | WorkspaceSessionTab::Unsupported { .. } => None,
    }
}

/// A new typed reducer/runtime is created from the missing or already loaded documents. Invalid or unsupported versions remain read-only.
impl RootView {
    /// Retain the existing storage classification, and only create recovery states for valid v3
    /// versions. The recovery process for active files only starts after the active panel receives
    /// the actual canvas size. Existing central projection settings are retained. Explicit
    /// navigation during startup is prioritized; no additional file resources are created, nor are
    /// any targets redefined. Extended tags are only processed in the recovery callbacks of their
    /// respective windows. Unactivated tags remain in a pure data state.
    ///
    /// @author kongweiguang
    pub(super) fn install_workspace_load(
        &mut self,
        load: WorkspaceSessionLoad,
        cx: &mut Context<RootView>,
    ) {
        let previous_load = self.workspace_session_state.clone();
        self.workspace_session_error = None;
        self.workspace_session_state = Some(load.clone());

        let controller = match load {
            WorkspaceSessionLoad::Missing => WorkspaceController::from_missing(),
            WorkspaceSessionLoad::Loaded { document, revision } => {
                WorkspaceController::from_loaded(document, revision)
            }
            WorkspaceSessionLoad::Invalid { .. } | WorkspaceSessionLoad::Unsupported { .. } => {
                self.workspace_controller = None;
                self.workspace_runtime = WorkspaceRuntime::default();
                self.refresh_workspace_views(cx);
                return;
            }
        };

        let controller = match controller {
            Ok(controller) => controller,
            Err(error) => {
                self.workspace_controller = None;
                self.workspace_runtime = WorkspaceRuntime::default();
                self.workspace_session_error = Some(error.public_message().into());
                self.refresh_workspace_views(cx);
                return;
            }
        };
        let runtime = match WorkspaceRuntime::from_snapshot(controller.snapshot()) {
            Ok(runtime) => runtime,
            Err(_) => {
                self.workspace_controller = None;
                self.workspace_runtime = WorkspaceRuntime::default();
                self.workspace_session_error =
                    Some("工作区快照无法建立运行态；原文件未修改。".into());
                self.refresh_workspace_views(cx);
                return;
            }
        };

        if let Err(error) = self.install_workspace_file_snapshot(controller.snapshot()) {
            self.workspace_session_state = previous_load;
            self.workspace_session_error = Some(error.public_message().into());
            self.refresh_workspace_views(cx);
            return;
        }

        let restored_file_center_panel = controller
            .snapshot()
            .active_tab_id
            .as_ref()
            .and_then(|active_id| {
                controller
                    .snapshot()
                    .terminal_tabs
                    .iter()
                    .find(|tab| tab.id() == active_id)
            })
            .and_then(|tab| {
                initial_workspace_file_center_panel(
                    self.workspace_load_pending,
                    self.pane_focus_intent_generation,
                    self.center_panel,
                    Some(tab),
                )
            });

        self.workspace_controller = Some(controller);
        self.workspace_runtime = runtime;
        if let Some(panel) = restored_file_center_panel {
            self.center_panel = panel;
            if panel == CenterPanel::Files
                && let Some(tab_id) = self
                    .workspace_controller
                    .as_ref()
                    .and_then(|controller| controller.snapshot().active_tab_id.clone())
            {
                self.files_workspace_selection =
                    super::workspace_files::FilesWorkspaceSelection::TransferTab(tab_id);
            }
        }
        self.refresh_workspace_views(cx);

        // Only the first frame of the “Restoring” operation, which is displayed in the active tab, will be processed during restoration. The hidden pane remains in the “RestorePending” state, without any resource consumption.
        self.restore_active_plugin_tab(cx);
    }

    /// The intention of the existing pane focus is only submitted after the workspace is loaded for the first time, and the window is still under the control of the initial focus. No session is created, nor does a reconnection occur.
    ///
    /// Wait until the next frame to check the window and the Root state, so that any navigation, modal states, exits, or blurs that occur during the loading process naturally prevent automatic focusing.
    ///
    /// @author kongweiguang
    pub(super) fn request_startup_workspace_focus(
        &mut self,
        initial_install: bool,
        cx: &mut Context<RootView>,
    ) {
        if !initial_install {
            return;
        }
        let window_handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            let _ = cx.update_window(window_handle, move |_, window, _app| {
                window.on_next_frame(move |window, app| {
                    let _ = this.update(app, |root, cx| {
                        let focus = window.focused(cx);
                        let modal_open = root.connections_modal_is_active()
                            || root.connection_prompt_modal_open
                            || root.snippet_editor_modal_open
                            || root.root_confirmation_owner.is_some()
                            || root.split_target_picker.read(cx).is_open()
                            || window.has_active_prompt()
                            || root.pending_quit_intent.is_some()
                            || root.quit_ready_intent.is_some()
                            || root.host_shutdown_requested
                            || root.host_lifecycle != super::RootHostLifecycle::Running;
                        let gate = StartupWorkspaceFocusGate {
                            initial_install,
                            window_active: window.is_window_active(),
                            terminal_center: root.center_panel == super::CenterPanel::Terminal,
                            startup_focus_owned: root.pane_focus_intent_generation == 0
                                && focus
                                    .as_ref()
                                    .is_none_or(|focused| focused == &root.focus_handle),
                            modal_open,
                            focus_intent_pending: root.pending_pane_focus_intent.is_some(),
                        };
                        let target = root.workspace_controller.as_ref().and_then(|controller| {
                            let snapshot = controller.snapshot();
                            let active_tab_id = snapshot.active_tab_id.as_ref()?;
                            let active_tab = snapshot
                                .terminal_tabs
                                .iter()
                                .find(|tab| tab.id() == active_tab_id)?;
                            let WorkspaceSessionTab::Terminal { id, layout, .. } = active_tab
                            else {
                                return None;
                            };
                            startup_workspace_terminal_focus_target(
                                gate,
                                Some((id, layout)),
                                snapshot.focused_pane_id.as_ref(),
                            )
                        });
                        if let Some((tab_id, pane_id)) = target {
                            root.request_workspace_pane_focus(tab_id, pane_id, window, cx);
                        }
                    });
                });
            });
        })
        .detach();
    }

    /// The target is only resolved when the host cleanup has not been completed yet. The PTY size
    /// is read from the latest measurements after resolution, to avoid capturing the default grid
    /// of hidden panes. The first resolution of the Profile will advance the generation level; it
    /// is necessary to accurately transfer the existing focus intentions. Historical recoveries do
    /// not add or reconstruct focus requests. The acceptance probe markers are also only advanced
    /// with a completely matching fresh reservation generation; late ordinary recoveries cannot
    /// inherit them.
    ///
    /// @author kongweiguang
    pub(super) fn restore_workspace_pane(
        &mut self,
        tab_id: TabId,
        pane: WorkspaceSessionPane,
        cx: &mut Context<RootView>,
    ) {
        if self.host_shutdown_requested {
            return;
        }
        let pane_id = pane.id.clone();
        let is_registered = self
            .workspace_runtime
            .pane(&pane_id)
            .is_some_and(|runtime| runtime.tab_id == tab_id && runtime.persisted == pane);
        if !is_registered {
            return;
        }

        let reserved_generation = self
            .workspace_restore_generations
            .get(&pane_id)
            .copied()
            .filter(|generation| self.workspace_restore_is_current(&pane_id, *generation))
            .filter(|_| {
                self.workspace_controller
                    .as_ref()
                    .is_some_and(|controller| {
                        !controller
                            .snapshot()
                            .terminal_tabs
                            .iter()
                            .any(|tab| tab.id() == &tab_id)
                    })
            });
        #[cfg(feature = "acceptance-metrics")]
        let fresh_probe_reserved_generation = self
            .pending_fresh_terminal_probes
            .get(&pane_id)
            .copied()
            .filter(|pending_generation| {
                self.workspace_restore_generations.get(&pane_id) == Some(pending_generation)
            });
        let (generation, cancellation) = self.begin_workspace_restore(&pane_id);
        #[cfg(feature = "acceptance-metrics")]
        if let Some(reserved_generation) = fresh_probe_reserved_generation {
            // Profile resolution creates a new restore generation synchronously; transfer only the exact reservation marker.
            if self.pending_fresh_terminal_probes.get(&pane_id) == Some(&reserved_generation) {
                self.pending_fresh_terminal_probes
                    .insert(pane_id.clone(), generation);
            }
        }
        if let Some(reserved_generation) = reserved_generation {
            super::pane_input_runtime::advance_new_workspace_pane_focus_restore_generation(
                self.pending_pane_focus_intent.as_mut(),
                &tab_id,
                &pane_id,
                reserved_generation,
                generation,
            );
        }
        let services = self.services.clone();
        let executor = services.executor.clone();
        let resolve_cancellation = cancellation.clone();
        // The "Frozen Enable View" option captures the state of the view before it is delivered. During the recovery process, changes in the plugin’s status will not cause some of the panes to be recreated.
        let plugins = services.plugins.clone();

        cx.spawn(async move |this, cx| {
            let profiles = services.profiles.clone();
            let hosts = services.hosts.clone();
            let plugin_hosts = services.plugin_hosts.clone();
            let pane_for_task = pane.clone();
            let resolved = executor
                .run(move |application_cancellation| async move {
                    let resolve =
                        resolve_cancellation.run_until_cancelled(resolve_workspace_open_target(
                            &profiles,
                            hosts.as_ref(),
                            plugin_hosts.as_ref(),
                            &plugins,
                            &pane_for_task,
                            &resolve_cancellation,
                        ));
                    Ok::<_, AppError>(
                        match application_cancellation.run_until_cancelled(resolve).await {
                            Some(Some(result)) => result,
                            Some(None) | None => Err((
                                WorkspaceRestoreFailure::Cancelled,
                                AppError::cancelled("工作区目标解析已取消"),
                            )),
                        },
                    )
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if !root.workspace_restore_is_current(&pane_id, generation) {
                    root.complete_pending_workspace_close_after_restore_ack(&pane_id, cx);
                    return;
                }
                // The parsing has not been created yet. After stopping, only the current receipt will be marked as canceled, and no further steps will be taken to create resources.
                let resolved = if root.host_shutdown_requested && matches!(&resolved, Ok(Ok(_))) {
                    Ok(Err((
                        WorkspaceRestoreFailure::Cancelled,
                        AppError::cancelled("应用已提交收尾，工作区目标不再启动"),
                    )))
                } else {
                    resolved
                };
                match resolved {
                    Ok(Ok((kind, runtime_target))) => {
                        if root
                            .workspace_runtime
                            .set_restore_target(&pane_id, runtime_target.clone())
                            .is_err()
                        {
                            root.mark_workspace_pane_restore_failed(
                                &pane_id,
                                generation,
                                WorkspaceRestoreFailure::ResourceFailure,
                                Some(runtime_target),
                                "pane 恢复状态已变化".into(),
                                cx,
                            );
                            return;
                        }
                        let Some(initial_size) = root
                            .workspace_runtime
                            .pane(&pane_id)
                            .map(|runtime| runtime.size)
                        else {
                            return;
                        };
                        if let Err(error) = root.open_workspace_terminal_pane(
                            super::terminal_open::WorkspaceTerminalOpenRequest {
                                tab_id,
                                pane_id: pane_id.clone(),
                                kind,
                                size: initial_size,
                                lease: None,
                                transient: false,
                                generation,
                                cancellation: cancellation.clone(),
                            },
                            cx,
                        ) {
                            let restore_target = root
                                .workspace_runtime
                                .pane(&pane_id)
                                .and_then(|runtime| runtime.target.clone());
                            root.mark_workspace_pane_restore_failed(
                                &pane_id,
                                generation,
                                WorkspaceRestoreFailure::ResourceFailure,
                                restore_target,
                                error,
                                cx,
                            );
                        }
                    }
                    Ok(Err((failure, error))) => {
                        root.mark_workspace_pane_restore_failed(
                            &pane_id,
                            generation,
                            failure,
                            None,
                            error.public_message().to_owned().into(),
                            cx,
                        );
                    }
                    Err(error) => {
                        root.mark_workspace_pane_restore_failed(
                            &pane_id,
                            generation,
                            workspace_restore_failure_for_code(error.public_code()),
                            None,
                            error.public_message().to_owned().into(),
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    /// Reuse the central workspace's projection judgment for determining tab visibility; the leaf
    /// panes of the split layout share tab states, without automatically guessing which pane is
    /// active. This judgment can also be used for terminal input binding and startup. The
    /// background restoration should not create hidden writers simply because the session is ready.
    ///
    /// @author kongweiguang
    pub(super) fn workspace_tab_is_visible(&self, tab_id: &TabId) -> bool {
        self.center_panel == CenterPanel::Terminal
            && self
                .workspace_controller
                .as_ref()
                .and_then(|controller| controller.snapshot().active_tab_id.as_ref())
                == Some(tab_id)
    }

    /// When returning to the central area, the panes in the current recursive layout are read again; only the actual visible group of terminals is refreshed.
    ///
    /// @author kongweiguang
    pub(super) fn request_visible_workspace_snapshots(&mut self, cx: &mut Context<RootView>) {
        if self.center_panel != CenterPanel::Terminal {
            return;
        }
        let Some((tab_id, pane_ids)) = self.workspace_controller.as_ref().and_then(|controller| {
            let snapshot = controller.snapshot();
            let tab_id = snapshot.active_tab_id.clone()?;
            let tab = snapshot
                .terminal_tabs
                .iter()
                .find(|tab| tab.id() == &tab_id)?;
            Some((tab_id, tab.terminal_layout()?.pane_ids()))
        }) else {
            return;
        };

        for pane_id in pane_ids {
            if !self.workspace_runtime.snapshot_needs_refresh(&pane_id) {
                continue;
            }
            self.request_workspace_pane_snapshot(tab_id.clone(), pane_id, cx);
        }
    }

    /// Read the current viewport of the specified pane; retain the dirty state when the binding is
    /// not yet installed. The offset will be read again by the installation callback, but no write
    /// operation will be performed. Retain the old frames during reconnection. If there are already
    /// merge signals, read the data once to avoid missing frames during the merge lifecycle and
    /// when the new prompt output occurs. After hiding, only the results that are delayed are
    /// marked as pending refresh, and they cannot consume the first chance for reconnection when
    /// returning data. Only valid snapshots after topology changes such as size failures or
    /// main/spare screens are rechecked and searched. The copy mode can only resume cross-viewport
    /// operations after confirming that the snapshot is of the same generation.
    ///
    /// @author kongweiguang
    pub(super) fn request_workspace_pane_snapshot(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        cx: &mut Context<RootView>,
    ) {
        let binding = self
            .workspace_runtime
            .pane(&pane_id)
            .and_then(|pane| pane.session_id.as_ref())
            .and_then(|session_id| self.terminal_view_bindings.get(session_id))
            .cloned();
        if !self
            .workspace_runtime
            .prepare_bound_snapshot(&tab_id, &pane_id, binding.as_ref())
        {
            return;
        }
        let Some(binding) = binding else {
            return;
        };
        if !self.workspace_tab_is_visible(&tab_id) {
            let _ = self.workspace_runtime.defer_snapshot(&pane_id);
            return;
        }
        let (session_id, token, request) = match self.workspace_runtime.begin_snapshot(&pane_id) {
            Ok(Some(request)) => request,
            Ok(None) => return,
            Err(_) => return,
        };
        // Freeze the water level before spawning: If further ACKs are selected after this process begins, the updated confirmation cannot be revoked.
        let selection_target = super::terminal_tools_runtime::selection_reconcile_target(
            self,
            self.workspace_tools.get(&session_id),
            &session_id,
            cx,
        );
        #[cfg(feature = "acceptance-metrics")]
        crate::acceptance_metrics::terminal_echo_probe_registry().record_phase_for_session(
            binding.session_id.as_str(),
            binding.session_generation,
            crate::acceptance_metrics::TerminalEchoPhase::SnapshotRequested,
            None,
        );
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let callback_binding = binding.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move {
                    let status = sessions.zmodem_status(binding.clone()).await;
                    let snapshot = sessions.render_snapshot_ui(binding, request).await;
                    Ok((snapshot, status))
                })
                .await;
            let (result, zmodem_status) = match result {
                Ok((snapshot, status)) => (snapshot, status.ok()),
                Err(error) => (Err(error), None),
            };
            #[cfg(feature = "acceptance-metrics")]
            if let Ok(snapshot) = &result {
                crate::acceptance_metrics::terminal_echo_probe_registry().record_phase_for_session(
                    callback_binding.session_id.as_str(),
                    callback_binding.session_generation,
                    crate::acceptance_metrics::TerminalEchoPhase::SnapshotReturned,
                    Some(snapshot.revision),
                );
            }
            let _ = this.update(cx, |root, cx| match result {
                Ok(snapshot) => {
                    if !root.workspace_tab_is_visible(&tab_id) {
                        let _ = root.workspace_runtime.finish_snapshot_request(
                            &pane_id,
                            &session_id,
                            token,
                            false,
                            false,
                        );
                        return;
                    }
                    #[cfg(feature = "acceptance-metrics")]
                    let snapshot_revision = snapshot.revision;
                    let changes_grid_topology =
                        root.workspace_runtime.pane(&pane_id).is_some_and(|pane| {
                            pane.snapshot.as_ref().is_none_or(|current| {
                                current.size != snapshot.size
                                    || current.grid_epoch != snapshot.grid_epoch
                            })
                        });
                    let snapshot_has_selection = snapshot.selection.is_some();
                    let accepted = root
                        .workspace_runtime
                        .accept_snapshot(&pane_id, &session_id, token, snapshot)
                        .unwrap_or(false);
                    #[cfg(feature = "acceptance-metrics")]
                    crate::acceptance_metrics::terminal_echo_probe_registry()
                        .record_phase_for_session(
                            callback_binding.session_id.as_str(),
                            callback_binding.session_generation,
                            if accepted {
                                crate::acceptance_metrics::TerminalEchoPhase::SnapshotAccepted
                            } else {
                                crate::acceptance_metrics::TerminalEchoPhase::SnapshotRejected
                            },
                            Some(snapshot_revision),
                        );
                    let follow_up = root
                        .workspace_runtime
                        .finish_snapshot_request(&pane_id, &session_id, token, accepted, true)
                        .unwrap_or(false);
                    if accepted {
                        let binding_is_current =
                            root.terminal_view_bindings.get(&session_id) == Some(&callback_binding);
                        if binding_is_current {
                            root.resume_keyboard_copy_after_snapshot(&callback_binding, cx);
                        }
                        if binding_is_current
                            && let Some(status) = zmodem_status
                            && let Some(id) =
                                root.zmodem_ui.update(callback_binding.clone(), status)
                        {
                            root.schedule_zmodem_finished_dismiss(callback_binding.clone(), id, cx);
                        }
                        super::terminal_tools_runtime::reconcile_confirmed_selection_after_snapshot(
                            root,
                            selection_target.as_ref(),
                            binding_is_current,
                            snapshot_has_selection,
                            cx,
                        );
                        root.sync_workspace_pane_snapshot_effects(
                            &tab_id,
                            &pane_id,
                            &session_id,
                            cx,
                        );
                        root.refresh_workspace_views(cx);
                        if changes_grid_topology {
                            root.refresh_open_terminal_search_for_view_revision(&session_id, cx);
                        }
                    }
                    if follow_up {
                        root.request_workspace_pane_snapshot(tab_id.clone(), pane_id.clone(), cx);
                    }
                }
                Err(_) if !root.workspace_tab_is_visible(&tab_id) => {
                    let _ = root.workspace_runtime.finish_snapshot_request(
                        &pane_id,
                        &session_id,
                        token,
                        false,
                        false,
                    );
                }
                Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
                    let follow_up = root
                        .workspace_runtime
                        .finish_snapshot_request(&pane_id, &session_id, token, false, true)
                        .unwrap_or(false);
                    if follow_up {
                        root.request_workspace_pane_snapshot(tab_id.clone(), pane_id.clone(), cx);
                    }
                }
                Err(error) => {
                    let recoverable_conflict = should_recover_snapshot_conflict(
                        error.public_code(),
                        root.workspace_runtime
                            .pane(&pane_id)
                            .is_some_and(|pane| pane.last_snapshot_error),
                    );
                    if !root
                        .workspace_runtime
                        .mark_snapshot_failed(&pane_id, &session_id, token)
                        .unwrap_or(false)
                    {
                        return;
                    }
                    let binding_replaced = root
                        .terminal_view_bindings
                        .get(&session_id)
                        .is_some_and(|current| {
                            current.session_id == callback_binding.session_id
                                && current.owner == callback_binding.owner
                                && current.session_generation != callback_binding.session_generation
                        });
                    let follow_up = root
                        .workspace_runtime
                        .finish_snapshot_request(
                            &pane_id,
                            &session_id,
                            token,
                            false,
                            binding_replaced,
                        )
                        .unwrap_or(false);
                    if follow_up {
                        root.request_workspace_pane_snapshot(tab_id.clone(), pane_id.clone(), cx);
                    } else if recoverable_conflict {
                        // The first race condition arises from the switch between different lifecycle states. Rebind the system silently, without causing any user-side CAS race conditions.
                        root.request_snapshot_binding_reconcile(
                            tab_id.clone(),
                            pane_id.clone(),
                            session_id.clone(),
                            cx,
                        );
                        root.refresh_workspace_views(cx);
                    } else {
                        root.status = Some(error.public_message().into());
                        root.refresh_workspace_views(cx);
                    }
                }
            });
        })
        .detach();
    }

    /// After the first frame of the resource is ready, the entire workspace is synchronized. The
    /// temporary container on this machine uses an exact running state identity for verification
    /// through UI snapshots. After that, it will still be removed by CAS projection. The activation
    /// decision is determined by the caller based on the baseline provided at creation time. The
    /// target and title of the split pane belong to the pane itself; the shared tab metadata does
    /// not participate in determining the sub-pane identity. If the hard synchronization of a new
    /// tab fails, it will be transferred to the existing orphan tab for retry by the owner. Delayed
    /// resource operations are still held by the original pane.
    ///
    /// @author kongweiguang
    pub(super) fn persist_ready_workspace_pane(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        activate_new_tab: bool,
        cleanup_new_tab_on_sync_failure: bool,
        cx: &mut Context<RootView>,
    ) {
        if self.workspace_controller.is_none() {
            self.status = Some(crate::locale::text(
                "终端已就绪，但工作区处于只读恢复状态；资源仍由运行态保留。",
                "The terminal is ready, but the workspace is in read-only recovery; the runtime still owns the resource.",
            ));
            self.refresh_workspace_views(cx);
            cx.notify();
            return;
        }

        let Some(runtime_pane) = self.workspace_runtime.pane(pane_id) else {
            self.status = Some(crate::locale::text(
                "终端已启动，但没有对应的工作区 pane 运行态。",
                "The terminal started without a matching workspace pane runtime.",
            ));
            self.refresh_workspace_views(cx);
            cx.notify();
            return;
        };
        let Some(layout) = self.workspace_runtime.tab_layout(tab_id).cloned() else {
            self.status = Some(crate::locale::text(
                "终端已启动，但工作区完整布局缺失。",
                "The terminal started, but its complete workspace layout is missing.",
            ));
            self.refresh_workspace_views(cx);
            cx.notify();
            return;
        };
        let pane = runtime_pane.persisted.clone();
        let Some(session_id) = runtime_pane.session_id.clone() else {
            self.status = Some(crate::locale::text(
                "终端尚未绑定到就绪会话。",
                "The terminal is not bound to a ready session yet.",
            ));
            self.refresh_workspace_views(cx);
            cx.notify();
            return;
        };
        let runtime_is_ready = &runtime_pane.tab_id == tab_id
            && &pane.id == pane_id
            && runtime_pane.phase == RuntimePanePhase::Ready
            && runtime_pane.session_id.as_ref() == Some(&session_id)
            && runtime_pane.target.is_some()
            && runtime_pane
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.session_id == session_id);
        if !runtime_is_ready
            || !layout.contains_pane(pane_id)
            || self.services.workspace.validate_layout(&layout).is_err()
        {
            self.status = Some(crate::locale::text(
                "终端 pane 尚未完成资源接入或布局校验。",
                "The terminal pane has not completed resource installation or layout validation.",
            ));
            self.refresh_workspace_views(cx);
            cx.notify();
            return;
        }

        // The local container does not have a persistent WorkspaceTargetRef. It only borrows the
        // existing pane owner process when both the transient and complete Container targets match
        // the persistent container ID during runtime. No recoverable local shell target is created
        // in this process.
        let transient_local_container_id = if runtime_pane.transient
            && pane.mode == WorkspacePaneMode::Container
            && pane.target.is_none()
            && pane.remote_host_id.is_none()
        {
            runtime_pane
                .target
                .as_ref()
                .and_then(|target| match target {
                    SessionTarget::Container(container)
                        if container.host_id.is_none()
                            && pane.container_id.as_deref()
                                == Some(container.container_id.as_str()) =>
                    {
                        Some(container.container_id.clone())
                    }
                    _ => None,
                })
        } else {
            None
        };

        let workspace_tab = WorkspaceSessionTab::Terminal {
            id: tab_id.clone(),
            tab_group_id: None,
            title: pane.title.clone(),
            machine_id: pane.machine_id.clone(),
            layout: layout.clone(),
        };
        let sync_result = {
            let Some(controller) = self.workspace_controller.as_mut() else {
                self.status = Some(crate::locale::text(
                    "工作区状态已变化；终端资源仍由运行态保留。",
                    "The workspace state changed; the runtime still owns the terminal resource.",
                ));
                self.refresh_workspace_views(cx);
                cx.notify();
                return;
            };
            let mut snapshot = controller.snapshot().clone();
            let existing_tab = snapshot
                .terminal_tabs
                .iter()
                .find(|existing| existing.id() == tab_id)
                .cloned();
            let existing_pane = snapshot
                .terminal_panes
                .iter()
                .find(|existing| &existing.id == pane_id)
                .cloned();
            match (existing_tab, existing_pane) {
                (Some(existing_tab), Some(existing_pane))
                    if ready_workspace_pane_matches_snapshot(
                        tab_id,
                        pane_id,
                        &pane,
                        &existing_tab,
                        &existing_pane,
                        &layout,
                    ) =>
                {
                    Ok(WorkspaceControllerEffect::Unchanged)
                }
                (Some(_), _) | (_, Some(_)) => Err(AppError::conflict(
                    "工作区中已存在不同内容的标签或分屏 ID。",
                )),
                (None, None) => {
                    let active_tab_before_insert = snapshot.active_tab_id.clone();
                    snapshot.terminal_tabs.push(workspace_tab);
                    snapshot.terminal_panes.push(pane.clone());
                    let selected_tab_id = activate_new_tab
                        .then(|| tab_id.clone())
                        .or(active_tab_before_insert)
                        .filter(|active_id| {
                            snapshot
                                .terminal_tabs
                                .iter()
                                .any(|candidate| candidate.id() == active_id)
                        })
                        .or_else(|| Some(tab_id.clone()));
                    snapshot.active_tab_id = selected_tab_id.clone();
                    if selected_tab_id.as_ref() == Some(tab_id) {
                        snapshot.focused_pane_id = Some(pane.id.clone());
                        snapshot.selected_machine_id = Some(pane.machine_id.clone());
                    } else {
                        let active_layout = selected_tab_id.as_ref().and_then(|active_id| {
                            snapshot
                                .terminal_tabs
                                .iter()
                                .find(|candidate| candidate.id() == active_id)
                                .and_then(WorkspaceSessionTab::terminal_layout)
                        });
                        if !snapshot.focused_pane_id.as_ref().is_some_and(|focused| {
                            active_layout.is_some_and(|layout| layout.contains_pane(focused))
                        }) {
                            snapshot.focused_pane_id = None;
                        }
                    }
                    if let Some(container_id) = transient_local_container_id.as_deref() {
                        controller.synchronize_snapshot_for_transient_local_container(
                            snapshot,
                            tab_id,
                            pane_id,
                            container_id,
                        )
                    } else {
                        controller.synchronize_snapshot(snapshot)
                    }
                }
            }
        };
        let should_persist = matches!(&sync_result, Ok(WorkspaceControllerEffect::Changed { .. }));
        match sync_result {
            Ok(WorkspaceControllerEffect::Changed { .. }) => {
                if activate_new_tab {
                    self.cancel_visible_transfer_preparation(cx);
                    self.center_panel = super::CenterPanel::Terminal;
                }
                self.refresh_workspace_views(cx);
            }
            Ok(WorkspaceControllerEffect::Unchanged) => {
                self.refresh_workspace_views(cx);
            }
            Ok(WorkspaceControllerEffect::ResourceOperation(_)) => {
                self.status = Some(crate::locale::text(
                    "工作区正在处理其它资源变更；终端资源已保留，待变更完成后再同步。",
                    "The workspace is processing another resource change. The terminal remains owned by the runtime until synchronization can continue.",
                ));
                self.refresh_workspace_views(cx);
            }
            Err(error) => {
                if cleanup_new_tab_on_sync_failure {
                    let failure_status = crate::locale::text(
                        format!(
                            "终端未能写入工作区：{}。正在回收本次会话。",
                            error.public_message()
                        ),
                        format!(
                            "The terminal could not be written to the workspace: {}. Its session is being closed.",
                            error.public_message()
                        ),
                    );
                    match self.workspace_runtime.move_ready_pane_to_orphan_cleanup(
                        pane_id,
                        crate::locale::text(
                            "工作区写入失败，等待关闭确认。",
                            "Workspace persistence failed; waiting for close confirmation.",
                        ),
                    ) {
                        Ok(session_id) => {
                            self.handle_workspace_orphan_cleanup_event(
                                super::workspace_orphan_cleanup::WorkspaceOrphanCleanupEvent::Retry(
                                    session_id,
                                ),
                                cx,
                            );
                            self.status = Some(failure_status);
                        }
                        Err(_) => {
                            self.status = Some(crate::locale::text(
                                format!(
                                    "{} 会话资源仍由运行态保留，未能安全启动自动回收。",
                                    error.public_message()
                                ),
                                format!(
                                    "{} The session remains runtime-owned; automatic cleanup could not safely start.",
                                    error.public_message()
                                ),
                            ));
                        }
                    }
                } else {
                    self.status = Some(error.public_message().into());
                }
                self.refresh_workspace_views(cx);
            }
        }
        if should_persist && self.services.workspace_sessions.is_some() {
            self.persist_workspace_snapshot(cx);
        }
        self.refresh_proxy_panel(cx);
        cx.notify();
    }
}

/// Determine whether the pane in the restored tab is still a precise snapshot member bound to the current running state.
///
/// The same terminal tab can contain split panes of different hosts. Therefore, the tab-level title
/// and machine_id cannot be used to determine the sub-panes. Here, the pane is retained for
/// persistent comparison, and the tab identity, complete layout, and member relationships are
/// verified.
///
/// @author kongweiguang
fn ready_workspace_pane_matches_snapshot(
    tab_id: &TabId,
    pane_id: &PaneId,
    pane: &WorkspaceSessionPane,
    existing_tab: &WorkspaceSessionTab,
    existing_pane: &WorkspaceSessionPane,
    layout: &TerminalLayoutNode,
) -> bool {
    pane.id == *pane_id
        && existing_pane == pane
        && matches!(
            existing_tab,
            WorkspaceSessionTab::Terminal {
                id: existing_tab_id,
                layout: existing_layout,
                ..
            } if existing_tab_id == tab_id
                && existing_layout == layout
                && existing_layout.contains_pane(pane_id)
        )
}

/// Record the failure to synchronize target resolution or Root open; published panes will be retained for retrying, while unpublished new tabs will be rolled back precisely.
impl RootView {
    /// The current failure still updates the pane/controller accounts; no errors are reported after cleanup. During the suspension period, the original errors of the host will not be overwritten.
    ///
    /// @author kongweiguang
    fn mark_workspace_pane_restore_failed(
        &mut self,
        pane_id: &PaneId,
        generation: u64,
        failure: WorkspaceRestoreFailure,
        target: Option<SessionTarget>,
        message: SharedString,
        cx: &mut Context<RootView>,
    ) {
        if !self.workspace_restore_is_current(pane_id, generation) {
            return;
        }
        let visible_message = record_workspace_restore_failure(
            &mut self.workspace_runtime,
            self.workspace_controller.as_mut(),
            pane_id,
            failure,
            target,
            message,
        );
        if self.host_shutdown_requested {
            cx.notify();
        } else {
            self.status = Some(visible_message);
            let tab_id = self
                .workspace_runtime
                .pane(pane_id)
                .map(|pane| pane.tab_id.clone());
            let rolled_back = tab_id.as_ref().is_some_and(|tab_id| {
                self.rollback_unpublished_terminal_creation(tab_id, pane_id, generation)
            });
            if rolled_back {
                self.refresh_workspace_views(cx);
                cx.notify();
            } else {
                self.finish_workspace_restore(pane_id, generation, cx);
            }
        }
    }
}

/// Separate the process of recording recovery receipts from those related to the actual operation state and the controller. Also, ensure that whether ordinary errors are displayed or not is not affected by this process. Resources cannot be skipped during the suspension period.
///
/// Recovery failed. After marking it as `RestoreFailed`, the system will eventually write
/// `visible_message` into the corresponding pane’s running state at `status`. This prevents
/// multiple panes from experiencing simultaneous recovery failures, ensuring that only a general
/// failure message is displayed for each pane.
///
/// @author kongweiguang
fn record_workspace_restore_failure(
    runtime: &mut WorkspaceRuntime,
    mut controller: Option<&mut WorkspaceController>,
    pane_id: &PaneId,
    failure: WorkspaceRestoreFailure,
    target: Option<SessionTarget>,
    message: SharedString,
) -> SharedString {
    let mut visible_message = message;
    if let Some(target) = target
        && runtime.set_restore_target(pane_id, target).is_err()
    {
        visible_message = SharedString::from(format!(
            "{} {}",
            visible_message,
            crate::locale::text(
                "原连接目标无法保留供重试。",
                "The original target could not be retained for retry.",
            )
        ));
    }
    let restore_marked = if runtime.mark_restore_failed(pane_id).is_err() {
        visible_message = SharedString::from(format!(
            "{} {}",
            visible_message,
            crate::locale::text(
                "pane 状态已变化，恢复失败未能写入运行态。",
                "The pane changed state before the restore failure could be recorded.",
            )
        ));
        false
    } else {
        true
    };
    if let Some(controller) = controller.as_deref_mut()
        && let Some(tab_id) = runtime.pane(pane_id).map(|pane| pane.tab_id.clone())
    {
        // If pre-processing tasks such as target resolution fail, the split pane operation should
        // also be terminated. Only when there is an exact match between pane/tab names will the
        // data be written back. Failure in normal recovery operations will not affect other
        // resource operations.
        controller.fail_pending_create_pane(&tab_id, pane_id, failure);
    }
    if let Some(controller) = controller
        && let Err(error) = controller
            .record_restore_result(WorkspaceRestoreItemId::Pane(pane_id.clone()), Err(failure))
    {
        visible_message =
            SharedString::from(format!("{} {}", visible_message, error.public_message()));
    }
    if restore_marked {
        let _ = runtime.set_status(pane_id, Some(visible_message.clone()));
    }
    visible_message
}

/// Compress application errors into stable failure categories for the workspace recovery state
/// machine; cancel the retention of retryable semantics. Use the same mapping for both recovery and
/// restoration paths to avoid confusion in understanding error codes and failure categories.
///
/// @author kongweiguang
pub(super) fn workspace_restore_failure_for_code(code: PublicErrorCode) -> WorkspaceRestoreFailure {
    if code == PublicErrorCode::Cancelled {
        WorkspaceRestoreFailure::Cancelled
    } else {
        WorkspaceRestoreFailure::ResourceFailure
    }
}

/// Map the frozen pane target to a unique terminal opening policy, while maintaining the actual
/// connection target in a running state. The plugin-host calls `host.open` again through
/// `plugin_hosts`, without restoring credentials from persistent documents.
///
/// @author kongweiguang
async fn resolve_workspace_open_target(
    profiles: &ProfileService,
    hosts: Option<&HostManagementService>,
    plugin_hosts: Option<&PluginHostService>,
    plugins: &PluginRegistry,
    pane: &WorkspaceSessionPane,
    cancel: &CancellationToken,
) -> Result<(WorkspaceTerminalOpenKind, SessionTarget), (WorkspaceRestoreFailure, AppError)> {
    if pane.mode == WorkspacePaneMode::Preview {
        return Err((
            WorkspaceRestoreFailure::UnavailableTarget(
                WorkspaceTargetUnavailableReason::UnknownKind,
            ),
            AppError::unsupported("预览 pane 不能恢复为交互式终端"),
        ));
    }

    if let Some(WorkspaceTargetRef::DockerContainer {
        host_id,
        container_id,
        runtime,
        workdir,
        ..
    }) = pane.target.as_ref()
    {
        if pane.tmux_binding.is_some() {
            return Err((
                WorkspaceRestoreFailure::UnavailableTarget(
                    WorkspaceTargetUnavailableReason::UnknownKind,
                ),
                AppError::unsupported("容器终端不能恢复为 tmux attach"),
            ));
        }
        // The container exec is executed through the SSH session. Before restoration, it is
        // necessary to reject the request based on the type of frozen host and tool view. This
        // prevents the remote resources from being re-enabled solely based on the saved container
        // target after disabling. Closing/reclaiming local container sessions does not affect this
        // process.
        container_restore_gate(
            frozen_host_type_enabled(plugins, "ssh"),
            frozen_tool_enabled(plugins, "containers"),
        )?;
        let runtime = match runtime {
            WorkspaceContainerRuntime::Docker => ContainerRuntime::Docker,
            WorkspaceContainerRuntime::Podman => ContainerRuntime::Podman,
        };
        let command = container_exec_command(pane, workdir.as_deref()).map_err(|error| {
            (
                workspace_restore_failure_for_code(error.public_code()),
                error,
            )
        })?;
        let target = ContainerTarget {
            host_id: Some(host_id.clone()),
            runtime,
            container_id: container_id.clone(),
        };
        let runtime_target = SessionTarget::Container(ContainerSessionTarget {
            host_id: Some(host_id.clone()),
            runtime,
            container_id: container_id.clone(),
            command: command.iter().map(OsString::from).collect(),
        });
        return Ok((
            WorkspaceTerminalOpenKind::ContainerExec { target, command },
            runtime_target,
        ));
    }

    let target = resolve_workspace_target(profiles, hosts, plugin_hosts, pane, cancel).await?;
    if let Some(binding) = pane.tmux_binding.as_ref() {
        // The attach operation will only be reopened if the tmux tool is enabled. The local target
        // does not trigger any SSH gate operations, and the remote target is still managed by
        // resolve_workspace_target. If disabled, the original tags and states will be retained for
        // retrying when the feature is re-enabled.
        tmux_restore_gate(frozen_tool_enabled(plugins, "tmux"))?;
        let (host_id, profile_id) = match pane.target.as_ref() {
            Some(WorkspaceTargetRef::Local { profile_id }) => (
                None,
                profile_id.as_ref().or(pane.profile_id.as_ref()).cloned(),
            ),
            Some(WorkspaceTargetRef::Ssh { host_id }) => (Some(host_id.clone()), None),
            _ => {
                return Err((
                    WorkspaceRestoreFailure::UnavailableTarget(
                        WorkspaceTargetUnavailableReason::UnknownKind,
                    ),
                    AppError::unsupported("tmux 只能附加到已保存的本地或 SSH 目标"),
                ));
            }
        };
        let tmux_target = TmuxTarget {
            host_id,
            profile_id,
            socket_name: binding.socket_name.clone(),
            socket_path: binding.socket_path.clone(),
            tmux_path: None,
        };
        if !tmux_binding_matches_target(pane, binding, &tmux_target) {
            return Err((
                WorkspaceRestoreFailure::UnavailableTarget(
                    WorkspaceTargetUnavailableReason::Malformed,
                ),
                AppError::invalid("tmux 工作区绑定与终端目标不一致"),
            ));
        }
        return Ok((
            WorkspaceTerminalOpenKind::TmuxAttach {
                target: tmux_target,
                session_id: binding.session_id.clone(),
            },
            target,
        ));
    }

    Ok((WorkspaceTerminalOpenKind::Direct(target.clone()), target))
}

/// Match the target based on the profile/host/socket fields as defined in v3. Avoid treating legitimate identifiers containing `|` as separators.
///
/// `target_ref` is the old external identifier that needs to be retained as it is; the target identity is represented by the structured fields of the “panel” and “binding”.
fn tmux_binding_matches_target(
    pane: &WorkspaceSessionPane,
    binding: &WorkspaceTmuxBinding,
    target: &TmuxTarget,
) -> bool {
    if target.validate().is_err() {
        return false;
    }
    let base_matches = match pane.target.as_ref() {
        Some(WorkspaceTargetRef::Local { profile_id }) => {
            target.host_id.is_none()
                && target.profile_id.as_deref()
                    == profile_id.as_deref().or(pane.profile_id.as_deref())
        }
        Some(WorkspaceTargetRef::Ssh { host_id }) => {
            target.host_id.as_ref() == Some(host_id) && target.profile_id.is_none()
        }
        _ => false,
    };
    base_matches
        && binding.socket_name.as_deref() == target.socket_name.as_deref()
        && binding.socket_path.as_deref() == target.socket_path.as_deref()
}

/// The container is executed by assembling the argv from the workspace. The workdir is represented using POSIX single quotes.
fn container_exec_command(
    pane: &WorkspaceSessionPane,
    workdir: Option<&str>,
) -> AppResult<Vec<String>> {
    let mut command = pane
        .shell
        .iter()
        .chain(pane.args.iter().flatten())
        .cloned()
        .collect::<Vec<_>>();
    if let Some(workdir) = workdir {
        let command_line = if command.is_empty() {
            "exec sh".to_owned()
        } else {
            let quoted = command
                .iter()
                .map(|part| shell_quote(part))
                .collect::<Vec<_>>()
                .join(" ");
            format!("exec {quoted}")
        };
        command = vec![
            "sh".to_owned(),
            "-lc".to_owned(),
            format!("cd -- {} && {command_line}", shell_quote(workdir)),
        ];
    }
    if command.is_empty() {
        command.push("sh".to_owned());
    }
    if command
        .iter()
        .any(|argument| argument.chars().any(char::is_control))
    {
        return Err(AppError::invalid("容器启动参数包含控制字符"));
    }
    Ok(command)
}

/// When the protocol is disabled, the recovery targets are classified as currently unavailable categories; the original tags, layout, and persistent materials are still retained by the workspace.
///
/// To distinguish this issue from “host missing”, it’s important to avoid misinterpreting the plugin being disabled as a result of configuration deletion. The caller will still be presented with the same error message indicating failure.
///
/// @author kongweiguang
pub(in crate::root) fn workspace_protocol_disabled(
    protocol: RemoteProtocol,
) -> (WorkspaceRestoreFailure, AppError) {
    let message = match protocol {
        RemoteProtocol::Ssh => "工作区 SSH 协议已禁用，原标签和状态仍保留",
        RemoteProtocol::Sftp => "工作区 SFTP 协议已禁用，原标签和状态仍保留",
        RemoteProtocol::Telnet => "工作区 Telnet 协议已禁用，原标签和状态仍保留",
        RemoteProtocol::Serial => "工作区 Serial 协议已禁用，原标签和状态仍保留",
        RemoteProtocol::Rdp => "工作区 RDP 协议已禁用，原标签和状态仍保留",
    };
    (
        WorkspaceRestoreFailure::UnavailableTarget(WorkspaceTargetUnavailableReason::UnknownKind),
        AppError::unsupported(message),
    )
}

/// When the plugin unit is disabled, it still uses the “unavailable” category for classification. The original tags and status remain unchanged. Once enabled again, the system can attempt to achieve the same goals as before.
///
/// Reuse the same failure mapping mechanism to prevent false reports of container/TMux termination or start-ups, which might lead to the assumption that the target configuration has been deleted.
///
/// @author kongweiguang
pub(in crate::root) fn workspace_unit_disabled(
    message: &'static str,
) -> (WorkspaceRestoreFailure, AppError) {
    (
        WorkspaceRestoreFailure::UnavailableTarget(WorkspaceTargetUnavailableReason::UnknownKind),
        AppError::unsupported(message),
    )
}

/// The "Frozen Host Type" option can be used for querying. Host types that are not registered represent independent interfaces or lightweight tests that do not have a corresponding directory. Such cases will follow the original authorization rules.
///
/// The production combination root always injects a complete, built-in statement. Therefore, any rejection after disabling depends solely on the actual frozen state of the object.
///
/// @author kongweiguang
fn frozen_host_type_enabled(plugins: &PluginRegistry, configuration_type: &str) -> bool {
    plugins.host_types().is_empty() || plugins.host_type_enabled(configuration_type)
}

/// The freezing mechanism is enabled for querying purposes. Tools that are not registered represent independent interfaces or lightweight tests that have not been incorporated into the catalog. In such cases, the original authorization rules still apply.
///
/// The production combination root always injects a complete built-in statement. The container/tmux gate only reads the actual tool enablement status.
///
/// @author kongweiguang
fn frozen_tool_enabled(plugins: &PluginRegistry, tool_id: &str) -> bool {
    plugins.tools().is_empty() || plugins.tool_enabled(tool_id)
}

/// For container recovery to occur, both SSH and the containers need to be enabled simultaneously. First, check SSH to determine whether there is a real issue with transmission capabilities.
///
/// Only new sessions, re-opened sessions, and restored sessions are intercepted. The closure and reclaim of existing local container sessions do not go through the target resolution process.
///
/// @author kongweiguang
fn container_restore_gate(
    ssh_enabled: bool,
    containers_enabled: bool,
) -> Result<(), (WorkspaceRestoreFailure, AppError)> {
    if !ssh_enabled {
        return Err(workspace_unit_disabled(
            "工作区 SSH 协议已禁用，原标签和状态仍保留",
        ));
    }
    if !containers_enabled {
        return Err(workspace_unit_disabled(
            "工作区容器能力已禁用，原标签和状态仍保留",
        ));
    }
    Ok(())
}

/// The tmux binding only resumes when the tmux session is active; the remote SSH gatekeeping is still handled by the target resolution, so there’s no need to repeat it here.
///
/// @author kongweiguang
fn tmux_restore_gate(tmux_enabled: bool) -> Result<(), (WorkspaceRestoreFailure, AppError)> {
    if tmux_enabled {
        Ok(())
    } else {
        Err(workspace_unit_disabled(
            "工作区 tmux 能力已禁用，原标签和状态仍保留",
        ))
    }
}

/// It only blocks recovery when the freeze view is explicitly disabled. Tests without plugin services will follow the original behavior for offline hosts.
fn ensure_workspace_protocol_enabled(
    hosts: Option<&HostManagementService>,
    protocol: RemoteProtocol,
) -> Result<(), (WorkspaceRestoreFailure, AppError)> {
    if hosts.is_some_and(|hosts| !hosts.protocol_enabled(protocol)) {
        Err(workspace_protocol_disabled(protocol))
    } else {
        Ok(())
    }
}

/// Explicit local reference resolution relies on the independent local host. Only targets without
/// references can use the default profile, to avoid modifying already saved hosts due to template
/// changes. In case of a missing host, a recoverable failure scenario is provided; other default
/// targets cannot be switched silently. Plugin-managed targets must go through the `host.open`
/// process again.
///
/// @author kongweiguang
async fn resolve_workspace_target(
    profiles: &ProfileService,
    hosts: Option<&HostManagementService>,
    plugin_hosts: Option<&PluginHostService>,
    pane: &WorkspaceSessionPane,
    cancel: &CancellationToken,
) -> Result<SessionTarget, (WorkspaceRestoreFailure, AppError)> {
    let Some(target_ref) = pane.target.as_ref() else {
        return Err((
            WorkspaceRestoreFailure::MissingTarget,
            AppError::not_found("工作区终端目标"),
        ));
    };
    match target_ref {
        WorkspaceTargetRef::Unavailable { reason, .. } => Err((
            WorkspaceRestoreFailure::UnavailableTarget(*reason),
            AppError::unsupported("工作区保存的终端目标当前不可恢复"),
        )),
        WorkspaceTargetRef::Local { profile_id } => {
            let profile_id = profile_id.as_deref().or(pane.profile_id.as_deref());
            let mut target = if let Some(profile_id) = profile_id {
                let host_id =
                    kerminal_domain::identity::HostId::parse(profile_id).map_err(|_| {
                        (
                            WorkspaceRestoreFailure::MissingTarget,
                            AppError::invalid("本地 Profile ID 无效"),
                        )
                    })?;
                hosts
                    .ok_or_else(|| {
                        (
                            WorkspaceRestoreFailure::MissingTarget,
                            AppError::unsupported("本地主机目录服务尚未配置"),
                        )
                    })?
                    .local_session_target(&host_id, cancel)
                    .await
                    .map_err(|error| {
                        (
                            workspace_restore_failure_for_code(error.public_code()),
                            error,
                        )
                    })?
                    .ok_or_else(|| {
                        (
                            WorkspaceRestoreFailure::MissingTarget,
                            AppError::not_found("工作区引用的本地主机"),
                        )
                    })?
            } else if let Some(shell) = pane.shell.as_deref() {
                local_target_from_pane(pane, shell).map_err(|error| {
                    (
                        workspace_restore_failure_for_code(error.public_code()),
                        error,
                    )
                })?
            } else {
                profiles
                    .default_local_session_target()
                    .await
                    .map_err(|error| {
                        (
                            workspace_restore_failure_for_code(error.public_code()),
                            error,
                        )
                    })?
            };
            if let Some(working_directory) = pane.current_cwd.as_ref().or(pane.cwd.as_ref()) {
                target.working_directory = Some(PathBuf::from(working_directory));
            }
            Ok(SessionTarget::Local(target))
        }
        WorkspaceTargetRef::Ssh { host_id } => {
            ensure_workspace_protocol_enabled(hosts, RemoteProtocol::Ssh)?;
            Ok(SessionTarget::Ssh(SshSessionTarget {
                host_id: host_id.clone(),
                working_directory: pane
                    .current_cwd
                    .as_ref()
                    .or(pane.cwd.as_ref())
                    .map(PathBuf::from),
                command: pane.remote_command.clone().map(SshInitialCommand::Shell),
            }))
        }
        WorkspaceTargetRef::Telnet { host_id } => {
            ensure_workspace_protocol_enabled(hosts, RemoteProtocol::Telnet)?;
            let host = load_workspace_host(hosts, host_id).await?;
            if host.protocol != RemoteProtocol::Telnet {
                return Err((
                    WorkspaceRestoreFailure::UnavailableTarget(
                        WorkspaceTargetUnavailableReason::UnknownKind,
                    ),
                    AppError::invalid("工作区 Telnet 目标与主机协议不匹配"),
                ));
            }
            Ok(SessionTarget::Telnet(TelnetSessionTarget {
                host: host.endpoint.host,
                port: host.endpoint.port,
            }))
        }
        WorkspaceTargetRef::Serial { host_id } => {
            ensure_workspace_protocol_enabled(hosts, RemoteProtocol::Serial)?;
            let host = load_workspace_host(hosts, host_id).await?;
            if host.protocol != RemoteProtocol::Serial {
                return Err((
                    WorkspaceRestoreFailure::UnavailableTarget(
                        WorkspaceTargetUnavailableReason::UnknownKind,
                    ),
                    AppError::invalid("工作区 Serial 目标与主机协议不匹配"),
                ));
            }
            let serial = host.serial.ok_or_else(|| {
                (
                    WorkspaceRestoreFailure::MissingTarget,
                    AppError::not_found("工作区引用的串口配置"),
                )
            })?;
            Ok(SessionTarget::Serial(serial))
        }
        WorkspaceTargetRef::PluginHost { host_id } => {
            resolve_workspace_plugin_host_target(plugin_hosts, host_id, cancel).await
        }
        WorkspaceTargetRef::DockerContainer { .. } => Err((
            WorkspaceRestoreFailure::UnavailableTarget(
                WorkspaceTargetUnavailableReason::UnknownKind,
            ),
            AppError::unsupported("容器终端必须通过容器 exec 用例恢复"),
        )),
    }
}

/// When the cold start recovery plugin manages the host, it re-calls `PluginHostService::open` to
/// obtain the running intention. Credentials are not read from or cached in the disk snapshot. At
/// the same time, the failed mapping is handled by canceling and disabling the corresponding
/// states.
///
/// @author kongweiguang
async fn resolve_workspace_plugin_host_target(
    plugin_hosts: Option<&PluginHostService>,
    host_id: &kerminal_domain::identity::HostId,
    cancel: &CancellationToken,
) -> Result<SessionTarget, (WorkspaceRestoreFailure, AppError)> {
    let Some(plugin_hosts) = plugin_hosts else {
        return Err((
            WorkspaceRestoreFailure::MissingTarget,
            AppError::unsupported("插件主机提供方不可用"),
        ));
    };
    let intent = plugin_hosts
        .open(host_id, cancel.clone())
        .await
        .map_err(|error| {
            (
                workspace_restore_failure_for_code(error.public_code()),
                error,
            )
        })?;
    match intent {
        PluginHostOpenIntent::Terminal(target) => Ok(target),
        _ => Err((
            WorkspaceRestoreFailure::UnavailableTarget(
                WorkspaceTargetUnavailableReason::UnknownKind,
            ),
            AppError::unsupported("该插件主机打开方式不能恢复为终端"),
        )),
    }
}

/// Read connection configurations precisely based on HostId. If no connection services or entries are found, other hosts will not be scanned/selected for consideration.
async fn load_workspace_host(
    hosts: Option<&HostManagementService>,
    host_id: &kerminal_domain::identity::HostId,
) -> Result<
    kerminal_application::connections::management::ManagedHost,
    (WorkspaceRestoreFailure, AppError),
> {
    let Some(hosts) = hosts else {
        return Err((
            WorkspaceRestoreFailure::MissingTarget,
            AppError::unsupported("主机目录服务尚未配置"),
        ));
    };
    hosts
        .load_host(host_id)
        .await
        .map_err(|error| {
            (
                workspace_restore_failure_for_code(error.public_code()),
                error,
            )
        })?
        .ok_or_else(|| {
            (
                WorkspaceRestoreFailure::MissingTarget,
                AppError::not_found("工作区引用的主机"),
            )
        })
}

/// Only when there is a local target but no profile references, will the full startup parameters from the v3 panel be used for reconstruction.
fn local_target_from_pane(
    pane: &WorkspaceSessionPane,
    shell: &str,
) -> AppResult<LocalSessionTarget> {
    let program = OsString::from(shell);
    let args = pane
        .args
        .as_ref()
        .into_iter()
        .flatten()
        .map(OsString::from)
        .collect();
    let environment = pane
        .env
        .as_ref()
        .map(|values| {
            values
                .iter()
                .map(|(key, value)| (OsString::from(key), OsString::from(value)))
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    let working_directory = pane
        .current_cwd
        .as_ref()
        .or(pane.cwd.as_ref())
        .map(PathBuf::from);
    Ok(LocalSessionTarget {
        program,
        args,
        working_directory,
        environment,
    })
}

/// Treat the input as a POSIX shell quote parameter, to prevent the container’s working directory from becoming an executable shell script.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The focus is only restored when loading for the first time, and the foreground terminal is still controlled by the Root screen. This does not mean that the restore pane itself automatically takes over the focus.
///
/// If there are already user navigations, modal states, or other specific panes active during sampling, no new startup requests will be generated. Subsequent acknowledgments will still be verified based on the currently active focus intention.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct StartupWorkspaceFocusGate {
    pub(super) initial_install: bool,
    pub(super) window_active: bool,
    pub(super) terminal_center: bool,
    pub(super) startup_focus_owned: bool,
    pub(super) modal_open: bool,
    pub(super) focus_intent_pending: bool,
}

/// Combine the admission process with the specific target of the active terminal into a pure decision-making process. The subsequent handover will still be completed by the existing binding/focus intention ACK mechanism.
///
/// `active_terminal` is only obtained through the verification by the Terminal variant for the active tab after loading. If the focus of the missing pane is explicitly activated, the layout will revert to the first pane of that layout.
///
/// @author kongweiguang
pub(super) fn startup_workspace_terminal_focus_target(
    gate: StartupWorkspaceFocusGate,
    active_terminal: Option<(&TabId, &TerminalLayoutNode)>,
    focused_pane: Option<&PaneId>,
) -> Option<(TabId, PaneId)> {
    if !gate.initial_install
        || !gate.window_active
        || !gate.terminal_center
        || !gate.startup_focus_owned
        || gate.modal_open
        || gate.focus_intent_pending
    {
        return None;
    }

    let (tab_id, layout) = active_terminal?;
    let pane_id = focused_pane
        .cloned()
        .filter(|pane_id| layout.contains_pane(pane_id))
        .or_else(|| layout.pane_ids().into_iter().next())?;
    Some((tab_id.clone(), pane_id))
}

/// The first snapshot with a race condition is considered an internal race condition during the lifecycle transition. It will be silently re-bound once more. If there is already a failed lock, the real error will still be reported.
///
/// This way, the temporary reconnection of the old generation won’t cause any user notifications, and persistent failures won’t be permanently resolved.
///
/// @author kongweiguang
fn should_recover_snapshot_conflict(
    error_code: PublicErrorCode,
    last_snapshot_error: bool,
) -> bool {
    error_code == PublicErrorCode::Conflict && !last_snapshot_error
}

#[cfg(test)]
#[path = "../../tests/unit/root_workspace_sessions.rs"]
mod tests;
