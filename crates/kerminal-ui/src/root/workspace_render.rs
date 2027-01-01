//! The recursive split pane rendering adapter used by Root; it only consumes the projection and converts it into a layout intention.
//!
//! @author kongweiguang

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use gpui_kit::{
    AnyElement, AppContext as _, Bounds, ClickEvent, Context, Entity, EventEmitter, IntoElement,
    Pixels, Render, SharedString, Subscription, Window, component::button::Button, div, prelude::*,
    px,
};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionTarget,
    workspace::TerminalLayoutNode,
};
use kerminal_terminal::snapshot::RenderSnapshot;

use super::session_reconnect::SessionActionProjection;
use super::workspace_runtime::RuntimePanePhase;
use crate::{
    features::host_picker::HostPickerPopoverProjection,
    features::workspace_broadcast::PaneBroadcastProjection,
    features::workspace_controller::WorkspaceResourceOperation,
    features::workspace_panes::{
        PaneHeaderProjection, PaneMoreAction, PaneRecordingAction, PaneRecordingProjection,
        PaneSessionActionKind, PaneSessionActionProjection, SplitCandidatePreview,
        SplitCandidateProbeContext, WorkspacePaneEvent, WorkspacePaneRecordingEvent,
        WorkspacePaneSessionActionEvent, WorkspacePaneTerminalActionEvent, WorkspacePanes,
    },
    theme::ThemeTokens,
};

/// A single leaf node operates in a read-only mode; all actions involve sessions that are confirmed through service queries.
#[derive(Clone)]
pub(super) struct WorkspacePaneProjection {
    pub pane_id: PaneId,
    pub title: SharedString,
    pub session_id: Option<SessionId>,
    pub target: Option<SessionTarget>,
    pub snapshot: Option<RenderSnapshot>,
    pub status: Option<SharedString>,
    pub is_closing: bool,
    /// Only the candidate pane that has not been admitted can be displayed with a split pane cancel button.
    pub split_candidate_cancelable: bool,
    /// When ClosePane/CloseTab already has the pane in its possession, it prevents the same error state from being presented as an opportunity for retry.
    pub close_operation_pending: bool,
    /// The range for closing with failed receipts has been received. Only in this range will "Retry Closing" be displayed. For closures that are still in progress, only the status of "Waiting for Placeholder" will be shown.
    pub close_operation_failure: Option<CloseOperationFailureScope>,
    /// When the replacement directory has not been confirmed, keep the directory in the action slot to prevent copying the directory of the previous process.
    pub split_enabled: bool,
    /// The only action required for reconnection in the current pane. The stable state is derived from service observations, while ongoing operations still use the same attempt.
    pub session_action: Option<SessionActionProjection>,
    /// Service observation confirms that the session has been terminated or failed. The text is read-only, and the title bar must indicate a visible way to reconnect.
    pub session_disconnected: bool,
    pub broadcast: PaneBroadcastProjection,
    pub recording: PaneRecordingProjection,
}

/// The precise range of failed closures determines the placeholder actions: retaining the terminal at the pane level, and retaining the entire tab at the tab level.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CloseOperationFailureScope {
    Pane,
    Tab,
}

/// Only the pane intentions that require business processing are returned to the Root. Sessions are not created or closed at the render layer.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum WorkspaceRenderEvent {
    Pane {
        tab_id: TabId,
        event: WorkspacePaneEvent,
    },
    RetryPane {
        tab_id: TabId,
        pane_id: PaneId,
    },
    /// The ClosePane that has received a failure receipt can be explicitly abandoned by the user. The actual session remains intact, and only the gate is closed.
    KeepPane {
        tab_id: TabId,
        pane_id: PaneId,
    },
    /// Failure. CloseTab provides a tab-level exit on any placeholder, preserving all tabs/sessions.
    KeepTab {
        tab_id: TabId,
        pane_id: PaneId,
    },
    ReconnectPane {
        tab_id: TabId,
        pane_id: PaneId,
        binding: UiSessionBinding,
    },
    CancelReconnect {
        tab_id: TabId,
        pane_id: PaneId,
        binding: UiSessionBinding,
        /// Reconnect manually with the corresponding attempt_id; automatic reconnection in the background is set to None.
        attempt_id: Option<u64>,
    },
    CancelSplitCandidate {
        preview: SplitCandidatePreview,
    },
    /// The actions triggered by the "More Terminal Operations" menu at the page header, including the tab and pane that are fixed to be triggered at certain times. These actions are confirmed by the Root before being distributed to other components.
    TerminalAction {
        tab_id: TabId,
        pane_id: PaneId,
        action: PaneMoreAction,
    },
    /// The Record button triggers actions such as start/stop, format selection, directory navigation, and access to the recording panel. These actions also cause the tab and pane to change accordingly when triggered.
    RecordingAction {
        tab_id: TabId,
        pane_id: PaneId,
        action: PaneRecordingAction,
    },
}

/// The content of each leaf is created by Root using specific PaneId, SessionId, and snapshot.
type PaneContentRenderer = dyn for<'a> Fn(
        &WorkspacePaneProjection,
        Option<SplitCandidateProbeContext>,
        &mut Window,
        &mut Context<'a, WorkspacePanes>,
    ) -> AnyElement
    + 'static;

/// Send the retry button from the pane back to WorkspaceRender, so that leaf nodes cannot access the Root service.
type RetryEmitter = dyn for<'a> Fn(TabId, PaneId, &mut Context<'a, WorkspacePanes>) + 'static;

/// Return the explicit reconnection action to Root; the view only carries the identity bindings obtained from real-time service queries.
type ReconnectEmitter =
    dyn for<'a> Fn(WorkspaceRenderEvent, &mut Context<'a, WorkspacePanes>) + 'static;

