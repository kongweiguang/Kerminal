//! Coordination of GPUI status and use cases in the command history, segments, workflows, and suggestions panels.
//!
//! @author kongweiguang

use std::{collections::HashSet, fmt, sync::Arc};

use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, SharedString, Subscription,
    Window,
    component::{
        input::{InputEvent, InputState, TextareaState},
        select::{SelectEvent, SelectState},
    },
};
use kerminal_application::{
    AppError, ApplicationTaskExecutor,
    commands::{
        BroadcastExecutionResult, BroadcastSessionBinding, CommandExecutionReceipt,
        CommandsService, SnippetCatalogCursor, SnippetCatalogSection, SnippetExecutionService,
        SnippetTransferFileService, VersionedCommandDefinition, WorkflowExecution,
        WorkflowExecutionControl, WorkflowExecutionRequest, WorkflowProgressEvent,
        WorkflowProgressPublisher, WorkflowRunProgress, WorkflowStepExecution,
    },
    configuration_directory::ConfigurationDirectoryService,
    preferences::{ConfigurationValidationService, ThemeMode},
    sessions::{CommandBlockId, UiSessionBinding},
};
use kerminal_domain::{
    commands::{
        BroadcastAnalysis, BroadcastTarget, CommandHistoryEntry, CommandHistoryTarget,
        CommandSuggestionCandidate, CommandSuggestionRequest, CommandWorkflow, CommandWorkflowStep,
        SnippetCatalogItem, SnippetCatalogOrigin, SnippetContextBinding, SnippetContextBindingKind,
        SnippetDefaultAction, SnippetDefinition, SnippetPreferenceKey, SnippetRisk, SnippetScope,
        SnippetVariable, SnippetVariableKind, SnippetVariableRenderStrategy,
        SuggestionProviderKind, SuggestionQueryMode, WorkflowListRequest, WorkflowRun,
        WorkflowRunState, WorkflowStepState,
    },
    identity::{PaneId, SessionId},
    sessions::{SessionInfo, SessionOwner, SessionTarget},
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroize;

pub mod inline_suggestions;

#[path = "commands/configuration_watch.rs"]
mod configuration_watch;
#[path = "commands/history_query.rs"]
mod history_query;
#[path = "commands/logs.rs"]
mod logs;
#[path = "commands/render.rs"]
mod render;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../../tests/acceptance/features/commands/right_rail_acceptance.rs"]
mod right_rail_acceptance;
#[path = "commands/send_state.rs"]
mod send_state;
#[path = "commands/snippet_browser.rs"]
mod snippet_browser;
#[path = "commands/snippet_fill.rs"]
mod snippet_fill;
#[path = "commands/snippet_transfer_ui.rs"]
mod snippet_transfer_ui;
#[path = "commands/ui_helpers.rs"]
mod ui_helpers;
#[path = "commands/workflow_editor.rs"]
mod workflow_editor;

use crate::primitives::AsyncSlot;
use send_state::{SendOperationKind, SendOperationState, SendOperationToken};
use ui_helpers::LabeledOption;

/// Monotonous and non-zero generation gate; used to uniformly advance versions for requests without cancel tokens, such as editor switching/workflow generations.
///
/// @author kongweiguang
pub(super) fn next_generation(generation: &mut u64) -> u64 {
    *generation = generation.wrapping_add(1).max(1);
    *generation
}

#[cfg(feature = "right-rail-acceptance")]
pub use logs::right_rail_acceptance::{
    RightRailAcceptanceLogsEntry, RightRailAcceptanceLogsSnapshot,
};
pub(crate) use logs::{
    LogsPanelTab, LogsRecordingEvent, LogsTerminalFillCompleted,
    format_byte_size as format_byte_size_label,
};
pub use logs::{LogsTarget, LogsView};

/// The panel switches content based on business tasks. The switch only changes the view, without terminating the shared terminal session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandsSection {
    History,
    Snippets,
    Workflows,
}

/// When the workflow command acknowledgment is unknown, it is necessary to retain the original running identity for verification. Manual confirmation only cancels the newly activated gate control, without modifying the results.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct WorkflowUnknownReview {
    pub(super) run_id: String,
    pub(super) target: String,
    pub(super) step_title: String,
    acknowledged: bool,
}

impl WorkflowUnknownReview {
    /// No new round of operations can be initiated until the results are verified. After confirmation, the summary remains intact to prevent any possibility of mistaking “Unknown” results as successful or as evidence being deleted.
    ///
    /// @author kongweiguang
    pub(super) fn blocks_new_run(&self) -> bool {
        !self.acknowledged
    }

    /// The gate is only lifted after the user confirms that the original terminal has been checked. It does not determine whether the operation was successful or failed.
    ///
    /// @author kongweiguang
    fn acknowledge(&mut self) -> bool {
        if self.acknowledged {
            return false;
        }
        self.acknowledged = true;
        true
    }
}

/// The fragment variables only keep the draft version of the current panel. Sensitive inputs are processed using the GPUI Kit’s password-based encryption method.
pub(super) struct SnippetVariableInput {
    pub id: u64,
    pub variable: SnippetVariable,
    pub name: Entity<InputState>,
    pub label: Entity<InputState>,
    pub description: Entity<InputState>,
    pub default_value: Entity<InputState>,
    pub suggestions: Entity<InputState>,
    pub validation: Entity<InputState>,
    pub input: Entity<InputState>,
    pub kind_select: Entity<SelectState<Vec<SnippetVariableKindOption>>>,
    pub render_strategy_select: Entity<SelectState<Vec<SnippetVariableRenderStrategyOption>>>,
    _kind_subscription: Subscription,
    _render_strategy_subscription: Subscription,
    _input_subscription: Subscription,
}

/// The dropdown menu for variable types lists enumerations of stable domains. The displayed text is used solely for localized searching and selection purposes.
///
/// The dropdown options are uniformly denoted as `ui_helpers::LabeledOption`. This avoids the need to implement `SearchableListItem` for each enumeration item.
///
/// @author kongweiguang
pub(super) type SnippetVariableKindOption = LabeledOption<SnippetVariableKind>;

/// The render strategy menu only includes options that are safe to use for the current type.
///
/// @author kongweiguang
pub(super) type SnippetVariableRenderStrategyOption = LabeledOption<SnippetVariableRenderStrategy>;

/// The list of values for each dropdown option in the Fragment Editor specifies the applicable scenarios, thereby preventing any reverse parsing from the text displayed in the current language.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SnippetEditorSelection {
    Scope(SnippetScope),
    Risk(SnippetRisk),
    DefaultAction(SnippetDefaultAction),
    ContextBinding(SnippetContextBindingKind),
}

/// The “Select” option displays a localized title, but the entered value is actually a stable field value that can be shared between the form processing logic and other necessary functions.
///
/// @author kongweiguang
pub(super) type SnippetEditorSelectionOption = LabeledOption<SnippetEditorSelection>;

/// The localized drop-down options should be arranged in a fixed order. The symbol `LabeledOption` can be reused throughout to avoid duplicate mapping templates.
///
/// @author kongweiguang
fn selection_options<T: Copy + 'static>(
    items: impl IntoIterator<Item = (T, &'static str, &'static str)>,
    wrap: impl Fn(T) -> SnippetEditorSelection,
) -> Vec<SnippetEditorSelectionOption> {
    items
        .into_iter()
        .map(|(value, zh_cn, en_us)| {
            LabeledOption::new(wrap(value), crate::locale::text(zh_cn, en_us))
        })
        .collect()
}

/// The order of domain candidates is the same as that of the main V2 version. Domain enumerations are used as stable submission values.
///
/// @author kongweiguang
fn snippet_scope_options() -> Vec<SnippetEditorSelectionOption> {
    selection_options(
        [
            (SnippetScope::Any, "通用", "Any"),
            (SnippetScope::Local, "本地", "Local"),
            (SnippetScope::Ssh, "SSH", "SSH"),
        ],
        SnippetEditorSelection::Scope,
    )
}

/// The risk-candidate name is the same as the main V2 name. Unknown states can still be explicitly selected and saved.
///
/// @author kongweiguang
fn snippet_risk_options() -> Vec<SnippetEditorSelectionOption> {
    selection_options(
        [
            (SnippetRisk::Inspect, "只读检查", "Read-only inspection"),
            (SnippetRisk::Change, "可能变更", "May change state"),
            (SnippetRisk::Destructive, "破坏性", "Destructive"),
            (SnippetRisk::Unknown, "未知", "Unknown"),
        ],
        SnippetEditorSelection::Risk,
    )
}

/// By default, only explicit options are saved as actions. Selecting “Confirm before execution” will not trigger the action directly.
///
/// @author kongweiguang
fn snippet_default_action_options() -> Vec<SnippetEditorSelectionOption> {
    selection_options(
        [
            (
                SnippetDefaultAction::Insert,
                "填入终端",
                "Insert into terminal",
            ),
            (
                SnippetDefaultAction::Run,
                "运行前确认",
                "Confirm before running",
            ),
        ],
        SnippetEditorSelection::DefaultAction,
    )
}

/// The context options directly map to the single-choice values of the main V2 configuration. Any displayed text will not be taken into consideration when determining the target identity.
///
/// @author kongweiguang
fn snippet_context_binding_options() -> Vec<SnippetEditorSelectionOption> {
    selection_options(
        [
            (SnippetContextBindingKind::Global, "全局", "Global"),
            (SnippetContextBindingKind::Workspace, "工作区", "Workspace"),
            (SnippetContextBindingKind::Host, "主机", "Host"),
            (SnippetContextBindingKind::HostGroup, "主机组", "Host group"),
        ],
        SnippetEditorSelection::ContextBinding,
    )
}

/// The bound items are saved separately as target inputs. When editing types, all other bindings and unknown metadata will be retained.
pub(super) struct SnippetContextBindingInput {
    pub binding: SnippetContextBinding,
    pub target_id: Entity<InputState>,
}

/// All known segment fields are collected together, and they follow the same standardization rules as those used for dirty detection.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct SnippetDraftValues {
    pub title: String,
    pub command: String,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub sort_order: i64,
    pub scope: SnippetScope,
    pub category: Option<String>,
    pub risk: SnippetRisk,
    pub default_action: SnippetDefaultAction,
    pub variables: Vec<SnippetVariable>,
    pub context_bindings: Vec<SnippetContextBinding>,
}

/// The editor switching request is temporarily saved as a “typed intent”. The selected definitions will not be changed until the save/ discard confirmation process is completed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum EditorTransition {
    New,
    NewFromCommand(String),
    Open(String),
    OpenKey(SnippetPreferenceKey),
    PreviewKey(SnippetPreferenceKey),
    Delete,
}

/// The root-level popover only reflects visibility and the focus intention after filling; drafts and revisions are still exclusively held by the CommandsView.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SnippetEditorVisibilityChanged {
    pub open: bool,
    /// After the popover is successfully closed, Root should focus on the historical command draft instead of returning to the hidden variable input box.
    pub focus_command_draft: bool,
}

/// The title bar only indicates the expected host. The actual movement is still verified by Root, based on the activity tags and current mount status.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SnippetHostMoveRequested {
    Center,
    ToolRail,
}

/// When creating a new segment, the identity of the command blocks in the current pane is frozen. The Root component will only read the transcript based on this identity.
///
/// @author kongweiguang
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct SnippetCommandBlockSource {
    pub(crate) binding: UiSessionBinding,
    pub(crate) block_id: CommandBlockId,
    pub(crate) session_generation: u64,
    pub(crate) capture_revision: Option<u64>,
    pub(crate) command: String,
}

impl fmt::Debug for SnippetCommandBlockSource {
    /// The command text does not appear in the event diagnostics. The terminal text remains within the same masking boundaries as other command blocks.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SnippetCommandBlockSource")
            .field("binding", &self.binding)
            .field("block_id", &self.block_id)
            .field("session_generation", &self.session_generation)
            .field("capture_revision", &self.capture_revision)
            .field("command", &"<redacted>")
            .finish()
    }
}

/// The current command block automatically fills in the request parameters, which are verified by Root before asynchronous processing begins.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SnippetCurrentCommandRequested {
    pub(crate) request_id: u64,
    pub(crate) source: SnippetCommandBlockSource,
}

/// The focus intention ticket has been successfully written to the segment. The Root still needs to verify the target of the action and the focus at the time of clicking.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub(crate) struct SnippetTerminalFillCompleted {
    pub(crate) binding: UiSessionBinding,
    pub(crate) snippet_fill_generation: u64,
    pub(crate) session_view_generation: u64,
    pub(crate) expected_focus: Option<FocusHandle>,
    pub(crate) snippet_editor_generation: Option<u64>,
}

/// The name of the activity UI pane is only used for display purposes and becomes invalid along with the immutable binding.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CommandsTargetPresentation {
    pub binding: UiSessionBinding,
    pub label: String,
}

/// Copies the values managed by the configuration of the combined root projections. Commands do not attempt to guess the directory or validate command settings.
///
/// @author kongweiguang
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct CommandsConfigurationActions {
    directory: Option<String>,
    validator_command: Option<String>,
}

impl CommandsConfigurationActions {
    /// Only the displayed content and copied text that have been parsed by the shared services are carried along. No additional configuration rules are created within the UI.
    ///
    /// @author kongweiguang
    pub(crate) fn new(directory: Option<String>, validator_command: Option<String>) -> Self {
        Self {
            directory,
            validator_command,
        }
    }
}

impl CommandsTargetPresentation {
    /// When the target generation changes, the old name is hidden to prevent accidentally assigning the display identity of the already reconnected pane to the new session.
    ///
    /// @author kongweiguang
    pub(super) fn label_for_binding<'a>(
        &'a self,
        binding: Option<&UiSessionBinding>,
    ) -> Option<&'a str> {
        (binding == Some(&self.binding)).then_some(self.label.as_str())
    }
}

/// The immutable UI ownership for each command submission; late receipts must be verified simultaneously for the target, generation, and operation tokens.
struct CommandSubmissionSnapshot {
    session_id: SessionId,
    binding: UiSessionBinding,
    session_generation: u64,
    operation_token: SendOperationToken,
    command: String,
}

/// Each step of the workflow retains independent input entities, preventing the need to encode multiple lines of shell code into the UI interface.
pub(super) struct WorkflowStepEditor {
    pub definition: CommandWorkflowStep,
    pub title: Entity<InputState>,
    pub command: Entity<TextareaState>,
}

