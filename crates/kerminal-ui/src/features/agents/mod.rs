//! The agent manages the sessions on the right rail, as well as targets, and performs recovery tasks.
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, Subscription, Window,
    component::input::{InputEvent, InputState},
};
use kerminal_application::{
    ApplicationTaskExecutor, PublicErrorCode,
    agents::{AgentHistoryMode, AgentLauncherCatalog, AgentService, AgentSessionView},
    sessions::TerminalPalette,
};
use kerminal_domain::{
    agents::{AgentLauncherKey, AgentSessionScope, AgentSessionStatus, AgentTargetBinding},
    identity::{AgentSessionId, SessionId},
    sessions::{SessionLifecycle, SessionOwner},
};
use tokio_util::sync::CancellationToken;

#[cfg(feature = "right-rail-acceptance")]
use kerminal_domain::agents::AgentTargetLiveStatus;

mod actions;
mod archive_dialog;
mod custom_launcher_manager;
mod header;
mod render;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../../../tests/acceptance/features/agents/right_rail_acceptance.rs"]
mod right_rail_acceptance;

pub(crate) use custom_launcher_manager::{
    CustomAgentLauncherManager, CustomAgentManagerEvent, CustomAgentManagerWriteOutcome,
};

const AGENT_SEND_HISTORY_LIMIT: usize = 8;
const AGENT_SESSION_TITLE_LIMIT_UTF16: usize = 120;

/// Limit the title to the UTF-16 characters used by the browser `maxlength`, and avoid splitting the characters within the proxy pair.
///
/// @author kongweiguang
pub(super) fn truncate_agent_session_title(value: &str) -> String {
    let mut units = 0;
    value
        .chars()
        .take_while(|character| {
            let next_units = units + character.len_utf16();
            if next_units > AGENT_SESSION_TITLE_LIMIT_UTF16 {
                return false;
            }
            units = next_units;
            true
        })
        .collect()
}

/// The validation rules for both the entry fields and buttons are the same. This ensures that pressing Enter won’t allow bypassing any length or spacing restrictions.
///
/// @author kongweiguang
pub(super) fn can_save_agent_session_title(value: &str) -> bool {
    !value.trim().is_empty() && value.encode_utf16().count() <= AGENT_SESSION_TITLE_LIMIT_UTF16
}

/// The only key input that triggers a save operation is the Enter key. Changes to regular text do not trigger a save operation.
///
/// @author kongweiguang
pub(super) fn should_submit_agent_rename(event: &InputEvent) -> bool {
    matches!(event, InputEvent::PressEnter { .. })
}

/// Requests that are captured from terminals or command blocks; only includes the source of the request and an opaque ID, without the actual command text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentPendingSend {
    pub request_id: String,
    pub source_label: String,
}

/// After completing the existing security preview process, the Root data is sent to the panel for processing. This data cannot be stored permanently or used to generate historical metadata.
#[derive(Clone, Eq, PartialEq)]
pub struct AgentPendingSendPreview {
    pub agent_session_id: AgentSessionId,
    pub byte_length: usize,
    pub expires_at: String,
    pub preview_id: String,
    pub redacted: bool,
    pub request_id: String,
    pub text: String,
    pub truncated: bool,
}

/// The recent sending records no longer retain the body text, but only provide audit metadata that can be displayed in the right rail list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentSendHistoryMetadata {
    pub agent_session_id: AgentSessionId,
    pub byte_length: usize,
    pub created_at: String,
    pub outcome: AgentSendOutcome,
    pub request_id: String,
    pub source_label: String,
}

/// The sent history only displays known results. False reports indicating that requests have been successfully processed by the agent are not displayed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentSendOutcome {
    Sent,
    Queued,
    Cancelled,
    Expired,
    Failed,
}

#[cfg(test)]
#[path = "../../../tests/unit/agent_landing_visual_support.rs"]
pub(crate) mod test_support;

#[cfg(test)]
#[path = "../../../tests/unit/agent_selection.rs"]
mod selection_tests;

/// For external navigation, only those agents that have been verified and are not currently archived can be selected. This function does not involve the creation, restoration, or re-binding of agents.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentSelectionError {
    /// The list of AgentServices is still being updated. The current status cannot be used to determine the actual state of the target system.
    ListRefreshing,
    /// The last attempt to retrieve the AgentService list failed. The old projections cannot be used for external selection anymore.
    ListUnavailable,
    /// The specified AgentSessionId does not appear in the latest successful list.
    NotFound,
    /// This agent session has been archived and cannot be reactivated through the navigation interface.
    Archived,
}

