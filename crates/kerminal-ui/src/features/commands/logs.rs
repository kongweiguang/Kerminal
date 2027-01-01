//! The independent command history view in the terminal toolbar does not reuse the Entity status of the command workspace.
//!
//! @author kongweiguang

use std::{collections::HashMap, sync::Arc, time::Instant};

use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, SharedString,
    Subscription, Window,
    component::{
        WindowExt as _,
        button::ButtonVariant,
        input::{InputEvent, InputState},
    },
    div,
    prelude::*,
    px,
};
use kerminal_core::model::{
    commands::{CommandHistoryEntry, CommandHistorySource, CommandHistoryTarget},
    identity::{HostId, PaneId},
    sessions::{SessionInfo, SessionOwner, SessionTarget},
};
use kerminal_core::{
    AppError, ApplicationTaskExecutor, PublicErrorCode,
    commands::{
        CommandHistoryAvailability, CommandsService, SnippetExecutionService, SnippetRenderResult,
    },
    preferences::ThemeMode,
    sessions::UiSessionBinding,
};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
use super::history_query::history_timestamp;
use super::history_query::{
    HistoryScope, PAGE_SIZE, page_window as logs_page_window, target_label,
};
use crate::theme::{ThemeTokens, UiMetrics};
use crate::ui_motion::{TargetDataEntrance, motion_allowed};

#[path = "logs/recordings.rs"]
mod recordings;
#[path = "logs/render_history.rs"]
mod render_history;

#[cfg(feature = "right-rail-acceptance")]
#[path = "../../../tests/acceptance/features/commands/logs/right_rail_acceptance.rs"]
pub(super) mod right_rail_acceptance;

use recordings::RecordingsTabState;
pub(crate) use recordings::{LogsPanelTab, LogsRecordingEvent, format_byte_size};
#[cfg(test)]
use render_history::{
    format_history_metadata, history_count_label, history_entry_context,
    history_entry_context_detail, history_page_size, history_range_label, pagination_visible,
    source_options,
};

pub(super) const HISTORY_LIMIT: usize = 100;

/// The upper limit for temporarily storing the results of write operations during the hidden
/// period; it only covers a small number of in-transit writes that involve rapid switching between
/// targets. If this limit is exceeded, the oldest entries will be removed to prevent unbounded
/// accumulation over long sessions. The number of in-transit write operations at the same time does
/// not actually exceed this value.
const DEFERRED_MUTATION_LIMIT: usize = 4;

/// List rendering and pagination processing use the same density projection, ensuring that text remains readable even when enlarged. This avoids issues caused by using outdated row-based scaling methods.
#[derive(Clone, Copy)]
pub(super) struct HistoryGeometry {
    pub(super) row_height: gpui_kit::Pixels,
    pub(super) header_height: gpui_kit::Pixels,
    pub(super) pagination_height: gpui_kit::Pixels,
}

impl HistoryGeometry {
    /// Controls, whitespace, and physical boundaries are all derived from shared metrics and single-pixel boundaries. The compact layout retains the original visible space as much as possible by default.
    ///
    /// @author kongweiguang
    pub(super) fn from_metrics(metrics: UiMetrics) -> Self {
        Self {
            row_height: metrics.control_height + metrics.panel_padding + metrics.gap,
            header_height: metrics.control_height + metrics.gap / 2. + px(1.),
            pagination_height: metrics.control_height + metrics.panel_padding + px(1.),
        }
    }
}

/// Logs include the currently bound panes, targets, and trusted hosts. Session generation is used solely for late-response protection purposes.
#[derive(Clone, Debug)]
pub struct LogsTarget {
    binding: UiSessionBinding,
    scope: HistoryScope,
    target: CommandHistoryTarget,
    detail: String,
}

impl PartialEq for LogsTarget {
    /// The displayed title does not correspond to any historical request identifiers. Changing the pane’s name does not invalidate any pending queries or cancel pending notifications.
    ///
    /// @author kongweiguang
    fn eq(&self, other: &Self) -> bool {
        self.binding == other.binding && self.scope == other.scope && self.target == other.target
    }
}

impl Eq for LogsTarget {}

impl LogsTarget {
    /// Root reuses previously verified target bindings, automatically pre-populating the fragment with information related to the current pane/session.
    ///
    /// @author kongweiguang
    pub(crate) fn binding(&self) -> &UiSessionBinding {
        &self.binding
    }

    /// After matching the real UI binding with the session snapshot, the historical scope is frozen. HostId only accepts trusted references provided by the composite root.
    ///
    /// Telnet and Serial sessions do not include the HostId in their SessionTarget configuration.
    /// Therefore, this filter is omitted during configuration mapping. The host identity is not
    /// determined from the network address or device path.
    ///
    /// @author kongweiguang
    pub fn from_ui_session(
        binding: UiSessionBinding,
        session: &SessionInfo,
        remote_host_id: Option<HostId>,
    ) -> Option<Self> {
        if binding.session_id != session.session_id || binding.owner != session.owner {
            return None;
        }
        Self::from_ui_target(binding, &session.target, remote_host_id)
    }

    /// The scope is constructed from the strongly typed targets projected from the Root pane. There is no need to forge or retrieve additional information regarding the entire SessionInfo structure.
    ///
    /// The SSH HostId must match the HostId of the target system. Telnet/Serial does not have a
    /// HostId field; it only accepts the trusted HostId provided by the calling party based on the
    /// authoritative data stored in that panel. The currently selected host is not used in this
    /// case. Local/Container continues to use the same target range as the old logs, and does not
    /// inherit any irrelevant remote HostIds.
    ///
    /// @author kongweiguang
    pub fn from_ui_target(
        binding: UiSessionBinding,
        target: &SessionTarget,
        trusted_host: Option<HostId>,
    ) -> Option<Self> {
        let pane_id = match &binding.owner {
            SessionOwner::Ui { pane_id, .. } => pane_id.clone(),
            SessionOwner::Agent { .. } | SessionOwner::Mcp | SessionOwner::Service { .. } => {
                return None;
            }
        };
        if let SessionTarget::Ssh(ssh_target) = target
            && trusted_host
                .as_ref()
                .is_some_and(|host_id| host_id != &ssh_target.host_id)
        {
            return None;
        }
        Some(Self::from_session_parts(
            binding,
            target,
            pane_id,
            trusted_host,
        ))
    }

    /// Map the session target to the frozen 0.3.45 historical filtering mechanism. Do not write the session ID into the pane-level query; the detail information is only used for target display purposes.
    ///
    /// @author kongweiguang
    fn from_session_parts(
        binding: UiSessionBinding,
        session_target: &SessionTarget,
        pane_id: PaneId,
        remote_host_id: Option<HostId>,
    ) -> Self {
        let detail = match session_target {
            SessionTarget::Local(target) => target.program.to_string_lossy().into_owned(),
            SessionTarget::Ssh(target) => target.host_id.to_string(),
            SessionTarget::Telnet(target) => remote_host_id.as_ref().map_or_else(
                || format!("{}:{}", target.host, target.port),
                ToString::to_string,
            ),
            SessionTarget::Serial(target) => remote_host_id
                .as_ref()
                .map_or_else(|| target.device.display().to_string(), ToString::to_string),
            SessionTarget::Container(target) => target.container_id.clone(),
        };
        let (target, remote_host_id) = match session_target {
            SessionTarget::Local(_) => (CommandHistoryTarget::Local, None),
            SessionTarget::Ssh(target) => (
                CommandHistoryTarget::Ssh,
                remote_host_id.or_else(|| Some(target.host_id.clone())),
            ),
            SessionTarget::Telnet(_) => (CommandHistoryTarget::Telnet, remote_host_id),
            SessionTarget::Serial(_) => (CommandHistoryTarget::Serial, remote_host_id),
            SessionTarget::Container(_) => (CommandHistoryTarget::Container, None),
        };
        let scope = HistoryScope::pane(target, pane_id, remote_host_id);
        Self {
            binding,
            scope,
            target,
            detail,
        }
    }