/// Candidates, source measurements, and interactive locks are all processed as read-only projections within the same batch. This ensures that updates are not missed, and old frames are not used repeatedly.
pub(super) struct SplitCandidateRenderContext {
    pub preview: Option<SplitCandidatePreview>,
    pub source_bounds: Option<(u64, Bounds<Pixels>)>,
    pub interaction_locked: bool,
}

/// The layout, session, and anchored popovers originate from the same root snapshot. Creating and refreshing them share the same batch of projections to avoid missing any identities.
pub(super) struct WorkspaceRenderProjection {
    pub layout: TerminalLayoutNode,
    pub focused_pane: PaneId,
    pub panes: Vec<WorkspacePaneProjection>,
    pub candidate: SplitCandidateRenderContext,
    pub host_picker: Option<HostPickerPopoverProjection>,
}

/// Connect the root layout and the read-only data of each pane to the existing WorkspacePanes. Do not replicate the recursive split or resize logic.
pub(super) struct WorkspaceRender {
    tab_id: TabId,
    projections: Rc<RefCell<ProjectionIndex>>,
    host_picker: Rc<RefCell<Option<HostPickerPopoverProjection>>>,
    panes: Entity<WorkspacePanes>,
    _pane_subscription: Subscription,
    _pane_session_action_subscription: Subscription,
    _pane_terminal_action_subscription: Subscription,
    _pane_recording_subscription: Subscription,
}

impl EventEmitter<WorkspaceRenderEvent> for WorkspaceRender {}

