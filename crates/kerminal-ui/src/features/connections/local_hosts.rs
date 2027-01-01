//! Terminal templates and persisted local hosts use separate use cases; the form only saves host snapshots confirmed by the user.
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use gpui_kit::{
    AppContext as _, Context, Entity, Focusable, ScrollHandle, SharedString, Subscription, Window,
    component::{
        input::{InputEvent, InputState, TextareaState},
        searchable_list::SearchableListItem,
        select::{SelectEvent, SelectState},
    },
};
use kerminal_application::{
    AppError, ProfileService, PublicErrorCode,
    connections::management::{
        CredentialCleanupStatus, HostDeletionReceipt, LocalHostDraft, LocalHostSaveRecoveryToken,
        ManagedLocalHost, RecoverableLocalHostSaveOutcome,
    },
    local_shells::LocalShellCandidate,
    preferences::{ProfileDraft, VersionedProfile},
};
use kerminal_domain::{
    identity::HostId,
    preferences::{ConfigRevision, ConfigurationMode, TerminalProfile},
    sessions::LocalSessionTarget,
};
use tokio_util::sync::CancellationToken;

use super::{
    editor_text::{ListSeparator, format_list, parse_list},
    form::create_input,
    panel::{
        ConnectionsEditorKind, ConnectionsEvent, ConnectionsPanel, HostFilePickerTarget,
        SavedSelectionTarget, saved_selection_event,
    },
};

/// Map standalone local hosts to the legacy form's private display model; list callers pass an empty environment — decryption only happens when editing.
/// @author kongweiguang
pub(super) fn local_host_projection(
    host: ManagedLocalHost,
    env: BTreeMap<String, String>,
) -> VersionedProfile {
    VersionedProfile {
        profile: TerminalProfile {
            id: host.id.as_str().to_owned(),
            name: host.name,
            shell: host.shell,
            args: host.args,
            cwd: host.cwd,
            env,
            is_default: false,
            sidebar_group_id: host.group_id,
            sort_order: host.sort_order,
            created_at: host.created_at,
            updated_at: host.updated_at,
        },
        revision: host.revision,
    }
}

/// Candidate programs and argv must keep OS strings lossless; special arguments are represented as quoted lines without changing the actual argv.
/// @author kongweiguang
fn local_shell_candidate_fields(
    candidate: &LocalShellCandidate,
) -> Result<(String, String), String> {
    let shell = candidate
        .program()
        .to_os_string()
        .into_string()
        .map_err(|_| {
            crate::locale::text(
                "此 Shell 路径无法无损表示为文本，请手动填写路径。",
                "This Shell path cannot be represented as text. Enter the path manually.",
            )
            .to_string()
        })?;
    if shell.contains('\0') || shell.contains('\r') || shell.contains('\n') {
        return Err(crate::locale::text(
            "此 Shell 路径无法用于单行字段，请手动填写路径。",
            "This Shell path cannot be represented in a single line. Enter the path manually.",
        )
        .to_string());
    }
    let mut arguments = Vec::with_capacity(candidate.args().len());
    for argument in candidate.args() {
        let argument = argument.to_os_string().into_string().map_err(|_| {
            crate::locale::text(
                "此 Shell 的启动参数无法无损表示，请手动填写。",
                "These Shell arguments cannot be represented without loss. Enter them manually.",
            )
            .to_string()
        })?;
        if argument.contains('\0') {
            return Err(crate::locale::text(
                "此 Shell 的启动参数包含空字符，请手动填写。",
                "These Shell arguments contain a null character. Enter them manually.",
            )
            .to_string());
        }
        arguments.push(argument);
    }
    Ok((shell, format_list(&arguments, ListSeparator::Lines)))
}

/// The same executable may map to a plain shell or a developer launch environment, so the selected state must match exactly including argv.
/// @author kongweiguang
pub(super) fn local_shell_candidate_matches(
    candidate: &LocalShellCandidate,
    program: &str,
    args: &str,
) -> bool {
    let Ok(arguments) = parse_profile_arguments(args) else {
        return false;
    };
    candidate.program() == std::ffi::OsStr::new(program)
        && candidate
            .args()
            .iter()
            .map(|arg| arg.as_os_str())
            .eq(arguments.iter().map(std::ffi::OsStr::new))
}

/// Access the host repository only after validating the stable identity carried by the UI; invalid targets are never replaced by the default template.
/// @author kongweiguang
fn local_host_id(value: &str) -> Result<HostId, AppError> {
    HostId::parse(value).map_err(|_| AppError::invalid("本地主机标识无效"))
}

/// Convert the form snapshot at the commit boundary, ensuring hosts and templates use different persistence use cases.
/// @author kongweiguang
fn local_host_draft(value: ProfileDraft) -> Result<LocalHostDraft, AppError> {
    Ok(LocalHostDraft {
        id: value.id.as_deref().map(local_host_id).transpose()?,
        group_id: value.sidebar_group_id,
        name: value.name,
        shell: value.shell,
        args: value.args,
        cwd: value.cwd,
        env: value.env,
        sort_order: value.sort_order,
    })
}

/// Local host form mode; duplication uses an independent ID and empty revision, inheriting no default-item state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LocalHostEditorMode {
    Create,
    Edit,
    Duplicate,
}

/// The local editor carries connection identity and terminal launch parameters in only two navigation sections, collapsible to a selector in narrow layouts.
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum LocalHostEditorSection {
    #[default]
    Properties,
    Terminal,
}

/// Local Profile validation only focuses existing controls and switches by editor category to the page actually carrying the field.
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LocalHostValidationField {
    Name,
    Group,
    Shell,
    WorkingDirectory,
    Arguments,
    Environment,
}

impl LocalHostValidationField {
    /// Identity fields stay on the properties page; launch arguments and environment variables go to the terminal page so errors are directly visible.
    /// @author kongweiguang
    fn section(self) -> LocalHostEditorSection {
        match self {
            Self::Name | Self::Group | Self::Shell | Self::WorkingDirectory => {
                LocalHostEditorSection::Properties
            }
            Self::Arguments | Self::Environment => LocalHostEditorSection::Terminal,
        }
    }
}

/// Exact intent of the edit/duplicate async read; retained for explicit retry on failure and invalidated by generation on close.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct LocalHostEditorLoadIntent {
    pub(super) profile_id: String,
    pub(super) mode: LocalHostEditorMode,
    pub(super) generation: u64,
}

/// After the root confirmation popup closes the dirty form, continue the user's originally requested action, avoiding a repeated click after confirming.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum LocalHostPendingAction {
    Create(Option<String>),
    Edit(String),
    Duplicate(String),
    Select(Option<String>),
    Delete(String),
}

/// When the outcome of a persistent operation is unknown, retain the target identity; the write gate may only be released after explicit read-back.
#[derive(Clone, Debug, Eq, PartialEq)]
enum LocalHostUnknownMutation {
    Save {
        profile_id: String,
    },
    Delete {
        profile_id: String,
        revision: ConfigRevision,
    },
}

/// Uniformly offer "ungrouped, existing groups, invalidated group" options, retaining the old group ID for the user to adjust explicitly.
#[derive(Clone)]
pub(super) struct LocalHostGroupOption {
    pub(super) id: Option<String>,
    name: LocalHostGroupName,
}

#[derive(Clone)]
enum LocalHostGroupName {
    Ungrouped,
    Missing(String),
    Named(SharedString),
}

impl SearchableListItem for LocalHostGroupOption {
    type Value = Option<String>;

    /// The dropdown search shows localized group names, but the business value is always the stable group ID, not the display name.
    fn title(&self) -> SharedString {
        match &self.name {
            LocalHostGroupName::Ungrouped => crate::locale::text("未分组", "Ungrouped"),
            LocalHostGroupName::Missing(id) => crate::locale::text(
                format!("已删除分组（{id}）"),
                format!("Missing group ({id})"),
            ),
            LocalHostGroupName::Named(name) => name.clone(),
        }
    }

    /// The Option ID also expresses ungrouped, introducing no sentinel value that could conflict with real groups.
    fn value(&self) -> &Self::Value {
        &self.id
    }
}

/// Keep ungrouped and invalidated-group hints for the Kit dropdown, while never automatically migrating old configs to other groups.
fn local_host_group_options(
    groups: &[kerminal_application::connections::management::HostGroup],
    selected: Option<&str>,
) -> Vec<LocalHostGroupOption> {
    let mut options = Vec::with_capacity(groups.len() + 2);
    options.push(LocalHostGroupOption {
        id: None,
        name: LocalHostGroupName::Ungrouped,
    });
    options.extend(groups.iter().map(|group| LocalHostGroupOption {
        id: Some(group.id.clone()),
        name: LocalHostGroupName::Named(SharedString::from(group.name.clone())),
    }));
    if let Some(id) = selected.filter(|id| !groups.iter().any(|group| group.id == *id)) {
        options.push(LocalHostGroupOption {
            id: Some(id.to_owned()),
            name: LocalHostGroupName::Missing(id.to_owned()),
        });
    }
    options
}

/// The persistent local host editor reuses Kit controls; revision and typed baseline protect against external concurrent modification.
pub(super) struct LocalHostEditor {
    pub(super) profile_id: String,
    pub(super) mode: LocalHostEditorMode,
    pub(super) section: LocalHostEditorSection,
    pub(super) scroll_handle: ScrollHandle,
    pub(super) revision: Option<ConfigRevision>,
    pub(super) name: Entity<InputState>,
    pub(super) group_select: Entity<SelectState<Vec<LocalHostGroupOption>>>,
    pub(super) shell: Entity<InputState>,
    pub(super) cwd: Entity<InputState>,
    pub(super) args: Entity<TextareaState>,
    pub(super) env: Entity<TextareaState>,
    pub(super) group_id: Option<String>,
    pub(super) dirty: bool,
    pub(super) validation_issue: Option<String>,
    validation_field: Option<LocalHostValidationField>,
    pub(super) external_conflict: bool,
    baseline: LocalHostInputBaseline,
    sort_order: i64,
    _group_subscription: Subscription,
    _input_subscriptions: Vec<Subscription>,
}

/// Keep the original input snapshot, so even invalid env text participates correctly in dirty/close-confirmation judgments.
#[derive(Clone, Debug, Eq, PartialEq)]
struct LocalHostInputBaseline {
    name: String,
    shell: String,
    cwd: String,
    args: String,
    env: String,
    group_id: Option<String>,
}

/// Only retain the default-target intent interrupted by a protocol switch; explicit application still protects subsequent input with the at-initiation snapshot.
pub(super) struct LocalHostDefaultRequest {
    profile_id: Option<String>,
    explicit_override: Option<LocalHostInputBaseline>,
}

/// Editable fields of the default local target; name and group are excluded, so system probing never rewrites user identity information.
#[derive(Clone, Debug, Eq, PartialEq)]
struct LocalHostDefaultValues {
    shell: String,
    cwd: String,
    args: String,
    env: String,
}

/// Per-field flags of fields that may still be filled from system defaults; user-edited input stays untouched.
#[derive(Clone, Debug, Eq, PartialEq)]
struct LocalHostDefaultProjection {
    shell: Option<String>,
    cwd: Option<String>,
    args: Option<String>,
    env: Option<String>,
    baseline: LocalHostInputBaseline,
}

/// Uniformly project local default/explicit Profile values per field: Shell and argv are protected as a pair, cwd and env are compared independently.
/// When `advance_baseline` is true, write the projected fields into the returned new baseline (auto prefill); otherwise keep the original baseline (explicit application).
/// @author kongweiguang
fn project_local_defaults(
    expected: &LocalHostInputBaseline,
    current: &LocalHostInputBaseline,
    defaults: LocalHostDefaultValues,
    baseline: &LocalHostInputBaseline,
    advance_baseline: bool,
) -> LocalHostDefaultProjection {
    let command_untouched = current.shell == expected.shell && current.args == expected.args;
    let shell = command_untouched.then_some(defaults.shell);
    let cwd = (current.cwd == expected.cwd).then_some(defaults.cwd);
    let args = command_untouched.then_some(defaults.args);
    let env = (current.env == expected.env).then_some(defaults.env);
    let mut next_baseline = baseline.clone();
    if advance_baseline {
        if let Some(value) = &shell {
            next_baseline.shell = value.clone();
        }
        if let Some(value) = &cwd {
            next_baseline.cwd = value.clone();
        }
        if let Some(value) = &args {
            next_baseline.args = value.clone();
        }
        if let Some(value) = &env {
            next_baseline.env = value.clone();
        }
    }
    LocalHostDefaultProjection {
        shell,
        cwd,
        args,
        env,
        baseline: next_baseline,
    }
}