    /// Return the current pane-level request range. Cleanup confirmations and searches are always created from the same target snapshot.
    ///
    /// @author kongweiguang
    fn scope(&self) -> &HistoryScope {
        &self.scope
    }

    /// The segment manager only restricts the pane to the main one, preventing additional target/host filtering from missing the history of that split pane.
    ///
    /// @author kongweiguang
    pub(crate) fn snippet_history_request(
        &self,
        limit: usize,
    ) -> kerminal_core::model::commands::CommandHistoryListRequest {
        let scoped = self.scope.list_request(String::new(), None, limit);
        kerminal_core::model::commands::CommandHistoryListRequest {
            pane_id: scoped.pane_id,
            limit: Some(limit),
            ..Default::default()
        }
    }

    /// Create a short target type label that matches the format of the main label. The specific identity will be displayed in a separate section called “detail”.
    ///
    /// @author kongweiguang
    pub(super) fn label(&self) -> SharedString {
        target_label(self.target)
    }

    /// Provide a stable session target identity. The HostId is not inferred from filtered text or the current selection.
    ///
    /// @author kongweiguang
    pub(super) fn detail(&self) -> &str {
        &self.detail
    }

    /// Only titles from the same UI panel are accepted. This prevents misalignment between the current focus and any frozen historical targets.
    ///
    /// @author kongweiguang
    pub(crate) fn with_pane_detail(mut self, pane_id: &PaneId, detail: String) -> Self {
        let matches_pane = matches!(
            &self.binding.owner,
            SessionOwner::Ui {
                pane_id: target_pane,
                ..
            } if target_pane == pane_id
        );
        if matches_pane && !detail.trim().is_empty() {
            self.detail = detail;
        }
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HistoryReadKey {
    target: LogsTarget,
    query: String,
    source: Option<CommandHistorySource>,
}

/// The results of the terminal’s write operations include information about the binding and focus points at the time of clicking. The Root still needs to determine the current view and focus before returning the results to the terminal.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub(crate) struct LogsTerminalFillCompleted {
    pub(crate) binding: UiSessionBinding,
    pub(crate) expected_focus: Option<FocusHandle>,
    pub(crate) generation: u64,
}

/// For a single insertion, the exclusive write slot is used. When switching targets, only a cancel request is required, and the original writer’s confirmation message should be waited for.
pub(super) struct HistoryFillOperation {
    generation: u64,
    pub(super) entry_id: String,
    target: LogsTarget,
    cancellation: CancellationToken,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HistoryFillStatus {
    Confirmed(String),
    Problem(String),
}

/// How should the read-back results be handled for `status`? Regular refreshing may correspond to
/// old prompts that have been replaced. After deletion/cleanup, authoritative read-back only
/// refreshes the list, and cannot cause the just-written confirmation text to disappear in the next
/// frame. It is necessary to preserve the generation carried during the write operation. If the
/// generation has changed during read-back, it indicates that a new interaction has taken over the
/// prompt. In this case, neither the old prompt nor the confirmation text can be deleted or
/// preserved; the current prompt must remain unchanged.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryStatusPolicy {
    Replace,
    Preserve(u64),
}

/// The results of write operations converge after the panel is hidden or the target temporarily
/// leaves the view. Only when the original target becomes visible again will a prompt be sent, to
/// prevent it from being claimed by unrelated targets. Without carrying over interaction data: The
/// acknowledgment has already been sent. When the view is re-displayed, it will be reattributed
/// based on the currently visible view. Subsequent user interactions will continue to be handled
/// according to the existing status/error handling rules.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
struct DeferredMutationOutcome {
    target: LogsTarget,
    message: MutationMessage,
}

/// The category of the read-back result; successful cases require a list read-back, while failed cases must be indicated to the user.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
enum MutationMessage {
    Confirmed(String),
    Failed(String),
}

/// By placing the focus on the tickets along with their status, the list interface allows users to discard only those alerts that have been confirmed.
#[derive(Default)]
pub(super) struct HistoryFillFeedback {
    pub(super) generation: u64,
    pub(super) status: Option<HistoryFillStatus>,
    pub(super) unknown_target: Option<LogsTarget>,
}

impl HistoryFillFeedback {
    /// After the user begins interaction with the new list, the previous successful transactions and those currently focused on become ineffective. Any unresolved issues still need to be addressed by the user.
    ///
    /// @author kongweiguang
    pub(super) fn begin_interaction(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1).max(1);
        if matches!(self.status, Some(HistoryFillStatus::Confirmed(_))) {
            self.status = None;
        }
        self.generation
    }

    /// Only those successful interactions that are still ongoing are displayed. Expired acknowledgments cannot be restored, nor can they trigger any focus changes.
    ///
    /// @author kongweiguang
    fn confirm(&mut self, generation: u64, message: String) -> bool {
        if generation != self.generation {
            return false;
        }
        self.status = Some(HistoryFillStatus::Confirmed(message));
        true
    }

    /// Even if the failure occurs later, users must be informed immediately. The list should not be discarded simply due to changes in the data structure.
    ///
    /// @author kongweiguang
    fn fail(&mut self, message: String) {
        self.status = Some(HistoryFillStatus::Problem(message));
    }

    /// Unknown results should retain the original targets and retry the gate operations, to avoid duplicate writes due to list interactions.
    ///
    /// @author kongweiguang
    fn outcome_unknown(&mut self, target: LogsTarget) {
        self.unknown_target = Some(target);
        self.status = None;
    }
}

/// It records the number of observations during the running state of the historical view, which is useful for diagnosing issues and verifying the successful initiation of animations, as well as the number of times rejection notifications are issued due to expired animations.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LogsTelemetry {
    pub started_entrances: usize,
    pub stale_responses_rejected: usize,
}