impl WorkspaceRender {
    /// Create a stable pane event bridge; the title, split pane functionality, and content share
    /// the same projection, avoiding any operational entrances left by old directory frames.
    /// Candidate contexts are transferred in batches, and persistent pane entities retain their
    /// focus and layout identity.
    ///
    /// @author kongweiguang
    pub(super) fn new(
        tab_id: TabId,
        projection: WorkspaceRenderProjection,
        pane_renderer: impl for<'a> Fn(
            &WorkspacePaneProjection,
            Option<SplitCandidateProbeContext>,
            &mut Window,
            &mut Context<'a, WorkspacePanes>,
        ) -> AnyElement
        + 'static,
        cx: &mut Context<Self>,
    ) -> Self {
        let WorkspaceRenderProjection {
            layout,
            focused_pane,
            panes: projections,
            candidate,
            host_picker,
        } = projection;
        let projection_index = Rc::new(RefCell::new(ProjectionIndex::build(
            &layout,
            &focused_pane,
            projections,
        )));
        let host_picker_projection = Rc::new(RefCell::new(host_picker));
        let pane_renderer: Rc<PaneContentRenderer> = Rc::new(pane_renderer);
        let parent = cx.weak_entity();
        let retry_parent = parent.clone();
        let retry_emitter: Rc<RetryEmitter> = Rc::new(move |tab_id, pane_id, cx| {
            let _ = retry_parent.update(cx, |_, cx| {
                cx.emit(WorkspaceRenderEvent::RetryPane { tab_id, pane_id });
            });
        });
        let reconnect_parent = parent.clone();
        let reconnect_emitter: Rc<ReconnectEmitter> = Rc::new(move |event, cx| {
            let _ = reconnect_parent.update(cx, |_, cx| cx.emit(event));
        });
        let pane_index = Rc::clone(&projection_index);
        let pane_content = Rc::clone(&pane_renderer);
        let pane_retry = Rc::clone(&retry_emitter);
        let pane_reconnect = Rc::clone(&reconnect_emitter);
        let pane_tab_id = tab_id.clone();
        let pane_projection = PaneProjectionContext {
            tab_id: pane_tab_id,
            projections: pane_index,
            renderer: pane_content,
            retry_emitter: pane_retry,
            reconnect_emitter: pane_reconnect,
        };
        let initial_layout = layout.clone();
        let initial_focus = focused_pane.clone();
        let title_index = Rc::clone(&projection_index);
        let header_host_picker = Rc::clone(&host_picker_projection);
        let header_tab_id = tab_id.clone();
        let panes = cx.new(|_| {
            WorkspacePanes::new(
                layout,
                focused_pane,
                move |pane_id, probe_context, window, cx| {
                    render_pane_projection(&pane_projection, pane_id, probe_context, window, cx)
                },
                move |pane_id| match title_index.borrow().lookup(pane_id) {
                    Ok(projection) => PaneHeaderProjection {
                        title: projection.title.clone(),
                        split_enabled: projection.split_enabled,
                        session_action: pane_session_action_projection(&projection),
                        host_picker: header_host_picker.borrow().clone().filter(|picker| {
                            picker.request.tab_id == header_tab_id
                                && picker.request.pane_id == *pane_id
                        }),
                        broadcast: projection.broadcast,
                        recording: projection.recording,
                        session_disconnected: projection.session_disconnected,
                        candidate_failed: pane_surface_state(&projection)
                            == PaneSurfaceState::Failed,
                    },
                    Err(_) => PaneHeaderProjection {
                        title: crate::locale::text("本地终端", "Local terminal"),
                        split_enabled: false,
                        session_action: None,
                        host_picker: None,
                        broadcast: PaneBroadcastProjection::default(),
                        recording: PaneRecordingProjection::default(),
                        session_disconnected: false,
                        candidate_failed: false,
                    },
                },
            )
        });
        let event_tab_id = tab_id.clone();
        let pane_subscription =
            cx.subscribe(&panes, move |_, _, event: &WorkspacePaneEvent, cx| {
                cx.emit(WorkspaceRenderEvent::Pane {
                    tab_id: event_tab_id.clone(),
                    event: event.clone(),
                });
            });
        let action_tab_id = tab_id.clone();
        let action_projection = Rc::clone(&projection_index);
        let pane_session_action_subscription = cx.subscribe(
            &panes,
            move |_, _, event: &WorkspacePaneSessionActionEvent, cx| {
                let Some(validated) = action_projection
                    .borrow()
                    .lookup(&event.pane_id)
                    .ok()
                    .and_then(|projection| validated_pane_session_action(&projection, event))
                else {
                    return;
                };
                match validated {
                    PaneSessionActionKind::Reconnect => {
                        cx.emit(WorkspaceRenderEvent::ReconnectPane {
                            tab_id: action_tab_id.clone(),
                            pane_id: event.pane_id.clone(),
                            binding: event.binding.clone(),
                        });
                    }
                    PaneSessionActionKind::CancelReconnect => {
                        cx.emit(WorkspaceRenderEvent::CancelReconnect {
                            tab_id: action_tab_id.clone(),
                            pane_id: event.pane_id.clone(),
                            binding: event.binding.clone(),
                            attempt_id: event.attempt_id,
                        });
                    }
                }
            },
        );
        let terminal_action_tab_id = tab_id.clone();
        let terminal_action_projection = Rc::clone(&projection_index);
        let pane_terminal_action_subscription = cx.subscribe(
            &panes,
            move |_, _, event: &WorkspacePaneTerminalActionEvent, cx| {
                if terminal_action_projection
                    .borrow()
                    .lookup(&event.pane_id)
                    .is_err()
                {
                    return;
                }
                cx.emit(WorkspaceRenderEvent::TerminalAction {
                    tab_id: terminal_action_tab_id.clone(),
                    pane_id: event.pane_id.clone(),
                    action: event.action,
                });
            },
        );
        let recording_tab_id = tab_id.clone();
        let recording_projection = Rc::clone(&projection_index);
        let pane_recording_subscription = cx.subscribe(
            &panes,
            move |_, _, event: &WorkspacePaneRecordingEvent, cx| {
                if recording_projection
                    .borrow()
                    .lookup(&event.pane_id)
                    .is_err()
                {
                    return;
                }
                cx.emit(WorkspaceRenderEvent::RecordingAction {
                    tab_id: recording_tab_id.clone(),
                    pane_id: event.pane_id.clone(),
                    action: event.action,
                });
            },
        );
        panes.update(cx, |panes, cx| {
            panes.set_projection(
                initial_layout,
                initial_focus,
                candidate.preview,
                candidate.source_bounds,
                candidate.interaction_locked,
                cx,
            );
        });

        Self {
            tab_id,
            projections: projection_index,
            host_picker: host_picker_projection,
            panes,
            _pane_subscription: pane_subscription,
            _pane_session_action_subscription: pane_session_action_subscription,
            _pane_terminal_action_subscription: pane_terminal_action_subscription,
            _pane_recording_subscription: pane_recording_subscription,
        }
    }

    /// The candidate context is replaced together with the layout. The pane entity is retained to avoid resetting the resizer or causing misalignment during snapshot refresh.
    pub(super) fn set_projection(
        &mut self,
        projection: WorkspaceRenderProjection,
        cx: &mut Context<Self>,
    ) {
        let WorkspaceRenderProjection {
            layout,
            focused_pane,
            panes: projections,
            candidate,
            host_picker,
        } = projection;
        *self.projections.borrow_mut() =
            ProjectionIndex::build(&layout, &focused_pane, projections);
        *self.host_picker.borrow_mut() = host_picker;
        self.panes.update(cx, |panes, cx| {
            panes.set_projection(
                layout,
                focused_pane,
                candidate.preview,
                candidate.source_bounds,
                candidate.interaction_locked,
                cx,
            );
        });
        cx.notify();
    }

    /// When the state of the temporary terminal changes, the pane entity holding the Canvas will be awakened, preventing only the outer layer from being redrawn.
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_pane_contents(&mut self, cx: &mut Context<Self>) {
        self.panes
            .update(cx, |panes, cx| panes.invalidate_pane_contents(cx));
    }

    /// Switch the temporary zoom in within the pane view of the tag itself, without modifying the reducer or persisting the snapshot.
    ///
    /// @author kongweiguang
    pub(super) fn toggle_pane_zoom(&mut self, pane_id: &PaneId, cx: &mut Context<Self>) -> bool {
        self.panes
            .update(cx, |panes, cx| panes.toggle_pane_zoom(pane_id, cx))
    }

    /// The control's cache is only refreshed after the reduction factor is received via the keyboard. For normal dragging operations, the original state remains intact.
    ///
    /// @author kongweiguang
    pub(super) fn reset_resizable_after_keyboard(&mut self, cx: &mut Context<Self>) {
        self.panes
            .update(cx, |panes, cx| panes.reset_resizable_after_keyboard(cx));
    }

    /// Before changing the topology, Root reads the actual slot bounds of the source device, which are used by the candidate resizer to determine the size of the first frame.
    ///
    /// @author kongweiguang
    pub(super) fn measured_pane_bounds(
        &self,
        pane_id: &PaneId,
        cx: &gpui_kit::App,
    ) -> Option<(u64, Bounds<Pixels>)> {
        self.panes.read(cx).measured_pane_bounds(pane_id)
    }

    /// Perform precise candidate selection and layout generation comparisons for deferred measurements, to avoid accepting late frames based solely on the new pane ID.
    ///
    /// @author kongweiguang
    pub(super) fn split_candidate_matches(
        &self,
        preview: &SplitCandidatePreview,
        layout_generation: u64,
        cx: &gpui_kit::App,
    ) -> bool {
        self.panes
            .read(cx)
            .candidate_matches(preview, layout_generation)
    }
}

