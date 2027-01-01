//! Cross-window transactions only transfer stable identities and unique resource ownership, eliminating the need for decoupling the gate from the desktop host.
//!
//! @author kongweiguang

use std::{cell::RefCell, collections::BTreeSet, fmt, rc::Rc};

use gpui_kit::{
    Context, Window,
    component::{
        WindowExt as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
};
use kerminal_application::{
    AppError,
    sessions::{SessionSubscription, UiSessionBinding},
    workspace::{WorkspaceSessionTab, WorkspaceTargetRef},
};
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::{SessionOwner, SessionTarget},
};
use kerminal_terminal::snapshot::RenderSnapshot;
use tokio_util::sync::CancellationToken;

use super::{
    RootView, RootViewEvent,
    workspace_runtime::{DetachedRuntimeTab, RuntimePanePhase},
};
use crate::features::workspace_controller::DetachedWorkspaceTab;

/// The main window has a unique, persistent workspace. The IDs of secondary windows are only valid during the current application's runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowRole {
    Primary,
    Secondary { window_id: u64 },
}

/// The observable identity of the pane is frozen along with the payload. The running state of the ontology is saved separately to retain the lease and snapshot gate.
#[derive(Clone, Debug)]
pub struct DetachedPaneRuntime {
    pane_id: PaneId,
    session_id: Option<SessionId>,
    session_generation: Option<u64>,
    target: Option<SessionTarget>,
    latest_snapshot: Option<RenderSnapshot>,
}

impl DetachedPaneRuntime {
    /// The identity comes from the layout leaf, and does not depend on the order of views within the window.
    ///
    /// @author kongweiguang
    pub fn pane_id(&self) -> &PaneId {
        &self.pane_id
    }

    /// The unrecovered pane without a session retains an empty value and cannot forge already created resources.
    ///
    /// @author kongweiguang
    pub fn session_id(&self) -> Option<&SessionId> {
        self.session_id.as_ref()
    }

    /// The generation only takes into account the already verified UI bindings. If there are any missing bindings, they cannot be inferred to be zero.
    ///
    /// @author kongweiguang
    pub fn session_generation(&self) -> Option<u64> {
        self.session_generation
    }

    /// The actual target is stored as a typed reference, to avoid re-parsing the connection through the header.
    ///
    /// @author kongweiguang
    pub fn target(&self) -> Option<&SessionTarget> {
        self.target.as_ref()
    }

    /// The snapshot can be displayed before the first frame of the new subscription, but it cannot replace the subsequent receipts of the current session.
    ///
    /// @author kongweiguang
    pub fn latest_snapshot(&self) -> Option<&RenderSnapshot> {
        self.latest_snapshot.as_ref()
    }
}

/// The transaction content can only be consumed once; before the window creation fails, the same slot is held by both the source window and the host.
pub(super) struct DetachedTabPayload {
    pub(super) metadata: DetachedWorkspaceTab,
    pub(super) runtime: DetachedRuntimeTab,
    pub(super) panes: Vec<DetachedPaneRuntime>,
    pub(super) bindings: Vec<UiSessionBinding>,
    pub(super) subscriptions: Vec<(SessionId, SessionSubscription)>,
}

/// Verify that all identities and layouts within the load are consistent in the same reservation, to prevent local panes from being taken over repeatedly.
///
/// @author kongweiguang
fn transfer_payload_is_complete(payload: &DetachedTabPayload) -> bool {
    let Some(layout) = payload.metadata.tab.terminal_layout() else {
        return false;
    };
    if payload.metadata.tab.id() != &payload.runtime.tab_id
        || layout != &payload.runtime.layout
        || payload.metadata.panes.len() != payload.runtime.panes.len()
    {
        return false;
    }
    let mut expected_sessions = BTreeSet::new();
    for (pane_id, pane) in &payload.runtime.panes {
        if !payload
            .metadata
            .panes
            .iter()
            .any(|persisted| persisted == &pane.persisted)
            || &pane.persisted.id != pane_id
        {
            return false;
        }
        if let Some(session_id) = &pane.session_id {
            if !expected_sessions.insert(session_id.clone()) {
                return false;
            }
            let owner = SessionOwner::Ui {
                tab_id: payload.runtime.tab_id.clone(),
                pane_id: pane_id.clone(),
            };
            if !payload
                .bindings
                .iter()
                .any(|binding| binding.session_id == *session_id && binding.owner == owner)
            {
                return false;
            }
        }
    }
    let subscribed = payload
        .subscriptions
        .iter()
        .map(|(id, _)| id.clone())
        .collect::<BTreeSet<_>>();
    subscribed.len() == payload.subscriptions.len()
        && payload.bindings.len() == expected_sessions.len()
        && subscribed == expected_sessions
}

/// GPUI events are broadcast by reference, so cloned handles share a unique consumable slot. The underlying session owner is not cloned.
#[derive(Clone)]
pub struct DetachedTabTransfer(Rc<RefCell<Option<DetachedTabPayload>>>);

impl DetachedTabTransfer {
    /// The view identity is frozen together with the runtime; sessions and generations only use the existing bindings that match the pane.
    ///
    /// @author kongweiguang
    pub(super) fn new(
        metadata: DetachedWorkspaceTab,
        runtime: DetachedRuntimeTab,
        bindings: Vec<UiSessionBinding>,
        subscriptions: Vec<(SessionId, SessionSubscription)>,
    ) -> Self {
        let panes = runtime
            .panes
            .iter()
            .map(|(pane_id, pane)| {
                let binding = pane.session_id.as_ref().and_then(|session_id| {
                    bindings
                        .iter()
                        .find(|binding| &binding.session_id == session_id)
                });
                DetachedPaneRuntime {
                    pane_id: pane_id.clone(),
                    session_id: pane.session_id.clone(),
                    session_generation: binding.map(|binding| binding.session_generation),
                    target: pane.target.clone(),
                    latest_snapshot: pane.snapshot.clone(),
                }
            })
            .collect();
        Self(Rc::new(RefCell::new(Some(DetachedTabPayload {
            metadata,
            runtime,
            panes,
            bindings,
            subscriptions,
        }))))
    }

