//! Root owns per-Tab broadcast policy and connects the shared toolbar to existing session services.
//!
//! @author kongweiguang

use std::collections::{BTreeSet, HashMap};

use gpui_kit::{AnyElement, AppContext as _, Context, Entity, IntoElement, Subscription, Window};
use kerminal_application::{
    commands::{BroadcastDeliveryResult, BroadcastSessionBinding},
    sessions::UiSessionBinding,
    workspace::{WorkspaceSessionSnapshot, WorkspaceSessionTab},
};
use kerminal_domain::{
    commands::{BroadcastAnalysis, BroadcastTarget, CommandHistoryTarget},
    identity::{PaneId, TabId},
    sessions::{SessionOwner, SessionTarget},
    workspace::TerminalLayoutNode,
};
use tokio_util::sync::CancellationToken;

use crate::{
    features::{
        workspace_broadcast::{
            PaneBroadcastProjection, WorkspaceBroadcastBar, WorkspaceBroadcastBarEvent,
            WorkspaceBroadcastBarProjection, WorkspaceBroadcastDeliveryProjection,
            WorkspaceBroadcastTargetMode, WorkspaceBroadcastTargetProjection,
            broadcast_draft_error,
        },
        workspace_panes::WorkspacePaneEvent,
    },
    root::{CenterPanel, RootView, terminal_tool_actions},
};

/// The shared toolbar only holds the interaction status of each tab and does not possess any information related to sessions beyond the visible UI panes.
pub(super) struct WorkspaceBroadcastRuntime {
    pub(super) bar: Entity<WorkspaceBroadcastBar>,
    _bar_subscription: Subscription,
    tabs: HashMap<TabId, WorkspaceBroadcastTabState>,
    last_active_tab_id: Option<TabId>,
    next_request_id: u64,
    sync_validation: Option<PendingSyncValidation>,
    active_command: Option<ActiveWorkspaceCommand>,
}

struct WorkspaceBroadcastTabState {
    mode: WorkspaceBroadcastTargetMode,
    custom_panes: BTreeSet<PaneId>,
    draft: String,
    bar_visible: bool,
    previous_view_pane_count: usize,
    sync_enabled: bool,
    status: Option<String>,
    status_is_error: bool,
    command_request_id: Option<u64>,
    last_result: Option<WorkspaceBroadcastResult>,
}

#[derive(Clone)]
struct FrozenBroadcastRequest {
    tab_id: TabId,
    command: String,
    draft_snapshot: String,
    targets: Vec<BroadcastTarget>,
    ui_bindings: Vec<UiSessionBinding>,
    api_bindings: Vec<BroadcastSessionBinding>,
}

#[derive(Clone)]
struct WorkspaceBroadcastResult {
    request: FrozenBroadcastRequest,
    deliveries: Vec<BroadcastDeliveryResult>,
}

struct PendingSyncValidation {
    generation: u64,
    tab_id: TabId,
    bindings: Vec<UiSessionBinding>,
    cancellation: CancellationToken,
}

struct ActiveWorkspaceCommand {
    request_id: u64,
    tab_id: TabId,
    cancellation: CancellationToken,
    request: FrozenBroadcastRequest,
}

impl WorkspaceBroadcastTabState {
    /// By default, all items are selected to automatically include the new split pane. When users make changes to their selections, they will revert back to a fixed set of selected items.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            mode: WorkspaceBroadcastTargetMode::All,
            custom_panes: BTreeSet::new(),
            draft: String::new(),
            bar_visible: true,
            previous_view_pane_count: 0,
            sync_enabled: false,
            status: None,
            status_is_error: false,
            command_request_id: None,
            last_result: None,
        }
    }

    /// The temporary operation status is stored separately from the receipt sent back, thereby avoiding any conflicts with synchronization notifications or input validation processes. This ensures that the results can still be traced back.
    ///
    /// @author kongweiguang
    fn set_status(&mut self, message: impl Into<String>, is_error: bool) {
        self.status = Some(message.into());
        self.status_is_error = is_error;
    }

    /// If the temporary status is cleared, the receipt will still be retained. However, the effectiveness of this receipt will only resume at the next actual transmission attempt.
    ///
    /// @author kongweiguang
    fn clear_status(&mut self) {
        self.status = None;
        self.status_is_error = false;
    }

    /// When a new transmission starts, the generation of atomic update requests is updated, and old receipts are cleared to avoid confusion between late results or edited states during the current transmission.
    ///
    /// @author kongweiguang
    fn begin_command(&mut self, request_id: u64, progress: &str) {
        self.command_request_id = Some(request_id);
        self.last_result = None;
        self.set_status(progress, false);
    }

    /// For cases where the text exceeds the allowed limit, the original text will be retained for further editing. After legal editing is completed, any minor errors may need to be corrected. However, the previous submission results will still be kept available for users to review.
    ///
    /// @author kongweiguang
    fn replace_draft(&mut self, draft: String, progress: Option<&str>) {
        self.draft = draft;
        self.clear_status();
        if let Some(error) = broadcast_draft_error(&self.draft) {
            self.set_status(error.to_string(), true);
        } else if let Some(progress) = progress {
            self.set_status(progress, false);
        }
    }
}

/// Even if the outer layer execution fails, the frozen target will still be retained. An empty reply indicates unknown results, and the edited status cannot remove it.
///
/// @author kongweiguang
fn finish_workspace_broadcast_error(
    state: &mut WorkspaceBroadcastTabState,
    request: FrozenBroadcastRequest,
    message: &str,
) {
    state.last_result = Some(WorkspaceBroadcastResult {
        request,
        deliveries: Vec::new(),
    });
    state.set_status(message, true);
}

impl WorkspaceBroadcastResult {
    /// The receipt status is determined based on the target set at the time of sending. Missing, duplicate, or invalid receipts cannot be claimed as successfully processed.
    ///
    /// @author kongweiguang
    fn summary(&self) -> Option<String> {
        let mut sent = 0;
        let mut attempted_failed = 0;
        let mut not_sent = 0;
        let mut receipt_unconfirmed = 0;
        let mut history_unconfirmed = 0;
        for target in &self.request.targets {
            let Some(delivery) = unique_broadcast_delivery(target, &self.deliveries) else {
                receipt_unconfirmed += 1;
                continue;
            };
            if delivery.sent {
                sent += 1;
            } else if delivery.attempted {
                attempted_failed += 1;
            } else {
                not_sent += 1;
            }
            if delivery.history_error_code.is_some() {
                history_unconfirmed += 1;
            }
        }
        receipt_unconfirmed += self
            .deliveries
            .iter()
            .filter(|delivery| {
                !self
                    .request
                    .targets
                    .iter()
                    .any(|target| target.pane_id == delivery.pane_id)
            })
            .count();
        let all_sent = result_all_targets_sent(&self.request.targets, &self.deliveries);
        if all_sent && history_unconfirmed == 0 && receipt_unconfirmed == 0 {
            return None;
        }

        Some(
            crate::locale::text(
                format!(
                    "已发送 {sent}/{}；结果未知或失败 {attempted_failed}，未发送 {not_sent}，回执未确认 {receipt_unconfirmed}，历史记录未确认 {history_unconfirmed}。",
                    self.request.targets.len()
                ),
                format!(
                    "Sent {sent}/{}; {attempted_failed} outcomes failed or are unknown, {not_sent} were not sent, {receipt_unconfirmed} delivery receipts were unconfirmed, and {history_unconfirmed} history records were not confirmed.",
                    self.request.targets.len()
                ),
            )
            .to_string(),
        )
    }
}