/// An independent command workspace panel, maintained by RootView and updated whenever the active session changes.
pub struct CommandsView {
    pub(super) commands: Arc<CommandsService>,
    pub(super) executor: ApplicationTaskExecutor,
    /// The file directories/validator/import files are all assembled from the composition root. The UI does not have direct access to these paths or disks.
    pub(super) configuration_validation: Option<ConfigurationValidationService>,
    pub(super) configuration_directory: Option<ConfigurationDirectoryService>,
    pub(super) configuration_actions: CommandsConfigurationActions,
    pub(super) snippet_transfer_files: Option<SnippetTransferFileService>,
    /// Shell execution is completed within the application use case, and the panel does not directly orchestrate SessionService.
    pub(super) snippet_execution: Option<Arc<SnippetExecutionService>>,
    pub(super) session_id: Option<SessionId>,
    pub(super) session_info: Option<SessionInfo>,
    pub(super) theme_mode: ThemeMode,
    /// The host configuration determines whether the editor will be changed to a two-level navigation with a list and details section.
    pub(super) compact_layout: bool,
    /// Is the compact panel currently displayed on the segment or workflow details page? The draft definition remains fixed within its original entity.
    pub(super) compact_detail: Option<CommandsSection>,
    pub(super) section: CommandsSection,
    pub(super) history_query: Entity<InputState>,
    pub(super) command_input: Entity<InputState>,
    pub(super) snippet_title: Entity<InputState>,
    pub(super) snippet_query: Entity<InputState>,
    /// The TabList can independently handle keyboard focus, preventing conflicts between search input and list navigation using arrow keys.
    pub(super) snippet_catalog_focus: FocusHandle,
    /// The manager covers the focus of the layer below it, without borrowing the editor input that might be hidden beneath it.
    pub(super) snippet_manager_focus: FocusHandle,
    pub(super) snippet_query_subscription: Option<Subscription>,
    /// The parameter names in the compact editor are derived only from the template placeholders. The wide workspace retains manual maintenance of the entry points.
    pub(super) snippet_command_subscription: Option<Subscription>,
    pub(super) snippet_command: Entity<TextareaState>,
    pub(super) workflow_title: Entity<InputState>,
    pub(super) snippet_description: Entity<InputState>,
    pub(super) snippet_tags: Entity<InputState>,
    pub(super) snippet_category: Entity<InputState>,
    pub(super) snippet_sort_order: Entity<InputState>,
    pub(super) snippet_scope: SnippetScope,
    pub(super) snippet_scope_select: Entity<SelectState<Vec<SnippetEditorSelectionOption>>>,
    pub(super) snippet_risk: SnippetRisk,
    pub(super) snippet_risk_select: Entity<SelectState<Vec<SnippetEditorSelectionOption>>>,
    pub(super) snippet_default_action: SnippetDefaultAction,
    pub(super) snippet_default_action_select:
        Entity<SelectState<Vec<SnippetEditorSelectionOption>>>,
    pub(super) snippet_context_select: Entity<SelectState<Vec<SnippetEditorSelectionOption>>>,
    snippet_editor_select_subscriptions: Vec<Subscription>,
    pub(super) snippet_context_bindings: Vec<SnippetContextBindingInput>,
    pub(super) workflow_steps: Vec<WorkflowStepEditor>,
    pub(super) history: Vec<CommandHistoryEntry>,
    pub(super) snippet_catalog_section: SnippetCatalogSection,
    pub(super) snippet_page_items: Vec<SnippetCatalogItem>,
    pub(super) snippet_total_count: usize,
    pub(super) snippet_next_cursor: Option<SnippetCatalogCursor>,
    /// The filtering conditions applicable to the last successfully processed pages. Old rows are identified as expired projections due to these conditions.
    pub(super) snippet_page_loaded_section: Option<SnippetCatalogSection>,
    pub(super) snippet_page_loaded_query: Option<String>,
    /// If the reading of the current directory fails, it will be displayed separately to avoid misidentifying temporarily unavailable directories as truly empty ones.
    pub(super) snippet_page_error: Option<String>,
    /// If the continuation fails, the exact cursor will be retained. Retries will only query that page, without modifying any data from the successfully processed pages.
    pub(super) snippet_page_retry_cursor: Option<SnippetCatalogCursor>,
    pub(super) snippet_page_loading: bool,
    pub(super) snippet_page_generation: u64,
    pub(super) snippet_query_generation: u64,
    pub(super) snippet_page_cancellation: Option<CancellationToken>,
    /// The storage of generations is independent of directory queries; the same source and ID can only be written to once.
    pub(super) snippet_favorite_pending: HashSet<SnippetPreferenceKey>,
    /// Multiple save attempts may fail simultaneously. Please keep track of each attempt’s results. If one attempt is retried, the errors from previous attempts will not be overwritten.
    snippet_favorite_errors: Vec<(SnippetPreferenceKey, String)>,
    /// The list preview only saves the exact directory keys and loading feedback. The segment definitions are still uniquely stored in `selected_snippet`.
    snippet_inline_preview: snippet_browser::SnippetInlinePreview,
    /// The index of the currently focused line when the keyboard direction keys are moved through the clip directory; reset when filtering or refreshing.
    pub(super) snippet_focused_index: Option<usize>,
    /// When users attempt to submit the Fill/Run/Preview option, any required fields will be marked in red. These fields are cleared when the segment is switched or reset.
    pub(super) snippet_validation_attempted: bool,
    /// Exclusive status for the popover editor/error messages, separated from the main panel bar to avoid cross-popover contamination.
    pub(super) snippet_editor_status: Option<String>,
    /// The popover-specific status and error messages are managed in the segment library. This arrangement isolates them from the main panel’s bottom bar, preventing cross-popover contamination.
    pub(super) snippet_manager_status: Option<String>,
    /// The target ID that is temporarily saved when the workflow is executed quickly via the list interface. This process only occurs after the corresponding workflow has been successfully read, and there are no conflicts involved.
    pub(super) pending_workflow_quick_run: Option<String>,
    /// Only the most recent explicit copy requests are retained, preventing slower old results from overwriting user-generated clipboard selections.
    pub(super) snippet_copy_request: AsyncSlot<()>,
    /// When the creation result of the fragment is unknown, keep the original ID and text. In this case, it’s possible to only retrieve the information accurately once, and it’s not possible to generate a new ID for retrying.
    pending_builtin_copy: Option<snippet_browser::PendingBuiltinSnippetCopy>,
    snippet_import_review: Option<snippet_transfer_ui::SnippetImportReview>,
    pub(super) snippet_transfer_busy: bool,
    pub(super) snippet_transfer_request: AsyncSlot<()>,
    pub(super) snippet_library_manager_open: bool,
    pub(super) snippet_validation_running: bool,
    pub(super) snippet_directory_request_pending: bool,
    pub(super) snippet_manager_request: AsyncSlot<()>,
    pub(super) snippet_usage_clear_confirm: bool,
    pub(super) snippet_usage_clear_running: bool,
    pub(super) snippet_usage_clear_generation: u64,
    pub(super) snippet_history_target: Option<LogsTarget>,
    pub(super) snippet_history_entries: Vec<CommandHistoryEntry>,
    pub(super) snippet_history_loading: bool,
    pub(super) snippet_history_loaded: bool,
    pub(super) snippet_history_request: AsyncSlot<()>,
    pub(super) workflows: Vec<CommandWorkflow>,
    /// Has the global workflow directory been successfully read at least once? If it fails, the next session switch will still attempt to read it again.
    pub(super) workflows_loaded: bool,
    pub(super) ui_sessions: Vec<SessionInfo>,
    pub(super) suggestions: Vec<CommandSuggestionCandidate>,
    pub(super) selected_snippet: Option<VersionedCommandDefinition<SnippetDefinition>>,
    pub(super) selected_snippet_sensitive: bool,
    /// The visible state of the editor is independent of the draft mode; closing the root popover does not discard definitions, revisions, or variable values.
    pub(super) snippet_editor_open: bool,
    /// Closing and reopening the same segment also counts as a new modal request. Any late-filling actions performed during this process cannot be closed again.
    pub(super) snippet_editor_generation: u64,
    pub(super) selected_workflow: Option<VersionedCommandDefinition<CommandWorkflow>>,
    pub(super) snippet_variables: Vec<SnippetVariableInput>,
    /// Use event-based controls to locate variables by their IDs. After deleting the previous item, the selection for the late arrivals will no longer be moved to adjacent variables.
    snippet_variable_id: u64,
    pub(super) snippet_is_new: bool,
    /// When creating a new title, it is necessary to distinguish between blank segments and snapshots saved from the current command block.
    pub(super) snippet_new_from_command: bool,
    pub(super) workflow_is_new: bool,
    pub(super) snippet_saving: bool,
    pub(super) workflow_saving: bool,
    pub(super) workflow_loading: bool,
    pub(super) workflow_deleting: bool,
    pub(super) snippet_generation: u64,
    /// Only the response from the most recent request is accepted. Parallel clicks do not override newer operations.
    pub(super) snippet_fill_generation: u64,
    snippet_terminal_fill: snippet_fill::TerminalFillState,
    /// Confirm the commands, targets, and generation levels during freezing. No changes should be made to the new targets during this confirmation period.
    pending_snippet_run: Option<snippet_fill::PendingSnippetRun>,
    pub(super) workflow_editor_generation: u64,
    pub(super) workflow_delete_generation: u64,
    pub(super) pending_snippet_transition: Option<EditorTransition>,
    pub(super) pending_workflow_transition: Option<EditorTransition>,
    pub(super) confirm_snippet_delete: bool,
    pub(super) confirm_workflow_delete: bool,
    pub(super) workflow_run: Option<WorkflowRun>,
    /// The UI binding used throughout the entire workflow is fixed. The newly connected instance cannot take over from the old one.
    pub(super) workflow_binding: Option<UiSessionBinding>,
    /// The target snapshot at the start of execution remains visible when switching between tabs, ensuring that the actual target corresponding to the approval is still displayed.
    pub(super) workflow_session_info: Option<SessionInfo>,
    pub(super) workflow_attempts: Vec<WorkflowStepExecution>,
    pub(super) workflow_control: Option<WorkflowExecutionControl>,
    pub(super) workflow_running: bool,
    /// The current running bounded latest snapshot; the run id and generation are isolated from the late receipt by the gate.
    pub(super) workflow_progress: Option<WorkflowRunProgress>,
    /// The summary of the last unknown runs is retained for new runs. Only after a thorough verification can new runs be allowed to proceed.
    pub(super) workflow_unknown_review: Option<WorkflowUnknownReview>,
    pub(super) pending_broadcast:
        Option<(String, Vec<BroadcastTarget>, Vec<BroadcastSessionBinding>)>,
    pub(super) broadcast_control: Option<CancellationToken>,
    pub(super) record_command: bool,
    pub(super) confirm_clear_history: bool,
    pub(super) configuration_conflict: Option<String>,
    pub(super) loading: bool,
    /// Does this full-page reread include the global workflow directory? Partition loading prompts are used to distinguish between session synchronization and directory synchronization.
    pub(super) loading_includes_workflows: bool,
    /// Commands and broadcasts share the same busy token. If the token expires, the lock caused by previous operations will not be lifted.
    send_operation: SendOperationState,
    /// When the target generation changes, it notifies the use cases to stop queuing. After the writer accepts the request, it must wait for the actual confirmation message to arrive.
    pub(super) command_send_cancellation: Option<CancellationToken>,
    pub(super) status: Option<String>,
    /// Both automatic reading of entire pages and historical data records their own status bars.
    /// When normal reading is completed, any target switching, sending, broadcasting actions, or
    /// results of tasks/workflows that the user has just seen cannot be erased.
    panel_status_slot: ReadStatusSlot,
    history_status_slot: ReadStatusSlot,
    pub(super) session_view_generation: u64,
    /// The snapshot is only refreshed when the real UI pane/session binding is updated.
    pub(super) ui_session_binding: Option<UiSessionBinding>,
    /// It is a name used to identify targets that existed during the time of precise binding operations. This names must be reloaded after any changes are made to the focus/target settings.
    pub(super) target_presentation: Option<CommandsTargetPresentation>,
    /// The Root projection currently recognizes the identities of all confirmed command blocks. When you click “Create”, the full transcript will be read based on the frozen block used for reference.
    pub(super) snippet_command_source: Option<SnippetCommandBlockSource>,
    snippet_command_request_generation: u64,
    pending_snippet_command_request: Option<u64>,
    history_read: history_query::HistoryReadState,
    pub(super) panel_generation: u64,
    pub(super) suggestion_request: AsyncSlot<()>,
    pub(super) workflow_generation: u64,
}

impl EventEmitter<SnippetCurrentCommandRequested> for CommandsView {}
impl EventEmitter<SnippetHostMoveRequested> for CommandsView {}

/// Full-page rereading scope: The Session only rereads data related to the session; the Catalogs also include global workflow directories that are not related to the session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PanelReload {
    Session,
    Catalogs,
}

type PanelLoad = (
    Option<Result<SessionInfo, AppError>>,
    Result<Vec<CommandHistoryEntry>, AppError>,
    Option<Result<Vec<CommandWorkflow>, AppError>>,
    Result<Vec<SessionInfo>, AppError>,
);

/// Ownership of the status bar for asynchronous read operations: Successful read operations only
/// remove the notifications related to the data read from the source. It is not possible to treat
/// the results of target switching, sending, broadcasting, or fragment/workflow execution as
/// “expired read notifications” and thus eliminate them. If the read operation fails, it still
/// remains part of the current target’s results; therefore, it must be displayed properly, and the
/// status bar should be updated accordingly.
///
/// @author kongweiguang
#[derive(Default)]
struct ReadStatusSlot {
    /// This operation reads the state of the status bar from the most recent write operation. Only when the current state matches that of the last write operation can a successful acknowledgment be achieved.
    owned: Option<String>,
}

impl ReadStatusSlot {
    /// When failure occurs or prompts are required, always write the data and take control of the situation. This helps prevent the silent discarding of actual read errors.
    ///
    /// @author kongweiguang
    fn publish(&mut self, status: &mut Option<String>, message: String) {
        *status = Some(message.clone());
        self.owned = Some(message);
    }

    /// When the fallback is successful and there are no errors, only the own prompts will be
    /// settled. For other operations, the written status remains unchanged. The fallback value is
    /// used to ensure that prompts related to configuration conflicts, which are unrelated to
    /// reading but still held by this panel, remain visible.
    ///
    /// @author kongweiguang
    fn settle(&mut self, status: &mut Option<String>, fallback: Option<String>) {
        if status.as_deref() == self.owned.as_deref() {
            *status = fallback.clone();
        }
        // The ownership is only retained if the fallback prompt is still visible. Once other
        // operations take over the status bar, the ownership is lost, and the new prompt will not
        // be cleared even if a successful confirmation is received later.
        self.owned = fallback.filter(|fallback| status.as_deref() == Some(fallback.as_str()));
    }

    /// When a user-initiated query is successful, any old prompts can be replaced. However, only
    /// the prompts written during this query will be retained. This manual search preserves the
    /// original clearing semantics, ensuring that automatic read-back does not accidentally clear
    /// any target switching or operation results.
    ///
    /// @author kongweiguang
    fn replace(&mut self, status: &mut Option<String>) {
        *status = None;
        self.owned = None;
    }
}

/// The status of the persistent to disk reading is recorded as follows: When there are no errors,
/// only the prompts related to the read and written data are processed. This prevents successful
/// reads from overwriting the target switching, sending/broadcasting, or fragment/workflow results.
/// If a read fails, it represents the actual result of the current target, and the information is
/// displayed accordingly.
///
/// @author kongweiguang
fn settle_panel_load_status(
    status: &mut Option<String>,
    errors: Vec<String>,
    conflict: Option<String>,
    slot: &mut ReadStatusSlot,
) {
    if errors.is_empty() {
        slot.settle(status, conflict);
    } else {
        slot.publish(status, errors.join("；"));
    }
}

/// The handling of history read-back for the status bar: Users can actively search to replace old prompts, while other read-back operations only affect the prompts that have been written by the user.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HistoryReloadStatusPolicy {
    Replace,
    Settle,
}

impl CommandsView {
    /// Window handover only allows the release of read-only caches. Writings that are still in the draft stage, pending confirmation, or have not yet been finalized will continue to be held by the original panel.
    ///
    /// @author kongweiguang
    pub(crate) fn window_transfer_blocked(&self, cx: &mut Context<Self>) -> bool {
        self.snippet_draft_is_dirty(cx)
            || self.workflow_draft_is_dirty(cx)
            || !self.command_input.read(cx).value().is_empty()
            || self.snippet_editor_open
            || self.snippet_saving
            || self.workflow_saving
            || self.confirm_workflow_delete
            || self.workflow_loading
            || self.workflow_deleting
            || self.workflow_running
            || self.workflow_unknown_review.is_some()
            || self.pending_snippet_transition.is_some()
            || self.pending_workflow_transition.is_some()
            || self.pending_snippet_run.is_some()
            || self.pending_builtin_copy.is_some()
            || self.snippet_import_review.is_some()
            || self.snippet_transfer_busy
            || self.snippet_validation_running
            || self.snippet_directory_request_pending
            || self.snippet_usage_clear_running
            || !self.snippet_favorite_pending.is_empty()
            || self.snippet_copy_request.is_busy()
            || self.snippet_terminal_fill.cancellation.is_some()
            || self.snippet_terminal_fill.unknown_target.is_some()
            || self.pending_snippet_command_request.is_some()
            || self.pending_broadcast.is_some()
            || self.broadcast_control.is_some()
            || self.send_operation.active.is_some()
            || self.configuration_conflict.is_some()
    }