/// Shell and argv must be projected as a pair, so late-arriving arguments of another shell never mix in after a manual program choice; directory and environment are protected independently.
/// @author kongweiguang
fn project_untouched_local_defaults(
    baseline: &LocalHostInputBaseline,
    current: &LocalHostInputBaseline,
    defaults: LocalHostDefaultValues,
) -> LocalHostDefaultProjection {
    project_local_defaults(baseline, current, defaults, baseline, true)
}

/// Proactive Profile restore also treats Shell and argv as a whole; modifying either during the async window keeps the current command.
/// @author kongweiguang
fn project_explicit_local_defaults(
    expected: &LocalHostInputBaseline,
    current: &LocalHostInputBaseline,
    defaults: LocalHostDefaultValues,
    baseline: &LocalHostInputBaseline,
) -> LocalHostDefaultProjection {
    project_local_defaults(expected, current, defaults, baseline, false)
}

impl LocalHostEditor {
    /// Compute dirty from current input and group selection; temporarily invalid user text is neither parsed nor discarded.
    fn is_dirty(&self, cx: &gpui_kit::App) -> bool {
        self.name.read(cx).value().as_ref() != self.baseline.name
            || self.shell.read(cx).value().as_ref() != self.baseline.shell
            || self.cwd.read(cx).value().as_ref() != self.baseline.cwd
            || self.args.read(cx).value().as_ref() != self.baseline.args
            || self.env.read(cx).value().as_ref() != self.baseline.env
            || self.group_id != self.baseline.group_id
    }

    /// Create and duplicate must create even when input is still initial; only an existing version with unchanged original input may skip saving.
    fn needs_save(&self, cx: &gpui_kit::App) -> bool {
        local_host_needs_save(self.revision.as_ref(), self.is_dirty(cx))
    }

    /// Lists are parsed only at commit; errors keep field identity, so argv format errors must never be misattributed to environment variables.
    fn draft(
        &self,
        cx: &Context<ConnectionsPanel>,
    ) -> Result<ProfileDraft, (LocalHostValidationField, String)> {
        let args_text = self.args.read(cx).value().to_string();
        let env_text = self.env.read(cx).value().to_string();
        Ok(ProfileDraft {
            id: Some(self.profile_id.clone()),
            name: self.name.read(cx).value().to_string(),
            shell: self.shell.read(cx).value().to_string(),
            args: parse_profile_arguments(&args_text)
                .map_err(|message| (LocalHostValidationField::Arguments, message))?,
            cwd: optional_path(self.cwd.read(cx).value().as_ref()),
            env: parse_profile_environment(&env_text)
                .map_err(|message| (LocalHostValidationField::Environment, message))?,
            sidebar_group_id: self.group_id.clone(),
            sort_order: self.sort_order,
        })
    }
}

/// Locate errors on the real local Profile controls; unknown errors with no corresponding input are shown by the caller as a status message only.
/// @author kongweiguang
fn local_host_focus_handle(
    editor: &LocalHostEditor,
    field: LocalHostValidationField,
    cx: &gpui_kit::App,
) -> gpui_kit::FocusHandle {
    match field {
        LocalHostValidationField::Name => editor.name.read(cx).focus_handle(cx),
        LocalHostValidationField::Group => editor.group_select.read(cx).focus_handle(cx),
        LocalHostValidationField::Shell => editor.shell.read(cx).focus_handle(cx),
        LocalHostValidationField::WorkingDirectory => editor.cwd.read(cx).focus_handle(cx),
        LocalHostValidationField::Arguments => editor.args.read(cx).focus_handle(cx),
        LocalHostValidationField::Environment => editor.env.read(cx).focus_handle(cx),
    }
}

/// Centralize "whether a write is needed" as the minimal judgment shared by production logic and pure regression tests.
fn local_host_needs_save(revision: Option<&ConfigRevision>, raw_dirty: bool) -> bool {
    revision.is_none() || raw_dirty
}

/// Map application-layer host validation to actual fields; composite errors are located by the same cwd/argv constraints.
/// @author kongweiguang
pub(super) fn local_host_validation_field(
    message: &str,
    arguments_text: &str,
    working_directory: &str,
) -> Option<LocalHostValidationField> {
    match message {
        "profile 名称不能为空或过长" | "本地主机名称不能为空或过长" => {
            Some(LocalHostValidationField::Name)
        }
        "profile shell 路径不能为空或过长" | "本地主机 shell 路径不能为空或过长" => {
            Some(LocalHostValidationField::Shell)
        }
        "本地主机环境变量超出限制" => Some(LocalHostValidationField::Environment),
        "profile 参数或环境变量超出限制" | "本地主机参数或工作目录超出限制" =>
        {
            if working_directory.len() > 4096 || working_directory.contains('\0') {
                return Some(LocalHostValidationField::WorkingDirectory);
            }
            let arguments_exceed_limit =
                parse_profile_arguments(arguments_text).map_or(true, |args| {
                    args.iter()
                        .any(|argument| argument.len() > 16 * 1024 || argument.contains('\0'))
                });
            Some(if arguments_exceed_limit {
                LocalHostValidationField::Arguments
            } else {
                LocalHostValidationField::Environment
            })
        }
        _ => None,
    }
}

/// Local hosts and templates each hold one projection; unknown writes and credential cleanup are managed by the same gate.
pub(super) struct LocalHostState {
    pub(super) service: Option<ProfileService>,
    /// Shell candidates are only form suggestions — they never auto-write or overwrite manual input.
    pub(super) shell_candidates: Vec<LocalShellCandidate>,
    pub(super) shell_discovery_loading: bool,
    pub(super) shell_discovery_loaded: bool,
    pub(super) shell_discovery_error: Option<String>,
    shell_discovery_generation: u64,
    shell_discovery_cancellation: Option<CancellationToken>,
    /// Templates only feed launch-parameter selection; local host CRUD always uses rows and the host service.
    pub(super) templates: Vec<VersionedProfile>,
    pub(super) rows: Vec<VersionedProfile>,
    pub(super) selected_id: Option<String>,
    pub(super) selected: Option<VersionedProfile>,
    pub(super) editor: Option<LocalHostEditor>,
    pub(super) editor_load_intent: Option<LocalHostEditorLoadIntent>,
    pub(super) editor_load_pending: bool,
    pub(super) editor_load_error: Option<String>,
    pub(super) loading: bool,
    pub(super) saving: bool,
    pub(super) save_outcome_unknown: bool,
    pub(super) cleanup_pending: bool,
    startup_recovery_checked: bool,
    pub(super) pending_delete: Option<VersionedProfile>,
    pub(super) status: Option<String>,
    pub(super) delete_checking: bool,
    pub(super) readback_in_progress: bool,
    pub(super) unknown_readback: Option<VersionedProfile>,
    pub(super) unknown_target_missing: bool,
    pub(super) pending_action: Option<LocalHostPendingAction>,
    unknown_mutation: Option<LocalHostUnknownMutation>,
    unknown_save_recovery: Option<LocalHostSaveRecoveryToken>,
    generation: u64,
    delete_check_generation: u64,
    editor_load_generation: u64,
    editor_generation: u64,
    default_target_generation: u64,
    pub(super) default_target_request: Option<LocalHostDefaultRequest>,
}

/// The list snapshot and the one-shot verification result are returned together, so read-back secrets never enter the normal list projection.
struct LocalHostCatalogLoad {
    rows: Vec<VersionedProfile>,
    templates: Vec<VersionedProfile>,
    save_readback: Option<Option<VersionedProfile>>,
    startup_recovery: Option<Result<CredentialCleanupStatus, AppError>>,
}

impl Default for LocalHostState {
    /// Construct an empty state without touching disk; the first read runs on the application executor after service injection.
    fn default() -> Self {
        Self {
            service: None,
            shell_candidates: Vec::new(),
            shell_discovery_loading: false,
            shell_discovery_loaded: false,
            shell_discovery_error: None,
            shell_discovery_generation: 0,
            shell_discovery_cancellation: None,
            templates: Vec::new(),
            rows: Vec::new(),
            selected_id: None,
            selected: None,
            editor: None,
            editor_load_intent: None,
            editor_load_pending: false,
            editor_load_error: None,
            loading: false,
            saving: false,
            save_outcome_unknown: false,
            cleanup_pending: false,
            startup_recovery_checked: false,
            pending_delete: None,
            status: None,
            delete_checking: false,
            readback_in_progress: false,
            unknown_readback: None,
            unknown_target_missing: false,
            pending_action: None,
            unknown_mutation: None,
            unknown_save_recovery: None,
            generation: 0,
            delete_check_generation: 0,
            editor_load_generation: 0,
            editor_generation: 0,
            default_target_generation: 0,
            default_target_request: None,
        }
    }
}

impl LocalHostState {
    /// Inject existing services after panel construction; the state itself creates neither repositories nor independent file paths.
    pub(super) fn set_service(&mut self, service: ProfileService) {
        self.service = Some(service);
    }

    /// Once the user explicitly picks a Shell, discard the default-target projection, so stale system defaults never fill mismatched argv and other fields.
    /// @author kongweiguang
    fn invalidate_default_target_resolution(&mut self) {
        self.default_target_generation = self.default_target_generation.wrapping_add(1);
        self.default_target_request = None;
    }

    /// The async default-target receipt must still hold the generation at initiation; explicit user choice revokes that qualification.
    /// @author kongweiguang
    fn accepts_default_target_generation(&self, generation: u64) -> bool {
        self.default_target_generation == generation
    }

    /// Finalize a scan still belonging to the current editor; failure keeps the previous candidates, and cancellation never masquerades as an empty result.
    /// @author kongweiguang
    fn complete_shell_discovery(&mut self, result: Result<Vec<LocalShellCandidate>, AppError>) {
        self.shell_discovery_cancellation = None;
        self.shell_discovery_loading = false;
        match result {
            Ok(candidates) => {
                self.shell_candidates = candidates;
                self.shell_discovery_loaded = true;
                self.shell_discovery_error = None;
            }
            Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
                self.shell_discovery_error = None;
            }
            Err(error) => {
                self.shell_discovery_error = Some(super::panel::localized_error(&error));
            }
        }
    }

    /// Increment the scan generation and issue cooperative cancellation; late receipts of old tasks must not alter the new state.
    /// @author kongweiguang
    fn cancel_shell_discovery(&mut self) {
        self.shell_discovery_generation = self.shell_discovery_generation.wrapping_add(1);
        if let Some(cancellation) = self.shell_discovery_cancellation.take() {
            cancellation.cancel();
        }
        self.shell_discovery_loading = false;
    }

    /// Any persistence result not yet verified forbids further writes, so an unknown commit is never replayed as a duplicate operation.
    pub(super) fn mutation_blocked(&self) -> bool {
        self.saving
            || self.save_outcome_unknown
            || self.cleanup_pending
            || self.delete_checking
            || self.readback_in_progress
            || self.editor_load_intent.is_some()
    }

    /// Read-back may start during an unknown result, but any concurrent write, read-back, or delete-target verification is mutually exclusive.
    fn operation_in_progress(&self) -> bool {
        self.saving || self.delete_checking || self.readback_in_progress || self.editor_load_pending
    }

    /// Explicit verification exclusively owns this round of list reading; old snapshots are invalidated first, and the watcher can neither interrupt it nor disguise failure as an existing result.
    /// @author kongweiguang
    fn begin_list_load(&mut self, explicit_readback: bool) -> Option<u64> {
        if self.saving || self.readback_in_progress {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        self.loading = true;
        self.readback_in_progress = explicit_readback;
        if explicit_readback {
            self.unknown_readback = None;
            self.unknown_target_missing = false;
        }
        Some(self.generation)
    }

    /// Only active requests still holding the same profile, mode, and generation receive read receipts.
    fn accepts_editor_load(
        &self,
        profile_id: &str,
        mode: LocalHostEditorMode,
        generation: u64,
    ) -> bool {
        self.editor_load_pending
            && self.editor_load_intent.as_ref().is_some_and(|intent| {
                intent.profile_id == profile_id
                    && intent.mode == mode
                    && intent.generation == generation
            })
    }

    /// Invalidate old receipts when closing or cancelling a read; the unknown-save result and its verification ownership stay untouched.
    pub(super) fn cancel_editor_load(&mut self) {
        self.editor_load_generation = self.editor_load_generation.wrapping_add(1);
        self.editor_load_pending = false;
        self.editor_load_intent = None;
        self.editor_load_error = None;
    }

    /// Only the unified form close may cancel pure read intents; unknown writes, delete verification, or read-back must retain ownership.
    /// @author kongweiguang
    pub(super) fn can_cancel_editor_load(&self) -> bool {
        self.editor_load_intent.is_some()
            && !self.saving
            && !self.save_outcome_unknown
            && !self.delete_checking
            && !self.readback_in_progress
    }
}