impl Render for WorkspaceRender {
    /// Synchronously display projection prompts; the split pane and placeholder states each draw a unique surface, while the intermediate container remains transparent without any duplicate accumulation.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let has_issues = self.projections.borrow().has_issues();
        let mut root = div()
            .id(format!("workspace-render-{}", self.tab_id.as_str()))
            .w_full()
            .h_full()
            .flex()
            .flex_col()
            .overflow_hidden();

        if has_issues {
            root = root.child(
                div()
                    .id("workspace-projection-warning")
                    .w_full()
                    .px_3()
                    .py_1()
                    .bg(theme.sidebar)
                    .text_color(theme.error)
                    .child(crate::locale::text(
                        "分屏布局与会话状态尚未同步，部分分屏暂不可用。",
                        "Pane layout and session state are out of sync; some panes are unavailable.",
                    )),
            );
        }

        root.child(self.panes.clone())
    }
}

/// Map the layout and running state lists to their corresponding PaneIds. Any duplicate or redundant data should not be assigned to other leaf nodes.
struct ProjectionIndex {
    by_pane: BTreeMap<PaneId, WorkspacePaneProjection>,
    expected: BTreeSet<PaneId>,
    missing: BTreeSet<PaneId>,
    duplicates: BTreeSet<PaneId>,
    unexpected_count: usize,
    layout_valid: bool,
    focus_valid: bool,
}

impl ProjectionIndex {
    /// Discard duplicate entries and those that do not belong to any layout, to prevent changes in the list order. Do not include old session snapshots in the error pane.
    fn build(
        layout: &TerminalLayoutNode,
        focused_pane: &PaneId,
        projections: Vec<WorkspacePaneProjection>,
    ) -> Self {
        let layout_valid = layout.validate().is_ok();
        let expected = layout.pane_ids().into_iter().collect::<BTreeSet<_>>();
        let focus_valid = expected.contains(focused_pane);
        let mut by_pane = BTreeMap::new();
        let mut duplicates = BTreeSet::new();
        let mut unexpected_count = 0;

        for projection in projections {
            let pane_id = projection.pane_id.clone();
            if !expected.contains(&pane_id) {
                unexpected_count += 1;
                continue;
            }
            if duplicates.contains(&pane_id) {
                continue;
            }
            if by_pane.insert(pane_id.clone(), projection).is_some() {
                by_pane.remove(&pane_id);
                duplicates.insert(pane_id);
            }
        }

        let missing = expected
            .iter()
            .filter(|pane_id| !by_pane.contains_key(*pane_id) && !duplicates.contains(*pane_id))
            .cloned()
            .collect();

        Self {
            by_pane,
            expected,
            missing,
            duplicates,
            unexpected_count,
            layout_valid,
            focus_valid,
        }
    }

    /// Check whether the root projection and the current layout are complete. If there are any abnormalities, notify the user instead of guessing about missing resources.
    fn has_issues(&self) -> bool {
        !self.layout_valid
            || !self.focus_valid
            || !self.missing.is_empty()
            || !self.duplicates.is_empty()
            || self.unexpected_count != 0
    }

    /// Search for projections that are precisely associated with the “leaf” identity. Unknown or ambiguous items will be reported as failed.
    ///
    /// @author kongweiguang
    fn lookup(&self, pane_id: &PaneId) -> Result<WorkspacePaneProjection, ProjectionLookupError> {
        if self.duplicates.contains(pane_id) {
            return Err(ProjectionLookupError::Duplicate);
        }
        if self.missing.contains(pane_id) || !self.expected.contains(pane_id) {
            return Err(ProjectionLookupError::Missing);
        }
        self.by_pane
            .get(pane_id)
            .cloned()
            .ok_or(ProjectionLookupError::Missing)
    }
}

/// The query mechanism distinguishes between duplicate identities and data that has not yet been processed. Successful projections are indicated by the “Ok” status in the Result object, thereby avoiding unnecessary manual processing of large amounts of data.
///
/// @author kongweiguang
enum ProjectionLookupError {
    Missing,
    Duplicate,
}

/// Fold the service observation into a single “Reconnect” slot in the title bar; convert ongoing tasks in the same slot to cancel.
///
/// Both manual reconnection and automatic reconnection in the background allow cancellation. Only those cleanup tasks that cannot be canceled will be displayed as being busy.
///
/// @author kongweiguang
fn pane_session_action_projection(
    projection: &WorkspacePaneProjection,
) -> Option<PaneSessionActionProjection> {
    let action = projection.session_action.as_ref()?;
    let can_cancel = action.attempt_id.is_some() || action.auto_reconnecting;
    Some(PaneSessionActionProjection {
        binding: action.binding.clone(),
        kind: if can_cancel {
            PaneSessionActionKind::CancelReconnect
        } else {
            PaneSessionActionKind::Reconnect
        },
        enabled: !action.cancelling && (!action.busy || can_cancel),
        busy: action.busy,
        attempt_id: action.attempt_id,
        auto_reconnecting: action.auto_reconnecting,
        attempt: action.attempt,
        max_attempts: action.max_attempts,
        last_error: action.last_error.clone(),
    })
}

/// Clicking the receipt must correspond to the current render batch and attempt, to prevent old actions from affecting subsequent connections.
///
/// @author kongweiguang
fn validated_pane_session_action(
    projection: &WorkspacePaneProjection,
    event: &WorkspacePaneSessionActionEvent,
) -> Option<PaneSessionActionKind> {
    match event.kind {
        PaneSessionActionKind::Reconnect => projection
            .session_action
            .as_ref()
            .filter(|action| {
                action.binding == event.binding && action.attempt_id.is_none() && !action.busy
            })
            .map(|_| PaneSessionActionKind::Reconnect),
        PaneSessionActionKind::CancelReconnect => projection
            .session_action
            .as_ref()
            .filter(|action| {
                action.binding == event.binding
                    && !action.cancelling
                    && ((action.attempt_id.is_some() && event.attempt_id == action.attempt_id)
                        || (action.attempt_id.is_none()
                            && action.auto_reconnecting
                            && event.attempt_id.is_none()))
            })
            .map(|_| PaneSessionActionKind::CancelReconnect),
    }
}