    /// The tag identity is used for routing confirmation, ensuring that the internal slots holding sessions are not exposed or copied.
    ///
    /// @author kongweiguang
    pub fn tab_id(&self) -> Option<TabId> {
        self.0
            .borrow()
            .as_ref()
            .map(|payload| payload.metadata.tab.id().clone())
    }

    /// Returns a read-only copy of the tag metadata. In reality, the actual owner can still retrieve the data only once from the slot.
    ///
    /// @author kongweiguang
    pub fn tab(&self) -> Option<WorkspaceSessionTab> {
        self.0
            .borrow()
            .as_ref()
            .map(|payload| payload.metadata.tab.clone())
    }

    /// The pane does not have the right to terminate connections; only the internal transaction payload has the ability to operate in the actual running state.
    ///
    /// @author kongweiguang
    pub fn panes(&self) -> Vec<DetachedPaneRuntime> {
        self.0
            .borrow()
            .as_ref()
            .map(|payload| payload.panes.clone())
            .unwrap_or_default()
    }

    /// Single extraction prevents event broadcasting or retrying, while still allowing the same session to be accessed in two different windows.
    ///
    /// @author kongweiguang
    pub(super) fn take(&self) -> Option<DetachedTabPayload> {
        self.0.borrow_mut().take()
    }

    /// When reception fails, the resource is returned to the original slot, allowing the source window to continue using the same set of resources. In case of unexpected conflicts, the package retains its original payload.
    ///
    /// @author kongweiguang
    pub(super) fn put_back(
        &self,
        payload: DetachedTabPayload,
    ) -> Result<(), Box<DetachedTabPayload>> {
        let mut slot = self.0.borrow_mut();
        if slot.is_some() {
            return Err(Box::new(payload));
        }
        *slot = Some(payload);
        Ok(())
    }
}

impl fmt::Debug for DetachedTabTransfer {
    /// The debugging output only shows the status of the transaction, without revealing any details about the terminal or the connected targets.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DetachedTabTransfer")
            .field("pending", &self.0.borrow().is_some())
            .finish()
    }
}

impl PartialEq for DetachedTabTransfer {
    /// The event equality comparison identifies the unique transaction slot. It is not possible to consider two similar snapshots as belonging to the same resource ownership.
    ///
    /// @author kongweiguang
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for DetachedTabTransfer {}

/// External plugins are only associated with the main window. It is not allowed to send split panes that depend on the host of the dependent plugins to the secondary window where no plugins are installed.
///
/// @author kongweiguang
pub(super) fn secondary_plugin_target_blocked(
    role: WindowRole,
    target: Option<&WorkspaceTargetRef>,
) -> bool {
    matches!(role, WindowRole::Primary)
        && matches!(target, Some(WorkspaceTargetRef::PluginHost { .. }))
}

/// The secondary window remains closed, retaining the original exit level and the tag to be moved back, until all resources are truly cleaned up or the user cancels it.
pub(super) struct SecondaryCloseState {
    round_id: Option<u64>,
    remaining_tabs: std::collections::VecDeque<TabId>,
    merging: bool,
}

/// The gate only maintains a collection of windows during desktop events and at the time of one round of exit from the gate; the specific window handle is owned by the host.
#[derive(Default)]
pub struct WindowCoordinator {
    next_id: u64,
    next_close_round: u64,
    secondaries: BTreeSet<u64>,
    pending_close: Option<CloseRound>,
}

/// Canceling the exit from a single generation will prevent late receipts in the same window from being processed for the next exit.
struct CloseRound {
    id: u64,
    pending: BTreeSet<u64>,
}

impl WindowCoordinator {
    /// Incremental identities are no longer reused, and windows that were closed are no longer reutilized. Therefore, late events cannot accidentally affect new windows.
    ///
    /// @author kongweiguang
    pub fn reserve_secondary(&mut self) -> Option<u64> {
        if self.pending_close.is_some() {
            return None;
        }
        let id = self.next_id.checked_add(1)?;
        self.next_id = id;
        self.secondaries.insert(id);
        Some(id)
    }

    /// If the window creation fails, or if the window is closed after confirmation, the window will be removed. Each exit attempt also only affects the same user account.
    ///
    /// @author kongweiguang
    pub fn remove_secondary(&mut self, id: u64) -> bool {
        let removed = self.secondaries.remove(&id);
        if let Some(round) = self.pending_close.as_mut() {
            round.pending.remove(&id);
        }
        removed
    }

    /// Freeze the current set of windows. No new windows are allowed during this period to prevent bypassing the exit gate.
    ///
    /// @author kongweiguang
    pub fn begin_global_close(&mut self) -> Option<(u64, Vec<u64>)> {
        if self.pending_close.is_some() {
            return None;
        }
        let round_id = self.next_close_round.checked_add(1)?;
        self.next_close_round = round_id;
        let pending = self.secondaries.clone();
        let ids = pending.iter().copied().collect();
        self.pending_close = Some(CloseRound {
            id: round_id,
            pending,
        });
        Some((round_id, ids))
    }