impl ConnectionsPanel {
    /// Write the panel and local host status slots in sync, so the two hints never drift apart.
    /// @author kongweiguang
    fn sync_local_save_status(&mut self, message: String) {
        self.local_hosts.status = Some(message.clone());
        self.status = Some(message);
    }

    /// Record local deletion blocks or error hints, and emit the `DeletionNotice` event in sync.
    /// @author kongweiguang
    fn emit_local_deletion_notice(&mut self, message: String, cx: &mut Context<Self>) {
        self.status = Some(message.clone());
        cx.emit(ConnectionsEvent::DeletionNotice { message });
        cx.notify();
    }

    /// Enter the unknown-persistence-result lockdown state, clearing stale read-back snapshots and writing the recovery hint.
    /// @author kongweiguang
    fn enter_local_unknown_mutation(
        &mut self,
        mutation: LocalHostUnknownMutation,
        message: String,
    ) {
        self.local_hosts.save_outcome_unknown = true;
        self.local_hosts.unknown_mutation = Some(mutation);
        self.local_hosts.unknown_readback = None;
        self.local_hosts.unknown_target_missing = false;
        self.local_hosts.status = Some(message);
    }

    /// Unify write-success receipts and pending old-credential-cleanup hints, so save and delete copy are not maintained separately.
    /// @author kongweiguang
    fn local_cleanup_notice(
        complete_zh: &'static str,
        complete_en: &'static str,
        deferred_zh: &'static str,
        deferred_en: &'static str,
        cleanup: CredentialCleanupStatus,
    ) -> String {
        match cleanup {
            CredentialCleanupStatus::Complete => {
                crate::locale::text(complete_zh, complete_en).to_string()
            }
            CredentialCleanupStatus::Deferred { remaining } => crate::locale::text(
                format!("{deferred_zh}{remaining} 个旧凭据待清理。"),
                format!("{deferred_en}{remaining} old credentials await cleanup."),
            )
            .to_string(),
        }
    }

    /// Section switching keeps the draft and hands over visible field focus, so hidden inputs never make Esc and Tab lose the form path.
    /// @author kongweiguang
    pub(super) fn select_local_host_section(
        &mut self,
        section: LocalHostEditorSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(editor) = self.local_hosts.editor.as_mut()
            && editor.section != section
        {
            editor.scroll_handle.set_offset(Default::default());
            editor.section = section;
            self.focus_editor_primary_input(window, cx);
            cx.notify();
        }
    }

    /// Read the latest launch fields by ID from the same ProfileService; new input during the async window stays protected by per-field gates.
    ///
    /// @author kongweiguang
    pub(super) fn use_local_profile(&mut self, profile_id: String, cx: &mut Context<Self>) {
        let Some(editor) = self.local_hosts.editor.as_ref() else {
            return;
        };
        let expected = read_editor_baseline(editor, cx);
        self.resolve_local_profile_target(Some(profile_id), Some(expected), cx);
    }

    /// Mark input as a Profile only when launch fields match fully and uniquely, so different arguments of same-named programs are never mistaken.
    ///
    /// @author kongweiguang
    pub(super) fn selected_local_profile_id(&self, cx: &Context<Self>) -> Option<String> {
        let editor = self.local_hosts.editor.as_ref()?;
        let current = read_editor_baseline(editor, cx);
        let mut matches = self.local_hosts.templates.iter().filter(|row| {
            row.profile.shell == current.shell
                && row.profile.cwd.as_deref().unwrap_or_default() == current.cwd
                && format_list(&row.profile.args, ListSeparator::Lines) == current.args
                && format_environment(&row.profile.env) == current.env
        });
        let first = matches.next()?;
        matches.next().is_none().then(|| first.profile.id.clone())
    }

    /// File dialog receipts only update still-active editable local host inputs; invalid paths keep the original draft and produce a readable error.
    /// @author kongweiguang
    pub(super) fn set_local_host_picker_path(
        &mut self,
        target: HostFilePickerTarget,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(editor) = self.local_hosts.editor.as_mut() else {
            return false;
        };
        let input = match target {
            HostFilePickerTarget::LocalShell => &editor.shell,
            HostFilePickerTarget::LocalWorkingDirectory => &editor.cwd,
            _ => return false,
        };
        input.update(cx, |state, cx| state.set_value(path.to_owned(), window, cx));
        self.refresh_local_host_dirty(cx);
        true
    }

    /// Auto-fill and explicit selection share the receipt gate; reads only feed back at the original entry, and after persistence freezes nothing is projected or cleaned.
    /// @author kongweiguang
    fn resolve_local_profile_target(
        &mut self,
        profile_id: Option<String>,
        explicit_override: Option<LocalHostInputBaseline>,
        cx: &mut Context<Self>,
    ) {
        if self.local_hosts.mutation_blocked() || self.saving || self.save_outcome_unknown {
            return;
        }
        let Some(service) = self.local_hosts.service.clone() else {
            self.status = Some(
                crate::locale::text(
                    "默认终端 Profile 服务尚未就绪，可继续手动填写。",
                    "The default terminal Profile service is not ready. You can continue manually.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        let Some(editor_id) = self
            .local_hosts
            .editor
            .as_ref()
            .map(|editor| editor.profile_id.clone())
        else {
            return;
        };
        self.local_hosts.default_target_request = Some(LocalHostDefaultRequest {
            profile_id: profile_id.clone(),
            explicit_override: explicit_override.clone(),
        });
        self.local_hosts.default_target_generation =
            self.local_hosts.default_target_generation.wrapping_add(1);
        let default_generation = self.local_hosts.default_target_generation;
        let editor_generation = self.local_hosts.editor_generation;
        let executor = self.executor.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move {
                    match profile_id {
                        Some(id) => service
                            .local_session_target(&id)
                            .await?
                            .ok_or_else(|| AppError::not_found("Profile 已不存在，请重新读取")),
                        None => service.default_local_session_target().await,
                    }
                })
                .await;
            let _ = this.update_in(cx, move |panel, window, cx| {
                if !panel
                    .local_hosts
                    .accepts_default_target_generation(default_generation)
                    || panel.local_hosts.editor_generation != editor_generation
                    || panel
                        .local_hosts
                        .editor
                        .as_ref()
                        .map(|editor| editor.profile_id.as_str())
                        != Some(editor_id.as_str())
                    || panel.active_editor_kind != Some(ConnectionsEditorKind::Local)
                {
                    return;
                }
                panel.local_hosts.default_target_request = None;
                if panel.local_hosts.mutation_blocked()
                    || panel.saving
                    || panel.save_outcome_unknown
                {
                    cx.notify();
                    return;
                }
                match result {
                    Ok(target) => match local_target_to_profile_fields(target) {
                        Ok((shell, args, cwd, env)) => {
                            if let Some(editor) = panel.local_hosts.editor.as_mut() {
                                let current = read_editor_baseline(editor, cx);
                                let defaults = LocalHostDefaultValues {
                                    shell,
                                    cwd: cwd.unwrap_or_default(),
                                    args: format_list(&args, ListSeparator::Lines),
                                    env: format_environment(&env),
                                };
                                let projection = match explicit_override.as_ref() {
                                    Some(expected) => project_explicit_local_defaults(
                                        expected,
                                        &current,
                                        defaults,
                                        &editor.baseline,
                                    ),
                                    None => project_untouched_local_defaults(
                                        &editor.baseline,
                                        &current,
                                        defaults,
                                    ),
                                };
                                for (input, value) in [
                                    (&editor.shell, projection.shell),
                                    (&editor.cwd, projection.cwd),
                                ] {
                                    if let Some(value) = value {
                                        input.update(cx, |state, cx| {
                                            state.set_value(value, window, cx)
                                        });
                                    }
                                }
                                for (textarea, value) in [
                                    (&editor.args, projection.args),
                                    (&editor.env, projection.env),
                                ] {
                                    if let Some(value) = value {
                                        textarea.update(cx, |state, cx| {
                                            state.set_value(value, window, cx)
                                        });
                                    }
                                }
                                editor.baseline = projection.baseline;
                                editor.dirty = editor.is_dirty(cx);
                            }
                            panel.status = None;
                        }
                        Err(message) => panel.status = Some(message),
                    },
                    Err(error) => panel.status = Some(super::panel::localized_error(&error)),
                }
                panel.local_hosts.status = panel.status.clone();
                cx.notify();
            });
        })
        .detach();
    }

    /// Closing or replacing the form also discards the default-target intent, so opening another form later never replays stale requests.
    /// @author kongweiguang
    pub(super) fn cancel_local_host_background_requests(&mut self) {
        self.local_hosts.invalidate_default_target_resolution();
        self.cancel_local_shell_discovery();
    }

    /// Only restore in-flight intents left by protocol switching; completed, failed, or closed requests never repeatedly overwrite initial values.
    /// @author kongweiguang
    pub(super) fn resume_local_host_default_target(&mut self, cx: &mut Context<Self>) {
        if let Some(request) = self.local_hosts.default_target_request.take() {
            self.resolve_local_profile_target(request.profile_id, request.explicit_override, cx);
        }
    }

    /// Check for newly installed Shells when returning to the Local form; old candidates are kept until the new scan succeeds, so the selector never flashes empty on refresh.
    /// @author kongweiguang
    pub(super) fn resume_local_shell_discovery(&mut self, cx: &mut Context<Self>) {
        if self.local_hosts.editor.is_some()
            && self.active_editor_kind == Some(ConnectionsEditorKind::Local)
            && !self.local_hosts.shell_discovery_loading
        {
            self.refresh_local_shell_candidates(cx);
        }
    }

