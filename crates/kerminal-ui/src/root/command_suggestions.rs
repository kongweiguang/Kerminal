//! It is recommended to use running-state bridging in RootView’s terminal environment. The input of projections and candidate values should still be handled by a single controller.
//!
//! Root only transmits trusted contexts, explicit inputs, and current settings. This module integrates functions for canceling, querying, ghosting, and accepting CAS requests.
//!
//! @author kongweiguang

use crate::features::commands::inline_suggestions::appendable_suffix;
pub use crate::features::commands::inline_suggestions::{
    InlineSuggestionController, TerminalSuggestionAcceptance,
};
mod menu;
use kerminal_application::{
    AppResult,
    commands::{CommandsService, TerminalSuggestionProgress, TerminalSuggestionQuery},
    executor::ApplicationTaskExecutor,
    preferences::{
        TerminalCommandSuggestionMenuShortcut, TerminalCommandSuggestionPresentation,
        TerminalInlineSuggestionAcceptKey, TerminalInlineSuggestionSettings,
    },
    sessions::{
        ShellEditingAvailability, ShellEditingShell, ShellEditingSnapshot,
        ShellEditingUnavailableReason, TerminalCommandContext, TerminalCommandContextVersion,
        UiInputProjection, UiSessionBinding, UiTerminalInputRequest,
    },
};
use kerminal_domain::commands::{
    CommandHistoryTarget, CommandSuggestionActivation, CommandSuggestionCandidate,
    CommandSuggestionFeedbackAction, CommandSuggestionFeedbackRequest, SuggestionQueryMode,
    SuggestionSourceState,
};
use kerminal_domain::sessions::{SessionOwner, SessionTarget};
use kerminal_terminal::input::{KeyPhase, TerminalKey, TerminalKeyEvent};
pub use menu::{
    TerminalCommandSuggestionMenu, TerminalCommandSuggestionMenuEvent,
    TerminalCommandSuggestionMenuKey, TerminalSuggestionMenuProjection,
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The first provider query and its UI level are canceled by default; they are also canceled by the controller when new inputs or contexts become invalid.
pub struct TerminalSuggestionJob {
    query: TerminalSuggestionQuery,
    request_cancellation: CancellationToken,
    snapshot: Option<ShellEditingSnapshot>,
}

/// A read-only shell probe that has not been completed yet; the generation is used to reject late reads and continue with the input after it has been completed.
pub struct TerminalSuggestionSnapshotJob {
    pub binding: UiSessionBinding,
    pub request_generation: u64,
    pub cancellation: CancellationToken,
}

struct PendingSnapshot {
    binding: UiSessionBinding,
    generation: u64,
    mode: SuggestionQueryMode,
    cancellation: CancellationToken,
    previous_input: Option<DismissedSuggestionInput>,
}

/// Only the minimum identity confirmed at the time of closure will be saved; using it without proper input will cause changes in the input generation due to invalid key presses.
#[derive(Clone, Eq, PartialEq)]
struct DismissedSuggestionInput {
    binding: UiSessionBinding,
    prompt_epoch: u64,
    input: String,
    cursor: usize,
}

impl DismissedSuggestionInput {
    /// The identity must come from a verified Shell read-back operation. The actual content is not logged in either the debug or diagnostic logs.
    fn from_snapshot(snapshot: &ShellEditingSnapshot) -> Self {
        Self {
            binding: snapshot.binding.clone(),
            prompt_epoch: snapshot.context.prompt_epoch,
            input: snapshot.input.clone(),
            cursor: snapshot.cursor,
        }
    }
}

enum DismissedSuggestion {
    Confirmed(DismissedSuggestionInput),
    PendingInput(UiSessionBinding),
}

/// Inline ghosts that can be safely rendered; generation and prompt generations are used to avoid reusing visual states across panes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InlineSuggestionGhost {
    pub binding: kerminal_application::sessions::UiSessionBinding,
    pub expected_context: TerminalCommandContextVersion,
    pub request_generation: u64,
    pub candidate_id: String,
    /// It only contains the regular text that can be entered after the current Unicode cursor position. No terminal control sequences are included in this text.
    pub text: String,
}

/// Accept a single input receipt status of the candidate. The next event can only be retrieved after the previous event is successful and the context has been updated.
pub enum AcceptanceInputProgress {
    /// The current event has been written to the system. The caller can retrieve the next event from the returned context.
    Next { event_index: usize },
    /// All events were successfully processed. Only the space required for ongoing queries was allocated, thereby avoiding the need to handle excessive amounts of feedback messages.
    Complete {
        follow_up: Option<Box<TerminalSuggestionJob>>,
    },
    /// If the binding, generation, event order, or terminal state becomes invalid, the caller must stop accepting messages from the queue.
    Invalidated,
}