    /// Stable inputs and selected entities are stored in the view; rerendering does not involve rebuilding draft or pending queries.
    ///
    /// @author kongweiguang
    pub fn new(
        commands: Arc<CommandsService>,
        executor: ApplicationTaskExecutor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let configuration_subscription = commands.subscribe_configuration_changes();
        let history_query = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text(
                "搜索命令历史",
                "Search command history",
            ))
        });
        let command_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::locale::text("输入命令…", "Enter a command…"))
        });
        let snippet_title = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text("片段名称", "Snippet name"))
        });
        let snippet_query = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text(
                "搜索名称、命令或标签",
                "Search names, commands, or tags",
            ))
        });
        let snippet_catalog_focus = cx.focus_handle().tab_stop(true);
        let snippet_manager_focus = cx.focus_handle().tab_stop(true);
        let snippet_command = cx.new(|cx| {
            // Both the wide and compact states have their heights explicitly defined in
            // `snippet_dialog.rs`. The use of `auto_grow` prevents the content from exceeding the
            // border boundaries. Additionally, `tab_indent` is disabled to maintain the focus
            // navigation of the form's `Tab` / `Shift-Tab` elements.
            TextareaState::new(window, cx)
                .placeholder(crate::locale::text(
                    "命令模板；变量写作 {{name}}",
                    "Command template; variables use {{name}}",
                ))
                .tab_indent(false)
        });
        let workflow_title = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::locale::text("工作流名称", "Workflow name"))
        });
        let snippet_description = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text("说明", "Description"))
        });
        let snippet_tags = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text(
                "标签，逗号分隔",
                "Comma-separated tags",
            ))
        });
        let snippet_category = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text("分类", "Category"))
        });
        let snippet_sort_order = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text("排序", "Sort order"))
        });
        let snippet_scope_select =
            cx.new(|cx| SelectState::new(snippet_scope_options(), None, window, cx));
        let snippet_risk_select =
            cx.new(|cx| SelectState::new(snippet_risk_options(), None, window, cx));
        let snippet_default_action_select =
            cx.new(|cx| SelectState::new(snippet_default_action_options(), None, window, cx));
        let snippet_context_select =
            cx.new(|cx| SelectState::new(snippet_context_binding_options(), None, window, cx));
        snippet_scope_select.update(cx, |select, cx| {
            select.set_selected_value(
                &SnippetEditorSelection::Scope(SnippetScope::Any),
                window,
                cx,
            );
        });
        snippet_risk_select.update(cx, |select, cx| {
            select.set_selected_value(
                &SnippetEditorSelection::Risk(SnippetRisk::Unknown),
                window,
                cx,
            );
        });
        snippet_default_action_select.update(cx, |select, cx| {
            select.set_selected_value(
                &SnippetEditorSelection::DefaultAction(SnippetDefaultAction::Insert),
                window,
                cx,
            );
        });
        snippet_context_select.update(cx, |select, cx| {
            select.set_selected_value(
                &SnippetEditorSelection::ContextBinding(SnippetContextBindingKind::Global),
                window,
                cx,
            );
        });
        let mut view = Self {
            commands,
            executor,
            configuration_validation: None,
            configuration_directory: None,
            configuration_actions: CommandsConfigurationActions::default(),
            snippet_transfer_files: None,
            snippet_execution: None,
            session_id: None,
            session_info: None,
            theme_mode: ThemeMode::System,
            compact_layout: false,
            compact_detail: None,
            section: CommandsSection::History,
            history_query,
            command_input,
            snippet_title,
            snippet_query,
            snippet_catalog_focus,
            snippet_manager_focus,
            snippet_query_subscription: None,
            snippet_command_subscription: None,
            snippet_command,
            workflow_title,
            snippet_description,
            snippet_tags,
            snippet_category,
            snippet_sort_order,
            snippet_scope: SnippetScope::Any,
            snippet_scope_select,
            snippet_risk: SnippetRisk::Unknown,
            snippet_risk_select,
            snippet_default_action: SnippetDefaultAction::Insert,
            snippet_default_action_select,
            snippet_context_select,
            snippet_editor_select_subscriptions: Vec::new(),
            snippet_context_bindings: Vec::new(),
            workflow_steps: Vec::new(),
            history: Vec::new(),
            snippet_catalog_section: SnippetCatalogSection::Common,
            snippet_page_items: Vec::new(),
            snippet_total_count: 0,
            snippet_next_cursor: None,
            snippet_page_loaded_section: None,
            snippet_page_loaded_query: None,
            snippet_page_error: None,
            snippet_page_retry_cursor: None,
            snippet_page_loading: false,
            snippet_page_generation: 0,
            snippet_query_generation: 0,
            snippet_page_cancellation: None,
            snippet_favorite_pending: HashSet::new(),
            snippet_favorite_errors: Vec::new(),
            snippet_inline_preview: snippet_browser::SnippetInlinePreview::Collapsed,
            snippet_focused_index: None,
            snippet_validation_attempted: false,
            snippet_editor_status: None,
            snippet_manager_status: None,
            pending_workflow_quick_run: None,
            snippet_copy_request: AsyncSlot::new(),
            pending_builtin_copy: None,
            snippet_import_review: None,
            snippet_transfer_busy: false,
            snippet_transfer_request: AsyncSlot::new(),
            snippet_library_manager_open: false,
            snippet_validation_running: false,
            snippet_directory_request_pending: false,
            snippet_manager_request: AsyncSlot::new(),
            snippet_usage_clear_confirm: false,
            snippet_usage_clear_running: false,
            snippet_usage_clear_generation: 0,
            snippet_history_target: None,
            snippet_history_entries: Vec::new(),
            snippet_history_loading: false,
            snippet_history_loaded: false,
            snippet_history_request: AsyncSlot::new(),
            workflows: Vec::new(),
            workflows_loaded: false,
            ui_sessions: Vec::new(),
            suggestions: Vec::new(),
            selected_snippet: None,
            selected_snippet_sensitive: false,
            snippet_editor_open: false,
            snippet_editor_generation: 0,
            selected_workflow: None,
            snippet_variables: Vec::new(),
            snippet_variable_id: 0,
            snippet_is_new: false,
            snippet_new_from_command: false,
            workflow_is_new: false,
            snippet_saving: false,
            workflow_saving: false,
            workflow_loading: false,
            workflow_deleting: false,
            snippet_generation: 0,
            snippet_fill_generation: 0,
            snippet_terminal_fill: Default::default(),
            pending_snippet_run: None,
            workflow_editor_generation: 0,
            workflow_delete_generation: 0,
            pending_snippet_transition: None,
            pending_workflow_transition: None,
            confirm_snippet_delete: false,
            confirm_workflow_delete: false,
            workflow_run: None,
            workflow_binding: None,
            workflow_session_info: None,
            workflow_attempts: Vec::new(),
            workflow_control: None,
            workflow_running: false,
            workflow_progress: None,
            workflow_unknown_review: None,
            pending_broadcast: None,
            broadcast_control: None,
            record_command: true,
            confirm_clear_history: false,
            loading: false,
            loading_includes_workflows: false,
            send_operation: SendOperationState::default(),
            command_send_cancellation: None,
            status: None,
            panel_status_slot: ReadStatusSlot::default(),
            history_status_slot: ReadStatusSlot::default(),
            configuration_conflict: None,
            session_view_generation: 0,
            ui_session_binding: None,
            target_presentation: None,
            snippet_command_source: None,
            snippet_command_request_generation: 0,
            pending_snippet_command_request: None,
            history_read: history_query::HistoryReadState::default(),
            panel_generation: 0,
            suggestion_request: AsyncSlot::new(),
            workflow_generation: 0,
        };
        let scope_select = view.snippet_scope_select.clone();
        let risk_select = view.snippet_risk_select.clone();
        let action_select = view.snippet_default_action_select.clone();
        let context_select = view.snippet_context_select.clone();
        view.snippet_editor_select_subscriptions = vec![
            cx.subscribe_in(
                &scope_select,
                window,
                |view, _, event: &SelectEvent<Vec<SnippetEditorSelectionOption>>, window, cx| {
                    if let SelectEvent::Confirm(Some(SnippetEditorSelection::Scope(scope))) = event
                    {
                        view.set_snippet_scope(*scope, cx);
                        view.sync_snippet_editor_selects(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &risk_select,
                window,
                |view, _, event: &SelectEvent<Vec<SnippetEditorSelectionOption>>, window, cx| {
                    if let SelectEvent::Confirm(Some(SnippetEditorSelection::Risk(risk))) = event {
                        view.set_snippet_risk(*risk, cx);
                        view.sync_snippet_editor_selects(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &action_select,
                window,
                |view, _, event: &SelectEvent<Vec<SnippetEditorSelectionOption>>, window, cx| {
                    if let SelectEvent::Confirm(Some(SnippetEditorSelection::DefaultAction(
                        action,
                    ))) = event
                    {
                        view.set_snippet_default_action(*action, cx);
                        view.sync_snippet_editor_selects(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &context_select,
                window,
                |view, _, event: &SelectEvent<Vec<SnippetEditorSelectionOption>>, window, cx| {
                    if let SelectEvent::Confirm(Some(SnippetEditorSelection::ContextBinding(
                        kind,
                    ))) = event
                    {
                        view.set_snippet_context_binding_selection(*kind, window, cx);
                    }
                },
            ),
        ];
        let query_entity = view.snippet_query.clone();
        view.snippet_query_subscription = Some(cx.subscribe_in(
            &query_entity,
            window,
            |view, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let query = input.read(cx).value().to_string();
                    view.schedule_snippet_query(query, cx);
                }
                InputEvent::PressEnter {
                    secondary: false,
                    shift: false,
                } => {
                    if view.snippet_focused_index.is_none() && !view.snippet_page_items.is_empty() {
                        view.snippet_focused_index = Some(0);
                    }
                    view.activate_focused_snippet(window, cx);
                }
                _ => {}
            },
        ));
        let snippet_command_entity = view.snippet_command.clone();
        view.snippet_command_subscription = Some(cx.subscribe_in(
            &snippet_command_entity,
            window,
            |view, input, event: &InputEvent, window, cx| {
                if view.compact_layout && matches!(event, InputEvent::Change) {
                    let command = input.read(cx).text().to_string();
                    view.sync_snippet_template_variables(&command, window, cx);
                }
            },
        ));
        view.load_snippet_page(None, cx);
        if let Some(subscription) = configuration_subscription {
            view.watch_configuration_changes(subscription, window, cx);
        }
        view
    }

    /// A read-only validator shared by the composition root is injected into the system. The configuration parsing rules are not copied from the panel.
    pub fn with_configuration_validation(
        mut self,
        service: ConfigurationValidationService,
    ) -> Self {
        self.configuration_validation = Some(service);
        self
    }

    /// The entry point for injecting configuration data is located in the restricted configuration directory. The operating system only processes requests to open directories that are explicitly requested by users.
    pub fn with_configuration_directory(mut self, service: ConfigurationDirectoryService) -> Self {
        self.configuration_directory = Some(service);
        self
    }

    /// Inject the application-layer segment file service, retaining dialog box path validation, maximum size restrictions, and read-back semantics for unknown submissions.
    pub fn with_snippet_transfer_files(mut self, service: SnippetTransferFileService) -> Self {
        self.snippet_transfer_files = Some(service);
        self
    }

    /// Execute use cases by injecting fragments from shared terminal sessions, avoiding direct rendering of the UI and subsequent writing to another generation.
    pub fn with_snippet_execution_service(mut self, service: SnippetExecutionService) -> Self {
        self.snippet_execution = Some(Arc::new(service));
        self
    }

    /// Only the appearance of the tokens is updated; the current input, filters, or active workflows remain unchanged.
    pub fn set_theme_mode(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        self.theme_mode = mode;
        cx.notify();
    }

    /// The language switch only changes the placeholder text of the already created input entities. Search, commands, definition drafts, and input focus remain unchanged. The right rail editor remains blank, just like the main editor.
    ///
    /// @author kongweiguang
    pub fn refresh_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let compact = self.compact_layout;
        self.history_query.update(cx, |input, cx| {
            input.set_placeholder(
                crate::locale::text("搜索命令历史", "Search command history"),
                window,
                cx,
            )
        });
        self.command_input.update(cx, |input, cx| {
            input.set_placeholder(
                crate::locale::text("输入命令…", "Enter a command…"),
                window,
                cx,
            )
        });
        self.snippet_title.update(cx, |input, cx| {
            input.set_placeholder(
                if compact {
                    SharedString::default()
                } else {
                    crate::locale::text("片段名称", "Snippet name")
                },
                window,
                cx,
            )
        });
        self.snippet_query.update(cx, |input, cx| {
            input.set_placeholder(
                crate::locale::text("搜索名称、命令或标签", "Search names, commands, or tags"),
                window,
                cx,
            )
        });
        self.snippet_command.update(cx, |input, cx| {
            input.set_placeholder(
                if compact {
                    SharedString::default()
                } else {
                    crate::locale::text(
                        "命令模板；变量写作 {{name}}",
                        "Command template; variables use {{name}}",
                    )
                },
                window,
                cx,
            )
        });
        self.workflow_title.update(cx, |input, cx| {
            input.set_placeholder(
                crate::locale::text("工作流名称", "Workflow name"),
                window,
                cx,
            )
        });
        self.snippet_description.update(cx, |input, cx| {
            input.set_placeholder(crate::locale::text("说明", "Description"), window, cx)
        });
        self.snippet_tags.update(cx, |input, cx| {
            input.set_placeholder(
                crate::locale::text("标签，逗号分隔", "Comma-separated tags"),
                window,
                cx,
            )
        });
        self.snippet_category.update(cx, |input, cx| {
            input.set_placeholder(crate::locale::text("分类", "Category"), window, cx)
        });
        self.snippet_sort_order.update(cx, |input, cx| {
            input.set_placeholder(crate::locale::text("排序", "Sort order"), window, cx)
        });

        for variable in &self.snippet_variables {
            variable.description.update(cx, |input, cx| {
                input.set_placeholder(
                    crate::locale::text("描述这个变量的用途", "Describe what this variable is for"),
                    window,
                    cx,
                )
            });
            variable.default_value.update(cx, |input, cx| {
                input.set_placeholder(
                    crate::locale::text("默认值（可选）", "Default value (optional)"),
                    window,
                    cx,
                )
            });
            variable.suggestions.update(cx, |input, cx| {
                input.set_placeholder(
                    crate::locale::text(
                        "例如：dev, staging, prod",
                        "For example: dev, staging, prod",
                    ),
                    window,
                    cx,
                )
            });
            variable.validation.update(cx, |input, cx| {
                input.set_placeholder(
                    crate::locale::text(
                        "只支持安全子集；保存时校验",
                        "Safe subset only; checked on save",
                    ),
                    window,
                    cx,
                )
            });
            variable.input.update(cx, |input, cx| {
                input.set_placeholder(
                    crate::locale::text("运行时变量值", "Runtime value"),
                    window,
                    cx,
                )
            });
        }

        for step in &self.workflow_steps {
            step.command.update(cx, |input, cx| {
                input.set_placeholder(
                    crate::locale::text(
                        "完整 shell 脚本；保留换行、引号和 heredoc",
                        "Full shell script; preserves newlines, quotes, and heredocs",
                    ),
                    window,
                    cx,
                )
            });
        }
        cx.notify();
    }

    /// The host sets the layout according to the panel slots; only the placeholder text is synchronized when the mode changes, to prevent the appearance of the right rail from leaking into the central editor.
    ///
    /// @author kongweiguang
    pub fn set_compact_layout(
        &mut self,
        compact: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.compact_layout == compact {
            return;
        }
        self.compact_layout = compact;
        self.refresh_locale(window, cx);
        cx.notify();
    }

    /// The editor only changes the visibility level of elements, without creating new drafts or reloading existing definitions.
    ///
    /// @author kongweiguang
    pub(super) fn show_compact_detail(&mut self, section: CommandsSection, cx: &mut Context<Self>) {
        if !matches!(
            section,
            CommandsSection::Snippets | CommandsSection::Workflows
        ) || self.compact_detail == Some(section)
        {
            return;
        }
        self.compact_detail = Some(section);
        cx.notify();
    }

    /// The return directory only hides the editor interface, while keeping the selected revisions, dirty drafts, and current status information available for further processing.
    ///
    /// @author kongweiguang
    pub(super) fn back_to_compact_list(&mut self, cx: &mut Context<Self>) {
        let transition_blocked = match self.compact_detail {
            Some(CommandsSection::Snippets) => {
                self.snippet_saving
                    || self.confirm_snippet_delete
                    || self.pending_snippet_transition.is_some()
            }
            Some(CommandsSection::Workflows) => {
                self.workflow_saving
                    || self.workflow_loading
                    || self.workflow_deleting
                    || self.workflow_run_blocks_editor()
                    || self.confirm_workflow_delete
                    || self.pending_workflow_transition.is_some()
            }
            Some(CommandsSection::History) | None => false,
        };
        if transition_blocked {
            self.status = Some(command_message(
                "请先完成当前编辑确认，再返回目录",
                "Finish the pending editor decision before returning to the list",
            ));
            cx.notify();
            return;
        }
        if self.compact_detail == Some(CommandsSection::Snippets) {
            self.set_snippet_editor_open(false, cx);
        }
        if self.compact_detail.take().is_some() {
            cx.notify();
        }
    }

    /// By using a single switch point, the drafts and version snapshots of each section can be retained, and then we can return to the directory level of the new section.
    ///
    /// @author kongweiguang
    pub fn select_section(&mut self, section: CommandsSection, cx: &mut Context<Self>) {
        if self.section == section {
            return;
        }
        self.cancel_pending_snippet_command_request(cx);
        if self.snippet_editor_open && section != CommandsSection::Snippets {
            self.status = Some(command_message(
                "请先关闭片段编辑器，再切换工作区",
                "Close the snippet editor before switching workspaces",
            ));
            cx.notify();
            return;
        }
        self.section = section;
        self.compact_detail = None;
        cx.notify();
    }

    /// Provides a stable entry point for tool shortcuts; the segment editing state is still managed by the same CommandsView Entity.
    pub fn select_snippets(&mut self, cx: &mut Context<Self>) {
        self.select_section(CommandsSection::Snippets, cx);
    }

    /// The focus is only transferred to the displayed segment directory. The popover still retains its own input focus during editing.
    ///
    /// @author kongweiguang
    pub(crate) fn focus_snippets(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.section != CommandsSection::Snippets || self.snippet_editor_open() {
            return false;
        }
        self.snippet_query
            .update(cx, |input, cx| input.focus(window, cx));
        true
    }

    /// The workflow navigation uses the same CommandsView interface. The original editing, revision, and execution confirmation functions are still available.
    pub fn select_workflows(&mut self, cx: &mut Context<Self>) {
        self.select_section(CommandsSection::Workflows, cx);
    }

    /// Quick Open allows precise identification of segments based on their sources. When multiple sources use the same ID, it prevents automatic assignment of segments and retains the current editor’s settings.
    ///
    /// @author kongweiguang
    pub fn open_snippet_by_id(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_pending_snippet_command_request(cx);
        self.select_snippets(cx);
        if self.section != CommandsSection::Snippets {
            return;
        }
        if self.snippet_saving || self.confirm_snippet_delete {
            self.status = Some(command_message(
                "片段编辑操作尚未完成，当前无法跳转",
                "Finish the current snippet edit operation before navigating",
            ));
            cx.notify();
            return;
        }

        self.snippet_generation = self.snippet_generation.wrapping_add(1).max(1);
        let generation = self.snippet_generation;
        let commands = self.commands.clone();
        let executor = self.executor.clone();
        self.status = Some(command_message(
            "正在确认片段仍然存在…",
            "Checking that the snippet still exists…",
        ));
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .run(move |cancel| async move {
                    let builtin_key = SnippetPreferenceKey {
                        origin: SnippetCatalogOrigin::Builtin,
                        snippet_id: id.clone(),
                    };
                    let user_key = SnippetPreferenceKey {
                        origin: SnippetCatalogOrigin::User,
                        snippet_id: id.clone(),
                    };
                    let builtin = commands.get_snippet_catalog_item(builtin_key.clone()).await?;
                    if cancel.is_cancelled() {
                        return Err(cancelled_error(
                            "片段目录查询已取消",
                            "Snippet catalog lookup was cancelled",
                        ));
                    }
                    let user = commands.get_snippet_catalog_item(user_key.clone()).await?;
                    Ok(match (builtin, user) {
                        (Some(_), Some(_)) => Err(AppError::conflict(command_error_context(
                            "片段 ID 同时存在于多个来源，请从目录中选择来源",
                            "The snippet ID exists in multiple sources. Choose its source from the catalog",
                        ))),
                        (Some(_), None) => Ok(builtin_key),
                        (None, Some(_)) => Ok(user_key),
                        (None, None) => Err(AppError::not_found(command_error_context(
                            "该片段已不存在，请重新搜索",
                            "That snippet no longer exists; search again",
                        ))),
                    })
                })
                .await;
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |view, cx| {
                    if view.snippet_generation != generation {
                        return;
                    }
                    match result {
                        Ok(Ok(key)) => view.open_snippet_key(key, window, cx),
                        Ok(Err(error)) | Err(error) => {
                            view.status = Some(error.public_message().to_owned());
                            cx.notify();
                        }
                    }
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// The Quick Open workflow interface continues to reuse the versioned loader, as well as the decision-making processes for saving, discarding, and canceling.
    pub fn open_workflow_by_id(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.select_workflows(cx);
        self.open_workflow(id, window, cx);
    }

    /// When switching terminals, the old reads and sends operations must be canceled. Late acknowledgments cannot overwrite the new targets or release their busy status.
    ///
    /// @author kongweiguang
    pub fn set_session(&mut self, session_id: Option<SessionId>, cx: &mut Context<Self>) {
        if self.session_id == session_id {
            return;
        }
        snippet_browser::cancel_snippet_copy(self);
        self.clear_suggestions();
        let run_is_in_flight = self.workflow_running;
        let run_was_waiting = self
            .workflow_run
            .as_ref()
            .is_some_and(|run| run.state() == WorkflowRunState::AwaitingConfirmation);
        let active_send_kind = self.send_operation.active.map(|token| token.kind);
        let command_was_sending = active_send_kind == Some(SendOperationKind::Command);
        let broadcast_was_sending = active_send_kind == Some(SendOperationKind::Broadcast);
        if let Some(control) = self.workflow_control.as_ref() {
            control.cancel();
        }
        if let Some(control) = self.broadcast_control.take() {
            control.cancel();
        }
        self.cancel_terminal_fill();
        if let Some(cancellation) = self.command_send_cancellation.take() {
            cancellation.cancel();
        }
        self.send_operation.invalidate();
        self.session_view_generation = self.session_view_generation.wrapping_add(1).max(1);
        self.history_read.cancel();
        if !run_is_in_flight {
            next_generation(&mut self.workflow_generation);
            if let Some(run) = self.workflow_run.as_mut()
                && run.state() == WorkflowRunState::AwaitingConfirmation
            {
                let _ = run.cancel();
                self.workflow_progress = None;
            }
            self.workflow_control = None;
        }
        self.session_id = session_id;
        self.ui_session_binding = None;
        self.target_presentation = None;
        self.session_info = None;
        self.history.clear();
        self.pending_broadcast = None;
        self.confirm_clear_history = false;
        self.status = if run_was_waiting {
            Some(command_message(
                "终端目标已切换，等待确认的工作流已取消",
                "Terminal target changed; the workflow awaiting confirmation was cancelled",
            ))
        } else if command_was_sending {
            Some(command_message(
                "终端目标已切换；旧命令结果可能未知，草稿已保留，请核对旧终端后再决定是否重发",
                "Terminal target changed; the old command result may be unknown. The draft was kept; check the old terminal before deciding whether to resend",
            ))
        } else if broadcast_was_sending {
            Some(command_message(
                "终端目标已切换，旧广播已请求取消；当前写入回执收敛后停止剩余目标",
                "Terminal target changed; the old broadcast was asked to stop after its current write receipt",
            ))
        } else if run_is_in_flight {
            Some(command_message(
                "正在取消旧终端上的工作流；等待终端回执后可编辑",
                "Cancelling the workflow on the previous terminal; editing resumes after its receipt",
            ))
        } else {
            None
        };
        self.reload_panel(PanelReload::Session, cx);
    }

    /// Cancel the current pane binding. When the generation changes, the old name will be cleared and the previous execution will be canceled. However, the old running process will be retained until the acknowledgment stabilizes.
    ///
    /// @author kongweiguang
    pub fn set_session_binding(
        &mut self,
        binding: Option<UiSessionBinding>,
        cx: &mut Context<Self>,
    ) {
        let binding = binding.filter(|binding| {
            self.session_id.as_ref() == Some(&binding.session_id)
                && matches!(&binding.owner, SessionOwner::Ui { .. })
        });
        if self.ui_session_binding == binding {
            return;
        }
        let command_was_sending = self
            .send_operation
            .active
            .is_some_and(|token| token.kind == SendOperationKind::Command);
        self.cancel_terminal_fill();
        if let Some(cancellation) = self.command_send_cancellation.take() {
            cancellation.cancel();
        }
        self.target_presentation = None;
        snippet_browser::cancel_snippet_copy(self);
        self.clear_suggestions();
        self.ui_session_binding = binding;
        if self.workflow_running {
            if let Some(control) = self.workflow_control.as_ref() {
                control.cancel();
            }
        } else if let Some(run) = self
            .workflow_run
            .as_mut()
            .filter(|run| run.state() == WorkflowRunState::AwaitingConfirmation)
        {
            let _ = run.cancel();
            self.workflow_control = None;
            self.workflow_progress = None;
            self.status = Some(command_message(
                "目标会话已变化，待确认步骤已取消",
                "The target session changed; the waiting step was cancelled",
            ));
        }
        if command_was_sending {
            self.status = Some(command_message(
                "终端目标已变化，正在收敛旧命令写入结果；草稿会保留",
                "The terminal target changed; waiting for the old write result. The draft will be kept",
            ));
        }
        cx.notify();
    }

    /// Only accepts display projections that are identical to those used during the current UI session generation. Tags are not considered as valid identities.
    ///
    /// @author kongweiguang
    pub(crate) fn set_target_presentation(
        &mut self,
        presentation: Option<CommandsTargetPresentation>,
        cx: &mut Context<Self>,
    ) {
        let presentation = presentation
            .filter(|presentation| self.ui_session_binding.as_ref() == Some(&presentation.binding));
        if self.target_presentation == presentation {
            return;
        }
        self.target_presentation = presentation;
        cx.notify();
    }

    /// The Root retains the identity of the latest security commands displayed in the active pane. The actual content is still retrieved by the application’s transcript service as needed.
    ///
    /// @author kongweiguang
    pub(crate) fn set_snippet_command_source(
        &mut self,
        source: Option<SnippetCommandBlockSource>,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_command_source == source {
            return;
        }
        self.snippet_command_source = source;
        cx.notify();
    }

    /// Only transcripts that have not been replaced by new creation/navigation intentions are accepted, and existing drafts continue to be used to switch between gates.
    ///
    /// @author kongweiguang
    pub(crate) fn complete_snippet_current_command_request(
        &mut self,
        request_id: u64,
        command_block_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.pending_snippet_command_request != Some(request_id) {
            return false;
        }
        self.pending_snippet_command_request = None;
        self.clear_snippet_command_request_status();
        self.request_new_snippet(Some(command_block_text), window, cx);
        true
    }

    /// The failure receipt only resolves the corresponding pending issues. It does not attempt to falsify missing transcripts by presenting them as empty segments, nor does it reuse old commands for processing these cases.
    ///
    /// @author kongweiguang
    pub(crate) fn fail_snippet_current_command_request(
        &mut self,
        request_id: u64,
        message: String,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.pending_snippet_command_request != Some(request_id) {
            return false;
        }
        self.pending_snippet_command_request = None;
        self.status = Some(message);
        cx.notify();
        true
    }

    /// When the user switches labels or starts another navigation session, the old pre-filled request is canceled to avoid having to reopen the editor for the same results.
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_pending_snippet_command_request(&mut self, cx: &mut Context<Self>) {
        if self.pending_snippet_command_request.take().is_none() {
            return;
        }
        self.snippet_command_request_generation = self
            .snippet_command_request_generation
            .wrapping_add(1)
            .max(1);
        self.clear_snippet_command_request_status();
        cx.notify();
    }

    /// Only the reason for the pending operation is displayed in this request. All other operations during the pending period are still kept updated.
    fn clear_snippet_command_request_status(&mut self) {
        let waiting = command_message("正在读取当前命令块…", "Reading the current command block…");
        if self.status.as_deref() == Some(waiting.as_str()) {
            self.status = None;
        }
    }

    /// Receive the reproducible text provided by the shared configuration service. This avoids the need to derive paths or commands from the configuration directory structure.
    ///
    /// @author kongweiguang
    pub(crate) fn set_configuration_actions(
        &mut self,
        actions: CommandsConfigurationActions,
        cx: &mut Context<Self>,
    ) {
        if self.configuration_actions == actions {
            return;
        }
        self.configuration_actions = actions;
        cx.notify();
    }

    /// The History selector utilizes a frozen pane scope that shares the same origin as the logs. When the target is selected, any outdated lists or delayed notifications are eliminated.
    ///
    /// @author kongweiguang
    pub(crate) fn set_snippet_history_target(
        &mut self,
        target: Option<LogsTarget>,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_history_target == target {
            return;
        }
        self.snippet_history_request.cancel();
        self.snippet_history_target = target;
        self.snippet_history_entries.clear();
        self.snippet_history_loading = false;
        self.snippet_history_loaded = false;
        cx.notify();
    }

    /// Only those target names that are consistent with the active generation process are exposed to the Commands renderer.
    ///
    /// @author kongweiguang
    pub(super) fn session_target_label(&self) -> Option<&str> {
        self.target_presentation
            .as_ref()?
            .label_for_binding(self.ui_session_binding.as_ref())
    }

    /// Rereading sessions, history, and UI sessions; the global workflow directory is only read in
    /// the case of sessions being reread or not yet successfully loaded. The segment directory is
    /// called separately by the segment data change path `refresh_snippet_page`. Switching
    /// terminals should not cause the directory to restart and reset the list. Rereading replaces
    /// independent historical searches to prevent overlapping of two reading chains; I/O operations
    /// remain in the application runtime.
    ///
    /// @author kongweiguang
    pub(super) fn reload_panel(&mut self, reload: PanelReload, cx: &mut Context<Self>) {
        self.history_read.cancel();
        let history_generation = self.history_read.generation();
        self.panel_generation = self.panel_generation.wrapping_add(1).max(1);
        let generation = self.panel_generation;
        let service = self.commands.clone();
        let executor = self.executor.clone();
        let session_id = self.session_id.clone();
        let query = self.history_query.read(cx).value().to_string();
        let load_workflows = matches!(reload, PanelReload::Catalogs) || !self.workflows_loaded;
        self.loading = true;
        self.loading_includes_workflows = load_workflows;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    let session = match session_id.clone() {
                        Some(id) => Some(service.session_info(id).await),
                        None => None,
                    };
                    let request = history_query::HistoryScope::session(session_id.clone())
                        .list_request(query, None, 100);
                    let history = service.list_history(request).await;
                    let workflows = if load_workflows {
                        Some(service.list_workflows(WorkflowListRequest::default()).await)
                    } else {
                        None
                    };
                    let ui_sessions = service.list_ui_sessions().await;
                    if cancellation.is_cancelled() {
                        return Err(cancelled_error(
                            "命令面板读取已取消",
                            "Command panel loading was cancelled",
                        ));
                    }
                    Ok((session, history, workflows, ui_sessions))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.finish_panel_load(generation, history_generation, result, cx)
            });
        })
        .detach();
        cx.notify();
    }

    /// The versions of the entire page and historical records are checked separately. Searches
    /// performed later will not be overwritten by those performed earlier. Other data is sent back
    /// as usual. When the workflow result is None, the confirmed lists are retained, and “unread”
    /// items are not considered to be empty directories.
    fn finish_panel_load(
        &mut self,
        generation: u64,
        history_generation: u64,
        result: Result<PanelLoad, AppError>,
        cx: &mut Context<Self>,
    ) {
        if self.panel_generation != generation {
            return;
        }
        self.loading = false;
        self.loading_includes_workflows = false;
        match result {
            Ok((session, history, workflows, ui_sessions)) => {
                // It is explicitly marked as String: public_message() returns the string'static
                // str'. Meanwhile, settle_panel_load_status combines multiple error messages into a
                // single vector of strings.
                let mut errors: Vec<String> = Vec::new();
                if let Some(session) = session {
                    match session {
                        Ok(session) => self.session_info = Some(session),
                        Err(error) => errors.push(error.public_message().to_owned()),
                    }
                }
                if self.history_read.generation() == history_generation {
                    match history {
                        Ok(history) => self.history = history,
                        Err(error) => errors.push(error.public_message().to_owned()),
                    }
                }
                if let Some(workflows) = workflows {
                    match workflows {
                        Ok(workflows) => {
                            self.workflows = workflows;
                            self.workflows_loaded = true;
                        }
                        Err(error) => {
                            // After a failure, the next session or Catalogs can be reread and
                            // supplemented. The old list remains intact to avoid having everything
                            // become obsolete after just one failure and not being refreshed.
                            self.workflows_loaded = false;
                            errors.push(error.public_message().to_owned());
                        }
                    }
                }
                match ui_sessions {
                    Ok(sessions) => self.ui_sessions = sessions,
                    Err(error) => errors.push(error.public_message().to_owned()),
                }
                // Only those records related to successful operations will be considered for
                // settlement. This ensures that any results related to target switching,
                // sending/broadcasting, or fragment/workflow execution are not lost. Failed
                // operations represent the actual results of the current target; therefore, these
                // results must be overwritten and the status bar should be updated accordingly.
                settle_panel_load_status(
                    &mut self.status,
                    errors,
                    self.configuration_conflict.clone(),
                    &mut self.panel_status_slot,
                );
            }
            Err(error) => self
                .panel_status_slot
                .publish(&mut self.status, error.public_message().to_owned()),
        }
        cx.notify();
    }

    /// Users can use the gate both when submitting requests and when buttons are in a busy state. After an internal deletion, authoritative updates can still replace the old queries.
    ///
    /// @author kongweiguang
    pub(super) fn search_history(&mut self, cx: &mut Context<Self>) {
        if self.loading || self.history_read.is_busy() {
            return;
        }
        // User-initiated searches are new interactions that allow for the replacement of old prompts. Automatic read-back, on the other hand, only processes prompts that have been written by the user themselves.
        self.reload_history_with_status_policy(HistoryReloadStatusPolicy::Replace, cx);
    }

    /// Force refresh and freeze the session along with the query, canceling the previous read operation. If it fails, the busy state will be released again to retain the entry for retrying.
    ///
    /// @author kongweiguang
    pub(super) fn reload_history(&mut self, cx: &mut Context<Self>) {
        self.reload_history_with_status_policy(HistoryReloadStatusPolicy::Settle, cx);
    }

    /// Read-back implementation: The status bar is only replaced when the user actively searches
    /// for it. Deletion/cleanup, sending, broadcasting, and workflow triggers or subsequent
    /// authoritative read-back must retain the confirmation and target switching warnings that were
    /// just written.
    ///
    /// @author kongweiguang
    fn reload_history_with_status_policy(
        &mut self,
        policy: HistoryReloadStatusPolicy,
        cx: &mut Context<Self>,
    ) {
        let ticket = self.history_read.begin();
        let service = self.commands.clone();
        let executor = self.executor.clone();
        let session_id = self.session_id.clone();
        let query = self.history_query.read(cx).value().to_string();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(ticket.clone_token(), move |cancellation| async move {
                    let request = history_query::HistoryScope::session(session_id)
                        .list_request(query, None, 100);
                    let result = service.list_history(request).await?;
                    if cancellation.is_cancelled() {
                        return Err(cancelled_error(
                            "命令历史查询已取消",
                            "History search was cancelled",
                        ));
                    }
                    Ok(result)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.history_read.finish_ok(&ticket, ()) {
                    return;
                }
                match result {
                    Ok(history) => {
                        view.history = history;
                        // The success of historical reads only affects those records that were
                        // actually written by the system itself. Deletions, purges, transmissions,
                        // broadcasts, or workflow confirmations that occur immediately after a read
                        // operation cannot be cleared. Additionally, warnings related to target
                        // switching also cannot be eliminated.
                        match policy {
                            HistoryReloadStatusPolicy::Replace => {
                                view.history_status_slot.replace(&mut view.status)
                            }
                            HistoryReloadStatusPolicy::Settle => {
                                view.history_status_slot.settle(&mut view.status, None)
                            }
                        }
                    }
                    Err(error) => view
                        .history_status_slot
                        .publish(&mut view.status, error.public_message().to_owned()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// When clicking on a historical item, only the original content is restored to the draft state. The current active session will not be automatically submitted or changed.
    pub(super) fn use_history_command(
        &mut self,
        command: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_suggestions();
        self.command_input
            .update(cx, |input, cx| input.set_value(command, window, cx));
        self.record_command = true;
        self.select_section(CommandsSection::History, cx);
        self.status = Some(command_message(
            "历史命令已填入草稿，请检查后提交",
            "History command copied to the draft; review it before sending",
        ));
        cx.notify();
    }

    /// After deleting a single historical record, re-read the data using the current filters. The interface will no longer retain the deleted old snapshots.
    pub(super) fn delete_history_entry(&mut self, entry_id: String, cx: &mut Context<Self>) {
        let service = self.commands.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move {
                    if cancel.is_cancelled() {
                        return Err(cancelled_error(
                            "命令历史删除已取消",
                            "History deletion was cancelled",
                        ));
                    }
                    service.delete_history(entry_id).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match result {
                    Ok(true) => {
                        view.status =
                            Some(command_message("历史记录已删除", "History entry deleted"));
                        view.reload_history(cx);
                    }
                    Ok(false) => {
                        view.status = Some(command_message(
                            "历史记录已不存在",
                            "History entry no longer exists",
                        ));
                        view.reload_history(cx);
                    }
                    Err(error) => view.status = Some(error.public_message().to_owned()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Before cleaning, it will be confirmed again through the interface. Only historical data within the currently specified session range will be deleted.
    ///
    /// @author kongweiguang
    pub(super) fn clear_history(&mut self, cx: &mut Context<Self>) {
        let service = self.commands.clone();
        let executor = self.executor.clone();
        let session_id = self.session_id.clone();
        self.confirm_clear_history = false;
        self.status = Some(command_message("正在清理历史…", "Clearing history…"));
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move {
                    if cancel.is_cancelled() {
                        return Err(cancelled_error(
                            "命令历史清理已取消",
                            "History cleanup was cancelled",
                        ));
                    }
                    let request = history_query::HistoryScope::session(session_id).clear_request();
                    service.clear_history(request).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match result {
                    Ok(count) => {
                        view.status = Some(command_message(
                            format!("已清理 {count} 条历史记录"),
                            format!("Cleared {count} history entries"),
                        ));
                        view.reload_history(cx);
                    }
                    Err(error) => view.status = Some(error.public_message().to_owned()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The sent command must include the current pane generation information. The receipt only confirms that the write operation has been completed, but it does not indicate that the shell has actually finished processing the command.
    ///
    /// @author kongweiguang
    pub(super) fn send_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.send_operation.active.is_some() {
            return;
        }
        let Some(session_id) = self.session_id.clone() else {
            self.status = Some(command_message(
                "请先选择一个终端会话",
                "Select a terminal session first",
            ));
            cx.notify();
            return;
        };
        let Some(binding) = self
            .ui_session_binding
            .clone()
            .filter(|binding| binding.session_id == session_id)
        else {
            self.status = Some(command_message(
                "当前终端尚未建立可信目标绑定，未发送命令",
                "The terminal has no verified target binding; the command was not sent",
            ));
            cx.notify();
            return;
        };
        let command = self.command_input.read(cx).value().to_string();
        if command.trim().is_empty() {
            self.status = Some(command_message("命令不能为空", "Command cannot be empty"));
            cx.notify();
            return;
        }
        self.clear_suggestions();
        let Some(send_operation_token) = self.send_operation.begin(SendOperationKind::Command)
        else {
            return;
        };
        self.status = Some(command_message("正在发送…", "Sending…"));
        let session_generation = self.session_view_generation;
        let submitted_command = command.clone();
        let callback_session_id = session_id;
        let callback_binding = binding.clone();
        let service = self.commands.clone();
        let executor = self.executor.clone();
        let record = self.record_command;
        let command_send_cancellation = CancellationToken::new();
        self.command_send_cancellation = Some(command_send_cancellation.clone());
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .run_cancellable(command_send_cancellation, move |cancellation| async move {
                    service
                        .send_ui_command(binding, command, record, cancellation)
                        .await
                })
                .await;
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |view, cx| {
                    view.finish_send(
                        CommandSubmissionSnapshot {
                            session_id: callback_session_id,
                            binding: callback_binding,
                            session_generation,
                            operation_token: send_operation_token,
                            command: submitted_command,
                        },
                        result,
                        window,
                        cx,
                    );
                });
            });
        })
        .detach();
    }

    /// Consume the receipt only after verifying the complete ownership by submitting the snapshot. Historical errors do not reverse the written facts, and any changes to the target do not clear the new drafts.
    ///
    /// @author kongweiguang
    fn finish_send(
        &mut self,
        submitted: CommandSubmissionSnapshot,
        result: Result<CommandExecutionReceipt, AppError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let CommandSubmissionSnapshot {
            session_id: submitted_session_id,
            binding: submitted_binding,
            session_generation,
            operation_token: send_operation_token,
            command: submitted_command,
        } = submitted;
        if !self.send_operation.finish(send_operation_token)
            || self.session_view_generation != session_generation
            || self.session_id.as_ref() != Some(&submitted_session_id)
        {
            return;
        }
        self.command_send_cancellation = None;
        if self.ui_session_binding.as_ref() != Some(&submitted_binding) {
            self.status = Some(match result {
                Ok(receipt) if receipt.sent => command_message(
                    "命令已提交到切换前的终端；草稿已保留，退出状态未跟踪",
                    "Command submitted to the previous terminal; the draft was kept and exit status is untracked",
                ),
                Ok(_) => command_message(
                    "切换前的终端未接受命令；草稿已保留",
                    "The previous terminal did not accept the command; the draft was kept",
                ),
                Err(error)
                    if error.public_code()
                        == kerminal_application::PublicErrorCode::OutcomeUnknown =>
                {
                    command_message(
                        "目标已变化，旧终端的写入结果未确认；草稿已保留，请检查后再决定是否重发",
                        "The target changed and the old terminal write is unconfirmed; the draft was kept. Check the old terminal before deciding whether to resend",
                    )
                }
                Err(_) => command_message(
                    "切换前的终端未接受命令；草稿已保留，未自动重发",
                    "The previous terminal rejected the command; the draft was kept and not resent",
                ),
            });
            cx.notify();
            return;
        }
        match result {
            Ok(receipt) if receipt.sent => {
                let draft_unchanged = self.command_input.update(cx, |input, _| {
                    input.value().as_ref() == submitted_command.as_str()
                });
                if draft_unchanged {
                    self.command_input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                }
                self.status = Some(if let Some(reason) = receipt.history_skip_reason {
                    let reason = match reason.as_str() {
                        "命令包含疑似凭据内容，已跳过历史记录" => {
                            command_message(
                                "命令包含疑似凭据内容，已跳过历史记录",
                                "History skipped because the command may contain credentials",
                            )
                        }
                        _ => reason,
                    };
                    command_message(
                        format!("命令已提交；{reason}。终端退出状态未跟踪"),
                        format!("Command submitted; {reason}. Exit status is not tracked"),
                    )
                } else if receipt.history_error_code.is_some() {
                    command_message(
                        "命令已提交，但历史写入失败。终端退出状态未跟踪",
                        "Command submitted, but history could not be saved. Exit status is not tracked",
                    )
                } else {
                    command_message(
                        if draft_unchanged {
                            "命令已提交；终端退出状态未跟踪"
                        } else {
                            "命令已提交；已保留发送期间新编辑的草稿"
                        },
                        if draft_unchanged {
                            "Command submitted; exit status is not tracked"
                        } else {
                            "Command submitted; the draft edited while sending was preserved"
                        },
                    )
                });
                self.reload_history(cx);
            }
            Ok(_) => {
                self.status = Some(command_message(
                    "终端没有接受命令输入",
                    "Terminal did not accept command input",
                ))
            }
            Err(error) => self.status = Some(error.public_message().to_owned()),
        }
        cx.notify();
    }

    /// Generate historical data and recommended segments for the current text. Candidate items that are considered dangerous or sensitive will be filtered and displayed at a specified location.
    pub(super) fn load_suggestions(&mut self, cx: &mut Context<Self>) {
        self.clear_suggestions();
        let Some(session_id) = self.session_id.clone() else {
            self.set_status_message(
                "建议需要明确的活动终端会话",
                "Suggestions need an explicit active terminal session",
                cx,
            );
            return;
        };
        let input = self.command_input.read(cx).value().to_string();
        let ticket = self.suggestion_request.begin();
        let generation = ticket.generation();
        let request_input = input.clone();
        let service_session_id = session_id.clone();
        let callback_session_id = session_id.clone();
        let service = self.commands.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(ticket.clone_token(), move |cancellation| async move {
                    let info = service.session_info(service_session_id).await?;
                    if cancellation.is_cancelled() {
                        return Err(cancelled_error(
                            "命令建议查询已取消",
                            "Command suggestions were cancelled",
                        ));
                    }
                    let request = suggestion_request(&info, input, generation);
                    let suggestions = service.suggestions(request, cancellation.clone()).await?;
                    if cancellation.is_cancelled() {
                        return Err(cancelled_error(
                            "命令建议查询已取消",
                            "Command suggestions were cancelled",
                        ));
                    }
                    Ok(suggestions)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.suggestion_request.gate().accepts(&ticket)
                    || view.session_id.as_ref() != Some(&callback_session_id)
                {
                    return;
                }
                view.suggestion_request.finish_ok(&ticket, ());
                let draft_matches =
                    view.command_input.read(cx).value().as_ref() == request_input.as_str();
                if !draft_matches {
                    return;
                }
                match result {
                    Ok(items) => {
                        view.suggestions = items;
                        view.status = None;
                    }
                    Err(error) => view.status = Some(error.public_message().to_owned()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// When canceling the suggestion, it also cancels the service query and advances the generation level, preventing late results from re-filling the old target candidates.
    fn clear_suggestions(&mut self) {
        self.suggestion_request.cancel();
        self.suggestions.clear();
    }

    /// Fill the segments into the local draft using the right rail. In the right rail, use the Paste-only writer to enter the data in the current terminal, without submitting it back to the server.
    ///
    /// @author kongweiguang
    pub(super) fn fill_snippet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.compact_layout {
            self.fill_snippet_terminal(window, cx);
            return;
        }
        if self.snippet_saving
            || self.confirm_snippet_delete
            || self.pending_snippet_transition.is_some()
        {
            self.set_snippet_feedback(
                command_message(
                    "请先完成当前片段保存、删除或切换确认",
                    "Finish the pending snippet save, deletion, or transition first",
                ),
                cx,
            );
            return;
        }
        if !self.ensure_snippet_variables_valid(cx) {
            return;
        }
        let Some(mut rendered) = snippet_fill::render_selected_snippet_direct(self, cx) else {
            self.set_snippet_feedback(
                command_message("请先选择片段", "Select a snippet first"),
                cx,
            );
            return;
        };
        if rendered.command.trim().is_empty() {
            if rendered.sensitive {
                rendered.command.zeroize();
            }
            self.set_snippet_feedback(
                command_message("命令片段内容为空", "Snippet command is empty"),
                cx,
            );
            return;
        }

        self.clear_suggestions();
        self.command_input.update(cx, |input, cx| {
            input.set_value(rendered.command, window, cx)
        });
        self.record_command = !rendered.sensitive;
        if rendered.sensitive {
            self.status = Some(command_message(
                "敏感片段已填入命令草稿，不会写入历史",
                "Sensitive snippet added to the command draft; it will not be recorded",
            ));
        }
        if self.snippet_editor_open {
            self.close_snippet_editor_for_fill(cx);
        }
        self.select_section(CommandsSection::History, cx);
        if !self.snippet_editor_open {
            let focus_at_schedule = window.focused(cx);
            let commands_view = cx.entity();
            window.on_next_frame(move |window, app| {
                if window.has_active_prompt() || window.focused(app) != focus_at_schedule {
                    return;
                }
                commands_view.update(app, |view, cx| {
                    view.focus_command_draft(window, cx);
                });
            });
        }
        cx.notify();
    }
    /// Compatible with old-style caller IDs. The source must be queried precisely; it cannot be guessed based on the current pagination information.
    ///
    /// @author kongweiguang
    pub(super) fn open_snippet(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.open_snippet_by_id(id, window, cx);
    }

    /// Compact template parameters are synchronized with the main parameters. Entities with the same name retain their metadata and operating inputs. Invalid parameters are removed along with the template.
    ///
    /// @author kongweiguang
    fn sync_snippet_template_variables(
        &mut self,
        command: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let names = snippet_template_variable_names(command);
        if self
            .snippet_variables
            .iter()
            .map(|field| field.variable.name.as_str())
            .eq(names.iter().map(String::as_str))
        {
            return;
        }

        let mut existing = std::mem::take(&mut self.snippet_variables);
        let mut variables = Vec::with_capacity(names.len());
        for name in names {
            if let Some(index) = existing
                .iter()
                .position(|field| field.variable.name == name)
            {
                variables.push(existing.remove(index));
            } else {
                let id = self.allocate_snippet_variable_id();
                let variable = SnippetVariable {
                    name: name.clone(),
                    label: name,
                    description: String::new(),
                    kind: SnippetVariableKind::Text,
                    required: true,
                    default_value: None,
                    suggestions: Vec::new(),
                    validation: None,
                    render_strategy: SnippetVariableRenderStrategy::ShellArg,
                    sensitive: false,
                };
                variables.push(new_snippet_variable_input(id, variable, window, cx));
            }
        }

        self.selected_snippet_sensitive = variables.iter().any(|field| {
            field.variable.sensitive || field.variable.kind == SnippetVariableKind::Secret
        });
        self.snippet_variables = variables;
        cx.notify();
    }

    /// A new minimum security text variable has been added. The sensitive values can only remain within the running input, and cannot be set as default values or recommended values.
    ///
    /// @author kongweiguang
    pub(super) fn add_snippet_variable(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut index = self.snippet_variables.len() + 1;
        let existing = self
            .snippet_variables
            .iter()
            .map(|field| field.name.update(cx, |input, _| input.value().to_string()))
            .collect::<std::collections::HashSet<_>>();
        while existing.contains(&format!("variable_{index}")) {
            index += 1;
        }
        let name = format!("variable_{index}");
        let label = command_message(format!("变量 {index}"), format!("Variable {index}"));
        let variable_id = self.allocate_snippet_variable_id();
        self.snippet_variables.push(new_snippet_variable_input(
            variable_id,
            SnippetVariable {
                name: name.clone(),
                label: label.clone(),
                description: String::new(),
                kind: SnippetVariableKind::Text,
                required: false,
                default_value: None,
                suggestions: Vec::new(),
                validation: None,
                render_strategy: SnippetVariableRenderStrategy::ShellArg,
                sensitive: false,
            },
            window,
            cx,
        ));
        cx.notify();
    }

    /// The variable dropdown callback ensures that identity-related entries remain stable. Deleting or reloading the list does not cause any old events to be transferred to adjacent items.
    ///
    /// @author kongweiguang
    fn allocate_snippet_variable_id(&mut self) -> u64 {
        self.snippet_variable_id = self.snippet_variable_id.wrapping_add(1).max(1);
        self.snippet_variable_id
    }

    /// Deleting a variable will also remove its input states. Any unsaved drafts will not retain any sensitive information.
    pub(super) fn remove_snippet_variable(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.snippet_variables.len() {
            self.snippet_variables.remove(index);
            cx.notify();
        }
    }

    /// Explicitly switch between normal text and “Secret” mode. After converting to the sensitive mode, all persistent default settings will be cleared.
    ///
    /// @author kongweiguang
    pub(super) fn toggle_snippet_variable_sensitive(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((variable_id, next_kind)) = self.snippet_variables.get(index).map(|field| {
            (
                field.id,
                if field.variable.kind == SnippetVariableKind::Secret || field.variable.sensitive {
                    SnippetVariableKind::Text
                } else {
                    SnippetVariableKind::Secret
                },
            )
        }) else {
            return;
        };
        let kind_select = self.snippet_variables[index].kind_select.clone();
        self.set_snippet_variable_kind(variable_id, next_kind, window, cx);
        kind_select.update(cx, |select, cx| {
            select.set_selected_value(&next_kind, window, cx);
        });
    }

    /// The required status is used to define metadata. After the switch, any missing values will be re-checked, but no automatic values will be filled in automatically.
    pub(super) fn toggle_snippet_variable_required(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(field) = self.snippet_variables.get_mut(index) else {
            return;
        };
        field.variable.required = !field.variable.required;
        cx.notify();
    }

    /// Checkbox receipts are stored using stable variable IDs. After rearrangement or template synchronization, the old checkboxes cannot be moved to adjacent positions.
    ///
    /// @author kongweiguang
    pub(super) fn set_snippet_variable_required(
        &mut self,
        variable_id: u64,
        required: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(field) = self
            .snippet_variables
            .iter_mut()
            .find(|field| field.id == variable_id)
        else {
            return;
        };
        if field.variable.required == required {
            return;
        }
        field.variable.required = required;
        cx.notify();
    }

    /// Changing the type only updates the current draft version. It is recommended to clear any persistent default values, suggestions, and old sensitive values associated with those types.
    ///
    /// @author kongweiguang
    pub(super) fn set_snippet_variable_kind(
        &mut self,
        variable_id: u64,
        kind: SnippetVariableKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self
            .snippet_variables
            .iter()
            .position(|field| field.id == variable_id)
        else {
            return;
        };
        let (strategy_select, strategy, was_sensitive, runtime_input) = {
            let field = &mut self.snippet_variables[index];
            let was_sensitive =
                field.variable.sensitive || field.variable.kind == SnippetVariableKind::Secret;
            field.variable = transition_snippet_variable_kind(field.variable.clone(), kind);
            (
                field.render_strategy_select.clone(),
                field.variable.render_strategy,
                was_sensitive,
                field.input.clone(),
            )
        };
        if kind == SnippetVariableKind::Secret {
            let field = &mut self.snippet_variables[index];
            field
                .default_value
                .update(cx, |input, cx| input.set_value("", window, cx));
            field
                .suggestions
                .update(cx, |input, cx| input.set_value("", window, cx));
        } else if was_sensitive {
            runtime_input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        strategy_select.update(cx, |select, cx| {
            select.set_items(snippet_variable_render_strategy_options(kind), window, cx);
            select.set_selected_value(&strategy, window, cx);
        });
        cx.notify();
    }

    /// Defensive validation prevents the saving of types that are not supported as part of the original command interpolation.
    ///
    /// @author kongweiguang
    pub(super) fn set_snippet_variable_render_strategy(
        &mut self,
        variable_id: u64,
        strategy: SnippetVariableRenderStrategy,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self
            .snippet_variables
            .iter()
            .position(|field| field.id == variable_id)
        else {
            return;
        };
        let field = &mut self.snippet_variables[index];
        if !supports_validated_raw(field.variable.kind)
            && strategy == SnippetVariableRenderStrategy::ValidatedRaw
        {
            return;
        }
        field.variable.render_strategy = strategy;
        cx.notify();
    }

    /// Context binding now includes an editable option; for non-global items, a valid target ID must be provided before saving.
    ///
    /// @author kongweiguang
    pub(super) fn add_snippet_context_binding(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.snippet_context_bindings
            .push(new_context_binding_input(
                SnippetContextBinding {
                    kind: SnippetContextBindingKind::Workspace,
                    target_id: Some(String::new()),
                },
                window,
                cx,
            ));
        self.sync_snippet_editor_selects(window, cx);
        cx.notify();
    }

    /// Deleting a bound item does not affect other bindings. Allowing zero bindings means that the directory operates within its default range.
    ///
    /// @author kongweiguang
    pub(super) fn remove_snippet_context_binding(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index < self.snippet_context_bindings.len() {
            self.snippet_context_bindings.remove(index);
            self.sync_snippet_editor_selects(window, cx);
            cx.notify();
        }
    }

    /// When dealing with cyclic context types, the target text should be retained. Only after switching to Global mode can the meaningless targetId be cleared away.
    ///
    /// @author kongweiguang
    pub(super) fn cycle_snippet_context_binding(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(binding) = self.snippet_context_bindings.get_mut(index) else {
            return;
        };
        binding.binding.kind = match binding.binding.kind {
            SnippetContextBindingKind::Global => SnippetContextBindingKind::Workspace,
            SnippetContextBindingKind::Workspace => SnippetContextBindingKind::Host,
            SnippetContextBindingKind::Host => SnippetContextBindingKind::HostGroup,
            SnippetContextBindingKind::HostGroup => SnippetContextBindingKind::Global,
        };
        if binding.binding.kind == SnippetContextBindingKind::Global {
            binding.binding.target_id = None;
        }
        self.sync_snippet_editor_selects(window, cx);
        cx.notify();
    }

    /// Single-choice binding continues to use the main V2 method: After changing the type, only one item will be retained, and all previous target IDs will be cleared.
    ///
    /// @author kongweiguang
    pub(super) fn set_snippet_context_binding_selection(
        &mut self,
        kind: SnippetContextBindingKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current_kind = self
            .snippet_context_bindings
            .first()
            .map_or(SnippetContextBindingKind::Global, |binding| {
                binding.binding.kind
            });
        if current_kind == kind {
            return;
        }
        if let Some(binding) = self.snippet_context_bindings.first_mut() {
            binding.binding = SnippetContextBinding {
                kind,
                target_id: None,
            };
            binding
                .target_id
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.snippet_context_bindings.truncate(1);
        } else {
            self.snippet_context_bindings
                .push(new_context_binding_input(
                    SnippetContextBinding {
                        kind,
                        target_id: None,
                    },
                    window,
                    cx,
                ));
        }
        self.sync_snippet_editor_selects(window, cx);
        cx.notify();
    }

    /// All metadata selectors are merely view-owned projections. After directory loading or layout modifications, they are uniformly displayed in the draft mode.
    ///
    /// @author kongweiguang
    fn sync_snippet_editor_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let scope = SnippetEditorSelection::Scope(self.snippet_scope);
        if self.snippet_scope_select.read(cx).selected_value() != Some(&scope) {
            self.snippet_scope_select.update(cx, |select, cx| {
                select.set_selected_value(&scope, window, cx)
            });
        }
        let risk = SnippetEditorSelection::Risk(self.snippet_risk);
        if self.snippet_risk_select.read(cx).selected_value() != Some(&risk) {
            self.snippet_risk_select.update(cx, |select, cx| {
                select.set_selected_value(&risk, window, cx)
            });
        }
        let action = SnippetEditorSelection::DefaultAction(self.snippet_default_action);
        if self.snippet_default_action_select.read(cx).selected_value() != Some(&action) {
            self.snippet_default_action_select.update(cx, |select, cx| {
                select.set_selected_value(&action, window, cx)
            });
        }
        let kind = self
            .snippet_context_bindings
            .first()
            .map_or(SnippetContextBindingKind::Global, |binding| {
                binding.binding.kind
            });
        let context = SnippetEditorSelection::ContextBinding(kind);
        if self.snippet_context_select.read(cx).selected_value() != Some(&context) {
            self.snippet_context_select.update(cx, |select, cx| {
                select.set_selected_value(&context, window, cx)
            });
        }
    }

    /// Standardize the fields defined in the unified form, ensuring that the “dirty” flag is used for comparing the same value across different versions of the data storage mechanism.
    pub(super) fn collect_snippet_draft_values(
        &self,
        cx: &mut Context<Self>,
    ) -> Result<SnippetDraftValues, String> {
        let title = self
            .snippet_title
            .update(cx, |input, _| input.value().to_string())
            .trim()
            .to_owned();
        let command = self
            .snippet_command
            .update(cx, |input, _| input.text().to_string())
            .trim()
            .to_owned();
        let description = self.snippet_description.read(cx).value().to_string();
        let description = (!description.trim().is_empty()).then(|| description.trim().to_owned());
        let tags: Vec<String> = self
            .snippet_tags
            .update(cx, |input, _| input.value().to_string())
            .split([',', '，', '\n'])
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .map(str::to_owned)
            .fold(Vec::new(), |mut tags, tag| {
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
                tags
            });
        let sort_order_text = self.snippet_sort_order.read(cx).value().to_string();
        let sort_order = sort_order_text
            .trim()
            .parse::<i64>()
            .map_err(|_| command_message("排序必须是整数", "Sort order must be an integer"))?;
        if title.is_empty() {
            return Err(command_message(
                "片段标题不能为空",
                "Snippet title cannot be empty",
            ));
        }
        if command.is_empty() {
            return Err(command_message(
                "命令模板不能为空",
                "Snippet command cannot be empty",
            ));
        }
        if title.chars().count() > 80 || command.chars().count() > 8_000 {
            return Err(command_message(
                "标题最多 80 个字符，命令模板最多 8,000 个字符",
                "Title is limited to 80 characters and command template to 8,000",
            ));
        }
        if tags.len() > 12 || tags.iter().any(|tag| tag.chars().count() > 32) {
            return Err(command_message(
                "最多 12 个标签，每个标签最多 32 个字符",
                "Use at most 12 tags, each limited to 32 characters",
            ));
        }
        let variables = self
            .snippet_variables
            .iter()
            .map(|field| {
                let mut variable = field.variable.clone();
                variable.name = field
                    .name
                    .update(cx, |input, _| input.value().trim().to_owned());
                variable.label = field
                    .label
                    .update(cx, |input, _| input.value().trim().to_owned());
                variable.description = field.description.read(cx).value().to_string();
                let default_value = field.default_value.read(cx).value().to_string();
                variable.default_value = (!default_value.is_empty()).then_some(default_value);
                variable.suggestions = field
                    .suggestions
                    .update(cx, |input, _| input.value().to_string())
                    .split([',', '，', '\n'])
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .collect();
                let validation = field.validation.read(cx).value().to_string();
                variable.validation =
                    (!validation.trim().is_empty()).then(|| validation.trim().to_owned());
                if variable.sensitive || variable.kind == SnippetVariableKind::Secret {
                    variable.sensitive = true;
                    variable.kind = SnippetVariableKind::Secret;
                    variable.default_value = None;
                    variable.suggestions.clear();
                }
                variable
            })
            .collect();
        let mut context_bindings = Vec::with_capacity(self.snippet_context_bindings.len());
        for item in &self.snippet_context_bindings {
            let mut binding = item.binding.clone();
            let target_id = item
                .target_id
                .update(cx, |input, _| input.value().trim().to_owned());
            binding.target_id = if binding.kind == SnippetContextBindingKind::Global {
                None
            } else if target_id.is_empty() {
                return Err(command_message(
                    "工作区、主机和主机组绑定都需要目标 ID",
                    "Workspace, host, and host-group bindings need a target ID",
                ));
            } else {
                Some(target_id)
            };
            context_bindings.push(binding);
        }
        let category = self
            .snippet_category
            .update(cx, |input, _| input.value().trim().to_owned());
        Ok(SnippetDraftValues {
            title,
            command,
            description,
            tags,
            sort_order,
            scope: self.snippet_scope,
            category: (!category.is_empty()).then_some(category),
            risk: self.snippet_risk,
            default_action: self.snippet_default_action,
            variables,
            context_bindings,
        })
    }

    /// When there are credible command blocks, a typed intent is sent to read the frozen transcript. In cases where no source information exists, an empty segment is still created using the main method.
    ///
    /// @author kongweiguang
    pub(crate) fn new_snippet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.snippet_saving || self.confirm_snippet_delete {
            return;
        }
        if let Some(source) = self.snippet_command_source.clone() {
            self.snippet_command_request_generation = self
                .snippet_command_request_generation
                .wrapping_add(1)
                .max(1);
            let request_id = self.snippet_command_request_generation;
            self.pending_snippet_command_request = Some(request_id);
            self.status = Some(command_message(
                "正在读取当前命令块…",
                "Reading the current command block…",
            ));
            cx.emit(SnippetCurrentCommandRequested { request_id, source });
            cx.notify();
            return;
        }
        self.cancel_pending_snippet_command_request(cx);
        self.request_new_snippet(None, window, cx);
    }

    /// First, execute the command to freeze the new segment. Then, continue using the save/cancel gate mechanism to avoid overwriting the current draft when switching panes or canceling operations.
    ///
    /// @author kongweiguang
    fn request_new_snippet(
        &mut self,
        command: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_pending_snippet_command_request(cx);
        if self.snippet_saving || self.confirm_snippet_delete {
            return;
        }
        snippet_browser::cancel_snippet_copy(self);
        if self.snippet_is_new && self.selected_snippet.is_none() && command.is_none() {
            self.set_snippet_editor_open(true, cx);
            self.show_compact_detail(CommandsSection::Snippets, cx);
            return;
        }
        self.show_compact_detail(CommandsSection::Snippets, cx);
        let transition = command.map_or(EditorTransition::New, EditorTransition::NewFromCommand);
        if self.snippet_draft_is_dirty(cx) {
            self.pending_snippet_transition = Some(transition);
            self.set_snippet_editor_open(true, cx);
            self.status = Some(command_message(
                "片段草稿尚未保存，请选择保存、丢弃或取消切换",
                "The snippet draft has unsaved changes. Save, discard, or cancel the switch",
            ));
            cx.notify();
            return;
        }
        self.apply_snippet_transition(transition, window, cx);
    }

    /// The status is only reset after the transition decision is confirmed, and only the command
    /// snapshot for that transition freeze is filled in. The compact method also requires explicit
    /// parameter derivation, as set_value does not trigger a Change. Both the wide workspace and
    /// the right rail use the same default baseline (category="", sort_order="0", risk=Unknown) to
    /// avoid disrupting the clean state of newly created drafts when moving panels between hosts.
    ///
    /// @author kongweiguang
    fn install_new_snippet(
        &mut self,
        command: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.snippet_new_from_command = command
            .as_deref()
            .is_some_and(|command| !command.trim().is_empty());
        self.snippet_generation = self.snippet_generation.wrapping_add(1).max(1);
        self.snippet_inline_preview = snippet_browser::SnippetInlinePreview::Collapsed;
        self.snippet_validation_attempted = false;
        self.snippet_editor_status = None;
        self.selected_snippet = None;
        self.configuration_conflict = None;
        self.selected_snippet_sensitive = false;
        self.snippet_variables.clear();
        self.snippet_context_bindings.clear();
        self.snippet_context_bindings
            .push(new_context_binding_input(
                SnippetContextBinding {
                    kind: SnippetContextBindingKind::Global,
                    target_id: None,
                },
                window,
                cx,
            ));
        self.snippet_is_new = true;
        self.set_snippet_editor_open(true, cx);
        self.snippet_scope = SnippetScope::Any;
        self.snippet_risk = SnippetRisk::Unknown;
        self.snippet_default_action = SnippetDefaultAction::Insert;
        self.sync_snippet_editor_selects(window, cx);
        self.snippet_description
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.snippet_tags
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.snippet_category
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.snippet_sort_order
            .update(cx, |input, cx| input.set_value("0", window, cx));
        self.snippet_title
            .update(cx, |input, cx| input.set_value("", window, cx));
        let command = command.unwrap_or_default();
        self.snippet_command
            .update(cx, |input, cx| input.set_value(command.clone(), window, cx));
        if self.compact_layout {
            self.sync_snippet_template_variables(&command, window, cx);
        }
        cx.notify();
    }

    /// Continued switching between temporarily stored segments; the deletion action becomes a second round of explicit confirmation after the saved revisions are restored.
    pub(super) fn discard_snippet_transition(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(transition) = self.pending_snippet_transition.take() else {
            return;
        };
        match transition {
            EditorTransition::New => self.install_new_snippet(None, window, cx),
            EditorTransition::NewFromCommand(command) => {
                self.install_new_snippet(Some(command), window, cx)
            }
            EditorTransition::Open(id) => self.open_snippet_by_id(id, window, cx),
            EditorTransition::OpenKey(key) => self.load_snippet_key(key, true, false, window, cx),
            EditorTransition::PreviewKey(key) => {
                self.set_snippet_editor_open(false, cx);
                self.snippet_inline_preview =
                    snippet_browser::SnippetInlinePreview::Loading(key.clone());
                self.load_snippet_key(key, false, true, window, cx);
            }
            EditorTransition::Delete => {
                if let Some(saved) = self
                    .selected_snippet
                    .clone()
                    .filter(|saved| saved.revision.is_some())
                {
                    self.install_snippet(saved, window, cx);
                    self.confirm_snippet_delete = true;
                    self.snippet_editor_status = None;
                }
                cx.notify();
            }
        }
    }

    /// When the transition is canceled, only the intent is cleared. The currently defined variables, revision, and runtime variable inputs remain intact.
    pub(super) fn cancel_snippet_transition(&mut self, cx: &mut Context<Self>) {
        self.pending_snippet_transition = None;
        self.snippet_editor_status = None;
        cx.notify();
    }

    /// Proceed with the intended action after saving/discarding the changes. The deletion process requires further confirmation through a separate button, and it can only be performed on user segments that have revisions.
    fn apply_snippet_transition(
        &mut self,
        transition: EditorTransition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match transition {
            EditorTransition::New => self.install_new_snippet(None, window, cx),
            EditorTransition::NewFromCommand(command) => {
                self.install_new_snippet(Some(command), window, cx)
            }
            EditorTransition::Open(id) => self.open_snippet_by_id(id, window, cx),
            EditorTransition::OpenKey(key) => self.load_snippet_key(key, true, false, window, cx),
            EditorTransition::PreviewKey(key) => {
                self.set_snippet_editor_open(false, cx);
                self.snippet_inline_preview =
                    snippet_browser::SnippetInlinePreview::Loading(key.clone());
                self.load_snippet_key(key, false, true, window, cx);
            }
            EditorTransition::Delete => {
                if self
                    .selected_snippet
                    .as_ref()
                    .is_some_and(|saved| saved.revision.is_some())
                {
                    self.confirm_snippet_delete = true;
                    self.snippet_editor_status = None;
                } else {
                    self.set_snippet_feedback(
                        command_message(
                            "仅支持删除已保存的用户片段",
                            "Only saved user snippets can be deleted",
                        ),
                        cx,
                    );
                }
                cx.notify();
            }
        }
    }

    /// Save the segment based on the revision in which it was opened. Any conflicts will be stored as local drafts, and a prompt will be displayed to reload the data.
    pub(super) fn save_snippet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.snippet_saving || self.confirm_snippet_delete {
            return;
        }
        let values = match self.collect_snippet_draft_values(cx) {
            Ok(values) => values,
            Err(message) => {
                self.set_snippet_feedback(message, cx);
                return;
            }
        };
        let existing = self.selected_snippet.clone();
        if existing
            .as_ref()
            .is_some_and(|saved| saved.revision.is_none())
        {
            self.set_snippet_feedback(
                command_message(
                    "内置片段只读，不能保存覆盖",
                    "Built-in snippets are read-only",
                ),
                cx,
            );
            return;
        }
        let (definition, revision) = match existing {
            Some(current) => {
                let mut definition = current.definition;
                definition.title = values.title;
                definition.command = values.command;
                definition.description = values.description;
                definition.tags = values.tags;
                definition.sort_order = values.sort_order;
                definition.scope = values.scope;
                definition.category = values.category;
                definition.risk = values.risk;
                definition.default_action = values.default_action;
                definition.variables = values.variables;
                definition.context_bindings = values.context_bindings;
                (definition, current.revision)
            }
            None => (
                SnippetDefinition {
                    id: self.commands.new_definition_id(),
                    title: values.title,
                    command: values.command,
                    description: values.description,
                    tags: values.tags,
                    sort_order: values.sort_order,
                    scope: values.scope,
                    category: values.category,
                    risk: values.risk,
                    default_action: values.default_action,
                    variables: values.variables,
                    context_bindings: values.context_bindings,
                    derived_from: None,
                },
                None,
            ),
        };
        let service = self.commands.clone();
        let executor = self.executor.clone();
        self.snippet_generation = self.snippet_generation.wrapping_add(1).max(1);
        let generation = self.snippet_generation;
        self.snippet_saving = true;
        self.snippet_editor_status = None;
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    let saved = service.save_snippet_versioned(definition, revision).await?;
                    if cancellation.is_cancelled() {
                        return Err(cancelled_error(
                            "命令片段保存已取消",
                            "Snippet save was cancelled",
                        ));
                    }
                    Ok(saved)
                })
                .await;
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |view, cx| {
                    view.finish_snippet_save(generation, result, window, cx);
                });
            });
        })
        .detach();
    }

    /// Accept the saved definitions and revert to the versioned draft. Also, reconfigure the
    /// variable inputs without resetting them to their default values. After saving, keep quiet. If
    /// there are any changes in the directory contents, explicitly reload the relevant segments.
    fn finish_snippet_save(
        &mut self,
        generation: u64,
        result: Result<VersionedCommandDefinition<SnippetDefinition>, AppError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_generation != generation {
            return;
        }
        self.snippet_saving = false;
        match result {
            Ok(saved) => {
                self.install_snippet(saved, window, cx);
                self.snippet_is_new = false;
                self.snippet_editor_status = None;
                self.reload_panel(PanelReload::Session, cx);
                self.refresh_snippet_page(cx);
                if let Some(transition) = self.pending_snippet_transition.take() {
                    self.apply_snippet_transition(transition, window, cx);
                }
            }
            Err(error) => self.set_snippet_feedback(error.public_message().to_owned(), cx),
        }
        cx.notify();
    }

    /// When deleting, use the revision value for CAS checks. Built-in items or draft documents that have not been saved do not have versioning capabilities; thus, they cannot be moved to the deletion confirmation stage.
    ///
    /// @author kongweiguang
    pub(super) fn delete_snippet(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.snippet_saving || self.confirm_snippet_delete {
            return;
        }
        if !self
            .selected_snippet
            .as_ref()
            .is_some_and(|saved| saved.revision.is_some())
        {
            self.set_snippet_feedback(
                command_message(
                    "仅支持删除已保存的用户片段",
                    "Only saved user snippets can be deleted",
                ),
                cx,
            );
            return;
        }
        if self.snippet_draft_is_dirty(cx) {
            self.pending_snippet_transition = Some(EditorTransition::Delete);
            self.snippet_editor_status = None;
            cx.notify();
            return;
        }
        self.confirm_snippet_delete = true;
        self.snippet_editor_status = None;
        cx.notify();
    }

    /// Only after the user confirms again and chooses to delete it will the CAS be called to remove
    /// the port. After deletion, close the popover and clear all form inputs to prevent leaving
    /// behind zombie forms or accidentally triggering dirty document protection for deleted
    /// segments.
    ///
    /// @author kongweiguang
    pub(super) fn confirm_delete_snippet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.confirm_snippet_delete || self.snippet_saving {
            return;
        }
        let Some(current) = self.selected_snippet.clone() else {
            self.confirm_snippet_delete = false;
            self.set_snippet_feedback(
                command_message("请选择可编辑的用户片段", "Select an editable user snippet"),
                cx,
            );
            return;
        };
        let Some(revision) = current.revision else {
            self.confirm_snippet_delete = false;
            self.set_snippet_feedback(
                command_message(
                    "片段缺少 revision，已阻止不安全删除",
                    "Snippet has no revision; unsafe deletion was blocked",
                ),
                cx,
            );
            return;
        };
        let service = self.commands.clone();
        let executor = self.executor.clone();
        let id = current.definition.id;
        let generation = self.snippet_generation.wrapping_add(1).max(1);
        self.snippet_generation = generation;
        self.snippet_saving = true;
        self.snippet_editor_status = None;
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    let removed = service.delete_snippet_versioned(id, revision).await?;
                    if cancellation.is_cancelled() {
                        return Err(cancelled_error(
                            "命令片段删除已取消",
                            "Snippet deletion was cancelled",
                        ));
                    }
                    Ok(removed)
                })
                .await;
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |view, cx| {
                    if view.snippet_generation != generation {
                        return;
                    }
                    view.snippet_saving = false;
                    view.confirm_snippet_delete = false;
                    match result {
                        Ok(true) => {
                            view.reset_snippet_editor_draft(window, cx);
                            view.reload_panel(PanelReload::Session, cx);
                            // Deleting a segment will change the contents of the directory. The entire page must be reread, as there are no more fragment pages available. It’s necessary to reread the entire page explicitly.
                            view.refresh_snippet_page(cx);
                        }
                        Ok(false) => {
                            view.reset_snippet_editor_draft(window, cx);
                            view.status =
                                Some(command_message("片段已不存在", "Snippet no longer exists"));
                            // Both the directory structure and detailed information should be marked as “no longer exist”. Keeping these invalid details available allows for continued operations such as filling/copying data.
                            view.refresh_snippet_page(cx);
                        }
                        Err(error) => {
                            view.set_snippet_feedback(error.public_message().to_owned(), cx);
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// After the deletion is completed, the editing modal window should be completely closed. All
    /// associated InputState/TextareaState drafts should also be reset to a clean, empty state.
    /// This helps prevent any remaining text from being misinterpreted as corrupted work.
    ///
    /// @author kongweiguang
    pub(super) fn reset_snippet_editor_draft(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.snippet_inline_preview = snippet_browser::SnippetInlinePreview::Collapsed;
        self.selected_snippet = None;
        self.selected_snippet_sensitive = false;
        self.snippet_variables.clear();
        self.snippet_context_bindings.clear();
        self.snippet_is_new = false;
        self.snippet_new_from_command = false;
        self.confirm_snippet_delete = false;
        self.pending_snippet_transition = None;
        self.configuration_conflict = None;
        self.snippet_validation_attempted = false;
        self.snippet_editor_status = None;
        self.snippet_scope = SnippetScope::Any;
        self.snippet_risk = SnippetRisk::Unknown;
        self.snippet_default_action = SnippetDefaultAction::Insert;
        self.snippet_title
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.snippet_command
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.snippet_description
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.snippet_tags
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.snippet_category
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.snippet_sort_order
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.sync_snippet_editor_selects(window, cx);
        if self.compact_detail == Some(CommandsSection::Snippets) {
            self.compact_detail = None;
        }
        self.set_snippet_editor_open(false, cx);
    }

    /// When the user cancels the second deletion confirmation, the form and the original revision will be retained, allowing further saving later.
    pub(super) fn cancel_snippet_delete(&mut self, cx: &mut Context<Self>) {
        self.confirm_snippet_delete = false;
        self.snippet_editor_status = None;
        cx.notify();
    }

    /// Only save snapshots that match the edited draft; unknown acknowledgments must be verified by the user on the original terminal and cannot be overwritten by a new round of updates.
    /// @author kongweiguang
    pub(super) fn run_workflow(&mut self, cx: &mut Context<Self>) {
        if self
            .workflow_unknown_review
            .as_ref()
            .is_some_and(WorkflowUnknownReview::blocks_new_run)
        {
            self.status = Some(command_message(
                "请先检查未知结果对应的原终端，并明确结束本次核对",
                "Inspect the original terminal for the unknown result and explicitly finish its review first",
            ));
            cx.notify();
            return;
        }
        let Some(binding) = self.ui_session_binding.clone() else {
            self.status = Some(command_message(
                "当前终端尚无已确认的 UI 会话绑定，请重新选择目标终端",
                "The terminal has no verified UI session binding; select the target terminal again",
            ));
            cx.notify();
            return;
        };
        if self.session_id.as_ref() != Some(&binding.session_id) {
            self.status = Some(command_message(
                "工作流目标绑定已过期，请重新选择终端",
                "Workflow target binding is stale; select the terminal again",
            ));
            cx.notify();
            return;
        }
        if self.workflow_editor_locked() {
            self.status = Some(command_message(
                "当前工作流仍在运行或等待确认，请先完成当前运行",
                "The current workflow is running or awaiting confirmation; finish it first",
            ));
            cx.notify();
            return;
        }
        if !self.workflow_draft_matches_saved(cx) {
            self.status = Some(command_message(
                "工作流定义有未保存修改，请先保存再运行",
                "Workflow has unsaved changes; save it before running",
            ));
            cx.notify();
            return;
        }
        let Some(workflow) = self
            .selected_workflow
            .as_ref()
            .map(|item| item.definition.clone())
        else {
            self.status = Some(command_message(
                "请先打开一个工作流",
                "Open a workflow first",
            ));
            cx.notify();
            return;
        };
        let run = match self.commands.start_workflow_run(&workflow) {
            Ok(run) => run,
            Err(error) => {
                self.status = Some(error.public_message().to_owned());
                cx.notify();
                return;
            }
        };
        self.workflow_attempts.clear();
        self.workflow_progress = None;
        self.workflow_run = Some(run);
        self.workflow_binding = Some(binding);
        self.workflow_session_info = self.session_info.clone();
        self.workflow_control = Some(WorkflowExecutionControl::new());
        self.execute_workflow_run(false, cx);
    }

    /// The user will only release the newly activated gate after checking the original terminal corresponding to the unknown result; no changes should be made to the old receipt or the terminal command should not be initiated.
    ///
    /// @author kongweiguang
    pub(super) fn acknowledge_workflow_unknown_review(&mut self, cx: &mut Context<Self>) {
        let acknowledged = self
            .workflow_unknown_review
            .as_mut()
            .is_some_and(WorkflowUnknownReview::acknowledge);
        if acknowledged {
            self.status = Some(command_message(
                "已核对原终端；未知结果仍保留为未知，现在可以启动新的运行",
                "The original terminal was reviewed; the prior result remains unknown and a new run is now allowed",
            ));
            cx.notify();
        }
    }

    /// Only the steps that require confirmation for the same UI binding can continue. When the target generation changes, only the old operation is canceled.
    pub(super) fn confirm_workflow_step(&mut self, cx: &mut Context<Self>) {
        if self
            .workflow_run
            .as_ref()
            .is_none_or(|run| run.state() != WorkflowRunState::AwaitingConfirmation)
        {
            self.status = Some(command_message(
                "当前工作流没有等待确认的步骤",
                "No workflow step is waiting for confirmation",
            ));
            cx.notify();
            return;
        }
        if !self.workflow_binding_is_current() {
            self.cancel_workflow(cx);
            self.status = Some(command_message(
                "审批目标已切换，已取消旧工作流；请在当前终端重新启动",
                "The approved target changed. The old workflow was cancelled; start it again on the current terminal",
            ));
            cx.notify();
            return;
        }
        self.execute_workflow_run(true, cx);
    }

    /// Only those failures that are explicitly reported in the current UI interface can be retried by the user. Unknown results and definitions that are still being edited cannot be automatically replayed.
    /// @author kongweiguang
    pub(super) fn retry_workflow_step(&mut self, cx: &mut Context<Self>) {
        if self.workflow_editor_locked() {
            self.status = Some(command_message(
                "请先完成当前工作流编辑操作",
                "Finish the current workflow editor operation first",
            ));
            cx.notify();
            return;
        }
        if !self.workflow_binding_is_current() {
            self.status = Some(command_message(
                "工作流目标已变化，请在当前终端重新启动，而不要重试旧目标",
                "The workflow target changed; start it again on the current terminal instead of retrying the old target",
            ));
            cx.notify();
            return;
        }
        let Some(mut run) = self.workflow_run.clone() else {
            self.status = Some(command_message(
                "当前没有可重试的工作流运行",
                "There is no workflow step available to retry",
            ));
            cx.notify();
            return;
        };
        if let Err(error) = self.commands.retry_workflow_step(&mut run) {
            self.status = Some(error.public_message().to_owned());
            cx.notify();
            return;
        }
        self.workflow_run = Some(run);
        self.workflow_control = Some(WorkflowExecutionControl::new());
        self.execute_workflow_run(true, cx);
    }

    /// Cancel the waiting for actual receipt during operation; only after confirming that there are no active leases, and after clearing the old projections, will the local cancellation status be displayed.
    /// @author kongweiguang
    pub(super) fn cancel_workflow(&mut self, cx: &mut Context<Self>) {
        if self.workflow_running {
            let Some(control) = self.workflow_control.as_ref() else {
                return;
            };
            control.cancel();
            self.status = Some(command_message(
                "正在取消当前步骤并确认终端结果…",
                "Cancelling the current step and waiting for the terminal result…",
            ));
            cx.notify();
            return;
        }
        if self.workflow_saving
            || self.workflow_loading
            || self.workflow_deleting
            || self.pending_workflow_transition.is_some()
            || self.confirm_workflow_delete
        {
            self.status = Some(command_message(
                "工作流编辑操作尚未结束，未启动终端命令",
                "A workflow editor operation is still active; no terminal command was started",
            ));
            cx.notify();
            return;
        }

        let Some(run) = self
            .workflow_run
            .as_mut()
            .filter(|run| run.state() == WorkflowRunState::AwaitingConfirmation)
        else {
            return;
        };
        match run.cancel() {
            Ok(()) => {
                self.workflow_control = None;
                self.workflow_progress = None;
                self.status = Some(command_message(
                    "等待确认的工作流步骤已取消",
                    "The workflow step awaiting confirmation was cancelled",
                ));
            }
            Err(error) => {
                self.status = Some(format!(
                    "{}: {error:?}",
                    command_message("无法取消工作流", "Could not cancel workflow",)
                ))
            }
        }
        cx.notify();
    }

    /// The entire use case is executed by the tracked executor. Discarding the GPUI waiter will
    /// send a cancel token to the executor. The execution target is determined based on the
    /// captured UI bindings. The application subscription mechanism is responsible for merging
    /// progress information and real receipts. The UI does not rely on Tokio.
    /// @author kongweiguang
    fn execute_workflow_run(&mut self, confirmed: bool, cx: &mut Context<Self>) {
        let (Some(binding), Some(saved), Some(run)) = (
            self.workflow_binding.clone(),
            self.selected_workflow.clone(),
            self.workflow_run.clone(),
        ) else {
            self.status = Some(command_message(
                "工作流需要明确的活动终端和已保存定义",
                "A workflow needs an explicit active terminal and a saved definition",
            ));
            cx.notify();
            return;
        };
        if self.session_id.as_ref() != Some(&binding.session_id)
            || self.ui_session_binding.as_ref() != Some(&binding)
        {
            self.status = Some(command_message(
                "工作流目标绑定已过期，未发送命令",
                "The workflow target binding expired; no command was sent",
            ));
            if let Some(run) = self.workflow_run.as_mut()
                && run.state() == WorkflowRunState::AwaitingConfirmation
            {
                let _ = run.cancel();
                self.workflow_progress = None;
            }
            self.workflow_control = None;
            cx.notify();
            return;
        }
        if self.workflow_running {
            self.status = Some(command_message(
                "当前工作流仍在执行",
                "A workflow is already running",
            ));
            cx.notify();
            return;
        }
        let control = self
            .workflow_control
            .clone()
            .filter(|control| !control.is_cancelled())
            .unwrap_or_default();
        self.workflow_control = Some(control.clone());
        self.workflow_generation = self.workflow_generation.wrapping_add(1).max(1);
        let generation = self.workflow_generation;
        let service = self.commands.clone();
        let executor = self.executor.clone();
        let run_id = run.id().to_owned();
        let initial_progress = self
            .workflow_progress
            .clone()
            .filter(|progress| progress.run_id == run_id);
        let (progress_sender, mut progress_receiver) =
            WorkflowProgressPublisher::channel(initial_progress);
        self.workflow_running = true;
        self.status = Some(command_message("正在执行工作流…", "Running workflow…"));
        cx.spawn(async move |this, cx| {
            let execution = executor.run(move |cancel| async move {
                service
                    .execute_workflow_with_progress(
                        WorkflowExecutionRequest {
                            workflow: saved.definition,
                            expected_ui_binding: binding,
                            run,
                            confirmed_current_step: confirmed,
                        },
                        control,
                        cancel,
                        progress_sender,
                    )
                    .await
            });
            let mut execution = std::pin::pin!(execution);
            loop {
                match progress_receiver.next(execution.as_mut()).await {
                    WorkflowProgressEvent::Progress(progress) => {
                        let _ = this.update(cx, |view, cx| {
                            view.apply_workflow_progress(generation, &run_id, progress, cx)
                        });
                    }
                    WorkflowProgressEvent::Finished { result, progress } => {
                        if let Some(progress) = progress {
                            let _ = this.update(cx, |view, cx| {
                                view.apply_workflow_progress(generation, &run_id, progress, cx)
                            });
                        }
                        let _ = this.update(cx, |view, cx| {
                            view.finish_workflow_run(generation, &run_id, result, cx)
                        });
                        break;
                    }
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// Only the latest complete snapshot currently in use is accepted. Updates from older generations or earlier runs cannot overwrite new operations.
    /// @author kongweiguang
    fn apply_workflow_progress(
        &mut self,
        generation: u64,
        expected_run_id: &str,
        progress: WorkflowRunProgress,
        cx: &mut Context<Self>,
    ) {
        if generation != self.workflow_generation
            || progress.run_id != expected_run_id
            || self.workflow_run.as_ref().is_none_or(|run| {
                self.workflow_binding.as_ref().is_none_or(|binding| {
                    !workflow_progress_matches_run(
                        &progress,
                        run,
                        &binding.session_id,
                        self.workflow_progress.as_ref(),
                    )
                })
            })
            || self
                .selected_workflow
                .as_ref()
                .is_none_or(|workflow| workflow.definition.id != progress.workflow_id)
        {
            return;
        }
        let cancellation_pending = self.workflow_running
            && self
                .workflow_control
                .as_ref()
                .is_some_and(WorkflowExecutionControl::is_cancelled);
        self.status = Some(workflow_progress_display_status(
            &progress,
            cancellation_pending,
        ));
        self.workflow_progress = Some(progress);
        cx.notify();
    }

    /// Only receipts for the current generation and run_id are accepted; unknown receipts are kept separately with an identity summary, and the original terminal is required to verify them.
    ///
    /// @author kongweiguang
    fn finish_workflow_run(
        &mut self,
        generation: u64,
        expected_run_id: &str,
        result: Result<WorkflowExecution, AppError>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.workflow_generation
            || self
                .workflow_run
                .as_ref()
                .is_none_or(|run| run.id() != expected_run_id)
        {
            return;
        }
        self.workflow_running = false;
        match result {
            Ok(mut execution) => {
                if let Some(review) = workflow_unknown_review_snapshot(
                    &execution.run,
                    self.workflow_progress.as_ref(),
                    self.workflow_session_info.as_ref(),
                ) {
                    self.workflow_unknown_review = Some(review);
                }
                let target_changed_while_waiting = execution.run.state()
                    == WorkflowRunState::AwaitingConfirmation
                    && !self.workflow_binding_is_current();
                let cancelled_while_waiting = execution.run.state()
                    == WorkflowRunState::AwaitingConfirmation
                    && self
                        .workflow_control
                        .as_ref()
                        .is_some_and(WorkflowExecutionControl::is_cancelled);
                let progress_status = self
                    .workflow_progress
                    .as_ref()
                    .filter(|progress| progress.run_id == execution.run.id())
                    .map(workflow_progress_status);
                if target_changed_while_waiting || cancelled_while_waiting {
                    let _ = execution.run.cancel();
                    self.workflow_progress = None;
                }
                let state = execution.run.state();
                self.workflow_run = Some(execution.run);
                self.workflow_attempts.extend(execution.steps);
                self.status = Some(if target_changed_while_waiting {
                    command_message(
                        "目标终端已切换，待确认步骤已取消",
                        "The terminal target changed; the step awaiting confirmation was cancelled",
                    )
                } else if cancelled_while_waiting {
                    command_message(
                        "等待确认的工作流步骤已取消",
                        "The workflow step awaiting confirmation was cancelled",
                    )
                } else if let Some(progress_status) = progress_status {
                    progress_status
                } else {
                    match state {
                        WorkflowRunState::Ready => {
                            command_message("工作流已就绪", "Workflow is ready")
                        }
                        WorkflowRunState::Running => {
                            command_message("工作流步骤已返回", "Workflow step returned")
                        }
                        WorkflowRunState::AwaitingConfirmation => command_message(
                            "下一步需要显式确认",
                            "The next step needs confirmation",
                        ),
                        WorkflowRunState::Completed => {
                            command_message("工作流已完成", "Workflow completed")
                        }
                        WorkflowRunState::Failed => command_message(
                            "工作流失败；未知结果不能自动重试",
                            "Workflow failed; an unknown result cannot be retried automatically",
                        ),
                        WorkflowRunState::Cancelled => command_message(
                            "工作流已取消，保留已完成步骤",
                            "Workflow cancelled; completed steps were retained",
                        ),
                    }
                });
                if !matches!(state, WorkflowRunState::AwaitingConfirmation) {
                    self.workflow_control = None;
                }
                self.reload_history(cx);
            }
            Err(error) => {
                self.workflow_control = None;
                let last_progress = self.workflow_progress.take();
                if let Some(run) = self.workflow_run.as_mut()
                    && run.state() == WorkflowRunState::Running
                {
                    let _ = run.mark_current_step_unknown();
                }
                if let Some(run) = self.workflow_run.as_ref()
                    && let Some(review) = workflow_unknown_review_snapshot(
                        run,
                        last_progress.as_ref(),
                        self.workflow_session_info.as_ref(),
                    )
                {
                    self.workflow_unknown_review = Some(review);
                }
                self.status = Some(error.public_message().to_owned());
            }
        }
        cx.notify();
    }

    /// Generate risk previews based on the defined target list; multiple split panes, remote or disruptive broadcasts are displayed before execution to provide confirmation reasons.
    ///
    /// @author kongweiguang
    pub(super) fn prepare_broadcast(&mut self, cx: &mut Context<Self>) {
        if self.send_operation.active.is_some() {
            self.status = Some(command_message(
                "当前已有命令发送，广播预览暂不可用",
                "A command send is already active; broadcast preview is unavailable",
            ));
            cx.notify();
            return;
        }
        let command = self.command_input.read(cx).value().to_string();
        let targets = self
            .ui_sessions
            .iter()
            .filter_map(broadcast_target)
            .collect::<Vec<_>>();
        let bindings = self
            .ui_sessions
            .iter()
            .filter_map(broadcast_binding)
            .collect::<Vec<_>>();
        let analysis = BroadcastAnalysis::analyze(&command, targets.clone());
        if !analysis.is_sendable() || targets.len() != bindings.len() {
            self.status = Some(command_message(
                "没有可广播的运行中分屏，或命令为空",
                "No running panes are available to broadcast to, or the command is empty",
            ));
            cx.notify();
            return;
        }
        self.pending_broadcast = Some((command, targets, bindings));
        if analysis.requires_confirmation {
            self.status = Some(command_message(
                format!("广播需要确认：{}", analysis.reasons.join("；")),
                format!(
                    "Broadcast needs confirmation: {}",
                    analysis.reasons.join("; ")
                ),
            ));
        } else {
            self.execute_broadcast(true, cx);
        }
        cx.notify();
    }

    /// Broadcast the precise session collection in the risk preview; the target is verified again. Some results will be retained after the user cancels the operation.
    ///
    /// @author kongweiguang
    pub(super) fn execute_broadcast(&mut self, confirmed: bool, cx: &mut Context<Self>) {
        if self.send_operation.active.is_some() {
            self.status = Some(command_message(
                "当前已有发送操作，广播尚未开始；确认内容仍保留",
                "Another send is active; the broadcast has not started and its confirmation is preserved",
            ));
            cx.notify();
            return;
        }
        let Some((command, targets, bindings)) = self.pending_broadcast.take() else {
            return;
        };
        let Some(send_operation_token) = self.send_operation.begin(SendOperationKind::Broadcast)
        else {
            self.pending_broadcast = Some((command, targets, bindings));
            return;
        };
        let service = self.commands.clone();
        let executor = self.executor.clone();
        let user_cancellation = CancellationToken::new();
        self.broadcast_control = Some(user_cancellation.clone());
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |shutdown| async move {
                    service
                        .broadcast_with_cancellation(
                            command,
                            targets,
                            bindings,
                            confirmed,
                            user_cancellation,
                            shutdown,
                        )
                        .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.send_operation.finish(send_operation_token) {
                    return;
                }
                view.broadcast_control = None;
                match result {
                    Ok(result) => view.finish_broadcast(result, cx),
                    Err(error) => view.status = Some(error.public_message().to_owned()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Cancel will only stop the current broadcast task and those targets that have not been processed yet. The caller will wait for the return of the use case before clearing the status.
    pub(super) fn cancel_broadcast(&mut self, cx: &mut Context<Self>) {
        let Some(control) = self.broadcast_control.as_ref() else {
            return;
        };
        control.cancel();
        self.status = Some(command_message(
            "正在停止广播；当前终端写入返回后将取消剩余目标",
            "Stopping broadcast; remaining targets will be cancelled after the current terminal write returns",
        ));
        cx.notify();
    }

    /// Summarize the results of each task individually, without masking some failures as complete successes.
    fn finish_broadcast(&mut self, result: BroadcastExecutionResult, cx: &mut Context<Self>) {
        let delivered = result.deliveries.iter().filter(|item| item.sent).count();
        let cancelled = result
            .deliveries
            .iter()
            .filter(|item| item.cancelled)
            .count();
        let failed = result
            .deliveries
            .iter()
            .filter(|item| item.attempted && !item.sent && !item.cancelled)
            .count();
        let history_failures = result
            .deliveries
            .iter()
            .filter(|item| item.history_error_code.is_some())
            .count();
        self.status = Some(command_message(
            format!(
                "广播结束：{delivered} 个已发送，{failed} 个失败，{cancelled} 个已取消；{history_failures} 条历史未写入，退出状态未跟踪"
            ),
            format!(
                "Broadcast finished: {delivered} sent, {failed} failed, {cancelled} cancelled; {history_failures} history entries were not saved, exit status is not tracked"
            ),
        ));
        self.broadcast_control = None;
        self.pending_broadcast = None;
        self.reload_history(cx);
    }

    /// Create versioned fragment forms, with default values only applicable during the current draft editing phase.
    ///
    /// @author kongweiguang
    pub(super) fn install_snippet(
        &mut self,
        saved: VersionedCommandDefinition<SnippetDefinition>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let installed_key = SnippetPreferenceKey {
            origin: if saved.revision.is_some() {
                SnippetCatalogOrigin::User
            } else {
                SnippetCatalogOrigin::Builtin
            },
            snippet_id: saved.definition.id.clone(),
        };
        self.snippet_inline_preview
            .reconcile_loaded_key(&installed_key);
        let identity_changed = match self.selected_snippet.as_ref() {
            Some(current) => {
                current.definition.id != saved.definition.id
                    || current.revision.is_some() != saved.revision.is_some()
            }
            None => true,
        };
        if identity_changed {
            snippet_browser::cancel_snippet_copy(self);
        }
        let definition = &saved.definition;
        self.snippet_title.update(cx, |input, cx| {
            input.set_value(definition.title.clone(), window, cx)
        });
        self.snippet_command.update(cx, |input, cx| {
            input.set_value(definition.command.clone(), window, cx)
        });
        self.snippet_description.update(cx, |input, cx| {
            input.set_value(
                definition.description.clone().unwrap_or_default(),
                window,
                cx,
            )
        });
        self.snippet_tags.update(cx, |input, cx| {
            input.set_value(definition.tags.join(", "), window, cx)
        });
        // When the category is set to None, a default string is used instead of "custom". Using "custom" may lead to incorrect judgments due to the modified saved drafts.
        self.snippet_category.update(cx, |input, cx| {
            input.set_value(definition.category.clone().unwrap_or_default(), window, cx)
        });
        self.snippet_sort_order.update(cx, |input, cx| {
            input.set_value(definition.sort_order.to_string(), window, cx)
        });
        self.snippet_scope = definition.scope;
        self.snippet_risk = definition.risk;
        self.snippet_default_action = definition.default_action;
        self.snippet_context_bindings = definition
            .context_bindings
            .iter()
            .cloned()
            .map(|binding| new_context_binding_input(binding, window, cx))
            .collect();
        if self.snippet_context_bindings.is_empty() && !self.compact_layout {
            self.snippet_context_bindings
                .push(new_context_binding_input(
                    SnippetContextBinding {
                        kind: SnippetContextBindingKind::Global,
                        target_id: None,
                    },
                    window,
                    cx,
                ));
        }
        self.sync_snippet_editor_selects(window, cx);
        let mut next_variable_id = self.snippet_variable_id;
        self.snippet_variables = definition
            .variables
            .iter()
            .cloned()
            .map(|variable| {
                next_variable_id = next_variable_id.wrapping_add(1).max(1);
                new_snippet_variable_input(next_variable_id, variable, window, cx)
            })
            .collect();
        self.snippet_variable_id = next_variable_id;
        self.selected_snippet_sensitive = definition
            .variables
            .iter()
            .any(|variable| variable.sensitive || variable.kind == SnippetVariableKind::Secret);
        self.selected_snippet = Some(saved);
        self.snippet_is_new = false;
        self.snippet_new_from_command = false;
        self.snippet_validation_attempted = false;
        self.snippet_editor_status = None;
        self.configuration_conflict = None;
        self.status = None;
        cx.notify();
    }
}

/// In the command panel, the status messages are uniformly mapped to the current Kit locale. However, error-related messages are still managed at the application level.
pub(super) fn command_message(
    zh_cn: impl Into<SharedString>,
    en_us: impl Into<SharedString>,
) -> String {
    crate::locale::text(zh_cn, en_us).to_string()
}

/// The same run only accepts precise targets and incremental revisions, to avoid late snapshots covering new runs or other terminals.
/// @author kongweiguang
fn workflow_progress_matches_run(
    progress: &WorkflowRunProgress,
    run: &WorkflowRun,
    session_id: &SessionId,
    current: Option<&WorkflowRunProgress>,
) -> bool {
    progress.run_id == run.id()
        && progress.workflow_id == run.workflow_id()
        && &progress.session_id == session_id
        && current.is_none_or(|current| {
            current.run_id != progress.run_id || current.revision < progress.revision
        })
}

/// The verification summary is only extracted from the snapshot of the currently running unknown steps. Information from late-running or abnormal runs cannot be used as a reference.
///
/// @author kongweiguang
fn workflow_unknown_review_snapshot(
    run: &WorkflowRun,
    progress: Option<&WorkflowRunProgress>,
    captured_session: Option<&SessionInfo>,
) -> Option<WorkflowUnknownReview> {
    let unknown_step = run
        .current_result()
        .filter(|step| step.state == WorkflowStepState::Unknown)?;
    let progress = progress.filter(|progress| {
        progress.run_id == run.id() && progress.workflow_id == run.workflow_id()
    });
    let step_title = progress
        .and_then(|progress| {
            progress
                .current_step_index
                .and_then(|index| progress.steps.get(index))
                .filter(|step| step.step_id == unknown_step.step_id)
                .map(|step| step.title.clone())
        })
        .unwrap_or_else(|| unknown_step.step_id.clone());
    let target = progress
        .map_or_else(
            || {
                captured_session.map(|session| {
                    workflow_unknown_target_label(
                        &session.target,
                        &session.session_id,
                        Some(session),
                    )
                })
            },
            |progress| {
                Some(workflow_unknown_target_label(
                    &progress.target,
                    &progress.session_id,
                    captured_session,
                ))
            },
        )
        .unwrap_or_else(|| {
            crate::locale::text("目标终端身份不可用", "Terminal target identity unavailable")
                .to_string()
        });
    Some(WorkflowUnknownReview {
        run_id: run.id().to_owned(),
        target,
        step_title,
        acknowledged: false,
    })
}

/// Only secure protocol/session summaries are displayed. Fields related to environments and credentials in the target Debug or run configuration are not serialized.
///
/// @author kongweiguang
fn workflow_unknown_target_label(
    target: &SessionTarget,
    session_id: &SessionId,
    captured_session: Option<&SessionInfo>,
) -> String {
    let target_label = match target {
        SessionTarget::Local(_) => crate::locale::text("本地终端", "Local terminal").to_string(),
        SessionTarget::Ssh(target) => crate::locale::text(
            format!("SSH 主机 {}", target.host_id),
            format!("SSH host {}", target.host_id),
        )
        .to_string(),
        SessionTarget::Telnet(_) => {
            crate::locale::text("Telnet 终端", "Telnet terminal").to_string()
        }
        SessionTarget::Serial(_) => crate::locale::text("串口终端", "Serial terminal").to_string(),
        SessionTarget::Container(_) => {
            crate::locale::text("容器终端", "Container terminal").to_string()
        }
    };
    captured_session
        .filter(|session| &session.session_id == session_id && &session.target == target)
        .map_or(target_label.clone(), |session| {
            format!("{target_label} · {}", session_title(session))
        })
}

/// The cancel request cannot override the final exit status, but it cannot be interrupted by the running snapshot while waiting for the original command's response.
/// @author kongweiguang
fn workflow_progress_display_status(
    progress: &WorkflowRunProgress,
    cancellation_pending: bool,
) -> String {
    if cancellation_pending
        && matches!(
            progress.state,
            WorkflowRunState::Ready
                | WorkflowRunState::Running
                | WorkflowRunState::AwaitingConfirmation
        )
    {
        return command_message(
            "正在取消当前步骤并确认终端结果…",
            "Cancelling the current step and waiting for the terminal result…",
        );
    }
    workflow_progress_status(progress)
}

/// Translate the step-by-step snapshot projections into actionable current states. It is important to distinguish between unknown receipts and clear failures that can be safely retried.
/// @author kongweiguang
fn workflow_progress_status(progress: &WorkflowRunProgress) -> String {
    let current = progress
        .current_step_index
        .and_then(|index| progress.steps.get(index).map(|step| (index, step)));
    match (progress.state, current) {
        (WorkflowRunState::Ready, _) => command_message("工作流已就绪", "Workflow is ready"),
        (WorkflowRunState::Running, Some((index, step)))
            if step.state == WorkflowStepState::Pending =>
        {
            command_message(
                format!(
                    "准备执行第 {}/{} 步：{}",
                    index + 1,
                    progress.steps.len(),
                    step.title
                ),
                format!(
                    "Preparing step {} of {}: {}",
                    index + 1,
                    progress.steps.len(),
                    step.title
                ),
            )
        }
        (WorkflowRunState::Running, Some((index, step))) => command_message(
            format!(
                "正在执行第 {}/{} 步：{}",
                index + 1,
                progress.steps.len(),
                step.title
            ),
            format!(
                "Running step {} of {}: {}",
                index + 1,
                progress.steps.len(),
                step.title
            ),
        ),
        (WorkflowRunState::Running, None) => {
            command_message("工作流正在执行", "Workflow is running")
        }
        (WorkflowRunState::AwaitingConfirmation, Some((index, step))) => command_message(
            format!(
                "等待确认第 {}/{} 步：{}",
                index + 1,
                progress.steps.len(),
                step.title
            ),
            format!(
                "Waiting to confirm step {} of {}: {}",
                index + 1,
                progress.steps.len(),
                step.title
            ),
        ),
        (WorkflowRunState::AwaitingConfirmation, None) => {
            command_message("等待确认当前步骤", "Waiting for confirmation")
        }
        (WorkflowRunState::Completed, _) => command_message("工作流已完成", "Workflow completed"),
        (WorkflowRunState::Failed, Some((_, step))) if step.state == WorkflowStepState::Unknown => {
            command_message(
                "当前步骤结果未知，请核对终端；不会自动重试",
                "The step result is unknown. Check the terminal; it will not be retried automatically",
            )
        }
        (WorkflowRunState::Failed, Some((index, step)))
            if step.state == WorkflowStepState::NotStarted =>
        {
            command_message(
                format!(
                    "第 {} 步未发送，可检查后显式重试：{}",
                    index + 1,
                    step.title
                ),
                format!(
                    "Step {} was not sent; review it before retrying: {}",
                    index + 1,
                    step.title
                ),
            )
        }
        (WorkflowRunState::Failed, Some((index, step))) => command_message(
            format!(
                "第 {} 步失败：{}，退出码 {:?}",
                index + 1,
                step.title,
                step.exit_code
            ),
            format!(
                "Step {} failed: {}; exit code {:?}",
                index + 1,
                step.title,
                step.exit_code
            ),
        ),
        (WorkflowRunState::Failed, None) => command_message("工作流失败", "Workflow failed"),
        (WorkflowRunState::Cancelled, Some((_, step)))
            if step.state == WorkflowStepState::Unknown =>
        {
            command_message(
                "工作流已取消；当前步骤结果未知，请先核对终端",
                "Workflow cancelled; check the terminal because the current step result is unknown",
            )
        }
        (WorkflowRunState::Cancelled, _) => command_message(
            "工作流已取消，已完成步骤已保留",
            "Workflow cancelled; completed steps were retained",
        ),
    }
}

/// Unify the handling of cancel errors and eliminate the repeated `AppError::cancelled(command_error_context(...))` templates in each asynchronous use case.
///
/// @author kongweiguang
pub(super) fn cancelled_error(zh_cn: &'static str, en_us: &'static str) -> AppError {
    AppError::cancelled(command_error_context(zh_cn, en_us))
}

/// The localized status bar messages are constructed in a unified manner and written directly to the local storage, thereby avoiding any duplication or inconsistencies. `Some(command_message(...))`
///
/// @author kongweiguang
impl CommandsView {
    pub(super) fn set_status_message(
        &mut self,
        zh_cn: impl Into<SharedString>,
        en_us: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.status = Some(command_message(zh_cn, en_us));
        cx.notify();
    }
}

/// Application errors only allow the use of static security literals. Therefore, when constructing the application, it is necessary to select static literals based on the Kit locale settings.
pub(super) fn command_error_context(zh_cn: &'static str, en_us: &'static str) -> &'static str {
    match crate::locale::current_language() {
        crate::locale::UiLanguage::ZhCn => zh_cn,
        crate::locale::UiLanguage::EnUs => en_us,
    }
}

/// The derived identities remain unchanged. The source name and link are used for display purposes only; they cannot be used to alter the stable identification of a directory item.
///
/// @author kongweiguang
fn snippet_definition_from_catalog(item: SnippetCatalogItem) -> SnippetDefinition {
    SnippetDefinition {
        id: item.id,
        title: item.title,
        command: item.template,
        description: (!item.description.is_empty()).then_some(item.description),
        tags: item.tags,
        sort_order: item.sort_order,
        scope: item.scope,
        category: Some(item.category),
        risk: item.risk,
        default_action: item.default_action,
        variables: item.variables,
        context_bindings: item.context_bindings,
        derived_from: item.derived_from,
    }
}

/// Only types that are approved by domain verification can use raw interpolation. This prevents the editor from providing invalid shell writing policies.
///
/// @author kongweiguang
fn supports_validated_raw(kind: SnippetVariableKind) -> bool {
    matches!(
        kind,
        SnippetVariableKind::Port
            | SnippetVariableKind::Integer
            | SnippetVariableKind::Host
            | SnippetVariableKind::Service
            | SnippetVariableKind::Container
            | SnippetVariableKind::Enum
    )
}

/// When changing the type, it is necessary to standardize the domain values first. Secrets should never retain any default or recommended values that could be persisted across sessions.
///
/// @author kongweiguang
fn transition_snippet_variable_kind(
    mut variable: SnippetVariable,
    kind: SnippetVariableKind,
) -> SnippetVariable {
    variable.kind = kind;
    variable.sensitive = kind == SnippetVariableKind::Secret;
    if variable.sensitive {
        variable.default_value = None;
        variable.suggestions.clear();
    }
    if variable.render_strategy == SnippetVariableRenderStrategy::ValidatedRaw
        && !supports_validated_raw(kind)
    {
        variable.render_strategy = SnippetVariableRenderStrategy::ShellArg;
    }
    variable
}

/// The dropdown menu provides a fixed order of available variable types, ensuring that all relevant options are available at all times. This helps to avoid hiding any features that were available in earlier versions.
///
/// @author kongweiguang
fn snippet_variable_kind_options() -> Vec<SnippetVariableKindOption> {
    [
        (SnippetVariableKind::Text, "文本", "Text"),
        (SnippetVariableKind::Path, "路径", "Path"),
        (SnippetVariableKind::Port, "端口", "Port"),
        (SnippetVariableKind::Integer, "整数", "Integer"),
        (SnippetVariableKind::Host, "主机名", "Host"),
        (SnippetVariableKind::Url, "网址", "URL"),
        (SnippetVariableKind::Service, "服务名", "Service"),
        (SnippetVariableKind::Container, "容器名", "Container"),
        (SnippetVariableKind::Enum, "枚举", "Enum"),
        (SnippetVariableKind::Secret, "敏感信息", "Secret"),
        (SnippetVariableKind::Raw, "原始文本", "Raw text"),
    ]
    .into_iter()
    .map(|(kind, zh_cn, en_us)| LabeledOption::new(kind, crate::locale::text(zh_cn, en_us)))
    .collect()
}

/// The original interpolation function is only available for those types that are allowed by the domain specification and have been rigorously verified during runtime.
///
/// @author kongweiguang
fn snippet_variable_render_strategy_options(
    kind: SnippetVariableKind,
) -> Vec<SnippetVariableRenderStrategyOption> {
    let strategies = if supports_validated_raw(kind) {
        vec![
            SnippetVariableRenderStrategy::ShellArg,
            SnippetVariableRenderStrategy::ValidatedRaw,
            SnippetVariableRenderStrategy::Literal,
        ]
    } else {
        vec![
            SnippetVariableRenderStrategy::ShellArg,
            SnippetVariableRenderStrategy::Literal,
        ]
    };
    strategies
        .into_iter()
        .map(|strategy| {
            LabeledOption::new(
                strategy,
                crate::locale::text(
                    match strategy {
                        SnippetVariableRenderStrategy::ShellArg => "Shell 参数转义",
                        SnippetVariableRenderStrategy::ValidatedRaw => "验证后原样插入",
                        SnippetVariableRenderStrategy::Literal => "模板字面量",
                    },
                    match strategy {
                        SnippetVariableRenderStrategy::ShellArg => "Shell argument quoting",
                        SnippetVariableRenderStrategy::ValidatedRaw => "Validated raw insertion",
                        SnippetVariableRenderStrategy::Literal => "Template literal",
                    },
                ),
            )
        })
        .collect()
}

/// Extract the unique parameter names using the double curly brace syntax of "main"; invalid placeholders will not result in parameter definitions that cannot be saved.
///
/// @author kongweiguang
fn snippet_template_variable_names(command: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut search_from = 0;
    while search_from < command.len() {
        let Some(relative_open) = command[search_from..].find("{{") else {
            break;
        };
        let open = search_from + relative_open;
        let mut cursor = open + 2;
        while let Some(character) = command[cursor..].chars().next() {
            if !character.is_whitespace() {
                break;
            }
            cursor += character.len_utf8();
        }

        let name_start = cursor;
        let Some(first) = command[cursor..].chars().next() else {
            search_from = open + 1;
            continue;
        };
        if !first.is_ascii_alphabetic() {
            search_from = open + 1;
            continue;
        }
        cursor += first.len_utf8();
        while let Some(character) = command[cursor..].chars().next() {
            if !(character.is_ascii_alphanumeric() || character == '_') {
                break;
            }
            cursor += character.len_utf8();
        }
        let name_end = cursor;
        while let Some(character) = command[cursor..].chars().next() {
            if !character.is_whitespace() {
                break;
            }
            cursor += character.len_utf8();
        }

        if command[cursor..].starts_with("}}") {
            let name = command[name_start..name_end].to_owned();
            if !names.contains(&name) {
                names.push(name);
            }
            search_from = cursor + 2;
        } else {
            search_from = open + 1;
        }
    }
    names
}

/// Create types, policy selectors, and field inputs. Note that values related to Secret will not be included in the running inputs.
///
/// @author kongweiguang
fn new_snippet_variable_input(
    id: u64,
    variable: SnippetVariable,
    window: &mut Window,
    cx: &mut Context<CommandsView>,
) -> SnippetVariableInput {
    let current_kind = if variable.sensitive || variable.kind == SnippetVariableKind::Secret {
        SnippetVariableKind::Secret
    } else {
        variable.kind
    };
    let variable = transition_snippet_variable_kind(variable, current_kind);
    let kind_select =
        cx.new(|cx| SelectState::new(snippet_variable_kind_options(), None, window, cx));
    kind_select.update(cx, |select, cx| {
        select.set_selected_value(&current_kind, window, cx);
    });
    let render_strategy = variable.render_strategy;
    let render_strategy_select = cx.new(|cx| {
        SelectState::new(
            snippet_variable_render_strategy_options(current_kind),
            None,
            window,
            cx,
        )
    });
    render_strategy_select.update(cx, |select, cx| {
        select.set_selected_value(&render_strategy, window, cx);
    });

    let kind_subscription = cx.subscribe_in(
        &kind_select,
        window,
        move |view, _, event: &SelectEvent<Vec<SnippetVariableKindOption>>, window, cx| {
            if let SelectEvent::Confirm(Some(kind)) = event {
                view.set_snippet_variable_kind(id, *kind, window, cx);
            }
        },
    );
    let render_strategy_subscription = cx.subscribe_in(
        &render_strategy_select,
        window,
        move |view,
              _,
              event: &SelectEvent<Vec<SnippetVariableRenderStrategyOption>>,
              _window,
              cx| {
            if let SelectEvent::Confirm(Some(strategy)) = event {
                view.set_snippet_variable_render_strategy(id, *strategy, cx);
            }
        },
    );

    let initial = variable.default_value.clone().unwrap_or_default();
    let name = cx.new(|cx| InputState::new(window, cx).default_value(variable.name.clone()));
    let label = cx.new(|cx| InputState::new(window, cx).default_value(variable.label.clone()));
    let description = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(crate::locale::text(
                "描述这个变量的用途",
                "Describe what this variable is for",
            ))
            .default_value(variable.description.clone())
    });
    let default_value = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(crate::locale::text(
                "默认值（可选）",
                "Default value (optional)",
            ))
            .default_value(variable.default_value.clone().unwrap_or_default())
    });
    let suggestions = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(crate::locale::text(
                "例如：dev, staging, prod",
                "For example: dev, staging, prod",
            ))
            .default_value(variable.suggestions.join(", "))
    });
    let validation = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(crate::locale::text(
                "只支持安全子集；保存时校验",
                "Safe subset only; checked on save",
            ))
            .default_value(variable.validation.clone().unwrap_or_default())
    });
    let input = cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(initial)
            .placeholder(crate::locale::text("运行时变量值", "Runtime value"))
    });
    let input_subscription = cx.subscribe_in(
        &input,
        window,
        |view, _, event: &InputEvent, window, cx| match event {
            InputEvent::Change => {
                cx.notify();
            }
            InputEvent::PressEnter {
                secondary: false,
                shift: false,
            } => {
                view.submit_selected_snippet_default_action(window, cx);
            }
            _ => {}
        },
    );
    SnippetVariableInput {
        id,
        variable,
        name,
        label,
        description,
        default_value,
        suggestions,
        validation,
        input,
        kind_select,
        render_strategy_select,
        _kind_subscription: kind_subscription,
        _render_strategy_subscription: render_strategy_subscription,
        _input_subscription: input_subscription,
    }
}

/// Each context binding retains a separate target input. When editing one of these inputs, the selections of other users will not be compressed.
fn new_context_binding_input(
    binding: SnippetContextBinding,
    window: &mut Window,
    cx: &mut Context<CommandsView>,
) -> SnippetContextBindingInput {
    let target = binding.target_id.clone().unwrap_or_default();
    SnippetContextBindingInput {
        binding,
        target_id: cx.new(|cx| InputState::new(window, cx).default_value(target)),
    }
}

/// Convert the UI text and session targets into strictly defined recommendation requests. Both the current directory and the session are sourced from the runtime.
fn suggestion_request(
    session: &SessionInfo,
    input: String,
    generation: u64,
) -> CommandSuggestionRequest {
    CommandSuggestionRequest {
        cursor: input.chars().count(),
        input,
        target: history_target_for_target(&session.target),
        session_id: Some(session.session_id.to_string()),
        pane_id: session_pane(session).map(|pane| pane.to_string()),
        profile_id: None,
        remote_host_id: session_host(&session.target).map(ToString::to_string),
        cwd: session_cwd(&session.target),
        shell: session_shell(&session.target),
        providers: Some(vec![
            SuggestionProviderKind::History,
            SuggestionProviderKind::Snippet,
        ]),
        limit: Some(8),
        mode: SuggestionQueryMode::Menu,
        generation: Some(generation),
        context_key: Some(session.session_id.to_string()),
    }
}

/// The command history filtering protocol corresponds one-to-one with the actual SessionTarget. Containers are mapped based on the old wire value, which is denoted as dockerContainer.
fn history_target_for_target(target: &SessionTarget) -> CommandHistoryTarget {
    match target {
        SessionTarget::Local(_) => CommandHistoryTarget::Local,
        SessionTarget::Ssh(_) => CommandHistoryTarget::Ssh,
        SessionTarget::Telnet(_) => CommandHistoryTarget::Telnet,
        SessionTarget::Serial(_) => CommandHistoryTarget::Serial,
        SessionTarget::Container(_) => CommandHistoryTarget::Container,
    }
}

/// Only the sessions related to the UI can access the pane target. The backend sessions do not generate fake visible identities.
fn session_pane(session: &SessionInfo) -> Option<&PaneId> {
    match &session.owner {
        SessionOwner::Ui { pane_id, .. } => Some(pane_id),
        SessionOwner::Agent { .. } | SessionOwner::Mcp | SessionOwner::Service { .. } => None,
    }
}

/// When querying history and recommendations, only the SSH address or the host reference of the remote container is provided.
fn session_host(target: &SessionTarget) -> Option<&kerminal_domain::identity::HostId> {
    match target {
        SessionTarget::Ssh(target) => Some(&target.host_id),
        SessionTarget::Container(target) => target.host_id.as_ref(),
        SessionTarget::Local(_) | SessionTarget::Telnet(_) | SessionTarget::Serial(_) => None,
    }
}

/// The currently configured working directory is used for recommended path filtering purposes. If the current working directory is unknown, it remains empty so as not to retrieve any terminal text during path guessing process.
fn session_cwd(target: &SessionTarget) -> Option<String> {
    match target {
        SessionTarget::Local(target) => target.working_directory.as_ref(),
        SessionTarget::Ssh(target) => target.working_directory.as_ref(),
        SessionTarget::Telnet(_) | SessionTarget::Serial(_) | SessionTarget::Container(_) => None,
    }
    .map(|path| path.to_string_lossy().into_owned())
}

/// The local program path is only displayed as the file name within the recommended context. The names of SSH shells are omitted, as there is no reliable data available for them.
fn session_shell(target: &SessionTarget) -> Option<String> {
    let SessionTarget::Local(target) = target else {
        return None;
    };
    Some(
        std::path::Path::new(target.program.as_os_str())
            .file_name()
            .unwrap_or(target.program.as_os_str())
            .to_string_lossy()
            .into_owned(),
    )
}

/// Construct the risk preview target in a split pane from the running state; the pane title serves only as an UI label and does not participate in routing.
fn broadcast_target(session: &SessionInfo) -> Option<BroadcastTarget> {
    let pane_id = session_pane(session)?.clone();
    Some(BroadcastTarget {
        pane_id,
        title: session_title(session),
        target: history_target_for_target(&session.target),
    })
}

/// Broadcast binding allows carrying both session and pane identities. The Application will verify the ownership again before writing data.
fn broadcast_binding(session: &SessionInfo) -> Option<BroadcastSessionBinding> {
    Some(BroadcastSessionBinding {
        pane_id: session_pane(session)?.clone(),
        session_id: session.session_id.clone(),
        target: history_target_for_target(&session.target),
    })
}

/// The UI broadcast list is displayed using a panel-based layout. The path or command text located in the terminal’s title is not displayed.
fn session_title(session: &SessionInfo) -> String {
    match &session.owner {
        SessionOwner::Ui { pane_id, .. } => command_message(
            format!(
                "分屏 {}",
                pane_id.as_str().chars().take(8).collect::<String>()
            ),
            format!(
                "Pane {}",
                pane_id.as_str().chars().take(8).collect::<String>()
            ),
        ),
        SessionOwner::Agent { .. } | SessionOwner::Mcp | SessionOwner::Service { .. } => {
            command_message("后台会话", "Background session")
        }
    }
}

impl Drop for CommandsView {
    /// When the entity is released, the panel’s own requests are canceled; the executor continues to track the write operations until a confirmation or an unknown response is received.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        self.history_read.cancel();
        self.suggestion_request.cancel();
        snippet_browser::cancel_snippet_page_request(&mut self.snippet_page_cancellation);
        snippet_browser::cancel_snippet_copy(self);
        self.snippet_transfer_request.cancel();
        self.snippet_manager_request.cancel();
        self.snippet_history_request.cancel();
        self.cancel_terminal_fill();
        if let Some(cancellation) = self.command_send_cancellation.take() {
            cancellation.cancel();
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/commands_snippet_variable_policy.rs"]
mod snippet_variable_policy_tests;

#[cfg(test)]
#[path = "../../tests/unit/commands_suggestion_cancellation.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/commands_target_presentation.rs"]
mod target_presentation_tests;

#[cfg(test)]
#[path = "../../tests/unit/commands_history_read.rs"]
mod history_read_tests;

#[cfg(test)]
#[path = "../../tests/unit/commands_snippet_fill.rs"]
mod snippet_fill_tests;

#[cfg(test)]
#[path = "../../tests/unit/commands_send_operation.rs"]
mod send_operation_tests;

#[cfg(test)]
#[path = "../../tests/unit/commands_workflow_progress.rs"]
mod workflow_progress_tests;

#[cfg(test)]
#[path = "../../tests/unit/textarea_fixed_height.rs"]
mod textarea_fixed_height_tests;