    /// First scan and user refresh share the application executor; the editor generation rejects late results after switching or closing.
    /// @author kongweiguang
    pub(super) fn refresh_local_shell_candidates(&mut self, cx: &mut Context<Self>) {
        if self.local_hosts.editor.is_none()
            || self.active_editor_kind != Some(ConnectionsEditorKind::Local)
        {
            return;
        }
        let Some(service) = self.local_hosts.service.clone() else {
            self.local_hosts.shell_discovery_loading = false;
            self.local_hosts.shell_discovery_error = Some(
                crate::locale::text(
                    "Shell 扫描服务尚未就绪，可手动填写程序路径。",
                    "Shell discovery is unavailable. Enter a program path manually.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };

        self.cancel_local_shell_discovery();
        let generation = self.local_hosts.shell_discovery_generation;
        let editor_generation = self.local_hosts.editor_generation;
        let cancellation = CancellationToken::new();
        self.local_hosts.shell_discovery_cancellation = Some(cancellation.clone());
        self.local_hosts.shell_discovery_loading = true;
        self.local_hosts.shell_discovery_error = None;
        let executor = self.executor.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |task_cancellation| async move {
                    service.discover_local_shells(task_cancellation).await
                })
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel.local_hosts.shell_discovery_generation != generation
                    || panel.local_hosts.editor_generation != editor_generation
                    || panel.local_hosts.editor.is_none()
                {
                    return;
                }
                panel.local_hosts.complete_shell_discovery(result);
                cx.notify();
            });
        })
        .detach();
    }

    /// Read-only discovery cancels cooperatively by token; after the generation increments, even a late adapter reply cannot update the current form.
    /// @author kongweiguang
    pub(super) fn cancel_local_shell_discovery(&mut self) {
        self.local_hosts.cancel_shell_discovery();
    }

    /// Candidates only change shell path and arguments; OS strings that cannot map losslessly keep the original draft and prompt manual input.
    /// @author kongweiguang
    pub(super) fn select_local_shell_candidate(
        &mut self,
        candidate_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(candidate) = self
            .local_hosts
            .shell_candidates
            .iter()
            .find(|candidate| candidate.id() == candidate_id)
            .cloned()
        else {
            return false;
        };
        let (shell, arguments) = match local_shell_candidate_fields(&candidate) {
            Ok(fields) => fields,
            Err(message) => {
                self.local_hosts.shell_discovery_error = Some(message);
                cx.notify();
                return false;
            }
        };
        let Some((shell_input, args_input)) = self
            .local_hosts
            .editor
            .as_ref()
            .map(|editor| (editor.shell.clone(), editor.args.clone()))
        else {
            return false;
        };
        self.local_hosts.invalidate_default_target_resolution();
        shell_input.update(cx, |state, cx| state.set_value(shell, window, cx));
        args_input.update(cx, |state, cx| state.set_value(arguments, window, cx));
        self.local_hosts.shell_discovery_error = None;
        self.refresh_local_host_dirty(cx);
        true
    }

    /// When returning from group creation, refresh group options and select the just-created stable ID, keeping the current local host form baseline.
    /// @author kongweiguang
    pub(super) fn select_local_host_group_after_inline_create(
        &mut self,
        group_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let options = local_host_group_options(&self.groups, Some(&group_id));
        let Some(editor) = self.local_hosts.editor.as_mut() else {
            return;
        };
        editor.group_select.update(cx, |select, cx| {
            select.set_items(options, window, cx);
            select.set_selected_value(&Some(group_id.clone()), window, cx);
            select.focus(window, cx);
        });
        editor.group_id = Some(group_id);
        editor.validation_issue = None;
        editor.validation_field = None;
        self.refresh_local_host_dirty(cx);
    }

    /// List refresh is invoked by the watcher or explicit refresh; a dirty editor keeps its original input and only flags external conflict.
    pub(crate) fn reload_local_hosts(&mut self, cx: &mut Context<Self>) {
        self.load_local_profiles(false, cx);
    }

    /// Unknown results must be verified explicitly by the user; ordinary watcher refreshes never release the gate on their own.
    pub(super) fn review_local_host_unknown(&mut self, cx: &mut Context<Self>) {
        if (!self.local_hosts.save_outcome_unknown && !self.local_hosts.cleanup_pending)
            || self.local_hosts.operation_in_progress()
        {
            return;
        }
        self.load_local_profiles(true, cx);
    }

    /// Only retry the currently failed read intent; ordinary list refreshes or unknown-write verifications never implicitly become edit requests.
    pub(super) fn retry_local_host_editor_load(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.local_hosts.editor_load_pending
            || self.local_hosts.saving
            || self.local_hosts.save_outcome_unknown
            || self.local_hosts.delete_checking
            || self.local_hosts.readback_in_progress
        {
            return;
        }
        let Some(intent) = self.local_hosts.editor_load_intent.clone() else {
            return;
        };
        self.load_local_profile_editor(intent.profile_id, intent.mode, window, cx);
    }

    /// Replace the current draft with the read-back config; this action only changes UI state and never writes the file again.
    /// @author kongweiguang
    pub(super) fn use_local_host_readback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.local_hosts.save_outcome_unknown || self.local_hosts.operation_in_progress() {
            return;
        }
        let Some(snapshot) = self.local_hosts.unknown_readback.clone() else {
            self.status = Some(
                crate::locale::text(
                    "尚无可应用的本地主机读回结果。",
                    "There is no local host readback result to apply yet.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        match self.local_hosts.unknown_mutation.clone() {
            Some(LocalHostUnknownMutation::Save { profile_id })
                if snapshot.profile.id == profile_id =>
            {
                cx.emit(saved_selection_event(SavedSelectionTarget::LocalProfile(
                    snapshot.profile.id.clone(),
                )));
                self.local_hosts.editor = Some(self.make_local_host_editor(
                    profile_to_draft(&snapshot.profile),
                    Some(snapshot.revision.clone()),
                    LocalHostEditorMode::Edit,
                    window,
                    cx,
                ));
                self.active_editor_kind = Some(ConnectionsEditorKind::Local);
                self.refresh_local_shell_candidates(cx);
                self.local_hosts.selected_id = Some(snapshot.profile.id.clone());
                let mut visible_snapshot = snapshot.clone();
                visible_snapshot.profile.env.clear();
                self.local_hosts.selected = Some(visible_snapshot);
                self.clear_local_host_unknown();
                self.status = Some(crate::locale::text(
                    "已采用当前磁盘版本；未重放上次保存。",
                    "The current stored version is now loaded; the previous save was not replayed.",
                ).to_string());
            }
            Some(LocalHostUnknownMutation::Delete { profile_id, .. })
                if snapshot.profile.id == profile_id =>
            {
                self.local_hosts.selected_id = Some(profile_id.clone());
                self.local_hosts.selected = Some(snapshot.clone());
                self.local_hosts.pending_delete = None;
                self.clear_local_host_unknown();
                self.status = Some(crate::locale::text(
                    "本地主机仍存在；如需删除，请重新发起并确认。",
                    "The local host still exists. Start and confirm a new delete request if needed.",
                ).to_string());
            }
            _ => {
                self.status = Some(
                    crate::locale::text(
                        "读回目标与待核对操作不匹配，仍保持写入封锁。",
                        "The readback does not match the pending operation; writes remain blocked.",
                    )
                    .to_string(),
                );
            }
        }
        cx.notify();
    }

    /// The user explicitly chooses to keep the draft after read-back; bind the next CAS to the read-back revision instead of replaying the stale request.
    pub(super) fn continue_local_host_with_draft(&mut self, cx: &mut Context<Self>) {
        if !self.local_hosts.save_outcome_unknown || self.local_hosts.operation_in_progress() {
            return;
        }
        let Some(operation) = self.local_hosts.unknown_mutation.clone() else {
            return;
        };
        match operation {
            LocalHostUnknownMutation::Save { profile_id } => {
                let latest = self
                    .local_hosts
                    .unknown_readback
                    .as_ref()
                    .filter(|row| row.profile.id == profile_id)
                    .cloned();
                let missing = self.local_hosts.unknown_target_missing;
                let Some(editor) = self.local_hosts.editor.as_mut() else {
                    return;
                };
                if let Some(latest) = latest {
                    editor.revision = Some(latest.revision);
                } else if missing {
                    editor.revision = None;
                } else {
                    self.status = Some(crate::locale::text(
                        "请先读回本地主机，确认当前版本后再继续。",
                        "Read the local host back and confirm its current version before continuing.",
                    ).to_string());
                    cx.notify();
                    return;
                }
                self.clear_local_host_unknown();
                self.status = Some(crate::locale::text(
                    "读回已完成；草稿保留。再次点击保存会创建新的 CAS 写入。",
                    "Readback is complete and the draft is preserved. Saving again will start a new CAS write.",
                ).to_string());
            }
            LocalHostUnknownMutation::Delete { .. } => {
                self.status = Some(crate::locale::text(
                    "删除操作不能从旧确认自动重试；请先采用读回版本，再重新发起删除。",
                    "A delete confirmation is never retried. Apply the readback, then start a new delete request.",
                ).to_string());
                cx.notify();
                return;
            }
        }
        cx.notify();
    }

    /// Respect the shared editor gate before create, edit, or duplicate; dirty input is handled by the root confirmation popup before the action continues.
    pub(crate) fn begin_create_local_host(
        &mut self,
        group_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_local_host_action(LocalHostPendingAction::Create(group_id), window, cx);
    }

    /// Re-read the latest revision by stable Profile ID, then create the CAS-protected editor.
    pub(crate) fn begin_edit_local_host(
        &mut self,
        profile_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_local_host_action(LocalHostPendingAction::Edit(profile_id), window, cx);
    }

    /// Duplication inherits only visible config fields, generates a new ID, and inherits neither the default flag nor the original revision.
    pub(crate) fn begin_duplicate_local_host(
        &mut self,
        profile_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_local_host_action(LocalHostPendingAction::Duplicate(profile_id), window, cx);
    }

    /// Selection state only binds real Profile IDs; while a remote save awaits verification, the unified editor stays visible so the recovery entry is never hidden.
    /// @author kongweiguang
    pub(crate) fn select_local_host(
        &mut self,
        profile_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_host_editor_replacement(cx) {
            return;
        }
        if self.local_hosts.mutation_blocked() {
            self.status = Some(crate::locale::text(
                "本地主机操作正在保存或等待核对，暂不能切换。",
                "A local host operation is saving or awaiting reconciliation; switching is unavailable.",
            ).to_string());
            cx.notify();
            return;
        }
        if self.local_hosts.editor.is_some() && self.local_host_is_dirty(cx) {
            self.local_hosts.pending_action = Some(LocalHostPendingAction::Select(profile_id));
            self.begin_editor_discard_confirmation(window, cx);
            self.status = Some(
                crate::locale::text(
                    "本地主机尚未保存；确认放弃后再切换。",
                    "The local host has unsaved changes. Confirm discard before switching.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        self.cancel_local_host_background_requests();
        self.local_hosts.editor = None;
        self.active_editor_kind = None;
        self.load_local_host_selection(profile_id, cx);
    }

    /// Connecting from navigation details only emits the Profile ID; Root resolves the native LocalSessionTarget via ProfileService.
    pub(super) fn request_connect_local_host(
        &mut self,
        profile_id: String,
        cx: &mut Context<Self>,
    ) {
        if self.local_hosts.save_outcome_unknown {
            self.status = Some(
                crate::locale::text(
                    "本地主机写入结果尚未核对，暂不能从该条目启动。",
                    "The local host write is not reconciled yet, so it cannot be launched now.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if !self
            .local_hosts
            .rows
            .iter()
            .any(|row| row.profile.id == profile_id)
        {
            self.status = Some(
                crate::locale::text(
                    "本地主机已不在当前列表，请刷新后重试。",
                    "The local host is no longer in the current list. Refresh and try again.",
                )
                .to_string(),
            );
            self.reload_local_hosts(cx);
            return;
        }
        cx.emit(ConnectionsEvent::ConnectLocalProfileRequested { profile_id });
    }

    /// Select the properties/terminal section and focus the error input of the same editor next frame, avoiding late focus callbacks after close.
    /// @author kongweiguang
    fn set_local_host_validation(
        &mut self,
        message: String,
        field: Option<LocalHostValidationField>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.local_hosts.editor.as_mut() else {
            self.status = Some(message);
            cx.notify();
            return;
        };
        editor.validation_issue = Some(message.clone());
        editor.validation_field = field;
        if let Some(field) = field {
            editor.section = field.section();
        }
        let focus = field.map(|field| local_host_focus_handle(editor, field, cx));
        let editor_name_id = editor.name.entity_id();
        let generation = self.local_hosts.editor_generation;
        self.status = Some(message.clone());
        self.local_hosts.status = self.status.clone();
        if let Some(focus) = focus {
            let panel_entity = cx.entity().clone();
            window.on_next_frame(move |window, app| {
                panel_entity.update(app, |panel, cx| {
                    if panel.pending_editor_discard || panel.presentation.shows_group_editor() {
                        return;
                    }
                    let Some(editor) = panel.local_hosts.editor.as_ref() else {
                        return;
                    };
                    if panel.local_hosts.editor_generation != generation
                        || editor.name.entity_id() != editor_name_id
                        || editor.validation_issue.as_deref() != Some(message.as_str())
                        || editor.validation_field != field
                    {
                        return;
                    }
                    window.focus(&focus, cx);
                });
            });
        }
        cx.notify();
    }

    /// Save must wait for the selected launch configuration to finish projecting before freezing the same draft; host and encrypted environment share revision and recovery gates.
    /// @author kongweiguang
    pub(super) fn save_local_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.refuse_conflict_reload_mutation(cx) {
            return;
        }
        if self.saving || self.save_outcome_unknown {
            self.status = Some(crate::locale::text(
                "远程主机保存仍在处理或结果待核对，暂不能提交本地主机。",
                "A remote host save is active or unresolved, so a local host cannot be saved yet.",
            ).to_string());
            cx.notify();
            return;
        }
        if self.local_hosts.mutation_blocked() {
            self.status = Some(
                crate::locale::text(
                    "本地主机操作尚未完成或结果未知；请等待或先读回核对。",
                    "A local host operation is active or unresolved. Wait or read it back first.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            self.status = Some(
                crate::locale::text(
                    "配置处于只读恢复模式，暂不能保存本地主机。",
                    "Configuration is read-only during recovery; local hosts cannot be saved.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let Some(editor) = self.local_hosts.editor.as_ref() else {
            return;
        };
        if editor.group_id.as_deref().is_some_and(|id| {
            self.group_revision.is_none() || !self.groups.iter().any(|group| group.id == id)
        }) {
            self.set_local_host_validation(
                crate::locale::text(
                    "所选分组无法核实；请刷新分组或选择未分组。",
                    "The selected group could not be verified. Refresh groups or choose Ungrouped.",
                )
                .to_string(),
                Some(LocalHostValidationField::Group),
                window,
                cx,
            );
            return;
        }
        let Some(editor) = self.local_hosts.editor.as_ref() else {
            return;
        };
        let (draft, revision, profile_id) = match editor.draft(cx) {
            Ok(draft) => (draft, editor.revision.clone(), editor.profile_id.clone()),
            Err((field, message)) => {
                self.set_local_host_validation(message, Some(field), window, cx);
                return;
            }
        };
        if self.local_hosts.default_target_request.is_some() {
            self.local_hosts.status = Some(
                crate::locale::text(
                    "正在读取启动配置，请稍后保存。",
                    "The launch configuration is loading. Wait before saving.",
                )
                .to_string(),
            );
            self.status = self.local_hosts.status.clone();
            cx.notify();
            return;
        }
        if self
            .local_hosts
            .editor
            .as_ref()
            .is_some_and(|editor| !editor.needs_save(cx))
        {
            self.status = Some(
                crate::locale::text("没有待保存的修改。", "There are no changes to save.")
                    .to_string(),
            );
            cx.notify();
            return;
        }
        let draft = match local_host_draft(draft) {
            Ok(draft) => draft,
            Err(error) => {
                self.status = Some(super::panel::localized_error(&error));
                cx.notify();
                return;
            }
        };
        let service = self.hosts.clone();
        let executor = self.executor.clone();
        let id = profile_id.clone();
        self.local_hosts.invalidate_default_target_resolution();
        self.local_hosts.saving = true;
        self.sync_local_save_status(
            crate::locale::text("正在保存本地主机…", "Saving local host…").to_string(),
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move {
                    service
                        .save_local_host_recoverable(draft, revision, cancel)
                        .await
                })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                panel.finish_local_host_save(id, result, window, cx)
            });
        })
        .detach();
    }

    /// Save only establishes a new baseline after a real receipt; conflicts keep the draft, and unknown results forbid blind replay.
    /// Only on save success is the server snapshot set as the new baseline; conflicts and unknown results must keep the user draft.
    /// @author kongweiguang
    fn finish_local_host_save(
        &mut self,
        profile_id: String,
        result: Result<RecoverableLocalHostSaveOutcome, AppError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.local_hosts.saving = false;
        let (result, unknown_receipt) = match result {
            Ok(RecoverableLocalHostSaveOutcome::Saved {
                host,
                credential_cleanup,
            }) => (Ok((host, credential_cleanup)), false),
            Ok(RecoverableLocalHostSaveOutcome::OutcomeUnknown { error, recovery }) => {
                self.local_hosts.unknown_save_recovery = Some(recovery);
                (Err(error), true)
            }
            Err(error) => (Err(error), false),
        };
        match result {
            Ok((host, credential_cleanup)) => {
                let saved = local_host_projection(host, BTreeMap::new());
                let saved_profile_id = saved.profile.id.clone();
                self.local_hosts.selected_id = Some(saved_profile_id.clone());
                self.local_hosts.selected = Some(saved.clone());
                upsert_profile(&mut self.local_hosts.rows, saved);
                cx.emit(saved_selection_event(SavedSelectionTarget::LocalProfile(
                    saved_profile_id,
                )));
                self.local_hosts.pending_delete = None;
                self.close_unified_editor(window, cx);
                self.local_hosts.cleanup_pending =
                    matches!(credential_cleanup, CredentialCleanupStatus::Deferred { .. });
                let success_status = Self::local_cleanup_notice(
                    "本地主机已保存。",
                    "Local host saved.",
                    "本地主机已保存；",
                    "Local host saved; ",
                    credential_cleanup,
                );
                self.sync_local_save_status(success_status);
                self.reload_local_hosts(cx);
            }
            Err(error) => {
                if let Some(editor) = self.local_hosts.editor.as_mut() {
                    editor.external_conflict = error.public_code() == PublicErrorCode::Conflict;
                    editor.validation_issue = None;
                    editor.validation_field = None;
                }
                if unknown_receipt || error.public_code() == PublicErrorCode::OutcomeUnknown {
                    self.enter_local_unknown_mutation(
                        LocalHostUnknownMutation::Save { profile_id },
                        crate::locale::text(
                            "保存结果未知；草稿已保留。请先读回核对，不要直接重试。",
                            "The save result is unknown and the draft is preserved. Read it back before any retry.",
                        )
                        .to_string(),
                    );
                } else {
                    let message = super::panel::localized_error(&error);
                    let arguments_text = self
                        .local_hosts
                        .editor
                        .as_ref()
                        .map(|editor| editor.args.read(cx).value().to_string())
                        .unwrap_or_default();
                    let field = if error.public_code() == PublicErrorCode::Invalid {
                        let working_directory = self
                            .local_hosts
                            .editor
                            .as_ref()
                            .map(|editor| editor.cwd.read(cx).value().to_string())
                            .unwrap_or_default();
                        local_host_validation_field(
                            error.public_message(),
                            &arguments_text,
                            &working_directory,
                        )
                    } else {
                        None
                    };
                    if let Some(field) = field {
                        self.set_local_host_validation(message, Some(field), window, cx);
                    } else {
                        self.local_hosts.status = Some(message);
                    }
                    if error.public_code() == PublicErrorCode::Conflict {
                        self.reload_local_hosts(cx);
                    }
                }
                if self.status.as_ref() != self.local_hosts.status.as_ref() {
                    self.status = self.local_hosts.status.clone();
                }
            }
        }
        cx.notify();
    }

    /// The sole discard entry after root confirmation; if the original action was paused by the dirty gate, it continues safely.
    /// @author kongweiguang
    pub(super) fn discard_local_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.local_hosts.mutation_blocked() {
            return;
        }
        self.cancel_local_host_background_requests();
        self.local_hosts.editor = None;
        self.pending_editor_discard = false;
        self.active_editor_kind = None;
        let action = self.local_hosts.pending_action.take();
        self.local_hosts.status = None;
        self.status = None;
        cx.notify();
        if let Some(action) = action {
            self.execute_local_host_action(action, window, cx);
        }
    }

    /// "Keep editing" only cancels the pending intent, preserving input and the current editor, so stale actions are never triggered later.
    pub(super) fn keep_local_host_editor(&mut self) {
        self.local_hosts.pending_action = None;
    }

    /// Determine whether the current confirmation awaits local list navigation; once confirmed, this action only discards the local form and continues navigating.
    /// @author kongweiguang
    pub(super) fn has_pending_local_host_action(&self) -> bool {
        self.local_hosts.pending_action.is_some()
    }

    /// When the unified form closes, cancel local reads and default discovery, and discard local field entities and their potential environment secrets.
    /// Advance the generation before clearing fields, so late subscriptions and async receipts cannot reopen or overwrite a closed form.
    /// @author kongweiguang
    pub(super) fn clear_local_host_editor_for_unified_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_local_host_background_requests();
        self.local_hosts.cancel_editor_load();
        self.local_hosts.editor_generation = self.local_hosts.editor_generation.wrapping_add(1);
        if let Some(editor) = self.local_hosts.editor.as_ref() {
            editor.env.update(cx, |state, cx| {
                state.set_value(String::new(), window, cx);
            });
        }
        self.local_hosts.editor = None;
        self.local_hosts.pending_action = None;
        self.local_hosts.status = None;
    }

    /// Checking the editor is only for navigation close confirmation — raw input is read without triggering validation or persistence.
    pub(crate) fn local_host_is_dirty(&self, cx: &gpui_kit::App) -> bool {
        self.local_hosts
            .editor
            .as_ref()
            .is_some_and(|editor| editor.is_dirty(cx))
    }

    /// Fetch the latest versioned row before opening the delete confirmation; the confirmed target display name and revision must come from the same snapshot.
    /// Delete verification exclusively owns its generation, so directory refreshes and earlier list reads never invalidate each other leaving a busy state.
    /// @author kongweiguang
    pub(crate) fn request_delete_local_host(
        &mut self,
        profile_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.local_hosts.mutation_blocked()
            || self.configuration_mutation_busy
            || self.has_active_or_pending_deletion()
            || self.pending_external_username.is_some()
            || self.pending_external_password.is_some()
            || self.recovery.mode == ConfigurationMode::ReadOnlyRecovery
        {
            let message =
                if self.configuration_mutation_busy || self.has_active_or_pending_deletion() {
                    crate::locale::text(
                    "请先完成或取消当前删除确认，再执行其它删除操作。",
                    "Finish or cancel the current deletion confirmation before starting another.",
                )
                .to_string()
                } else {
                    crate::locale::text(
                        "当前配置状态不允许删除本地主机。",
                        "The current configuration state does not allow deleting this local host.",
                    )
                    .to_string()
                };
            self.emit_local_deletion_notice(message, cx);
            return;
        }
        if self.local_host_is_dirty(cx) {
            self.local_hosts.pending_action = Some(LocalHostPendingAction::Delete(profile_id));
            self.begin_editor_discard_confirmation(window, cx);
            self.emit_local_deletion_notice(
                crate::locale::text(
                    "请先处理本地编辑草稿，再确认删除。",
                    "Resolve the local editor draft before confirming deletion.",
                )
                .to_string(),
                cx,
            );
            return;
        }
        let service = self.hosts.clone();
        let executor = self.executor.clone();
        let generation = self.local_hosts.delete_check_generation.wrapping_add(1);
        self.local_hosts.delete_check_generation = generation;
        self.local_hosts.delete_checking = true;
        self.local_hosts.pending_delete = None;
        self.status = Some(
            crate::locale::text("正在核对删除目标…", "Checking the delete target…").to_string(),
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move {
                    let id = local_host_id(&profile_id)?;
                    Ok(service
                        .load_local_host(&id)
                        .await?
                        .map(|host| local_host_projection(host, BTreeMap::new())))
                })
                .await;
            let _ = this.update_in(cx, |panel, _window, cx| {
                if !panel.local_hosts.delete_checking
                    || panel.local_hosts.delete_check_generation != generation
                {
                    return;
                }
                panel.local_hosts.delete_checking = false;
                if panel.recovery.mode == ConfigurationMode::ReadOnlyRecovery
                    || panel.configuration_mutation_busy
                    || panel.has_active_or_pending_deletion()
                    || panel.editor_open()
                    || panel.presentation.shows_group_editor()
                    || panel.local_hosts.saving
                    || panel.local_hosts.save_outcome_unknown
                    || panel.pending_external_username.is_some()
                    || panel.pending_external_password.is_some()
                {
                    cx.notify();
                    return;
                }
                match result {
                    Ok(Some(snapshot)) => {
                        panel.local_hosts.pending_delete = Some(snapshot);
                        panel.status = None;
                    }
                    Ok(None) => {
                        panel.emit_local_deletion_notice(
                            crate::locale::text(
                                "本地主机已不存在，列表正在刷新。",
                                "The local host no longer exists. Refreshing the list.",
                            )
                            .to_string(),
                            cx,
                        );
                        panel.reload_local_hosts(cx);
                    }
                    Err(error) => {
                        panel.emit_local_deletion_notice(super::panel::localized_error(&error), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Cancel only revokes read-only intents; with credentials pending cleanup the confirmation may still close to show the recovery entry, while unknown writes retain context.
    /// @author kongweiguang
    pub(crate) fn cancel_delete_local_host(&mut self, cx: &mut Context<Self>) {
        if self.local_hosts.delete_checking {
            self.local_hosts.delete_check_generation =
                self.local_hosts.delete_check_generation.wrapping_add(1);
            self.local_hosts.delete_checking = false;
            self.local_hosts.pending_delete = None;
            self.status = None;
            cx.notify();
            return;
        }
        if !self.local_hosts.saving && !self.local_hosts.save_outcome_unknown {
            self.local_hosts.pending_delete = None;
            cx.notify();
        }
    }

    /// Only after root confirmation is deletion performed by the exact ID/revision in the confirmation snapshot; during list reads submission is refused consistently with the button state.
    /// @author kongweiguang
    pub(crate) fn confirm_delete_local_host(&mut self, cx: &mut Context<Self>) {
        if self.local_hosts.mutation_blocked()
            || self.local_hosts.loading
            || self.recovery.mode == ConfigurationMode::ReadOnlyRecovery
        {
            return;
        }
        let Some(pending) = self.local_hosts.pending_delete.clone() else {
            return;
        };
        let profile_id = pending.profile.id.clone();
        let revision = pending.revision.clone();
        let service = self.hosts.clone();
        let executor = self.executor.clone();
        self.local_hosts.saving = true;
        self.status =
            Some(crate::locale::text("正在删除本地主机…", "Deleting local host…").to_string());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let expected_revision = revision.clone();
            let id = profile_id.clone();
            let result = executor
                .run(move |_| async move {
                    let id = local_host_id(&id)?;
                    service.delete_local_host(&id, &expected_revision).await
                })
                .await;
            let _ = this.update_in(cx, |panel, _window, cx| {
                panel.finish_local_host_delete(profile_id, revision, result, cx)
            });
        })
        .detach();
    }

    /// Delete receipts distinguish success, CAS conflict, and unknown result; only a successful read-back releases the unknown-delete gate.
    fn finish_local_host_delete(
        &mut self,
        profile_id: String,
        revision: ConfigRevision,
        result: Result<HostDeletionReceipt, AppError>,
        cx: &mut Context<Self>,
    ) {
        self.local_hosts.saving = false;
        match result {
            Ok(receipt) => {
                self.local_hosts.pending_delete = None;
                self.local_hosts
                    .rows
                    .retain(|row| row.profile.id != profile_id);
                if self.local_hosts.selected_id.as_deref() == Some(profile_id.as_str()) {
                    self.local_hosts.selected_id = None;
                    self.local_hosts.selected = None;
                }
                self.local_hosts.cleanup_pending = matches!(
                    receipt.credential_cleanup,
                    CredentialCleanupStatus::Deferred { .. }
                );
                let message = Self::local_cleanup_notice(
                    "本地主机已删除。",
                    "Local host deleted.",
                    "本地主机已删除；",
                    "Local host deleted; ",
                    receipt.credential_cleanup,
                );
                self.status = Some(message.clone());
                self.reload(cx);
                self.reload_local_hosts(cx);
                cx.emit(ConnectionsEvent::LocalHostDeletionFinished { message });
            }
            Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                let message = crate::locale::text(
                    "删除结果未知；请读回列表核对，不要重复确认。",
                    "The delete result is unknown. Read the list back; do not confirm again.",
                )
                .to_string();
                self.enter_local_unknown_mutation(
                    LocalHostUnknownMutation::Delete {
                        profile_id,
                        revision,
                    },
                    message.clone(),
                );
                self.status = Some(message);
            }
            Err(error) if error.public_code() == PublicErrorCode::NotFound => {
                self.local_hosts.pending_delete = None;
                let message = crate::locale::text(
                    "本地主机已不存在，列表正在刷新。",
                    "The local host no longer exists. Refreshing the list.",
                )
                .to_string();
                self.status = Some(message.clone());
                self.reload(cx);
                self.reload_local_hosts(cx);
                cx.emit(ConnectionsEvent::LocalHostDeletionFinished { message });
            }
            Err(error) => {
                self.local_hosts.pending_delete = None;
                let message = super::panel::localized_error(&error);
                self.status = Some(message.clone());
                if error.public_code() == PublicErrorCode::Conflict {
                    self.reload(cx);
                    self.reload_local_hosts(cx);
                }
                cx.emit(ConnectionsEvent::LocalHostDeletionFinished { message });
            }
        }
        self.local_hosts.status = self.status.clone();
        cx.notify();
    }

    /// Read host snapshots and template candidates separately; the host list never reads environment secrets, and the generation number prevents stale results from overwriting.
    fn load_local_profiles(&mut self, explicit_readback: bool, cx: &mut Context<Self>) {
        let Some(service) = self.local_hosts.service.clone() else {
            return;
        };
        let Some(generation) = self.local_hosts.begin_list_load(explicit_readback) else {
            return;
        };
        let executor = self.executor.clone();
        let hosts = self.hosts.clone();
        let operation = explicit_readback
            .then(|| self.local_hosts.unknown_mutation.clone())
            .flatten();
        let startup_recovery = !self.local_hosts.startup_recovery_checked && !explicit_readback;
        let cleanup_pending = explicit_readback && self.local_hosts.cleanup_pending;
        let recovery = explicit_readback
            .then(|| self.local_hosts.unknown_save_recovery.clone())
            .flatten();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move {
                    let startup_recovery = if startup_recovery {
                        Some(hosts.recover_pending_local_host_save().await)
                    } else {
                        None
                    };
                    let save_readback = match operation {
                        Some(LocalHostUnknownMutation::Save { profile_id }) => {
                            let id = local_host_id(&profile_id)?;
                            let current = hosts.load_local_host(&id).await?;
                            let current = match current {
                                Some(host) => {
                                    let env = hosts.read_local_environment(&host, &cancel).await?;
                                    Some(local_host_projection(host, env))
                                }
                                None => None,
                            };
                            let cleanup = match recovery {
                                Some(recovery) => {
                                    hosts.recover_unknown_local_host_save(&recovery).await?
                                }
                                None => hosts.recover_pending_local_host_save().await?,
                            };
                            ensure_local_cleanup_complete(cleanup)?;
                            Some(current)
                        }
                        Some(LocalHostUnknownMutation::Delete { profile_id, .. }) => {
                            let id = local_host_id(&profile_id)?;
                            let _ = hosts.load_local_host(&id).await?;
                            ensure_local_cleanup_complete(
                                hosts.recover_pending_local_host_save().await?,
                            )?;
                            None
                        }
                        None if cleanup_pending => {
                            ensure_local_cleanup_complete(
                                hosts.recover_pending_local_host_save().await?,
                            )?;
                            None
                        }
                        None => None,
                    };
                    let rows = hosts
                        .list_local_hosts()
                        .await?
                        .iter()
                        .cloned()
                        .map(|host| local_host_projection(host, BTreeMap::new()))
                        .collect();
                    let templates = service.list_profiles().await?;
                    Ok(LocalHostCatalogLoad {
                        rows,
                        templates,
                        save_readback,
                        startup_recovery,
                    })
                })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                if panel.local_hosts.generation != generation {
                    return;
                }
                panel.finish_local_profiles_load(result, explicit_readback, window, cx);
            });
        })
        .detach();
    }

    /// Atomically replace both directory projections; dirty edits keep their original values, and unknown writes still require explicit verification.
    fn finish_local_profiles_load(
        &mut self,
        result: Result<LocalHostCatalogLoad, AppError>,
        explicit_readback: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.local_hosts.loading = false;
        self.local_hosts.readback_in_progress = false;
        match result {
            Ok(LocalHostCatalogLoad {
                rows,
                templates,
                save_readback,
                startup_recovery,
            }) => {
                self.local_hosts.rows = rows;
                self.local_hosts.templates = templates;
                if let Some(recovery) = startup_recovery {
                    self.local_hosts.startup_recovery_checked = true;
                    match recovery {
                        Ok(CredentialCleanupStatus::Complete) => {
                            self.local_hosts.cleanup_pending = false;
                        }
                        Ok(CredentialCleanupStatus::Deferred { .. }) => {
                            self.local_hosts.cleanup_pending = true;
                            self.status = Some(
                                crate::locale::text(
                                    "本地主机旧凭据尚待清理，请点击核对后重试。",
                                    "Local host credentials still need cleanup. Review and retry.",
                                )
                                .to_string(),
                            );
                        }
                        Err(error) => {
                            self.local_hosts.cleanup_pending = true;
                            self.status = Some(super::panel::localized_error(&error));
                        }
                    }
                }
                self.local_hosts.selected = self
                    .local_hosts
                    .selected_id
                    .as_deref()
                    .and_then(|id| {
                        self.local_hosts
                            .rows
                            .iter()
                            .find(|row| row.profile.id == id)
                    })
                    .cloned();
                if let Some(editor) = self.local_hosts.editor.as_mut()
                    && let Some(current) = self
                        .local_hosts
                        .rows
                        .iter()
                        .find(|row| row.profile.id == editor.profile_id)
                {
                    editor.external_conflict = Some(&current.revision) != editor.revision.as_ref();
                }
                if explicit_readback {
                    if save_readback.is_some() {
                        self.local_hosts.unknown_save_recovery = None;
                    }
                    if self.local_hosts.cleanup_pending && !self.local_hosts.save_outcome_unknown {
                        self.local_hosts.cleanup_pending = false;
                        self.status = Some(
                            crate::locale::text(
                                "本地主机凭据清理已完成。",
                                "Local host credential cleanup is complete.",
                            )
                            .to_string(),
                        );
                    } else {
                        self.reconcile_local_host_readback(save_readback, cx);
                    }
                } else if self
                    .local_hosts
                    .editor
                    .as_ref()
                    .is_some_and(|editor| editor.external_conflict)
                {
                    self.status = Some(crate::locale::text(
                        "本地主机已被外部修改；草稿已保留，保存前请先读取并核对。",
                        "The local host changed externally. The draft is preserved; read and reconcile before saving.",
                    ).to_string());
                }
            }
            Err(error) => {
                self.status = Some(super::panel::localized_error(&error));
                if explicit_readback {
                    if !self.local_hosts.cleanup_pending {
                        self.local_hosts.save_outcome_unknown = true;
                    }
                } else if !self.local_hosts.startup_recovery_checked {
                    self.local_hosts.cleanup_pending = true;
                }
            }
        }
        self.local_hosts.status = self.status.clone();
        cx.notify();
    }

    /// After explicit read-back, judge save/delete facts by stable ID and original revision — read-back never masquerades as a success receipt.
    fn reconcile_local_host_readback(
        &mut self,
        save_readback: Option<Option<VersionedProfile>>,
        cx: &mut Context<Self>,
    ) {
        let Some(operation) = self.local_hosts.unknown_mutation.clone() else {
            return;
        };
        match operation {
            LocalHostUnknownMutation::Save { profile_id } => {
                let Some(current) = save_readback else {
                    self.status = Some(
                        crate::locale::text(
                            "恢复读回未完成，请重新核对。",
                            "Recovery readback is incomplete; review it again.",
                        )
                        .to_string(),
                    );
                    cx.notify();
                    return;
                };
                if current
                    .as_ref()
                    .is_some_and(|row| row.profile.id != profile_id)
                {
                    self.status = Some(
                        crate::locale::text(
                            "恢复读回目标不匹配，写入保持暂停。",
                            "The recovery target does not match. Writes remain paused.",
                        )
                        .to_string(),
                    );
                    cx.notify();
                    return;
                }
                self.local_hosts.unknown_readback = current.clone();
                self.local_hosts.unknown_target_missing = current.is_none();
                self.status = Some(match current {
                    Some(_) => crate::locale::text(
                        "已读回目标本地主机；请选择采用当前版本，或明确保留草稿后重新比较保存。",
                        "The local host was read back. Choose the current version or explicitly keep the draft for a fresh compare-and-save.",
                    ).to_string(),
                    None => crate::locale::text(
                        "读回列表中未找到目标 ID；草稿仍保留，需明确选择后续操作。",
                        "The target ID was not found in the readback list. The draft is preserved; choose the next action explicitly.",
                    ).to_string(),
                });
            }
            LocalHostUnknownMutation::Delete {
                profile_id,
                revision,
            } => {
                let current = self
                    .local_hosts
                    .rows
                    .iter()
                    .find(|row| row.profile.id == profile_id)
                    .cloned();
                match current {
                    None => {
                        self.local_hosts.pending_delete = None;
                        self.local_hosts.unknown_readback = None;
                        self.local_hosts.unknown_target_missing = true;
                        self.clear_local_host_unknown();
                        if self.local_hosts.selected_id.as_deref() == Some(profile_id.as_str()) {
                            self.local_hosts.selected_id = None;
                            self.local_hosts.selected = None;
                        }
                        self.status = Some(crate::locale::text(
                            "读回确认本地主机已不存在；删除结果已核实。",
                            "Readback confirms the local host is absent; the delete result is reconciled.",
                        ).to_string());
                    }
                    Some(snapshot) if snapshot.revision == revision => {
                        self.local_hosts.pending_delete = None;
                        self.local_hosts.unknown_readback = Some(snapshot);
                        self.local_hosts.unknown_target_missing = false;
                        self.clear_local_host_unknown();
                        self.status = Some(crate::locale::text(
                            "读回确认本地主机仍存在；如需删除，请重新发起并确认。",
                            "Readback confirms the local host still exists. Start and confirm a new delete request if needed.",
                        ).to_string());
                    }
                    Some(snapshot) => {
                        self.local_hosts.pending_delete = None;
                        self.local_hosts.selected_id = Some(profile_id);
                        self.local_hosts.selected = Some(snapshot.clone());
                        self.local_hosts.unknown_readback = Some(snapshot);
                        self.local_hosts.unknown_target_missing = false;
                        self.clear_local_host_unknown();
                        self.status = Some(crate::locale::text(
                            "读回发现本地主机版本已变化；旧删除未重放，请重新核对目标。",
                            "Readback found a changed local host version. The old delete was not replayed; review the target again.",
                        ).to_string());
                    }
                }
            }
        }
        self.local_hosts.status = self.status.clone();
        cx.notify();
    }

    /// Clearing the unknown operation marker is only invoked by explicit post-read-back selection or confirmed actual state.
    fn clear_local_host_unknown(&mut self) {
        self.local_hosts.save_outcome_unknown = false;
        self.local_hosts.unknown_mutation = None;
        self.local_hosts.unknown_readback = None;
        self.local_hosts.unknown_target_missing = false;
        self.local_hosts.unknown_save_recovery = None;
    }

    /// Unified dirty gate; confirmation continues the original operation, cancellation keeps the draft and current Profile ID; the form is never switched during remote recovery.
    /// @author kongweiguang
    fn dispatch_local_host_action(
        &mut self,
        action: LocalHostPendingAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_host_editor_replacement(cx) {
            return;
        }
        if self.local_hosts.mutation_blocked() {
            self.status = Some(crate::locale::text(
                "本地主机正在保存或等待核对，当前操作暂不可用。",
                "The local host is saving or awaiting reconciliation; this action is unavailable.",
            ).to_string());
            cx.notify();
            return;
        }
        if self.local_host_is_dirty(cx) {
            self.local_hosts.pending_action = Some(action);
            self.begin_editor_discard_confirmation(window, cx);
            self.status = Some(crate::locale::text(
                "本地主机有未保存修改；确认放弃后继续刚才的操作。",
                "The local host has unsaved changes. Confirm discard to continue the requested action.",
            ).to_string());
            cx.notify();
            return;
        }
        self.cancel_local_host_background_requests();
        self.local_hosts.editor = None;
        self.active_editor_kind = None;
        self.execute_local_host_action(action, window, cx);
    }

    /// Create, re-read, select, or request deletion per explicit user intent — navigation actions never become implicit writes.
    /// @author kongweiguang
    fn execute_local_host_action(
        &mut self,
        action: LocalHostPendingAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reload_local_hosts(cx);
        match action {
            LocalHostPendingAction::Create(group_id) => {
                if group_id
                    .as_ref()
                    .is_some_and(|id| !self.groups.iter().any(|group| &group.id == id))
                {
                    self.status = Some(crate::locale::text(
                        "目标分组已不存在，请刷新分组后再新建本地主机。",
                        "The target group no longer exists. Refresh groups before creating the local host.",
                    ).to_string());
                    cx.notify();
                    return;
                }
                let sort_order = self
                    .local_hosts
                    .rows
                    .iter()
                    .map(|row| row.profile.sort_order)
                    .max()
                    .map_or(0, |order| order.saturating_add(1));
                let id = uuid::Uuid::new_v4().to_string();
                let draft = ProfileDraft {
                    id: Some(id),
                    name: crate::locale::text("本地终端", "Local terminal").to_string(),
                    shell: String::new(),
                    args: Vec::new(),
                    cwd: None,
                    env: BTreeMap::new(),
                    sidebar_group_id: group_id,
                    sort_order,
                };
                self.local_hosts.editor = Some(self.make_local_host_editor(
                    draft,
                    None,
                    LocalHostEditorMode::Create,
                    window,
                    cx,
                ));
                self.active_editor_kind = Some(ConnectionsEditorKind::Local);
                self.refresh_local_shell_candidates(cx);
                self.status = None;
                self.start_default_local_target_resolution(cx);
            }
            LocalHostPendingAction::Edit(profile_id) => {
                self.load_local_profile_editor(profile_id, LocalHostEditorMode::Edit, window, cx)
            }
            LocalHostPendingAction::Duplicate(profile_id) => self.load_local_profile_editor(
                profile_id,
                LocalHostEditorMode::Duplicate,
                window,
                cx,
            ),
            LocalHostPendingAction::Select(profile_id) => {
                self.load_local_host_selection(profile_id, cx)
            }
            LocalHostPendingAction::Delete(profile_id) => {
                self.request_delete_local_host(profile_id, window, cx)
            }
        }
        cx.notify();
    }

    /// Read the platform/default Profile target from ProfileService and prefill LocalSessionTarget; shell paths are never guessed.
    /// The default target is interpreted solely by ProfileService; async receipts only fill fields still matching the current intent.
    /// @author kongweiguang
    fn start_default_local_target_resolution(&mut self, cx: &mut Context<Self>) {
        self.resolve_local_profile_target(None, None, cx);
    }

    /// Re-read revision and encrypted environment by local host ID; any read failure keeps the original editor.
    /// Edit/duplicate/conflict re-reads must never write back with the navigation list's stale revision, nor lose the current draft on read failure.
    /// @author kongweiguang
    pub(super) fn load_local_profile_editor(
        &mut self,
        profile_id: String,
        mode: LocalHostEditorMode,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let service = self.hosts.clone();
        self.local_hosts.editor_load_generation =
            self.local_hosts.editor_load_generation.wrapping_add(1);
        let editor_load_generation = self.local_hosts.editor_load_generation;
        self.local_hosts.editor_load_pending = true;
        self.local_hosts.editor_load_error = None;
        self.local_hosts.editor_load_intent = Some(LocalHostEditorLoadIntent {
            profile_id: profile_id.clone(),
            mode,
            generation: editor_load_generation,
        });
        self.active_editor_kind = Some(ConnectionsEditorKind::Local);
        let executor = self.executor.clone();
        self.status =
            Some(crate::locale::text("正在读取本地主机…", "Loading local host…").to_string());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let requested_id = profile_id.clone();
            let result = executor
                .run(move |cancel| async move {
                    let id = local_host_id(&requested_id)?;
                    let Some(host) = service.load_local_host(&id).await? else {
                        return Ok(None);
                    };
                    let environment = service.read_local_environment(&host, &cancel).await?;
                    Ok(Some(local_host_projection(host, environment)))
                })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                if !panel
                    .local_hosts
                    .accepts_editor_load(&profile_id, mode, editor_load_generation)
                    || panel.active_editor_kind != Some(ConnectionsEditorKind::Local)
                {
                    return;
                }
                panel.local_hosts.editor_load_pending = false;
                if panel.conflict_reload_in_progress.as_ref()
                    == Some(&super::panel::ConflictReloadTarget::Local(profile_id.clone()))
                {
                    panel.conflict_reload_in_progress = None;
                }
                match result {
                    Ok(Some(snapshot)) => {
                        if snapshot.profile.id != profile_id {
                            let message = crate::locale::text(
                                "读取返回的 Profile ID 与请求不一致；原表单已保留，请重试。",
                                "The read returned a different Profile ID. The original form was preserved; retry the reload.",
                            ).to_string();
                            panel.local_hosts.editor_load_error = Some(message.clone());
                            panel.status = Some(message.clone());
                            panel.local_hosts.status = Some(message);
                            cx.notify();
                            return;
                        }
                        panel.local_hosts.editor_load_intent = None;
                        panel.local_hosts.editor_load_error = None;
                        let mut draft = profile_to_draft(&snapshot.profile);
                        let revision = if mode == LocalHostEditorMode::Edit {
                            Some(snapshot.revision.clone())
                        } else {
                            draft.id = Some(uuid::Uuid::new_v4().to_string());
                            draft.name = crate::locale::text(
                                format!("{} 副本", snapshot.profile.name),
                                format!("{} copy", snapshot.profile.name),
                            )
                            .to_string();
                            draft.sort_order = panel
                                .local_hosts
                                .rows
                                .iter()
                                .map(|row| row.profile.sort_order)
                                .max()
                                .map_or(0, |order| order.saturating_add(1));
                            None
                        };
                        let editor =
                            panel.make_local_host_editor(draft, revision, mode, window, cx);
                        if let Some(previous_editor) = panel.local_hosts.editor.as_ref() {
                            previous_editor.env.update(cx, |state, cx| {
                                state.set_value(String::new(), window, cx);
                            });
                        }
                        panel.invalidate_host_file_picker();
                        panel.local_hosts.editor = Some(editor);
                        panel.active_editor_kind = Some(ConnectionsEditorKind::Local);
                        panel.refresh_local_shell_candidates(cx);
                        panel.local_hosts.selected_id = Some(snapshot.profile.id.clone());
                        let mut visible_snapshot = snapshot;
                        visible_snapshot.profile.env.clear();
                        panel.local_hosts.selected = Some(visible_snapshot.clone());
                        upsert_profile(&mut panel.local_hosts.rows, visible_snapshot);
                        panel.status = None;
                    }
                    Ok(None) => {
                        let error = crate::locale::text(
                            "本地主机已不存在，列表正在刷新。",
                            "The local host no longer exists. Refreshing the list.",
                        )
                        .to_string();
                        panel.local_hosts.editor_load_error = Some(error.clone());
                        panel.status = Some(error);
                    }
                    Err(error) => {
                        let message = super::panel::localized_error(&error);
                        panel.local_hosts.editor_load_error = Some(message.clone());
                        panel.status = Some(message);
                    }
                }
                panel.local_hosts.status = panel.status.clone();
                cx.notify();
            });
        })
        .detach();
    }

    /// Read non-secret details by stable local host ID; template IDs are never interpreted as left-panel hosts.
    fn load_local_host_selection(&mut self, profile_id: Option<String>, cx: &mut Context<Self>) {
        let Some(profile_id) = profile_id else {
            self.local_hosts.selected_id = None;
            self.local_hosts.selected = None;
            self.local_hosts.pending_delete = None;
            cx.notify();
            return;
        };
        let service = self.hosts.clone();
        self.local_hosts.generation = self.local_hosts.generation.wrapping_add(1);
        let generation = self.local_hosts.generation;
        let executor = self.executor.clone();
        self.local_hosts.loading = true;
        self.local_hosts.selected_id = Some(profile_id.clone());
        self.local_hosts.selected = None;
        self.local_hosts.pending_delete = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move {
                    let id = local_host_id(&profile_id)?;
                    Ok(service
                        .load_local_host(&id)
                        .await?
                        .map(|host| local_host_projection(host, BTreeMap::new())))
                })
                .await;
            let _ = this.update_in(cx, |panel, _window, cx| {
                if panel.local_hosts.generation != generation {
                    return;
                }
                panel.local_hosts.loading = false;
                match result {
                    Ok(Some(snapshot)) => {
                        panel.local_hosts.selected_id = Some(snapshot.profile.id.clone());
                        panel.local_hosts.selected = Some(snapshot.clone());
                        upsert_profile(&mut panel.local_hosts.rows, snapshot);
                        panel.status = None;
                    }
                    Ok(None) => {
                        panel.local_hosts.selected_id = None;
                        panel.local_hosts.selected = None;
                        panel.status = Some(
                            crate::locale::text(
                                "本地主机已不存在，列表正在刷新。",
                                "The local host no longer exists. Refreshing the list.",
                            )
                            .to_string(),
                        );
                        panel.reload_local_hosts(cx);
                    }
                    Err(error) => panel.status = Some(super::panel::localized_error(&error)),
                }
                panel.local_hosts.status = panel.status.clone();
                cx.notify();
            });
        })
        .detach();
    }

    /// Create Kit input entities from ProfileDraft and bind group events; input subscriptions perform no IO.
    /// Control entities own uncommitted values and focus; their background requests are revoked before each editor replacement.
    /// @author kongweiguang
    fn make_local_host_editor(
        &mut self,
        draft: ProfileDraft,
        revision: Option<ConfigRevision>,
        mode: LocalHostEditorMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> LocalHostEditor {
        self.cancel_local_host_background_requests();
        self.local_hosts.editor_generation = self.local_hosts.editor_generation.wrapping_add(1);
        let generation = self.local_hosts.editor_generation;
        let profile_id = draft
            .id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let draft = ProfileDraft {
            id: Some(profile_id.clone()),
            ..draft
        };
        let baseline = LocalHostInputBaseline {
            name: draft.name.clone(),
            shell: draft.shell.clone(),
            cwd: draft.cwd.clone().unwrap_or_default(),
            args: format_list(&draft.args, ListSeparator::Lines),
            env: format_environment(&draft.env),
            group_id: draft.sidebar_group_id.clone(),
        };
        let name = create_input(
            window,
            cx,
            crate::locale::text("本地主机名称", "Local host name"),
            &draft.name,
            false,
        );
        let shell = create_input(
            window,
            cx,
            crate::locale::text("Shell 程序路径", "Shell program path"),
            &draft.shell,
            false,
        );
        let cwd = create_input(
            window,
            cx,
            crate::locale::text(
                "默认工作目录（可选）",
                "Default working directory (optional)",
            ),
            draft.cwd.as_deref().unwrap_or_default(),
            false,
        );
        let args = create_local_textarea(
            window,
            cx,
            crate::locale::text("每行一个参数", "One argument per line"),
            &baseline.args,
        );
        let env = create_local_textarea(
            window,
            cx,
            crate::locale::text("每行一个 KEY=VALUE", "One KEY=VALUE per line"),
            &baseline.env,
        );
        let group_select = cx.new(|cx| {
            SelectState::new(
                local_host_group_options(&self.groups, draft.sidebar_group_id.as_deref()),
                None,
                window,
                cx,
            )
        });
        group_select.update(cx, |state, cx| {
            state.set_selected_value(&draft.sidebar_group_id, window, cx)
        });
        let group_subscription = cx.subscribe(
            &group_select,
            move |panel, _, event: &SelectEvent<Vec<LocalHostGroupOption>>, cx| {
                if let SelectEvent::Confirm(Some(group_id)) = event
                    && panel.local_hosts.editor_generation == generation
                {
                    if let Some(editor) = panel.local_hosts.editor.as_mut() {
                        editor.group_id = group_id.clone();
                        editor.validation_issue = None;
                        editor.validation_field = None;
                    }
                    panel.refresh_local_host_dirty(cx);
                }
            },
        );
        let input_subscriptions = vec![
            subscribe_local_host_input(&name, generation, cx),
            subscribe_local_host_input(&shell, generation, cx),
            subscribe_local_host_input(&cwd, generation, cx),
            subscribe_local_host_textarea(&args, generation, cx),
            subscribe_local_host_textarea(&env, generation, cx),
        ];
        LocalHostEditor {
            profile_id,
            mode,
            section: LocalHostEditorSection::Properties,
            scroll_handle: ScrollHandle::new(),
            revision,
            name,
            group_select,
            shell,
            cwd,
            args,
            env,
            group_id: draft.sidebar_group_id,
            dirty: false,
            validation_issue: None,
            validation_field: None,
            external_conflict: false,
            baseline,
            sort_order: draft.sort_order,
            _group_subscription: group_subscription,
            _input_subscriptions: input_subscriptions,
        }
    }

    /// Input events only refresh dirty state and field hints; config writes never start from control subscriptions.
    /// @author kongweiguang
    fn refresh_local_host_dirty(&mut self, cx: &mut Context<Self>) {
        let dirty = self
            .local_hosts
            .editor
            .as_ref()
            .is_some_and(|editor| editor.is_dirty(cx));
        if let Some(editor) = self.local_hosts.editor.as_mut() {
            editor.dirty = dirty;
            editor.validation_issue = None;
            editor.validation_field = None;
        }
        cx.notify();
    }
}