/// The explicit target candidates for Root are only used when a new instance is created or when users manually select the “Bind” option. Changes in the Tab state will not be automatically reflected in the Agent’s status.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentTargetCandidate {
    pub binding: AgentTargetBinding,
    pub label: String,
}

/// Transfer the intention in the right rail to Root; the target binding notification only indicates that it has been submitted, without copying the already saved target snapshot from the panel.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AgentPanelEvent {
    Selected {
        agent_session_id: Option<AgentSessionId>,
        terminal_session_id: Option<SessionId>,
    },
    /// The focus intention is only declared once when creating new entries. The Root component captures the current focus, and prevents any preemptions of the user’s new selections once the asynchronous process is completed.
    NewTerminalFocusStarted {
        request_generation: u64,
    },
    /// The newly created receipt provides a precise Running PTY; it must be paired with Started of the same generation. Refreshing and restoring do not trigger this event.
    NewTerminalFocusReady {
        request_generation: u64,
        agent_session_id: AgentSessionId,
        terminal_session_id: SessionId,
    },
    /// Failed to create a new instance, canceled, changes in the selected baseline, or there are no interactive PTYs available. In this case, the focus intention is abandoned.
    NewTerminalFocusCancelled {
        request_generation: u64,
    },
    /// When users encounter configuration issues with the Launcher, they request to access the global preferences settings. However, this does not affect the current session or the selected startup options.
    OpenAgentLauncherSettings,
    /// Enter the custom definition management from the launcher dropdown; Root is responsible for managing popovers and confirming snapshot settings.
    OpenCustomAgentManager,
    /// Please ask the Root to use the existing preview/send service to send out the confirmed previews.
    PendingSendConfirmed {
        agent_session_id: AgentSessionId,
        request_id: String,
        preview_id: String,
    },
    /// The user cancels the command that was about to be sent. The Root is responsible for consuming the original request and recording the cancelation metadata.
    PendingSendCancelled {
        request_id: String,
    },
    TargetBindingChanged,
}

/// The focus can be automatically obtained only when the receipt is created for use by the same Agent, and the Running PTY associated with that Agent is also included in the receipt.
///
/// @author kongweiguang
pub(super) fn new_terminal_focus_target(
    view: &AgentSessionView,
) -> Option<(AgentSessionId, SessionId)> {
    if view.session.status != AgentSessionStatus::Active || view.resume_recovery.is_some() {
        return None;
    }
    let agent_session_id = view.session.agent_session_id.clone();
    let terminal = view.terminal.as_ref()?;
    if terminal.lifecycle != SessionLifecycle::Running
        || !matches!(
            &terminal.owner,
            SessionOwner::Agent { agent_session_id: owner_id } if owner_id == &agent_session_id
        )
    {
        return None;
    }
    Some((agent_session_id, terminal.session_id.clone()))
}

/// The renaming process captures the entry’s identity and title as part of the same CAS draft baseline. No additional fields from later selections are considered during this process.
///
/// @author kongweiguang
struct AgentRenameTarget {
    id: AgentSessionId,
    expected_title: String,
}

/// The confirmation box is bound to the session, filtering, and candidate targets when it opens. Generation prevents pop-ups from opening after old receipts are closed.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct AgentArchiveConfirmationOwner {
    pub(super) id: AgentSessionId,
    pub(super) expected_title: String,
    pub(super) mode: AgentHistoryMode,
    pub(super) scope: AgentSessionScope,
    pub(super) candidate: Option<AgentTargetBinding>,
    pub(super) generation: u64,
}

impl AgentArchiveConfirmationOwner {
    /// Only when all captured contexts and generations are the same is it considered to be the same confirmation box owner.
    ///
    /// @author kongweiguang
    pub(super) fn matches(&self, other: &Self) -> bool {
        self == other
    }
}

/// During the lifecycle request process, identities are captured, baseline settings are selected, and old PTY identities from previous recoveries are utilized. The asynchronous completion process does not attempt to retrieve the state after the operation is completed.
///
/// @author kongweiguang
struct AgentLifecycleOperation {
    target_id: AgentSessionId,
    selected_before: Option<AgentSessionId>,
    select_after_success: bool,
    terminal_feedback_reset: AgentTerminalFeedbackReset,
    pending: (&'static str, &'static str),
    success: Option<(&'static str, &'static str)>,
    cancellable: bool,
}