impl PendingSyncValidation {
    /// The cancellation of the verification process also terminates the progress feedback for the corresponding tab. The late receipt will no longer be responsible for updating the user’s status.
    ///
    /// @author kongweiguang
    fn cancel(self, state: Option<&mut WorkspaceBroadcastTabState>) {
        self.cancellation.cancel();
        if let Some(state) = state {
            state.sync_enabled = false;
            state.set_status("同步按键已关闭。", false);
        }
    }
}

impl RootView {
    /// All group emails and unconfirmed receipts still belong to the original tab. Synchronized input or ongoing deliveries cannot be implicitly stopped across windows.
    ///
    /// @author kongweiguang
    pub(super) fn window_transfer_broadcast_blocked(&self, tab_id: &TabId) -> bool {
        self.workspace_broadcast
            .tabs
            .get(tab_id)
            .is_some_and(|state| {
                !state.draft.is_empty()
                    || state.sync_enabled
                    || state.command_request_id.is_some()
                    || state
                        .last_result
                        .as_ref()
                        .and_then(WorkspaceBroadcastResult::summary)
                        .is_some()
            })
            || self
                .workspace_broadcast
                .sync_validation
                .as_ref()
                .is_some_and(|pending| &pending.tab_id == tab_id)
            || self
                .workspace_broadcast
                .active_command
                .as_ref()
                .is_some_and(|active| &active.tab_id == tab_id)
    }

    /// Create input entities within the actual GPUI window. This prevents issues where the InputState is constructed in the background, which could result in invalid focus and IME states.
    ///
    /// @author kongweiguang
    pub(super) fn init_workspace_broadcast(
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> WorkspaceBroadcastRuntime {
        let bar = cx.new(|cx| WorkspaceBroadcastBar::new(window, cx));
        let subscription = cx.subscribe_in(&bar, window, |root, _, event, window, cx| {
            root.handle_workspace_broadcast_bar_event(event.clone(), window, cx);
        });
        WorkspaceBroadcastRuntime {
            bar,
            _bar_subscription: subscription,
            tabs: HashMap::new(),
            last_active_tab_id: None,
            next_request_id: 0,
            sync_validation: None,
            active_command: None,
        }
    }

    /// Only those input bindings that remain in the “Ready” state within the same tab, and whose owner/version have not changed, will be returned.
    ///
    /// @author kongweiguang
    pub(super) fn workspace_broadcast_input_binding(
        &self,
        tab_id: &TabId,
        pane_id: &PaneId,
    ) -> Option<UiSessionBinding> {
        let pane = self.workspace_runtime.pane(pane_id)?;
        if pane.tab_id != *tab_id || pane.phase != super::workspace_runtime::RuntimePanePhase::Ready
        {
            return None;
        }
        let session_id = pane.session_id.as_ref()?;
        let registration = self.pane_input_handlers.get(session_id)?;
        let binding = &registration.binding;
        (binding.session_id == *session_id
            && binding.owner
                == (SessionOwner::Ui {
                    tab_id: tab_id.clone(),
                    pane_id: pane_id.clone(),
                }))
        .then(|| binding.clone())
    }

    /// The header only receives session projections; it does not infer the session identity or operational status on its own.
    ///
    /// @author kongweiguang
    pub(super) fn workspace_broadcast_header_projection(
        &self,
        tab_id: &TabId,
        pane_id: &PaneId,
        view_pane_count: usize,
        focused_pane_id: Option<&PaneId>,
        input_enabled: bool,
    ) -> PaneBroadcastProjection {
        let Some(state) = self.workspace_broadcast.tabs.get(tab_id) else {
            return PaneBroadcastProjection {
                visible: false,
                enabled: input_enabled,
                ..PaneBroadcastProjection::default()
            };
        };
        let selected = match state.mode {
            WorkspaceBroadcastTargetMode::All => input_enabled,
            WorkspaceBroadcastTargetMode::Current => {
                input_enabled && focused_pane_id == Some(pane_id)
            }
            WorkspaceBroadcastTargetMode::Custom => state.custom_panes.contains(pane_id),
        };
        PaneBroadcastProjection {
            visible: view_pane_count >= 2 && state.bar_visible,
            selected,
            enabled: input_enabled,
        }
    }

    /// Synchronize the display and lifecycle according to the selected layout. No additional repainting will occur if the state remains unchanged.
    ///
    /// @author kongweiguang
    pub(super) fn reconcile_workspace_broadcast(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let snapshot = self
            .workspace_controller
            .as_ref()
            .map(|controller| controller.snapshot().clone());
        let Some(snapshot) = snapshot else {
            self.stop_workspace_broadcast_for_lifecycle("工作区不可用，已停止同步输入。");
            return;
        };
        let pending_split = self.pending_workspace_split_preview(cx);
        let mut view_counts = HashMap::new();
        let mut view_panes_by_tab = HashMap::new();
        let mut live_terminal_tabs = BTreeSet::new();
        for tab in &snapshot.terminal_tabs {
            let WorkspaceSessionTab::Terminal { id, layout, .. } = tab else {
                continue;
            };
            live_terminal_tabs.insert(id.clone());
            if let Some((view_layout, _, _)) = Self::workspace_render_layout_projection(
                &snapshot,
                id,
                layout,
                pending_split.as_ref(),
            ) {
                let pane_ids = view_layout.pane_ids();
                view_counts.insert(id.clone(), pane_ids.len());
                view_panes_by_tab.insert(id.clone(), pane_ids);
            }
        }
        let active_tab = (self.center_panel == CenterPanel::Terminal)
            .then(|| snapshot.active_tab_id.clone())
            .flatten()
            .filter(|tab_id| live_terminal_tabs.contains(tab_id));

        let switched = self.workspace_broadcast.last_active_tab_id != active_tab;
        if switched {
            if self.broadcast_session_ids.is_some() || self.pending_broadcast_generation.is_some() {
                let _ = self.stop_broadcast();
            }
            self.cancel_pending_sync_validation();
            let previous_active_tab_id = self.workspace_broadcast.last_active_tab_id.clone();
            self.cancel_active_workspace_command_for_tab(
                previous_active_tab_id.as_ref(),
                "切换工作区标签后已停止后续群发目标。",
            );
            self.workspace_broadcast.last_active_tab_id = active_tab.clone();
        }

        self.workspace_broadcast
            .tabs
            .retain(|tab_id, _| live_terminal_tabs.contains(tab_id));
        for tab_id in live_terminal_tabs {
            let pane_ids = view_panes_by_tab.remove(&tab_id).unwrap_or_default();
            let state = self
                .workspace_broadcast
                .tabs
                .entry(tab_id)
                .or_insert_with(WorkspaceBroadcastTabState::default);
            reconcile_workspace_broadcast_tab_state(state, &pane_ids);
        }

        let invalid_sync_validation = self
            .workspace_broadcast
            .sync_validation
            .as_ref()
            .is_some_and(|pending| {
                let bar_visible = self
                    .workspace_broadcast
                    .tabs
                    .get(&pending.tab_id)
                    .is_some_and(|state| state.bar_visible)
                    && view_counts
                        .get(&pending.tab_id)
                        .copied()
                        .unwrap_or_default()
                        >= 2;
                let bindings_current = self
                    .workspace_broadcast_committed_bindings(&pending.tab_id, &snapshot)
                    .is_some_and(|selected| {
                        workspace_broadcast_bindings_match_selection(&pending.bindings, &selected)
                    });
                should_cancel_pending_sync_validation(
                    active_tab.as_ref(),
                    &pending.tab_id,
                    bar_visible,
                    bindings_current,
                )
            });
        if invalid_sync_validation {
            let pending_generation = self
                .workspace_broadcast
                .sync_validation
                .as_ref()
                .map(|pending| pending.generation);
            if let Some(generation) = pending_generation {
                self.reject_pending_workspace_broadcast_sync(
                    generation,
                    "同步栏、目标或连接已变化，未开启同步按键。",
                );
            }
        }

        let invalid_command_tab = self
            .workspace_broadcast
            .active_command
            .as_ref()
            .filter(|active| {
                !active.cancellation.is_cancelled()
                    && should_cancel_active_workspace_command(
                        active_tab.as_ref(),
                        &active.tab_id,
                        self.workspace_broadcast
                            .tabs
                            .get(&active.tab_id)
                            .is_some_and(|state| {
                                state.bar_visible
                                    && view_counts.get(&active.tab_id).copied().unwrap_or_default()
                                        >= 2
                            }),
                        self.workspace_broadcast_request_bindings_are_current(&active.request),
                    )
            })
            .map(|active| active.tab_id.clone());
        if let Some(tab_id) = invalid_command_tab {
            self.cancel_active_workspace_command_for_tab(
                Some(&tab_id),
                "群发目标连接或 pane 已变化；已停止后续发送。",
            );
        }

        if let Some(tab_id) = active_tab.as_ref()
            && self.broadcast_session_ids.is_some()
            && !self.workspace_broadcast_targets_are_current(tab_id, &snapshot)
        {
            self.stop_workspace_broadcast_for_lifecycle(
                "群发目标连接或选择已变化，同步输入已停止。",
            );
            if let Some(state) = self.workspace_broadcast.tabs.get_mut(tab_id) {
                state.set_status("群发目标连接或选择已变化，同步输入已停止。", true);
            }
        }
        self.sync_bar_projection(&snapshot, active_tab.as_ref(), _window, cx);
    }

    /// Before the first rendering, the candidate layout is reused to determine whether the toolbar should be displayed or hidden. This ensures that the space occupied by the layout is already accounted for during measurement.
    ///
    /// @author kongweiguang
    fn workspace_broadcast_view_layout(
        &self,
        snapshot: &WorkspaceSessionSnapshot,
        tab_id: &TabId,
        cx: &Context<Self>,
    ) -> Option<(TerminalLayoutNode, PaneId)> {
        let tab = snapshot
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == tab_id)?;
        let WorkspaceSessionTab::Terminal { layout, .. } = tab else {
            return None;
        };
        let pending_split = self.pending_workspace_split_preview(cx);
        let (layout, focused, _) = Self::workspace_render_layout_projection(
            snapshot,
            tab_id,
            layout,
            pending_split.as_ref(),
        )?;
        Some((layout, focused))
    }