/// Confirm background credential cleanup has finished; if deferred cleanup items remain, refuse to release the unknown-recovery gate.
/// @author kongweiguang
fn ensure_local_cleanup_complete(status: CredentialCleanupStatus) -> Result<(), AppError> {
    if matches!(status, CredentialCleanupStatus::Deferred { .. }) {
        return Err(AppError::infrastructure(
            "本地主机恢复凭据清理尚未完成，请重新核对",
        ));
    }
    Ok(())
}

/// Uniformly construct multiline input entities that keep Tab navigation and backfill initial values.
/// @author kongweiguang
fn create_local_textarea(
    window: &mut Window,
    cx: &mut Context<ConnectionsPanel>,
    placeholder: SharedString,
    value: &str,
) -> Entity<TextareaState> {
    let textarea = cx.new(|cx| {
        // Fixed-height form fields keep Tab / Shift-Tab focus navigation, so switching to PlainText never swallows Tab.
        TextareaState::new(window, cx)
            .placeholder(placeholder)
            .tab_indent(false)
    });
    textarea.update(cx, |state, cx| {
        state.set_value(value.to_owned(), window, cx)
    });
    textarea
}

/// Single-line fields only trigger draft dirty computation; save logic always constructs the full typed DTO from the current Entity.
fn subscribe_local_host_input(
    input: &Entity<InputState>,
    generation: u64,
    cx: &mut Context<ConnectionsPanel>,
) -> Subscription {
    cx.subscribe(input, move |panel, _, event: &InputEvent, cx| {
        if matches!(event, InputEvent::Change)
            && panel.local_hosts.editor_generation == generation
            && !panel.local_hosts.mutation_blocked()
        {
            panel.refresh_local_host_dirty(cx);
        }
    })
}