/// Real-time errors are only cleared after an explicit recovery is successful, and a new Running PTY is returned. Refreshing and checking do not have this permission.
///
/// @author kongweiguang
enum AgentTerminalFeedbackReset {
    Never,
    OnNewRunningTerminal {
        previous_terminal_session_id: Option<SessionId>,
    },
}

/// Terminal issues are stored separately from those related to agent creation/continuation processes. This ensures that polling does not accidentally cancel user operations.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct AgentTerminalFeedback {
    agent_session_id: AgentSessionId,
    message: String,
    source: AgentTerminalFeedbackSource,
}

/// Only those rejections that can be explained by the Exited projection of the same agent can be automatically resolved. Errors and uncertain results remain unresolved.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AgentTerminalFeedbackSource {
    RuntimeFailure,
    OperationFailure(PublicErrorCode),
}

impl AgentTerminalFeedbackSource {
    /// Do not infer the lifecycle based on localized error texts; only those confirmed conflicting/failed requests can be read and reclaimed through the Exited mechanism.
    ///
    /// @author kongweiguang
    pub(super) const fn clears_after_confirmed_exit(self) -> bool {
        matches!(
            self,
            Self::OperationFailure(PublicErrorCode::Conflict | PublicErrorCode::NotFound)
        )
    }
}

/// The right rail only saves the visible projections and drafts; the running processes and terminals are still managed by the shared application services.
pub struct AgentsPanel {
    agents: Arc<dyn AgentService>,
    executor: ApplicationTaskExecutor,
    scope: AgentSessionScope,
    rename_title: Entity<InputState>,
    _rename_subscription: Subscription,
    candidate: Option<AgentTargetCandidate>,
    target_summary: Option<String>,
    sessions: Vec<AgentSessionView>,
    visible_session_ids: Vec<AgentSessionId>,
    history_mode: AgentHistoryMode,
    current_target_count: usize,
    all_count: usize,
    archived_count: usize,
    rename_target: Option<(AgentSessionId, String)>,
    archive_confirmation_owner: Option<AgentArchiveConfirmationOwner>,
    archive_confirmation_generation: u64,
    archive_confirmation_error: Option<String>,
    selected_agent: Option<AgentSessionId>,
    launcher_catalog: Option<AgentLauncherCatalog>,
    launcher_key: Option<AgentLauncherKey>,
    launcher_catalog_loading: bool,
    launcher_selection_busy: bool,
    launcher_load_error: Option<String>,
    launcher_selection_error: Option<String>,
    launcher_generation: u64,
    theme_mode: kerminal_application::preferences::ThemeMode,
    terminal_palette: Option<TerminalPalette>,
    busy: bool,
    operation_cancellation: Option<CancellationToken>,
    loading: bool,
    sessions_verified: bool,
    history_load_error: Option<String>,
    status: Option<String>,
    terminal_feedback: Vec<AgentTerminalFeedback>,
    launcher_setup_prompt: bool,
    generation: u64,
    /// It only identifies the focus requests related to both new creations and historical creations. List updates and explicit restorations use separate semantics.
    creation_focus_generation: u64,
    active_creation_focus_generation: Option<u64>,
    pending_send: Option<AgentPendingSend>,
    pending_send_preview: Option<AgentPendingSendPreview>,
    send_history: Vec<AgentSendHistoryMetadata>,
    send_history_expanded: bool,
    dismissed_send_history_ids: Vec<String>,
}

impl EventEmitter<AgentPanelEvent> for AgentsPanel {}

/// Agents that are still running or have not confirmed their recovery results still rely on interactive user interaction. The read-only historical data that has been removed can now be safely released.
///
/// @author kongweiguang
fn agent_view_prevents_window_close(view: &AgentSessionView) -> bool {
    view.resume_recovery.is_some()
        || view.terminal.as_ref().is_some_and(|terminal| {
            matches!(
                terminal.lifecycle,
                kerminal_domain::sessions::SessionLifecycle::Starting
                    | kerminal_domain::sessions::SessionLifecycle::Running
                    | kerminal_domain::sessions::SessionLifecycle::Closing
            )
        })
}