/// It is recommended to display the query results in the UI. Errors are only indicated as general issues, without revealing any detailed information about the specific errors encountered.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TerminalSuggestionQueryState {
    /// No queries or menus have been opened.
    #[default]
    Closed,
    /// The query has been submitted, but the results for this generation have not yet been received.
    Loading,
    /// The query was successful, and there is at least one candidate that can be displayed.
    Ready,
    /// The query was successful, but there were no candidates that meet the security policies.
    Empty,
    /// The query for the current generation failed. You can try again by entering the information again or opening the menu once more.
    Failed,
    /// The Shell currently cannot respond to the detection request. It is recommended to disable the entry and follow the specific recovery instructions provided. No promise can be made regarding whether the process will be retried as originally planned.
    Unavailable(ShellEditingUnavailableReason),
    /// Entering an excessive amount only affects that specific line. The recovery mechanism is triggered by the reduced actual input value, preventing users from repeatedly encountering such errors.
    InputTooLong,
}

struct PendingAcceptance {
    acceptance: TerminalSuggestionAcceptance,
    expected_context: TerminalCommandContextVersion,
    next_event_index: usize,
    input_in_flight: bool,
}

/// Let Root manage the recommended lifecycle through the same controller. Marking system will only save necessary short-term identity information.
#[derive(Default)]
pub struct TerminalCommandSuggestionBridge {
    controller: InlineSuggestionController,
    settings: Option<TerminalInlineSuggestionSettings>,
    pending_acceptance: Option<PendingAcceptance>,
    query_state: TerminalSuggestionQueryState,
    pending_snapshot: Option<PendingSnapshot>,
    next_snapshot_generation: u64,
    confirmed_snapshot: Option<ShellEditingSnapshot>,
    dismissed_suggestion: Option<DismissedSuggestion>,
    progress_final: bool,
    partial_failure: bool,
}

impl TerminalCommandSuggestionBridge {
    /// The native acceptance test fails, only revealing the status and length of the text. No user input or candidate text is displayed.
    #[cfg(feature = "right-rail-acceptance")]
    pub fn acceptance_diagnostic(&self) -> String {
        format!(
            "state={:?},pending={},confirmed={},suspended={},query={:?},candidates={}",
            self.query_state,
            self.pending_snapshot.is_some(),
            self.confirmed_snapshot.is_some(),
            self.controller.is_suspended(),
            self.controller
                .current_query()
                .map(|q| (q.input.chars().count(), q.cursor, q.mode)),
            self.controller.candidates().len()
        )
    }

    /// The first frame will remain closed if there are no trusted preference snapshots, to avoid setting additional behaviors for the user before the necessary data has been loaded.
    pub fn new() -> Self {
        Self::default()
    }

    /// When settings change, the old queries are canceled. Missing or disabled settings immediately clear the ghost and acceptable candidates.
    pub fn set_settings(&mut self, settings: Option<TerminalInlineSuggestionSettings>) {
        let changed = self.settings != settings;
        self.settings = settings;
        if changed || !self.is_enabled() {
            self.clear();
        }
    }