/// Multiline arguments and environment variables keep raw newlines; blank-line interpretation is centralized in the pure parser, not UI text controls.
fn subscribe_local_host_textarea(
    input: &Entity<TextareaState>,
    generation: u64,
    cx: &mut Context<ConnectionsPanel>,
) -> Subscription {
    cx.subscribe(input, move |panel, _, event: &InputEvent, cx| {
        if matches!(event, InputEvent::Change)
            && panel.local_hosts.editor_generation == generation
            && !panel.local_hosts.mutation_blocked()
        {
            panel.refresh_local_host_dirty(cx);
        }
    })
}

/// Split a saved Profile into form fields; the default flag is held independently by ProfileService/CAS and never enters the draft.
fn profile_to_draft(profile: &TerminalProfile) -> ProfileDraft {
    ProfileDraft {
        id: Some(profile.id.clone()),
        name: profile.name.clone(),
        shell: profile.shell.clone(),
        args: profile.args.clone(),
        cwd: profile.cwd.clone(),
        env: profile.env.clone(),
        sidebar_group_id: profile.sidebar_group_id.clone(),
        sort_order: profile.sort_order,
    }
}

/// Keep the line-per-line input habit, with quoted items representing empty values and multiline arguments; Windows paths inside quotes are never escaped.
fn parse_profile_arguments(source: &str) -> Result<Vec<String>, String> {
    parse_list(source, ListSeparator::Lines).map_err(|_| {
        crate::locale::text(
            "启动参数的双引号未配对或末尾有多余内容；项内双引号请写成两个。",
            "Argument quotes are incomplete or followed by extra text. Double any quote inside an item.",
        ).to_string()
    })
}