impl AgentsPanel {
    /// The global Agent session is held by the shared service. When a single window is closed, only the unconfirmed operations and drafts of that panel need to be protected.
    ///
    /// @author kongweiguang
    pub(crate) fn window_close_blocked(&self) -> bool {
        self.busy
            || self.launcher_selection_busy
            || self.rename_target.is_some()
            || self.archive_confirmation_owner.is_some()
            || self.active_creation_focus_generation.is_some()
            || self.pending_send.is_some()
            || self.pending_send_preview.is_some()
    }

    /// Panels without any tags are only protected for the currently selected agent; they do not prevent other windows from closing independently.
    ///
    /// @author kongweiguang
    pub(crate) fn window_close_unscoped_blocked(&self) -> bool {
        self.window_close_blocked()
            || self.selected_agent.as_ref().is_some_and(|selected| {
                self.loading
                    || !self.sessions_verified
                    || self
                        .sessions
                        .iter()
                        .find(|view| &view.session.agent_session_id == selected)
                        .is_none_or(agent_view_prevents_window_close)
            })
    }

    /// The ownership of the tag-level agent will disappear when the tab in the window is closed. It cannot be closed if the list is not verified or there are active sessions.
    ///
    /// @author kongweiguang
    pub(crate) fn window_close_tab_blocked(&self) -> bool {
        self.window_close_unscoped_blocked()
            || self.loading
            || !self.sessions_verified
            || self.sessions.iter().any(|view| {
                view.session.scope.as_ref() == Some(&self.scope)
                    && agent_view_prevents_window_close(view)
            })
    }

    /// The running tasks in the Agent view, as well as the edited drafts and unverified session bindings to old windows, cannot be destroyed as ordinary read-only caches.
    ///
    /// @author kongweiguang
    pub(crate) fn window_transfer_blocked(&self) -> bool {
        self.window_close_tab_blocked() || self.selected_agent.is_some()
    }