/// It represents an independent entity responsible for filtering and displaying data. All historical data is still retrieved using the shared CommandsService.
pub struct LogsView {
    pub(super) commands: Arc<CommandsService>,
    executor: ApplicationTaskExecutor,
    pub(super) terminal_fill_service: Option<Arc<SnippetExecutionService>>,
    pub(super) query: Entity<InputState>,
    pub(super) query_value: String,
    pub(super) target: Option<LogsTarget>,
    /// Used only for friendly labels associated with historical cards. Requests and cleanup operations still rely on the HostId specified in the entry data.
    pub(super) host_display_names: HashMap<HostId, SharedString>,
    theme_mode: ThemeMode,
    pub(super) active: bool,
    /// Entries into the data area only respond to changes in targets and the first accepted result. Regular refreshes and late responses are not replayed.
    pub(super) data_entrance: TargetDataEntrance,
    /// Optional system-side animation overwriting; by default, `None` is used for production, and system queries are performed in fallback cases. Within the application, `reduce_motion` always takes precedence.
    motion_override: Option<bool>,
    /// Observable counts during operation: Startup upon entry and rejection of expiration receipts, available for direct reading by diagnostic tools and regression analysis.
    telemetry: LogsTelemetry,
    pub(super) source: Option<CommandHistorySource>,
    pub(super) page: usize,
    pub(super) page_size: usize,
    entries: Vec<CommandHistoryEntry>,
    /// The complete target/query/source information corresponding to the successful results. Only
    /// when this information matches the current filters, the empty status and counts can be
    /// considered reliable. Using keys instead of boolean values helps ensure that new filters
    /// continue to use the same results as before. The LogsTarget field is set to “ignore details”.
    history_snapshot_key: Option<HistoryReadKey>,
    pub(super) loading: bool,
    pub(super) error: Option<String>,
    pub(super) status: Option<String>,
    /// The ID of the last successful copy operation. This ID is used for providing immediate feedback regarding the status of the icon, thereby preventing the status bar from overlapping with other items in the list.
    pub(super) copied_entry_id: Option<String>,
    /// Wait for the user to confirm again before clearing the historical snapshots. Any changes made during the process will be immediately invalidated.
    pub(super) pending_clear_confirmation: Option<LogsTarget>,
    /// The write feedback is stored separately from historical queries, ensuring that updated results do not overwrite the operation results that need to be checked by users.
    pub(super) fill_feedback: HistoryFillFeedback,
    pub(super) fill_operation: Option<HistoryFillOperation>,
    pub(super) clear_target_in_flight: Option<LogsTarget>,
    /// Deletion/cleanup results that are converged during the period when the session is hidden or
    /// the target leaves the system. Each target can have at most one such result. If the limit is
    /// exceeded, the oldest result will be eliminated. This ensures that the results are not
    /// silently discarded, and also prevents unbounded accumulation of data during long sessions
    /// when switching between multiple panes.
    deferred_mutations: Vec<DeferredMutationOutcome>,
    generation: u64,
    read_key: Option<HistoryReadKey>,
    /// The acceptance readiness needs to distinguish between "successful return of an empty list"
    /// and "no return yet"; it does not enter the normal build process. It only serves for the
    /// completion determination of acceptance reading, indicating that the trusted snapshot is
    /// still independently maintained by history_snapshot_key.
    #[cfg(feature = "right-rail-acceptance")]
    loaded_read_key: Option<HistoryReadKey>,
    #[cfg(feature = "right-rail-acceptance")]
    acceptance: right_rail_acceptance::LogsAcceptanceState,
    read_cancellation: Option<CancellationToken>,
    active_tab: LogsPanelTab,
    recordings: RecordingsTabState,
    _query_subscription: Subscription,
}

impl EventEmitter<LogsTerminalFillCompleted> for LogsView {}
impl EventEmitter<LogsRecordingEvent> for LogsView {}