/// A whole KEY=VALUE line may be quoted to preserve multiline values; only the first equals sign splits, and duplicate or illegal keys require user correction.
fn parse_profile_environment(source: &str) -> Result<BTreeMap<String, String>, String> {
    let mut values = BTreeMap::new();
    let records = parse_list(source, ListSeparator::Lines).map_err(|_| {
        crate::locale::text(
            "环境变量的双引号未配对或末尾有多余内容；请引用完整的 KEY=VALUE 项。",
            "Environment quotes are incomplete or followed by extra text. Quote the whole KEY=VALUE item.",
        ).to_string()
    })?;
    for (index, raw_line) in records.iter().enumerate() {
        if raw_line.trim().is_empty() {
            continue;
        }
        let Some((key, value)) = raw_line.split_once('=') else {
            return Err(crate::locale::text(
                format!("第 {} 项需要使用 KEY=VALUE 格式。", index + 1),
                format!("Item {} must use KEY=VALUE format.", index + 1),
            )
            .to_string());
        };
        if key.is_empty() || key.contains('\0') || value.contains('\0') {
            return Err(crate::locale::text(
                format!("第 {} 项包含无效环境变量名或不可表示字符。", index + 1),
                format!("Item {} contains an invalid environment variable name or unsupported character.", index + 1),
            ).to_string());
        }
        if values.insert(key.to_owned(), value.to_owned()).is_some() {
            return Err(crate::locale::text(
                format!("第 {} 项重复定义环境变量“{}”。", index + 1, key),
                format!("Item {} repeats environment variable “{}”.", index + 1, key),
            )
            .to_string());
        }
    }
    Ok(values)
}