/// Only when the real session ID is paired with the terminal snapshot of the same ID, can Root draw the interaction canvas for that pane.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PaneSurfaceState {
    Ready,
    Restoring,
    Failed,
    SnapshotSessionMismatch,
    Closing,
}

/// In the surface category, "status" represents failure; "Pending without admission" should only
/// undergo Restoring and measurement processes, without generating false errors. Any recorded real
/// errors, failures, or closures that are marked as fallback should be retained, and resources
/// should not be wasted to start the probe.
///
/// @author kongweiguang
pub(super) fn workspace_pane_projection_status(
    phase: Option<RuntimePanePhase>,
    status: Option<SharedString>,
) -> Option<SharedString> {
    status.or_else(|| match phase {
        Some(RuntimePanePhase::RestoreFailed) => Some(crate::locale::text(
            "此分屏恢复失败，可重试。",
            "This pane failed to restore and can be retried.",
        )),
        Some(RuntimePanePhase::CloseFailed) => Some(crate::locale::text(
            "终端未能关闭，可重试关闭。",
            "The terminal did not close and can be retried.",
        )),
        Some(RuntimePanePhase::Closing) => {
            Some(crate::locale::text("正在关闭此分屏…", "Closing this pane…"))
        }
        _ => None,
    })
}

/// Only those close operations that are still ongoing will have their messages displayed. The “CloseFailed” status must still include information about the failure reasons and hints for retrying.
///
/// @author kongweiguang
pub(super) const fn workspace_pane_is_closing(phase: Option<RuntimePanePhase>) -> bool {
    matches!(phase, Some(RuntimePanePhase::Closing))
}

/// Temporary prompts that are disabled can be overridden; in case of failures, it’s necessary to display any remaining errors and instructions for retrying.
///
/// @author kongweiguang
fn workspace_pane_status_banner(
    status: Option<SharedString>,
    is_closing: bool,
) -> Option<SharedString> {
    if is_closing {
        Some(crate::locale::text("正在关闭此分屏…", "Closing this pane…"))
    } else {
        status
    }
}

/// Based on the visible resource status classification panel, it is necessary to avoid displaying late snapshots or fake retry completion states from other sessions.
fn pane_surface_state(projection: &WorkspacePaneProjection) -> PaneSurfaceState {
    classify_surface_state(
        projection.session_id.as_ref(),
        projection
            .snapshot
            .as_ref()
            .map(|snapshot| &snapshot.session_id),
        projection.status.is_some(),
        projection.is_closing,
    )
}

/// The pure state transition is shared for render and unit testing purposes. The closed state takes precedence over the snapshot, and displays should not be shown if the identities do not match.
fn classify_surface_state(
    session_id: Option<&SessionId>,
    snapshot_session_id: Option<&SessionId>,
    has_error: bool,
    is_closing: bool,
) -> PaneSurfaceState {
    match (session_id, snapshot_session_id) {
        (Some(session_id), Some(snapshot_session_id)) if session_id != snapshot_session_id => {
            PaneSurfaceState::SnapshotSessionMismatch
        }
        _ if is_closing => PaneSurfaceState::Closing,
        (Some(session_id), Some(snapshot_session_id)) if session_id == snapshot_session_id => {
            PaneSurfaceState::Ready
        }
        _ if has_error => PaneSurfaceState::Failed,
        _ => PaneSurfaceState::Restoring,
    }
}

/// The same group of `WorkspacePanes` shares rendering dependencies, avoiding the need to repeatedly pass the entire context for each pane.
///
/// @author kongweiguang
struct PaneProjectionContext {
    tab_id: TabId,
    projections: Rc<RefCell<ProjectionIndex>>,
    renderer: Rc<PaneContentRenderer>,
    retry_emitter: Rc<RetryEmitter>,
    reconnect_emitter: Rc<ReconnectEmitter>,
}