impl LogsView {
    /// In the Root context, create a separate entity for the tool, and subscribe to detect any changes. Any previous successful feedback or relevant documents should be marked as invalid due to these changes.
    ///
    /// @author kongweiguang
    pub fn new(
        commands: Arc<CommandsService>,
        executor: ApplicationTaskExecutor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let query = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::locale::text("搜索命令", "Search commands"))
        });
        let query_subscription =
            cx.subscribe_in(&query, window, |view, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change)
                    && view.query_value != view.query.read(cx).value()
                {
                    let query = view.query.read(cx).value().to_string();
                    view.set_query(query, cx);
                }
            });
        Self {
            commands,
            executor,
            terminal_fill_service: None,
            query,
            query_value: String::new(),
            target: None,
            host_display_names: HashMap::new(),
            theme_mode: ThemeMode::System,
            active: false,
            data_entrance: TargetDataEntrance::default(),
            motion_override: None,
            telemetry: LogsTelemetry::default(),
            source: None,
            page: 1,
            page_size: PAGE_SIZE,
            entries: Vec::new(),
            history_snapshot_key: None,
            loading: false,
            error: None,
            status: None,
            copied_entry_id: None,
            pending_clear_confirmation: None,
            fill_feedback: HistoryFillFeedback::default(),
            fill_operation: None,
            clear_target_in_flight: None,
            deferred_mutations: Vec::new(),
            generation: 0,
            read_key: None,
            #[cfg(feature = "right-rail-acceptance")]
            loaded_read_key: None,
            #[cfg(feature = "right-rail-acceptance")]
            acceptance: right_rail_acceptance::LogsAcceptanceState::default(),
            read_cancellation: None,
            active_tab: LogsPanelTab::History,
            recordings: RecordingsTabState::default(),
            _query_subscription: query_subscription,
        }
    }

    /// The terminal held by the injected composite root is used in the use case; the log view does not create sessions on its own or bypasses the writer.
    ///
    /// @author kongweiguang
    pub(crate) fn set_terminal_fill_service(
        &mut self,
        service: Option<Arc<SnippetExecutionService>>,
        cx: &mut Context<Self>,
    ) {
        self.terminal_fill_service = service;
        cx.notify();
    }

    /// The focus ticket must still be associated with the same activity view and target. This ensures that the new navigation action is not triggered after the asynchronous process is completed.
    ///
    /// @author kongweiguang
    pub(crate) fn terminal_fill_completion_is_current(
        &self,
        event: &LogsTerminalFillCompleted,
    ) -> bool {
        history_fill_completion_matches(
            self.active,
            self.fill_feedback.generation,
            self.target.as_ref(),
            self.fill_operation.is_some(),
            self.fill_feedback.unknown_target.is_some(),
            event,
        )
    }

    /// Synchronizes the projection of the names of hosts whose roots have been loaded. This operation only changes the readable labels associated with historical contexts, without affecting the frozen filter targets.
    ///
    /// @author kongweiguang
    pub fn set_host_display_names(
        &mut self,
        names: HashMap<HostId, SharedString>,
        cx: &mut Context<Self>,
    ) {
        if self.host_display_names != names {
            self.host_display_names = names;
            cx.notify();
        }
    }

    /// Language switching only refreshes the search placeholder, without re-creating the entered entities or clearing the current query and focus.
    ///
    /// @author kongweiguang
    pub fn refresh_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.query.update(cx, |input, cx| {
            input.set_placeholder(
                crate::locale::text("搜索命令", "Search commands"),
                window,
                cx,
            )
        });
        cx.notify();
    }

    /// When the generation of generations is changed, the old queries and pending entries will be
    /// canceled, while the results that are still being processed or awaiting verification will be
    /// retained. Data entries are only recorded for the target generation and interrupted samples.
    /// Only when the first valid result of the target is consumed will it be played back. Old lists
    /// are not cached.
    ///
    /// @author kongweiguang
    pub fn set_target(&mut self, target: Option<LogsTarget>, cx: &mut Context<Self>) {
        if self.target == target {
            let detail_changed = self
                .target
                .as_ref()
                .zip(target.as_ref())
                .is_some_and(|(current, next)| current.detail != next.detail);
            if detail_changed {
                self.target = target;
                cx.notify();
            }
            return;
        }
        self.cancel_read();
        self.cancel_terminal_fill();
        self.fill_feedback.begin_interaction();
        // After the target leaves, any deletion/cleanup results achieved during the hiding period
        // will no longer be visible. These results are invalidated permanently and cannot be
        // retried. It is important to note that any operation feedback related to these expired
        // results will still be displayed when the target returns to the visible state. This
        // behavior constitutes an act of fraud.
        self.deferred_mutations.clear();
        #[cfg(feature = "right-rail-acceptance")]
        self.acceptance
            .invalidate_pending("Logs target changed during acceptance seeding");
        self.generation = self.generation.wrapping_add(1).max(1);
        self.target = target;
        self.entries.clear();
        self.history_snapshot_key = None;
        #[cfg(feature = "right-rail-acceptance")]
        {
            self.loaded_read_key = None;
        }
        self.page = 1;
        self.loading = false;
        self.error = None;
        self.status = None;
        self.copied_entry_id = None;
        self.pending_clear_confirmation = None;
        let has_target = self.target.is_some();
        // First, complete the read-only effect judgment for the self. Then, adjust the borrow-in
        // state to avoid overlapping borrows during parameter evaluation. When there is no target,
        // armed remains false, and allow_motion will not be consumed. This saves one round of
        // system preference queries through SPI.
        let allow_motion = has_target && self.data_motion_allowed(cx.reduce_motion());
        self.data_entrance
            .target_changed(has_target, allow_motion, Instant::now());
        if self.active {
            self.reload_history(cx);
        }
        cx.notify();
    }

    /// Theme changes only trigger a repaint. The colors are provided by the current window theme token, and no hard-coded theme copies are retained.
    ///
    /// @author kongweiguang
    pub fn set_theme_mode(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        if self.theme_mode != mode {
            self.theme_mode = mode;
            cx.notify();
        }
    }

    /// When hidden, read convergence is allowed, and cancellations of unaccepted entries are
    /// processed. After reappearance, the old success prompts or focus tickets cannot be used. Data
    /// area entries are immediately placed in position and frame requests are stopped; waiting is
    /// only retained if there are no successful results. Successes during hiding are silently
    /// consumed, and the same target is not re-entered after reappearance. Deletion/cleanup results
    /// from convergence during hiding are stored in a temporary storage area. When reappearing, the
    /// items are returned to the user according to the original target, and no prompts are written
    /// at the moment of hiding.
    ///
    /// @author kongweiguang
    pub fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }
        self.active = active;
        if active {
            // After the read-back, the expired waiting state is cleared first. Then, the
            // deletion/cleaning results achieved during the hidden period of the main target are
            // returned. The return only changes the display method. The authoritative read-back is
            // completed by the original asynchronous task. After the return is successful, it is
            // retained by the Preserve rule with a prompt.
            self.loading = false;
            self.deliver_deferred_mutations(cx);
            self.reload_history(cx);
            if self.recordings.service.is_some()
                && (self.active_tab == LogsPanelTab::Recordings || !self.recordings.loaded)
            {
                self.reload_recordings(cx);
            }
        } else {
            self.cancel_terminal_fill();
            self.fill_feedback.begin_interaction();
            self.copied_entry_id = None;
            self.pending_clear_confirmation = None;
            self.recordings.clear_transient_state();
            self.data_entrance.settle();
            #[cfg(feature = "right-rail-acceptance")]
            if self
                .acceptance
                .invalidate_pending("Logs panel was hidden during acceptance seeding")
            {
                self.loading = false;
            }
        }
        cx.notify();
    }

    /// Submit the deleted/cleaned results to the currently visible target: Successfully written
    /// back and confirmed (future authoritative readbacks will be preserved according to Preserve).
    /// If there is a failure, an error message will be generated. Results that do not belong to the
    /// current target will continue to wait without being automatically processed.
    ///
    /// @author kongweiguang
    fn deliver_deferred_mutations(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let delivered = self
            .deferred_mutations
            .iter()
            .position(|outcome| outcome.target == target)
            .map(|index| self.deferred_mutations.remove(index));
        let Some(outcome) = delivered else {
            return;
        };
        match outcome.message {
            MutationMessage::Confirmed(text) => {
                // Returning to the new visible results: First, start a new interaction context to
                // avoid being intercepted by old generation rules. The subsequent authoritative
                // read-back uses the generation's Preserve setting, ensuring that it will not be
                // cleared during the same frame.
                let interaction = self.fill_feedback.begin_interaction();
                self.status = Some(text.clone());
                self.fill_feedback.confirm(interaction, text);
            }
            MutationMessage::Failed(error) => {
                self.error = Some(error);
            }
        }
        cx.notify();
    }

    /// Return the snapshot of the observation count during the historical view operation, to assist in diagnosing and verifying the true state of the branch during regression.
    ///
    /// @author kongweiguang
    pub fn telemetry(&self) -> LogsTelemetry {
        self.telemetry
    }

    /// In all cases, the dynamic motion judgment should prioritize the use of reduce_motion within the application. If there is an explicit override, the override value will be used; otherwise, the system preferences will be considered.
    ///
    /// @author kongweiguang
    fn data_motion_allowed(&self, reduce_motion: bool) -> bool {
        if reduce_motion {
            return false;
        }
        if let Some(allowed) = self.motion_override {
            return allowed;
        }
        motion_allowed(false)
    }

    /// Based on the currently confirmed records and the range of panes, extract the relevant text. This prevents users from clicking on old rows in order to copy data from another destination. Effective operations ensure that any previous success notifications are no longer displayed.
    ///
    /// @author kongweiguang
    pub(super) fn copy_entry(&mut self, entry_id: &str, cx: &mut Context<Self>) {
        if !self.history_snapshot_is_current() {
            return;
        }
        let Some(target) = self.target.as_ref().filter(|_| self.active) else {
            return;
        };
        let Some(command) = self
            .entries
            .iter()
            .find(|entry| entry.id == entry_id && target.scope().contains_entry(entry))
            .map(|entry| entry.command.clone())
        else {
            return;
        };
        self.fill_feedback.begin_interaction();
        cx.write_to_clipboard(ClipboardItem::new_string(command));
        self.copied_entry_id = Some(entry_id.to_owned());
        self.status = Some(crate::locale::text("命令已复制", "Command copied").to_string());
        cx.notify();
    }

    /// After verifying that the historical rows still belong to the currently confirmed snapshot, the type-based event is used to open the new segment form through the Root, and the command is filled in advance.
    ///
    /// @author kongweiguang
    pub(super) fn save_entry_as_snippet(&mut self, entry_id: &str, cx: &mut Context<Self>) -> bool {
        if !self.history_snapshot_is_current() {
            return false;
        }
        let Some(target) = self.target.as_ref().filter(|_| self.active) else {
            return false;
        };
        let Some(command) = self
            .entries
            .iter()
            .find(|entry| entry.id == entry_id && target.scope().contains_entry(entry))
            .map(|entry| entry.command.clone())
            .filter(|command| !command.trim().is_empty())
        else {
            return false;
        };
        cx.emit(LogsRecordingEvent::SaveCommandAsSnippet { command });
        true
    }

    /// Disabling the history entry error message does not affect the verification of unknown results.
    ///
    /// @author kongweiguang
    pub(super) fn dismiss_fill_problem(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.fill_feedback.status,
            Some(HistoryFillStatus::Problem(_))
        ) {
            self.fill_feedback.status = None;
            cx.notify();
        }
    }

    /// Only those visible terminals that are frozen during the click operation will receive single-line Paste operations. No new entries will be added, and any failed or unknown responses from earlier requests will remain intact.
    ///
    /// @author kongweiguang
    pub(super) fn fill_entry(
        &mut self,
        entry_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.active
            || self.loading
            || !self.history_snapshot_is_current()
            || self.clear_target_in_flight.is_some()
            || self.fill_operation.is_some()
            || self.fill_feedback.unknown_target.is_some()
        {
            return;
        }
        let (Some(target), Some(service)) =
            (self.target.clone(), self.terminal_fill_service.clone())
        else {
            return;
        };
        let Some(command) = self
            .entries
            .iter()
            .find(|entry| entry.id == entry_id && target.scope().contains_entry(entry))
            .map(|entry| entry.command.clone())
            .filter(|command| history_fill_command_is_valid(command))
        else {
            return;
        };

        let generation = self.fill_feedback.begin_interaction();
        let binding = target.binding().clone();
        let expected_focus = window.focused(cx);
        let cancellation = CancellationToken::new();
        self.fill_operation = Some(HistoryFillOperation {
            generation,
            entry_id: entry_id.to_owned(),
            target: target.clone(),
            cancellation: cancellation.clone(),
        });
        let executor = self.executor.clone();
        cx.spawn_in(window, async move |this, cx| {
            let fill_binding = binding.clone();
            let result = executor
                .run_cancellable(cancellation, move |operation_cancellation| async move {
                    service
                        .fill_direct(
                            SnippetRenderResult {
                                command,
                                sensitive: false,
                            },
                            fill_binding,
                            operation_cancellation,
                        )
                        .await
                        .map(|_| ())
                })
                .await;
            let _ = cx.update(|_, app| {
                let _ = this.update(app, |view, cx| {
                    if !view.fill_operation.as_ref().is_some_and(|operation| {
                        operation.generation == generation && operation.target == target
                    }) {
                        return;
                    }
                    view.fill_operation = None;
                    let same_target = view.target.as_ref() == Some(&target);
                    match result {
                        Ok(()) => {
                            let current = view.fill_feedback.confirm(
                                generation,
                                crate::locale::text(
                                    "已向原终端填入命令，可在终端编辑",
                                    "Command filled in the original terminal; you can keep editing",
                                )
                                .to_string(),
                            );
                            if same_target && view.active && current {
                                cx.emit(LogsTerminalFillCompleted {
                                    binding,
                                    expected_focus,
                                    generation,
                                });
                            }
                        }
                        Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                            view.fill_feedback.outcome_unknown(target);
                        }
                        Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
                            view.fill_feedback.fail(
                                crate::locale::text("终端填入已取消", "Terminal fill cancelled")
                                    .to_string(),
                            );
                        }
                        Err(error) => {
                            view.fill_feedback.fail(error.public_message().to_owned());
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// The switch target only notifies use cases that have not yet committed their writes; ongoing operations are retained until a clear or unknown acknowledgment is received.
    ///
    /// @author kongweiguang
    fn cancel_terminal_fill(&mut self) {
        if let Some(operation) = self.fill_operation.as_ref() {
            operation.cancellation.cancel();
        }
    }

    /// The results of deletions and clean-ups that are temporarily stored during the hidden state
    /// or when targets leave the system. Only the latest result for each target is retained. It’s
    /// impossible for the same target to have two valid write operations in progress simultaneously
    /// (gate operations). Repeated arrivals will only result in older, replaced results. The oldest
    /// entries are eliminated to prevent unbounded accumulation due to repeated switching between
    /// targets.
    ///
    /// @author kongweiguang
    fn defer_mutation_outcome(&mut self, outcome: DeferredMutationOutcome) {
        if let Some(existing) = self
            .deferred_mutations
            .iter_mut()
            .find(|existing| existing.target == outcome.target)
        {
            *existing = outcome;
            return;
        }
        if self.deferred_mutations.len() >= DEFERRED_MUTATION_LIMIT {
            self.deferred_mutations.remove(0);
        }
        self.deferred_mutations.push(outcome);
    }

    /// Only successful queries related to the current UI binding are accepted. Empty historical records are considered valid responses, while incomplete or failed queries will not be accepted.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn right_rail_acceptance_history_ready(&self, binding: &UiSessionBinding) -> bool {
        let Some(target) = self.target.as_ref() else {
            return false;
        };
        let expected_key = HistoryReadKey {
            target: target.clone(),
            query: self.query_value.clone(),
            source: self.source,
        };
        self.active
            && target.binding() == binding
            && !self.loading
            && self.error.is_none()
            && self.loaded_read_key.as_ref() == Some(&expected_key)
    }

    /// Only when the successful results still correspond to the current target/query/source, can
    /// the old empty state and range counts be considered confirmed data. Filter refreshing remains
    /// valid to avoid the disappearance of content during the waiting period; new targets or new
    /// filters cannot borrow from old snapshots.
    ///
    /// @author kongweiguang
    pub(super) fn history_snapshot_is_current(&self) -> bool {
        let Some(target) = self.target.as_ref() else {
            return false;
        };
        self.history_snapshot_key.as_ref().is_some_and(|trusted| {
            trusted.target == *target
                && trusted.query == self.query_value
                && trusted.source == self.source
        })
    }

    /// During the process of new entries being filtered or when there are failures in processing,
    /// some old entries may still remain in memory. However, these entries cannot be displayed in
    /// the current list or used for any actions. Only those entries whose keys still match will be
    /// returned. As the filtering process is refreshed, only the valid entries are retained. On the
    /// other hand, those entries whose keys have been cleared will be hidden during the switching
    /// of targets.
    ///
    /// @author kongweiguang
    pub(super) fn displayed_entries(&self) -> &[CommandHistoryEntry] {
        if self.history_snapshot_is_current() {
            &self.entries
        } else {
            &[]
        }
    }

    /// Only the last 100 items of the specified generation are queried; authoritative updates do
    /// not affect the feedback provided, and empty results can still indicate that the reading
    /// process is complete. When a request is initiated, the target generation is captured. Late
    /// results will be rejected by the generation, and no new opportunities to consume the new
    /// targets will be available. Regular updates do not promise to retain `status`: it may refer
    /// to old results that have been replaced by new interactions.
    ///
    /// @author kongweiguang
    pub(super) fn reload_history(&mut self, cx: &mut Context<Self>) {
        self.reload_history_with(cx, HistoryStatusPolicy::Replace);
    }

    /// After the deletion/cleanup is successful, the read-back only updates the list, without
    /// erasing the newly generated confirmation messages. The generation at the time of initiation
    /// is recorded, so that any new interactions during the read-back process can still take over
    /// the prompt.
    ///
    /// @author kongweiguang
    fn reload_history_after_mutation(&mut self, interaction: u64, cx: &mut Context<Self>) {
        self.reload_history_with(cx, HistoryStatusPolicy::Preserve(interaction));
    }

    /// Read-back implementation: The same request identity, generation, and entry rules are used. Only when the results are persisted to disk, will the operation prompts be processed according to the policy.
    ///
    /// @author kongweiguang
    fn reload_history_with(&mut self, cx: &mut Context<Self>, status_policy: HistoryStatusPolicy) {
        let Some(target) = self.target.clone() else {
            self.cancel_read();
            self.entries.clear();
            self.history_snapshot_key = None;
            self.loading = false;
            #[cfg(feature = "right-rail-acceptance")]
            {
                self.loaded_read_key = None;
            }
            return;
        };
        let request_key = HistoryReadKey {
            target,
            query: self.query_value.clone(),
            source: self.source,
        };
        #[cfg(feature = "right-rail-acceptance")]
        if self
            .loaded_read_key
            .as_ref()
            .is_some_and(|loaded| loaded != &request_key)
        {
            self.loaded_read_key = None;
        }
        if !self.active {
            if self
                .read_key
                .as_ref()
                .is_some_and(|current| current != &request_key)
            {
                self.cancel_read();
                self.generation = self.generation.wrapping_add(1).max(1);
                self.loading = false;
                #[cfg(feature = "right-rail-acceptance")]
                {
                    self.loaded_read_key = None;
                }
            }
            return;
        }
        if self.clear_target_in_flight.as_ref() == Some(&request_key.target) {
            self.loading = true;
            cx.notify();
            return;
        }
        if self.read_key.as_ref() == Some(&request_key)
            && self
                .read_cancellation
                .as_ref()
                .is_some_and(|cancellation| !cancellation.is_cancelled())
        {
            return;
        }

        self.cancel_read();
        self.generation = self.generation.wrapping_add(1).max(1);
        let generation = self.generation;
        let cancellation = CancellationToken::new();
        self.read_cancellation = Some(cancellation.clone());
        self.read_key = Some(request_key.clone());
        #[cfg(feature = "right-rail-acceptance")]
        {
            self.loaded_read_key = None;
        }
        let request = request_key.target.scope().list_request(
            request_key.query.clone(),
            request_key.source,
            HISTORY_LIMIT,
        );
        let commands = self.commands.clone();
        let executor = self.executor.clone();
        let entrance_epoch = self.data_entrance.epoch();
        self.loading = true;
        self.error = None;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |operation_cancellation| async move {
                    if operation_cancellation.is_cancelled() {
                        return Err(AppError::cancelled("命令历史查询已取消"));
                    }
                    let result = commands.list_history(request).await;
                    if operation_cancellation.is_cancelled() {
                        return Err(AppError::cancelled("命令历史查询已取消"));
                    }
                    result
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.response_is_current(generation, &request_key) {
                    view.telemetry.stale_responses_rejected =
                        view.telemetry.stale_responses_rejected.saturating_add(1);
                    return;
                }
                view.loading = false;
                view.read_key = None;
                view.read_cancellation = None;
                match result {
                    Ok(entries) => {
                        view.entries = entries.into_iter().take(HISTORY_LIMIT).collect();
                        view.history_snapshot_key = Some(request_key.clone());
                        view.page =
                            logs_page_window(view.page, view.entries.len(), view.page_size).0;
                        // Only the read-back triggered by deletion/cleanup retains the confirmation
                        // of the newly written data; other refreshes still remove old prompts that
                        // may have been replaced by new interactions.
                        if status_policy == HistoryStatusPolicy::Replace {
                            view.status = None;
                        }
                        // For successful results, they must be consumed immediately upon
                        // appearance. The same applies to hidden elements: otherwise, the waiting
                        // time will exceed the hidden period, and any subsequent refreshments of
                        // the same target will cause the already visible data to become invisible
                        // again. The "active" flag determines whether the element should be
                        // displayed or not. Elements that have successfully been hidden will be
                        // placed in a silent state withanimate=false; only those without any
                        // successful results will continue to remain visible. Caches for elements
                        // that are currently prohibited from being animated are checked first,
                        // preventing unnecessary system queries. Since Windows doesn’t have
                        // real-time system events, short-lived animations that are already started
                        // may complete naturally. Any changes made usingreduce_motion within the
                        // application will still be applied in the next frame by therender
                        // function.
                        let animate = view.active
                            && view.data_entrance.awaiting_result()
                            && view.data_entrance.allows_motion()
                            && view.data_motion_allowed(cx.reduce_motion());
                        let entrance_started =
                            view.data_entrance
                                .ready(entrance_epoch, Instant::now(), animate);
                        if entrance_started {
                            view.telemetry.started_entrances =
                                view.telemetry.started_entrances.saturating_add(1);
                        }
                        #[cfg(feature = "right-rail-acceptance")]
                        {
                            view.loaded_read_key = Some(request_key.clone());
                        }
                    }
                    Err(error) => {
                        view.error = Some(error.public_message().to_owned());
                        // When the read-back of the authoritative data fails after
                        // deletion/cleanup, the list becomes unreliable. The newly written
                        // confirmation should not lead users to believe that the list has been
                        // verified. Any related errors must be replaced to prevent simultaneous
                        // occurrence of "deleted" status and query failures. Only data that still
                        // belongs to the same interaction will be cleaned up, to avoid accidentally
                        // deleting prompts generated by users' new operations.
                        if let HistoryStatusPolicy::Preserve(interaction) = status_policy
                            && view.fill_feedback.generation == interaction
                        {
                            view.status = None;
                        }
                        #[cfg(feature = "right-rail-acceptance")]
                        {
                            view.loaded_read_key = None;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// During deletion, the row and pane scope will be rechecked, and any previous success notifications will be canceled. Backend updates will not cause duplicate invalidations.
    ///
    /// @author kongweiguang
    pub(super) fn delete_entry(&mut self, requested_entry_id: &str, cx: &mut Context<Self>) {
        if !self.active
            || self.loading
            || !self.history_snapshot_is_current()
            || self.clear_target_in_flight.is_some()
        {
            return;
        }
        let Some(target) = self.target.clone() else {
            return;
        };
        let Some(entry_id) = self
            .entries
            .iter()
            .find(|entry| entry.id == requested_entry_id && target.scope().contains_entry(entry))
            .map(|entry| entry.id.clone())
        else {
            return;
        };
        self.fill_feedback.begin_interaction();
        self.copied_entry_id = None;
        self.pending_clear_confirmation = None;
        let interaction = self.fill_feedback.generation;
        let commands = self.commands.clone();
        let executor = self.executor.clone();
        self.loading = true;
        self.error = None;
        self.status =
            Some(crate::locale::text("正在删除历史记录…", "Deleting history entry…").to_string());
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    if cancellation.is_cancelled() {
                        return Err(AppError::cancelled("命令历史删除已取消"));
                    }
                    let result = commands.delete_history(entry_id).await;
                    if cancellation.is_cancelled() {
                        return Err(AppError::cancelled("命令历史删除结果未确认"));
                    }
                    result
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.operation_target_is_current(&target) {
                    // The panel is hidden, or the target has temporarily left the scene. Therefore,
                    // the results cannot be written to other targets’ views. They are temporarily
                    // stored under the name of the originating target, and will be returned to
                    // their original state when the target reappears. If the target is replaced,
                    // all previous results become invalid.
                    let message = match result {
                        Ok(true) => MutationMessage::Confirmed(
                            crate::locale::text("历史记录已删除", "History entry deleted")
                                .to_string(),
                        ),
                        Ok(false) => MutationMessage::Confirmed(
                            crate::locale::text(
                                "历史记录已不存在",
                                "History entry no longer exists",
                            )
                            .to_string(),
                        ),
                        Err(error) => MutationMessage::Failed(error.public_message().to_owned()),
                    };
                    view.defer_mutation_outcome(DeferredMutationOutcome { target, message });
                    return;
                }
                match result {
                    Ok(true) => {
                        // The success message is only displayed during the deletion process: once
                        // the user changes the filtering criteria or starts any other operations,
                        // the confirmation message still needs to be refreshed in the list.
                        // However, the old confirmation message cannot be written back, and the new
                        // message generated during the deletion process will remain visible.
                        if view.fill_feedback.generation == interaction {
                            view.status = Some(
                                crate::locale::text("历史记录已删除", "History entry deleted")
                                    .to_string(),
                            );
                        }
                        // After the deletion is successful, only the list is synchronized during the read-back process. Otherwise, the confirmation message will be cleared immediately after the successful result.
                        view.reload_history_after_mutation(interaction, cx);
                    }
                    Ok(false) => {
                        if view.fill_feedback.generation == interaction {
                            view.status = Some(
                                crate::locale::text(
                                    "历史记录已不存在",
                                    "History entry no longer exists",
                                )
                                .to_string(),
                            );
                        }
                        view.reload_history_after_mutation(interaction, cx);
                    }
                    Err(error) => {
                        view.loading = false;
                        view.status = None;
                        view.error = Some(error.public_message().to_owned());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Freezes the currently eligible terminal targets for use in modal confirmation dialogs and state machine testing purposes.
    ///
    /// @author kongweiguang
    pub(super) fn arm_clear_history_confirmation(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<LogsTarget> {
        let available = matches!(
            self.commands.history_availability(),
            CommandHistoryAvailability::Available
        );
        if !self.active
            || !available
            || self.loading
            || self.clear_target_in_flight.is_some()
            || !self.history_snapshot_is_current()
            || self.entries.is_empty()
        {
            return None;
        }
        let target = self.target.clone()?;
        self.pending_clear_confirmation = Some(target.clone());
        cx.notify();
        Some(target)
    }

    /// The popover for double confirmation of "Clear Command History" in the right rail: The height of the card remains unchanged, and it is clearly indicated that this action is not affected by search filters and cannot be undone.
    ///
    /// @author kongweiguang
    pub(super) fn request_clear_history_confirmation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(target) = self.arm_clear_history_confirmation(cx) else {
            return false;
        };
        let theme = ThemeTokens::current(window, cx).for_tool_panel();
        let entity = cx.entity().clone();
        let target_label = target.label();
        let target_detail = target.detail().to_owned();
        let expected_target = target;
        window.open_alert_dialog(cx, move |alert, _, _| {
            let confirm_entity = entity.clone();
            let cancel_entity = entity.clone();
            let close_entity = entity.clone();
            let confirm_target = expected_target.clone();
            alert
                .backdrop_blur(theme.modal_blur_radius)
                .surface_backdrop_filter(theme.floating_blur_radius, theme.floating_saturation)
                .bg(theme.floating_surface)
                .rounded(theme.radius_dialog)
                .title(crate::locale::text(
                    "清空命令历史？",
                    "Clear command history?",
                ))
                .description(crate::locale::text(
                    "将清空当前终端的全部命令历史（不受当前搜索筛选影响），此操作无法撤销。",
                    "This will clear all command history for the current terminal regardless of active search filters. This action cannot be undone.",
                ))
                .child(
                    div()
                        .w_full()
                        .px(theme.metrics.panel_padding)
                        .py(theme.metrics.gap)
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary)
                        .flex()
                        .items_center()
                        .gap(theme.metrics.gap)
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(theme.text_xs)
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(target_label.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(target_detail.clone()),
                        ),
                )
                .confirm()
                .cancel_text(crate::locale::text("取消", "Cancel"))
                .ok_text(crate::locale::text("清空历史", "Clear history"))
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _, app| {
                    confirm_entity.update(app, |view, cx| {
                        view.confirm_clear_history(&confirm_target, cx);
                    });
                    true
                })
                .on_cancel(move |_, _, app| {
                    cancel_entity.update(app, |view, cx| {
                        view.cancel_clear_history_confirmation(cx);
                    });
                    true
                })
                .on_close(move |_, _, app| {
                    close_entity.update(app, |view, cx| {
                        view.cancel_clear_history_confirmation(cx);
                    });
                })
        });
        true
    }

    /// Cancel the confirmation of the command history twice. Do not modify the list data or query conditions.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_clear_history_confirmation(&mut self, cx: &mut Context<Self>) {
        if self.pending_clear_confirmation.take().is_some() {
            cx.notify();
        }
    }

    /// The clearing operation is only performed when it is confirmed that the target still matches exactly with the frozen target and the currently active terminal. This prevents accidental deletion of new target records after changing the terminal.
    ///
    /// @author kongweiguang
    pub(super) fn confirm_clear_history(
        &mut self,
        expected_target: &LogsTarget,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(pending) = self.pending_clear_confirmation.take() else {
            return false;
        };
        if pending != *expected_target || self.target.as_ref() != Some(&pending) {
            cx.notify();
            return false;
        }
        self.clear_history(cx);
        true
    }

    /// Clear the pane scope that was frozen during the click operation, and stop displaying success
    /// notifications. Repeated clicks will only be processed before asynchronous cleanup begins.
    /// The direct access point is retained to ensure compatibility with
    /// `right_rail_acceptance_clear_history` acceptance and confirmation callback mechanisms.
    ///
    /// @author kongweiguang
    fn clear_history(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else {
            return;
        };
        if self.loading
            || !self.history_snapshot_is_current()
            || self.clear_target_in_flight.is_some()
            || !self.active
        {
            return;
        }
        self.fill_feedback.begin_interaction();
        self.copied_entry_id = None;
        self.pending_clear_confirmation = None;
        let interaction = self.fill_feedback.generation;
        let scope = target.scope().clone();
        let request = scope.clear_request();
        let commands = self.commands.clone();
        let executor = self.executor.clone();
        self.clear_target_in_flight = Some(target.clone());
        self.cancel_read();
        self.generation = self.generation.wrapping_add(1).max(1);
        self.loading = true;
        self.error = None;
        self.status =
            Some(crate::locale::text("正在清理历史记录…", "Clearing history…").to_string());
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    if cancellation.is_cancelled() {
                        return Err(AppError::cancelled("命令历史清理已取消"));
                    }
                    let result = commands.clear_history(request).await;
                    if cancellation.is_cancelled() {
                        return Err(AppError::cancelled("命令历史清理结果未确认"));
                    }
                    result
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.clear_target_in_flight.as_ref() != Some(&target) {
                    return;
                }
                view.clear_target_in_flight = None;
                if view.operation_target_is_current(&target) {
                    match result {
                        Ok(count) => {
                            view.loading = false;
                            if view.fill_feedback.generation == interaction {
                                view.status = Some(
                                    crate::locale::text(
                                        format!("已清理 {count} 条历史记录"),
                                        format!("Cleared {count} history entries"),
                                    )
                                    .to_string(),
                                );
                            }
                            // Same as deletion: It is confirmed that this generation will be retained
                            // by the read-back process, to avoid a crash at the next frame. If the
                            // user has changed the filter settings, and the Preserve generation does
                            // not match, the current prompt will not be rewritten either.
                            view.reload_history_after_mutation(interaction, cx);
                        }
                        Err(error) => {
                            view.loading = false;
                            view.status = None;
                            view.error = Some(error.public_message().to_owned());
                        }
                    }
                } else {
                    // If the panel is hidden or the target temporarily leaves the scene, the
                    // cleanup results will also be temporarily stored under the original target’s
                    // name. When the target reappears, these results will be returned to it.
                    // However, if the target is replaced, all temporary storage will be lost, and
                    // no new views will be allocated to the new target.
                    view.loading = false;
                    let message = match result {
                        Ok(count) => MutationMessage::Confirmed(
                            crate::locale::text(
                                format!("已清理 {count} 条历史记录"),
                                format!("Cleared {count} history entries"),
                            )
                            .to_string(),
                        ),
                        Err(error) => MutationMessage::Failed(error.public_message().to_owned()),
                    };
                    view.defer_mutation_outcome(DeferredMutationOutcome { target, message });
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The search input interface shares the same change management mechanism as the native
    /// acceptance process. This ensures that cache updates are not carried out prematurely, thereby
    /// avoiding situations where successful feedback is missed or rules related to focus are
    /// violated. The new search interface introduces a new interactive context, and any old
    /// operation prompts will immediately become ineffective. There is no longer any need to
    /// display waiting windows for new queries.
    ///
    /// @author kongweiguang
    fn set_query(&mut self, query: String, cx: &mut Context<Self>) {
        if self.query_value == query {
            return;
        }
        self.fill_feedback.begin_interaction();
        self.status = None;
        self.copied_entry_id = None;
        self.query_value = query;
        self.page = 1;
        self.reload_history(cx);
    }

    /// When the source is changed, the pagination is reset and any successful feedback is
    /// invalidated. The old queries will be canceled and their generation will be checked. Both the
    /// source and the search belong to the same query identity; switching between them means that
    /// the old operations become invalid.
    ///
    /// @author kongweiguang
    pub(super) fn set_source(
        &mut self,
        source: Option<CommandHistorySource>,
        cx: &mut Context<Self>,
    ) {
        if self.source == source {
            return;
        }
        self.fill_feedback.begin_interaction();
        self.status = None;
        self.copied_entry_id = None;
        self.source = source;
        self.page = 1;
        self.reload_history(cx);
    }

    /// Determines whether search terms or non-default source filtering is enabled. This is useful for distinguishing between “empty history” and “no matches” when there are no results at all.
    ///
    /// @author kongweiguang
    pub(super) fn has_active_filters(&self) -> bool {
        !self.query_value.trim().is_empty() || self.source.is_some()
    }

    /// Only the search terms are removed, while the source filtering remains intact. Old feedback
    /// is cleared, and the cache is updated accordingly, to avoid duplicate queries from
    /// subscribers. Clearing the search also triggers a new query process. If the old prompts still
    /// appear, it means the current results are no longer valid.
    ///
    /// @author kongweiguang
    pub(super) fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.fill_feedback.begin_interaction();
        self.status = None;
        self.copied_entry_id = None;
        self.query_value.clear();
        self.page = 1;
        self.query.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
        });
        self.reload_history(cx);
        cx.notify();
    }

    /// One-click deletion of search terms and source filters, along with reloading all command histories related to the current target.
    ///
    /// @author kongweiguang
    pub(super) fn clear_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.query_value.is_empty() && self.source.is_none() {
            return;
        }
        self.fill_feedback.begin_interaction();
        self.status = None;
        self.copied_entry_id = None;
        self.query_value.clear();
        self.source = None;
        self.page = 1;
        self.query.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
        });
        self.reload_history(cx);
        cx.notify();
    }

    /// Pagination only adjusts the local projection of the existing query results. At the same
    /// time, it also renders the old success messages and focuses on the current document.
    /// Pagination involves new user interactions; deletions/clearances cannot continue across
    /// pages, meaning the current view cannot be maintained after pagination.
    ///
    /// @author kongweiguang
    pub(super) fn set_page(&mut self, page: usize, cx: &mut Context<Self>) {
        if !self.history_snapshot_is_current() {
            return;
        }
        let (page, _, _) = logs_page_window(page, self.entries.len(), self.page_size);
        if self.page != page {
            self.fill_feedback.begin_interaction();
            self.status = None;
            self.copied_entry_id = None;
            self.page = page;
            cx.notify();
        }
    }

    /// Query results are organized by generation, along with detailed information about the targets and the identities involved in the filtering process. The panel’s visibility is not affected by this process; the response status message from the current request remains intact.
    ///
    /// @author kongweiguang
    fn response_is_current(&self, generation: u64, request: &HistoryReadKey) -> bool {
        response_matches_request(self.generation, generation, self.read_key.as_ref(), request)
    }

    /// The writing operation is completed according to the confirmed scope. Any changes in the results during the same search process should not cause issues during refresh operations.
    ///
    /// @author kongweiguang
    fn operation_target_is_current(&self, target: &LogsTarget) -> bool {
        operation_matches_target(self.active, self.target.as_ref(), target)
    }

    /// Cancel collaborative queries when the target or filter identity changes; confirmed write operations use separate capture ranges.
    ///
    /// @author kongweiguang
    fn cancel_read(&mut self) {
        if let Some(cancellation) = self.read_cancellation.take() {
            cancellation.cancel();
        }
        self.read_key = None;
    }
}

/// The update of the view is only possible when the request generation, target, and filters are matched simultaneously. The hidden state does not affect the validity of the requests.
///
/// @author kongweiguang
fn response_matches_request(
    current_generation: u64,
    request_generation: u64,
    current_request: Option<&HistoryReadKey>,
    request: &HistoryReadKey,
) -> bool {
    current_generation == request_generation && current_request == Some(request)
}

/// Confirmed historical write operations only consider pane binding; changes in the search generation within the same pane do not affect the write range.
///
/// @author kongweiguang
fn operation_matches_target(
    active: bool,
    current_target: Option<&LogsTarget>,
    request_target: &LogsTarget,
) -> bool {
    active && current_target == Some(request_target)
}

/// Pasting follows the single-line constraints specified in the segments, ensuring that any line breaks from previous operations are not implicitly executed at the end of the text.
///
/// @author kongweiguang
pub(super) fn history_fill_command_is_valid(command: &str) -> bool {
    let command = command.trim();
    !command.is_empty() && !command.contains(['\r', '\n'])
}

/// The completion of writing does not equal the focus authorization. Only when the view, target, and generation have not changed and the results have converged can the focus be returned.
///
/// @author kongweiguang
fn history_fill_completion_matches(
    active: bool,
    generation: u64,
    target: Option<&LogsTarget>,
    operation_pending: bool,
    outcome_unknown: bool,
    event: &LogsTerminalFillCompleted,
) -> bool {
    active
        && generation == event.generation
        && !operation_pending
        && !outcome_unknown
        && target.is_some_and(|target| target.binding() == &event.binding)
}

#[cfg(test)]
#[path = "../../../tests/unit/command_logs.rs"]
mod tests;