/// A blank working directory only means inherit/do-not-override — meaningless empty paths are never persisted.
fn optional_path(value: &str) -> Option<String> {
    (!value.trim().is_empty()).then(|| value.to_owned())
}

/// Quote the whole record rather than escaping values separately, so multiline values and equals signs round-trip losslessly into the same editing format.
fn format_environment(values: &BTreeMap<String, String>) -> String {
    let records = values
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>();
    format_list(&records, ListSeparator::Lines)
}

/// Take the current input as baseline, invoked only after ProfileService explicitly returns a valid default target.
fn read_editor_baseline(
    editor: &LocalHostEditor,
    cx: &Context<ConnectionsPanel>,
) -> LocalHostInputBaseline {
    LocalHostInputBaseline {
        name: editor.name.read(cx).value().to_string(),
        shell: editor.shell.read(cx).value().to_string(),
        cwd: editor.cwd.read(cx).value().to_string(),
        args: editor.args.read(cx).value().to_string(),
        env: editor.env.read(cx).value().to_string(),
        group_id: editor.group_id.clone(),
    }
}

/// Name the type after the Profile file field order, so the default-target conversion interface never repeatedly expands composite tuples.
type LocalHostProfileFields = (
    String,
    Vec<String>,
    Option<String>,
    BTreeMap<String, String>,
);

/// Convert the platform target into file-able UTF-8 Profile fields; inexpressible OS strings are never lossy-converted.
fn local_target_to_profile_fields(
    target: LocalSessionTarget,
) -> Result<LocalHostProfileFields, String> {
    let shell = target.program.into_string().map_err(|_| crate::locale::text(
        "系统默认 Shell 包含不可表示字符，请手动填写程序路径。",
        "The default shell contains characters that cannot be represented. Enter its path manually.",
    ).to_string())?;
    let args = target
        .args
        .into_iter()
        .map(|arg| {
            arg.into_string().map_err(|_| {
                crate::locale::text(
        "默认终端参数包含不可表示字符，请手动填写。",
        "Default terminal arguments contain unrepresentable characters. Enter them manually.",
    ).to_string()
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let cwd = target
        .working_directory
        .map(|path| {
            path.into_os_string().into_string().map_err(|_| {
                crate::locale::text(
        "默认工作目录包含不可表示字符，请手动填写。",
        "The default working directory contains unrepresentable characters. Enter it manually.",
    ).to_string()
            })
        })
        .transpose()?;
    let mut env = BTreeMap::new();
    for (key, value) in target.environment {
        let key = key.into_string().map_err(|_| {
            crate::locale::text(
                "默认环境变量名包含不可表示字符。",
                "A default environment variable name contains unrepresentable characters.",
            )
            .to_string()
        })?;
        let value = value.into_string().map_err(|_| {
            crate::locale::text(
                "默认环境变量值包含不可表示字符。",
                "A default environment variable value contains unrepresentable characters.",
            )
            .to_string()
        })?;
        env.insert(key, value);
    }
    Ok((shell, args, cwd, env))
}

/// New Profile insert/save receipts update the existing order; a list display or stale snapshot never masquerades as a successful disk save.
fn upsert_profile(rows: &mut Vec<VersionedProfile>, row: VersionedProfile) {
    if let Some(existing) = rows
        .iter_mut()
        .find(|existing| existing.profile.id == row.profile.id)
    {
        *existing = row;
    } else {
        rows.push(row);
    }
    rows.sort_by(|left, right| {
        left.profile
            .sort_order
            .cmp(&right.profile.sort_order)
            .then_with(|| {
                left.profile
                    .name
                    .to_lowercase()
                    .cmp(&right.profile.name.to_lowercase())
            })
            .then_with(|| left.profile.id.cmp(&right.profile.id))
    });
}

#[cfg(test)]
#[path = "../../../tests/unit/connections_local_hosts.rs"]
mod tests;