/// The canvas injected by Root is drawn using the precise pane projection method. Any failures in the closing operation must be stopped at the placeholder layer to prevent reusing it for recovery or candidate measurements.
///
/// @author kongweiguang
fn render_pane_projection(
    context: &PaneProjectionContext,
    pane_id: &PaneId,
    probe_context: Option<SplitCandidateProbeContext>,
    window: &mut Window,
    cx: &mut Context<WorkspacePanes>,
) -> AnyElement {
    let tab_id = &context.tab_id;
    let projections = &context.projections;
    let renderer = &context.renderer;
    let retry_emitter = &context.retry_emitter;
    let reconnect_emitter = &context.reconnect_emitter;
    let lookup = projections.borrow().lookup(pane_id);
    let projection = match lookup {
        Ok(projection) => projection,
        Err(ProjectionLookupError::Missing) => {
            return render_placeholder(
                pane_id,
                crate::locale::text(
                    "此分屏状态尚未到达，暂不可显示。",
                    "This pane state has not arrived yet and cannot be displayed.",
                ),
                None,
                tab_id,
                retry_emitter,
                window,
                cx,
            );
        }
        Err(ProjectionLookupError::Duplicate) => {
            return render_placeholder(
                pane_id,
                crate::locale::text(
                    "此分屏收到重复会话状态，已暂停绘制。",
                    "Duplicate session state was received for this pane; rendering is paused.",
                ),
                None,
                tab_id,
                retry_emitter,
                window,
                cx,
            );
        }
    };

    if close_operation_blocks_retry_or_measurement(&projection, probe_context.is_some()) {
        // Failure. Show the actual reason for the failure, and provide options for "retrying the
        // closure" or keeping the exit option available. Closures that are still in progress do not
        // have a failure report, so they continue to wait in a non-retryable state as a
        // placeholder.
        let message = projection.status.clone().unwrap_or_else(|| {
            crate::locale::text(
                "此分屏仍由关闭操作处理，请从关闭/清理入口继续。",
                "This pane is still owned by a close operation. Continue from the close or cleanup controls.",
            )
        });
        if let Some(scope) = projection.close_operation_failure {
            return render_close_failure_placeholder(
                PlaceholderCloseFailure {
                    pane_id,
                    message,
                    scope,
                    tab_id,
                    retry_emitter,
                    event_emitter: reconnect_emitter,
                },
                window,
                cx,
            );
        }
        return render_placeholder(pane_id, message, None, tab_id, retry_emitter, window, cx);
    }

    if let Some(probe_context) = probe_context {
        if pane_id != &probe_context.preview.pane_id {
            return render_placeholder(
                pane_id,
                crate::locale::text(
                    "分屏测量目标已变化，此占位不会启动终端。",
                    "The split measurement target changed; this placeholder will not start a terminal.",
                ),
                None,
                tab_id,
                retry_emitter,
                window,
                cx,
            );
        }
        if let Some(retry_pane) = candidate_retry_pane(&projection, pane_id) {
            return render_placeholder(
                pane_id,
                projection.status.clone().unwrap_or_else(|| {
                    crate::locale::text(
                        "新分屏启动失败，可安全重试。",
                        "The new pane could not start and can be safely retried.",
                    )
                }),
                Some(retry_pane),
                tab_id,
                retry_emitter,
                window,
                cx,
            );
        }
        if matches!(
            pane_surface_state(&projection),
            PaneSurfaceState::Closing | PaneSurfaceState::SnapshotSessionMismatch
        ) {
            return render_placeholder(
                pane_id,
                projection.status.clone().unwrap_or_else(|| {
                    crate::locale::text(
                        "分屏资源正在收尾，测量已暂停。",
                        "Split resources are being finalized; measurement is paused.",
                    )
                }),
                None,
                tab_id,
                retry_emitter,
                window,
                cx,
            );
        }
        // Failed candidates may still have retained their session IDs or be in an orphaned state.
        // In such cases, it’s essential to clearly indicate the actual reasons for the failures. We
        // cannot continue using the “verifying” status to conceal the errors that users have
        // already seen.
        let message = projection.status.clone().unwrap_or_else(|| {
            crate::locale::text(
                "正在校验分屏布局；持续未完成时可取消后重试。",
                "Checking the split layout; cancel and retry if it does not finish.",
            )
        });
        // Regardless of whether the measurement has been admitted or not, a visible exit must be
        // left when creating a split pane: for those that have not been admitted, the candidate
        // should be immediately canceled; for those that have been admitted, the entrance should be
        // closed normally. The Root will cancel the ongoing creation and wait for the cleanup
        // receipt to ensure that placeholder pages can be properly cleaned up.
        let cancel = Some(PlaceholderCancel {
            pane_id: pane_id.clone(),
            preview: probe_context.preview.clone(),
            discard_candidate: projection.split_candidate_cancelable,
            emitter: reconnect_emitter,
        });
        let probe = renderer(&projection, Some(probe_context), window, cx);
        return render_placeholder_with_probe(
            PlaceholderProbePresentation {
                pane_id,
                message,
                cancel,
                tab_id,
                retry_emitter,
            },
            probe,
            window,
            cx,
        );
    }

    match pane_surface_state(&projection) {
        PaneSurfaceState::Ready => render_ready_pane(&projection, renderer, window, cx),
        PaneSurfaceState::Closing => {
            if projection.session_id.is_some() && projection.snapshot.is_some() {
                render_ready_pane(&projection, renderer, window, cx)
            } else {
                render_placeholder(
                    pane_id,
                    crate::locale::text("正在关闭此分屏…", "Closing this pane…"),
                    None,
                    tab_id,
                    retry_emitter,
                    window,
                    cx,
                )
            }
        }
        PaneSurfaceState::Restoring => {
            let message =
                crate::locale::text("正在恢复此分屏的会话…", "Restoring this pane session…");
            render_placeholder_with_probe(
                PlaceholderProbePresentation {
                    pane_id,
                    message,
                    cancel: None,
                    tab_id,
                    retry_emitter,
                },
                renderer(&projection, None, window, cx),
                window,
                cx,
            )
        }
        PaneSurfaceState::Failed => render_placeholder(
            pane_id,
            projection.status.clone().unwrap_or_else(|| {
                crate::locale::text("此分屏恢复失败。", "This pane could not be restored.")
            }),
            projection
                .target
                .as_ref()
                .map(|_| projection.pane_id.clone()),
            tab_id,
            retry_emitter,
            window,
            cx,
        ),
        PaneSurfaceState::SnapshotSessionMismatch => render_placeholder(
            pane_id,
            crate::locale::text(
                "终端快照与当前会话不匹配，已停止显示。",
                "The terminal snapshot does not match this session and was hidden.",
            ),
            None,
            tab_id,
            retry_emitter,
            window,
            cx,
        ),
    }
}

/// When the close operation has a failure pane, recovery retries are prohibited; candidate
/// measurements cannot be initiated when the owner has not converged. Closes that have received
/// failure receipts will enter the placeholder state even if the session/snapshot is still
/// retained. Otherwise, retry/reservation actions will be obscured by the normal terminal text.
///
/// @author kongweiguang
fn close_operation_blocks_retry_or_measurement(
    projection: &WorkspacePaneProjection,
    has_candidate_probe: bool,
) -> bool {
    projection.close_operation_pending
        && (has_candidate_probe
            || projection.close_operation_failure.is_some()
            || pane_surface_state(projection) == PaneSurfaceState::Failed)
}