    /// The first element of the collection that still needs to be closed has been retrieved. The independently closed windows have been removed using the remove_secondary method.
    ///
    /// @author kongweiguang
    pub fn next_secondary_to_close(&self, round_id: u64) -> Option<u64> {
        self.pending_close
            .as_ref()
            .filter(|round| round.id == round_id)?
            .pending
            .first()
            .copied()
    }

    /// Only the first team member can respond to current inquiries, thereby preventing windows that have not yet been addressed from progressing to the next step.
    ///
    /// @author kongweiguang
    pub fn secondary_close_ready(&mut self, round_id: u64, id: u64) -> bool {
        self.pending_close.as_mut().is_some_and(|round| {
            round.id == round_id && round.pending.first() == Some(&id) && round.pending.remove(&id)
        })
    }

    /// All real windows must be cleaned up before being returned to the main window for further processing and cleanup by the host.
    ///
    /// @author kongweiguang
    pub fn global_close_ready(&self, round_id: u64) -> bool {
        self.pending_close
            .as_ref()
            .is_some_and(|round| round.id == round_id && round.pending.is_empty())
    }

    /// Canceling only removes the coordination rounds that have not yet been submitted; subsequent late receipts will no longer be eligible for cancellation.
    ///
    /// @author kongweiguang
    pub fn cancel_global_close(&mut self, round_id: u64) -> bool {
        if !self
            .pending_close
            .as_ref()
            .is_some_and(|round| round.id == round_id)
        {
            return false;
        }
        self.pending_close = None;
        true
    }

    /// Confirm that the status of this secondary window is still registered with the coordinator, so that reserved resources can be identified before asynchronous window creation is completed.
    ///
    /// @author kongweiguang
    pub fn contains_secondary(&self, id: u64) -> bool {
        self.secondaries.contains(&id)
    }