    /// The shared toolbar is rendered only above the candidate split pane layout in the current terminal tab.
    ///
    /// @author kongweiguang
    pub(super) fn render_workspace_broadcast_bar(
        &mut self,
        tab_id: &TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let snapshot = self.workspace_controller.as_ref()?.snapshot().clone();
        if snapshot.active_tab_id.as_ref() != Some(tab_id)
            || self.center_panel != CenterPanel::Terminal
        {
            return None;
        }
        let (layout, _) = self.workspace_broadcast_view_layout(&snapshot, tab_id, cx)?;
        if layout.pane_ids().len() < 2 {
            return None;
        }
        let state = self.workspace_broadcast.tabs.get(tab_id)?;
        if !state.bar_visible {
            return None;
        }
        let projection = self.bar_projection(tab_id, &layout, cx);
        self.workspace_broadcast.bar.update(cx, |bar, cx| {
            bar.set_projection(projection, window, cx);
        });
        Some(self.workspace_broadcast.bar.clone().into_any_element())
    }

    /// The page header and menu share the same target collection; the toolbar automatically displays with multiple split panes, while the page header entrance is only responsible for handling command input.
    ///
    /// @author kongweiguang
    pub(super) fn handle_workspace_broadcast_header_event(
        &mut self,
        tab_id: &TabId,
        event: WorkspacePaneEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            WorkspacePaneEvent::ToggleBroadcastTarget { pane_id } => {
                self.toggle_workspace_broadcast_target(tab_id, &pane_id, cx);
            }
            WorkspacePaneEvent::ShowBroadcast { pane_id } => {
                let can_reopen = self.workspace_runtime.pane(&pane_id).is_some_and(|pane| {
                    pane.tab_id == *tab_id
                        && pane.phase == super::workspace_runtime::RuntimePanePhase::Ready
                }) && self.workspace_controller.as_ref().is_some_and(
                    |controller| {
                        self.workspace_broadcast_view_layout(controller.snapshot(), tab_id, cx)
                            .is_some_and(|(layout, _)| {
                                layout.pane_ids().contains(&pane_id) && layout.pane_ids().len() >= 2
                            })
                    },
                );
                if can_reopen && let Some(state) = self.workspace_broadcast.tabs.get_mut(tab_id) {
                    state.bar_visible = true;
                    state.clear_status();
                }
                let is_active = can_reopen
                    && self
                        .workspace_controller
                        .as_ref()
                        .is_some_and(|controller| {
                            controller.snapshot().active_tab_id.as_ref() == Some(tab_id)
                        });
                if is_active {
                    self.workspace_broadcast.bar.update(cx, |bar, cx| {
                        bar.focus_draft(window, cx);
                    });
                }
                cx.notify();
            }
            _ => {}
        }
    }

    /// Sync the “Stop” tool panel with the queue failures, so that it is displayed on the toolbar. This prevents the need to call “Root Stop” again, thereby avoiding any recursive operations.
    ///
    /// @author kongweiguang
    pub(super) fn on_root_broadcast_stopped(&mut self) {
        self.cancel_pending_sync_validation();
        for state in self.workspace_broadcast.tabs.values_mut() {
            state.sync_enabled = false;
        }
    }

    /// The menu and header share the same selected items, which are precisely bound together. Any unexpected errors or temporary issues will be displayed separately.
    ///
    /// @author kongweiguang
    fn bar_projection(
        &self,
        tab_id: &TabId,
        layout: &TerminalLayoutNode,
        cx: &Context<Self>,
    ) -> WorkspaceBroadcastBarProjection {
        let Some(state) = self.workspace_broadcast.tabs.get(tab_id) else {
            return WorkspaceBroadcastBarProjection::default();
        };
        let selected = self.selected_workspace_pane_ids(tab_id, layout, None);
        let focused = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.snapshot().focused_pane_id.as_ref());
        let targets = layout
            .pane_ids()
            .into_iter()
            .map(|pane_id| {
                let enabled = self
                    .workspace_broadcast_input_binding(tab_id, &pane_id)
                    .is_some();
                let pane = self.workspace_runtime.pane(&pane_id);
                let protocol = pane
                    .and_then(|pane| pane.target.as_ref())
                    .map_or("", |target| match target {
                        SessionTarget::Local(_) => "LOCAL",
                        SessionTarget::Ssh(_) => "SSH",
                        SessionTarget::Telnet(_) => "TELNET",
                        SessionTarget::Serial(_) => "SERIAL",
                        SessionTarget::Container(_) => "CONTAINER",
                    });
                WorkspaceBroadcastTargetProjection {
                    title: self.workspace_pane_title(&pane_id, cx).to_string(),
                    detail: pane
                        .and_then(|pane| pane.current_working_directory.as_deref())
                        .unwrap_or_default()
                        .to_owned(),
                    protocol: protocol.to_owned(),
                    selected: enabled && selected.contains(&pane_id),
                    enabled,
                    current: focused == Some(&pane_id),
                    pane_id,
                }
            })
            .collect::<Vec<_>>();
        let selected_count = targets.iter().filter(|target| target.selected).count();
        WorkspaceBroadcastBarProjection {
            tab_id: Some(tab_id.clone()),
            pane_count: layout.pane_ids().len(),
            selected_count,
            mode: state.mode,
            targets,
            draft: state.draft.clone(),
            sync_enabled: state.sync_enabled,
            command_pending: self
                .workspace_broadcast
                .active_command
                .as_ref()
                .is_some_and(|active| active.tab_id == *tab_id),
            execution_busy: self.workspace_broadcast.active_command.is_some(),
            result_summary: state
                .last_result
                .as_ref()
                .and_then(WorkspaceBroadcastResult::summary),
            result_details: state
                .last_result
                .as_ref()
                .map(result_delivery_details)
                .unwrap_or_default(),
            status: state.status.clone(),
            status_is_error: state.status_is_error,
        }
    }

    /// The selection mode is parsed into a stable pane ID; the title is used only for display purposes, and does not serve as a valid identity.
    fn selected_workspace_pane_ids(
        &self,
        tab_id: &TabId,
        layout: &TerminalLayoutNode,
        focused_override: Option<&PaneId>,
    ) -> Vec<PaneId> {
        let Some(state) = self.workspace_broadcast.tabs.get(tab_id) else {
            return Vec::new();
        };
        let focused = focused_override.or_else(|| {
            self.workspace_controller
                .as_ref()
                .and_then(|controller| controller.snapshot().focused_pane_id.as_ref())
        });
        select_workspace_broadcast_panes(
            state.mode,
            &state.custom_panes,
            &layout.pane_ids(),
            focused,
        )
    }

    /// Both the menu and header areas only freeze the currently selectable items. The candidate list will not be added unexpectedly once everything is ready.
    ///
    /// @author kongweiguang
    fn toggle_workspace_broadcast_target(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        cx: &mut Context<Self>,
    ) {
        let Some((layout, focused)) = self.workspace_controller.as_ref().and_then(|controller| {
            self.workspace_broadcast_view_layout(controller.snapshot(), tab_id, cx)
        }) else {
            return;
        };
        if !layout.contains_pane(pane_id) {
            return;
        }
        let selected = self
            .selected_workspace_pane_ids(tab_id, &layout, Some(&focused))
            .into_iter()
            .filter(|pane_id| {
                self.workspace_broadcast_input_binding(tab_id, pane_id)
                    .is_some()
            })
            .collect::<BTreeSet<_>>();
        let input_enabled = self
            .workspace_broadcast_input_binding(tab_id, pane_id)
            .is_some();
        let state = self
            .workspace_broadcast
            .tabs
            .entry(tab_id.clone())
            .or_insert_with(WorkspaceBroadcastTabState::default);
        if state.mode != WorkspaceBroadcastTargetMode::Custom {
            state.custom_panes = selected;
            state.mode = WorkspaceBroadcastTargetMode::Custom;
        }
        if state.custom_panes.contains(pane_id) {
            state.custom_panes.remove(pane_id);
        } else if input_enabled {
            state.custom_panes.insert(pane_id.clone());
        }
        self.stop_workspace_broadcast_for_selection_change(tab_id);
        cx.notify();
    }

    /// After the user makes a change in their selection, the old checksum and fixed targets become invalid. This prevents the synchronization process from using outdated data sets.
    fn stop_workspace_broadcast_for_selection_change(&mut self, tab_id: &TabId) {
        self.cancel_active_workspace_command_for_tab(
            Some(tab_id),
            "目标选择已变化；正在停止后续发送。",
        );
        if self.workspace_broadcast.sync_validation.is_some() {
            self.cancel_pending_sync_validation();
            if self.pending_broadcast_generation.is_some() {
                let _ = self.stop_broadcast();
            }
        }
        if self
            .workspace_broadcast
            .tabs
            .get(tab_id)
            .is_some_and(|state| state.sync_enabled)
        {
            let _ = self.stop_broadcast();
        }
    }

    /// When the lifecycle of the tab, target, or pane becomes invalid due to freezing binding, synchronization will be stopped, and any ongoing commands will be canceled.
    fn stop_workspace_broadcast_for_lifecycle(&mut self, message: &str) {
        if self.broadcast_session_ids.is_some() || self.pending_broadcast_generation.is_some() {
            let _ = self.stop_broadcast();
        } else {
            self.on_root_broadcast_stopped();
        }
        if let Some(active) = self.workspace_broadcast.active_command.as_ref() {
            active.cancellation.cancel();
            if let Some(state) = self.workspace_broadcast.tabs.get_mut(&active.tab_id) {
                state.set_status(message, true);
            }
        }
    }

    /// Please keep the drafts for each tab active, waiting until the current feedback data is stabilized before proceeding with any actions.
    ///
    /// @author kongweiguang
    fn report_workspace_broadcast_busy(&mut self, tab_id: &TabId) {
        if let Some(state) = self.workspace_broadcast.tabs.get_mut(tab_id) {
            state.set_status("另一项群发仍在收尾，请稍后重试。", false);
        }
    }

    /// Only the synchronization verification for matching generations is performed, to avoid canceling the broadcast for updates in case of late receipts.
    ///
    /// @author kongweiguang
    fn reject_pending_workspace_broadcast_sync(&mut self, generation: u64, message: &str) {
        let Some(tab_id) = self
            .workspace_broadcast
            .sync_validation
            .as_ref()
            .filter(|pending| pending.generation == generation)
            .map(|pending| pending.tab_id.clone())
        else {
            return;
        };
        self.cancel_pending_sync_validation();
        if self.pending_broadcast_generation == Some(generation) {
            let _ = self.stop_broadcast();
        }
        if let Some(state) = self.workspace_broadcast.tabs.get_mut(&tab_id) {
            state.set_status(message, true);
        }
    }

    /// The synchronized route must exactly match the entire set selected in the current mode. Any changes to the set or any individual binding will cause the input fan-out to stop.
    ///
    /// @author kongweiguang
    fn workspace_broadcast_targets_are_current(
        &self,
        tab_id: &TabId,
        snapshot: &WorkspaceSessionSnapshot,
    ) -> bool {
        let Some(active) = self.broadcast_session_ids.as_ref() else {
            return false;
        };
        let Some(selected) = self.workspace_broadcast_committed_bindings(tab_id, snapshot) else {
            return false;
        };
        workspace_broadcast_bindings_match_selection(active, &selected)
            && active.iter().all(|binding| {
                let SessionOwner::Ui {
                    tab_id: owner_tab,
                    pane_id,
                } = &binding.owner
                else {
                    return false;
                };
                owner_tab == tab_id
                    && self
                        .workspace_broadcast_input_binding(tab_id, pane_id)
                        .as_ref()
                        == Some(binding)
            })
    }

    /// The target collection is only parsed from the submitted terminal layout. The candidate split pane will not be automatically made into a synchronization input target.
    ///
    /// @author kongweiguang
    fn workspace_broadcast_committed_bindings(
        &self,
        tab_id: &TabId,
        snapshot: &WorkspaceSessionSnapshot,
    ) -> Option<Vec<UiSessionBinding>> {
        let tab = snapshot
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == tab_id)?;
        let WorkspaceSessionTab::Terminal { layout, .. } = tab else {
            return None;
        };
        Some(self.selected_workspace_bindings(tab_id, layout))
    }

    /// Root uses a projection-based toolbar for navigation; while for regular tabs, the draft and request states of each tab are retained.
    fn sync_bar_projection(
        &mut self,
        snapshot: &WorkspaceSessionSnapshot,
        active_tab: Option<&TabId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let projection = active_tab
            .and_then(|tab_id| {
                let (layout, _) = self.workspace_broadcast_view_layout(snapshot, tab_id, cx)?;
                let state = self.workspace_broadcast.tabs.get(tab_id)?;
                (state.bar_visible && layout.pane_ids().len() >= 2)
                    .then(|| self.bar_projection(tab_id, &layout, cx))
            })
            .unwrap_or_default();
        self.workspace_broadcast.bar.update(cx, |bar, cx| {
            bar.set_projection(projection, window, cx);
        });
    }

    /// The toolbar and shortcut keys share the same event handling mechanism. We first check for any captured tabs, to prevent old projections or asynchronous operations from affecting the current tab.
    ///
    /// @author kongweiguang
    pub(super) fn handle_workspace_broadcast_bar_event(
        &mut self,
        event: WorkspaceBroadcastBarEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab_id = match &event {
            WorkspaceBroadcastBarEvent::DraftChanged { tab_id, .. }
            | WorkspaceBroadcastBarEvent::SetMode { tab_id, .. }
            | WorkspaceBroadcastBarEvent::ToggleTarget { tab_id, .. }
            | WorkspaceBroadcastBarEvent::ToggleSync { tab_id }
            | WorkspaceBroadcastBarEvent::SendCommand { tab_id } => tab_id.clone(),
        };
        if self.workspace_broadcast.last_active_tab_id.as_ref() != Some(&tab_id) {
            return;
        }
        match event {
            WorkspaceBroadcastBarEvent::DraftChanged { draft, .. } => {
                let progress = if self
                    .workspace_broadcast
                    .sync_validation
                    .as_ref()
                    .is_some_and(|pending| pending.tab_id == tab_id)
                {
                    Some("正在校验同步目标…")
                } else if self
                    .workspace_broadcast
                    .active_command
                    .as_ref()
                    .is_some_and(|active| active.tab_id == tab_id)
                {
                    Some("群发处理中…")
                } else {
                    None
                };
                if let Some(state) = self.workspace_broadcast.tabs.get_mut(&tab_id) {
                    state.replace_draft(draft, progress);
                }
            }
            WorkspaceBroadcastBarEvent::SetMode { mode, .. } => {
                self.set_workspace_broadcast_mode(&tab_id, mode, cx);
            }
            WorkspaceBroadcastBarEvent::ToggleTarget { pane_id, .. } => {
                self.toggle_workspace_broadcast_target(&tab_id, &pane_id, cx);
            }
            WorkspaceBroadcastBarEvent::ToggleSync { .. } => {
                self.toggle_workspace_broadcast_sync(&tab_id, cx);
            }
            WorkspaceBroadcastBarEvent::SendCommand { .. } => {
                self.send_workspace_broadcast_command(&tab_id, cx);
            }
        }
        self.sync_bar_projection_for_current_tab(window, cx);
        cx.notify();
    }

    /// The function will keep the currently selected inputable items in the selection list. Candidates that are not yet ready will not be considered as selected by the user.
    ///
    /// @author kongweiguang
    fn set_workspace_broadcast_mode(
        &mut self,
        tab_id: &TabId,
        mode: WorkspaceBroadcastTargetMode,
        cx: &mut Context<Self>,
    ) {
        if self
            .workspace_broadcast
            .tabs
            .get(tab_id)
            .is_some_and(|state| state.mode == mode)
        {
            return;
        }
        let Some((layout, focused)) = self.workspace_controller.as_ref().and_then(|controller| {
            self.workspace_broadcast_view_layout(controller.snapshot(), tab_id, cx)
        }) else {
            return;
        };
        let current = self
            .selected_workspace_pane_ids(tab_id, &layout, Some(&focused))
            .into_iter()
            .filter(|pane_id| {
                self.workspace_broadcast_input_binding(tab_id, pane_id)
                    .is_some()
            })
            .collect::<BTreeSet<_>>();
        let state = self
            .workspace_broadcast
            .tabs
            .entry(tab_id.clone())
            .or_insert_with(WorkspaceBroadcastTabState::default);
        if mode == WorkspaceBroadcastTargetMode::Custom {
            state.custom_panes = current;
        }
        state.mode = mode;
        self.stop_workspace_broadcast_for_selection_change(tab_id);
    }

    /// After the user's operations, only the toolbar projection is updated, and the renderings of unrelated workpaces are not awakened.
    fn sync_bar_projection_for_current_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab_id) = self.workspace_broadcast.last_active_tab_id.clone() else {
            return;
        };
        let Some(snapshot) = self
            .workspace_controller
            .as_ref()
            .map(|controller| controller.snapshot().clone())
        else {
            return;
        };
        if let Some((layout, _)) = self.workspace_broadcast_view_layout(&snapshot, &tab_id, cx)
            && let Some(state) = self.workspace_broadcast.tabs.get(&tab_id)
            && state.bar_visible
        {
            let projection = self.bar_projection(&tab_id, &layout, cx);
            self.workspace_broadcast.bar.update(cx, |bar, cx| {
                bar.set_projection(projection, window, cx);
            });
        }
    }

    /// Capture precise ownership/generation information based on the selected UI panes. Backend sessions and Agent CLI do not belong to this collection.
    ///
    /// @author kongweiguang
    fn selected_workspace_bindings(
        &self,
        tab_id: &TabId,
        layout: &TerminalLayoutNode,
    ) -> Vec<UiSessionBinding> {
        self.selected_workspace_pane_ids(tab_id, layout, None)
            .into_iter()
            .filter_map(|pane_id| self.workspace_broadcast_input_binding(tab_id, &pane_id))
            .collect()
    }

    /// Generate the application broadcast triplet based on the actual SessionTarget associated with the bound UI pane. The type of the SessionTarget is determined neither from the title nor from the terminal text.
    ///
    /// @author kongweiguang
    fn freeze_workspace_broadcast_request(
        &self,
        tab_id: &TabId,
        command: String,
        draft_snapshot: String,
        ui_bindings: Vec<UiSessionBinding>,
        cx: &Context<Self>,
    ) -> Option<FrozenBroadcastRequest> {
        if ui_bindings.is_empty() || ui_bindings.len() > 64 {
            return None;
        }
        let mut targets = Vec::with_capacity(ui_bindings.len());
        let mut api_bindings = Vec::with_capacity(ui_bindings.len());
        for binding in &ui_bindings {
            let SessionOwner::Ui {
                tab_id: owner_tab,
                pane_id,
            } = &binding.owner
            else {
                return None;
            };
            if owner_tab != tab_id {
                return None;
            }
            let pane = self.workspace_runtime.pane(pane_id)?;
            if pane.tab_id != *tab_id
                || pane.phase != super::workspace_runtime::RuntimePanePhase::Ready
                || pane.session_id.as_ref() != Some(&binding.session_id)
            {
                return None;
            }
            let target = pane.target.as_ref()?;
            let history_target = history_target_for_session(target);
            targets.push(BroadcastTarget {
                pane_id: pane_id.clone(),
                title: self.workspace_pane_title(pane_id, cx).to_string(),
                target: history_target,
            });
            api_bindings.push(BroadcastSessionBinding {
                pane_id: pane_id.clone(),
                session_id: binding.session_id.clone(),
                target: history_target,
            });
        }
        for index in 0..targets.len() {
            let title = targets[index].title.clone();
            if targets
                .iter()
                .filter(|target| target.title == title)
                .count()
                > 1
            {
                targets[index].title = format!("{title} · {}", index + 1);
            }
        }
        let analysis = BroadcastAnalysis::analyze(&command, targets.clone());
        analysis.is_sendable().then(|| FrozenBroadcastRequest {
            tab_id: tab_id.clone(),
            command,
            draft_snapshot,
            targets,
            ui_bindings,
            api_bindings,
        })
    }

    /// When new messages are sent, old reply messages are cleared, and commands and targets are frozen. Only after verifying the owner/generation information can operations proceed to the actual sending phase of the message.
    ///
    /// @author kongweiguang
    fn send_workspace_broadcast_command(&mut self, tab_id: &TabId, cx: &mut Context<Self>) {
        if self.workspace_broadcast.active_command.is_some() {
            self.report_workspace_broadcast_busy(tab_id);
            return;
        }
        let Some((draft_snapshot, command)) = self
            .workspace_broadcast
            .tabs
            .get(tab_id)
            .map(|state| (state.draft.clone(), state.draft.trim().to_owned()))
            .filter(|(_, command)| !command.is_empty())
        else {
            return;
        };
        let Some((layout, _)) = self.workspace_controller.as_ref().and_then(|controller| {
            self.workspace_broadcast_view_layout(controller.snapshot(), tab_id, cx)
        }) else {
            return;
        };
        if let Some(error) = broadcast_draft_error(&draft_snapshot) {
            if let Some(state) = self.workspace_broadcast.tabs.get_mut(tab_id) {
                state.set_status(error.to_string(), true);
            }
            return;
        }
        let bindings = self.selected_workspace_bindings(tab_id, &layout);
        let Some(request) = self.freeze_workspace_broadcast_request(
            tab_id,
            command.clone(),
            draft_snapshot,
            bindings.clone(),
            cx,
        ) else {
            if let Some(state) = self.workspace_broadcast.tabs.get_mut(tab_id) {
                state.set_status("所选目标已不可用，请重新选择后再发送。", true);
            }
            return;
        };
        let request_id = self.next_workspace_broadcast_request_id();
        let cancellation = CancellationToken::new();
        self.workspace_broadcast.active_command = Some(ActiveWorkspaceCommand {
            request_id,
            tab_id: tab_id.clone(),
            cancellation: cancellation.clone(),
            request: request.clone(),
        });
        if let Some(state) = self.workspace_broadcast.tabs.get_mut(tab_id) {
            state.begin_command(request_id, "正在校验所选终端…");
        }
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let validation_bindings = bindings;
        let validation_cancellation = cancellation.clone();
        let callback_request = request;
        let callback_tab = tab_id.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |operation_cancellation| async move {
                    let validation = terminal_tool_actions::validate_broadcast_start(
                        sessions.as_ref(),
                        validation_bindings,
                        || {
                            validation_cancellation.is_cancelled()
                                || operation_cancellation.is_cancelled()
                        },
                    )
                    .await?;
                    if validation.checks.iter().any(|check| {
                        check.availability
                            != terminal_tool_actions::BroadcastTargetAvailability::Ready
                    }) || !validation.binding_failures.is_empty()
                    {
                        return Err(kerminal_application::AppError::conflict(
                            "一个或多个终端目标已变化或不可用",
                        ));
                    }
                    Ok(())
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if !root
                    .workspace_broadcast
                    .active_command
                    .as_ref()
                    .is_some_and(|active| {
                        active.request_id == request_id && active.tab_id == callback_tab
                    })
                {
                    return;
                }
                let cancelled = root
                    .workspace_broadcast
                    .active_command
                    .as_ref()
                    .is_some_and(|active| active.cancellation.is_cancelled());
                root.workspace_broadcast.active_command = None;
                let current = root
                    .workspace_broadcast
                    .tabs
                    .get(&callback_tab)
                    .is_some_and(|state| state.command_request_id == Some(request_id));
                if !current {
                    return;
                }
                if cancelled {
                    if let Some(state) = root.workspace_broadcast.tabs.get_mut(&callback_tab) {
                        state.set_status("发送校验已取消。", true);
                    }
                    cx.notify();
                    return;
                }
                match result {
                    Ok(()) => {
                        if !root.workspace_broadcast_request_bindings_are_current(&callback_request)
                        {
                            if let Some(state) =
                                root.workspace_broadcast.tabs.get_mut(&callback_tab)
                            {
                                state.set_status("发送目标已变化，请重新选择后重试。", true);
                            }
                        } else if root
                            .workspace_broadcast
                            .tabs
                            .get(&callback_tab)
                            .is_none_or(|state| state.draft.trim() != callback_request.command)
                        {
                            if let Some(state) =
                                root.workspace_broadcast.tabs.get_mut(&callback_tab)
                            {
                                state.set_status("草稿已变化，请重新发送当前内容。", true);
                            }
                        } else {
                            root.execute_workspace_broadcast_request(callback_request, cx);
                        }
                    }
                    Err(error) => {
                        if let Some(state) = root.workspace_broadcast.tabs.get_mut(&callback_tab) {
                            state.set_status(error.public_message(), true);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// After the verification is passed, the messages will be sent in the order specified for freezing the targets. Each target’s confirmation receipt and cancellation status will be retained.
    ///
    /// @author kongweiguang
    fn execute_workspace_broadcast_request(
        &mut self,
        request: FrozenBroadcastRequest,
        cx: &mut Context<Self>,
    ) {
        if self.workspace_broadcast.active_command.is_some() {
            self.report_workspace_broadcast_busy(&request.tab_id);
            return;
        }
        if !self.workspace_broadcast_request_bindings_are_current(&request) {
            if let Some(state) = self.workspace_broadcast.tabs.get_mut(&request.tab_id) {
                state.set_status("发送目标已变化，请重新选择后重试。", true);
            }
            cx.notify();
            return;
        }
        let request_id = self.next_workspace_broadcast_request_id();
        let tab_id = request.tab_id.clone();
        let cancellation = CancellationToken::new();
        self.workspace_broadcast.active_command = Some(ActiveWorkspaceCommand {
            request_id,
            tab_id: tab_id.clone(),
            cancellation: cancellation.clone(),
            request: request.clone(),
        });
        if let Some(state) = self.workspace_broadcast.tabs.get_mut(&tab_id) {
            state.begin_command(request_id, "正在向所选终端发送…");
        }
        let Some(commands) = self.services.commands.clone() else {
            self.workspace_broadcast.active_command = None;
            if let Some(state) = self.workspace_broadcast.tabs.get_mut(&tab_id) {
                state.set_status("命令服务当前不可用。", true);
            }
            return;
        };
        let executor = self.services.executor.clone();
        let user_cancellation = cancellation.clone();
        let execute_request = request.clone();
        let callback_request = request;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |application_cancellation| async move {
                    commands
                        .broadcast_with_cancellation(
                            execute_request.command,
                            execute_request.targets,
                            execute_request.api_bindings,
                            true,
                            user_cancellation,
                            application_cancellation,
                        )
                        .await
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if !root
                    .workspace_broadcast
                    .active_command
                    .as_ref()
                    .is_some_and(|active| {
                        active.request_id == request_id && active.tab_id == tab_id
                    })
                {
                    return;
                }
                root.workspace_broadcast.active_command = None;
                let Some(state) = root.workspace_broadcast.tabs.get_mut(&tab_id) else {
                    return;
                };
                if state.command_request_id != Some(request_id) {
                    return;
                }
                match result {
                    Ok(result) => {
                        let deliveries = result.deliveries;
                        let all_sent =
                            result_all_targets_sent(&callback_request.targets, &deliveries);
                        let result = WorkspaceBroadcastResult {
                            request: callback_request.clone(),
                            deliveries,
                        };
                        state.clear_status();
                        if should_clear_workspace_broadcast_draft(
                            all_sent,
                            &state.draft,
                            &callback_request.draft_snapshot,
                        ) {
                            state.draft.clear();
                        }
                        state.last_result = Some(result);
                    }
                    Err(error) => {
                        finish_workspace_broadcast_error(
                            state,
                            callback_request.clone(),
                            error.public_message(),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Synchronization of routes is disabled by default. When the system starts up, it will reuse the existing ownership/generation verification mechanisms, and wait for the UI-based routing to be successfully activated.
    ///
    /// @author kongweiguang
    fn toggle_workspace_broadcast_sync(&mut self, tab_id: &TabId, cx: &mut Context<Self>) {
        if self
            .workspace_broadcast
            .tabs
            .get(tab_id)
            .is_some_and(|state| state.sync_enabled)
        {
            let _ = self.stop_broadcast();
            if let Some(state) = self.workspace_broadcast.tabs.get_mut(tab_id) {
                state.set_status("同步按键已关闭。", false);
            }
            return;
        }
        if self.workspace_broadcast.sync_validation.is_some() {
            self.cancel_pending_sync_validation();
            let _ = self.stop_broadcast();
            return;
        }
        if self.broadcast_session_ids.is_some() || self.pending_broadcast_generation.is_some() {
            let _ = self.stop_broadcast();
        }
        let Some((layout, _)) = self.workspace_controller.as_ref().and_then(|controller| {
            self.workspace_broadcast_view_layout(controller.snapshot(), tab_id, cx)
        }) else {
            return;
        };
        let bindings = self.selected_workspace_bindings(tab_id, &layout);
        if bindings.len() < 2 {
            if let Some(state) = self.workspace_broadcast.tabs.get_mut(tab_id) {
                state.set_status("同步按键至少需要两个可输入目标。", true);
            }
            return;
        }
        let session_ids = bindings
            .iter()
            .map(|binding| binding.session_id.clone())
            .collect::<Vec<_>>();
        let captured = match terminal_tool_actions::capture_broadcast_bindings(self, &session_ids) {
            Ok(captured) if captured == bindings => captured,
            _ => {
                if let Some(state) = self.workspace_broadcast.tabs.get_mut(tab_id) {
                    state.set_status("同步目标绑定已变化，请重新选择。", true);
                }
                return;
            }
        };
        let generation = self.begin_broadcast_start();
        let cancellation = CancellationToken::new();
        self.workspace_broadcast.sync_validation = Some(PendingSyncValidation {
            generation,
            tab_id: tab_id.clone(),
            bindings: captured.clone(),
            cancellation: cancellation.clone(),
        });
        if let Some(state) = self.workspace_broadcast.tabs.get_mut(tab_id) {
            state.set_status("正在校验同步目标…", false);
        }
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let callback_tab = tab_id.clone();
        cx.spawn(async move |this, cx| {
            let validation_cancellation = cancellation.clone();
            let result = executor
                .run_cancellable(cancellation, move |operation_cancellation| async move {
                    terminal_tool_actions::validate_broadcast_start(
                        sessions.as_ref(),
                        captured,
                        || {
                            validation_cancellation.is_cancelled()
                                || operation_cancellation.is_cancelled()
                        },
                    )
                    .await
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                let validation_bar_visible = root
                    .workspace_broadcast
                    .tabs
                    .get(&callback_tab)
                    .is_some_and(|state| state.bar_visible)
                    && root
                        .workspace_controller
                        .as_ref()
                        .and_then(|controller| {
                            root.workspace_broadcast_view_layout(
                                controller.snapshot(),
                                &callback_tab,
                                cx,
                            )
                        })
                        .is_some_and(|(layout, _)| layout.pane_ids().len() >= 2);
                let active_tab = (root.center_panel == CenterPanel::Terminal)
                    .then(|| {
                        root.workspace_controller
                            .as_ref()
                            .and_then(|controller| controller.snapshot().active_tab_id.clone())
                    })
                    .flatten();
                let pending_is_current = root
                    .workspace_broadcast
                    .sync_validation
                    .as_ref()
                    .is_some_and(|pending| {
                        pending.generation == generation && pending.tab_id == callback_tab
                    });
                if !pending_is_current {
                    return;
                }
                let pending_bindings_current = root
                    .workspace_broadcast
                    .sync_validation
                    .as_ref()
                    .and_then(|pending| {
                        root.workspace_controller
                            .as_ref()
                            .map(|controller| controller.snapshot())
                            .and_then(|snapshot| {
                                root.workspace_broadcast_committed_bindings(&callback_tab, snapshot)
                            })
                            .map(|selected| {
                                workspace_broadcast_bindings_match_selection(
                                    &pending.bindings,
                                    &selected,
                                )
                            })
                    })
                    .unwrap_or(false);
                if should_cancel_pending_sync_validation(
                    active_tab.as_ref(),
                    &callback_tab,
                    validation_bar_visible,
                    pending_bindings_current,
                ) || !root.broadcast_start_is_current(generation)
                {
                    root.reject_pending_workspace_broadcast_sync(
                        generation,
                        "同步目标、标签或群发栏已变化，未开启同步按键。",
                    );
                    cx.notify();
                    return;
                }
                root.workspace_broadcast.sync_validation = None;
                match result {
                    Ok(validation)
                        if validation.checks.iter().all(|check| {
                            check.availability
                                == terminal_tool_actions::BroadcastTargetAvailability::Ready
                        }) && validation.binding_failures.is_empty()
                            && terminal_tool_actions::stale_registered_broadcast_targets(
                                root,
                                &validation.bindings,
                            )
                            .is_empty()
                            && root
                                .workspace_controller
                                .as_ref()
                                .map(|controller| controller.snapshot())
                                .and_then(|snapshot| {
                                    root.workspace_broadcast_committed_bindings(
                                        &callback_tab,
                                        snapshot,
                                    )
                                })
                                .is_some_and(|selected| {
                                    workspace_broadcast_bindings_match_selection(
                                        &validation.bindings,
                                        &selected,
                                    )
                                }) =>
                    {
                        if root.activate_broadcast(generation, validation.bindings.clone()) {
                            if let Some(state) =
                                root.workspace_broadcast.tabs.get_mut(&callback_tab)
                            {
                                state.sync_enabled = true;
                                state.set_status("同步按键已开启。", false);
                            }
                        } else {
                            let _ = root.stop_broadcast();
                            if let Some(state) =
                                root.workspace_broadcast.tabs.get_mut(&callback_tab)
                            {
                                state.set_status("同步目标已变化，未开启同步按键。", true);
                            }
                        }
                    }
                    Ok(_) => {
                        let _ = root.stop_broadcast();
                        if let Some(state) = root.workspace_broadcast.tabs.get_mut(&callback_tab) {
                            state.set_status("同步目标不可用或已变化，未开启同步按键。", true);
                        }
                    }
                    Err(error) => {
                        let _ = root.stop_broadcast();
                        if let Some(state) = root.workspace_broadcast.tabs.get_mut(&callback_tab) {
                            state.set_status(error.public_message(), true);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Only those who are still registered as part of the same UI owner can be used for the final sending process.
    ///
    /// @author kongweiguang
    fn workspace_broadcast_request_bindings_are_current(
        &self,
        request: &FrozenBroadcastRequest,
    ) -> bool {
        !request.ui_bindings.is_empty()
            && request.ui_bindings.iter().all(|binding| {
                let SessionOwner::Ui { tab_id, pane_id } = &binding.owner else {
                    return false;
                };
                tab_id == &request.tab_id
                    && self.workspace_broadcast_input_binding(tab_id, pane_id)
                        == Some(binding.clone())
                    && self.workspace_runtime.pane(pane_id).is_some_and(|pane| {
                        let Some(current_target) = pane.target.as_ref() else {
                            return false;
                        };
                        request
                            .targets
                            .iter()
                            .find(|target| target.pane_id == *pane_id)
                            .is_some_and(|target| {
                                history_target_for_session(current_target) == target.target
                            })
                    })
            })
    }

    /// When the synchronization request for a target is stopped, the tab is switched, or there are changes to its lifecycle, the asynchronous acknowledgment associated with that target becomes invalid.
    ///
    /// @author kongweiguang
    fn cancel_pending_sync_validation(&mut self) {
        if let Some(pending) = self.workspace_broadcast.sync_validation.take() {
            let state = self.workspace_broadcast.tabs.get_mut(&pending.tab_id);
            pending.cancel(state);
        }
    }

    /// Cancel the broadcast execution specified for the tab; the application service will retain the completed results and stop further distribution.
    ///
    /// @author kongweiguang
    fn cancel_active_workspace_command_for_tab(&mut self, tab_id: Option<&TabId>, message: &str) {
        let Some(active) = self.workspace_broadcast.active_command.as_ref() else {
            return;
        };
        if tab_id.is_some_and(|tab_id| active.tab_id != *tab_id) {
            return;
        }
        active.cancellation.cancel();
        if let Some(state) = self.workspace_broadcast.tabs.get_mut(&active.tab_id) {
            state.set_status(message, true);
        }
    }

    /// The generation numbers should increase monotonically to prevent late acknowledgments from overwriting newer drafts or request states.
    fn next_workspace_broadcast_request_id(&mut self) -> u64 {
        self.workspace_broadcast.next_request_id = self
            .workspace_broadcast
            .next_request_id
            .wrapping_add(1)
            .max(1);
        self.workspace_broadcast.next_request_id
    }
}

impl Drop for WorkspaceBroadcastRuntime {
    /// When a Root entity is destroyed, any unfinished checksum transmissions will be canceled to prevent outdated UI targets from remaining in the background.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if let Some(pending) = self.sync_validation.take() {
            pending.cancellation.cancel();
        }
        if let Some(active) = self.active_command.as_ref() {
            active.cancellation.cancel();
        }
    }
}

/// The same target is mapped to both the historical DTO and CommandsService, ensuring that the split pane function does not duplicate the meaning of the target.
///
/// @author kongweiguang
fn history_target_for_session(target: &SessionTarget) -> CommandHistoryTarget {
    match target {
        SessionTarget::Local(_) => CommandHistoryTarget::Local,
        SessionTarget::Ssh(_) => CommandHistoryTarget::Ssh,
        SessionTarget::Telnet(_) => CommandHistoryTarget::Telnet,
        SessionTarget::Serial(_) => CommandHistoryTarget::Serial,
        SessionTarget::Container(_) => CommandHistoryTarget::Container,
    }
}

/// Canceled receipts are categorized into those that have been delivered, those that were not attempted to be canceled, and those that have been attempted but their status is unknown.
///
/// @author kongweiguang
fn delivery_state_label(delivery: &BroadcastDeliveryResult) -> String {
    if delivery.sent {
        if delivery.history_error_code.is_some() {
            "已发送，历史记录未确认".to_owned()
        } else {
            "已发送".to_owned()
        }
    } else if delivery.attempted {
        format!("写入结果未知 ({:?})", delivery.error_code)
    } else if delivery.cancelled {
        "尚未发送，已取消".to_owned()
    } else {
        "尚未发送".to_owned()
    }
}

/// Only the uniquely matching confirmation messages are considered as the target results. Duplicate confirmation messages remain unknown for this target.
///
/// @author kongweiguang
fn unique_broadcast_delivery<'a>(
    target: &BroadcastTarget,
    deliveries: &'a [BroadcastDeliveryResult],
) -> Option<&'a BroadcastDeliveryResult> {
    let mut matching = deliveries
        .iter()
        .filter(|delivery| delivery.pane_id == target.pane_id);
    let delivery = matching.next()?;
    matching.next().is_none().then_some(delivery)
}

/// The detailed results are always generated in the order in which they were sent. Any incomplete or duplicate receipts will be marked as unconfirmed.
///
/// @author kongweiguang
fn result_delivery_details(
    result: &WorkspaceBroadcastResult,
) -> Vec<WorkspaceBroadcastDeliveryProjection> {
    result
        .request
        .targets
        .iter()
        .filter_map(|target| {
            let delivery = unique_broadcast_delivery(target, &result.deliveries);
            if delivery
                .is_some_and(|delivery| delivery.sent && delivery.history_error_code.is_none())
            {
                return None;
            }
            let state = delivery.map(delivery_state_label).unwrap_or_else(|| {
                crate::locale::text("结果未确认", "Outcome unconfirmed").to_string()
            });
            Some(WorkspaceBroadcastDeliveryProjection {
                title: target.title.clone(),
                state,
            })
        })
        .collect()
}

/// Only when each frozen target has only one successful acknowledgment, and there are no additional acknowledgments from external sources, is it possible to clear the draft.
///
/// @author kongweiguang
fn result_all_targets_sent(
    targets: &[BroadcastTarget],
    deliveries: &[BroadcastDeliveryResult],
) -> bool {
    !targets.is_empty()
        && deliveries.len() == targets.len()
        && targets.iter().all(|target| {
            unique_broadcast_delivery(target, deliveries).is_some_and(|delivery| delivery.sent)
        })
        && deliveries.iter().all(|delivery| {
            targets
                .iter()
                .any(|target| target.pane_id == delivery.pane_id)
        })
}

/// Apply the full selection, current selection, and custom selection modes according to the layout order. Whether input is allowed still depends on the exact binding of the caller.
///
/// @author kongweiguang
fn select_workspace_broadcast_panes(
    mode: WorkspaceBroadcastTargetMode,
    custom_panes: &BTreeSet<PaneId>,
    layout_panes: &[PaneId],
    focused_pane: Option<&PaneId>,
) -> Vec<PaneId> {
    layout_panes
        .iter()
        .filter(|pane_id| match mode {
            WorkspaceBroadcastTargetMode::All => true,
            WorkspaceBroadcastTargetMode::Current => focused_pane == Some(*pane_id),
            WorkspaceBroadcastTargetMode::Custom => custom_panes.contains(*pane_id),
        })
        .cloned()
        .collect()
}

/// It uses a more complete binding collection without relying on the layout order. It prevents the use of older, smaller routes after All expansion occurs.
///
/// @author kongweiguang
fn workspace_broadcast_bindings_match_selection(
    active: &[UiSessionBinding],
    selected: &[UiSessionBinding],
) -> bool {
    active.len() == selected.len()
        && active.iter().all(|binding| selected.contains(binding))
        && selected.iter().all(|binding| active.contains(binding))
}

/// Update the automatically expanded boundaries according to the selected layout, remove any closed panes, and retain the explicit settings set by other users.
///
/// @author kongweiguang
fn reconcile_workspace_broadcast_tab_state(
    state: &mut WorkspaceBroadcastTabState,
    view_panes: &[PaneId],
) {
    let previous_count = state.previous_view_pane_count;
    let pane_count = view_panes.len();
    if pane_count >= 2 && previous_count < 2 {
        state.bar_visible = true;
    }
    let current_panes = view_panes.iter().cloned().collect::<BTreeSet<_>>();
    state
        .custom_panes
        .retain(|pane_id| current_panes.contains(pane_id));
    state.previous_view_pane_count = pane_count;
}

/// Cancel the subsequent targets of the command when the tab changes, the toolbar is collapsed, or the target binding becomes invalid.
///
/// @author kongweiguang
fn should_cancel_active_workspace_command(
    active_tab: Option<&TabId>,
    command_tab: &TabId,
    bar_visible: bool,
    bindings_current: bool,
) -> bool {
    active_tab != Some(command_tab) || !bar_visible || !bindings_current
}

/// The late-checking mechanism only takes effect when the original tab is still active and the notification bar is still visible.
///
/// @author kongweiguang
fn should_cancel_pending_sync_validation(
    active_tab: Option<&TabId>,
    validation_tab: &TabId,
    bar_visible: bool,
    bindings_current: bool,
) -> bool {
    active_tab != Some(validation_tab) || !bar_visible || !bindings_current
}

/// Only when the entire freezing target is successful and the draft remains sent, can the receipt be cleared.
///
/// @author kongweiguang
fn should_clear_workspace_broadcast_draft(
    all_targets_sent: bool,
    current_draft: &str,
    sent_draft_snapshot: &str,
) -> bool {
    all_targets_sent && current_draft == sent_draft_snapshot
}

#[cfg(test)]
#[path = "../../tests/unit/root_workspace_broadcast.rs"]
mod tests;