    /// Receives use cases of agents already assembled in the root window, as well as task executors. No CLI is automatically created during construction, nor are any target bindings written.
    pub fn new(
        agents: Arc<dyn AgentService>,
        executor: ApplicationTaskExecutor,
        scope: AgentSessionScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let rename_title = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::locale::text("新会话标题", "New chat title"))
        });
        let rename_subscription = cx.subscribe_in(
            &rename_title,
            window,
            |panel, input_state, event, window, cx| {
                if should_submit_agent_rename(event) && !input_state.read(cx).is_composing() {
                    panel.save_agent_title(cx);
                } else if matches!(event, InputEvent::Change) {
                    let value = input_state.read(cx).value();
                    let bounded = truncate_agent_session_title(value.as_ref());
                    if bounded != value.as_ref() {
                        input_state.update(cx, |input, input_cx| {
                            input.set_value(bounded, window, input_cx);
                        });
                    }
                    cx.notify();
                }
            },
        );
        let mut panel = Self {
            agents,
            executor,
            scope,
            rename_title,
            _rename_subscription: rename_subscription,
            candidate: None,
            target_summary: None,
            sessions: Vec::new(),
            visible_session_ids: Vec::new(),
            history_mode: AgentHistoryMode::CurrentTarget,
            current_target_count: 0,
            all_count: 0,
            archived_count: 0,
            rename_target: None,
            archive_confirmation_owner: None,
            archive_confirmation_generation: 0,
            archive_confirmation_error: None,
            selected_agent: None,
            launcher_catalog: None,
            launcher_key: None,
            launcher_catalog_loading: false,
            launcher_selection_busy: false,
            launcher_load_error: None,
            launcher_selection_error: None,
            launcher_generation: 0,
            theme_mode: kerminal_application::preferences::ThemeMode::System,
            terminal_palette: None,
            busy: false,
            operation_cancellation: None,
            loading: false,
            sessions_verified: false,
            history_load_error: None,
            status: None,
            terminal_feedback: Vec::new(),
            launcher_setup_prompt: false,
            generation: 0,
            creation_focus_generation: 0,
            active_creation_focus_generation: None,
            pending_send: None,
            pending_send_preview: None,
            send_history: Vec::new(),
            send_history_expanded: false,
            dismissed_send_history_ids: Vec::new(),
        };
        panel.reload(cx);
        panel.reload_launcher_catalog(cx);
        panel
    }

    /// Saves the Root's current palette for new, history-derived, and restored sessions so PTY startup never races ahead of async theme sync.
    ///
    /// @author kongweiguang
    pub fn set_terminal_palette(&mut self, palette: TerminalPalette, cx: &mut Context<Self>) {
        if self.terminal_palette != Some(palette) {
            self.terminal_palette = Some(palette);
            cx.notify();
        }
    }

    /// Root displays the command history, short-term preview, and no-text sent history on the panel. Only pairing request IDs are accepted as inputs.
    ///
    /// @author kongweiguang
    pub fn set_pending_send_state(
        &mut self,
        pending: Option<AgentPendingSend>,
        preview: Option<AgentPendingSendPreview>,
        mut history: Vec<AgentSendHistoryMetadata>,
        cx: &mut Context<Self>,
    ) {
        history.truncate(AGENT_SEND_HISTORY_LIMIT);
        let preview = preview.filter(|preview| {
            pending
                .as_ref()
                .is_some_and(|pending| pending.request_id == preview.request_id)
        });
        if self.pending_send == pending
            && self.pending_send_preview == preview
            && self.send_history == history
        {
            return;
        }
        self.pending_send = pending;
        self.pending_send_preview = preview;
        self.dismissed_send_history_ids
            .retain(|id| history.iter().any(|item| &item.request_id == id));
        self.send_history = history;
        if self.visible_send_history().is_empty() {
            self.send_history_expanded = false;
        }
        cx.notify();
    }

    /// The system will filter out all historical sending records that have been cleared by the user. Newly arrived sending records will still be displayed properly.
    ///
    /// @author kongweiguang
    pub(super) fn visible_send_history(&self) -> Vec<&AgentSendHistoryMetadata> {
        self.send_history
            .iter()
            .filter(|item| !self.dismissed_send_history_ids.contains(&item.request_id))
            .collect()
    }

    /// Fold or unfold the historical send list without waiting for confirmation from the preview phase. This helps prevent historical entries from occupying too much space on the main interface or in the entry panel.
    ///
    /// @author kongweiguang
    pub(super) fn toggle_send_history(&mut self, cx: &mut Context<Self>) {
        self.send_history_expanded = !self.send_history_expanded;
        cx.notify();
    }

    /// Clears all currently visible historical transmission records. Only the IDs of those entries that have been projected are hidden. This does not affect the audit boundaries set by the Root node.
    ///
    /// @author kongweiguang
    pub(super) fn clear_send_history(&mut self, cx: &mut Context<Self>) {
        for item in &self.send_history {
            if !self.dismissed_send_history_ids.contains(&item.request_id) {
                self.dismissed_send_history_ids
                    .push(item.request_id.clone());
            }
        }
        self.send_history_expanded = false;
        cx.notify();
    }

    /// The root window synchronizes the creation of new sessions within its scope. When the scope changes, the history is refreshed, but existing sessions remain unchanged.
    pub fn set_scope(&mut self, scope: AgentSessionScope, cx: &mut Context<Self>) {
        if self.scope == scope {
            return;
        }
        self.scope = scope;
        self.history_mode = AgentHistoryMode::CurrentTarget;
        self.rename_target = None;
        self.reload(cx);
        cx.notify();
    }

    /// Candidates are only the preferred terminals that have been newly created or explicitly
    /// bound. Historical filters are determined by the scope to which the session belongs. When
    /// switching panes/Tabs, changes are only applied to candidates. Historical data is not reread,
    /// filters are not reset, and draft names are not changed. This prevents unnecessary refreshing
    /// of entire sections and rotation of refresh icons when there are no changes to the content.
    ///
    /// @author kongweiguang
    pub fn set_target_candidate(
        &mut self,
        candidate: Option<AgentTargetCandidate>,
        cx: &mut Context<Self>,
    ) {
        if self.candidate == candidate {
            return;
        }
        self.candidate = candidate;
        cx.notify();
    }

    /// Updated the read-only target summary. The Root component is responsible for determining the number of tabs and terminals. Any changes to the summary do not trigger any historical queries or updates to bindings.
    ///
    /// @author kongweiguang
    pub fn set_target_summary(&mut self, summary: Option<String>, cx: &mut Context<Self>) {
        let summary = summary
            .map(|summary| summary.trim().to_owned())
            .filter(|summary| !summary.is_empty());
        if self.target_summary == summary {
            return;
        }
        self.target_summary = summary;
        cx.notify();
    }

    /// Changes to the system or user settings only refresh the semantic tokens, and do not reset the current agent drafts or selections.
    pub fn set_theme_mode(
        &mut self,
        mode: kerminal_application::preferences::ThemeMode,
        cx: &mut Context<Self>,
    ) {
        self.theme_mode = mode;
        cx.notify();
    }

    /// The language switch only updates the placeholder text for the currently renamed draft, preventing the need to rebuild the input entities and losing focus.
    ///
    /// @author kongweiguang
    pub fn refresh_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.rename_title.update(cx, |input, input_cx| {
            input.set_placeholder(
                crate::locale::text("新会话标题", "New chat title"),
                window,
                input_cx,
            );
        });
        cx.notify();
    }

    /// The root workstation refreshes the service projection after a session is archived or the system shuts down, to avoid the outer replication list state machine.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reload(cx);
    }

    /// The catalog will be reread only after the Root receives a successful response from the Preferences CAS. This does not trigger another round of selection process for the launcher.
    ///
    /// @author kongweiguang
    pub(crate) fn refresh_launcher_catalog_after_custom_settings_saved(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        self.launcher_selection_error = None;
        self.launcher_load_error = None;
        self.reload_launcher_catalog(cx);
    }

    /// Only the exact non-archived sessions from the most recent successful list are selected; if the verification fails, the current selection and preview will be retained.
    ///
    /// @author kongweiguang
    pub fn select_existing_agent(
        &mut self,
        agent_session_id: AgentSessionId,
        cx: &mut Context<Self>,
    ) -> Result<(), AgentSelectionError> {
        let result = validate_existing_agent_selection(
            &self.sessions,
            self.loading,
            self.sessions_verified,
            &agent_session_id,
        );
        if let Err(error) = result {
            self.status = Some(
                crate::locale::text(
                    match error {
                        AgentSelectionError::ListRefreshing => {
                            "Agent 列表正在刷新，请稍后重试。"
                        }
                        AgentSelectionError::ListUnavailable => {
                            "Agent 列表尚未成功读取，请刷新后重试。"
                        }
                        AgentSelectionError::NotFound => {
                            "指定 Agent 会话已不存在，请刷新列表。"
                        }
                        AgentSelectionError::Archived => {
                            "指定 Agent 会话已归档，不能从导航入口重新激活。"
                        }
                    },
                    match error {
                        AgentSelectionError::ListRefreshing => {
                            "The Agent list is refreshing. Try again shortly."
                        }
                        AgentSelectionError::ListUnavailable => {
                            "The Agent list is unavailable. Refresh and try again."
                        }
                        AgentSelectionError::NotFound => {
                            "The requested Agent session no longer exists. Refresh the list."
                        }
                        AgentSelectionError::Archived => {
                            "The requested Agent session is archived and cannot be reactivated from navigation."
                        }
                    },
                )
                .to_string(),
            );
            cx.notify();
            return Err(error);
        }

        self.select_agent(agent_session_id, cx);
        Ok(())
    }

    /// When the tag is reselected, the previous selection will be restored from the original panel. There is no need to re-select historical items or change the default target setting.
    ///
    /// @author kongweiguang
    pub fn selected_agent_session_id(&self) -> Option<AgentSessionId> {
        self.selected_agent.clone()
    }

    /// Returning actual read errors; persistent check is already selected for existing sessions. Only when no sessions are selected will candidate checks be performed, without writing to the target binding.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn right_rail_acceptance_agent_ready_for_fixture(
        &self,
        fixture_target: &AgentTargetBinding,
    ) -> Result<bool, String> {
        if self.loading || self.launcher_catalog_loading || self.launcher_selection_busy {
            return Ok(false);
        }
        if let Some(error) = self.launcher_load_error.as_ref() {
            return Err(error.clone());
        }
        if let Some(error) = self.launcher_selection_error.as_ref() {
            return Err(error.clone());
        }
        if !self.sessions_verified {
            return Err(self.status.clone().unwrap_or_else(|| {
                crate::locale::text(
                    "Agent 会话列表尚未成功读取。",
                    "Agent session list is unavailable.",
                )
                .to_string()
            }));
        }
        if self.launcher_catalog.is_none() {
            return Ok(false);
        }
        let Some(fixture_host_id) = fixture_target
            .target_ref
            .as_deref()
            .filter(|host_id| !host_id.trim().is_empty())
        else {
            return Ok(false);
        };
        if fixture_target.target_kind.as_deref() != Some("ssh")
            || fixture_target.live_status != AgentTargetLiveStatus::Ready
            || fixture_target
                .preferred_session_id()
                .ok()
                .flatten()
                .is_none()
        {
            return Ok(false);
        }
        let matches_fixture_host = |binding: &AgentTargetBinding| {
            binding.target_kind.as_deref() == Some("ssh")
                && binding.target_ref.as_deref() == Some(fixture_host_id)
                && binding.live_status == AgentTargetLiveStatus::Ready
                && binding.preferred_session_id().ok().flatten().is_some()
        };
        if let Some(view) = self.selected_view() {
            return Ok(view
                .session
                .target
                .as_ref()
                .is_some_and(matches_fixture_host));
        }
        Ok(self
            .candidate
            .as_ref()
            .is_some_and(|candidate| matches_fixture_host(&candidate.binding)))
    }

    /// Returns the current agent-owned terminal ID. If there are no active processes, then no canvas targets will be created.
    pub fn selected_terminal_session_id(&self) -> Option<SessionId> {
        self.selected_view()?
            .terminal
            .as_ref()
            .map(|terminal| terminal.session_id.clone())
    }

    /// Only the selected items from this service session are parsed; agents are not guessed based on indexes or the current tab.
    fn selected_view(&self) -> Option<&AgentSessionView> {
        let id = self.selected_agent.as_ref()?;
        self.sessions
            .iter()
            .find(|view| &view.session.agent_session_id == id)
    }

    /// The feedback from the terminal only belongs to the stable agent that generated it. The history of sessions will not include old error messages in the new sessions.
    ///
    /// @author kongweiguang
    fn visible_terminal_feedback(&self) -> Option<&AgentTerminalFeedback> {
        let selected_agent = self.selected_agent.as_ref()?;
        self.terminal_feedback
            .iter()
            .find(|feedback| &feedback.agent_session_id == selected_agent)
    }

    /// Each stable agent can retain at most one piece of terminal feedback. Narrowly defined rejection conditions cannot cover all possible errors, nor can they cover unknown or unexpected issues.
    ///
    /// @author kongweiguang
    fn record_terminal_feedback(&mut self, feedback: AgentTerminalFeedback) {
        if let Some(current) = self
            .terminal_feedback
            .iter_mut()
            .find(|current| current.agent_session_id == feedback.agent_session_id)
        {
            if !terminal_feedback_should_replace(current, &feedback) {
                return;
            }
            *current = feedback;
        } else {
            self.terminal_feedback.push(feedback);
        }
    }
}