/// Precisely associate the shutdown operation with the split pane to avoid its transient failure overwriting another recovery/split pane operation.
///
/// @author kongweiguang
pub(super) fn close_operation_targets_pane(
    operation: Option<&WorkspaceResourceOperation>,
    pane_id: &PaneId,
) -> bool {
    match operation {
        Some(WorkspaceResourceOperation::ClosePane {
            pane_id: closing_pane,
            ..
        }) => closing_pane == pane_id,
        Some(WorkspaceResourceOperation::CloseTab { pane_ids, .. }) => {
            pane_ids.iter().any(|closing_pane| closing_pane == pane_id)
        }
        Some(WorkspaceResourceOperation::CreatePane { .. }) | None => false,
    }
}

/// Failed closures are retained based on the pane to which they belong. Closures that are still in progress do not have any failure notifications, so there is no way to display an exit option for such closures.
///
/// @author kongweiguang
pub(super) fn close_operation_failure_scope(
    failed_operation: Option<&WorkspaceResourceOperation>,
    pane_id: &PaneId,
) -> Option<CloseOperationFailureScope> {
    match failed_operation {
        Some(WorkspaceResourceOperation::ClosePane {
            pane_id: closing_pane,
            ..
        }) if closing_pane == pane_id => Some(CloseOperationFailureScope::Pane),
        Some(WorkspaceResourceOperation::CloseTab { pane_ids, .. })
            if pane_ids.iter().any(|closing_pane| closing_pane == pane_id) =>
        {
            Some(CloseOperationFailureScope::Tab)
        }
        Some(WorkspaceResourceOperation::ClosePane { .. })
        | Some(WorkspaceResourceOperation::CloseTab { .. })
        | Some(WorkspaceResourceOperation::CreatePane { .. })
        | None => None,
    }
}

/// Only retry the actual recovery or split pane creation in case of failure; the Close owner must converge along the close/cleanup path.
///
/// @author kongweiguang
fn candidate_retry_pane(
    projection: &WorkspacePaneProjection,
    candidate_pane_id: &PaneId,
) -> Option<PaneId> {
    (projection.pane_id == *candidate_pane_id
        && !projection.close_operation_pending
        // The candidates that have been retained in the session/orphan category can only be closed and reclaimed. Retrying to restore them will bypass the actual resource status.
        && projection.session_id.is_none()
        && pane_surface_state(projection) == PaneSurfaceState::Failed)
        .then(|| candidate_pane_id.clone())
}

/// Assign valid single-pane data to Root; session status is managed using a narrow title bar, without consuming additional terminal space.
///
/// @author kongweiguang
fn render_ready_pane(
    projection: &WorkspacePaneProjection,
    renderer: &Rc<PaneContentRenderer>,
    window: &mut Window,
    cx: &mut Context<WorkspacePanes>,
) -> AnyElement {
    let content = renderer(projection, None, window, cx);
    let banner = workspace_pane_status_banner(projection.status.clone(), projection.is_closing);
    let theme = ThemeTokens::current(window, cx);
    let mut body = div()
        .id(format!(
            "workspace-pane-status-{}",
            projection.pane_id.as_str()
        ))
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .overflow_hidden();

    if let Some(message) = banner {
        body = body.child(
            div()
                .w_full()
                .px_2()
                .py_1()
                .bg(theme.sidebar)
                .text_color(theme.muted)
                .child(message),
        );
    }

    body.child(div().flex_1().min_h(px(0.)).child(content))
        .into_any_element()
}

/// The exit action for the split pane is pending creation. It needs to be decided whether to cancel the unadmitted candidates or close the entrance and cancel the ongoing creation.
///
/// @author kongweiguang
struct PlaceholderCancel<'a> {
    pane_id: PaneId,
    preview: SplitCandidatePreview,
    discard_candidate: bool,
    emitter: &'a Rc<ReconnectEmitter>,
}

/// Group together the measurement status cards, candidate identities, and cancel events to avoid splitting parameters, which could lead to issues with the target string.
///
/// @author kongweiguang
struct PlaceholderProbePresentation<'a> {
    pane_id: &'a PaneId,
    message: SharedString,
    cancel: Option<PlaceholderCancel<'a>>,
    tab_id: &'a TabId,
    retry_emitter: &'a Rc<RetryEmitter>,
}

/// Cancel the context-render rendering inertia measurement canvas and its optional precise cancellation actions.
///
/// @author kongweiguang
fn render_placeholder_with_probe(
    presentation: PlaceholderProbePresentation<'_>,
    probe: AnyElement,
    window: &mut Window,
    cx: &mut Context<WorkspacePanes>,
) -> AnyElement {
    let PlaceholderProbePresentation {
        pane_id,
        message,
        cancel,
        tab_id,
        retry_emitter,
    } = presentation;
    let body = div()
        .relative()
        .size_full()
        .child(div().absolute().inset_0().child(probe))
        .child(render_placeholder_body(
            PlaceholderBody {
                pane_id,
                message,
                retry_pane: None,
                cancel,
                tab_id,
                retry_emitter,
            },
            window,
            cx,
        ));
    body.into_any_element()
}

/// Failed to close the placeholder for a set of immutable inputs. This prevents excessive parameters in the render function and maintains isomorphism with the measured placeholders.
struct PlaceholderCloseFailure<'a> {
    pane_id: &'a PaneId,
    message: SharedString,
    scope: CloseOperationFailureScope,
    tab_id: &'a TabId,
    retry_emitter: &'a Rc<RetryEmitter>,
    event_emitter: &'a Rc<ReconnectEmitter>,
}