    /// If the session is switched, closed, or the runtime context is not trusted, the query will be canceled. The input projection status is maintained separately by the controller.
    ///
    /// @author kongweiguang
    pub fn observe_context(&mut self, context: Option<&TerminalCommandContext>) -> bool {
        if !self.is_enabled() {
            self.clear();
            return false;
        }
        let Some(context) = context else {
            self.clear();
            return false;
        };
        if let Some(pending) = self.pending_acceptance.as_ref() {
            let binding = binding_for_context(context);
            if pending.acceptance.binding != binding
                || pending.expected_context != context.version()
            {
                self.clear();
                return false;
            }
        }
        if self.pending_snapshot.as_ref().is_some_and(|pending| {
            pending.binding == binding_for_context(context)
                && context.prompt_ready
                && !context.alternate_screen
        }) {
            return true;
        }
        if self.confirmed_snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.binding == binding_for_context(context)
                && snapshot.context == context.version()
                && context.prompt_ready
                && !context.alternate_screen
        }) {
            return true;
        }
        self.controller.observe_context(context)
    }

    /// Only those presentation modes that are explicitly allowed, along with the most up-to-date valid inputs, can be used to generate requests. The validity of the context determines whether the current prompt can be queried or not.
    ///
    /// @author kongweiguang
    pub fn request(
        &mut self,
        context: &TerminalCommandContext,
        input: String,
        cursor: usize,
        mode: SuggestionQueryMode,
    ) -> Option<TerminalSuggestionJob> {
        if self.pending_acceptance.is_some() {
            self.clear();
            return None;
        }
        if !self.mode_enabled(mode) {
            self.clear();
            return None;
        }
        let Some((query, request_cancellation)) =
            self.controller.update_input(context, input, cursor, mode)
        else {
            self.query_state = TerminalSuggestionQueryState::Closed;
            return None;
        };
        self.query_state = TerminalSuggestionQueryState::Loading;
        Some(TerminalSuggestionJob {
            query,
            request_cancellation,
            snapshot: None,
        })
    }

    /// The manual menu allows reopening of previously closed states; only the last real snapshot that is still attributable is retained as the baseline for closing.
    pub fn begin_snapshot(
        &mut self,
        binding: UiSessionBinding,
        mode: SuggestionQueryMode,
    ) -> Option<TerminalSuggestionSnapshotJob> {
        if self.pending_acceptance.is_some() || !self.mode_enabled(mode) {
            return None;
        }
        let previous_input = if mode != SuggestionQueryMode::Menu || self.controller.is_suspended()
        {
            None
        } else {
            self.confirmed_snapshot
                .as_ref()
                .filter(|snapshot| snapshot.binding == binding)
                .map(DismissedSuggestionInput::from_snapshot)
                .or_else(|| match self.dismissed_suggestion.as_ref() {
                    Some(DismissedSuggestion::Confirmed(input)) if input.binding == binding => {
                        Some(input.clone())
                    }
                    _ => None,
                })
        };
        if mode == SuggestionQueryMode::Menu {
            self.dismissed_suggestion = None;
        }
        self.cancel_pending_snapshot();
        self.controller.cancel_query();
        self.confirmed_snapshot = None;
        self.partial_failure = false;
        self.progress_final = false;
        self.next_snapshot_generation = self.next_snapshot_generation.wrapping_add(1).max(1);
        // The snapshot waiting state and the candidate generation of the controller belong to different namespaces, preventing the reuse of highlighted items when the menu is reopened.
        let generation = self.next_snapshot_generation | (1_u64 << 63);
        let cancellation = CancellationToken::new();
        self.pending_snapshot = Some(PendingSnapshot {
            binding: binding.clone(),
            generation,
            mode,
            cancellation: cancellation.clone(),
            previous_input,
        });
        self.query_state = TerminalSuggestionQueryState::Loading;
        Some(TerminalSuggestionSnapshotJob {
            binding,
            request_generation: generation,
            cancellation,
        })
    }

    /// Only those detection results that are still present in the current pane and have not been revoked by new inputs will be accepted.
    pub fn snapshot_is_current(&self, generation: u64, binding: &UiSessionBinding) -> bool {
        self.pending_snapshot.as_ref().is_some_and(|pending| {
            pending.generation == generation
                && &pending.binding == binding
                && !pending.cancellation.is_cancelled()
        })
    }

    /// First, verify the actual read-back results. Then, disable the automatic prompts that are currently disabled, based on the text, cursor position, and prompt information.
    pub fn snapshot_received(
        &mut self,
        generation: u64,
        context: &TerminalCommandContext,
        snapshot: ShellEditingSnapshot,
    ) -> Option<TerminalSuggestionJob> {
        if !self.snapshot_is_current(generation, &snapshot.binding) {
            return None;
        }
        let mode = self.pending_snapshot.as_ref()?.mode;
        let Some((query, request_cancellation)) = self
            .controller
            .update_shell_snapshot(context, &snapshot, mode)
        else {
            self.query_state = TerminalSuggestionQueryState::Failed;
            return None;
        };
        let dismissed = mode == SuggestionQueryMode::Inline
            && match self.dismissed_suggestion.as_ref() {
                Some(DismissedSuggestion::Confirmed(previous)) => {
                    previous.binding == snapshot.binding
                        && previous.prompt_epoch == snapshot.context.prompt_epoch
                        && previous.input == snapshot.input
                        && previous.cursor == snapshot.cursor
                }
                Some(DismissedSuggestion::PendingInput(binding)) => binding == &snapshot.binding,
                None => false,
            };
        self.pending_snapshot = None;
        if dismissed {
            self.dismissed_suggestion = Some(DismissedSuggestion::Confirmed(
                DismissedSuggestionInput::from_snapshot(&snapshot),
            ));
            self.controller.cancel_query();
            self.confirmed_snapshot = None;
            self.query_state = TerminalSuggestionQueryState::Closed;
            return None;
        }
        self.dismissed_suggestion = None;
        self.confirmed_snapshot = Some(snapshot.clone());
        self.progress_final = false;
        self.partial_failure = false;
        self.query_state = TerminalSuggestionQueryState::Loading;
        Some(TerminalSuggestionJob {
            query,
            request_cancellation,
            snapshot: Some(snapshot),
        })
    }

    /// Only the interpretation capabilities of the active menu have been reduced in quality. Not
    /// receiving a response from the source does not mean that the query failed; thus, it is not
    /// possible to induce invalid retries. The connection capabilities remain unchanged; you can
    /// still request a new attempt after the process is completed. Any previous failures related to
    /// bindings cannot be overwritten by the current inputs.
    pub fn snapshot_failed(
        &mut self,
        generation: u64,
        binding: &UiSessionBinding,
        availability: Option<ShellEditingAvailability>,
    ) -> bool {
        if !self.snapshot_is_current(generation, binding) {
            return false;
        }
        if self
            .pending_snapshot
            .as_ref()
            .is_some_and(|pending| pending.mode == SuggestionQueryMode::Menu)
        {
            self.query_state = match availability {
                Some(ShellEditingAvailability::Pending) => {
                    TerminalSuggestionQueryState::Unavailable(
                        ShellEditingUnavailableReason::IntegrationNotObserved,
                    )
                }
                Some(ShellEditingAvailability::Unavailable(reason)) => {
                    TerminalSuggestionQueryState::Unavailable(reason)
                }
                _ => TerminalSuggestionQueryState::Failed,
            };
        } else {
            self.pending_snapshot = None;
            self.query_state = TerminalSuggestionQueryState::Closed;
        }
        true
    }

    /// The over-limit response has been completed, and this detection has been cleared. Connection capabilities will remain available. You can restore them by simply providing the necessary information in the active menu.
    pub fn snapshot_input_too_long(&mut self, generation: u64, binding: &UiSessionBinding) -> bool {
        if !self.snapshot_failed(generation, binding, None) {
            return false;
        }
        if self.menu_is_open() {
            self.query_state = TerminalSuggestionQueryState::InputTooLong;
        }
        true
    }

    /// Keep the interactive mode enabled for automatically refreshing menus, so that the menu doesn’t jump back to the line when further input occurs.
    pub fn active_mode(&self) -> SuggestionQueryMode {
        if self.menu_is_open() {
            SuggestionQueryMode::Menu
        } else {
            SuggestionQueryMode::Inline
        }
    }

    /// When the menu is opened, the system relies on the text and cursor positions tracked by the controller to perform queries. This prevents the Root component from having to maintain a separate copy of the input data.
    pub fn request_current(
        &mut self,
        context: &TerminalCommandContext,
        mode: SuggestionQueryMode,
    ) -> Option<TerminalSuggestionJob> {
        if self.pending_acceptance.is_some() || self.controller.is_suspended() {
            return None;
        }
        if !self.observe_context(Some(context)) {
            return None;
        }
        let (input, cursor) = self.controller.input_projection()?;
        self.request(context, input.to_owned(), cursor, mode)
    }

    /// The identification of menu shortcuts does not rely on the old input method for projecting commands; after the keys are captured, the actual shell commands are read asynchronously.
    pub fn is_menu_shortcut(&self, event: TerminalKeyEvent) -> bool {
        let Some(settings) = self.settings.as_ref() else {
            return false;
        };
        if !self.mode_enabled(SuggestionQueryMode::Menu) || event.phase != KeyPhase::Press {
            return false;
        }
        let ctrl_space = settings.menu_shortcut == TerminalCommandSuggestionMenuShortcut::CtrlSpace
            && event.key == TerminalKey::Character(' ')
            && event.modifiers.control
            && !event.modifiers.shift
            && !event.modifiers.alt
            && !event.modifiers.super_key;
        let tab = settings.tab_opens_menu
            && event.key == TerminalKey::Tab
            && event.modifiers == Default::default();
        let alt_slash = event.key == TerminalKey::Character('/')
            && event.modifiers.alt
            && !event.modifiers.control
            && !event.modifiers.shift
            && !event.modifiers.super_key;
        ctrl_space || alt_slash || tab
    }

    /// The menu is only displayed within the valid generation range. The states of Loading/Empty/Failed are indicated separately by query_state.
    pub fn menu_is_open(&self) -> bool {
        (self
            .pending_snapshot
            .as_ref()
            .is_some_and(|pending| pending.mode == SuggestionQueryMode::Menu)
            || self
                .controller
                .current_query()
                .is_some_and(|query| query.mode == SuggestionQueryMode::Menu))
            && self.query_state != TerminalSuggestionQueryState::Closed
    }

    /// It’s the only candidate for selecting the menu reader controller. Lines that are not in a “Ready” state will not be displayed, as they may have expired.
    pub fn menu_candidates(&self) -> &[CommandSuggestionCandidate] {
        if self.menu_is_open() && self.query_state == TerminalSuggestionQueryState::Ready {
            self.controller.candidates()
        } else {
            &[]
        }
    }

    /// Generate a short-term read-only snapshot for the GPUI menu; the candidate still relies on the current batch of controllers as the sole source of business information.
    pub fn menu_projection(&self) -> Option<TerminalSuggestionMenuProjection> {
        if let Some(pending) = self.pending_snapshot.as_ref()
            && pending.mode == SuggestionQueryMode::Menu
            && self.query_state != TerminalSuggestionQueryState::Closed
        {
            return Some(TerminalSuggestionMenuProjection {
                request_generation: pending.generation,
                state: self.query_state,
                partial_accept: false,
                candidates: Arc::from([]),
                selection_keys: Arc::from([]),
                partial_failure: false,
            });
        }
        let query = self.controller.current_query()?;
        if !self.menu_is_open() {
            return None;
        }

        Some(TerminalSuggestionMenuProjection {
            request_generation: query.request_generation,
            state: self.query_state,
            partial_accept: false,
            candidates: Arc::from(self.menu_candidates().to_vec()),
            partial_failure: self.partial_failure,
            selection_keys: self
                .menu_candidates()
                .iter()
                .map(|candidate| {
                    if candidate.activation == CommandSuggestionActivation::OpenSnippetPanel {
                        format!("snippet:{}", candidate.id)
                    } else {
                        format!(
                            "append:{}",
                            appendable_suffix(candidate, query).unwrap_or_default()
                        )
                    }
                })
                .collect::<Vec<_>>()
                .into(),
        })
    }

    /// When the menu is closed, the identity that was used to close the menu is retained, rather than accepting the permissions. Reopening the menu manually will still request a new Shell snapshot.
    pub fn dismiss_menu(&mut self) -> bool {
        if !self.menu_is_open() {
            return false;
        }
        self.remember_dismissed_input();
        self.cancel_pending_snapshot();
        self.controller.cancel_query();
        self.confirmed_snapshot = None;
        self.query_state = TerminalSuggestionQueryState::Closed;
        true
    }

    /// The internal prompts are only turned off when there are actually valid candidates for rendering. Normal escape sequences remain available for use by the terminal.
    pub fn dismiss_inline(&mut self) -> bool {
        if self.inline_ghost().is_none() {
            return false;
        }
        self.remember_dismissed_input();
        self.controller.cancel_query();
        self.confirmed_snapshot = None;
        self.query_state = TerminalSuggestionQueryState::Closed;
        true
    }

    /// It can be seen that the generation of menus is separated from the generation of activity providers, allowing menus that are paused or loading to still be closed.
    pub fn is_menu_projection_current(&self, request_generation: u64) -> bool {
        if !self.menu_is_open() {
            return false;
        }
        if let Some(pending) = self.pending_snapshot.as_ref()
            && pending.mode == SuggestionQueryMode::Menu
        {
            return pending.generation == request_generation;
        }
        self.controller.current_query().is_some_and(|query| {
            query.mode == SuggestionQueryMode::Menu
                && query.request_generation == request_generation
        })
    }

    /// Only the failed requests are marked as “Failed”. Old requests that were submitted too late cannot overwrite the new menu entries or updated states.
    pub fn fail_request(&mut self, request_generation: u64) -> bool {
        if !self.is_request_current(request_generation) || self.progress_final {
            return false;
        }
        self.progress_final = true;
        if self.controller.candidates().is_empty() {
            self.query_state = TerminalSuggestionQueryState::Failed;
        } else {
            self.partial_failure = true;
            self.query_state = TerminalSuggestionQueryState::Ready;
        }
        true
    }

    /// Queries are only performed within the shared executor; the Shell snapshot also fixes the directory, Shell identity, and incremental result generation.
    pub async fn run(
        job: TerminalSuggestionJob,
        executor: ApplicationTaskExecutor,
        commands: Arc<CommandsService>,
        updates: Option<kerminal_application::commands::TerminalSuggestionProgressPublisher>,
    ) -> AppResult<TerminalSuggestionProgress> {
        executor
            .run(move |task_cancellation| async move {
                match job.snapshot {
                    Some(snapshot) => {
                        commands
                            .terminal_suggestions_from_snapshot(
                                snapshot,
                                job.query.request_generation,
                                job.query.mode,
                                job.request_cancellation,
                                task_cancellation,
                                updates,
                            )
                            .await
                    }
                    None => commands
                        .terminal_suggestions(
                            job.query,
                            job.request_cancellation,
                            task_cancellation,
                        )
                        .await
                        .map(|batch| TerminalSuggestionProgress {
                            batch,
                            snapshot_revision: 0,
                            sources: Vec::new(),
                        }),
                }
            })
            .await
    }

    /// Incremental results can only be updated for the same real snapshot. After the final results are submitted, any old incremental results queued cannot be reversed.
    pub fn apply_progress(&mut self, progress: TerminalSuggestionProgress, is_final: bool) -> bool {
        if self.progress_final
            || self.confirmed_snapshot.as_ref().is_none_or(|snapshot| {
                snapshot.revision != progress.snapshot_revision
                    || snapshot.binding != progress.batch.binding
                    || snapshot.context != progress.batch.expected_context
            })
            || !self.controller.apply_batch(progress.batch)
        {
            return false;
        }
        let failed = progress
            .sources
            .iter()
            .any(|source| source.state == SuggestionSourceState::Failed);
        let pending = progress
            .sources
            .iter()
            .any(|source| source.state == SuggestionSourceState::Pending);
        self.partial_failure = failed;
        self.query_state = if !self.controller.candidates().is_empty() {
            TerminalSuggestionQueryState::Ready
        } else if pending && !is_final {
            TerminalSuggestionQueryState::Loading
        } else if failed {
            TerminalSuggestionQueryState::Failed
        } else {
            TerminalSuggestionQueryState::Empty
        };
        self.progress_final = is_final;
        true
    }

    /// Only the requests that have not been canceled are considered active generations. The menu that has been paused can be closed, but it cannot trigger acceptance or retrying.
    pub fn is_request_current(&self, request_generation: u64) -> bool {
        self.pending_snapshot.as_ref().is_some_and(|pending| {
            pending.generation == request_generation && !pending.cancellation.is_cancelled()
        }) || self.controller.is_request_active()
            && self
                .controller
                .current_query()
                .is_some_and(|query| query.request_generation == request_generation)
    }

    /// The old candidate will be revoked immediately after being entered into the queue. The
    /// closing boundary is unknown, and it is based on the snapshot after the first emptying. The
    /// old ACK cannot be revoked. It cannot be proven that the state remains closed during changes;
    /// only new snapshots or explicit menus can restore the candidate status.
    pub fn suspend_for_pending_input(&mut self) {
        let menu_open = self.menu_is_open();
        if let Some(pending) = self.pending_snapshot.as_ref() {
            pending.cancellation.cancel();
        }
        if !menu_open {
            self.pending_snapshot = None;
        }
        self.confirmed_snapshot = None;
        self.controller.suspend_query();
        self.query_state = if menu_open {
            TerminalSuggestionQueryState::Loading
        } else {
            TerminalSuggestionQueryState::Closed
        };
    }

    /// The unknown native predictions are determined by the render grid gate. Shell explicitly reports that it always gives way when rendering is completed.
    pub fn inline_ghost(&self) -> Option<InlineSuggestionGhost> {
        if !self.mode_enabled(SuggestionQueryMode::Inline) {
            return None;
        }
        if self
            .confirmed_snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.shell_prediction_visible == Some(true))
        {
            return None;
        }
        let query = self.controller.current_query()?;
        if query.mode != SuggestionQueryMode::Inline {
            return None;
        }
        let (candidate, suffix) = self.controller.candidates().iter().find_map(|candidate| {
            appendable_suffix(candidate, query).map(|suffix| (candidate, suffix))
        })?;
        Some(InlineSuggestionGhost {
            binding: query.binding.clone(),
            expected_context: query.expected_context,
            request_generation: query.request_generation,
            candidate_id: candidate.id.clone(),
            text: suffix.to_owned(),
        })
    }

    /// When the right arrow key is used to accept the command completely, it will explicitly enable the functionality. In this case, Alt+right arrow key combination will be used for further processing. Other keys will continue to be handled by the Shell.
    pub fn accept_on_key(
        &mut self,
        event: TerminalKeyEvent,
        context: &TerminalCommandContext,
    ) -> Option<TerminalSuggestionAcceptance> {
        let settings = self.settings.as_ref()?;
        let accept_key = settings.accept_key;
        let partial_accept = settings.partial_accept
            && event.modifiers.alt
            && !event.modifiers.control
            && !event.modifiers.shift
            && !event.modifiers.super_key;
        if !self.mode_enabled(SuggestionQueryMode::Inline)
            || accept_key != TerminalInlineSuggestionAcceptKey::RightArrow
            || event.key != TerminalKey::Right
            || event.phase != KeyPhase::Press
            || (event.modifiers != Default::default() && !partial_accept)
        {
            return None;
        }
        if !self.observe_context(Some(context)) {
            return None;
        }
        let ghost = self.inline_ghost()?;
        let mut acceptance = self
            .controller
            .accept(&ghost.candidate_id, partial_accept)?;
        acceptance.shell_snapshot = self.confirmed_snapshot.take();
        self.begin_acceptance(acceptance.clone());
        Some(acceptance)
    }

    /// Menu items are still validated using the same controller. The caller should not use the candidate IDs to re-check or reroute the session.
    pub fn accept_candidate(
        &mut self,
        candidate_id: &str,
        partial_accept: bool,
        context: &TerminalCommandContext,
    ) -> Option<TerminalSuggestionAcceptance> {
        if !self.observe_context(Some(context)) {
            return None;
        }
        let mode = self.controller.current_query()?.mode;
        if !self.mode_enabled(mode) {
            self.clear();
            return None;
        }
        let mut acceptance = self.controller.accept(candidate_id, partial_accept)?;
        acceptance.shell_snapshot = self.confirmed_snapshot.take();
        self.begin_acceptance(acceptance.clone());
        Some(acceptance)
    }

    /// Click on the menu to bind and query the generation. Reject any attempts to close, reopen, or switch between candidate events that are delayed after input.
    pub fn accept_candidate_for_generation(
        &mut self,
        request_generation: u64,
        candidate_id: &str,
        partial_accept: bool,
        context: &TerminalCommandContext,
    ) -> Option<TerminalSuggestionAcceptance> {
        if !self.menu_is_open() || !self.is_request_current(request_generation) {
            return None;
        }
        self.accept_candidate(candidate_id, partial_accept, context)
    }

    /// Generate the next CAS write based on the current context, the received generation, and the event sequence number. Reject cross-pane operations or disordered replay.
    pub fn acceptance_input_request(
        &mut self,
        acceptance: &TerminalSuggestionAcceptance,
        event_index: usize,
        context: &TerminalCommandContext,
    ) -> Option<UiTerminalInputRequest> {
        let pending = self.pending_acceptance.as_ref()?;
        if pending.acceptance.request_generation != acceptance.request_generation
            || pending.acceptance.binding != acceptance.binding
            || pending.next_event_index != event_index
            || pending.input_in_flight
            || pending.expected_context != context.version()
            || binding_for_context(context) != acceptance.binding
            || !self
                .controller
                .projection_matches(&acceptance.binding, context.version())
            || (acceptance.shell_snapshot.is_none()
                && context.availability
                    != kerminal_application::sessions::TerminalCommandAvailability::Available)
            || context.alternate_screen
            || !context.prompt_ready
        {
            return None;
        }
        let event = pending.acceptance.events.get(event_index)?.clone();
        self.pending_acceptance.as_mut()?.input_in_flight = true;
        Some(UiTerminalInputRequest {
            binding: acceptance.binding.clone(),
            expected_context: Some(context.version()),
            projection: UiInputProjection::Tracked,
            event,
        })
    }

    /// The serial number is only incremented when an exact new version of the previous event in the acceptance process is generated. Any remaining writes will be cleared in case of failure. Subsequent queries can be processed as needed.
    pub fn acceptance_input_written(
        &mut self,
        acceptance: &TerminalSuggestionAcceptance,
        event_index: usize,
        context: &TerminalCommandContext,
        mode: SuggestionQueryMode,
    ) -> AcceptanceInputProgress {
        let valid_progress = self.pending_acceptance.as_ref().is_some_and(|pending| {
            let previous = pending.expected_context;
            pending.acceptance.request_generation == acceptance.request_generation
                && pending.acceptance.binding == acceptance.binding
                && pending.next_event_index == event_index
                && pending.input_in_flight
                && binding_for_context(context) == acceptance.binding
                && context.session_generation == previous.session_generation
                && context.prompt_epoch == previous.prompt_epoch
                && previous.input_generation.checked_add(1) == Some(context.input_generation)
                && context.availability
                    == kerminal_application::sessions::TerminalCommandAvailability::Available
                && context.prompt_ready
                && !context.alternate_screen
        });
        if !valid_progress || !self.mode_enabled(mode) {
            self.clear();
            return AcceptanceInputProgress::Invalidated;
        }
        let Some(event) = self
            .pending_acceptance
            .as_ref()
            .and_then(|pending| pending.acceptance.events.get(event_index))
            .cloned()
        else {
            self.clear();
            return AcceptanceInputProgress::Invalidated;
        };
        if self
            .controller
            .apply_tracked_input(context, &event, mode)
            .is_none()
        {
            self.clear();
            return AcceptanceInputProgress::Invalidated;
        }
        // The acceptance action involves multiple editing events. The intermediate state does not trigger any provider queries, thereby avoiding the need to initiate remote probes for each step of the process.
        self.controller.cancel_query();
        let Some(pending) = self.pending_acceptance.as_mut() else {
            self.clear();
            return AcceptanceInputProgress::Invalidated;
        };
        pending.expected_context = context.version();
        pending.next_event_index += 1;
        pending.input_in_flight = false;
        if pending.next_event_index < pending.acceptance.events.len() {
            return AcceptanceInputProgress::Next {
                event_index: pending.next_event_index,
            };
        }
        self.pending_acceptance = None;
        AcceptanceInputProgress::Complete {
            follow_up: self.request_current(context, mode).map(Box::new),
        }
    }

    /// If the queue rejection occurs, or the service fails to process the request, all incoming requests will be discarded to prevent the occurrence of unexpected results.
    pub fn acceptance_input_failed(
        &mut self,
        acceptance: &TerminalSuggestionAcceptance,
        event_index: usize,
    ) {
        let matches_pending = self.pending_acceptance.as_ref().is_some_and(|pending| {
            pending.acceptance.request_generation == acceptance.request_generation
                && pending.next_event_index == event_index
                && pending.input_in_flight
        });
        if matches_pending {
            self.clear();
        }
    }

    /// Explicitly clears any temporary entries and candidates. Whether the context can be restored later depends on the combined decisions made by the running state and the controller’s projections.
    ///
    /// @author kongweiguang
    pub fn clear(&mut self) {
        self.cancel_pending_snapshot();
        self.controller.clear();
        self.pending_acceptance = None;
        self.confirmed_snapshot = None;
        self.dismissed_suggestion = None;
        self.progress_final = false;
        self.partial_failure = false;
        self.query_state = TerminalSuggestionQueryState::Closed;
    }

    /// Accepting only when the service’s read-back matches the expected text, prompts, and any revised changes; any uncertain results will be stopped.
    pub fn confirm_shell_acceptance(
        &mut self,
        acceptance: &TerminalSuggestionAcceptance,
        result: &ShellEditingSnapshot,
        context: &TerminalCommandContext,
    ) -> bool {
        let Some(before) = acceptance.shell_snapshot.as_ref() else {
            return false;
        };
        let valid = self.pending_acceptance.as_ref().is_some_and(|pending| {
            pending.input_in_flight
                && pending.acceptance.request_generation == acceptance.request_generation
                && pending.acceptance.binding == acceptance.binding
                && before.binding == result.binding
                && result.binding == binding_for_context(context)
                && result.context == context.version()
                && result.context.session_generation == before.context.session_generation
                && result.context.prompt_epoch == before.context.prompt_epoch
                && before.context.input_generation.checked_add(1)
                    == Some(result.context.input_generation)
                && result.revision > before.revision
                && result.input == acceptance.input_after
                && result.cursor == acceptance.cursor_after
                && result.cursor_at_end()
                && context.prompt_ready
                && !context.alternate_screen
        });
        self.pending_acceptance = None;
        self.controller.clear();
        self.confirmed_snapshot = None;
        self.query_state = TerminalSuggestionQueryState::Closed;
        valid
    }

    /// The cancel detection only triggers for collaborative cancellations. The underlying tasks still need to be completed manually, and the Shell resources must be released accordingly.
    fn cancel_pending_snapshot(&mut self) {
        if let Some(pending) = self.pending_snapshot.take() {
            pending.cancellation.cancel();
        }
    }

    /// When there is no reliable text available, it simply waits for the first readback from the input that has already been processed. It never attempts to use old projections as the current shell state.
    fn remember_dismissed_input(&mut self) {
        let binding = self
            .pending_snapshot
            .as_ref()
            .map(|pending| pending.binding.clone())
            .or_else(|| {
                self.controller
                    .current_query()
                    .map(|query| query.binding.clone())
            });
        let dismissed = binding.and_then(|binding| {
            if self.controller.is_suspended() {
                return Some(DismissedSuggestion::PendingInput(binding));
            }
            self.confirmed_snapshot
                .as_ref()
                .filter(|snapshot| snapshot.binding == binding)
                .map(DismissedSuggestionInput::from_snapshot)
                .or_else(|| {
                    self.pending_snapshot
                        .as_ref()
                        .and_then(|pending| pending.previous_input.clone())
                })
                .map(DismissedSuggestion::Confirmed)
        });
        self.dismissed_suggestion = dismissed;
    }

    /// The controller receives results once, regardless of whether there are any input events occurring. Actions that involve no input (such as opening the clip panel) do not require any additional write operations from the terminal.
    fn begin_acceptance(&mut self, acceptance: TerminalSuggestionAcceptance) {
        self.query_state = TerminalSuggestionQueryState::Closed;
        self.pending_acceptance = (!acceptance.events.is_empty()).then_some(PendingAcceptance {
            expected_context: acceptance.expected_context,
            next_event_index: 0,
            input_in_flight: false,
            acceptance,
        });
    }

    /// Determine whether the current settings allow for the use of inline menus, or whether users can manually open menus directly.
    fn mode_enabled(&self, mode: SuggestionQueryMode) -> bool {
        let Some(settings) = self.settings.as_ref() else {
            return false;
        };
        if !settings.enabled {
            return false;
        }
        matches!(
            (settings.presentation, mode),
            (
                TerminalCommandSuggestionPresentation::Inline
                    | TerminalCommandSuggestionPresentation::InlineAndMenu,
                SuggestionQueryMode::Inline
            ) | (
                TerminalCommandSuggestionPresentation::InlineAndMenu,
                SuggestionQueryMode::Menu
            )
        )
    }

    /// It is necessary to distinguish between settings that have not been loaded yet, and those that have already been enabled. This helps prevent background tasks from being executed when certain settings are not yet available.
    fn is_enabled(&self) -> bool {
        self.settings.as_ref().is_some_and(|settings| {
            settings.enabled && settings.presentation != TerminalCommandSuggestionPresentation::Off
        })
    }
}