/// The narrow lifecycle options cannot eliminate the possibility of more complex runtime conditions or uncertain results for the same agent.
///
/// @author kongweiguang
fn terminal_feedback_should_replace(
    current: &AgentTerminalFeedback,
    incoming: &AgentTerminalFeedback,
) -> bool {
    let current_is_runtime = current.source == AgentTerminalFeedbackSource::RuntimeFailure;
    let incoming_is_narrow = incoming.source.clears_after_confirmed_exit();
    let current_is_persistent = !current.source.clears_after_confirmed_exit();
    !current_is_runtime && !(incoming_is_narrow && current_is_persistent)
}

/// The navigation entry only makes admission decisions based on the most recently successfully read list of AgentServices. It is prohibited to infer the status from the old cache.
///
/// @author kongweiguang
fn validate_existing_agent_selection(
    sessions: &[AgentSessionView],
    loading: bool,
    sessions_verified: bool,
    requested_id: &AgentSessionId,
) -> Result<(), AgentSelectionError> {
    if loading {
        return Err(AgentSelectionError::ListRefreshing);
    }
    if !sessions_verified {
        return Err(AgentSelectionError::ListUnavailable);
    }
    let Some(session) = sessions
        .iter()
        .find(|view| &view.session.agent_session_id == requested_id)
    else {
        return Err(AgentSelectionError::NotFound);
    };
    if session.session.status == AgentSessionStatus::Archived {
        return Err(AgentSelectionError::Archived);
    }
    Ok(())
}