/// When the placeholder fails to close, both "retry to close" and the actual retention action must
/// be provided simultaneously. Users should not be left locked in a state where they cannot save or
/// create new items due to repeated failures. The retention action only generates events; it does
/// not involve touching the controller or session.
///
/// @author kongweiguang
fn render_close_failure_placeholder(
    presentation: PlaceholderCloseFailure<'_>,
    window: &mut Window,
    cx: &mut Context<WorkspacePanes>,
) -> AnyElement {
    let PlaceholderCloseFailure {
        pane_id,
        message,
        scope,
        tab_id,
        retry_emitter,
        event_emitter,
    } = presentation;
    let theme = ThemeTokens::current(window, cx);
    let retry_tab = tab_id.clone();
    let retry_pane = pane_id.clone();
    let retry_action = Rc::clone(retry_emitter);
    let keep_event = match scope {
        CloseOperationFailureScope::Pane => WorkspaceRenderEvent::KeepPane {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        },
        CloseOperationFailureScope::Tab => WorkspaceRenderEvent::KeepTab {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        },
    };
    let keep_label = match scope {
        CloseOperationFailureScope::Pane => crate::locale::text("保留终端", "Keep terminal"),
        CloseOperationFailureScope::Tab => crate::locale::text("保留标签", "Keep tab"),
    };
    let keep_action = Rc::clone(event_emitter);
    div()
        .id(format!("workspace-pane-close-failure-{}", pane_id.as_str()))
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2()
        .px_4()
        .bg(theme.materials.workspace)
        .text_color(theme.muted)
        .child(message)
        .child(
            div()
                .flex()
                .gap_2()
                .child(
                    Button::new(format!("workspace-pane-retry-close-{}", pane_id.as_str()))
                        .compact()
                        .label(crate::locale::text("重试关闭", "Retry close"))
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            retry_action(retry_tab.clone(), retry_pane.clone(), cx);
                        })),
                )
                .child(
                    Button::new(format!("workspace-pane-keep-{}", pane_id.as_str()))
                        .compact()
                        .label(keep_label)
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            keep_action(keep_event.clone(), cx);
                        })),
                ),
        )
        .into_any_element()
}

/// The placeholder card's public layout is entered here; the cancel button for measurement shares the same set of parameters as the regular retry function, to avoid long parameter lists.
struct PlaceholderBody<'a> {
    pane_id: &'a PaneId,
    message: SharedString,
    retry_pane: Option<PaneId>,
    cancel: Option<PlaceholderCancel<'a>>,
    tab_id: &'a TabId,
    retry_emitter: &'a Rc<RetryEmitter>,
}

/// Missing or failed states are indicated by markings along the boundaries of the actual panel. The
/// background uses the same materials as those in the workspace, so that they don’t cover up the
/// underlying structure. The intention to retry is only announced when it’s still possible to
/// recover from the situation.
///
/// @author kongweiguang
fn render_placeholder(
    pane_id: &PaneId,
    message: SharedString,
    retry_pane: Option<PaneId>,
    tab_id: &TabId,
    retry_emitter: &Rc<RetryEmitter>,
    window: &mut Window,
    cx: &mut Context<WorkspacePanes>,
) -> AnyElement {
    render_placeholder_body(
        PlaceholderBody {
            pane_id,
            message,
            retry_pane,
            cancel: None,
            tab_id,
            retry_emitter,
        },
        window,
        cx,
    )
}

/// The placeholder card has a default layout. The cancel button for measurement is positioned right next to the centered description text, so that it doesn’t get obscured by the floating layer in the bottom right corner when it’s fixed at the bottom.
///
/// @author kongweiguang
fn render_placeholder_body(
    input: PlaceholderBody<'_>,
    window: &mut Window,
    cx: &mut Context<WorkspacePanes>,
) -> AnyElement {
    let PlaceholderBody {
        pane_id,
        message,
        retry_pane,
        cancel,
        tab_id,
        retry_emitter,
    } = input;
    let theme = ThemeTokens::current(window, cx);
    let mut body = div()
        .id(format!("workspace-pane-placeholder-{}", pane_id.as_str()))
        .w_full()
        .h_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_3()
        .px_4()
        .bg(theme.materials.workspace)
        .text_color(theme.muted)
        .child(div().max_w(px(360.)).text_center().child(message));

    if let Some(retry_pane) = retry_pane {
        let retry_tab = tab_id.clone();
        let retry_action = Rc::clone(retry_emitter);
        body = body.child(
            Button::new(format!("workspace-pane-retry-{}", retry_pane.as_str()))
                .compact()
                .label(crate::locale::text("重试恢复", "Retry restore"))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    retry_action(retry_tab.clone(), retry_pane.clone(), cx);
                })),
        );
    }
    if let Some(cancel) = cancel {
        let emitter = Rc::clone(cancel.emitter);
        let tab_id = tab_id.clone();
        body = body.child(
            Button::new(format!(
                "workspace-pane-cancel-split-{}",
                cancel.pane_id.as_str()
            ))
            .compact()
            .label(crate::locale::text("取消分屏", "Cancel split"))
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                let event = if cancel.discard_candidate {
                    WorkspaceRenderEvent::CancelSplitCandidate {
                        preview: cancel.preview.clone(),
                    }
                } else {
                    // The creation of admitted resources must be canceled by closing the entrance. Only the Root can reclaim the resources in transit and retain the intention to close it.
                    WorkspaceRenderEvent::Pane {
                        tab_id: tab_id.clone(),
                        event: WorkspacePaneEvent::Close(cancel.pane_id.clone()),
                    }
                };
                emitter(event, cx);
            })),
        );
    }

    body.into_any_element()
}

#[cfg(test)]
#[path = "../../tests/unit/root_workspace_render.rs"]
mod tests;