impl Drop for TerminalCommandSuggestionBridge {
    /// When Root exits, any ongoing recommended queries in the executor will be canceled to avoid leaving any provider requests unresolved.
    fn drop(&mut self) {
        self.clear();
    }
}

/// Copy the trusted running identity at the Root boundary, to avoid relying on private projections implemented through the commands feature.
fn binding_for_context(context: &TerminalCommandContext) -> UiSessionBinding {
    UiSessionBinding {
        session_id: context.session_id.clone(),
        owner: context.owner.clone(),
        session_generation: context.session_generation,
    }
}

impl TerminalSuggestionJob {
    /// Return the number of monotonous requests for this job. For asynchronous errors, return to Root and use it to filter out expired statuses.
    pub const fn request_generation(&self) -> u64 {
        self.query.request_generation
    }
}

/// Only based on confirmed original snapshots and fixed target construction feedback; sensitive content is still filtered by the application.
pub(super) fn accepted_feedback_request(
    acceptance: &TerminalSuggestionAcceptance,
    target: &SessionTarget,
) -> Option<CommandSuggestionFeedbackRequest> {
    let snapshot = acceptance.shell_snapshot.as_ref()?;
    let SessionOwner::Ui { pane_id, .. } = &acceptance.binding.owner else {
        return None;
    };
    if snapshot.binding != acceptance.binding
        || snapshot.context != acceptance.expected_context
        || snapshot.input != acceptance.input_before
        || !snapshot.cursor_at_end()
        || acceptance.activation != CommandSuggestionActivation::Insert
        || acceptance
            .input_after
            .strip_prefix(&snapshot.input)
            .is_none_or(str::is_empty)
    {
        return None;
    }
    let (target, remote_host_id) = match target {
        SessionTarget::Local(_) => (CommandHistoryTarget::Local, None),
        SessionTarget::Ssh(target) => (
            CommandHistoryTarget::Ssh,
            Some(target.host_id.as_str().to_owned()),
        ),
        SessionTarget::Telnet(_) | SessionTarget::Serial(_) | SessionTarget::Container(_) => {
            return None;
        }
    };
    let shell = match snapshot.shell {
        ShellEditingShell::Bash => "bash",
        ShellEditingShell::Zsh => "zsh",
        ShellEditingShell::Fish => "fish",
        ShellEditingShell::PowerShell => "powershell",
    };
    Some(CommandSuggestionFeedbackRequest {
        action: CommandSuggestionFeedbackAction::Accepted,
        provider: acceptance.provider,
        replacement_text: acceptance.replacement_text.clone(),
        input: snapshot.input.clone(),
        target,
        source_id: acceptance.source_id.clone(),
        session_id: Some(acceptance.binding.session_id.as_str().to_owned()),
        pane_id: Some(pane_id.as_str().to_owned()),
        profile_id: None,
        remote_host_id,
        cwd: snapshot.cwd.clone(),
        shell: Some(shell.to_owned()),
    })
}

#[cfg(test)]
#[path = "../../tests/unit/root_command_suggestions.rs"]
mod tests;