    /// The default runtime path only determines the current number of active windows; it does not rely on view tags to determine whether a window is still alive.
    ///
    /// @author kongweiguang
    pub fn has_secondaries(&self) -> bool {
        !self.secondaries.is_empty()
    }
}

impl RootView {
    /// After closing the last tab, wait for a moment before returning to the original window’s exit point. This ensures that both the draft and tools remain under the same gate control.
    ///
    /// @author kongweiguang
    pub(super) fn maybe_close_empty_secondary(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.window_role, WindowRole::Secondary { .. })
            || self.secondary_close.is_some()
            || self.sftp_workbench_tab_open
            || self.preferences_tab_open
            || self.workspace_controller.as_ref().is_none_or(|controller| {
                !controller.snapshot().terminal_tabs.is_empty()
                    || controller.pending_resource_operation().is_some()
                    || controller.pending_close_batch_remaining_count().is_some()
            })
        {
            return;
        }
        let handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            let _ = cx.update_window(handle, |_, window, app| {
                let _ = this.update(app, |root, cx| {
                    if root.secondary_close.is_none()
                        && !root.sftp_workbench_tab_open
                        && !root.preferences_tab_open
                        && root
                            .workspace_controller
                            .as_ref()
                            .is_some_and(|controller| {
                                controller.snapshot().terminal_tabs.is_empty()
                            })
                    {
                        root.request_secondary_window_close(None, window, cx);
                    }
                });
            });
        })
        .detach();
    }

    /// The secondary window will first handle its own resources and drafts. When there is a terminal available, the user can choose to move it back, close it, or cancel it.
    ///
    /// @author kongweiguang
    pub fn request_secondary_window_close(
        &mut self,
        round_id: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let WindowRole::Secondary { .. } = self.window_role else {
            return;
        };
        // When the secondary window reaches the “StopFailed/Stopping” page, it will directly attempt to close again using this window. The dialog box for “Return to Main Window” will no longer appear.
        if self.host_shutdown_requested {
            if self.host_lifecycle == super::RootHostLifecycle::StopFailed {
                self.retry_host_shutdown(cx);
            }
            return;
        }
        if self.secondary_close.is_some()
            || self.window_transfer_preparing.is_some()
            || self.pending_window_transfer.is_some()
            || self.is_creating_session
            || self
                .workspace_runtime
                .orphan_cleanup_sessions()
                .next()
                .is_some()
            || self.workspace_controller.as_ref().is_none_or(|controller| {
                controller.pending_resource_operation().is_some()
                    || controller.pending_close_batch_remaining_count().is_some()
            })
        {
            self.status = Some("请先完成当前窗口的资源操作或清理。".into());
            self.emit_secondary_close_cancelled(round_id, cx);
            cx.notify();
            return;
        }
        if self.window_close_unscoped_agent_blocked(cx) {
            self.status =
                Some("请先结束未关联标签的 Agent 会话并处理面板草稿或未完成操作。".into());
            self.emit_secondary_close_cancelled(round_id, cx);
            cx.notify();
            return;
        }
        if let Some(message) = self.window_tool_blocker(None, cx) {
            self.status = Some(message.into());
            self.emit_secondary_close_cancelled(round_id, cx);
            cx.notify();
            return;
        }
        if let Some(controller) = self.workspace_controller.as_ref() {
            let tabs = controller
                .snapshot()
                .terminal_tabs
                .iter()
                .map(|tab| tab.id().clone())
                .collect::<Vec<_>>();
            for tab_id in tabs {
                if let Some(message) = self.window_close_associated_blocker(&tab_id, cx) {
                    self.status = Some(message.into());
                    self.emit_secondary_close_cancelled(round_id, cx);
                    cx.notify();
                    return;
                }
            }
        }
        self.secondary_close = Some(SecondaryCloseState {
            round_id,
            remaining_tabs: Default::default(),
            merging: false,
        });
        if !self
            .workspace_runtime
            .panes()
            .any(|(_, pane)| pane.session_id.is_some())
        {
            self.begin_secondary_quit(cx);
            return;
        }
        let has_non_terminal_tabs = self
            .workspace_controller
            .as_ref()
            .is_some_and(|controller| {
                controller
                    .snapshot()
                    .terminal_tabs
                    .iter()
                    .any(|tab| !matches!(tab, WorkspaceSessionTab::Terminal { .. }))
            });
        let description = if has_non_terminal_tabs {
            crate::locale::text(
                "此窗口仍有终端与其他标签。选择“移回主窗口”将仅移回终端会话并关闭其余非终端标签。",
                "This window has terminal and other tabs. Moving to the main window transfers terminal sessions and closes non-terminal tabs.",
            )
        } else {
            crate::locale::text(
                "此窗口仍有终端会话。选择移回主窗口或关闭这些会话。",
                "This window still has terminal sessions. Move them to the main window or close them.",
            )
        };
        let root = cx.entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let merge_root = root.clone();
            let close_root = root.clone();
            let cancel_root = root.clone();
            let escape_root = root.clone();
            alert
                .title(crate::locale::text("关闭窗口？", "Close window?"))
                .description(description.clone())
                .footer(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            Button::new("secondary-close-cancel")
                                .label(crate::locale::text("取消", "Cancel"))
                                .on_click(move |_, window, app| {
                                    window.close_dialog(app);
                                    cancel_root
                                        .update(app, |root, cx| root.cancel_secondary_close(cx));
                                }),
                        )
                        .child(
                            Button::new("secondary-close-merge")
                                .label(crate::locale::text("移回主窗口", "Move to main window"))
                                .on_click(move |_, window, app| {
                                    window.close_dialog(app);
                                    merge_root
                                        .update(app, |root, cx| root.begin_secondary_merge(cx));
                                }),
                        )
                        .child(
                            Button::new("secondary-close-sessions")
                                .danger()
                                .label(crate::locale::text(
                                    "关闭会话并关闭窗口",
                                    "Close sessions and window",
                                ))
                                .on_click(move |_, window, app| {
                                    window.close_dialog(app);
                                    close_root
                                        .update(app, |root, cx| root.begin_secondary_quit(cx));
                                }),
                        ),
                )
                .on_cancel(move |_, _, app| {
                    escape_root.update(app, |root, cx| root.cancel_secondary_close(cx));
                    true
                })
        });
        cx.notify();
    }

    /// Global exit only consumes cancellation receipts from the same round; closing a regular window does not affect other windows.
    ///
    /// @author kongweiguang
    fn emit_secondary_close_cancelled(&self, round_id: Option<u64>, cx: &mut Context<Self>) {
        let WindowRole::Secondary { window_id } = self.window_role else {
            return;
        };
        match round_id {
            Some(round_id) => cx.emit(RootViewEvent::SecondaryWindowCloseCancelledForRound {
                window_id,
                round_id,
            }),
            None => cx.emit(RootViewEvent::SecondaryWindowCloseCancelled { window_id }),
        }
    }

    /// When attempting to disable the plugin, if there is an error, the current global iteration will be canceled. The original failure status will still be retained in the window, allowing users to try again.
    ///
    /// @author kongweiguang
    pub fn cancel_failed_secondary_close(&mut self, cx: &mut Context<Self>) {
        if self.host_lifecycle == super::RootHostLifecycle::StopFailed {
            self.cancel_secondary_close(cx);
        }
    }

    /// Cancel only cancels the closure of this window; other windows and shared services that have not been completed will continue to follow their original lifecycle.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_secondary_close(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.secondary_close.take() else {
            return;
        };
        self.emit_secondary_close_cancelled(state.round_id, cx);
        cx.notify();
    }

    /// First, freeze the identities of all terminal labels. Only after each item has been confirmed by the main window can we proceed to the next item.
    ///
    /// @author kongweiguang
    fn begin_secondary_merge(&mut self, cx: &mut Context<Self>) {
        let tabs = self
            .workspace_controller
            .as_ref()
            .map(|controller| {
                controller
                    .snapshot()
                    .terminal_tabs
                    .iter()
                    .filter(|tab| matches!(tab, WorkspaceSessionTab::Terminal { .. }))
                    .map(|tab| tab.id().clone())
                    .collect()
            })
            .unwrap_or_default();
        let Some(state) = self.secondary_close.as_mut() else {
            return;
        };
        state.remaining_tabs = tabs;
        state.merging = true;
        self.continue_secondary_merge(cx);
    }

    /// Only one in-transit transfer is allowed per batch. After all receipts are received, the existing drafts and content can be closed, and the gate can be turned off.
    ///
    /// @author kongweiguang
    fn continue_secondary_merge(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.secondary_close.as_mut() else {
            return;
        };
        if !state.merging {
            return;
        }
        if let Some(tab_id) = state.remaining_tabs.pop_front() {
            if !self.request_window_transfer(tab_id, cx) {
                self.cancel_secondary_close(cx);
            }
        } else {
            state.merging = false;
            self.begin_secondary_quit(cx);
        }
    }

    /// The confirmation of the draft is still handled by the original Root who manages the gate. If it is not accepted, immediate notification will be given to the desktop to cancel the global round.
    ///
    /// @author kongweiguang
    fn begin_secondary_quit(&mut self, cx: &mut Context<Self>) {
        let accepted = self.request_quit(super::QuitIntent::Exit, cx);
        if !accepted && self.pending_quit_intent.is_none() && !self.host_shutdown_requested {
            self.cancel_secondary_close(cx);
        }
    }

    /// After the gate is completed, only the session registered in this window will be closed, and the real receipt will be awaited until the original absolute deadline.
    ///
    /// @author kongweiguang
    pub fn begin_secondary_session_shutdown(
        &mut self,
        deadline: std::time::Instant,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.window_role, WindowRole::Secondary { .. }) {
            return;
        }
        // After clicking “Retry” after encountering a “StopFailed” error, the secondary_close function might have already been cleaned up due to the previous failure. As long as the window is in the closing state, it will be recreated immediately.
        if self.secondary_close.is_none() {
            if !self.host_shutdown_requested {
                return;
            }
            self.secondary_close = Some(SecondaryCloseState {
                round_id: None,
                remaining_tabs: Default::default(),
                merging: false,
            });
        }
        let requests = self
            .workspace_runtime
            .panes()
            .filter_map(|(pane_id, pane)| {
                pane.session_id
                    .as_ref()
                    .map(|session_id| (pane_id.clone(), session_id.clone(), pane.phase))
            })
            .collect::<Vec<_>>();
        if requests.iter().any(|(_, _, phase)| {
            !matches!(
                phase,
                RuntimePanePhase::Ready | RuntimePanePhase::CloseFailed
            )
        }) {
            self.report_quit_failure(
                super::QuitIntent::Exit,
                "终端资源仍在处理，窗口未关闭。",
                cx,
            );
            self.cancel_secondary_close(cx);
            return;
        }
        let mut closing = Vec::with_capacity(requests.len());
        for (pane_id, session_id, _) in requests {
            match self.workspace_runtime.begin_close(&pane_id) {
                Ok(current) if current == session_id => {
                    self.cancel_workspace_session_input_for_close(&session_id, cx);
                    closing.push((pane_id, session_id));
                }
                _ => {
                    for (pane_id, session_id) in &closing {
                        let _ = self
                            .workspace_runtime
                            .mark_close_failed(pane_id, session_id);
                    }
                    self.report_quit_failure(
                        super::QuitIntent::Exit,
                        "终端关闭所有权已变化，窗口未关闭。",
                        cx,
                    );
                    self.cancel_secondary_close(cx);
                    return;
                }
            }
        }
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let retained = closing.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move {
                    let mut results = Vec::with_capacity(closing.len());
                    let deadline =
                        kerminal_application::sessions::SessionDeadline::from_std(deadline);
                    for (pane_id, session_id) in closing {
                        let outcome = sessions
                            .close_until(session_id.clone(), deadline)
                            .await
                            .map_err(|error| error.public_message().to_owned());
                        results.push((pane_id, session_id, outcome));
                    }
                    Ok(results)
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                let results = match result {
                    Ok(results) => results,
                    Err(error) => {
                        for (pane_id, session_id) in &retained {
                            let _ = root
                                .workspace_runtime
                                .mark_close_failed(pane_id, session_id);
                        }
                        root.report_quit_failure(
                            super::QuitIntent::Exit,
                            error.public_message().to_owned(),
                            cx,
                        );
                        root.cancel_secondary_close(cx);
                        return;
                    }
                };
                let mut failure = None;
                for (pane_id, session_id, outcome) in results {
                    match outcome {
                        Ok(()) => {
                            if let Some(watch) =
                                root.session_watch_cancellations.remove(&session_id)
                            {
                                watch.cancel();
                            }
                            if !matches!(
                                root.workspace_runtime
                                    .remove_closed_session(&pane_id, &session_id),
                                Ok(true)
                            ) {
                                failure = Some("终端已关闭，但窗口资源状态未能清理。".to_owned());
                            }
                        }
                        Err(message) => {
                            let _ = root
                                .workspace_runtime
                                .mark_close_failed(&pane_id, &session_id);
                            failure = Some(message);
                        }
                    }
                }
                if let Some(message) = failure {
                    root.report_quit_failure(super::QuitIntent::Exit, message, cx);
                    root.cancel_secondary_close(cx);
                    return;
                }
                let Some(state) = root.secondary_close.take() else {
                    return;
                };
                let WindowRole::Secondary { window_id } = root.window_role else {
                    return;
                };
                match state.round_id {
                    Some(round_id) => cx.emit(RootViewEvent::SecondaryWindowCloseReadyForRound {
                        window_id,
                        round_id,
                    }),
                    None => cx.emit(RootViewEvent::SecondaryWindowCloseReady { window_id }),
                }
            });
        })
        .detach();
    }

    /// After the desktop target is successfully created, the atomic installation process for the controller will begin. If any pre-checking fails, a unique identifier will be reserved for the source window.
    ///
    /// @author kongweiguang
    pub fn accept_window_transfer(
        &mut self,
        transfer: &DetachedTabTransfer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.install_window_transfer(transfer, false, window, cx)
    }

    /// The source window only restores the original order and focus when the same transaction fails, thereby avoiding rolling back updated transactions due to late failures.
    ///
    /// @author kongweiguang
    pub fn rollback_window_transfer(
        &mut self,
        transfer: &DetachedTabTransfer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.pending_window_transfer.as_ref() != Some(transfer) {
            return false;
        }
        if !self.install_window_transfer(transfer, true, window, cx) {
            return false;
        }
        self.pending_window_transfer = None;
        self.status = Some(crate::locale::text(
            "无法移动标签，原终端已保留。",
            "The tab could not be moved; the original terminal was retained.",
        ));
        self.persist_workspace_snapshot(cx);
        if self
            .secondary_close
            .as_ref()
            .is_some_and(|state| state.merging)
        {
            self.cancel_secondary_close(cx);
        }
        true
    }

    /// The host releases the transaction handle and saves its persistent projection only after confirming that the target has received it.
    ///
    /// @author kongweiguang
    pub fn finish_window_transfer(
        &mut self,
        transfer: &DetachedTabTransfer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.pending_window_transfer.as_ref() != Some(transfer) || transfer.tab_id().is_some() {
            return false;
        }
        if !self
            .workspace_controller
            .as_mut()
            .is_some_and(|controller| controller.finish_terminal_tab_transfer())
        {
            self.status = Some("终端已交给目标窗口，但源工作区转移门禁未能解除。".into());
            cx.notify();
            return false;
        }
        self.pending_window_transfer = None;
        self.persist_workspace_snapshot(cx);
        self.refresh_workspace_views(cx);
        if self
            .secondary_close
            .as_ref()
            .is_some_and(|state| state.merging)
        {
            self.continue_secondary_merge(cx);
        } else if matches!(self.window_role, WindowRole::Secondary { .. })
            && self
                .workspace_controller
                .as_ref()
                .is_some_and(|controller| controller.snapshot().terminal_tabs.is_empty())
            && !self.sftp_workbench_tab_open
            && !self.preferences_tab_open
        {
            self.request_secondary_window_close(None, window, cx);
        }
        true
    }

    /// Both the controller and the runtime candidates undergo preliminary checks first. If they fail, the same payload is returned, without terminating the session or lease.
    ///
    /// @author kongweiguang
    fn install_window_transfer(
        &mut self,
        transfer: &DetachedTabTransfer,
        rollback: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(payload) = transfer.take() else {
            return false;
        };
        if self.host_shutdown_requested
            || self.workspace_controller.is_none()
            || !transfer_payload_is_complete(&payload)
            || !self
                .workspace_runtime
                .can_insert_detached_terminal_tab(&payload.runtime)
        {
            let _ = transfer.put_back(payload);
            return false;
        }
        let DetachedTabPayload {
            metadata,
            runtime,
            panes,
            bindings,
            subscriptions,
        } = payload;
        let tab_id = metadata.tab.id().clone();
        let original_snapshot = self
            .workspace_controller
            .as_ref()
            .map(|controller| controller.snapshot().clone());
        let accepted = self
            .workspace_controller
            .as_mut()
            .is_some_and(|controller| {
                controller
                    .insert_detached_terminal_tab(&metadata, rollback)
                    .is_ok()
            });
        if !accepted {
            let _ = transfer.put_back(DetachedTabPayload {
                metadata,
                runtime,
                panes,
                bindings,
                subscriptions,
            });
            return false;
        }
        if let Err((_, runtime)) = self.workspace_runtime.insert_detached_terminal_tab(runtime) {
            let runtime = *runtime;
            if let (Some(controller), Some(snapshot)) =
                (self.workspace_controller.as_mut(), original_snapshot)
            {
                let _ = controller.synchronize_snapshot(snapshot);
            }
            let _ = transfer.put_back(DetachedTabPayload {
                metadata,
                runtime,
                panes,
                bindings,
                subscriptions,
            });
            return false;
        }
        for binding in &bindings {
            let retired = self
                .workspace_runtime
                .pane_for_session(&binding.session_id)
                .and_then(|pane_id| self.workspace_runtime.pane(pane_id))
                .is_some_and(|pane| pane.retired_history_binding.as_ref() == Some(binding));
            if retired {
                self.terminal_view_bindings
                    .insert(binding.session_id.clone(), binding.clone());
            }
        }
        for (session_id, subscription) in subscriptions {
            let Some(pane_id) = self
                .workspace_runtime
                .pane_for_session(&session_id)
                .cloned()
            else {
                continue;
            };
            self.start_transferred_session_watch(
                tab_id.clone(),
                pane_id.clone(),
                session_id.clone(),
                subscription,
                cx,
            );
            self.restore_kept_workspace_pane_input(&tab_id, &pane_id, cx);
            self.refresh_session_reconnect_state(tab_id.clone(), pane_id, cx);
        }
        self.refresh_workspace_views(cx);
        let active = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.snapshot().active_tab_id.as_ref())
            == Some(&tab_id);
        // During a rollback, the original focus of the source window must be retained. In normal reception scenarios, the new tab is actively activated, and an inputable pane is selected.
        if active && !rollback {
            self.activate_workspace_tab(&tab_id, window, cx);
        }
        if !rollback {
            self.persist_workspace_snapshot(cx);
        }
        cx.notify();
        true
    }

    /// It utilizes the full lifecycle of the creation path when receiving pre-subscriptions, thereby avoiding situations where two windows observe different event semantics.
    ///
    /// @author kongweiguang
    fn start_transferred_session_watch(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        session_id: SessionId,
        subscription: SessionSubscription,
        cx: &mut Context<Self>,
    ) {
        let cancellation = CancellationToken::new();
        if let Some(previous) = self
            .session_watch_cancellations
            .insert(session_id.clone(), cancellation.clone())
        {
            previous.cancel();
        }
        self.watch_workspace_terminal_session(
            super::terminal_open::WorkspaceTerminalWatchRequest {
                tab_id,
                pane_id,
                session_id,
                subscription,
                cancellation,
                #[cfg(feature = "acceptance-metrics")]
                fresh_terminal_probe_pending: std::sync::Arc::new(
                    std::sync::atomic::AtomicBool::new(false),
                ),
            },
            cx,
        );
    }

    /// Please save the active agent, any unconfirmed operations, and other draft files before closing the window.
    ///
    /// @author kongweiguang
    fn window_close_associated_blocker(
        &self,
        tab_id: &TabId,
        cx: &mut Context<Self>,
    ) -> Option<&'static str> {
        if self.window_close_agent_blocked(tab_id, cx) {
            return Some("请先结束此标签的 Agent 会话并处理面板草稿或未完成操作。");
        }
        if self.window_transfer_broadcast_blocked(tab_id) {
            return Some("请先处理此标签的群发草稿、同步输入或未确认结果。");
        }
        self.window_transfer_tool_blocker(tab_id, cx)
    }

    /// The active panel and unconfirmed drafts cannot be released along with the clean, read-only cache. Please recheck these before transferring them.
    ///
    /// @author kongweiguang
    fn window_transfer_associated_blocker(
        &self,
        tab_id: &TabId,
        cx: &mut Context<Self>,
    ) -> Option<&'static str> {
        if self.window_transfer_agent_blocked(tab_id, cx) {
            return Some("请先结束此标签的 Agent 会话并处理面板草稿或未完成操作。");
        }
        if self.window_transfer_broadcast_blocked(tab_id) {
            return Some("请先处理此标签的群发草稿、同步输入或未确认结果。");
        }
        self.window_transfer_tool_blocker(tab_id, cx)
    }

    /// First, check the session FIFO, reconnect, and restore the gate. The target binding must come from a fixed Tab/Pane and cannot change with the current focus.
    ///
    /// @author kongweiguang
    fn window_transfer_sources(
        &self,
        tab_id: &TabId,
        cx: &mut Context<Self>,
    ) -> Result<Vec<(PaneId, SessionId)>, &'static str> {
        if let Some(message) = self.window_transfer_associated_blocker(tab_id, cx) {
            return Err(message);
        }
        if self.window_coordinator.is_none() {
            return Err("当前窗口尚未接入窗口协调器。");
        }
        if self.host_shutdown_requested
            || self.pending_quit_intent.is_some()
            || self.is_creating_session
            || self.pending_window_transfer.is_some()
        {
            return Err("请等待当前窗口操作完成后再移动标签。");
        }
        let controller = self
            .workspace_controller
            .as_ref()
            .ok_or("工作区尚未就绪。")?;
        if controller.pending_resource_operation().is_some()
            || controller.pending_close_batch_remaining_count().is_some()
            || matches!(controller.persistence_state(),
                crate::features::workspace_controller::WorkspacePersistenceState::Saving { .. }
                | crate::features::workspace_controller::WorkspacePersistenceState::Conflict { .. }
                | crate::features::workspace_controller::WorkspacePersistenceState::OutcomeUnknown { .. }
                | crate::features::workspace_controller::WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. })
            || self.workspace_runtime.orphan_cleanup_for_tab(tab_id).next().is_some()
        {
            return Err("请先完成工作区保存、关闭或待清理操作。");
        }
        let layout = controller
            .snapshot()
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == tab_id)
            .and_then(WorkspaceSessionTab::terminal_layout)
            .ok_or("目标终端标签已不存在。")?;
        let mut sources = Vec::new();
        for pane_id in layout.pane_ids() {
            let pane = self
                .workspace_runtime
                .pane(&pane_id)
                .ok_or("终端分屏运行态已失效。")?;
            let snapshot_target = controller
                .snapshot()
                .terminal_panes
                .iter()
                .find(|candidate| candidate.id == pane_id)
                .and_then(|candidate| candidate.target.as_ref());
            if secondary_plugin_target_blocked(self.window_role, pane.persisted.target.as_ref())
                || secondary_plugin_target_blocked(self.window_role, snapshot_target)
            {
                return Err("该终端依赖外部插件主机，无法移到禁用插件的副窗口。");
            }
            if pane.tab_id != *tab_id
                || matches!(
                    pane.phase,
                    RuntimePanePhase::Closing | RuntimePanePhase::CloseFailed
                )
                || self.workspace_resource_operations.contains_key(&pane_id)
            {
                return Err("请先完成此终端的资源操作。");
            }
            if let Some(session_id) = &pane.session_id {
                if !self.session_commands.is_idle(session_id)
                    || self.pane_input_binding_requests.contains_key(session_id)
                    || self
                        .session_action_projection(&pane_id)
                        .is_none_or(|action| action.busy)
                {
                    return Err("终端正在处理输入或连接变化，请稍后重试。");
                }
                sources.push((pane_id, session_id.clone()));
            } else if self.workspace_restore_cancellations.contains_key(&pane_id) {
                return Err("终端正在恢复，请稍后重试。");
            }
        }
        Ok(sources)
    }

    /// Subscribe to each original session before moving it; only pick up the source owner when all subscriptions are successful and identities remain consistent.
    ///
    /// @author kongweiguang
    pub(super) fn request_window_transfer(
        &mut self,
        tab_id: TabId,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.window_transfer_preparing.is_some() {
            self.status = Some("正在准备另一个标签的窗口转移。".into());
            cx.notify();
            return false;
        }
        let sources = match self.window_transfer_sources(&tab_id, cx) {
            Ok(sources) => sources,
            Err(message) => {
                self.status = Some(message.into());
                cx.notify();
                return false;
            }
        };
        self.window_transfer_preparing = Some(tab_id.clone());
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let expected = sources.clone();
        let requested_tab = tab_id.clone();
        let source_window = self.window_handle;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    let mut prepared = Vec::with_capacity(sources.len());
                    for (pane_id, session_id) in sources {
                        if cancellation.is_cancelled() {
                            return Err(AppError::cancelled("窗口转移已取消"));
                        }
                        let context = sessions
                            .terminal_command_context(session_id.clone())
                            .await?;
                        let owner = SessionOwner::Ui {
                            tab_id: requested_tab.clone(),
                            pane_id,
                        };
                        if context.session_id != session_id || context.owner != owner {
                            return Err(AppError::conflict("终端转移目标已发生变化"));
                        }
                        let subscription = sessions.subscribe(session_id.clone()).await?;
                        prepared.push((
                            UiSessionBinding {
                                session_id,
                                owner,
                                session_generation: context.session_generation,
                            },
                            subscription,
                        ));
                    }
                    Ok(prepared)
                })
                .await;
            let _ = cx.update_window(source_window, |_, window, app| {
                let _ = this.update(app, |root, cx| {
                    if root.window_transfer_preparing.as_ref() != Some(&tab_id) {
                        return;
                    }
                    root.window_transfer_preparing = None;
                    let prepared = match result {
                        Ok(prepared) => prepared,
                        Err(error) => {
                            root.status = Some(error.public_message().to_owned().into());
                            if root
                                .secondary_close
                                .as_ref()
                                .is_some_and(|state| state.merging)
                            {
                                root.cancel_secondary_close(cx);
                            }
                            cx.notify();
                            return;
                        }
                    };
                    let current_sources = match root.window_transfer_sources(&tab_id, cx) {
                        Ok(sources) => sources,
                        Err(message) => {
                            root.status = Some(message.into());
                            if root
                                .secondary_close
                                .as_ref()
                                .is_some_and(|state| state.merging)
                            {
                                root.cancel_secondary_close(cx);
                            }
                            cx.notify();
                            return;
                        }
                    };
                    if current_sources != expected
                        || prepared.iter().any(|(binding, _)| {
                            root.terminal_view_bindings
                                .get(&binding.session_id)
                                .is_some_and(|current| current != binding)
                        })
                    {
                        root.status = Some("终端状态已变化，请重新移动标签。".into());
                        if root
                            .secondary_close
                            .as_ref()
                            .is_some_and(|state| state.merging)
                        {
                            root.cancel_secondary_close(cx);
                        }
                        cx.notify();
                        return;
                    }
                    let metadata = match root
                        .workspace_controller
                        .as_mut()
                        .ok_or_else(|| AppError::conflict("工作区已关闭"))
                        .and_then(|controller| controller.detach_terminal_tab(&tab_id))
                    {
                        Ok(metadata) => metadata,
                        Err(error) => {
                            root.status = Some(error.public_message().to_owned().into());
                            if root
                                .secondary_close
                                .as_ref()
                                .is_some_and(|state| state.merging)
                            {
                                root.cancel_secondary_close(cx);
                            }
                            cx.notify();
                            return;
                        }
                    };
                    let runtime = match root.workspace_runtime.detach_terminal_tab(&tab_id) {
                        Ok(runtime) => runtime,
                        Err(_) => {
                            let restored =
                                root.workspace_controller
                                    .as_mut()
                                    .is_some_and(|controller| {
                                        controller
                                            .insert_detached_terminal_tab(&metadata, true)
                                            .is_ok()
                                    });
                            root.status = Some(if restored {
                                "终端运行态无法安全转移，原标签已保留。".into()
                            } else {
                                "终端仍由原窗口持有，但标签状态恢复失败。".into()
                            });
                            root.refresh_workspace_views(cx);
                            if root
                                .secondary_close
                                .as_ref()
                                .is_some_and(|state| state.merging)
                            {
                                root.cancel_secondary_close(cx);
                            }
                            cx.notify();
                            return;
                        }
                    };
                    let mut bindings = Vec::with_capacity(prepared.len());
                    let mut subscriptions = Vec::with_capacity(prepared.len());
                    for (binding, subscription) in prepared {
                        if let Some(watch) =
                            root.session_watch_cancellations.remove(&binding.session_id)
                        {
                            watch.cancel();
                        }
                        if let kerminal_domain::sessions::SessionOwner::Ui { pane_id, .. } =
                            &binding.owner
                        {
                            root.session_reconnect.cancel_for_pane(pane_id);
                            root.terminal_link_discovery_caches.remove(pane_id);
                        }
                        root.invalidate_pane_input_handler(&binding.session_id, cx);
                        if let Some(tools) = root.workspace_tools.remove(&binding.session_id) {
                            root.terminal_tools_runtime.cancel_source(tools.entity_id());
                        }
                        root.workspace_tool_subscriptions
                            .remove(&binding.session_id);
                        subscriptions.push((binding.session_id.clone(), subscription));
                        bindings.push(binding);
                    }
                    root.workspace_renders.remove(&tab_id);
                    root.workspace_render_subscriptions.remove(&tab_id);
                    let transfer =
                        DetachedTabTransfer::new(metadata, runtime, bindings, subscriptions);
                    root.pending_window_transfer = Some(transfer.clone());
                    root.refresh_workspace_views(cx);
                    root.reconcile_agent_panel_for_tab(window, cx);
                    root.reconcile_tab_tool_contents(window, cx);
                    match root.window_role {
                        WindowRole::Primary => {
                            cx.emit(RootViewEvent::DetachTabToNewWindow(transfer))
                        }
                        WindowRole::Secondary { .. } => {
                            cx.emit(RootViewEvent::MergeTabToPrimaryWindow(transfer))
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        true
    }
}
