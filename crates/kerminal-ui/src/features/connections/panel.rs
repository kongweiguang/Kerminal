//! Connect to navigation status, asynchronous use cases, and host lifecycle events.
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use gpui_kit::{
    AppContext as _, Context, Entity, EntityId, EventEmitter, FocusHandle, Focusable, SharedString,
    Window, component::input::InputState,
};
use kerminal_core::model::{
    connections::{CredentialRef, RemoteProtocol, SshAuthentication},
    files::FileEndpoint,
    identity::HostId,
    preferences::{ConfigRevision, ConfigurationMode, ConfigurationRecoveryState},
    sessions::{SessionTarget, SshSessionTarget, TelnetSessionTarget},
};
use kerminal_core::{
    AppError, ApplicationTaskExecutor, ConfigurationChangeService, ProfileService, PublicErrorCode,
    configuration_changes::{ConfigurationChangeEvent, ConfigurationChangeMessage},
    connections::{
        KnownHostsRepository, RdpClientLifecycle, RdpLaunchId, RdpLaunchReceipt, RdpLaunchRequest,
        RdpLaunchService, RdpLaunchStatus, RdpLaunchStatusService, SerialPortDescriptor,
        SerialPortService, SshConfigImportService, UnknownHostKey,
        host_types::{PluginHostOpenIntent, PluginHostService},
        management::{
            CredentialCleanupStatus, HostAuthenticationMode, HostCredentialChange,
            HostCredentialSlot, HostDeletionReceipt, HostDraft, HostGroup,
            HostGroupCascadeDeletionReceipt, HostGroupDeletionReceipt, HostGroupDraft,
            HostGroupSnapshot, HostManagementService, HostSaveRecoveryToken, ManagedHost,
            RdpClientMode, RdpDisplayOptions, RdpSharedFolder, RecoverableHostSaveOutcome,
        },
        probe::{
            ConnectionProbeOutcome, ConnectionProbeRequest, ConnectionProbeService, ProbeField,
        },
    },
    platform::external_launch::{
        ExternalLaunchRequest, ExternalLaunchService, ExternalRoutedTarget,
    },
};
use tokio_util::sync::CancellationToken;

/// After the host saves successfully, the directory generation is advanced, ensuring that the asynchronous snapshots started before saving cannot be overwritten with the old list.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct HostSnapshotReadGeneration(u64);

impl HostSnapshotReadGeneration {
    /// When reading starts, the current generation is captured; only data that still belongs to the current generation can be displayed in the UI snapshot when the reading is completed.
    ///
    /// @author kongweiguang
    fn capture(&self) -> u64 {
        self.0
    }

    /// Only proceeds after receiving confirmation that the save operation has been successfully completed. This prevents earlier readings from overwriting the locally injected commit results.
    ///
    /// @author kongweiguang
    fn invalidate_after_confirmed_save(&mut self) {
        self.0 = self.0.wrapping_add(1);
    }

    /// The directed read-back is an authoritative snapshot of the current HostId. Any directory reads that are initiated before saving cannot overwrite it.
    /// @author kongweiguang
    fn invalidate_after_authoritative_readback(&mut self) {
        self.0 = self.0.wrapping_add(1);
    }

    /// The reads that start before saving can only be discarded and reread. Updates to the host, group, or their revisions are not allowed.
    ///
    /// @author kongweiguang
    fn accepts(&self, read_generation: u64) -> bool {
        self.0 == read_generation
    }
}

/// The confirmation of the same HostId will replace the old entry. For new hosts, the entries will be added to the currently visible snapshot for subsequent pre-checking purposes.
///
/// @author kongweiguang
fn upsert_saved_host_row(rows: &mut Vec<ManagedHost>, saved_host: ManagedHost) {
    rows.retain(|row| row.id != saved_host.id);
    rows.push(saved_host);
}

/// Only the snapshot of the currently reading complete host/group will be committed; late readings cannot briefly overwrite the rows saved in the host.
///
/// @author kongweiguang
fn apply_host_snapshot_read_if_current(
    generation: &HostSnapshotReadGeneration,
    read_generation: u64,
    rows: &mut Vec<ManagedHost>,
    groups: &mut Vec<HostGroup>,
    group_revision: &mut Option<ConfigRevision>,
    loaded_rows: Vec<ManagedHost>,
    loaded_groups: HostGroupSnapshot,
) -> bool {
    if !generation.accepts(read_generation) {
        return false;
    }
    *rows = loaded_rows;
    *groups = loaded_groups.groups;
    *group_revision = loaded_groups.revision;
    true
}
use super::{
    form::{
        HostEditor, HostEditorField, HostEditorSection, HostEditorValidationIssue, clear_textarea,
        create_input, set_input_placeholder,
    },
    host_key_dialog::{
        HostKeyChallenge, HostKeyChallengeKind, HostKeyDecision, HostKeyIssue,
        host_key_issue_from_error, open_host_key_dialog, record_and_verify_unknown_host_key,
    },
};
use crate::primitives::RequestGate;

/// The field categories correspond one-to-one with the actual input handles. Errors in width, height, and directory names should not be attributed to the same partition.
/// @author kongweiguang
fn editor_validation_focus_handle(
    editor: &HostEditor,
    field: HostEditorField,
    cx: &gpui_kit::App,
) -> Option<FocusHandle> {
    let focus = match field {
        HostEditorField::Name => editor.inputs.name.read(cx).focus_handle(cx),
        HostEditorField::Group => editor.group_select.read(cx).focus_handle(cx),
        HostEditorField::Host => editor.inputs.host.read(cx).focus_handle(cx),
        HostEditorField::Port => editor.inputs.port.read(cx).focus_handle(cx),
        HostEditorField::Username => editor.inputs.username.read(cx).focus_handle(cx),
        HostEditorField::Authentication => match editor.authentication_mode {
            HostAuthenticationMode::Password => editor.inputs.secret.read(cx).focus_handle(cx),
            HostAuthenticationMode::PrivateKey => editor.private_key_focus_handle(cx),
            HostAuthenticationMode::Agent | HostAuthenticationMode::NoAuth => return None,
        },
        HostEditorField::PrivateKey => editor.private_key_focus_handle(cx),
        HostEditorField::Note => editor.inputs.note.read(cx).focus_handle(cx),
        HostEditorField::SerialBaud => editor.inputs.serial_baud.read(cx).focus_handle(cx),
        HostEditorField::Network => editor.inputs.connect_timeout.read(cx).focus_handle(cx),
        HostEditorField::Terminal => editor.inputs.term.read(cx).focus_handle(cx),
        HostEditorField::Transfer => editor.inputs.sftp_concurrency.read(cx).focus_handle(cx),
        HostEditorField::SftpRemoteDirectory => editor
            .inputs
            .sftp_remote_directory
            .read(cx)
            .focus_handle(cx),
        HostEditorField::Display => editor.inputs.rdp_width.read(cx).focus_handle(cx),
        HostEditorField::RdpWidth => editor.inputs.rdp_width.read(cx).focus_handle(cx),
        HostEditorField::RdpHeight => editor.inputs.rdp_height.read(cx).focus_handle(cx),
        HostEditorField::Proxy => editor.inputs.proxy_host.read(cx).focus_handle(cx),
        HostEditorField::JumpHosts => {
            return editor
                .jumps
                .first()
                .map(|jump| jump.host.read(cx).focus_handle(cx));
        }
        HostEditorField::Tags => editor.inputs.tags.read(cx).focus_handle(cx),
    };
    Some(focus)
}

/// The connection panel only displays events with clearly defined host/source identifiers. The Root cannot make assumptions about the connection target based on the current tab displayed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionsEvent {
    OpenProfileSettings,
    PickHostFile {
        generation: u64,
        target: HostFilePickerTarget,
    },
    HostSelected {
        host_id: HostId,
    },
    HostSaved {
        host_id: HostId,
    },
    PluginHostSaved {
        host_id: HostId,
    },
    LocalProfileSaved {
        profile_id: String,
    },
    ConnectRequested {
        host_id: HostId,
        target: SessionTarget,
        intent_id: Option<String>,
    },
    ConnectLocalProfileRequested {
        profile_id: String,
    },
    SftpOpenStarted {
        request_id: String,
    },
    SftpHostCreationSaved {
        request_id: String,
        host_id: HostId,
        can_open_sftp: bool,
    },
    SftpHostCreationCancelled {
        request_id: String,
    },
    SftpTransferTabOpenStarted {
        request_id: String,
    },
    OpenSftpRequested {
        request_id: String,
        endpoint: FileEndpoint,
        initial_local_directory: Option<std::path::PathBuf>,
    },
    /// The file panel only allows for the re-entry of explicit requests. The host selected in the shared workspace or sidebar remains unchanged.
    SftpSelectionReady {
        request_id: String,
        endpoint: FileEndpoint,
        initial_local_directory: Option<PathBuf>,
    },
    /// Both the cancellation and failure of the request must release the Root queue; an empty reason indicates an explicit cancellation.
    SftpSelectionFinished {
        request_id: String,
        message: Option<String>,
        /// Another connection intent has taken over the pre-check channel, and the queue cannot immediately overwrite that intent.
        interrupted: bool,
    },
    CreateSftpTransferTabRequested {
        request_id: String,
        endpoint: FileEndpoint,
        title: String,
        initial_local_directory: Option<PathBuf>,
    },
    /// It clearly specifies the host identity, and the workspace is responsible for opening the built-in session tag associated with that host.
    RdpSessionRequested {
        host_id: HostId,
        title: String,
    },
    RdpLaunchCompleted {
        host_id: HostId,
        receipt: RdpLaunchReceipt,
    },
    RdpStatusChanged {
        message: String,
    },
    ExternalTargetReady {
        target: ExternalRoutedTarget,
    },
    ExternalTargetCancelled {
        host_id: HostId,
    },
    GroupRenameCancelled,
    GroupRenameSaved,
    HostDeletionDismissed,
    HostDeletionFinished {
        message: String,
    },
    GroupDeletionFinished {
        message: String,
    },
    LocalHostDeletionFinished {
        message: String,
    },
    DeletionNotice {
        message: String,
    },
}

/// The intention to select a navigation item is only announced when it is confirmed to be written to the database, or when a read-back operation is explicitly performed. Refreshing an ordinary list does not affect the user’s selection.
/// @author kongweiguang
pub(super) fn saved_selection_event(target: SavedSelectionTarget) -> ConnectionsEvent {
    match target {
        SavedSelectionTarget::Host(host_id) => ConnectionsEvent::HostSaved { host_id },
        SavedSelectionTarget::LocalProfile(profile_id) => {
            ConnectionsEvent::LocalProfileSaved { profile_id }
        }
    }
}

/// After saving, it’s necessary to select a stable navigation target. The remote HostId should be of the same type as the local ProfileId.
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SavedSelectionTarget {
    Host(HostId),
    LocalProfile(String),
}

/// The intended use of the selected file is specified by the editor. The Root only handles the system dialog boxes, and does not make any assumptions regarding the fields to be filled in.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum HostFilePickerTarget {
    PrivateKey,
    LocalShell,
    LocalWorkingDirectory,
    SftpLocalDirectory,
    RdpSharedFolder,
}

/// Select stable and unique shared names from the results presented in the original directory. Use common names for the root of the directory or those with valid names.
/// @author kongweiguang
fn rdp_shared_folder_from_path(
    path: PathBuf,
    existing: &[RdpSharedFolder],
) -> Option<RdpSharedFolder> {
    if existing.len() >= 16 {
        return None;
    }
    let candidate = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .trim();
    let base = if candidate.is_empty()
        || candidate.contains(['/', '\\', ':'])
        || candidate.contains("..")
        || candidate.chars().any(char::is_control)
    {
        "Shared folder"
    } else {
        candidate
    };
    let base = base.chars().take(56).collect::<String>();
    for index in 1..=17 {
        let name = if index == 1 {
            base.clone()
        } else {
            format!("{base} ({index})")
        };
        let folder = RdpSharedFolder {
            name,
            path: path.clone(),
            read_only: false,
        };
        let mut folders = existing.to_vec();
        folders.push(folder.clone());
        if RdpDisplayOptions::validate_shared_folders(&folders).is_ok() {
            return Some(folder);
        }
    }
    None
}

/// The local and remote versions share the same popover, but the drafts are saved separately to avoid overwriting each other when switching protocols.
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ConnectionsEditorKind {
    Remote,
    Local,
}

/// Conflict rereading only carries the stable entity ID; it does not save the variable aliases of list snapshots or form entities.
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ConflictReloadTarget {
    Remote(HostId),
    Local(String),
}

/// After the creation of inline groups is completed, the original host form is restored. The popover for the group does not obtain or copy the ownership of the host draft.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct GroupEditorReturn {
    editor_kind: ConnectionsEditorKind,
}

/// The connection is initiated via the panel buttons. After verifying the existence of the host, as well as the protocol and target details, the request is directly sent to Root for processing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PendingAction {
    Terminal {
        host_id: HostId,
        target: SessionTarget,
        intent_id: Option<String>,
    },
    Sftp {
        endpoint: FileEndpoint,
        request_id: String,
    },
    SftpSelection {
        endpoint: FileEndpoint,
        request_id: String,
    },
    SftpTransferTab {
        request_id: String,
        endpoint: FileEndpoint,
        title: String,
    },
    External(ExternalRoutedTarget),
}

/// Only save the feedback categories related to safe and stable device enumeration, and do not pass through any underlying error paths to the panel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SerialPortScanIssue {
    ServiceUnavailable,
    Cancelled,
    EnumerationFailed,
}

/// After confirmation of host deletion, the original version will still be retained. List refreshing or external editing will not cause the deletion of the other version.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingHostDeletion {
    pub(super) host_id: HostId,
    pub(super) revision: kerminal_core::model::preferences::ConfigRevision,
    pub(super) error: Option<String>,
}

/// After confirmation of group deletion, the original groups.toml file will be retained. By default, all hosts within the group are deleted simultaneously. However, users can also choose to delete only the groups, as indicated in the confirmation screen.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingGroupDeletion {
    pub(super) group_id: String,
    pub(super) revision: kerminal_core::model::preferences::ConfigRevision,
    pub(super) delete_hosts: bool,
    pub(super) error: Option<String>,
}

/// The deletion operation will be triggered only when objects or panels are being created/moved in
/// the left column, or when the panel list is being updated. Wait until the latest directory
/// response has been received before attempting to confirm the deletion. This prevents false
/// reports of “object not found” due to expired cache data, or displaying incorrect quantities of
/// hosts.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
enum PendingDeleteLookup {
    Host(HostId),
    Group(String),
}

/// For unknown groups, writes are only allowed after reading back the data and obtaining user confirmation before proceeding with the next save operation. Refresh operations cannot be disguised as successful commits.
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum GroupSaveReconciliation {
    NeedsReadback,
    AwaitingUserDecision,
}

/// Only when the read operation is successful will it transition from the “pending verification” state to the state where it awaits user judgment. In case of any read failure, the write operation remains blocked.
/// @author kongweiguang
fn group_save_reconciliation_after_readback(
    current: Option<GroupSaveReconciliation>,
    explicitly_requested_review: bool,
    readback_succeeded: bool,
) -> Option<GroupSaveReconciliation> {
    match (current, explicitly_requested_review, readback_succeeded) {
        (Some(GroupSaveReconciliation::NeedsReadback), true, true) => {
            Some(GroupSaveReconciliation::AwaitingUserDecision)
        }
        (state, _, _) => state,
    }
}

/// The unknown write operation to the gate will only be canceled when the editor still displays the read-back results. The confirmation action is not considered as a save receipt.
/// @author kongweiguang
fn group_save_reconciliation_after_acknowledgement(
    current: Option<GroupSaveReconciliation>,
    group_editor_active: bool,
) -> Option<GroupSaveReconciliation> {
    if group_editor_active && current == Some(GroupSaveReconciliation::AwaitingUserDecision) {
        None
    } else {
        current
    }
}

/// For unknown hosts, only non-plaintext candidates and old revisions are saved. Secrets are not copied; instead, a storage slot is created to store them.
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
struct PendingHostSaveRecovery {
    host_id: HostId,
    candidate: HostDraft,
    baseline_revision: Option<ConfigRevision>,
    credential_changes: Vec<(HostCredentialSlot, HostCredentialRecoveryAction)>,
    credential_cleanup: Option<HostSaveRecoveryToken>,
}

/// Only those replacement/clearing operations that are clearly defined can be performed during the read-back process. Credentials not listed in the list must be matched exactly with their corresponding candidates.
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HostCredentialRecoveryAction {
    Replace,
    Clear,
}

/// Successful reading back may indicate that the submission was not completed, or that the user needs to explicitly adopt a third-party/credentials-based approach.
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HostSaveReadbackDecision {
    ConfirmedUnsubmitted,
    ConfirmedCommitted,
    RequiresAdoption,
}

/// The entry replacement gate is only driven by typed recovery processes that are in the process of being written or have not yet been verified.
/// @author kongweiguang
fn host_editor_replacement_blocked(
    saving: bool,
    outcome_unknown: bool,
    recovery_present: bool,
) -> bool {
    saving || outcome_unknown || recovery_present
}

/// The reread button is only available when there is a stable target in the conflict, no ongoing operations, the popover has been confirmed, or the result is unknown.
/// @author kongweiguang
fn conflict_editor_reload_enabled(has_conflict: bool, has_target: bool, busy: bool) -> bool {
    has_conflict && has_target && !busy
}

/// Re-read the confirmation message or read back the ongoing operations to lock in the editing changes. This prevents any valid acknowledgments from overwriting the user’s new inputs.
/// @author kongweiguang
fn conflict_reload_blocks_editor_mutation(pending_confirmation: bool, in_progress: bool) -> bool {
    pending_confirmation || in_progress
}

/// Remote directed rereads only accept current requests with the same HostId and generation. Late read receipts will be rejected.
/// @author kongweiguang
fn conflict_reload_response_matches(
    request_generation: u64,
    current_generation: u64,
    active_target: Option<&ConflictReloadTarget>,
    expected_target: &ConflictReloadTarget,
) -> bool {
    request_generation == current_generation && active_target == Some(expected_target)
}

/// Discard old HostIds, outdated generations, or requests that have been canceled, to avoid late reads and unlock another copy of the form.
/// @author kongweiguang
fn host_save_readback_matches_pending(
    generation: u64,
    current_generation: u64,
    outcome_unknown: bool,
    recovery: Option<&PendingHostSaveRecovery>,
    host_id: &HostId,
) -> bool {
    generation == current_generation
        && outcome_unknown
        && recovery.is_some_and(|recovery| &recovery.host_id == host_id)
}

/// It only saves the results of the most recent explicit verification, including any missing snapshots to distinguish between newly created files that have not yet been persisted to disk and those whose reading is still incomplete.
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
struct HostSaveReadback {
    generation: u64,
    host_id: HostId,
    host: Option<ManagedHost>,
    decision: HostSaveReadbackDecision,
}

/// The read-back summary provided for user review only includes connection identifiers and non-secret configuration fields.
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct HostSaveReadbackSummary {
    pub(super) host_id: String,
    pub(super) exists: bool,
    pub(super) name: Option<String>,
    pub(super) protocol: Option<RemoteProtocol>,
    pub(super) host: Option<String>,
    pub(super) port: Option<u16>,
    pub(super) username: Option<String>,
    pub(super) note: Option<String>,
}

/// Only a read-only summary is generated for the current generation, to prevent the render layer from accessing candidate secrets or credential references.
/// @author kongweiguang
fn host_save_readback_summary(
    readback: &HostSaveReadback,
    current_generation: u64,
    expected_host_id: &HostId,
) -> Option<HostSaveReadbackSummary> {
    if readback.generation != current_generation || &readback.host_id != expected_host_id {
        return None;
    }
    let fields = readback.host.as_ref().map(|host| {
        (
            host.name.clone(),
            host.protocol,
            host.endpoint.host.clone(),
            host.endpoint.port,
            host.endpoint.username.clone(),
            host.note.clone(),
        )
    });
    Some(HostSaveReadbackSummary {
        host_id: readback.host_id.to_string(),
        exists: fields.is_some(),
        name: fields.as_ref().map(|fields| fields.0.clone()),
        protocol: fields.as_ref().map(|fields| fields.1),
        host: fields.as_ref().map(|fields| fields.2.clone()),
        port: fields.as_ref().map(|fields| fields.3),
        username: fields.as_ref().map(|fields| fields.4.clone()),
        note: fields.and_then(|fields| fields.5),
    })
}

/// Convert the actions involved in controlled saving into a recovery operation that does not include the SecretValue.
/// @author kongweiguang
fn host_credential_recovery_actions(
    changes: &[HostCredentialChange],
) -> Vec<(HostCredentialSlot, HostCredentialRecoveryAction)> {
    changes
        .iter()
        .map(|change| match change {
            HostCredentialChange::Replace { slot, .. } => {
                (*slot, HostCredentialRecoveryAction::Replace)
            }
            HostCredentialChange::Clear { slot } => (*slot, HostCredentialRecoveryAction::Clear),
        })
        .collect()
}

/// Save the gate settings based on the authentication mode and verify the credentials. For NoAuth
/// and Agent, only structural mode is required, and no secret input is necessary. Even if the
/// password is left blank or the private key source is missing, it is still necessary to intercept
/// the connection to avoid creating unauthenticated configurations.
/// @author kongweiguang
fn host_authentication_save_issue(
    draft: &HostDraft,
    changes: &[HostCredentialChange],
) -> Option<&'static str> {
    if !matches!(draft.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp) {
        return None;
    }
    match draft.authentication_mode {
        HostAuthenticationMode::Password => {
            let has_saved_password = matches!(
                draft.authentication.as_ref(),
                Some(SshAuthentication::Password { .. })
            );
            let replaces_password = changes.iter().any(|change| {
                matches!(
                    change,
                    HostCredentialChange::Replace {
                        slot: HostCredentialSlot::TargetPassword,
                        ..
                    }
                )
            });
            let clears_password = changes.iter().any(|change| {
                matches!(
                    change,
                    HostCredentialChange::Clear {
                        slot: HostCredentialSlot::TargetPassword
                    }
                )
            });
            (!replaces_password && (!has_saved_password || clears_password))
                .then_some("密码认证需要输入新口令或保留已有 vault 凭据。")
        }
        HostAuthenticationMode::PrivateKey => {
            (!private_key_save_has_material(draft.authentication.as_ref(), changes))
                .then_some("私钥认证需要选择私钥文件、粘贴私钥或保留已保存的私钥。")
        }
        HostAuthenticationMode::Agent | HostAuthenticationMode::NoAuth => None,
    }
}

/// Before saving, determine the source of the private key based on the actions taken regarding this
/// credential. The newly inserted material currently has no references in the vault, so it cannot
/// be mistakenly rejected by older references. When explicitly clearing existing content, it is
/// still necessary to provide either an existing file or new content. This helps prevent
/// accidentally marking references that should not be deleted as valid keys.
/// @author kongweiguang
fn private_key_save_has_material(
    authentication: Option<&SshAuthentication>,
    changes: &[HostCredentialChange],
) -> bool {
    let Some(SshAuthentication::PrivateKey { path, secret, .. }) = authentication else {
        return false;
    };
    let replacement = changes.iter().any(|change| {
        matches!(
            change,
            HostCredentialChange::Replace {
                slot: HostCredentialSlot::TargetPrivateKey,
                ..
            }
        )
    });
    let cleared = changes.iter().any(|change| {
        matches!(
            change,
            HostCredentialChange::Clear {
                slot: HostCredentialSlot::TargetPrivateKey
            }
        )
    });
    path.is_some() || replacement || (secret.is_some() && !cleared)
}

/// Compare the candidate with the read back values from the same HostId. Since replace-ref cannot
/// determine the ownership of underlying bytes, this approach is explicitly used instead. When the
/// baseline revision remains unchanged or new IDs are still missing, it’s safe to allow users to
/// explicitly retry using the existing drafts.
/// @author kongweiguang
fn host_save_readback_decision(
    recovery: &PendingHostSaveRecovery,
    current: Option<&ManagedHost>,
) -> HostSaveReadbackDecision {
    if let Some(current) = current {
        if current.id != recovery.host_id {
            return HostSaveReadbackDecision::RequiresAdoption;
        }
        if recovery
            .baseline_revision
            .as_ref()
            .is_some_and(|revision| revision == &current.revision)
        {
            return HostSaveReadbackDecision::ConfirmedUnsubmitted;
        }
        let mut expected = recovery.candidate.clone();
        let actual = host_draft_from_managed_host(current);
        if recovery.credential_changes.iter().all(|(slot, action)| {
            reconcile_candidate_credential_reference(&mut expected, &actual, *slot, *action)
        }) && expected == actual
        {
            return if recovery
                .credential_changes
                .iter()
                .any(|(_, action)| *action == HostCredentialRecoveryAction::Replace)
            {
                HostSaveReadbackDecision::RequiresAdoption
            } else {
                HostSaveReadbackDecision::ConfirmedCommitted
            };
        }
        return HostSaveReadbackDecision::RequiresAdoption;
    }

    if recovery.baseline_revision.is_none() {
        HostSaveReadbackDecision::ConfirmedUnsubmitted
    } else {
        HostSaveReadbackDecision::RequiresAdoption
    }
}

/// In the restoration comparison process, only those changes that match the user’s explicit actions are considered valid. All other candidate fields continue to be compared for full equality.
/// @author kongweiguang
fn reconcile_candidate_credential_reference(
    expected: &mut HostDraft,
    actual: &HostDraft,
    slot: HostCredentialSlot,
    action: HostCredentialRecoveryAction,
) -> bool {
    let previous = draft_credential_reference(expected, slot).cloned();
    let current = draft_credential_reference(actual, slot).cloned();
    match action {
        HostCredentialRecoveryAction::Replace if current.is_some() && current != previous => {
            set_draft_credential_reference(expected, slot, current)
        }
        HostCredentialRecoveryAction::Clear if current.is_none() => {
            previous.is_none() || set_draft_credential_reference(expected, slot, None)
        }
        _ => false,
    }
}

/// The read-back model is temporarily projected into the same draft structure, ensuring that the persistent result is exactly equivalent to the contract compared with the candidate submitted for submission.
/// @author kongweiguang
fn host_draft_from_managed_host(host: &ManagedHost) -> HostDraft {
    HostDraft {
        id: Some(host.id.clone()),
        group_id: host.group_id.clone(),
        name: host.name.clone(),
        note: host.note.clone(),
        protocol: host.protocol,
        endpoint: host.endpoint.clone(),
        authentication: host.authentication.clone(),
        authentication_mode: host.authentication_mode,
        rdp_password: host.rdp_password.clone(),
        route: host.route.clone(),
        serial: host.serial.clone(),
        tags: host.tags.clone(),
        sort_order: host.sort_order,
        connect_timeout_ms: host.connect_timeout_ms,
        keepalive_interval_ms: host.keepalive_interval_ms,
        terminal_options: host.terminal_options.clone(),
        sftp_options: host.sftp_options.clone(),
        rdp_display: host.rdp_display.clone(),
    }
}

/// Extract the reference of a specific credential slot; the secret content does not become part of the restored state or undergo any comparison operations.
/// @author kongweiguang
fn draft_credential_reference(
    draft: &HostDraft,
    slot: HostCredentialSlot,
) -> Option<&CredentialRef> {
    match slot {
        HostCredentialSlot::TargetPassword => match draft.authentication.as_ref() {
            Some(SshAuthentication::Password { secret }) => Some(secret),
            _ => None,
        },
        HostCredentialSlot::TargetPrivateKey => match draft.authentication.as_ref() {
            Some(SshAuthentication::PrivateKey { secret, .. }) => secret.as_ref(),
            _ => None,
        },
        HostCredentialSlot::TargetKeyPassphrase => match draft.authentication.as_ref() {
            Some(SshAuthentication::PrivateKey { passphrase, .. }) => passphrase.as_ref(),
            _ => None,
        },
        HostCredentialSlot::RdpPassword => draft.rdp_password.as_ref(),
        HostCredentialSlot::ProxyPassword => draft.route.proxy.as_ref()?.password.as_ref(),
        HostCredentialSlot::JumpPassword(index) => {
            let jump = draft.route.jump_hosts.get(index)?;
            match jump.authentication.as_ref()? {
                SshAuthentication::Password { secret } => Some(secret),
                _ => None,
            }
        }
        HostCredentialSlot::JumpPrivateKey(index) => {
            let jump = draft.route.jump_hosts.get(index)?;
            match jump.authentication.as_ref()? {
                SshAuthentication::PrivateKey { secret, .. } => secret.as_ref(),
                _ => None,
            }
        }
        HostCredentialSlot::JumpKeyPassphrase(index) => {
            let jump = draft.route.jump_hosts.get(index)?;
            match jump.authentication.as_ref()? {
                SshAuthentication::PrivateKey { passphrase, .. } => passphrase.as_ref(),
                _ => None,
            }
        }
    }
}

/// Write the verified references to the candidate copies. If there are any structural mismatches, requests for read-back of fully matched data will be rejected.
/// @author kongweiguang
fn set_draft_credential_reference(
    draft: &mut HostDraft,
    slot: HostCredentialSlot,
    reference: Option<CredentialRef>,
) -> bool {
    match slot {
        HostCredentialSlot::TargetPassword => match draft.authentication.as_mut() {
            Some(SshAuthentication::Password { secret }) => {
                if let Some(reference) = reference {
                    *secret = reference;
                } else {
                    return false;
                }
                true
            }
            _ => false,
        },
        HostCredentialSlot::TargetPrivateKey => match draft.authentication.as_mut() {
            Some(SshAuthentication::PrivateKey { secret, .. }) => {
                *secret = reference;
                true
            }
            _ => false,
        },
        HostCredentialSlot::TargetKeyPassphrase => match draft.authentication.as_mut() {
            Some(SshAuthentication::PrivateKey { passphrase, .. }) => {
                *passphrase = reference;
                true
            }
            _ => false,
        },
        HostCredentialSlot::RdpPassword => {
            draft.rdp_password = reference;
            true
        }
        HostCredentialSlot::ProxyPassword => {
            let Some(proxy) = draft.route.proxy.as_mut() else {
                return false;
            };
            proxy.password = reference;
            true
        }
        HostCredentialSlot::JumpPassword(index) => {
            let Some(jump) = draft.route.jump_hosts.get_mut(index) else {
                return false;
            };
            let Some(SshAuthentication::Password { secret }) = jump.authentication.as_mut() else {
                return false;
            };
            if let Some(reference) = reference {
                *secret = reference;
            } else {
                return false;
            }
            true
        }
        HostCredentialSlot::JumpPrivateKey(index) => {
            let Some(jump) = draft.route.jump_hosts.get_mut(index) else {
                return false;
            };
            let Some(SshAuthentication::PrivateKey { secret, .. }) = jump.authentication.as_mut()
            else {
                return false;
            };
            *secret = reference;
            true
        }
        HostCredentialSlot::JumpKeyPassphrase(index) => {
            let Some(jump) = draft.route.jump_hosts.get_mut(index) else {
                return false;
            };
            let Some(SshAuthentication::PrivateKey { passphrase, .. }) =
                jump.authentication.as_mut()
            else {
                return false;
            };
            *passphrase = reference;
            true
        }
    }
}

/// Limit the verification of facts to the current draft, avoiding the use of irrelevant group lists
/// that could imply unknown submission results. Create rules that match based on the actual
/// case-insensitive names of storage locations; edit the matching criteria to be based on stable
/// IDs, with the result being solely based on current facts.
/// @author kongweiguang
pub(super) fn group_save_review_facts(
    groups: &[HostGroup],
    draft_group_id: Option<&str>,
    draft_name: &str,
) -> String {
    let matching_groups = groups
        .iter()
        .filter(|group| match draft_group_id {
            Some(group_id) => group.id == group_id,
            None => group.name.eq_ignore_ascii_case(draft_name.trim()),
        })
        .collect::<Vec<_>>();

    if matching_groups.is_empty() {
        return match draft_group_id {
            Some(group_id) => crate::locale::text(
                format!("未找到原分组 ID {group_id}；草稿名称：{draft_name}"),
                format!("Original group ID {group_id} was not found; draft name: {draft_name}"),
            )
            .to_string(),
            None => crate::locale::text(
                format!("未找到与“{}”同名的分组。", draft_name.trim()),
                format!("No group named “{}” was found.", draft_name.trim()),
            )
            .to_string(),
        };
    }

    let mut facts = matching_groups
        .iter()
        .take(3)
        .map(|group| format!("{} · {}", group.id, group.name))
        .collect::<Vec<_>>();
    if matching_groups.len() > facts.len() {
        facts.push(
            crate::locale::text(
                format!("另有 {} 项", matching_groups.len() - 3),
                format!("{} more", matching_groups.len() - 3),
            )
            .to_string(),
        );
    }
    crate::locale::text(
        format!("当前配置匹配项（不代表上次保存成功）：{}", facts.join("；")),
        format!(
            "Current matching configuration (not proof of prior save success): {}",
            facts.join("; ")
        ),
    )
    .to_string()
}

/// The connection panel only handles the selection of ordinary hosts and group editing. Host directories are always managed through a separate left-side navigation menu.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum ConnectionsPresentation {
    #[default]
    HostSelection,
    GroupRename,
}

impl ConnectionsPresentation {
    /// For ordinary hosts, it is recommended to restore the default display settings. Do not disable the group editor, to prevent unsubmitted names from disappearing along with the navigation interface.
    ///
    /// @author kongweiguang
    fn show_host_selection(&mut self) {
        if *self != Self::GroupRename {
            *self = Self::HostSelection;
        }
    }

    /// Created and renamed the shared full-width group editor. Now, return to the normal display mode after exiting this mode.
    ///
    /// @author kongweiguang
    fn show_group_editor(&mut self) {
        *self = Self::GroupRename;
    }

    /// Close the group editor to restore the normal display state; Root generation decides whether to return to the original work area.
    ///
    /// @author kongweiguang
    fn finish_group_editor(&mut self) {
        if *self == Self::GroupRename {
            *self = Self::HostSelection;
        }
    }

    /// The dedicated rename state does not display the left-side directory, allowing name editing to use the full width of the workspace.
    ///
    /// @author kongweiguang
    pub(super) fn shows_group_editor(self) -> bool {
        self == Self::GroupRename
    }
}

/// Cancel the combination of two sources—panel cancellation and application closure—into a single underlying token.
pub(super) struct ConnectionRequestCancellation {
    state: Arc<Mutex<ConnectionRequestCancellationState>>,
}

/// Retain the task token so that requests already in the application executor can be canceled when the panel switches targets.
struct ConnectionRequestCancellationState {
    cancelled: bool,
    operation_token: Option<CancellationToken>,
}

impl Clone for ConnectionRequestCancellation {
    /// Asynchronous callbacks maintain the same cancel status. After the target switch, the ongoing remote handshake can be terminated.
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
        }
    }
}

impl ConnectionRequestCancellation {
    /// The new request never starts in a canceled state, preventing different hosts from retrying with the same old connection token.
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(ConnectionRequestCancellationState {
                cancelled: false,
                operation_token: None,
            })),
        }
    }

    /// Bind the panel request token as a sub-item of the executor token, while maintaining the ability to cancel independently on both sides.
    pub(super) fn bind_to(&self, executor_token: &CancellationToken) -> CancellationToken {
        let operation_token = executor_token.child_token();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.operation_token = Some(operation_token.clone());
        if state.cancelled {
            operation_token.cancel();
        }
        operation_token
    }

    /// Cancel the specific pre-check task. If the task has not yet been initiated, subsequent bindings will still receive the canceled tokens.
    fn cancel(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.cancelled = true;
        if let Some(operation_token) = &state.operation_token {
            operation_token.cancel();
        }
    }

    /// Check whether the request has been canceled on either the panel or executor side, in order to reject late results.
    pub(super) fn is_cancelled(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.cancelled
            || state
                .operation_token
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
    }
}

/// Each new goal or cancel will invalidate the old results, preventing slow SSH pre-checks from overwriting the current panel state.
pub(super) struct ConnectionRequestEpoch {
    generation: u64,
    cancellation: ConnectionRequestCancellation,
}

impl ConnectionRequestEpoch {
    /// In the initial state, there are no ongoing tasks. The first request will create a separate “generation” and token.
    fn new() -> Self {
        Self {
            generation: 0,
            cancellation: ConnectionRequestCancellation::new(),
        }
    }

    /// Cancel the old task before starting a new request, and return the unique generation/cancel status of this request.
    fn begin(&mut self) -> (u64, ConnectionRequestCancellation) {
        self.cancellation.cancel();
        self.generation = self.generation.wrapping_add(1);
        self.cancellation = ConnectionRequestCancellation::new();
        (self.generation, self.cancellation.clone())
    }

    /// Disables the current task. Even if its future operations have not yet begun, the old results will not be returned to the panel.
    pub(super) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cancellation.cancel();
    }

    /// Only complete results from the same request generation that have not been canceled on either side are accepted.
    pub(super) fn is_current(
        &self,
        generation: u64,
        request: &ConnectionRequestCancellation,
    ) -> bool {
        self.generation == generation
            && Arc::ptr_eq(&self.cancellation.state, &request.state)
            && !request.is_cancelled()
    }
}

/// The processes of detection, user confirmation, and storage confirmation all use the same request identifier. They do not require an editor or credentials.
#[derive(Clone)]
struct ProbeAttempt {
    generation: u64,
    cancellation: ConnectionRequestCancellation,
    editor_host_input: EntityId,
}

impl ProbeAttempt {
    /// Generation identification, input modification, and cancellation. The address control panel’s identity is also distinguished from the editor after reopening or switching protocols.
    /// @author kongweiguang
    fn is_current(&self, panel: &ConnectionsPanel) -> bool {
        panel
            .probe_request
            .is_current(self.generation, &self.cancellation)
            && panel
                .editor
                .as_ref()
                .is_some_and(|editor| editor.inputs.host.entity_id() == self.editor_host_input)
    }
}

/// Independent messages displayed in the external credential dialog box prevent the root
/// prompt-only interface from obscuring the status of regular panels. Errors and other errors are
/// stored in the same field, but are distinguished by different styles. These messages are only
/// cleared during the generation of this prompt.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ExternalPromptMessage {
    pub(super) text: SharedString,
    pub(super) is_error: bool,
}

/// Host directories and group snapshots are read through the application; the UI status only includes data of types that can be safely displayed.
pub struct ConnectionsPanel {
    pub(super) hosts: HostManagementService,
    window_handle: gpui_kit::AnyWindowHandle,
    pub(super) ssh_config_import_service: Option<Arc<dyn SshConfigImportService>>,
    pub(super) ssh_config_import_dialog:
        Option<Entity<super::ssh_config_import_dialog::SshConfigImportDialog>>,
    pub(super) ssh_config_import_subscription: Option<gpui_kit::Subscription>,
    pub(super) ssh_config_import_unknown: bool,
    plugin_hosts: Option<PluginHostService>,
    pub(super) rdp: Option<Arc<RdpLaunchService>>,
    pub(super) executor: ApplicationTaskExecutor,
    pub(super) recovery: ConfigurationRecoveryState,
    pub(super) serial_port_service: Option<Arc<SerialPortService>>,
    pub(super) serial_ports: Vec<SerialPortDescriptor>,
    pub(super) serial_ports_loaded: bool,
    pub(super) serial_ports_loading: bool,
    pub(super) serial_ports_issue: Option<SerialPortScanIssue>,
    pub(super) rows: Vec<ManagedHost>,
    /// Mark whether the effective directory snapshot reading has been performed at least once. This is used to distinguish between cold startup with an empty cache and directories that have actually been emptied.
    catalog_loaded: bool,
    /// It indicates the projection to which local hosts belong. This is useful for accurately counting the number of hosts within a group during the deletion process.
    pub(super) extra_group_memberships: Vec<String>,
    /// The plugin host identifier and group affiliation projection are used to count the number of hosts within a group, as well as to clean up any outdated or unused entries in the Root database after deletions.
    pub(super) plugin_host_memberships: Vec<(HostId, Option<String>)>,
    pub(super) groups: Vec<HostGroup>,
    pub(super) group_revision: Option<kerminal_core::model::preferences::ConfigRevision>,
    pub(super) selected_host: Option<HostId>,
    pub(super) presentation: ConnectionsPresentation,
    pub(super) group_name_input: Entity<InputState>,
    pub(super) editing_group_id: Option<String>,
    pub(super) group_save_reconciliation: Option<GroupSaveReconciliation>,
    pub(super) pending_host_deletion: Option<PendingHostDeletion>,
    pub(super) pending_group_deletion: Option<PendingGroupDeletion>,
    pending_delete_lookup: Option<PendingDeleteLookup>,
    pub(super) configuration_mutation_busy: bool,
    status_after_reload: Option<String>,
    pub(super) editor: Option<HostEditor>,
    pub(super) plugin_forms: super::plugin_forms::PluginHostForms,
    pub(super) local_hosts: super::local_hosts::LocalHostState,
    pub(super) active_editor_kind: Option<ConnectionsEditorKind>,
    group_editor_return: Option<GroupEditorReturn>,
    pub(super) pending_editor_discard: bool,
    pub(super) discard_focus: FocusHandle,
    pub(super) editor_fields_focus: FocusHandle,
    editor_discard_return_focus: Option<FocusHandle>,
    /// Only those SFTP creation processes initiated through the Files selector can be reverted to the workbench after the confirmation message has been saved.
    sftp_host_creation_flow_id: Option<String>,
    pub(super) save_outcome_unknown: bool,
    pending_host_save_recovery: Option<PendingHostSaveRecovery>,
    host_save_readback: Option<HostSaveReadback>,
    host_save_readback_generation: u64,
    host_save_readback_in_progress: bool,
    pending_new_host_id: Option<HostId>,
    pub(super) probe_service: Option<Arc<ConnectionProbeService>>,
    known_hosts: Option<Arc<dyn KnownHostsRepository>>,
    pub(super) probe_running: bool,
    pub(super) probe_cancelled: bool,
    pub(super) probe_outcome: Option<ConnectionProbeOutcome>,
    pub(super) probe_error: Option<String>,
    probe_request: ConnectionRequestEpoch,
    pub(super) connection_request: ConnectionRequestEpoch,
    /// Activity selections must be reported when they are replaced by regular connections. There should be no lingering items in the Root queue after their replacement.
    pub(super) sftp_selection_request_id: Option<String>,
    sidebar_container_intent: Option<String>,
    sidebar_container_failure: Option<(String, String)>,
    pub(super) external_launch: Option<ExternalLaunchService>,
    pub(super) external_username_input: Entity<InputState>,
    pub(super) pending_external_username: Option<ExternalLaunchRequest>,
    pub(super) external_username_submitting: bool,
    pub(super) external_username_gate: RequestGate,
    pub(super) external_password_input: Entity<InputState>,
    pub(super) pending_external_password: Option<ExternalRoutedTarget>,
    pub(super) external_authenticating: bool,
    pub(super) external_auth_gate: RequestGate,
    /// Only the confirmation layer is rendered. Success/failure status and progress must be displayed through the card's own dedicated fields.
    pub(super) external_prompt_message: Option<ExternalPromptMessage>,
    pub(super) loading: bool,
    pub(super) saving: bool,
    pub(super) status: Option<String>,
    pub(super) configuration_changes: Option<ConfigurationChangeService>,
    rdp_status_service: Option<Arc<dyn RdpLaunchStatusService>>,
    configuration_watch_cancellation: CancellationToken,
    configuration_watch_started: bool,
    rdp_status_cancellation: CancellationToken,
    serial_port_scan_cancellation: ConnectionRequestCancellation,
    serial_port_scan_generation: u64,
    editor_credentials_cancellation: ConnectionRequestCancellation,
    editor_credentials_generation: u64,
    rdp_status_launch_id: Option<RdpLaunchId>,
    rdp_request_gate: RequestGate,
    reload_pending: bool,
    host_snapshot_generation: HostSnapshotReadGeneration,
    external_conflict: bool,
    pending_conflict_reload_after_discard: Option<ConflictReloadTarget>,
    pub(super) conflict_reload_in_progress: Option<ConflictReloadTarget>,
    conflict_reload_gate: RequestGate,
    editor_group_revision: Option<kerminal_core::model::preferences::ConfigRevision>,
    /// It refers to the host group explicitly selected by the user in the most recent instance. In the new host form, this group is used as the default value. No configurations are applied to this group, and it is not marked as being in a “dirty” state.
    last_selected_group: Option<String>,
    host_file_picker_gate: RequestGate,
    pending_host_file_picker: Option<(u64, HostFilePickerTarget)>,
}

impl EventEmitter<ConnectionsEvent> for ConnectionsPanel {}

impl ConnectionsPanel {
    /// Inject use cases into the host and application runtime; the central system only handles operations related to the editor and local host, without duplicating directory structures.
    ///
    /// @author kongweiguang
    pub fn new(
        hosts: HostManagementService,
        rdp: Option<Arc<RdpLaunchService>>,
        executor: ApplicationTaskExecutor,
        recovery: ConfigurationRecoveryState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        super::ssh_config_import_dialog::register_panel(window, cx);
        let group_name_placeholder = crate::locale::text("新分组名称", "New group name");
        let group_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(group_name_placeholder));
        let discard_focus = cx.focus_handle().tab_stop(false);
        let editor_fields_focus = cx.focus_handle().tab_stop(false);
        let external_username_input = create_input(
            window,
            cx,
            crate::locale::text("外部 SSH/SFTP 用户名", "External SSH/SFTP username"),
            "",
            false,
        );
        let external_password_input = create_input(
            window,
            cx,
            crate::locale::text("外部连接密码", "External connection password"),
            "",
            true,
        );
        let mut panel = Self {
            hosts,
            window_handle: window.window_handle(),
            ssh_config_import_service: None,
            ssh_config_import_dialog: None,
            ssh_config_import_subscription: None,
            ssh_config_import_unknown: false,
            plugin_hosts: None,
            rdp,
            executor,
            recovery,
            serial_port_service: None,
            serial_ports: Vec::new(),
            serial_ports_loaded: false,
            serial_ports_loading: false,
            serial_ports_issue: None,
            rows: Vec::new(),
            catalog_loaded: false,
            extra_group_memberships: Vec::new(),
            plugin_host_memberships: Vec::new(),
            groups: Vec::new(),
            group_revision: None,
            selected_host: None,
            presentation: ConnectionsPresentation::default(),
            group_name_input,
            editing_group_id: None,
            group_save_reconciliation: None,
            pending_host_deletion: None,
            pending_group_deletion: None,
            pending_delete_lookup: None,
            configuration_mutation_busy: false,
            status_after_reload: None,
            editor: None,
            plugin_forms: super::plugin_forms::PluginHostForms::default(),
            local_hosts: super::local_hosts::LocalHostState::default(),
            active_editor_kind: None,
            group_editor_return: None,
            pending_editor_discard: false,
            discard_focus,
            editor_fields_focus,
            editor_discard_return_focus: None,
            sftp_host_creation_flow_id: None,
            save_outcome_unknown: false,
            pending_host_save_recovery: None,
            host_save_readback: None,
            host_save_readback_generation: 0,
            host_save_readback_in_progress: false,
            pending_new_host_id: None,
            probe_service: None,
            known_hosts: None,
            probe_running: false,
            probe_cancelled: false,
            probe_outcome: None,
            probe_error: None,
            probe_request: ConnectionRequestEpoch::new(),
            connection_request: ConnectionRequestEpoch::new(),
            sftp_selection_request_id: None,
            sidebar_container_intent: None,
            sidebar_container_failure: None,
            external_launch: None,
            external_username_input,
            pending_external_username: None,
            external_username_submitting: false,
            external_username_gate: RequestGate::new(),
            external_password_input,
            pending_external_password: None,
            external_authenticating: false,
            external_auth_gate: RequestGate::new(),
            external_prompt_message: None,
            loading: false,
            saving: false,
            status: None,
            configuration_changes: None,
            rdp_status_service: None,
            configuration_watch_cancellation: CancellationToken::new(),
            configuration_watch_started: false,
            rdp_status_cancellation: CancellationToken::new(),
            serial_port_scan_cancellation: ConnectionRequestCancellation::new(),
            serial_port_scan_generation: 0,
            editor_credentials_cancellation: ConnectionRequestCancellation::new(),
            editor_credentials_generation: 0,
            rdp_status_launch_id: None,
            rdp_request_gate: RequestGate::new(),
            reload_pending: false,
            host_snapshot_generation: HostSnapshotReadGeneration::default(),
            external_conflict: false,
            pending_conflict_reload_after_discard: None,
            conflict_reload_in_progress: None,
            conflict_reload_gate: RequestGate::new(),
            editor_group_revision: None,
            last_selected_group: None,
            host_file_picker_gate: RequestGate::new(),
            pending_host_file_picker: None,
        };
        panel.reload(cx);
        let this = cx.entity().downgrade();
        cx.defer(move |app| {
            let _ = this.update(app, |panel, cx| {
                panel.start_configuration_watch(cx);
            });
        });
        panel
    }

    /// Optional import services can be enabled through the desktop integration settings. By default, the host directory remains available, and no imports are performed.
    /// @author kongweiguang
    pub fn set_ssh_config_import_service(&mut self, service: Arc<dyn SshConfigImportService>) {
        self.ssh_config_import_service = Some(service);
    }

    /// Only the generation is advanced based on the imported confirmation. If the result is unknown, the subsequent imports will be frozen, and the current directory will be retained.
    /// @author kongweiguang
    pub(super) fn ssh_config_import_finished(
        &mut self,
        imported: Vec<ManagedHost>,
        unknown: bool,
        cx: &mut Context<Self>,
    ) {
        if !imported.is_empty() {
            self.host_snapshot_generation
                .invalidate_after_confirmed_save();
            for host in imported {
                upsert_saved_host_row(&mut self.rows, host);
            }
        }
        self.ssh_config_import_unknown |= unknown;
        self.reload(cx);
    }

    /// The user must explicitly complete the read-back process using the original host ID before the unknown write operation can be canceled. Subsequent imports will require re-scanning and manual submission.
    /// @author kongweiguang
    pub(super) fn ssh_config_import_reconciled(&mut self, cx: &mut Context<Self>) {
        self.ssh_config_import_unknown = false;
        self.reload(cx);
    }

    /// The refresh panel still retains the placeholder for editing inputs. No actual entities are recreated to avoid losing focus during language switching or when working with drafts.
    /// @author kongweiguang
    pub fn refresh_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        set_input_placeholder(
            &self.group_name_input,
            crate::locale::text("新分组名称", "New group name"),
            window,
            cx,
        );
        set_input_placeholder(
            &self.external_username_input,
            crate::locale::text("外部 SSH/SFTP 用户名", "External SSH/SFTP username"),
            window,
            cx,
        );
        set_input_placeholder(
            &self.external_password_input,
            crate::locale::text("外部连接密码", "External connection password"),
            window,
            cx,
        );
        if let Some(editor) = &self.editor {
            editor.refresh_locale(window, cx);
        }
        cx.notify();
    }

    /// Save the shared watcher configured for the desktop environment. Subscription will be initiated only after the first rendering occurs, thereby avoiding duplicate monitoring by test environments and unmanaged panels.
    pub fn with_configuration_changes(mut self, service: ConfigurationChangeService) -> Self {
        self.configuration_changes = Some(service);
        self
    }

    /// The persistent local host and temporary terminal use different storage semantics; only the existing Profile use cases are injected here, with the list being loaded asynchronously.
    /// @author kongweiguang
    pub fn with_profiles(mut self, profiles: ProfileService, cx: &mut Context<Self>) -> Self {
        self.local_hosts.set_service(profiles);
        self.reload_local_hosts(cx);
        self
    }

    /// Use case for injecting a read-only serial port directory; the panel itself does not rely on platform drivers or enumeration crates.
    /// @author kongweiguang
    pub fn with_serial_port_service(mut self, service: Arc<SerialPortService>) -> Self {
        self.serial_port_service = Some(service);
        self
    }

    /// Inserting a use case for unsaved connection detection; failing to draw invalid test buttons when the service is unavailable.
    /// @author kongweiguang
    pub fn with_connection_probe_service(mut self, service: Arc<ConnectionProbeService>) -> Self {
        self.probe_service = Some(service);
        self
    }

    /// The detection process and the actual handshake share the same trust repository. Only when the data can be written to and read-back strictly can initial trust be provided.
    /// @author kongweiguang
    pub fn with_known_hosts(mut self, repository: Arc<dyn KnownHostsRepository>) -> Self {
        self.known_hosts = Some(repository);
        self
    }

    /// Production connections are established through the same host directory used by the service provider. For isolation tests that were not injected into the system, the original pre-check process will still be followed.
    pub fn with_plugin_hosts(mut self, service: PluginHostService) -> Self {
        self.plugin_hosts = Some(service);
        self
    }

    /// The Root can choose whether to project the same panel entity as a popover for editing its contents.
    /// @author kongweiguang
    pub fn editor_open(&self) -> bool {
        self.editor.is_some()
            || self.local_hosts.editor.is_some()
            || self.local_hosts.editor_load_intent.is_some()
            || self.plugin_forms.is_open()
    }

    /// The creation process initiated by the file selector will continue with the original selection process after confirmation of saving. The text accompanying the button must clearly indicate this step.
    /// @author kongweiguang
    pub(super) fn is_sftp_host_creation_flow(&self) -> bool {
        self.sftp_host_creation_flow_id.is_some()
    }

    /// The outer Root focus popover should pause during nested confirmation or group popover opening, with the focus belonging to the topmost form.
    /// @author kongweiguang
    pub fn nested_editor_open(&self) -> bool {
        self.pending_editor_discard || self.presentation.shows_group_editor()
    }

    /// Returns whether the current editor is bound to a saved identity. It’s still possible to switch protocols when copying or creating new entries, thereby avoiding conflicts between the UI interface and the submission strategy.
    /// @author kongweiguang
    pub(super) fn editor_protocol_locked(&self) -> bool {
        if self.plugin_forms.active_is_existing() {
            return true;
        }
        match self.active_editor_kind {
            Some(ConnectionsEditorKind::Remote) => self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.original.is_some()),
            Some(ConnectionsEditorKind::Local) => {
                self.local_hosts.editor.as_ref().is_some_and(|editor| {
                    editor.mode == super::local_hosts::LocalHostEditorMode::Edit
                })
            }
            None => self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.original.is_some()),
        }
    }

    /// A request for selecting native files with generation is initiated. The Root only processes those targets specified by the currently active editor.
    /// @author kongweiguang
    pub(super) fn request_host_file_picker(
        &mut self,
        target: HostFilePickerTarget,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        if !self.host_file_target_is_available(target) {
            return None;
        }
        let ticket = self.host_file_picker_gate.begin();
        let generation = ticket.generation();
        self.pending_host_file_picker = Some((generation, target));
        cx.emit(ConnectionsEvent::PickHostFile { generation, target });
        Some(generation)
    }

    /// Only original form, agreement, and target field-based selections that are still bound to the current form will be accepted. Canceling the operation will not clear any existing inputs.
    /// @author kongweiguang
    pub(crate) fn set_host_file_path(
        &mut self,
        generation: u64,
        target: HostFilePickerTarget,
        path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.is_pending_host_file_picker(generation, target) {
            return false;
        }
        self.pending_host_file_picker = None;
        let Some(path) = path else {
            cx.notify();
            return true;
        };
        let Some(path) = path.to_str() else {
            self.status = Some(
                crate::locale::text(
                    "所选路径无法编码为 UTF-8，请选择其他路径。",
                    "The selected path is not valid UTF-8. Choose another path.",
                )
                .to_string(),
            );
            cx.notify();
            return true;
        };
        match target {
            HostFilePickerTarget::PrivateKey => {
                let Some(editor) = self.editor.as_mut() else {
                    return false;
                };
                editor
                    .inputs
                    .key_path
                    .update(cx, |input, cx| input.set_value(path.to_owned(), window, cx));
                editor.private_key_file_source = super::form::private_key_file_source_selected(
                    path,
                    editor.has_target_private_key(),
                );
                editor.private_key_input_mode = super::form::PrivateKeyInputMode::File;
                clear_textarea(&editor.inputs.private_key, window, cx);
                self.reset_connection_probe();
            }
            HostFilePickerTarget::SftpLocalDirectory => {
                let Some(editor) = self.editor.as_mut() else {
                    return false;
                };
                editor
                    .inputs
                    .sftp_local_directory
                    .update(cx, |input, cx| input.set_value(path.to_owned(), window, cx));
                self.reset_connection_probe();
            }
            HostFilePickerTarget::RdpSharedFolder => {
                let Some(editor) = self.editor.as_mut() else {
                    return false;
                };
                match rdp_shared_folder_from_path(PathBuf::from(path), &editor.rdp_shared_folders) {
                    Some(folder) => editor.rdp_shared_folders.push(folder),
                    None => {
                        self.status = Some(
                            crate::locale::text(
                                "无法添加该目录，请检查路径和目录数量。",
                                "Could not add the folder. Check its path and the folder limit.",
                            )
                            .to_string(),
                        );
                        cx.notify();
                        return true;
                    }
                }
                self.reset_connection_probe();
            }
            HostFilePickerTarget::LocalShell | HostFilePickerTarget::LocalWorkingDirectory => {
                if !self.set_local_host_picker_path(target, path, window, cx) {
                    return false;
                }
            }
        }
        self.status = None;
        cx.notify();
        true
    }

    /// If the dialog box fails, Root will first ask for the current generation. Errors that occur after this step cannot be overwritten by new forms.
    /// @author kongweiguang
    pub(crate) fn set_host_file_picker_error(
        &mut self,
        generation: u64,
        target: HostFilePickerTarget,
        message: String,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.is_pending_host_file_picker(generation, target) {
            return false;
        }
        self.pending_host_file_picker = None;
        self.status = Some(message);
        cx.notify();
        true
    }

    /// Used for checking cancelations/error receipts for the root. The generation, targets, and activity forms must all be consistent.
    /// @author kongweiguang
    pub(super) fn is_pending_host_file_picker(
        &self,
        generation: u64,
        target: HostFilePickerTarget,
    ) -> bool {
        self.pending_host_file_picker == Some((generation, target))
            && self.host_file_picker_gate.matches(generation)
            && self.host_file_target_is_available(target)
    }

    /// Verified that the intentions of the picker are consistent with the rules of the visible editor. The process will be performed asynchronously, and no data should be written to the other form that was switched to.
    /// @author kongweiguang
    fn host_file_target_is_available(&self, target: HostFilePickerTarget) -> bool {
        match (self.active_editor_kind, target) {
            (Some(ConnectionsEditorKind::Remote), HostFilePickerTarget::PrivateKey) => {
                self.editor.as_ref().is_some_and(|editor| {
                    matches!(editor.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp)
                        && editor.authentication_mode == HostAuthenticationMode::PrivateKey
                })
            }
            (Some(ConnectionsEditorKind::Remote), HostFilePickerTarget::SftpLocalDirectory) => {
                self.editor.as_ref().is_some_and(|editor| {
                    matches!(editor.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp)
                        && editor.sftp_enabled
                })
            }
            (Some(ConnectionsEditorKind::Remote), HostFilePickerTarget::RdpSharedFolder) => {
                self.editor.as_ref().is_some_and(|editor| {
                    editor.protocol == RemoteProtocol::Rdp
                        && editor.rdp_client_mode == RdpClientMode::Embedded
                        && editor.rdp_shared_folders.len() < 16
                })
            }
            (Some(ConnectionsEditorKind::Local), HostFilePickerTarget::LocalShell)
            | (Some(ConnectionsEditorKind::Local), HostFilePickerTarget::LocalWorkingDirectory) => {
                self.local_hosts.editor.is_some()
            }
            _ => false,
        }
    }

    /// When the editor is closed, replaced, or switched between, any delayed results from the native dialog interface becomes ineffective immediately.
    /// @author kongweiguang
    pub(super) fn invalidate_host_file_picker(&mut self) {
        self.host_file_picker_gate.cancel();
        self.pending_host_file_picker = None;
    }

    /// Only the fields that can be edited in the current partition are focused. When there are no input items available, they remain in the partition container to prevent the focus from falling onto hidden forms.
    /// @author kongweiguang
    pub fn focus_editor_primary_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.plugin_forms.focus_active(window, cx) {
            return;
        }
        let local =
            self.active_editor_kind == Some(ConnectionsEditorKind::Local) || self.editor.is_none();
        let disabled = if local {
            self.recovery.mode == ConfigurationMode::ReadOnlyRecovery
                || self.local_hosts.saving
                || self.local_hosts.save_outcome_unknown
                || self.conflicted_host_editor_reload_in_progress()
        } else {
            self.host_editor_fields_disabled()
        };
        if disabled {
            window.focus(&self.editor_fields_focus, cx);
            return;
        }
        let focus = if local {
            self.local_hosts
                .editor
                .as_ref()
                .map(|editor| match editor.section {
                    super::local_hosts::LocalHostEditorSection::Properties => {
                        editor.name.read(cx).focus_handle(cx)
                    }
                    super::local_hosts::LocalHostEditorSection::Terminal => {
                        editor.args.read(cx).focus_handle(cx)
                    }
                })
        } else if let Some(editor) = self.editor.as_ref() {
            let input = match editor.section {
                HostEditorSection::Properties | HostEditorSection::Authentication => {
                    Some(&editor.inputs.host)
                }
                HostEditorSection::Proxy if editor.proxy_enabled => Some(&editor.inputs.proxy_host),
                HostEditorSection::Terminal if editor.protocol == RemoteProtocol::Serial => None,
                HostEditorSection::Terminal => Some(&editor.inputs.term),
                HostEditorSection::Network => Some(&editor.inputs.connect_timeout),
                HostEditorSection::Transfer
                    if editor.protocol == RemoteProtocol::Sftp || editor.sftp_enabled =>
                {
                    Some(&editor.inputs.sftp_local_directory)
                }
                HostEditorSection::Display if !editor.rdp_fullscreen => {
                    Some(&editor.inputs.rdp_width)
                }
                HostEditorSection::JumpHosts => editor.jumps.first().map(|jump| &jump.host),
                _ => None,
            };
            input
                .map(|input| input.read(cx).focus_handle(cx))
                .or_else(|| {
                    (editor.protocol == RemoteProtocol::Serial
                        && editor.section == HostEditorSection::Terminal)
                        .then(|| editor.serial_data_bits_select.read(cx).focus_handle(cx))
                })
        } else {
            None
        };
        window.focus(focus.as_ref().unwrap_or(&self.editor_fields_focus), cx);
    }

    /// Before the confirmation layer takes over the focus, it’s necessary to keep the actual controls within the current partition intact. Continued closure of requests will not allow the confirmation layer to become the target for returning results.
    /// @author kongweiguang
    pub(super) fn begin_editor_discard_confirmation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.pending_editor_discard {
            self.editor_discard_return_focus = window
                .focused(cx)
                .filter(|focus| self.editor_fields_focus.contains(focus, window));
        }
        self.pending_editor_discard = true;
        window.focus(&self.discard_focus, cx);
    }

    /// The "Escape/Mask" option in Root disables the reuse of form data, preventing the panel from storing dirty drafts directly. Forms are not discarded in this way.
    /// @author kongweiguang
    pub fn request_editor_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.presentation.shows_group_editor() {
            self.cancel_group_rename(window, cx);
            return;
        }
        if self.pending_editor_discard {
            self.keep_editor_open(window, cx);
            return;
        }
        self.cancel_editor(window, cx);
    }

    /// The exit check covers the currently visible form. This prevents any dirty drafts or unknown data from being discarded due to the window being closed after switching to another protocol.
    /// @author kongweiguang
    pub fn quit_block_reason(&self, cx: &gpui_kit::App) -> Option<String> {
        let unresolved_write = self.saving
            || self.save_outcome_unknown
            || self.local_hosts.saving
            || self.local_hosts.save_outcome_unknown
            || self.local_hosts.delete_checking
            || self.local_hosts.readback_in_progress
            || self.configuration_mutation_busy
            || self.has_active_or_pending_deletion()
            || self.group_save_reconciliation.is_some()
            || self.ssh_config_import_unknown
            || self
                .ssh_config_import_dialog
                .as_ref()
                .is_some_and(|dialog| dialog.read(cx).close_blocked());
        if unresolved_write {
            return Some(crate::locale::text(
                "连接配置仍有写入、删除或结果核对待处理；请先完成或取消该操作，再退出。",
                "A connection configuration write, deletion, or outcome review is still pending. Finish or cancel it before quitting.",
            ).to_string());
        }
        let remote_dirty = self
            .editor
            .as_ref()
            .is_some_and(|editor| editor.is_dirty(cx));
        let local_dirty = self.local_host_is_dirty(cx);
        let group_dirty = if self.presentation.shows_group_editor() {
            let name = self.group_name_input.read(cx).value().to_string();
            self.editing_group_id
                .as_deref()
                .and_then(|id| self.groups.iter().find(|group| group.id == id))
                .map_or_else(|| !name.trim().is_empty(), |group| group.name != name)
        } else {
            false
        };
        (remote_dirty || local_dirty || group_dirty || self.pending_editor_discard).then(|| {
            crate::locale::text(
                "连接编辑中仍有未保存内容；请先保存或明确放弃后再退出。",
                "Connection edits contain unsaved changes. Save or explicitly discard them before quitting.",
            ).to_string()
        })
    }

    /// The launcher of the reuse platform operates in a read-only mode. The panel only monitors the status, without having control over the client or temporary files.
    pub fn with_rdp_launch_status_service(
        mut self,
        service: Arc<dyn RdpLaunchStatusService>,
    ) -> Self {
        self.rdp_status_service = Some(service);
        self
    }

    /// Inject shared external startup use cases; password hints are only written to the target within this process, and do not enter the vault or host file.
    pub fn with_external_launch_service(mut self, service: ExternalLaunchService) -> Self {
        self.external_launch = Some(service);
        self
    }

    /// After the first rendering or assembly by Root, the subscription to the shared configuration event is initiated. The borrowing panel then cancels the token management monitoring task lifecycle.
    ///
    /// @author kongweiguang
    pub(crate) fn start_configuration_watch(&mut self, cx: &mut Context<Self>) {
        if self.configuration_watch_started {
            return;
        }
        let Some(service) = self.configuration_changes.clone() else {
            return;
        };
        self.configuration_watch_started = true;
        let mut subscription = service.subscribe();
        let cancellation = self.configuration_watch_cancellation.child_token();
        cx.spawn(async move |this, cx| {
            loop {
                match subscription.recv(cancellation.clone()).await {
                    ConfigurationChangeMessage::Changed(event) => {
                        let _ = this
                            .update(cx, |panel, cx| panel.apply_configuration_change(event, cx));
                    }
                    ConfigurationChangeMessage::RescanRequired => {
                        let recovery = service.recovery_state();
                        let _ = this.update(cx, |panel, cx| {
                            panel.apply_configuration_rescan(recovery, cx)
                        });
                    }
                    ConfigurationChangeMessage::Cancelled | ConfigurationChangeMessage::Closed => {
                        break;
                    }
                }
            }
        })
        .detach();
    }

    /// Update the external recovery gate; retain the dirty drafts when the host file changes and reread the clean snapshot.
    fn apply_configuration_change(
        &mut self,
        event: ConfigurationChangeEvent,
        cx: &mut Context<Self>,
    ) {
        self.recovery = event.recovery_state;
        let hosts_changed =
            host_configuration_changed(&event.relative_paths, event.full_rescan_required);
        let profiles_changed =
            profile_configuration_changed(&event.relative_paths, event.full_rescan_required);
        if hosts_changed {
            self.refresh_for_external_change(cx);
        }
        if hosts_changed || profiles_changed {
            self.reload_local_hosts(cx);
        }
        if !hosts_changed && !profiles_changed {
            cx.notify();
        }
    }

    /// When the channel overflows, refresh the complete host snapshot in the shared storage recovery state, without guessing the set of lost paths.
    fn apply_configuration_rescan(
        &mut self,
        recovery: ConfigurationRecoveryState,
        cx: &mut Context<Self>,
    ) {
        self.recovery = recovery;
        self.refresh_for_external_change(cx);
        self.reload_local_hosts(cx);
    }

    /// Any external changes will retain the dirty inputs and old revisions. This ensures that the next save operation will encounter clear conflicts due to the explicit warnings returned by CAS.
    fn refresh_for_external_change(&mut self, cx: &mut Context<Self>) {
        if self.saving
            || self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.is_dirty(cx))
        {
            self.external_conflict = true;
            self.status = Some(crate::locale::text(
                "配置已被外部修改；当前草稿已保留，保存时将检查 revision 冲突。",
                "Configuration changed externally. Your draft is preserved; saving will check for a revision conflict.",
            ).to_string());
        } else {
            self.external_conflict = false;
        }
        self.reload(cx);
    }

    /// Query the current selection in the operation and maintenance section to retrieve copies, so that variable borrowings or inferred workspace states can be avoided.
    pub fn selected_host_id(&self) -> Option<HostId> {
        self.selected_host.clone()
    }

    /// Cancel the subscription of the currently running identity; write the status to the Root global feedback. Cancel the watcher without closing any external clients or cleaning their files.
    fn watch_rdp_status(
        &mut self,
        launch_id: RdpLaunchId,
        lifecycle: RdpClientLifecycle,
        cx: &mut Context<Self>,
    ) {
        self.rdp_status_cancellation.cancel();
        self.rdp_status_cancellation = CancellationToken::new();
        self.rdp_status_launch_id = Some(launch_id);

        let Some(service) = self.rdp_status_service.clone() else {
            cx.emit(ConnectionsEvent::RdpStatusChanged {
                message: crate::locale::text(
                    "RDP 状态服务不可用，无法继续显示客户端运行状态。",
                    "The RDP status service is unavailable; client progress cannot be shown.",
                )
                .to_string(),
            });
            cx.notify();
            return;
        };
        let subscription = match service.subscribe(launch_id) {
            Ok(subscription) => subscription,
            Err(error) => {
                cx.emit(ConnectionsEvent::RdpStatusChanged {
                    message: localized_error(&error),
                });
                cx.notify();
                return;
            }
        };
        let cancellation = self.rdp_status_cancellation.child_token();
        cx.spawn(async move |this, cx| {
            loop {
                let result = subscription.recv(cancellation.clone()).await;
                match result {
                    Ok(message) => {
                        let terminal = message.status.is_terminal();
                        let (text, _) = rdp_status_text(message.status, lifecycle);
                        let _ = this.update(cx, |panel, cx| {
                            if panel.rdp_status_launch_id == Some(launch_id) {
                                cx.emit(ConnectionsEvent::RdpStatusChanged { message: text });
                                cx.notify();
                            }
                        });
                        if terminal {
                            break;
                        }
                    }
                    Err(error) => {
                        if cancellation.is_cancelled() {
                            break;
                        }
                        let message = localized_error(&error);
                        let _ = this.update(cx, |panel, cx| {
                            if panel.rdp_status_launch_id == Some(launch_id) {
                                cx.emit(ConnectionsEvent::RdpStatusChanged { message });
                                cx.notify();
                            }
                        });
                        break;
                    }
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// The external snapshot only recreates the clean form and retains the manual switches in the metadata area. Dirty forms retain the old revisions, and whether to conflict or not is determined by CAS.
    /// @author kongweiguang
    pub(super) fn refresh_clean_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving || self.save_outcome_unknown {
            return;
        }
        let Some((host_id, revision)) = self
            .editor
            .as_ref()
            .and_then(|editor| editor.original.as_ref())
            .map(|host| (host.id.clone(), host.revision.clone()))
        else {
            return;
        };
        let latest = self.rows.iter().find(|host| host.id == host_id).cloned();
        let snapshot_changed = self.editor_group_revision != self.group_revision
            || latest.as_ref().is_none_or(|host| host.revision != revision);
        if !snapshot_changed
            || self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.is_dirty(cx))
        {
            return;
        }
        if let Some(host) = latest {
            let needs_serial_scan = host.protocol == RemoteProtocol::Serial;
            self.cancel_serial_port_scan();
            self.cancel_editor_credentials_load();
            if let Some(mut editor) = self.editor.take() {
                editor.clear_secrets(window, cx);
            }
            self.editor = Some(HostEditor::new(
                Some(host.clone()),
                &self.groups,
                window,
                cx,
            ));
            self.editor_group_revision = self.group_revision.clone();
            self.external_conflict = false;
            self.status = None;
            self.load_editor_credentials(host, window, cx);
            if needs_serial_scan {
                self.refresh_serial_ports(cx);
            }
        } else {
            self.cancel_serial_port_scan();
            self.cancel_editor_credentials_load();
            if let Some(mut editor) = self.editor.take() {
                editor.clear_secrets(window, cx);
            }
            self.editor_group_revision = None;
            self.external_conflict = false;
            self.status = Some(
                crate::locale::text(
                    "主机已从外部配置中删除，已关闭干净的编辑表单。",
                    "This host was removed from configuration; the clean editor has been closed.",
                )
                .to_string(),
            );
        }
        cx.notify();
    }

    /// Only those edit forms that currently have external conflicts marked and still have a stable identity will be targeted for rereading.
    /// @author kongweiguang
    fn conflicted_editor_reload_target(&self) -> Option<ConflictReloadTarget> {
        match self.active_editor_kind {
            Some(ConnectionsEditorKind::Remote) if self.external_conflict => self
                .editor
                .as_ref()?
                .original
                .as_ref()
                .map(|host| ConflictReloadTarget::Remote(host.id.clone())),
            Some(ConnectionsEditorKind::Local) => {
                let editor = self.local_hosts.editor.as_ref()?;
                (editor.external_conflict
                    && !editor.profile_id.is_empty()
                    && self.local_hosts.service.is_some())
                .then(|| ConflictReloadTarget::Local(editor.profile_id.clone()))
            }
            _ => None,
        }
    }

    /// The re-entry point is disabled during any save, detection, recovery, deletion, or configuration operations. This helps prevent competitive writes and unnecessary target switching.
    /// @author kongweiguang
    pub(super) fn can_reload_conflicted_host_editor(&self) -> bool {
        let target = self.conflicted_editor_reload_target();
        let busy = self.saving
            || self.probe_running
            || self.save_outcome_unknown
            || self.pending_host_save_recovery.is_some()
            || self.local_hosts.saving
            || self.local_hosts.save_outcome_unknown
            || self.local_hosts.delete_checking
            || self.local_hosts.readback_in_progress
            || self.local_hosts.editor_load_pending
            || self.configuration_mutation_busy
            || self.has_active_or_pending_deletion()
            || self.group_save_reconciliation.is_some()
            || self.presentation.shows_group_editor()
            || self.pending_host_file_picker.is_some()
            || self.pending_editor_discard
            || self.pending_conflict_reload_after_discard.is_some()
            || self.conflict_reload_in_progress.is_some();
        conflict_editor_reload_enabled(target.is_some(), target.is_some(), busy)
    }

    /// The dirty form first enters the existing discard queue. After confirmation, it is reread using the stable ID. If the attempt fails, the original entity and secrets will be retained.
    /// @author kongweiguang
    pub(super) fn reload_conflicted_host_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_reload_conflicted_host_editor() {
            return;
        }
        let Some(target) = self.conflicted_editor_reload_target() else {
            return;
        };
        let dirty = match target {
            ConflictReloadTarget::Remote(_) => self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.is_dirty(cx)),
            ConflictReloadTarget::Local(_) => self.local_host_is_dirty(cx),
        };
        if dirty {
            if let ConflictReloadTarget::Local(profile_id) = &target {
                self.local_hosts.pending_action = Some(
                    super::local_hosts::LocalHostPendingAction::Edit(profile_id.clone()),
                );
            }
            self.pending_conflict_reload_after_discard = Some(target);
            self.begin_editor_discard_confirmation(window, cx);
            self.status = Some(crate::locale::text(
                "确认后将按原 ID 重新读取当前配置并放弃表单修改；取消可保留草稿。",
                "Confirming reloads the current configuration by its original ID and discards these edits. Cancel keeps the draft.",
            ).to_string());
            cx.notify();
            return;
        }
        match target {
            ConflictReloadTarget::Remote(host_id) => self.start_remote_conflict_reload(host_id, cx),
            ConflictReloadTarget::Local(profile_id) => {
                self.start_local_conflict_reload(profile_id, window, cx)
            }
        }
    }

    /// During remote read-back operations, only the request identifier is retained; form replacement must be performed after receiving a valid response with the same HostId.
    /// @author kongweiguang
    pub(super) fn conflicted_host_editor_reload_in_progress(&self) -> bool {
        self.conflict_reload_in_progress.is_some()
    }

    /// Clear the confirmation/read intention and advance to the next generation. After closing the editor, the old feedback cannot be reopened or replaced with a new target.
    /// @author kongweiguang
    fn invalidate_conflicted_host_reload(&mut self) {
        self.conflict_reload_gate.cancel();
        self.pending_conflict_reload_after_discard = None;
        self.conflict_reload_in_progress = None;
    }

    /// The remote HostId is only read after the user confirms that the form has been discarded or that it is now empty. In case of an error, the old editor remains unchanged.
    /// @author kongweiguang
    fn start_remote_conflict_reload(&mut self, host_id: HostId, cx: &mut Context<Self>) {
        if !self.can_reload_conflicted_host_editor() {
            return;
        }
        let current_id = self
            .editor
            .as_ref()
            .and_then(|editor| editor.original.as_ref())
            .map(|host| host.id.clone());
        if self.active_editor_kind != Some(ConnectionsEditorKind::Remote)
            || current_id.as_ref() != Some(&host_id)
            || !self.external_conflict
        {
            self.status = Some(crate::locale::text(
                "冲突主机已变化；保留当前表单并重新选择目标。",
                "The conflicted host changed. The current form was preserved; select the intended target again.",
            ).to_string());
            cx.notify();
            return;
        }
        let ticket = self.conflict_reload_gate.begin();
        let generation = ticket.generation();
        let target = ConflictReloadTarget::Remote(host_id.clone());
        self.conflict_reload_in_progress = Some(target.clone());
        self.reset_connection_probe();
        self.status = Some(crate::locale::text(
            "正在按原主机 ID 重新读取配置；读取失败时当前草稿会保留。",
            "Reloading configuration by the original host ID. The current draft will remain if the read fails.",
        ).to_string());
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        let request_host_id = host_id.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { hosts.load_host(&request_host_id).await })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                panel.finish_remote_conflict_reload(generation, target, host_id, result, window, cx)
            });
        })
        .detach();
        cx.notify();
    }

    /// Only successful reads of records with HostId/generation can be used to replace remote forms. Records with errors or that cannot be found are kept in a draft state for further processing.
    /// @author kongweiguang
    fn finish_remote_conflict_reload(
        &mut self,
        generation: u64,
        target: ConflictReloadTarget,
        host_id: HostId,
        result: Result<Option<ManagedHost>, AppError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current_editor_id = self
            .editor
            .as_ref()
            .and_then(|editor| editor.original.as_ref())
            .map(|host| &host.id);
        if !conflict_reload_response_matches(
            generation,
            self.conflict_reload_gate.generation(),
            self.conflict_reload_in_progress.as_ref(),
            &target,
        ) || self.active_editor_kind != Some(ConnectionsEditorKind::Remote)
            || current_editor_id != Some(&host_id)
        {
            return;
        }
        self.conflict_reload_in_progress = None;
        match result {
            Ok(Some(host)) if host.id == host_id => {
                let needs_serial_scan = host.protocol == RemoteProtocol::Serial;
                self.host_snapshot_generation
                    .invalidate_after_authoritative_readback();
                self.cancel_serial_port_scan();
                self.cancel_editor_credentials_load();
                self.invalidate_host_file_picker();
                self.reset_connection_probe();
                if let Some(mut editor) = self.editor.take() {
                    editor.clear_secrets(window, cx);
                }
                upsert_saved_host_row(&mut self.rows, host.clone());
                self.selected_host = Some(host_id);
                self.editor = Some(HostEditor::new(
                    Some(host.clone()),
                    &self.groups,
                    window,
                    cx,
                ));
                self.editor_group_revision = self.group_revision.clone();
                self.pending_new_host_id = None;
                self.external_conflict = false;
                self.status = Some(crate::locale::text(
                    "已重新读取当前主机配置；表单现在基于最新 revision。",
                    "The current host configuration was reloaded. The form now uses its latest revision.",
                ).to_string());
                self.load_editor_credentials(host, window, cx);
                if needs_serial_scan {
                    self.refresh_serial_ports(cx);
                }
            }
            Ok(Some(_)) => {
                self.status = Some(crate::locale::text(
                    "读取返回的主机 ID 与请求不一致；已保留原表单，请重试。",
                    "The read returned a different host ID. The original form was preserved; retry the reload.",
                ).to_string());
            }
            Ok(None) => {
                self.status = Some(crate::locale::text(
                    "该主机已不存在；原表单仍保留，可重试读取或取消编辑。",
                    "This host no longer exists. The original form remains available; retry the read or cancel editing.",
                ).to_string());
            }
            Err(error) => {
                self.status = Some(
                    crate::locale::text(
                        format!(
                            "重新读取失败，原表单已保留，可重试：{}",
                            localized_error(&error)
                        ),
                        format!(
                            "Reload failed and the original form was preserved. You can retry: {}",
                            localized_error(&error)
                        ),
                    )
                    .to_string(),
                );
            }
        }
        cx.notify();
    }

    /// In local conflicts, the stable ID of ProfileService is reused for editing the loading path. The original entity is not discarded in advance.
    /// @author kongweiguang
    fn start_local_conflict_reload(
        &mut self,
        profile_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_reload_conflicted_host_editor() {
            return;
        }
        let still_target =
            self.active_editor_kind == Some(ConnectionsEditorKind::Local)
                && self.local_hosts.editor.as_ref().is_some_and(|editor| {
                    editor.profile_id == profile_id && editor.external_conflict
                });
        if !still_target {
            self.local_hosts.pending_action = None;
            self.status = Some(crate::locale::text(
                "冲突本地主机已变化；保留当前表单并重新选择目标。",
                "The conflicted local host changed. The current form was preserved; select the intended target again.",
            ).to_string());
            cx.notify();
            return;
        }
        self.local_hosts.pending_action = None;
        self.cancel_local_host_background_requests();
        self.conflict_reload_in_progress = Some(ConflictReloadTarget::Local(profile_id.clone()));
        self.load_local_profile_editor(
            profile_id,
            super::local_hosts::LocalHostEditorMode::Edit,
            window,
            cx,
        );
    }

    /// Re-read the complete snapshot of the host and group. Any configuration errors will display recovery prompts instead of showing a partial success list.
    /// @author kongweiguang
    pub(crate) fn reload(&mut self, cx: &mut Context<Self>) {
        self.reload_with_group_save_review(false, cx);
    }

    /// For use in multi-window broadcasting: Updates the host and group directories when the form is not in save or edit mode, to prevent conflicts with different CAS revisions across windows.
    ///
    /// @author kongweiguang
    pub(crate) fn sync_from_peer_window(&mut self, cx: &mut Context<Self>) {
        if !self.saving && !self.editor_open() && !self.presentation.shows_group_editor() {
            self.reload(cx);
        }
    }

    /// The host and the group share one read generation. Confirming that the host saves data will
    /// invalidate previous reads and trigger a reread of the agreed-upon graph. Only the explicitly
    /// initiated group checks can advance the status of unknown group saves. Expired reads do not
    /// carry any confirmation semantics.
    /// @author kongweiguang
    fn reload_with_group_save_review(
        &mut self,
        explicitly_requested_review: bool,
        cx: &mut Context<Self>,
    ) {
        if self.loading {
            if !explicitly_requested_review {
                self.reload_pending = true;
            }
            return;
        }
        self.loading = true;
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        let read_generation = self.host_snapshot_generation.capture();
        let review_group_save_on_success = explicitly_requested_review;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move {
                    let catalog = hosts.list_catalog().await?;
                    let groups = hosts.load_groups().await?;
                    let extra_group_memberships = catalog
                        .local_hosts
                        .iter()
                        .filter_map(|host| host.group_id.clone())
                        .collect::<Vec<_>>();
                    let plugin_host_memberships = catalog
                        .plugin_hosts
                        .iter()
                        .map(|host| (host.id.clone(), host.group_id.clone()))
                        .collect::<Vec<_>>();
                    Ok((
                        catalog.hosts.to_vec(),
                        extra_group_memberships,
                        plugin_host_memberships,
                        groups,
                    ))
                })
                .await;
            cx.update(|app| {
                let mut refresh_window_handle = None;
                let _ = this.update(app, |panel, cx| {
                    panel.loading = false;
                    match result {
                        Ok((rows, extra_group_memberships, plugin_host_memberships, groups)) => {
                            if !apply_host_snapshot_read_if_current(
                                &panel.host_snapshot_generation,
                                read_generation,
                                &mut panel.rows,
                                &mut panel.groups,
                                &mut panel.group_revision,
                                rows,
                                groups,
                            ) {
                                panel.restart_stale_host_snapshot_read(
                                    review_group_save_on_success,
                                    cx,
                                );
                                return;
                            }
                            panel.catalog_loaded = true;
                            panel.extra_group_memberships = extra_group_memberships;
                            panel.plugin_host_memberships = plugin_host_memberships;
                            panel.group_save_reconciliation =
                                group_save_reconciliation_after_readback(
                                    panel.group_save_reconciliation,
                                    review_group_save_on_success,
                                    true,
                                );
                            if panel
                                .selected_host
                                .as_ref()
                                .is_some_and(|id| !panel.rows.iter().any(|row| &row.id == id))
                            {
                                panel.selected_host = None;
                            }
                            if let Some(status) = panel.reconcile_pending_deletions_after_reload(cx)
                                && panel.status_after_reload.is_none()
                            {
                                panel.status_after_reload = Some(status);
                            }
                            // If there is a new reload pending, it means that the acknowledgment still
                            // refers to the old snapshot from before the request. It is necessary to
                            // wait until the latest round of reads is completed before resolving the
                            // target to be deleted, to avoid false reports of “no longer existing” due
                            // to using the old cache.
                            if !panel.reload_pending
                                && let Some(lookup) = panel.pending_delete_lookup.take()
                            {
                                panel.resolve_pending_delete_lookup(lookup, cx);
                            }
                            if let Some(status) = panel.status_after_reload.take() {
                                panel.status = Some(status);
                            } else if !panel.external_conflict && !panel.save_outcome_unknown {
                                panel.status = None;
                            }
                            if panel.editor.is_some() {
                                refresh_window_handle = Some(panel.window_handle);
                            }
                        }
                        Err(error) => {
                            if !panel.host_snapshot_generation.accepts(read_generation) {
                                panel.restart_stale_host_snapshot_read(
                                    review_group_save_on_success,
                                    cx,
                                );
                                return;
                            }
                            if review_group_save_on_success {
                                panel.status_after_reload = None;
                            }
                            let message = localized_error(&error);
                            if !panel.reload_pending && panel.pending_delete_lookup.take().is_some()
                            {
                                cx.emit(ConnectionsEvent::DeletionNotice {
                                    message: message.clone(),
                                });
                            }
                            panel.status = Some(message);
                        }
                    }
                    cx.notify();
                    if panel.reload_pending {
                        panel.reload_pending = false;
                        panel.reload(cx);
                    }
                });
                if let Some(window_handle) = refresh_window_handle {
                    let _ = window_handle.update(app, |_, window, app| {
                        let _ = this.update(app, |panel, cx| {
                            panel.refresh_clean_editor(window, cx);
                        });
                    });
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Invalid read requests will be discarded, and new reads will be performed immediately. Explicit grouping markers are retained during retries, while old acknowledgments are not used for further processing.
    ///
    /// @author kongweiguang
    fn restart_stale_host_snapshot_read(
        &mut self,
        explicitly_requested_review: bool,
        cx: &mut Context<Self>,
    ) {
        self.loading = false;
        // This round of forced rereading covers all ordinary refresh requests that are currently in transit, preventing the old generation of receipts from triggering another round of rereading.
        self.reload_pending = false;
        self.reload_with_group_save_review(explicitly_requested_review, cx);
    }

    /// The selection of a regular host will take over the connection channel. Therefore, it is necessary to notify the transmission selection queue to cancel the operation, so that subsequent requests do not overwrite the new connection.
    ///
    /// @author kongweiguang
    pub(super) fn select_host(&mut self, host_id: HostId, cx: &mut Context<Self>) {
        self.cancel_connection_request(cx);
        self.status = None;
        self.selected_host = Some(host_id.clone());
        cx.emit(ConnectionsEvent::HostSelected { host_id });
        cx.notify();
    }

    /// New connections allocate new generations for handling requests. Even if old requests are returned later, they cannot yet release their connection results.
    fn begin_connection_request(&mut self) -> (u64, ConnectionRequestCancellation) {
        self.connection_request.begin()
    }

    /// When selecting, canceling, or replacing the target, report the cancellation of the file selection to ensure that the intended processing for the other side can continue.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_connection_request(&mut self, cx: &mut Context<Self>) {
        self.cancel_connection_request_with_reason(true, cx);
    }

    /// It is necessary to distinguish between user cancellations and other connection attempts, to prevent the file queue from overwriting the newly initiated terminal connection.
    ///
    /// @author kongweiguang
    fn cancel_connection_request_with_reason(&mut self, interrupted: bool, cx: &mut Context<Self>) {
        self.connection_request.cancel();
        self.sidebar_container_intent = None;
        self.sidebar_container_failure = None;
        if let Some(request_id) = self.sftp_selection_request_id.take() {
            cx.emit(ConnectionsEvent::SftpSelectionFinished {
                request_id,
                message: None,
                interrupted,
            });
        }
    }

    /// After selecting the file, do not modify the side panel. Simply select the host you want to use. Once the host existence is confirmed and the protocol verification is successful, the file will be directly sent to the Root node.
    ///
    /// Even if the SFTP unit is disabled, the old entries will still remain in the list. In such
    /// cases, it becomes impossible to read the remote directories anymore. The SSH host also
    /// relies on the SSH connection mechanism, so it’s necessary to check both aspects carefully
    /// before enabling or disabling it. It’s important to avoid using the same exit point for both
    /// operations, as this could lead to mistakenly marking invalid hosts as still eligible for
    /// processing.
    ///
    /// @author kongweiguang
    pub(crate) fn request_sftp_selection(
        &mut self,
        host_id: &HostId,
        request_id: String,
        cx: &mut Context<Self>,
    ) {
        self.cancel_connection_request(cx);
        let host = self.rows.iter().find(|host| &host.id == host_id).cloned();
        let Some(host) = host else {
            self.reject_sftp_selection(
                request_id,
                crate::locale::text(
                    "主机不存在、未启用 SFTP 或起始目录无效，请刷新后重试。",
                    "The host is unavailable, SFTP is disabled, or its start directory is invalid. Refresh and try again.",
                )
                .to_string(),
                cx,
            );
            return;
        };
        if !self.hosts.protocol_enabled(RemoteProtocol::Sftp) {
            self.reject_sftp_selection(
                request_id,
                crate::locale::text(
                    "SFTP 已禁用，请先在插件设置中启用。",
                    "SFTP is disabled. Enable it in plugin settings first.",
                )
                .to_string(),
                cx,
            );
            return;
        }
        if host.protocol == RemoteProtocol::Ssh && !self.hosts.protocol_enabled(RemoteProtocol::Ssh)
        {
            self.reject_sftp_selection(
                request_id,
                crate::locale::text(
                    "SSH 已禁用，请先在插件设置中启用。",
                    "SSH is disabled. Enable it in plugin settings first.",
                )
                .to_string(),
                cx,
            );
            return;
        }
        let endpoint = host_sftp_capable(host.protocol, host.sftp_options.enabled)
            .then(|| {
                FileEndpoint::remote(
                    host.id.clone(),
                    host.sftp_options
                        .remote_start_directory
                        .as_deref()
                        .unwrap_or("/"),
                )
                .ok()
            })
            .flatten();
        let Some(endpoint) = endpoint else {
            self.reject_sftp_selection(
                request_id,
                crate::locale::text(
                    "主机不存在、未启用 SFTP 或起始目录无效，请刷新后重试。",
                    "The host is unavailable, SFTP is disabled, or its start directory is invalid. Refresh and try again.",
                )
                .to_string(),
                cx,
            );
            return;
        };
        self.sftp_selection_request_id = Some(request_id.clone());
        self.emit_action(
            PendingAction::SftpSelection {
                endpoint,
                request_id,
            },
            cx,
        );
    }

    /// The choices rejected by the gate only result in failed rejections and the host directory is
    /// refreshed. Since `sftp_selection_request_id` is not written, the Root queue will be advanced
    /// immediately, and subsequent connection attempts will not be blocked by a pre-check that
    /// never actually starts.
    ///
    /// @author kongweiguang
    fn reject_sftp_selection(
        &mut self,
        request_id: String,
        message: String,
        cx: &mut Context<Self>,
    ) {
        cx.emit(ConnectionsEvent::SftpSelectionFinished {
            request_id,
            message: Some(message),
            interrupted: false,
        });
        self.reload(cx);
    }

    /// Canceling the specified selection will only terminate the same request identity. Late results will no longer be displayed in the workbench.
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_sftp_selection(&mut self, request_id: &str, cx: &mut Context<Self>) {
        if self.sftp_selection_request_id.as_deref() != Some(request_id) {
            return;
        }
        self.cancel_connection_request_with_reason(false, cx);
        cx.notify();
    }

    /// When requesting a connection via an independent host navigation system, the current protocol mapping and host verification processes are reused.
    pub fn request_connect_host(&mut self, host_id: &HostId, cx: &mut Context<Self>) {
        self.select_host(host_id.clone(), cx);
        self.connect_selected(false, cx);
    }

    /// When the Root verifies the provider’s intentions, it only proceeds with the original connection process, avoiding any potential recursive assignments.
    pub(crate) fn request_connect_builtin_host(
        &mut self,
        host_id: &HostId,
        expected_protocol: RemoteProtocol,
        cx: &mut Context<Self>,
    ) -> bool {
        if !host_rows_contain_protocol(
            self.rows.iter().map(|host| (&host.id, host.protocol)),
            host_id,
            expected_protocol,
        ) {
            return false;
        }
        self.select_host(host_id.clone(), cx);
        self.connect_selected_with_destination_direct(false, false, None, cx);
        true
    }

    /// The request for maintaining a separate identity for the sidebar container is handed over to Root. The existence of the host and the SSH protocol are verified simultaneously here.
    ///
    /// @author kongweiguang
    pub(crate) fn request_connect_host_for_container(
        &mut self,
        host_id: &HostId,
        intent_id: String,
        cx: &mut Context<Self>,
    ) -> bool {
        if !host_rows_contain_protocol(
            self.rows.iter().map(|host| (&host.id, host.protocol)),
            host_id,
            RemoteProtocol::Ssh,
        ) {
            return false;
        }
        self.select_host(host_id.clone(), cx);
        // After the synchronization is completed, there will be no further acknowledgment messages. The intention is to keep the Root bound to its original ID, with results indicating success or failure.
        self.sidebar_container_failure = None;
        self.sidebar_container_intent = Some(intent_id.clone());
        self.emit_action(
            PendingAction::Terminal {
                host_id: host_id.clone(),
                target: SessionTarget::Ssh(SshSessionTarget {
                    host_id: host_id.clone(),
                    working_directory: None,
                    command: None,
                }),
                intent_id: Some(intent_id),
            },
            cx,
        );
        true
    }

    /// For combined roots, it is sufficient to know whether the original request is still valid. Once the cancel or failure occurs, the intention to continue the process will be released immediately.
    /// @author kongweiguang
    pub(crate) fn sidebar_container_intent_is_current(&self, intent_id: &str) -> bool {
        self.sidebar_container_intent.as_deref() == Some(intent_id)
    }

    /// Errors only re-trigger the original request; normal connections or subsequent requests cannot borrow from the old failures, nor are private diagnostics exposed to the Root.
    /// @author kongweiguang
    pub(crate) fn sidebar_container_failure(&self, intent_id: &str) -> Option<&str> {
        self.sidebar_container_failure
            .as_ref()
            .filter(|(id, _)| id == intent_id)
            .map(|(_, message)| message.as_str())
    }

    /// When using the menu to open a snapshot, it captures the protocol verification of the current
    /// panel. This prevents the same HostId from being interpreted as another protocol after
    /// asynchronous reloading. After matching, the existing connection is reused synchronously. If
    /// the target is missing or the protocol changes, neither the selection is modified nor a new
    /// connection is initiated.
    /// @author kongweiguang
    pub fn request_connect_host_for_protocol(
        &mut self,
        host_id: &HostId,
        expected_protocol: RemoteProtocol,
        cx: &mut Context<Self>,
    ) -> bool {
        if !host_rows_contain_protocol(
            self.rows.iter().map(|host| (&host.id, host.protocol)),
            host_id,
            expected_protocol,
        ) {
            return false;
        }
        self.request_connect_host(host_id, cx);
        true
    }

    /// The temporary switch of the client only affects this particular request. After that, the request will continue to be processed through the host provider and will still undergo protocol validation.
    ///
    /// @author kongweiguang
    pub fn request_connect_rdp_with_mode(
        &mut self,
        host_id: &HostId,
        mode: RdpClientMode,
        cx: &mut Context<Self>,
    ) {
        if !host_rows_contain_protocol(
            self.rows.iter().map(|host| (&host.id, host.protocol)),
            host_id,
            RemoteProtocol::Rdp,
        ) {
            self.status = Some(
                crate::locale::text(
                    "RDP 主机已变化，请刷新后重试。",
                    "The RDP host has changed. Refresh and try again.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        self.select_host(host_id.clone(), cx);
        self.connect_selected_with_destination(false, false, None, Some(mode), cx);
    }

    /// When requesting SFTP from an independent host, the existing protocols and host verification mechanisms can be reused. Additionally, the target is determined without relying on information provided by active terminals.
    pub fn request_open_sftp_host(&mut self, host_id: &HostId, cx: &mut Context<Self>) {
        self.select_host(host_id.clone(), cx);
        self.connect_selected(true, cx);
    }

    /// Creating a transfer tab still uses the same connection verification method. Only the final consumer is different from the file panel on the right rail.
    ///
    /// @author kongweiguang
    pub fn request_create_sftp_transfer_tab_host(
        &mut self,
        host_id: &HostId,
        cx: &mut Context<Self>,
    ) {
        self.select_host(host_id.clone(), cx);
        self.connect_selected_for_transfer_tab(cx);
    }

    /// Select the host from the left-hand column. Ensure that the Ops target continues to receive
    /// the explicitly selected HostId. Deletion transactions that are currently in progress cannot
    /// be canceled due to ordinary selection processes.
    /// @author kongweiguang
    fn select_saved_host(&mut self, host_id: &HostId, cx: &mut Context<Self>) {
        if !self.configuration_mutation_busy {
            self.pending_host_deletion = None;
            self.pending_group_deletion = None;
        }
        self.presentation.show_host_selection();
        self.select_host(host_id.clone(), cx);
    }

    /// In the left column, edit actions reuse the snapshot of the current list and the same revision CAS form.
    /// @author kongweiguang
    pub fn edit_saved_host(
        &mut self,
        host_id: &HostId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_host_editor_replacement(cx) {
            return;
        }
        self.select_saved_host(host_id, cx);
        self.edit_host(host_id, window, cx);
    }

    /// The replication process only involves the reuse of those fields that can be edited publicly. The form will then be disconnected from the source aggregate and all related vaults.
    /// @author kongweiguang
    pub fn duplicate_saved_host(
        &mut self,
        host_id: &HostId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.duplicate_saved_host_with_protocol(host_id, None, window, cx);
    }

    /// SFTP can explicitly derive new SSH drafts, reusing fields such as addresses and groups. However, it does not inherit any credentials from the source host, nor does it override those credentials.
    /// @author kongweiguang
    pub fn duplicate_saved_host_as_ssh(
        &mut self,
        host_id: &HostId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.duplicate_saved_host_with_protocol(host_id, Some(RemoteProtocol::Ssh), window, cx);
    }

    /// Two types of replication sharing: draft replacement, read-only, and existence-based gatekeeping; protocol conversion should be completed before constructing a clean baseline.
    /// @author kongweiguang
    fn duplicate_saved_host_with_protocol(
        &mut self,
        host_id: &HostId,
        protocol: Option<RemoteProtocol>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_host_editor_replacement(cx) {
            return;
        }
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            self.status = Some(
                crate::locale::text(
                    "配置处于只读恢复模式，不能复制主机。",
                    "Configuration is read-only during recovery; hosts cannot be duplicated.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let Some(mut host) = self.rows.iter().find(|row| &row.id == host_id).cloned() else {
            self.status = Some(
                crate::locale::text(
                    "主机已不存在，请刷新列表。",
                    "The host no longer exists. Refresh the list.",
                )
                .to_string(),
            );
            self.reload(cx);
            return;
        };
        // Copying will create a new host that needs to be saved. The target protocol cannot bypass
        // the newly created gate either. Even if the original host is still available, the copy
        // under the disabled protocol cannot connect. Therefore, it is not possible to open the
        // editor without copying the credentials.
        let copy_protocol = protocol.unwrap_or(host.protocol);
        if !self.hosts.protocol_enabled(copy_protocol) {
            let label = super::host_navigation::host_protocol_label(copy_protocol);
            self.status = Some(
                    crate::locale::text(
                        format!(
                            "{label} 已禁用，无法复制为该协议主机。请先在插件设置中启用。"
                        ),
                        format!(
                            "{label} is disabled; the host cannot be copied with this protocol. Enable it in plugin settings first."
                        ),
                    )
                    .to_string(),
                );
            cx.notify();
            return;
        }
        if let Some(protocol) = protocol {
            if host.protocol != RemoteProtocol::Sftp {
                self.status = Some(
                    crate::locale::text(
                        "源主机协议已变化，请刷新列表后重试。",
                        "The source protocol changed. Refresh the list and try again.",
                    )
                    .to_string(),
                );
                cx.notify();
                return;
            }
            host.protocol = protocol;
        }
        self.select_saved_host(host_id, cx);
        self.cancel_serial_port_scan();
        self.cancel_editor_credentials_load();
        if let Some(mut editor) = self.editor.take() {
            editor.clear_secrets(window, cx);
        }
        self.editor = Some(HostEditor::duplicate(&host, &self.groups, window, cx));
        self.pending_new_host_id = None;
        self.editor_group_revision = self.group_revision.clone();
        self.external_conflict = false;
        self.status = Some(crate::locale::text(
            "已创建未保存副本；凭据不会复制，请为新主机重新录入。",
            "A new unsaved copy is ready. Credentials were not copied; enter them for this host.",
        ).to_string());
        cx.notify();
    }

    /// Create hosts based on specific rows or groups: Groups (including those that are not yet
    /// grouped) are used as initial values for clean drafts. This approach does not have any
    /// permanent effects on the data. If the replacement fails, the original form will be retained;
    /// neither the user’s draft group will be changed nor anything else modified.
    /// @author kongweiguang
    pub fn begin_create_host_in_group(
        &mut self,
        group_id: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(group_id) = group_id
            && !self.groups.iter().any(|group| group.id == group_id)
        {
            self.status = Some(
                crate::locale::text(
                    "分组已不存在，请刷新后重试。",
                    "The group no longer exists. Refresh and try again.",
                )
                .to_string(),
            );
            self.reload(cx);
            return;
        }
        if !self.create_host(window, cx) {
            return;
        }
        if let Some(editor) = self.editor.as_mut() {
            editor.preselect_group(group_id.map(str::to_owned), window, cx);
        }
        // Creating a new instance from a specific row effectively means the user explicitly selects that target. Subsequent operations such as “adding hosts” will use the same default values.
        self.last_selected_group = group_id.map(str::to_owned);
        cx.notify();
    }

    /// Has the effective directory snapshot loading been completed at least once? The Root only synchronizes and cleans up expired selected states after the directory is ready.
    ///
    /// @author kongweiguang
    pub(crate) fn catalog_loaded(&self) -> bool {
        self.catalog_loaded
    }

    /// Determine whether the specified remote host still exists in the loaded directory snapshot. This is necessary to clean up the Root expired selected state promptly after deletion.
    ///
    /// @author kongweiguang
    pub(crate) fn contains_remote_host(&self, host_id: &HostId) -> bool {
        self.rows.iter().any(|host| &host.id == host_id)
    }

    /// Determine whether the specified plugin host still exists in the loaded directory snapshot. This is necessary for cleaning up the Root expired selected state after group cascading deletion.
    ///
    /// @author kongweiguang
    pub(crate) fn contains_plugin_host(&self, host_id: &HostId) -> bool {
        self.plugin_host_memberships
            .iter()
            .any(|(id, _)| id == host_id)
    }

    /// Delete the shared gate before confirmation: To prevent read-only recovery, submission while in transit, asynchronous verification, or simultaneous deletion of the second confirmation.
    ///
    /// @author kongweiguang
    fn guard_deletion_request(&mut self, cx: &mut Context<Self>) -> bool {
        if self.configuration_mutation_busy
            || self.local_hosts.saving
            || self.local_hosts.save_outcome_unknown
            || self.has_active_or_pending_deletion()
            || self.editor_open()
            || self.presentation.shows_group_editor()
            || self.pending_external_username.is_some()
            || self.pending_external_password.is_some()
        {
            let message = crate::locale::text(
                "请先完成或取消当前操作，再发起删除。",
                "Finish or cancel the current operation before starting another deletion.",
            )
            .to_string();
            self.status = Some(message.clone());
            cx.emit(ConnectionsEvent::DeletionNotice { message });
            cx.notify();
            return false;
        }
        true
    }

    /// After the asynchronous refresh of the directory is completed, continue to open the suspended deletion confirmation. If the target still does not exist in the latest snapshot, a clear prompt will be given.
    ///
    /// @author kongweiguang
    fn resolve_pending_delete_lookup(
        &mut self,
        lookup: PendingDeleteLookup,
        cx: &mut Context<Self>,
    ) {
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery
            || self.configuration_mutation_busy
            || self.local_hosts.saving
            || self.local_hosts.save_outcome_unknown
            || self.has_active_or_pending_deletion()
            || self.editor_open()
            || self.presentation.shows_group_editor()
            || self.pending_external_username.is_some()
            || self.pending_external_password.is_some()
        {
            return;
        }
        match lookup {
            PendingDeleteLookup::Host(host_id) => {
                if let Some(revision) = self
                    .rows
                    .iter()
                    .find(|host| host.id == host_id)
                    .map(|host| host.revision.clone())
                {
                    self.pending_host_deletion = Some(PendingHostDeletion {
                        host_id,
                        revision,
                        error: None,
                    });
                    self.status = None;
                } else {
                    let message = crate::locale::text(
                        "主机已不存在，请刷新后重试。",
                        "The host no longer exists. Refresh and try again.",
                    )
                    .to_string();
                    self.status = Some(message.clone());
                    cx.emit(ConnectionsEvent::DeletionNotice { message });
                }
            }
            PendingDeleteLookup::Group(group_id) => {
                if let Some(revision) = self.group_revision.clone()
                    && self.groups.iter().any(|group| group.id == group_id)
                {
                    self.pending_group_deletion = Some(PendingGroupDeletion {
                        group_id,
                        revision,
                        delete_hosts: true,
                        error: None,
                    });
                    self.editing_group_id = None;
                    self.status = None;
                } else {
                    let message = crate::locale::text(
                        "分组已不存在，请刷新后重试。",
                        "The group no longer exists. Refresh and try again.",
                    )
                    .to_string();
                    self.status = Some(message.clone());
                    cx.emit(ConnectionsEvent::DeletionNotice { message });
                }
            }
        }
    }

    /// Confirm the deletion of the bound host and update it in the list. If the system is currently
    /// refreshing or the target has just been changed and has not yet entered the cache, complete a
    /// read of the latest directory first before opening the confirmation card. Do not cancel any
    /// ongoing connection requests for other hosts.
    /// @author kongweiguang
    pub fn request_delete_host(&mut self, host_id: &HostId, cx: &mut Context<Self>) {
        self.start_configuration_watch(cx);
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            let message = crate::locale::text(
                "配置处于只读恢复模式，不能删除主机。",
                "Configuration is read-only during recovery; hosts cannot be deleted.",
            )
            .to_string();
            self.status = Some(message.clone());
            cx.emit(ConnectionsEvent::DeletionNotice { message });
            cx.notify();
            return;
        }
        if !self.guard_deletion_request(cx) {
            return;
        }
        if !self.loading
            && let Some(revision) = self
                .rows
                .iter()
                .find(|host| &host.id == host_id)
                .map(|host| host.revision.clone())
        {
            self.pending_delete_lookup = None;
            self.pending_host_deletion = Some(PendingHostDeletion {
                host_id: host_id.clone(),
                revision,
                error: None,
            });
            self.status = None;
            cx.notify();
            return;
        }
        self.pending_delete_lookup = Some(PendingDeleteLookup::Host(host_id.clone()));
        self.reload(cx);
    }

    /// Is the panel currently stuck on a deletion confirmation that has not been processed yet? The
    /// Root uses this information to determine the location of Escape, thereby preventing any key
    /// presses from being sent to the terminal or global shortcuts.
    ///
    /// @author kongweiguang
    pub(crate) fn has_pending_deletion_confirmation(&self) -> bool {
        self.pending_host_deletion.is_some()
            || self.pending_group_deletion.is_some()
            || self.local_hosts.pending_delete.is_some()
    }

    /// Does the panel have any deleted processes that are already open or in asynchronous verification? It serves as a single definition source for all mutually exclusive gate controls, exit blockages, and import blockages.
    ///
    /// @author kongweiguang
    pub(crate) fn has_active_or_pending_deletion(&self) -> bool {
        self.has_pending_deletion_confirmation()
            || self.pending_delete_lookup.is_some()
            || self.local_hosts.delete_checking
    }

    /// Cancel the deletion confirmation at the top level; writing to the gate, unknown receipts,
    /// and read-only recovery still require judgment by each cancelation entry. The root modal
    /// escape, panel escape, and mask click are all unified through this entry to avoid
    /// inconsistencies in cancellation feedback.
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_pending_deletion_confirmation(&mut self, cx: &mut Context<Self>) {
        if self.local_hosts.pending_delete.is_some() {
            if self.local_hosts.saving || self.local_hosts.save_outcome_unknown {
                let message = if self.local_hosts.save_outcome_unknown {
                    crate::locale::text(
                        "本地主机删除回执未知，请先刷新并核对配置。",
                        "The local host delete receipt is unknown. Refresh and review first.",
                    )
                    .to_string()
                } else {
                    crate::locale::text(
                        "本地主机删除正在提交，完成前不能取消确认。",
                        "The local host deletion is being submitted; its confirmation cannot be cancelled yet.",
                    )
                    .to_string()
                };
                self.status = Some(message);
                cx.notify();
                return;
            }
            self.cancel_delete_local_host(cx);
            self.status = Some(
                crate::locale::text(
                    "已取消本地主机删除确认。",
                    "Local host deletion confirmation cancelled.",
                )
                .to_string(),
            );
            cx.notify();
        } else if self.pending_host_deletion.is_some() {
            if self.configuration_mutation_busy {
                let message = crate::locale::text(
                    "主机删除正在提交，完成前不能取消确认。",
                    "The host deletion is being submitted; its confirmation cannot be cancelled yet.",
                )
                .to_string();
                if let Some(pending) = self.pending_host_deletion.as_mut() {
                    pending.error = Some(message.clone());
                }
                self.status = Some(message);
                cx.notify();
                return;
            }
            self.cancel_host_deletion(cx);
            if self.pending_host_deletion.is_none() {
                self.status = Some(
                    crate::locale::text(
                        "已取消主机删除确认。",
                        "Host deletion confirmation cancelled.",
                    )
                    .to_string(),
                );
            }
            cx.notify();
        } else if self.pending_group_deletion.is_some() {
            if self.configuration_mutation_busy {
                let message = crate::locale::text(
                    "分组删除正在提交，完成前不能取消确认。",
                    "The group deletion is being submitted; its confirmation cannot be cancelled yet.",
                )
                .to_string();
                if let Some(pending) = self.pending_group_deletion.as_mut() {
                    pending.error = Some(message.clone());
                }
                self.status = Some(message);
                cx.notify();
                return;
            }
            self.cancel_group_deletion(cx);
            if self.pending_group_deletion.is_none() {
                self.status = Some(
                    crate::locale::text(
                        "已取消分组删除确认。",
                        "Group deletion confirmation cancelled.",
                    )
                    .to_string(),
                );
            }
            cx.notify();
        }
    }

    /// After the reload is successful, check whether the target to be deleted is still in the
    /// latest snapshot. If the target disappears, it is necessary to follow the existing cancel
    /// path: cleanup of pending items and Root return surface. This prevents the situation where
    /// active=true while the confirmation layer is empty. Keep the confirmation during the writing
    /// process, and let the acknowledgment handle the cleanup. Also, provide a reason for the
    /// issue.
    ///
    /// @author kongweiguang
    fn reconcile_pending_deletions_after_reload(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let mut status = None;
        if self.pending_host_deletion.is_some() && !self.host_deletion_confirmation_visible() {
            if self.configuration_mutation_busy {
                status = Some(
                    crate::locale::text(
                        "主机删除目标已被刷新移除；提交结果仍在核对，完成前不会自动重试。",
                        "The host deletion target was removed by the refresh; its outcome is still being confirmed and will not be retried automatically.",
                    )
                    .to_string(),
                );
            } else {
                self.cancel_host_deletion(cx);
                status = Some(
                    crate::locale::text(
                        "主机删除目标已不存在；已取消删除确认。",
                        "The host deletion target no longer exists; the confirmation was cancelled.",
                    )
                    .to_string(),
                );
            }
        }
        if self.pending_group_deletion.is_some() && !self.group_deletion_confirmation_visible() {
            if self.configuration_mutation_busy {
                status.get_or_insert_with(|| {
                    crate::locale::text(
                        "分组删除目标已被刷新移除；提交结果仍在核对，完成前不会自动重试。",
                        "The group deletion target was removed by the refresh; its outcome is still being confirmed and will not be retried automatically.",
                    )
                    .to_string()
                });
            } else {
                self.cancel_group_deletion(cx);
                status = Some(
                    crate::locale::text(
                        "分组删除目标已不存在；已取消删除确认。",
                        "The group deletion target no longer exists; the confirmation was cancelled.",
                    )
                    .to_string(),
                );
            }
        }
        status
    }

    /// Revokes the deletion confirmation that has not yet been submitted. When there are no background deletion tasks occurring, no persistent data will be affected.
    /// @author kongweiguang
    pub fn cancel_host_deletion(&mut self, cx: &mut Context<Self>) {
        if !self.configuration_mutation_busy {
            self.pending_host_deletion = None;
            cx.emit(ConnectionsEvent::HostDeletionDismissed);
            cx.notify();
        }
    }

    /// After confirmation by the user, only one submission of the original revision is required. Any subsequent deletions will be handled through security checks conducted by the application.
    /// @author kongweiguang
    pub fn confirm_host_deletion(&mut self, cx: &mut Context<Self>) {
        if self.configuration_mutation_busy
            || self.recovery.mode == ConfigurationMode::ReadOnlyRecovery
        {
            return;
        }
        let Some(pending) = self.pending_host_deletion.as_mut() else {
            return;
        };
        pending.error = None;
        let pending = pending.clone();
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        self.configuration_mutation_busy = true;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move {
                    hosts.delete_host(&pending.host_id, &pending.revision).await
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |panel, cx| panel.finish_host_deletion(result, cx));
            });
        })
        .detach();
        self.status = Some(
            crate::locale::text("正在删除主机配置…", "Deleting host configuration…").to_string(),
        );
        cx.notify();
    }

    /// Count the total number of hosts within the specified group (including remote, local, and plugin hosts). This ensures that the confirmed deletion effect accurately reflects the actual scope of impact.
    ///
    /// @author kongweiguang
    pub(super) fn affected_hosts_in_group(&self, group_id: &str) -> usize {
        let remote = self
            .rows
            .iter()
            .filter(|host| host.group_id.as_deref() == Some(group_id))
            .count();
        let local = self
            .extra_group_memberships
            .iter()
            .filter(|member| member.as_str() == group_id)
            .count();
        let plugin = self
            .plugin_host_memberships
            .iter()
            .filter(|(_, member)| member.as_deref() == Some(group_id))
            .count();
        remote + local + plugin
    }

    /// Determines whether the group should be deleted along with all its hosts. This parameter cannot be changed once it has been submitted.
    ///
    /// @author kongweiguang
    pub fn set_group_deletion_include_hosts(&mut self, delete_hosts: bool, cx: &mut Context<Self>) {
        if self.configuration_mutation_busy {
            return;
        }
        if let Some(pending) = self.pending_group_deletion.as_mut() {
            pending.delete_hosts = delete_hosts;
            pending.error = None;
            cx.notify();
        }
    }

    /// When confirming the deletion of a group, the current file revision is captured. By default,
    /// cascading deletion of hosts within the group is enabled, and users can choose to delete only
    /// the group. If the panel is refreshing or the group has just been created and has not yet
    /// been cached, wait for the latest snapshot before opening the confirmation card to avoid
    /// false reports stating that the group no longer exists.
    /// @author kongweiguang
    pub fn request_delete_group(&mut self, group_id: &str, cx: &mut Context<Self>) {
        self.start_configuration_watch(cx);
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            let message = crate::locale::text(
                "配置处于只读恢复模式，不能删除分组。",
                "Configuration is read-only during recovery; groups cannot be deleted.",
            )
            .to_string();
            self.status = Some(message.clone());
            cx.emit(ConnectionsEvent::DeletionNotice { message });
            cx.notify();
            return;
        }
        if !self.guard_deletion_request(cx) {
            return;
        }
        if !self.loading
            && let Some(revision) = self.group_revision.clone()
            && self.groups.iter().any(|group| group.id == group_id)
        {
            self.pending_delete_lookup = None;
            self.pending_group_deletion = Some(PendingGroupDeletion {
                group_id: group_id.to_owned(),
                revision,
                delete_hosts: true,
                error: None,
            });
            self.editing_group_id = None;
            self.status = None;
            cx.notify();
            return;
        }
        self.pending_delete_lookup = Some(PendingDeleteLookup::Group(group_id.to_owned()));
        self.reload(cx);
    }

    /// When canceling the group deletion of the popover, the original group and host ownership will be retained, and no configuration will be written.
    /// @author kongweiguang
    pub fn cancel_group_deletion(&mut self, cx: &mut Context<Self>) {
        if !self.configuration_mutation_busy {
            self.pending_group_deletion = None;
            cx.notify();
        }
    }

    /// Cancel the selection of policies to delete groups in a single atomic configuration
    /// transaction. By default, both the hosts within the group and any reference credentials will
    /// be deleted and cleared. If canceled, only the groups will be deleted, and the hosts within
    /// the groups will remain ungrouped.
    /// @author kongweiguang
    pub fn confirm_group_deletion(&mut self, cx: &mut Context<Self>) {
        if self.configuration_mutation_busy
            || self.recovery.mode == ConfigurationMode::ReadOnlyRecovery
        {
            return;
        }
        let Some(pending) = self.pending_group_deletion.as_mut() else {
            return;
        };
        pending.error = None;
        let pending = pending.clone();
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        self.configuration_mutation_busy = true;
        if pending.delete_hosts {
            cx.spawn(async move |this, cx| {
                let result = executor
                    .run(move |_| async move {
                        hosts
                            .delete_group_and_hosts(pending.group_id, pending.revision)
                            .await
                    })
                    .await;
                cx.update(|app| {
                    let _ = this.update(app, |panel, cx| {
                        panel.finish_group_cascade_deletion(result, cx)
                    });
                });
            })
            .detach();
            self.status = Some(
                crate::locale::text("正在删除分组及主机…", "Deleting group and hosts…").to_string(),
            );
        } else {
            cx.spawn(async move |this, cx| {
                let result = executor
                    .run(move |_| async move {
                        hosts
                            .delete_group(pending.group_id, None, pending.revision)
                            .await
                    })
                    .await;
                cx.update(|app| {
                    let _ = this.update(app, |panel, cx| panel.finish_group_deletion(result, cx));
                });
            })
            .detach();
            self.status = Some(crate::locale::text("正在删除分组…", "Deleting group…").to_string());
        }
        cx.notify();
    }

    /// In the left-hand column, there is an editor for creating new entries. The configuration is still applied using the existing “save_group/CAS” button.
    /// @author kongweiguang
    pub fn begin_create_group(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.begin_create_group_internal(false, window, cx)
    }

    /// The groups created in the host editor are only temporary solutions for presentations. The original entities and drafts remain in the panel permanently.
    /// @author kongweiguang
    pub(super) fn begin_create_group_for_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.group_editor_return.is_some() {
            self.status = Some(
                crate::locale::text(
                    "当前分组创建尚未结束，请先保存或取消。",
                    "The current group creation is still active. Save or cancel it first.",
                )
                .to_string(),
            );
            cx.notify();
            return false;
        }
        let Some(editor_kind) = self.active_editor_kind.filter(|kind| match kind {
            ConnectionsEditorKind::Remote => self.editor.is_some(),
            ConnectionsEditorKind::Local => self.local_hosts.editor.is_some(),
        }) else {
            return false;
        };
        if self.begin_create_group_internal(true, window, cx) {
            self.group_editor_return = Some(GroupEditorReturn { editor_kind });
            true
        } else {
            false
        }
    }

    /// Configure, delete, or handle unknown results related to the gate between regular entry points and editor entries. The caller can only choose whether to keep the host form or not.
    /// @author kongweiguang
    fn begin_create_group_internal(
        &mut self,
        keep_host_editor: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.configuration_mutation_busy
            || (!keep_host_editor && (self.editor.is_some() || self.local_hosts.editor.is_some()))
        {
            self.status = Some(crate::locale::text(
                "请先完成当前配置操作或主机编辑，再创建分组。",
                "Finish the current configuration operation or host edit before creating a group.",
            ).to_string());
            cx.notify();
            return false;
        }
        if self.has_active_or_pending_deletion()
            || self.local_hosts.saving
            || self.local_hosts.save_outcome_unknown
        {
            self.status = Some(
                crate::locale::text(
                    "请先完成或取消待确认的删除操作。",
                    "Finish or cancel the pending deletion before creating a group.",
                )
                .to_string(),
            );
            cx.notify();
            return false;
        }
        if self.group_save_reconciliation.is_some() {
            // During reentrancy, only the original draft and verification interface are restored, without replacing the name or automatically replaying the process.
            self.presentation.show_group_editor();
            self.group_name_input
                .update(cx, |input, cx| input.focus(window, cx));
            self.status = Some(
                crate::locale::text(
                    "先核对上次分组保存结果；当前草稿已保留。",
                    "Review the previous group save outcome first. The current draft is preserved.",
                )
                .to_string(),
            );
        } else {
            if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
                self.status = Some(
                    crate::locale::text(
                        "配置处于只读恢复模式，不能创建分组。",
                        "Configuration is read-only during recovery; groups cannot be created.",
                    )
                    .to_string(),
                );
                cx.notify();
                return false;
            }
            if self.presentation.shows_group_editor() || self.editing_group_id.is_some() {
                self.status = Some(
                    crate::locale::text(
                        "已有分组编辑草稿，请先保存或取消。",
                        "A group editor is already open. Save or cancel it first.",
                    )
                    .to_string(),
                );
                cx.notify();
                return false;
            }
            self.presentation.show_group_editor();
            self.editing_group_id = None;
            self.group_name_input.update(cx, |input, cx| {
                input.set_value(String::new(), window, cx);
                input.focus(window, cx);
            });
            self.status = None;
        }
        cx.notify();
        true
    }

    /// Explicitly verify the snapshot of the current group; after reading back the snapshot, the user still needs to decide whether to submit a new request or not.
    /// @author kongweiguang
    pub fn verify_group_save_outcome(&mut self, cx: &mut Context<Self>) {
        if self.configuration_mutation_busy
            || self.loading
            || !self.presentation.shows_group_editor()
            || self.group_save_reconciliation != Some(GroupSaveReconciliation::NeedsReadback)
        {
            return;
        }
        self.status_after_reload = Some(crate::locale::text(
            "分组配置已重新读取；以下是当前事实，不代表上次保存成功。",
            "Group configuration was re-read. The current facts below do not confirm that the prior save succeeded.",
        ).to_string());
        self.reload_with_group_save_review(true, cx);
    }

    /// Users will only release the retry lock after successfully reading back the configured data. Only new operations are allowed here; old transactions are not automatically replayed.
    /// @author kongweiguang
    pub fn acknowledge_group_save_review(&mut self, cx: &mut Context<Self>) {
        if !self.presentation.shows_group_editor()
            || self.group_save_reconciliation != Some(GroupSaveReconciliation::AwaitingUserDecision)
        {
            return;
        }
        self.group_save_reconciliation = group_save_reconciliation_after_acknowledgement(
            self.group_save_reconciliation,
            self.presentation.shows_group_editor(),
        );
        self.status = Some(
            crate::locale::text(
                "核对已完成；如仍需保存，请再次点击保存以提交新请求。",
                "Review complete. Click Save again only if you still want to submit a new request.",
            )
            .to_string(),
        );
        cx.notify();
    }

    /// After verifying the group stability ID, proceed to full renaming editing. The shared draft will only end when the cancel or save actions are completed.
    /// @author kongweiguang
    pub fn begin_rename_group(
        &mut self,
        group_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.configuration_mutation_busy {
            self.status = Some(
                crate::locale::text(
                    "正在处理其它配置修改，请稍后重试。",
                    "Another configuration change is in progress. Try again shortly.",
                )
                .to_string(),
            );
            cx.notify();
            return false;
        }
        if self.editor.is_some() || self.local_hosts.editor.is_some() {
            self.status = Some(
                crate::locale::text(
                    "请先完成或取消当前主机编辑，再重命名分组。",
                    "Finish or cancel the current host edit before renaming a group.",
                )
                .to_string(),
            );
            cx.notify();
            return false;
        }
        if self.presentation.shows_group_editor() && self.group_save_reconciliation.is_none() {
            self.status = Some(
                crate::locale::text(
                    "已有分组编辑草稿，请先保存或取消。",
                    "A group editor is already open. Save or cancel it first.",
                )
                .to_string(),
            );
            cx.notify();
            return false;
        }
        if self.group_save_reconciliation.is_some() {
            self.presentation.show_group_editor();
            self.group_name_input
                .update(cx, |input, cx| input.focus(window, cx));
            self.status = Some(crate::locale::text(
                "先核对上次分组保存结果；当前草稿不会被替换。",
                "Review the previous group save outcome first. The current draft was preserved.",
            ).to_string());
            cx.notify();
            return true;
        }
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            self.status = Some(
                crate::locale::text(
                    "配置处于只读恢复模式，不能重命名分组。",
                    "Configuration is read-only during recovery; groups cannot be renamed.",
                )
                .to_string(),
            );
            cx.notify();
            return false;
        }
        if self.has_active_or_pending_deletion()
            || self.local_hosts.saving
            || self.local_hosts.save_outcome_unknown
        {
            self.status = Some(
                crate::locale::text(
                    "请先完成或取消待确认的删除操作。",
                    "Finish or cancel the pending deletion before renaming a group.",
                )
                .to_string(),
            );
            cx.notify();
            return false;
        }
        let Some(group) = self.groups.iter().find(|group| group.id == group_id) else {
            self.status = Some(
                crate::locale::text(
                    "分组已不存在，请刷新后重试。",
                    "The group no longer exists. Refresh and try again.",
                )
                .to_string(),
            );
            self.reload(cx);
            return false;
        };
        self.presentation.show_group_editor();
        self.group_name_input.update(cx, |input, cx| {
            input.set_value(group.name.clone(), window, cx);
            input.focus(window, cx);
        });
        self.editing_group_id = Some(group_id.to_owned());
        self.pending_group_deletion = None;
        self.status = None;
        cx.notify();
        true
    }

    /// After the compact drawer is closed and returned to its original position, focus can be reverted back to the input field for the group name. This ensures that keyboard input can be used immediately.
    ///
    /// @author kongweiguang
    pub(crate) fn focus_group_name_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.presentation.shows_group_editor() {
            self.group_name_input
                .update(cx, |input, cx| input.focus(window, cx));
        }
    }

    /// Neither the cancellation nor the renaming of the configuration is specified; when submitting, the draft remains intact for the user to review after leaving the system.
    /// @author kongweiguang
    pub fn cancel_group_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.configuration_mutation_busy || !self.presentation.shows_group_editor() {
            return;
        }
        if self.group_editor_return.is_some() && self.group_save_reconciliation.is_some() {
            self.status = Some(
                crate::locale::text(
                    "请先完成分组保存结果核对，再返回主机编辑。",
                    "Reconcile the group save outcome before returning to host editing.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let inline_return = self.group_editor_return.take();
        if self.group_save_reconciliation.is_none() {
            self.editing_group_id = None;
            self.group_name_input
                .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        }
        self.presentation.finish_group_editor();
        if inline_return.is_none() {
            cx.emit(ConnectionsEvent::GroupRenameCancelled);
        } else if let Some(inline_return) = inline_return {
            self.focus_host_group_control(inline_return.editor_kind, window, cx);
        }
        cx.notify();
    }

    /// After closing the inline grouping layer, move the focus back to the grouping options of the original form. This prevents the focus from falling onto the grouped fields that have been unmounted.
    /// @author kongweiguang
    fn focus_host_group_control(
        &mut self,
        editor_kind: ConnectionsEditorKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match editor_kind {
            ConnectionsEditorKind::Remote => {
                if let Some(editor) = self.editor.as_ref() {
                    editor
                        .group_select
                        .update(cx, |select, cx| select.focus(window, cx));
                }
            }
            ConnectionsEditorKind::Local => {
                if let Some(editor) = self.local_hosts.editor.as_ref() {
                    editor
                        .group_select
                        .update(cx, |select, cx| select.focus(window, cx));
                }
            }
        }
    }

    /// The deletion confirmation message indicates whether the object has been deleted or still needs to be cleaned up. For submissions that are unknown or not yet processed, reading the information will not trigger automatic retries.
    fn finish_host_deletion(
        &mut self,
        result: Result<HostDeletionReceipt, AppError>,
        cx: &mut Context<Self>,
    ) {
        self.configuration_mutation_busy = false;
        match result {
            Ok(receipt) => {
                let message = host_deletion_notice(receipt);
                if let Some(pending) = self.pending_host_deletion.take() {
                    self.rows.retain(|host| host.id != pending.host_id);
                    if self.selected_host.as_ref() == Some(&pending.host_id) {
                        self.selected_host = None;
                    }
                }
                self.status_after_reload = Some(message.clone());
                self.external_conflict = false;
                self.reload(cx);
                cx.emit(ConnectionsEvent::HostDeletionFinished { message });
            }
            Err(error)
                if matches!(
                    error.public_code(),
                    PublicErrorCode::OutcomeUnknown | PublicErrorCode::Conflict
                ) =>
            {
                let message = if error.public_code() == PublicErrorCode::OutcomeUnknown {
                    crate::locale::text("删除结果未知；已刷新列表，请核对主机是否仍存在后再手动决定，不会自动重试。", "The delete outcome is unknown. The list was refreshed; verify whether the host remains before deciding manually. No automatic retry was made.").to_string()
                } else {
                    crate::locale::text("主机配置已变化；列表已刷新，请重新确认删除。", "Host configuration changed. The list was refreshed; confirm deletion again if needed.").to_string()
                };
                self.pending_host_deletion = None;
                self.status_after_reload = Some(message.clone());
                self.external_conflict = false;
                self.reload(cx);
                cx.emit(ConnectionsEvent::HostDeletionFinished { message });
            }
            Err(error) => {
                let message = localized_error(&error);
                if let Some(pending) = self.pending_host_deletion.as_mut() {
                    pending.error = Some(message.clone());
                }
                self.status = Some(message);
            }
        }
        cx.notify();
    }

    /// Clean up the conflicts/unknown results shared by group deletion and cascading deletion. Clear the pending status and trigger the double list refresh.
    /// @author kongweiguang
    fn complete_group_deletion_refresh(
        &mut self,
        message: String,
        clear_conflict: bool,
        cx: &mut Context<Self>,
    ) {
        self.pending_group_deletion = None;
        self.status_after_reload = Some(message.clone());
        if clear_conflict {
            self.external_conflict = false;
        }
        self.reload(cx);
        self.reload_local_hosts(cx);
        cx.emit(ConnectionsEvent::GroupDeletionFinished { message });
    }

    /// The transaction acknowledgment only updates the grouped snapshots and ungrouped prompts; when the result is unknown, it is read back from the upper layer, and no additional transactions are issued.
    ///
    /// @author kongweiguang
    fn finish_group_deletion(
        &mut self,
        result: Result<HostGroupDeletionReceipt, AppError>,
        cx: &mut Context<Self>,
    ) {
        self.configuration_mutation_busy = false;
        match result {
            Ok(receipt) => {
                let message = if receipt.reassigned_hosts == 0 {
                    crate::locale::text("分组已删除。", "Group deleted.").to_string()
                } else {
                    crate::locale::text(
                        format!(
                            "分组已删除；{} 台主机已归入未分组。",
                            receipt.reassigned_hosts
                        ),
                        format!(
                            "Group deleted; {} hosts are now ungrouped.",
                            receipt.reassigned_hosts
                        ),
                    )
                    .to_string()
                };
                self.groups = receipt.groups.groups;
                self.group_revision = receipt.groups.revision;
                self.complete_group_deletion_refresh(message, false, cx);
            }
            Err(error)
                if matches!(
                    error.public_code(),
                    PublicErrorCode::OutcomeUnknown | PublicErrorCode::Conflict
                ) =>
            {
                let message = if error.public_code() == PublicErrorCode::OutcomeUnknown {
                    crate::locale::text("分组事务结果未知；已刷新分组和主机列表，请核对归属后再手动处理，不会自动重试。", "The group transaction outcome is unknown. Groups and hosts were refreshed; verify membership before deciding manually. No automatic retry was made.").to_string()
                } else {
                    crate::locale::text("分组或主机配置已变化；列表已刷新，请重新确认操作。", "Group or host configuration changed. The lists were refreshed; confirm the operation again if needed.").to_string()
                };
                self.complete_group_deletion_refresh(message, true, cx);
            }
            Err(error) => {
                let message = localized_error(&error);
                if let Some(pending) = self.pending_group_deletion.as_mut() {
                    pending.error = Some(message.clone());
                }
                self.status = Some(message);
            }
        }
        cx.notify();
    }

    /// Cascading deletion of groups and handling of acknowledgments from hosts within those groups; distinguishing between the number of deleted items and delayed cleanup of credentials. For unknown results, only refreshing is performed, without attempting to retry.
    ///
    /// @author kongweiguang
    fn finish_group_cascade_deletion(
        &mut self,
        result: Result<HostGroupCascadeDeletionReceipt, AppError>,
        cx: &mut Context<Self>,
    ) {
        self.configuration_mutation_busy = false;
        match result {
            Ok(receipt) => {
                let message = group_cascade_deletion_notice(&receipt);
                if let Some(pending) = self.pending_group_deletion.take() {
                    self.rows
                        .retain(|host| host.group_id.as_deref() != Some(pending.group_id.as_str()));
                    self.extra_group_memberships
                        .retain(|group| group != &pending.group_id);
                    self.plugin_host_memberships
                        .retain(|(_, group)| group.as_deref() != Some(pending.group_id.as_str()));
                    if self
                        .selected_host
                        .as_ref()
                        .is_some_and(|id| !self.rows.iter().any(|row| &row.id == id))
                    {
                        self.selected_host = None;
                    }
                }
                self.groups = receipt.groups.groups;
                self.group_revision = receipt.groups.revision;
                self.complete_group_deletion_refresh(message, false, cx);
            }
            Err(error)
                if matches!(
                    error.public_code(),
                    PublicErrorCode::OutcomeUnknown | PublicErrorCode::Conflict
                ) =>
            {
                let message = if error.public_code() == PublicErrorCode::OutcomeUnknown {
                    crate::locale::text(
                        "分组删除结果未知；已刷新分组和主机列表，请核对后再手动处理，不会自动重试。",
                        "The group deletion outcome is unknown. Groups and hosts were refreshed; verify before deciding manually. No automatic retry was made.",
                    )
                    .to_string()
                } else {
                    crate::locale::text(
                        "分组或主机配置已变化；列表已刷新，请重新确认删除。",
                        "Group or host configuration changed. The lists were refreshed; confirm deletion again if needed.",
                    )
                    .to_string()
                };
                self.complete_group_deletion_refresh(message, true, cx);
            }
            Err(error) => {
                let message = localized_error(&error);
                if let Some(pending) = self.pending_group_deletion.as_mut() {
                    pending.error = Some(message.clone());
                }
                self.status = Some(message);
            }
        }
        cx.notify();
    }

    /// The default directory of the host is only used for new workpaces. Disabled SFTP will be rejected during pre-checking. The existing panel locations are not reset here.
    ///
    /// @author kongweiguang
    pub(super) fn connect_selected(&mut self, sftp: bool, cx: &mut Context<Self>) {
        self.connect_selected_with_destination(sftp, false, None, None, cx);
    }

    /// Keep the existing protocols and connections intact. Only record the new SSH transmission intentions in the “Pending Connection Actions” section, rather than in the right rail panel.
    ///
    /// @author kongweiguang
    fn connect_selected_for_transfer_tab(&mut self, cx: &mut Context<Self>) {
        self.connect_selected_with_destination(true, true, None, None, cx);
    }

    /// First, the registration provider will verify the host machine. Then, it will be handed over to the original connection for pre-checking. Canceling and switching the target will render the late results ineffective.
    ///
    /// @author kongweiguang
    fn connect_selected_with_destination(
        &mut self,
        sftp: bool,
        create_transfer_tab: bool,
        intent_id: Option<String>,
        rdp_override: Option<RdpClientMode>,
        cx: &mut Context<Self>,
    ) {
        let Some(service) = self.plugin_hosts.clone() else {
            self.connect_selected_with_rdp_override(
                sftp,
                create_transfer_tab,
                intent_id,
                rdp_override,
                cx,
            );
            return;
        };
        self.cancel_connection_request(cx);
        let Some(host) = self
            .selected_host
            .as_ref()
            .and_then(|host_id| self.rows.iter().find(|host| &host.id == host_id).cloned())
        else {
            self.connect_selected_with_rdp_override(
                sftp,
                create_transfer_tab,
                intent_id,
                rdp_override,
                cx,
            );
            return;
        };
        let host_id = host.id.clone();
        let expected_revision = host.revision.clone();
        let expected_protocol = host.protocol;
        let callback_revision = expected_revision.clone();
        let task_host_id = host_id.clone();
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        self.sidebar_container_intent = intent_id.clone();
        let (generation, request_cancellation) = self.begin_connection_request();
        let callback_cancellation = request_cancellation.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |executor_token| async move {
                    let cancel = request_cancellation.bind_to(&executor_token);
                    let intent = service.open(&task_host_id, cancel.clone()).await?;
                    if !builtin_host_intent_matches(&intent, &task_host_id, expected_protocol) {
                        return Err(AppError::invalid("内置主机打开意图不匹配"));
                    }
                    let current = hosts.load_host(&task_host_id).await?;
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("主机打开请求已取消"));
                    }
                    if !current.as_ref().is_some_and(|host| {
                        builtin_host_snapshot_matches(
                            host,
                            &task_host_id,
                            expected_protocol,
                            &expected_revision,
                        )
                    }) {
                        return Err(AppError::conflict("主机配置已变化，请重新读取"));
                    }
                    Ok(())
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |panel, cx| {
                    if !panel
                        .connection_request
                        .is_current(generation, &callback_cancellation)
                    {
                        return;
                    }
                    let current = panel.selected_host.as_ref() == Some(&host_id)
                        && panel.rows.iter().any(|host| {
                            builtin_host_snapshot_matches(
                                host,
                                &host_id,
                                expected_protocol,
                                &callback_revision,
                            )
                        });
                    let result = if current {
                        result
                    } else {
                        Err(AppError::conflict("主机配置已变化，请重新读取"))
                    };
                    match result {
                        Ok(()) => panel.connect_selected_with_rdp_override(
                            sftp,
                            create_transfer_tab,
                            intent_id,
                            rdp_override,
                            cx,
                        ),
                        Err(error) => {
                            let message = localized_error(&error);
                            panel.sidebar_container_failure = panel
                                .sidebar_container_intent
                                .take()
                                .map(|id| (id, message.clone()));
                            panel.status = Some(message);
                            if error.public_code() == PublicErrorCode::Conflict {
                                panel.reload(cx);
                            }
                            cx.notify();
                        }
                    }
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// When reusing an existing entry, the saved state is not overwritten, ensuring that both the built-in protocols and existing calls continue to behave in the same way.
    /// @author kongweiguang
    fn connect_selected_with_destination_direct(
        &mut self,
        sftp: bool,
        create_transfer_tab: bool,
        intent_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.connect_selected_with_rdp_override(sftp, create_transfer_tab, intent_id, None, cx);
    }

    /// The original protocol, SFTP, and container settings remain unchanged. Any client-side overrides are only applicable to the specific request being processed at that moment.
    /// @author kongweiguang
    fn connect_selected_with_rdp_override(
        &mut self,
        sftp: bool,
        create_transfer_tab: bool,
        intent_id: Option<String>,
        rdp_override: Option<RdpClientMode>,
        cx: &mut Context<Self>,
    ) {
        self.cancel_connection_request(cx);
        let Some(host_id) = self.selected_host.clone() else {
            self.status =
                Some(crate::locale::text("请先选择一台主机。", "Select a host first.").to_string());
            cx.notify();
            return;
        };
        let Some(host) = self.rows.iter().find(|host| host.id == host_id).cloned() else {
            self.status = Some(
                crate::locale::text(
                    "所选主机已不存在，请刷新列表。",
                    "The selected host no longer exists. Refresh the list.",
                )
                .to_string(),
            );
            self.reload(cx);
            return;
        };
        if (sftp || host.protocol == RemoteProtocol::Sftp)
            && !host_sftp_capable(host.protocol, host.sftp_options.enabled)
        {
            self.status = Some(
                if matches!(host.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp) {
                    crate::locale::text(
                        "此主机已禁用 SFTP，可在文件传输设置中启用。",
                        "SFTP is disabled for this host. Enable it in file transfer settings.",
                    )
                } else {
                    crate::locale::text(
                        "此协议不支持 SFTP。",
                        "This protocol does not support SFTP.",
                    )
                }
                .to_string(),
            );
            cx.notify();
            return;
        }
        let action = match (host.protocol, sftp) {
            (RemoteProtocol::Ssh, true)
            | (RemoteProtocol::Sftp, true)
            | (RemoteProtocol::Sftp, false) => match FileEndpoint::remote(
                host.id.clone(),
                host.sftp_options
                    .remote_start_directory
                    .as_deref()
                    .unwrap_or("/"),
            ) {
                Ok(endpoint) if create_transfer_tab => PendingAction::SftpTransferTab {
                    endpoint,
                    title: crate::locale::text(
                        format!("传输 · {}", host.name),
                        format!("Transfer · {}", host.name),
                    )
                    .to_string(),
                    request_id: uuid::Uuid::new_v4().to_string(),
                },
                Ok(endpoint) => PendingAction::Sftp {
                    endpoint,
                    request_id: uuid::Uuid::new_v4().to_string(),
                },
                Err(_) => {
                    self.status = Some(
                        crate::locale::text(
                            "无法创建远端文件目标。",
                            "Could not create the remote file target.",
                        )
                        .to_string(),
                    );
                    cx.notify();
                    return;
                }
            },
            (RemoteProtocol::Ssh, false) => PendingAction::Terminal {
                host_id: host.id.clone(),
                intent_id: intent_id.clone(),
                target: SessionTarget::Ssh(SshSessionTarget {
                    host_id: host.id.clone(),
                    working_directory: None,
                    command: None,
                }),
            },
            (RemoteProtocol::Telnet, false) => PendingAction::Terminal {
                host_id: host.id.clone(),
                intent_id: intent_id.clone(),
                target: SessionTarget::Telnet(TelnetSessionTarget {
                    host: host.endpoint.host.clone(),
                    port: host.endpoint.port,
                }),
            },
            (RemoteProtocol::Serial, false) => match host.serial.clone() {
                Some(serial) => PendingAction::Terminal {
                    host_id: host.id.clone(),
                    intent_id: intent_id.clone(),
                    target: SessionTarget::Serial(serial),
                },
                None => {
                    self.status = Some(
                        crate::locale::text(
                            "串口连接缺少线制配置，请编辑主机。",
                            "Serial settings are missing. Edit the host configuration.",
                        )
                        .to_string(),
                    );
                    cx.notify();
                    return;
                }
            },
            (RemoteProtocol::Rdp, false) => {
                // The RDP is directly initiated within the panel, without going through the Root’s
                // ConnectRequested gate. It is necessary to review and enable the view before
                // creating the request and platform process. When disabled, only the existing state
                // feedback will be used.
                if !self.hosts.protocol_enabled(RemoteProtocol::Rdp) {
                    self.status = Some(
                        crate::locale::text(
                            "RDP 已禁用，请先在插件设置中启用。",
                            "RDP is disabled. Enable it in plugin settings first.",
                        )
                        .to_string(),
                    );
                    cx.notify();
                    return;
                }
                if rdp_override.unwrap_or(host.rdp_display.client_mode) == RdpClientMode::Embedded {
                    cx.emit(ConnectionsEvent::RdpSessionRequested {
                        host_id: host.id.clone(),
                        title: host.name.clone(),
                    });
                    return;
                }
                let Some(service) = self.rdp.clone() else {
                    self.status = Some(
                        crate::locale::text(
                            "当前平台没有可用的 RDP 启动服务。",
                            "No RDP launcher is available on this platform.",
                        )
                        .to_string(),
                    );
                    cx.notify();
                    return;
                };
                let rdp_ticket = self.rdp_request_gate.begin();
                self.rdp_status_cancellation.cancel();
                self.rdp_status_cancellation = CancellationToken::new();
                self.rdp_status_launch_id = None;
                let executor = self.executor.clone();
                let host_id = host.id.clone();
                cx.spawn(async move |this, cx| {
                    let id = host_id.clone();
                    let result = executor
                        .run(move |cancel| async move {
                            service
                                .launch(
                                    RdpLaunchRequest {
                                        host_id: id.clone(),
                                    },
                                    cancel,
                                )
                                .await
                                .map(|receipt| (id, receipt))
                        })
                        .await;
                    cx.update(|app| {
                        let _ = this.update(app, |panel, cx| {
                            if !panel.rdp_request_gate.accepts(&rdp_ticket) {
                                return;
                            }
                            match result {
                                Ok((host_id, receipt)) => {
                                    let launch_id = receipt.launch_id;
                                    let lifecycle = receipt.lifecycle;
                                    panel.status = Some(match receipt.lifecycle {
                                        RdpClientLifecycle::ManagedProcess => crate::locale::text(
                                            "已启动受管 RDP 客户端。",
                                            "The managed RDP client was started.",
                                        ).to_string(),
                                        RdpClientLifecycle::DelegatedToSystem => crate::locale::text(
                                            "已请求系统打开 RDP 文件；登录状态由外部客户端处理。",
                                            "The system was asked to open the RDP file; sign-in is handled by the external client.",
                                        ).to_string(),
                                    });
                                    panel.watch_rdp_status(launch_id, lifecycle, cx);
                                    cx.emit(ConnectionsEvent::RdpLaunchCompleted {
                                        host_id,
                                        receipt,
                                    });
                                }
                                Err(error) => {
                                    panel.status = Some(localized_error(&error))
                                }
                            }
                            cx.notify();
                        });
                    });
                })
                .detach();
                self.status = Some(
                    crate::locale::text("正在启动 RDP 客户端…", "Starting RDP client…").to_string(),
                );
                cx.notify();
                return;
            }
            (_, true) => {
                self.status = Some(
                    crate::locale::text(
                        "此协议不支持 SFTP。",
                        "This protocol does not support SFTP.",
                    )
                    .to_string(),
                );
                cx.notify();
                return;
            }
        };
        if let Some(event) = action.sftp_started_event() {
            cx.emit(event);
        }
        self.emit_action(action, cx);
    }

    /// A new, empty draft form is created. Existing credentials are only displayed in their
    /// associated states, and no data from the encrypted vault is used to populate the draft form.
    /// This function determines whether a new draft form should actually be opened, allowing the
    /// caller to retain the original form state in case the current form is rejected. By default,
    /// the first enabled protocol is used to create the form, ensuring that disabled protocols are
    /// not displayed. If all protocols are disabled, the form will not be opened at all.
    /// @author kongweiguang
    pub(super) fn create_host(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.refuse_host_editor_replacement(cx) {
            return false;
        }
        let Some(protocol) =
            first_enabled_new_host_protocol(|protocol| self.hosts.protocol_enabled(protocol))
        else {
            self.status = Some(
                crate::locale::text(
                    "所有远端协议均已禁用，无法新建主机。请先在插件设置中启用协议。",
                    "All remote protocols are disabled, so a host cannot be created. Enable a protocol in plugin settings first.",
                )
                .to_string(),
            );
            cx.notify();
            return false;
        };
        self.cancel_sftp_host_creation_intent(cx);
        self.create_host_with_protocol(protocol, window, cx)
    }

    /// It uses a generic form-based structure, allowing only explicit picker interfaces to override
    /// the default values of the new host protocol. The explicit protocol options are also subject
    /// to the constraints of the enabled/disabled state; when disabled, the form will not be
    /// displayed, and the original editor state will remain intact.
    ///
    /// @author kongweiguang
    fn create_host_with_protocol(
        &mut self,
        protocol: RemoteProtocol,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.refuse_host_editor_replacement(cx) {
            return false;
        }
        if !self.hosts.protocol_enabled(protocol) {
            let label = super::host_navigation::host_protocol_label(protocol);
            self.status = Some(
                crate::locale::text(
                    format!("{label} 已禁用，无法新建该协议主机。请先在插件设置中启用。"),
                    format!(
                        "{label} is disabled; a host of this protocol cannot be created. Enable it in plugin settings first."
                    ),
                )
                .to_string(),
            );
            cx.notify();
            return false;
        }
        self.cancel_local_host_background_requests();
        self.invalidate_host_file_picker();
        self.cancel_serial_port_scan();
        self.cancel_editor_credentials_load();
        self.reset_connection_probe();
        if let Some(mut editor) = self.editor.take() {
            editor.clear_secrets(window, cx);
        }
        self.pending_editor_discard = false;
        self.editor = Some(HostEditor::new_with_protocol(
            None,
            &self.groups,
            protocol,
            window,
            cx,
        ));
        // By default, the dropdown list will populate with the last selected group. This helps
        // reduce the number of selections required for consecutive additions. Groups that aren’t
        // selected remain at the outermost level. The default values are only written into the form
        // and reset to their initial state, without any changes to the configuration. This ensures
        // that new groups aren’t created in a dirty state from the beginning.
        let remembered_group = self
            .last_selected_group
            .clone()
            .filter(|group_id| self.groups.iter().any(|group| group.id == *group_id));
        if let Some(editor) = self.editor.as_mut() {
            editor.preselect_group(remembered_group, window, cx);
        }
        self.active_editor_kind = Some(ConnectionsEditorKind::Remote);
        self.pending_new_host_id = None;
        self.editor_group_revision = self.group_revision.clone();
        self.external_conflict = false;
        self.status = None;
        cx.notify();
        true
    }

    /// Open the same connection editor for the actual new entry at the bottom of the left-hand column. This will help prevent the draft construction logic from being exposed or copied.
    /// @author kongweiguang
    pub fn begin_create_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.create_host(window, cx);
    }

    /// Create an SFTP host using the shared file selector. It is recommended to avoid overwriting existing drafts, and instead use a one-time root identity for authentication.
    ///
    /// @author kongweiguang
    pub fn begin_create_sftp_host(
        &mut self,
        request_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.refuse_host_editor_replacement(cx) || self.editor.is_some() || self.saving {
            return false;
        }
        if self.create_host_with_protocol(RemoteProtocol::Sftp, window, cx) {
            self.sftp_host_creation_flow_id = Some(request_id);
            true
        } else {
            false
        }
    }

    /// When canceling the creation of a dedicated instance, notifications will be sent to the root account for revoking the investment. If the operation is successful despite being late, only the saved hosts will be retained.
    ///
    /// @author kongweiguang
    fn cancel_sftp_host_creation_intent(&mut self, cx: &mut Context<Self>) {
        if let Some(request_id) = self.sftp_host_creation_flow_id.take() {
            cx.emit(ConnectionsEvent::SftpHostCreationCancelled { request_id });
        }
    }

    /// During the process of saving unknown data and resolving conflicts, the target editing operation is not allowed to be replaced. This ensures that the original form remains intact, and the requested identity is maintained.
    /// @author kongweiguang
    pub(super) fn refuse_host_editor_replacement(&mut self, cx: &mut Context<Self>) -> bool {
        if self.plugin_forms.write_blocked() {
            self.status = Some(
                crate::locale::text(
                    "插件主机保存仍在处理或等待读回。",
                    "The plugin host save is active or awaiting readback.",
                )
                .to_string(),
            );
            cx.notify();
            return true;
        }
        if self.refuse_conflict_reload_mutation(cx) {
            return true;
        }
        if !host_editor_replacement_blocked(
            self.saving,
            self.save_outcome_unknown,
            self.pending_host_save_recovery.is_some(),
        ) {
            return false;
        }
        self.status = Some(crate::locale::text(
            "主机保存仍在处理或结果待核对；请先完成明确读回，当前草稿不会被替换。",
            "A host save is active or unresolved. Complete its explicit readback before replacing the current draft.",
        ).to_string());
        cx.notify();
        true
    }

    /// During the process of rereading conflicts, it is necessary to prevent the saving of changes, detection of errors, and switching between targets. This ensures that any valid acknowledgments do not override the current operations being performed.
    /// @author kongweiguang
    pub(super) fn refuse_conflict_reload_mutation(&mut self, cx: &mut Context<Self>) -> bool {
        if !conflict_reload_blocks_editor_mutation(
            self.pending_conflict_reload_after_discard.is_some(),
            self.conflict_reload_in_progress.is_some(),
        ) {
            return false;
        }
        self.status = Some(crate::locale::text(
            "主机冲突配置正在重新读取；读取完成或取消前不会保存、测试或切换目标。",
            "A conflicted host is being reloaded. Saving, testing, and target changes are paused until the read completes or is cancelled.",
        ).to_string());
        cx.notify();
        true
    }

    /// When canceling the edit, first clear the short-lived secrets in the input box, and then discard any drafts that have not been saved yet.
    /// @author kongweiguang
    pub(super) fn cancel_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.plugin_forms.write_blocked() {
            self.status = Some(
                crate::locale::text(
                    "插件主机保存结果尚未确认，请先读回核对。",
                    "The plugin host save is unresolved. Read it back before closing.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if self.saving || self.local_hosts.saving {
            self.status = Some(
                crate::locale::text(
                    "主机或本地 Profile 保存正在进行；请等待明确结果后再关闭。",
                    "A host or local Profile save is still running. Wait for a confirmed result before closing.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if self.save_outcome_unknown || self.pending_host_save_recovery.is_some() {
            self.status = Some(crate::locale::text(
                "保存结果仍待明确读回；请先核对，或采用读回配置后再关闭。",
                "The save outcome still needs explicit readback. Review it or adopt the readback before closing.",
            ).to_string());
            cx.notify();
            return;
        }
        if self.local_hosts.mutation_blocked() && !self.local_hosts.can_cancel_editor_load() {
            self.status = Some(crate::locale::text(
                "本地主机结果仍待核对；请先完成读回，再关闭编辑器。",
                "A local host operation is still being reconciled. Finish its readback before closing the editor.",
            ).to_string());
            cx.notify();
            return;
        }
        let remote_dirty = self
            .editor
            .as_ref()
            .is_some_and(|editor| editor.is_dirty(cx));
        let local_dirty = self.local_host_is_dirty(cx);
        if unified_editor_requires_discard(remote_dirty, local_dirty, self.save_outcome_unknown)
            || self.plugin_forms.is_dirty(cx)
        {
            self.begin_editor_discard_confirmation(window, cx);
            cx.notify();
            return;
        }
        self.close_unified_editor(window, cx);
    }

    /// Priority is given to continuing to display explicit conflicts. Local navigation or overall closure will be handled only in cases where necessary. Ordinary messages are discarded after confirmation.
    /// @author kongweiguang
    pub(super) fn confirm_discard_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_editor_discard {
            self.editor_discard_return_focus = None;
            if let Some(target) = self.pending_conflict_reload_after_discard.take() {
                self.pending_editor_discard = false;
                match target {
                    ConflictReloadTarget::Remote(host_id) => {
                        self.start_remote_conflict_reload(host_id, cx);
                    }
                    ConflictReloadTarget::Local(profile_id) => {
                        self.local_hosts.pending_action = None;
                        self.start_local_conflict_reload(profile_id, window, cx);
                    }
                }
                return;
            }
            if should_continue_local_host_action_after_discard(
                self.active_editor_kind == Some(ConnectionsEditorKind::Local),
                self.has_pending_local_host_action(),
            ) {
                self.discard_local_host(window, cx);
                if self.active_editor_kind.is_none() && self.editor.is_some() {
                    self.active_editor_kind = Some(ConnectionsEditorKind::Remote);
                }
            } else {
                self.close_unified_editor(window, cx);
            }
        }
    }

    /// Continue editing to restore the original focus that is still mounted in the current partition. When the target becomes invalid, use the current partition field instead of the hidden name.
    /// @author kongweiguang
    pub(super) fn keep_editor_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cancelled_reload = self.pending_conflict_reload_after_discard.is_some()
            || self.conflict_reload_in_progress.is_some();
        if matches!(
            self.conflict_reload_in_progress.as_ref(),
            Some(ConflictReloadTarget::Local(_))
        ) {
            self.local_hosts.cancel_editor_load();
        }
        self.invalidate_conflicted_host_reload();
        if self.active_editor_kind == Some(ConnectionsEditorKind::Local) {
            self.keep_local_host_editor();
        }
        self.pending_editor_discard = false;
        if cancelled_reload {
            self.status = Some(
                crate::locale::text(
                    "已保留当前表单，并取消冲突重读。",
                    "The current form was kept and the conflict reload was cancelled.",
                )
                .to_string(),
            );
            self.local_hosts.status = self.status.clone();
        }
        if let Some(focus) = self.editor_discard_return_focus.take().filter(|focus| {
            !self.host_editor_fields_disabled() && self.editor_fields_focus.contains(focus, window)
        }) {
            window.focus(&focus, cx);
        } else {
            self.focus_editor_primary_input(window, cx);
        }
        cx.notify();
    }

    /// When the unified form is terminated, conflicts are reread, and all protocol drafts and discovery tasks are cleared to prevent late snapshot resurrection of the form.
    /// @author kongweiguang
    pub(super) fn close_unified_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.plugin_forms.write_blocked() {
            self.status = Some(
                crate::locale::text(
                    "插件主机保存结果尚未确认，请先读回核对。",
                    "The plugin host save is unresolved. Read it back before closing.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if self.save_outcome_unknown || self.pending_host_save_recovery.is_some() {
            self.status = Some(crate::locale::text(
                "保存结果仍待明确读回；编辑器和秘密保持在当前状态。",
                "The save outcome still needs explicit readback. The editor and its secrets remain available for reconciliation.",
            ).to_string());
            cx.notify();
            return;
        }
        self.invalidate_conflicted_host_reload();
        let outcome_unknown = self.save_outcome_unknown;
        self.cancel_sftp_host_creation_intent(cx);
        self.cancel_serial_port_scan();
        self.cancel_editor_credentials_load();
        self.invalidate_host_file_picker();
        self.reset_connection_probe();
        if let Some(editor) = self.editor.as_mut() {
            editor.clear_secrets(window, cx);
        }
        self.editor = None;
        self.plugin_forms.clear();
        self.clear_local_host_editor_for_unified_close(window, cx);
        self.pending_editor_discard = false;
        self.editor_discard_return_focus = None;
        self.editor_group_revision = None;
        self.pending_new_host_id = None;
        self.external_conflict = false;
        self.active_editor_kind = None;
        if !outcome_unknown {
            self.status = None;
        }
        cx.notify();
        if outcome_unknown {
            self.reload(cx);
        }
    }

    /// Edit the current revision snapshot of the specified host; when saving, the storage system will use this revision for CAS processing.
    /// @author kongweiguang
    pub(super) fn edit_host(
        &mut self,
        host_id: &HostId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_host_editor_replacement(cx) {
            return;
        }
        let Some(host) = self.rows.iter().find(|host| &host.id == host_id).cloned() else {
            self.status = Some(
                crate::locale::text(
                    "主机已不存在，请刷新列表。",
                    "The host no longer exists. Refresh the list.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        let needs_serial_scan = host.protocol == RemoteProtocol::Serial;
        self.cancel_local_host_background_requests();
        self.invalidate_host_file_picker();
        self.cancel_serial_port_scan();
        self.cancel_editor_credentials_load();
        self.reset_connection_probe();
        if let Some(mut editor) = self.editor.take() {
            editor.clear_secrets(window, cx);
        }
        self.pending_editor_discard = false;
        self.editor = Some(HostEditor::new(
            Some(host.clone()),
            &self.groups,
            window,
            cx,
        ));
        self.active_editor_kind = Some(ConnectionsEditorKind::Remote);
        self.pending_new_host_id = None;
        self.editor_group_revision = self.group_revision.clone();
        self.external_conflict = false;
        self.status = None;
        self.load_editor_credentials(host, window, cx);
        if needs_serial_scan {
            self.refresh_serial_ports(cx);
        }
        cx.notify();
    }

    /// Cancel the old host credential decryption task and advance to the next generation, so that late receipt entries can be written into the newly opened form.
    /// @author kongweiguang
    fn cancel_editor_credentials_load(&mut self) {
        self.editor_credentials_generation = self.editor_credentials_generation.wrapping_add(1);
        self.editor_credentials_cancellation.cancel();
    }

    /// When editing an existing host, the application executor is used to asynchronously decrypt the saved password and private key data, then populate these values into the corresponding input fields.
    /// @author kongweiguang
    fn load_editor_credentials(
        &mut self,
        host: ManagedHost,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_editor_credentials_load();
        if !self.hosts.can_resolve_credentials() {
            return;
        }
        let Some(editor_name_id) = self
            .editor
            .as_ref()
            .map(|editor| editor.inputs.name.entity_id())
        else {
            return;
        };
        let generation = self.editor_credentials_generation;
        let request_cancellation = ConnectionRequestCancellation::new();
        self.editor_credentials_cancellation = request_cancellation.clone();
        let host_id = host.id.clone();
        let revision = host.revision.clone();
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        let window_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |executor_cancel| async move {
                    let operation_cancel = request_cancellation.bind_to(&executor_cancel);
                    hosts
                        .load_editable_credentials(&host, &operation_cancel)
                        .await
                })
                .await;
            let _ = cx.update_window(window_handle, |_, window, app| {
                let _ = this.update(app, |panel, cx| {
                    if panel.editor_credentials_generation != generation
                        || panel.active_editor_kind != Some(ConnectionsEditorKind::Remote)
                    {
                        return;
                    }
                    let Some(editor) = panel.editor.as_mut() else {
                        return;
                    };
                    if editor.inputs.name.entity_id() != editor_name_id
                        || editor
                            .original
                            .as_ref()
                            .is_none_or(|orig| orig.id != host_id || orig.revision != revision)
                    {
                        return;
                    }
                    match result {
                        Ok(credentials) => {
                            editor.apply_loaded_credentials(credentials, window, cx);
                            cx.notify();
                        }
                        Err(error)
                            if !matches!(
                                error.public_code(),
                                PublicErrorCode::Cancelled | PublicErrorCode::Unsupported
                            ) =>
                        {
                            panel.status = Some(localized_error(&error));
                            cx.notify();
                        }
                        Err(_) => {}
                    }
                });
            });
        })
        .detach();
    }

    /// Cancel the old device snapshot request and invalidate its delayed results.
    /// @author kongweiguang
    fn cancel_serial_port_scan(&mut self) {
        self.serial_port_scan_generation = self.serial_port_scan_generation.wrapping_add(1);
        self.serial_port_scan_cancellation.cancel();
        self.serial_ports_loading = false;
    }

    /// Refresh only replaces successfully created snapshots; during scanning or in case of failure, the old candidates and manual paths are retained to prevent the list from becoming empty.
    /// @author kongweiguang
    pub(super) fn refresh_serial_ports(&mut self, cx: &mut Context<Self>) {
        if !self
            .editor
            .as_ref()
            .is_some_and(|editor| editor.protocol == RemoteProtocol::Serial)
        {
            return;
        }

        self.cancel_serial_port_scan();
        let generation = self.serial_port_scan_generation;
        self.serial_ports_issue = None;
        let Some(service) = self.serial_port_service.clone() else {
            self.serial_ports_issue = Some(SerialPortScanIssue::ServiceUnavailable);
            cx.notify();
            return;
        };

        let request_cancellation = ConnectionRequestCancellation::new();
        self.serial_port_scan_cancellation = request_cancellation.clone();
        self.serial_ports_loading = true;
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |executor_cancel| async move {
                    let operation_cancel = request_cancellation.bind_to(&executor_cancel);
                    service.list(operation_cancel).await
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |panel, cx| {
                    if panel.serial_port_scan_generation != generation
                        || !panel
                            .editor
                            .as_ref()
                            .is_some_and(|editor| editor.protocol == RemoteProtocol::Serial)
                    {
                        return;
                    }
                    panel.serial_ports_loading = false;
                    panel.serial_ports_loaded = true;
                    match result {
                        Ok(ports) => panel.serial_ports = ports,
                        Err(error) => {
                            panel.serial_ports_issue =
                                Some(if error.public_code() == PublicErrorCode::Cancelled {
                                    SerialPortScanIssue::Cancelled
                                } else {
                                    SerialPortScanIssue::EnumerationFailed
                                });
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// Only the names in the currently enumerated snapshots are selected; direct editing of the device path is still allowed.
    /// @author kongweiguang
    pub(super) fn select_serial_port(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.editor.as_ref() else {
            return;
        };
        if editor.protocol != RemoteProtocol::Serial
            || !self.serial_ports.iter().any(|port| port.name == name)
        {
            return;
        }
        editor
            .inputs
            .host
            .update(cx, |state, cx| state.set_value(name, window, cx));
        cx.notify();
    }

    /// Only execute the short-lifecycle probe without saving the current draft, without creating host records, session tabs, or performing vault writes.
    /// @author kongweiguang
    pub(super) fn test_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.refuse_conflict_reload_mutation(cx) {
            return;
        }
        self.run_connection_probe(false, window, cx);
    }

    /// The user cancellation is a neutral state. It cancels the current generation while retaining the form. Late results cannot be labeled as successful or failed.
    /// @author kongweiguang
    pub(super) fn cancel_connection_probe(&mut self, cx: &mut Context<Self>) {
        if !self.probe_running {
            return;
        }
        self.probe_request.cancel();
        self.probe_running = false;
        self.probe_cancelled = true;
        self.probe_outcome = None;
        self.probe_error = None;
        cx.notify();
    }

    /// Start a detection process using the current draft configuration. After gaining initial trust, the detection process will continue with strict handshaking procedures, but no further trust requests will be made.
    /// @author kongweiguang
    fn run_connection_probe(
        &mut self,
        retried_after_host_key_trust: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.host_editor_fields_disabled() {
            return;
        }
        self.reset_connection_probe();
        self.status = None;
        let Some(service) = self.probe_service.clone() else {
            return;
        };
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        let draft = match editor.to_draft(&self.groups, cx) {
            Ok(draft) => draft,
            Err(error) => {
                self.probe_outcome = None;
                self.set_editor_validation_error(&error, window, cx);
                return;
            }
        };
        let credential_changes = editor.credential_changes(cx);
        let request = ConnectionProbeRequest {
            draft,
            credential_changes,
            timeout: Duration::from_secs(20),
        };
        let executor = self.executor.clone();
        let (generation, request_cancellation) = self.probe_request.begin();
        let attempt = ProbeAttempt {
            generation,
            cancellation: request_cancellation.clone(),
            editor_host_input: editor.inputs.host.entity_id(),
        };
        self.probe_running = true;
        self.probe_outcome = None;
        self.probe_error = None;
        let window_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |executor_token| async move {
                    let cancellation = request_cancellation.bind_to(&executor_token);
                    service.probe(request, cancellation).await
                })
                .await;
            let _ = cx.update_window(window_handle, |_, window, app| {
                let _ = this.update(app, |panel, cx| {
                    if !attempt.is_current(panel) {
                        return;
                    }
                    panel.probe_running = false;
                    match result {
                        Ok(ConnectionProbeOutcome::InvalidInput { field, message }) => {
                            panel.probe_outcome = None;
                            let field = match field {
                                ProbeField::SerialDevice => HostEditorField::Host,
                                ProbeField::SerialBaud => HostEditorField::SerialBaud,
                            };
                            if let Some(editor) = panel.editor.as_mut() {
                                editor.section = HostEditorSection::Properties;
                                editor.validation_issue = Some(HostEditorValidationIssue {
                                    field,
                                    section: HostEditorSection::Properties,
                                    message: localized_error(&AppError::invalid(message)),
                                });
                            }
                            panel.focus_editor_validation(window, cx);
                        }
                        Ok(outcome) => {
                            panel.probe_outcome = Some(outcome);
                            panel.probe_error = None;
                        }
                        Err(error) => {
                            panel.probe_outcome = None;
                            if let Some(issue) = host_key_issue_from_error(&error) {
                                panel.present_probe_host_key_issue(
                                    issue,
                                    attempt,
                                    retried_after_host_key_trust,
                                    window,
                                    cx,
                                );
                            } else {
                                panel.probe_cancelled =
                                    error.public_code() == PublicErrorCode::Cancelled;
                                panel.probe_error =
                                    (!panel.probe_cancelled).then(|| localized_error(&error));
                            }
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// Displays the endpoints and fingerprints returned during this handshake. Only those with changed keys can be viewed; keys that are new for the first time cannot be stored.
    /// @author kongweiguang
    fn present_probe_host_key_issue(
        &mut self,
        issue: HostKeyIssue,
        attempt: ProbeAttempt,
        retried_after_host_key_trust: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (endpoint, identity, kind) = match &issue {
            HostKeyIssue::Changed(key) => {
                (&key.endpoint, &key.identity, HostKeyChallengeKind::Changed)
            }
            HostKeyIssue::Unknown(key) => {
                (&key.endpoint, &key.identity, HostKeyChallengeKind::Unknown)
            }
        };
        let challenge = HostKeyChallenge {
            host: endpoint.host.clone(),
            port: endpoint.port,
            algorithm: identity.algorithm.clone(),
            fingerprint_sha256: identity.fingerprint_sha256.clone(),
            kind,
        };
        let HostKeyIssue::Unknown(unknown) = issue else {
            self.probe_error = Some(crate::locale::text(
                "主机指纹已变更，连接测试已拒绝。请核查服务器身份。",
                "The host fingerprint changed. The connection test was rejected. Verify the server's identity.",
            ).to_string());
            open_host_key_dialog(challenge, window, cx, |_, _, _| {});
            return;
        };
        if retried_after_host_key_trust {
            self.probe_error = Some(crate::locale::text(
                "重试仍遇到未知主机指纹，连接测试已停止。",
                "The retry encountered an unknown host fingerprint. The connection test stopped.",
            ).to_string());
            return;
        }
        let Some(known_hosts) = self.known_hosts.clone() else {
            self.probe_error = Some(crate::locale::text(
                "主机指纹未知，指纹存储不可用，连接测试已停止。",
                "The host fingerprint is unknown and known_hosts storage is unavailable. The connection test stopped.",
            ).to_string());
            return;
        };
        self.probe_running = true;
        let panel = cx.weak_entity();
        open_host_key_dialog(challenge, window, cx, move |decision, window, app| {
            let _ = panel.update(app, |panel, cx| {
                if !attempt.is_current(panel) {
                    return;
                }
                match decision {
                    HostKeyDecision::Cancel => {
                        panel.cancel_connection_probe(cx);
                        panel.probe_error = Some(crate::locale::text(
                            "已取消信任主机指纹，连接测试已停止。",
                            "Host fingerprint trust was cancelled. The connection test stopped.",
                        ).to_string());
                    }
                    HostKeyDecision::TrustAndContinue => panel.verify_probe_host_key(
                        attempt.clone(),
                        known_hosts.clone(),
                        unknown.clone(),
                        window,
                        cx,
                    ),
                }
            });
        });
    }

    /// After confirmation, write the original public key into the shared executor and read-back it. Only successful acknowledgments that still point to the same draft can trigger a retry.
    /// @author kongweiguang
    fn verify_probe_host_key(
        &mut self,
        attempt: ProbeAttempt,
        known_hosts: Arc<dyn KnownHostsRepository>,
        unknown: UnknownHostKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let executor = self.executor.clone();
        let cancellation = attempt.cancellation.clone();
        let window_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |token| async move {
                    if cancellation.bind_to(&token).is_cancelled() {
                        return Err(AppError::cancelled("主机指纹确认已取消"));
                    }
                    record_and_verify_unknown_host_key(known_hosts.as_ref(), &unknown).await
                })
                .await;
            let _ = cx.update_window(window_handle, |_, window, app| {
                let _ = this.update(app, |panel, cx| {
                    if !attempt.is_current(panel) {
                        return;
                    }
                    panel.probe_running = false;
                    match result {
                        Ok(()) => panel.run_connection_probe(true, window, cx),
                        Err(error) => {
                            let message = crate::locale::text(
                                "未能确认主机指纹已保存，连接测试已停止。",
                                "Could not verify the stored host fingerprint. The connection test stopped.",
                            );
                            panel.probe_error = Some(format!("{message} {}", localized_error(&error)));
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// When the input or target changes, cancel the old probe and clear the draft feedback corresponding to it.
    /// @author kongweiguang
    pub(super) fn reset_connection_probe(&mut self) {
        self.probe_request.cancel();
        self.probe_running = false;
        self.probe_cancelled = false;
        self.probe_outcome = None;
        self.probe_error = None;
        let cleared_validation_issue = self
            .editor
            .as_mut()
            .is_some_and(|editor| editor.validation_issue.take().is_some());
        if cleared_validation_issue {
            self.status = None;
        }
    }

    /// The errors related to unstable or incorrect inputs have been corrected and are now displayed in the corresponding controls. Unknown errors, however, remain in the status area, and no guesses will be made regarding their causes.
    /// @author kongweiguang
    fn set_editor_validation_error(
        &mut self,
        error: &AppError,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let message = localized_error(error);
        let issue = HostEditorValidationIssue::from_error(error, message.clone());
        if let Some(editor) = self.editor.as_mut() {
            if let Some(issue) = &issue {
                // A stale or cross-protocol error must remain visible in the summary instead of
                // selecting a section that the current protocol cannot render.
                editor.section = HostEditorSection::normalize(editor.protocol, issue.section);
            }
            editor.validation_issue = issue.clone();
        }
        self.status = issue.is_none().then_some(message);
        if issue.is_some() {
            self.focus_editor_validation(window, cx);
        }
        cx.notify();
    }

    /// First, scroll to the visible coordinates for the same ScrollAnchor that was incorrectly mounted by field, and then focus on the corresponding control.
    /// @author kongweiguang
    pub(super) fn focus_editor_validation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.as_ref() else {
            return;
        };
        let Some(issue) = editor.validation_issue.as_ref() else {
            return;
        };
        let focus = editor_validation_focus_handle(editor, issue.field, cx);
        let anchor = editor.validation_anchor.clone();
        let protocol = editor.protocol;
        let editor_name_id = editor.inputs.name.entity_id();
        let issue = issue.clone();
        let panel_entity = cx.entity().clone();
        window.on_next_frame(move |window, cx| {
            panel_entity.update(cx, |panel, cx| {
                if panel.pending_editor_discard || panel.presentation.shows_group_editor() {
                    return;
                }
                let Some(editor) = panel.editor.as_ref() else {
                    return;
                };
                if editor.inputs.name.entity_id() != editor_name_id
                    || editor.protocol != protocol
                    || editor.validation_issue.as_ref() != Some(&issue)
                {
                    return;
                }
                anchor.scroll_to(window, cx);
                if let Some(focus) = focus {
                    window.focus(&focus, cx);
                }
            });
        });
    }

    /// Submissions can only be processed once, and keyboard input may be triggered repeatedly. The handling of credentials and CAS-related operations remains the responsibility of the application framework.
    /// @author kongweiguang
    pub(super) fn save_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        if self.refuse_conflict_reload_mutation(cx) {
            return;
        }
        if self.local_hosts.saving || self.local_hosts.save_outcome_unknown {
            self.status = Some(crate::locale::text(
                "本地主机保存仍在处理或结果待核对，暂不能提交远程主机。",
                "A local host save is active or unresolved, so a remote host cannot be saved yet.",
            ).to_string());
            cx.notify();
            return;
        }
        if self.save_outcome_unknown {
            self.status = Some(crate::locale::text(
                "上次保存结果尚未确认。请先按原主机 ID 定向读回；确认保存前状态后才可明确重试。",
                "The previous save outcome is still unknown. Read back the original host ID; retry is available only after the pre-save state is confirmed.",
            ).to_string());
            cx.notify();
            return;
        }
        if self.probe_running {
            self.status = Some(
                crate::locale::text(
                    "连接测试仍在运行；请先取消或等待结果。",
                    "A connection test is still running. Cancel it or wait for its result first.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            self.status = Some(
                crate::locale::text(
                    "配置处于只读恢复模式，主机修改已禁用。",
                    "Configuration is in read-only recovery mode; host changes are disabled.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        let mut draft = match editor.to_draft(&self.groups, cx) {
            Ok(draft) => draft,
            Err(error) => {
                self.set_editor_validation_error(&error, window, cx);
                cx.notify();
                return;
            }
        };
        // Check the frozen/activated status of the view again before saving: After the form is
        // opened, the protocol may be disabled by external parties. It’s important to avoid
        // exposing configurations that might never be accessible, as well as assigning new host IDs
        // or accessing credentials at an early stage.
        if !self.hosts.protocol_enabled(draft.protocol) {
            let label = super::host_navigation::host_protocol_label(draft.protocol);
            self.status = Some(
                crate::locale::text(
                    format!("{label} 已禁用，无法保存该协议主机。请先在插件设置中启用。"),
                    format!(
                        "{label} is disabled; a host of this protocol cannot be saved. Enable it in plugin settings first."
                    ),
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let host_id = match draft.id.clone() {
            Some(id) => id,
            None => {
                let id = self
                    .pending_new_host_id
                    .get_or_insert_with(HostId::new)
                    .clone();
                draft.id = Some(id.clone());
                id
            }
        };
        let changes = editor.credential_changes(cx);
        if let Some(message) = host_authentication_save_issue(&draft, &changes) {
            self.set_editor_validation_error(&AppError::invalid(message), window, cx);
            cx.notify();
            return;
        }
        let revision = editor.original.as_ref().map(|host| host.revision.clone());
        let recovery = PendingHostSaveRecovery {
            host_id,
            candidate: draft.clone(),
            baseline_revision: revision.clone(),
            credential_changes: host_credential_recovery_actions(&changes),
            credential_cleanup: None,
        };
        let executor = self.executor.clone();
        let hosts = self.hosts.clone();
        self.reset_connection_probe();
        self.saving = true;
        self.host_save_readback = None;
        self.host_save_readback_in_progress = false;
        self.status = Some(
            crate::locale::text(
                "正在安全保存主机配置…",
                "Saving host configuration securely…",
            )
            .to_string(),
        );
        cx.spawn(async move |this, cx| {
            let recovery = recovery.clone();
            let result = executor
                .run(move |cancel| async move {
                    hosts
                        .save_host_with_credentials_recoverable(draft, revision, changes, cancel)
                        .await
                })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                panel.finish_save(result, recovery, window, cx)
            });
        })
        .detach();
        cx.notify();
    }

    /// The form will only be closed after the known host CAS has successfully completed its task.
    /// First, disable the read function for the old directory, and inject a response message into
    /// the corresponding host, thereby preventing any automatic re-transmission of data that might
    /// lead to the preservation of outdated information. The conflict-related fields will be
    /// retained for reapplication after refreshing the system.
    /// @author kongweiguang
    fn finish_save(
        &mut self,
        result: Result<RecoverableHostSaveOutcome, AppError>,
        mut recovery: PendingHostSaveRecovery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.saving = false;
        let result = match result {
            Ok(RecoverableHostSaveOutcome::Saved(receipt)) => Ok(*receipt),
            Ok(RecoverableHostSaveOutcome::OutcomeUnknown {
                error,
                recovery: cleanup,
            }) => {
                recovery.credential_cleanup = Some(cleanup);
                Err(error)
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(receipt) => {
                let saved_host = receipt.host.clone();
                self.selected_host = Some(receipt.host.id.clone());
                self.save_outcome_unknown = false;
                self.pending_host_save_recovery = None;
                self.host_save_readback = None;
                self.host_save_readback_in_progress = false;
                self.host_save_readback_generation =
                    self.host_save_readback_generation.wrapping_add(1);
                self.pending_new_host_id = None;
                let success_status = match receipt.cleanup {
                    kerminal_core::connections::management::CredentialCleanupStatus::Complete => {
                        crate::locale::text("主机和凭据已保存。", "Host and credentials saved.")
                            .to_string()
                    }
                    kerminal_core::connections::management::CredentialCleanupStatus::Deferred {
                        remaining,
                    } => crate::locale::text(
                        format!("主机已保存；{} 个旧凭据待安全清理。", remaining),
                        format!(
                            "Host saved; {} old credentials still need secure cleanup.",
                            remaining
                        ),
                    )
                    .to_string(),
                };
                // Use the confirmed save receipt to temporarily fill in the current row. This allows the Root to safely initiate verification for the same HostId before rereading the data.
                self.host_snapshot_generation
                    .invalidate_after_confirmed_save();
                upsert_saved_host_row(&mut self.rows, saved_host.clone());
                cx.emit(saved_selection_event(SavedSelectionTarget::Host(
                    saved_host.id.clone(),
                )));
                if let Some(event) = sftp_host_creation_saved_event(
                    self.sftp_host_creation_flow_id.take(),
                    saved_host.id.clone(),
                    saved_host.protocol,
                    saved_host.sftp_options.enabled,
                ) {
                    cx.emit(event);
                }
                self.close_unified_editor(window, cx);
                self.status = Some(success_status);
                self.reload(cx);
            }
            Err(error) => {
                let unknown = error.public_code() == PublicErrorCode::OutcomeUnknown;
                self.save_outcome_unknown = unknown;
                if unknown {
                    self.pending_host_save_recovery = Some(recovery);
                    self.host_save_readback = None;
                    self.host_save_readback_in_progress = false;
                    self.host_save_readback_generation =
                        self.host_save_readback_generation.wrapping_add(1);
                } else {
                    self.pending_host_save_recovery = None;
                    self.host_save_readback = None;
                    self.host_save_readback_in_progress = false;
                }
                if error.public_code() == PublicErrorCode::Conflict {
                    self.external_conflict = true;
                }
                if unknown {
                    self.status = Some(crate::locale::text("保存结果暂时无法确认。当前草稿和凭据仍保留，请执行定向读回；普通刷新不会解除门禁，也不会自动重试。", "The save outcome is unknown. The draft and credentials are preserved. Read back this host explicitly; ordinary refresh will not clear the gate or retry the save.").to_string());
                } else if error.public_code() == PublicErrorCode::Invalid {
                    self.set_editor_validation_error(&error, window, cx);
                } else {
                    self.status = Some(localized_error(&error));
                }
            }
        }
        cx.notify();
    }

    /// Only the HostId captured during this save operation is used for directed read-back; neither regular list refreshing nor old acknowledgments can eliminate unknown results related to the gate.
    /// @author kongweiguang
    pub(super) fn review_unknown_host_save(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.save_outcome_unknown || self.host_save_readback_in_progress {
            return;
        }
        let Some(recovery) = self.pending_host_save_recovery.as_ref() else {
            self.status = Some(crate::locale::text(
                "缺少本次保存的核对目标；结果仍未知，请勿重试。",
                "The original save target is unavailable. Its outcome remains unknown; do not retry.",
            ).to_string());
            cx.notify();
            return;
        };
        let host_id = recovery.host_id.clone();
        let request_host_id = host_id.clone();
        let generation = self.host_save_readback_generation.wrapping_add(1);
        self.host_save_readback_generation = generation;
        self.host_save_readback_in_progress = true;
        self.host_save_readback = None;
        self.status = Some(
            crate::locale::text(
                "正在按原主机 ID 读取当前配置…",
                "Reading the current configuration by the original host ID…",
            )
            .to_string(),
        );
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { hosts.load_host(&request_host_id).await })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                panel.finish_unknown_host_save_readback(generation, host_id, result, window, cx)
            });
        })
        .detach();
        cx.notify();
    }

    /// The render layer only checks the progress, without accessing or copying the restored snapshot.
    /// @author kongweiguang
    pub(super) fn unknown_host_save_review_in_progress(&self) -> bool {
        self.save_outcome_unknown && self.host_save_readback_in_progress
    }

    /// Only those conflicting snapshots that are read from the current generation and still bound to the same HostId are allowed to be explicitly used.
    /// @author kongweiguang
    pub(super) fn unknown_host_save_readback_available(&self) -> bool {
        let Some(recovery) = self.pending_host_save_recovery.as_ref() else {
            return false;
        };
        self.save_outcome_unknown
            && !self.host_save_readback_in_progress
            && self.host_save_readback.as_ref().is_some_and(|readback| {
                readback.generation == self.host_save_readback_generation
                    && readback.host_id == recovery.host_id
                    && readback.decision == HostSaveReadbackDecision::RequiresAdoption
            })
    }

    /// Only the non-secret digest of the current restore snapshot is provided to the render layer, and only read-back operations that require user intervention are allowed.
    /// @author kongweiguang
    pub(super) fn unknown_host_save_readback_summary(&self) -> Option<HostSaveReadbackSummary> {
        if !self.unknown_host_save_readback_available() {
            return None;
        }
        let recovery = self.pending_host_save_recovery.as_ref()?;
        let readback = self.host_save_readback.as_ref()?;
        host_save_readback_summary(
            readback,
            self.host_save_readback_generation,
            &recovery.host_id,
        )
    }

    /// Users must explicitly use the current snapshot before discarding the old drafts and secrets. The absence of a snapshot indicates that the HostId no longer exists.
    /// @author kongweiguang
    pub(super) fn use_host_save_readback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.unknown_host_save_readback_available() {
            return;
        }
        let Some(readback) = self.host_save_readback.take() else {
            return;
        };
        let host_id = readback.host_id.clone();
        self.host_snapshot_generation
            .invalidate_after_authoritative_readback();
        let status = if let Some(host) = readback.host {
            self.selected_host = Some(host.id.clone());
            upsert_saved_host_row(&mut self.rows, host.clone());
            cx.emit(saved_selection_event(SavedSelectionTarget::Host(
                host.id.clone(),
            )));
            if let Some(event) = sftp_host_creation_saved_event(
                self.sftp_host_creation_flow_id.take(),
                host.id.clone(),
                host.protocol,
                host.sftp_options.enabled,
            ) {
                cx.emit(event);
            }
            crate::locale::text(
                "已采用明确读回的主机配置；原草稿和未确认秘密已丢弃。",
                "The explicitly read-back host configuration was adopted. The old draft and unconfirmed secrets were discarded.",
            ).to_string()
        } else {
            self.rows.retain(|host| host.id != host_id);
            if self.selected_host.as_ref() == Some(&host_id) {
                self.selected_host = None;
            }
            self.cancel_sftp_host_creation_intent(cx);
            crate::locale::text(
                "读回确认该主机 ID 当前不存在；已放弃原草稿。",
                "Readback confirms this host ID is currently absent. The old draft was discarded.",
            )
            .to_string()
        };
        self.save_outcome_unknown = false;
        self.pending_host_save_recovery = None;
        self.host_save_readback = None;
        self.host_save_readback_in_progress = false;
        self.host_save_readback_generation = self.host_save_readback_generation.wrapping_add(1);
        self.pending_new_host_id = None;
        self.external_conflict = false;
        self.close_unified_editor(window, cx);
        self.status_after_reload = Some(status);
        self.reload(cx);
    }

    /// The vault cleanup receipt is bound to the same directed read operation. If the cleanup fails, the token and the unknown gate will be retained for explicit retrying.
    /// @author kongweiguang
    fn finish_unknown_host_credential_cleanup(
        &mut self,
        generation: u64,
        host_id: HostId,
        host: Option<ManagedHost>,
        result: Result<CredentialCleanupStatus, AppError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !host_save_readback_matches_pending(
            generation,
            self.host_save_readback_generation,
            self.save_outcome_unknown,
            self.pending_host_save_recovery.as_ref(),
            &host_id,
        ) {
            return;
        }
        self.host_save_readback_in_progress = false;
        match result {
            Ok(CredentialCleanupStatus::Complete) => {
                if let Some(recovery) = self.pending_host_save_recovery.as_mut() {
                    recovery.credential_cleanup = None;
                }
                self.finish_unknown_host_save_readback(generation, host_id, Ok(host), window, cx);
                return;
            }
            Ok(CredentialCleanupStatus::Deferred { remaining }) => {
                self.status = Some(crate::locale::text(
                    format!("配置已读回，但 {remaining} 项凭据仍待安全清理；门禁保持，请重试读回核对。"),
                    format!("Configuration was read back, but {remaining} credentials still require safe cleanup. The gate remains; retry readback."),
                ).to_string());
            }
            Err(error) => {
                self.status = Some(crate::locale::text(
                    format!("配置已读回，但凭据恢复失败；门禁保持，请解决问题后重试：{}", localized_error(&error)),
                    format!("Configuration was read back, but credential recovery failed. The gate remains; resolve the issue and retry: {}", localized_error(&error)),
                ).to_string());
            }
        }
        self.host_save_readback = None;
        cx.notify();
    }

    /// Discard late acknowledgments; only results from the same unknown save and explicit read-back
    /// generations can affect the recovery status. First, ensure that the application layer
    /// protects the referenced credentials and clears any isolated references. Only after this is
    /// done can retrying, confirming submission, or using snapshots be allowed.
    /// @author kongweiguang
    fn finish_unknown_host_save_readback(
        &mut self,
        generation: u64,
        host_id: HostId,
        result: Result<Option<ManagedHost>, AppError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_current = host_save_readback_matches_pending(
            generation,
            self.host_save_readback_generation,
            self.save_outcome_unknown,
            self.pending_host_save_recovery.as_ref(),
            &host_id,
        );
        if !is_current {
            return;
        }
        self.host_save_readback_in_progress = false;
        match result {
            Ok(host) => {
                if let Some(token) = self
                    .pending_host_save_recovery
                    .as_ref()
                    .and_then(|recovery| recovery.credential_cleanup.clone())
                {
                    self.host_save_readback_in_progress = true;
                    self.status = Some(crate::locale::text(
                        "配置已读回，正在核对凭据引用并清理本次未引用的凭据…",
                        "Configuration was read back. Checking references and safely cleaning unused credentials from this save…",
                    ).to_string());
                    let hosts = self.hosts.clone();
                    let executor = self.executor.clone();
                    cx.spawn(async move |this, cx| {
                        let result =
                            executor
                                .run(move |_| async move {
                                    hosts.recover_unknown_host_save(&token).await
                                })
                                .await;
                        let _ = this.update_in(cx, |panel, window, cx| {
                            panel.finish_unknown_host_credential_cleanup(
                                generation, host_id, host, result, window, cx,
                            );
                        });
                    })
                    .detach();
                    cx.notify();
                    return;
                }
                let decision = self
                    .pending_host_save_recovery
                    .as_ref()
                    .map(|recovery| host_save_readback_decision(recovery, host.as_ref()))
                    .unwrap_or(HostSaveReadbackDecision::RequiresAdoption);
                self.host_snapshot_generation
                    .invalidate_after_authoritative_readback();
                match decision {
                    HostSaveReadbackDecision::ConfirmedUnsubmitted => {
                        if let Some(host) = host {
                            upsert_saved_host_row(&mut self.rows, host);
                        } else {
                            self.rows.retain(|candidate| candidate.id != host_id);
                        }
                        let retry_id = self
                            .pending_host_save_recovery
                            .as_ref()
                            .filter(|recovery| recovery.baseline_revision.is_none())
                            .map(|recovery| recovery.host_id.clone());
                        self.save_outcome_unknown = false;
                        self.pending_host_save_recovery = None;
                        self.host_save_readback = None;
                        self.pending_new_host_id = retry_id;
                        self.status = Some(crate::locale::text(
                            "读回确认当前仍是保存前状态；草稿保留，现可明确重试保存。",
                            "Readback confirms the current configuration is still at its pre-save state. The draft is preserved and may now be explicitly retried.",
                        ).to_string());
                    }
                    HostSaveReadbackDecision::ConfirmedCommitted => {
                        let Some(host) = host else {
                            return;
                        };
                        self.selected_host = Some(host.id.clone());
                        upsert_saved_host_row(&mut self.rows, host.clone());
                        cx.emit(saved_selection_event(SavedSelectionTarget::Host(
                            host.id.clone(),
                        )));
                        if let Some(event) = sftp_host_creation_saved_event(
                            self.sftp_host_creation_flow_id.take(),
                            host.id.clone(),
                            host.protocol,
                            host.sftp_options.enabled,
                        ) {
                            cx.emit(event);
                        }
                        self.save_outcome_unknown = false;
                        self.pending_host_save_recovery = None;
                        self.host_save_readback = None;
                        self.pending_new_host_id = None;
                        self.close_unified_editor(window, cx);
                        self.status_after_reload = Some(crate::locale::text(
                            "定向读回确认主机配置已保存；本次核对只覆盖配置与凭据引用状态。",
                            "Targeted readback confirms the host configuration was saved. This review covers configuration and credential-reference state only.",
                        ).to_string());
                        self.reload(cx);
                    }
                    HostSaveReadbackDecision::RequiresAdoption => {
                        self.host_save_readback = Some(HostSaveReadback {
                            generation,
                            host_id,
                            host,
                            decision,
                        });
                        self.status = Some(crate::locale::text(
                            "读回与保存前状态不同，或包含无法归属到本次保存的凭据变化。门禁保持；请核对快照后明确采用读回配置。",
                            "Readback differs from the pre-save state or contains credential changes that cannot be attributed to this save. The gate remains; review the snapshot and explicitly adopt it to continue.",
                        ).to_string());
                    }
                }
            }
            Err(error) => {
                self.host_save_readback = None;
                self.status = Some(crate::locale::text(
                    format!("定向读回失败，保存结果仍未知，门禁保持。请先解决配置恢复问题后重试读回：{}", localized_error(&error)),
                    format!("Targeted readback failed; the save outcome remains unknown and the gate stays active. Resolve configuration recovery, then retry readback: {}", localized_error(&error)),
                ).to_string());
            }
        }
        cx.notify();
    }

    /// Creating a group involves having the application write the entire groups.toml file, with
    /// each revision being assigned a unique CAS number. The UI does not need to modify the
    /// configuration file itself. The view is only displayed if it is still visible in the editor
    /// and the draft remains unchanged. If the old editor is hidden, further submissions cannot be
    /// made.
    /// @author kongweiguang
    pub(super) fn create_group(&mut self, cx: &mut Context<Self>) {
        if !self.presentation.shows_group_editor() {
            return;
        }
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            self.status = Some(
                crate::locale::text(
                    "配置处于只读恢复模式，不能创建分组。",
                    "Configuration is in read-only recovery mode; groups cannot be created.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if self.configuration_mutation_busy {
            return;
        }
        if self.group_save_reconciliation.is_some() {
            self.status = Some(crate::locale::text(
                "请先核对上次分组保存结果；系统不会自动重试。",
                "Review the previous group save outcome first. No automatic retry will be made.",
            ).to_string());
            cx.notify();
            return;
        }
        let name = self
            .group_name_input
            .update(cx, |input, _| input.value().to_string());
        if name.trim().is_empty() {
            self.status = Some(
                crate::locale::text("请先填写分组名称。", "Enter a group name first.").to_string(),
            );
            cx.notify();
            return;
        }
        let editing_group_id = self.editing_group_id.clone();
        let submitted_name = name.clone();
        let saved_group_id = editing_group_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let existing_group = editing_group_id
            .as_ref()
            .and_then(|id| self.groups.iter().find(|group| &group.id == id));
        if editing_group_id.is_some() && existing_group.is_none() {
            self.status = Some(
                crate::locale::text(
                    "分组已不存在，请刷新后重试。",
                    "The group no longer exists. Refresh and try again.",
                )
                .to_string(),
            );
            self.reload(cx);
            return;
        }
        let draft = HostGroupDraft {
            id: Some(saved_group_id.clone()),
            name,
            sort_order: existing_group.map_or_else(
                || {
                    self.groups
                        .iter()
                        .map(|group| group.sort_order)
                        .max()
                        .unwrap_or(-1)
                        + 1
                },
                |group| group.sort_order,
            ),
        };
        let expected = self.group_revision.clone();
        if editing_group_id.is_some() && expected.is_none() {
            self.status = Some(
                crate::locale::text(
                    "分组 revision 尚未就绪，请刷新后重试。",
                    "The group revision is not ready. Refresh and try again.",
                )
                .to_string(),
            );
            self.reload(cx);
            return;
        }
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        self.configuration_mutation_busy = true;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { hosts.save_group(draft, expected).await })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                    panel.configuration_mutation_busy = false;
                    let current_name = panel
                        .group_name_input
                        .update(cx, |input, _| input.value().to_string());
                    let finish_group_editor = Self::should_finish_group_editor(
                        result.is_ok(),
                        panel.presentation.shows_group_editor(),
                        editing_group_id.as_deref(),
                        panel.editing_group_id.as_deref(),
                        submitted_name.as_str(),
                        current_name.as_str(),
                    );
                    match result {
                        Ok(snapshot) => {
                            panel.groups = snapshot.groups;
                            panel.group_revision = snapshot.revision;
                            if finish_group_editor {
                                panel.group_save_reconciliation = None;
                                panel.editing_group_id = None;
                                if let Some(inline_return) = panel.group_editor_return.take() {
                                    let created_group_id = panel
                                        .groups
                                        .iter()
                                        .find(|group| group.id == saved_group_id)
                                        .map(|group| group.id.clone());
                                    if let Some(group_id) = created_group_id {
                                        panel.presentation.finish_group_editor();
                                        // The newly created groups within the form are those explicitly specified by the user as targets. Any subsequent creation of hosts will automatically use these targets as default.
                                        panel.last_selected_group = Some(group_id.clone());
                                        match inline_return.editor_kind {
                                            ConnectionsEditorKind::Remote => {
                                                if let Some(editor) = panel.editor.as_mut() {
                                                    editor.select_group_after_inline_create(
                                                        &panel.groups,
                                                        group_id,
                                                        window,
                                                        cx,
                                                    );
                                                }
                                            }
                                            ConnectionsEditorKind::Local => {
                                                panel.select_local_host_group_after_inline_create(
                                                    group_id,
                                                    window,
                                                    cx,
                                                );
                                            }
                                        }
                                    } else {
                                        panel.group_editor_return = Some(inline_return);
                                        panel.status = Some(crate::locale::text(
                                            "分组保存已确认，但回执中没有对应分组；请重新读取核对。",
                                            "The group save was confirmed, but its matching group was absent from the receipt. Reload and reconcile.",
                                        ).to_string());
                                    }
                                } else {
                                    panel.presentation.finish_group_editor();
                                    cx.emit(ConnectionsEvent::GroupRenameSaved);
                                }
                            }
                            if panel.status.is_none() || panel.group_editor_return.is_none() {
                                panel.status = Some(
                                    crate::locale::text("主机分组已保存。", "Host group saved.")
                                        .to_string(),
                                );
                            }
                            cx.notify();
                        }
                        Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                            panel.group_save_reconciliation =
                                Some(GroupSaveReconciliation::NeedsReadback);
                            panel.status_after_reload = None;
                            panel.presentation.show_group_editor();
                            panel.status = Some(crate::locale::text(
                                "分组保存结果未知；请先核对当前分组配置。草稿已保留，不会自动重试。",
                                "The group save outcome is unknown. Review the current group configuration first. The draft is preserved and will not be retried automatically.",
                            ).to_string());
                            cx.notify();
                        }
                        Err(error) => {
                            panel.status = Some(localized_error(&error));
                            cx.notify();
                        }
                    }
            });
        })
        .detach();
        self.status =
            Some(crate::locale::text("正在保存主机分组…", "Saving host group…").to_string());
        cx.notify();
    }

    /// Only those success receipts with both the ID and name matching those in the editor will be displayed. Additionally, creation cannot be completed simply by using an “None” ID.
    ///
    /// @author kongweiguang
    fn should_finish_group_editor(
        save_succeeded: bool,
        group_editor_active: bool,
        saved_group_id: Option<&str>,
        current_group_id: Option<&str>,
        submitted_name: &str,
        current_name: &str,
    ) -> bool {
        save_succeeded
            && group_editor_active
            && saved_group_id == current_group_id
            && submitted_name == current_name
    }

    /// Replace the input entity immediately after drafting the protocol, to avoid sending keys to already unmounted fields. Keep the focus selected repeatedly.
    /// @author kongweiguang
    pub(super) fn set_protocol(
        &mut self,
        protocol: RemoteProtocol,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_conflict_reload_mutation(cx) {
            return;
        }
        self.active_editor_kind = Some(ConnectionsEditorKind::Remote);
        if self.editor_protocol_locked() {
            self.status = Some(crate::locale::text(
                "已保存主机的协议固定；请在原协议中编辑连接字段。",
                "A saved host's protocol is fixed. Edit its connection fields under the original protocol.",
            ).to_string());
            cx.notify();
            return;
        }
        let was_serial = self
            .editor
            .as_ref()
            .is_some_and(|editor| editor.protocol == RemoteProtocol::Serial);
        let mut changed = false;
        if let Some(editor) = self.editor.as_mut() {
            changed = editor.switch_new_protocol(protocol, window, cx);
            if changed {
                editor.refresh_locale(window, cx);
            }
        }
        if changed {
            self.invalidate_host_file_picker();
            self.status = None;
            self.focus_editor_primary_input(window, cx);
            cx.notify();
        }
        if !changed
            && self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.protocol == protocol)
        {
            return;
        }
        self.reset_connection_probe();
        if was_serial && protocol != RemoteProtocol::Serial {
            self.cancel_serial_port_scan();
            self.serial_ports.clear();
            self.serial_ports_loaded = false;
            self.serial_ports_issue = None;
        } else if protocol == RemoteProtocol::Serial {
            self.refresh_serial_ports(cx);
        }
    }

    /// When switching between different editors, the focus and scrolling origin of the draft state are retained. The template list uses the same refresh mechanism as the configuration directory.
    ///
    /// @author kongweiguang
    pub(super) fn activate_local_host_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_conflict_reload_mutation(cx) || self.plugin_forms.write_blocked() {
            return;
        }
        let returning_from_plugin = self.plugin_forms.has_active();
        self.plugin_forms.deactivate();
        self.invalidate_host_file_picker();
        self.reset_connection_probe();
        if self.local_hosts.editor.is_some() {
            let returning_to_local = returning_from_plugin
                || self.active_editor_kind != Some(ConnectionsEditorKind::Local);
            self.active_editor_kind = Some(ConnectionsEditorKind::Local);
            if returning_to_local {
                if let Some(editor) = self.local_hosts.editor.as_ref() {
                    editor.scroll_handle.set_offset(Default::default());
                }
                self.resume_local_host_default_target(cx);
                self.resume_local_shell_discovery(cx);
                self.focus_editor_primary_input(window, cx);
            }
            cx.notify();
        } else {
            let selected_group = self
                .editor
                .as_ref()
                .and_then(|editor| editor.selected_group.clone());
            self.begin_create_local_host(selected_group, window, cx);
            self.focus_editor_primary_input(window, cx);
        }
    }

    /// When cutting out the “Local” section, keep the default target intent unchanged, and focus on the fields that are visible to remote parties. If the protocol is repeated, the browsing process will not be interrupted.
    /// @author kongweiguang
    pub(super) fn activate_remote_protocol(
        &mut self,
        protocol: RemoteProtocol,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_conflict_reload_mutation(cx) || self.plugin_forms.write_blocked() {
            return;
        }
        let returning_from_plugin = self.plugin_forms.has_active();
        self.plugin_forms.deactivate();
        let returning_to_remote =
            returning_from_plugin || self.active_editor_kind != Some(ConnectionsEditorKind::Remote);
        let pending_local_defaults = self.local_hosts.default_target_request.take();
        self.cancel_local_host_background_requests();
        self.invalidate_host_file_picker();
        if self.editor.is_none() {
            self.create_host(window, cx);
        }
        self.local_hosts.default_target_request = pending_local_defaults;
        self.active_editor_kind = Some(ConnectionsEditorKind::Remote);
        self.set_protocol(protocol, window, cx);
        if returning_to_remote {
            if let Some(editor) = self.editor.as_ref() {
                editor.scroll_handle.set_offset(Default::default());
            }
            self.focus_editor_primary_input(window, cx);
        }
        cx.notify();
    }

    /// After the real-time switching between partitions, the synchronized scrolling and visible focus are updated accordingly. This ensures that actions like Esc and Tab continue to function as expected within the current form. The selected options remain unchanged throughout the process.
    /// @author kongweiguang
    pub(super) fn select_editor_section(
        &mut self,
        section: HostEditorSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(editor) = self.editor.as_mut() {
            let section = HostEditorSection::normalize(editor.protocol, section);
            if editor.section == section {
                return;
            }
            editor.scroll_handle.set_offset(Default::default());
            editor.section = section;
            self.focus_editor_primary_input(window, cx);
            cx.notify();
        }
    }

    /// The authentication fields are transferred to the new mode before unmounting. When the Agent does not have secret fields, the form button paths remain unchanged.
    /// @author kongweiguang
    pub(super) fn set_authentication_mode(
        &mut self,
        mode: HostAuthenticationMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(editor) = self.editor.as_mut() {
            if editor.protocol == RemoteProtocol::Rdp && mode == HostAuthenticationMode::PrivateKey
            {
                return;
            }
            if editor.authentication_mode == mode {
                return;
            }
            editor.authentication_mode = mode;
            let focus = match mode {
                HostAuthenticationMode::Password => editor.inputs.secret.read(cx).focus_handle(cx),
                HostAuthenticationMode::PrivateKey => editor.private_key_focus_handle(cx),
                HostAuthenticationMode::Agent | HostAuthenticationMode::NoAuth => {
                    self.editor_fields_focus.clone()
                }
            };
            window.focus(&focus, cx);
            cx.notify();
        }
        self.reset_connection_probe();
    }

    /// When a user explicitly changes the group assignment, only the draft status is modified. No
    /// actual file is written to disk, nor does any existing configuration revision get
    /// overwritten. This choice will be remembered for future use: when creating a new host, this
    /// option will be used as the default value in the drop-down menu. The option “None” is also
    /// remembered during this process.
    /// @author kongweiguang
    pub(super) fn select_editor_group(&mut self, group_id: Option<String>, cx: &mut Context<Self>) {
        self.last_selected_group = group_id
            .clone()
            .filter(|id| self.groups.iter().any(|group| &group.id == id));
        if let Some(editor) = self.editor.as_mut() {
            editor.selected_group = group_id;
            cx.notify();
        }
        self.reset_connection_probe();
    }

    /// The new entry point also fails during the subscription testing phase. Only when the settings are explicitly saved can the routes and credentials be published through the CAS system.
    /// @author kongweiguang
    pub(super) fn add_jump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.host_editor_fields_disabled() {
            return;
        }
        if let Some(editor) = self.editor.as_mut() {
            if editor.jumps.len() >= 8 {
                self.status = Some(
                    crate::locale::text(
                        "一条 SSH 路由最多配置 8 个跳板。",
                        "An SSH route supports up to 8 jump hosts.",
                    )
                    .to_string(),
                );
            } else {
                editor
                    .jumps
                    .push(super::form::JumpInputs::empty(window, cx));
                editor.subscribe_probe_invalidations(window, cx);
            }
            cx.notify();
        }
        self.reset_connection_probe();
    }

    /// After deleting the jump host, release the secrets and focus on the adjacent routes. Avoid keeping the unmounted fields focused or returning to the first item in the list.
    /// @author kongweiguang
    pub(super) fn remove_jump(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.host_editor_fields_disabled() {
            return;
        }
        if let Some(editor) = self.editor.as_mut()
            && index < editor.jumps.len()
        {
            let mut jump = editor.jumps.remove(index);
            jump.clear_secrets(window, cx);
            editor.subscribe_probe_invalidations(window, cx);
            let focus = editor
                .jumps
                .get(index)
                .or_else(|| editor.jumps.last())
                .map(|jump| jump.host.read(cx).focus_handle(cx))
                .unwrap_or_else(|| self.editor_fields_focus.clone());
            window.focus(&focus, cx);
            cx.notify();
        }
        self.reset_connection_probe();
    }

    /// The original entity and its credentials are adjusted in order. Secrets are not cloned; the focus follows the moved items, and old tests become invalid due to changes in the routing mechanism.
    /// @author kongweiguang
    pub(super) fn move_jump(
        &mut self,
        index: usize,
        up: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.host_editor_fields_disabled() {
            return;
        }
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        let target = if up {
            index.checked_sub(1)
        } else {
            index.checked_add(1)
        };
        let Some(target) =
            target.filter(|target| index < editor.jumps.len() && *target < editor.jumps.len())
        else {
            return;
        };
        editor.jumps.swap(index, target);
        editor.subscribe_probe_invalidations(window, cx);
        window.focus(&editor.jumps[target].host.read(cx).focus_handle(cx), cx);
        self.reset_connection_probe();
        cx.notify();
    }

    /// The test does not lock the entire form; modifying inputs will cancel the previous tests. Only when editing is disabled can transactions be persisted and resumed.
    /// @author kongweiguang
    pub(super) fn host_editor_fields_disabled(&self) -> bool {
        self.recovery.mode == ConfigurationMode::ReadOnlyRecovery
            || self.saving
            || self.conflicted_host_editor_reload_in_progress()
            || self.save_outcome_unknown
    }

    /// Transfer the verified target events to Root, and keep their HostId intact during
    /// transmission. The SFTP workstation and transmission labels share the same request ID
    /// assigned during the initial verification process. The local starting point remains merely a
    /// preliminary suggestion; no existing directories are modified, and implicit terminal targets
    /// are not used.
    ///
    /// @author kongweiguang
    pub(super) fn emit_action(&mut self, action: PendingAction, cx: &mut Context<Self>) {
        match action {
            PendingAction::Terminal {
                host_id,
                target,
                intent_id,
            } => cx.emit(ConnectionsEvent::ConnectRequested {
                host_id,
                target,
                intent_id,
            }),
            PendingAction::Sftp {
                endpoint,
                request_id,
            } => {
                let initial_local_directory = endpoint
                    .host_id()
                    .and_then(|host_id| self.rows.iter().find(|host| &host.id == host_id))
                    .and_then(|host| host.sftp_options.local_start_directory.clone());
                cx.emit(ConnectionsEvent::OpenSftpRequested {
                    request_id,
                    endpoint,
                    initial_local_directory,
                })
            }
            PendingAction::SftpSelection {
                endpoint,
                request_id,
            } => {
                if self.sftp_selection_request_id.as_deref() != Some(request_id.as_str()) {
                    return;
                }
                self.sftp_selection_request_id = None;
                let initial_local_directory = endpoint
                    .host_id()
                    .and_then(|host_id| self.rows.iter().find(|host| &host.id == host_id))
                    .and_then(|host| host.sftp_options.local_start_directory.clone());
                cx.emit(ConnectionsEvent::SftpSelectionReady {
                    request_id,
                    endpoint,
                    initial_local_directory,
                });
            }
            PendingAction::SftpTransferTab {
                request_id,
                endpoint,
                title,
            } => {
                let initial_local_directory = endpoint
                    .host_id()
                    .and_then(|host_id| self.rows.iter().find(|host| &host.id == host_id))
                    .and_then(|host| host.sftp_options.local_start_directory.clone());
                cx.emit(ConnectionsEvent::CreateSftpTransferTabRequested {
                    request_id,
                    endpoint,
                    title,
                    initial_local_directory,
                })
            }
            PendingAction::External(target) => {
                cx.emit(ConnectionsEvent::ExternalTargetReady { target })
            }
        }
        cx.notify();
    }
}

impl PendingAction {
    /// Both SFTP destinations require a stable ID to be assigned before being handed over to the Root. No new requests for identity assignment are allowed during this process.
    /// @author kongweiguang
    fn sftp_started_event(&self) -> Option<ConnectionsEvent> {
        match self {
            Self::Sftp { request_id, .. } => Some(ConnectionsEvent::SftpOpenStarted {
                request_id: request_id.clone(),
            }),
            Self::SftpTransferTab { request_id, .. } => {
                Some(ConnectionsEvent::SftpTransferTabOpenStarted {
                    request_id: request_id.clone(),
                })
            }
            _ => None,
        }
    }
}

impl Drop for ConnectionsPanel {
    /// When the panel is closed, observation and remote requests are canceled, and the results of delayed username connections become invalid.
    /// @author kongweiguang
    fn drop(&mut self) {
        self.configuration_watch_cancellation.cancel();
        self.rdp_status_cancellation.cancel();
        self.connection_request.cancel();
        self.probe_request.cancel();
        self.serial_port_scan_cancellation.cancel();
        self.editor_credentials_cancellation.cancel();
        self.external_username_gate.cancel();
        self.external_auth_gate.cancel();
        self.rdp_request_gate.cancel();
        self.conflict_reload_gate.cancel();
        self.host_file_picker_gate.cancel();
        self.pending_external_username.take();
    }
}

/// Translate the read-only RDP operation state into a more accurate error message. The completion of system delegation does not mean that the external client has been launched or logged in.
fn rdp_status_text(status: RdpLaunchStatus, lifecycle: RdpClientLifecycle) -> (String, bool) {
    match status {
        RdpLaunchStatus::Requested => match lifecycle {
            RdpClientLifecycle::ManagedProcess => (
                crate::locale::text(
                    "受管 RDP 客户端已启动，等待其退出状态。",
                    "The managed RDP client started; waiting for its exit status.",
                )
                .to_string(),
                false,
            ),
            RdpClientLifecycle::DelegatedToSystem => (
                crate::locale::text(
                    "已请求系统打开 RDP 文件；登录状态由外部客户端处理。",
                    "The system was asked to open the RDP file; sign-in is handled by the external client.",
                )
                .to_string(),
                false,
            ),
        },
        RdpLaunchStatus::DelegatedToSystem => (
            crate::locale::text(
                "系统已处理打开 RDP 文件的请求；客户端登录由外部客户端处理。",
                "The system finished handling the RDP file request; the external client handles sign-in.",
            )
            .to_string(),
            false,
        ),
        RdpLaunchStatus::Failed { code } => (
            crate::locale::text(
                format!("RDP 客户端操作失败（{}）。", code.as_str()),
                format!("The RDP client operation failed ({}).", code.as_str()),
            )
            .to_string(),
            true,
        ),
        RdpLaunchStatus::Closed => (
            crate::locale::text(
                "受管 RDP 客户端已关闭，临时资源已清理。",
                "The managed RDP client closed and its temporary resources were cleaned up.",
            )
            .to_string(),
            false,
        ),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/rdp_routing.rs"]
mod rdp_routing_tests;

#[cfg(test)]
#[path = "../../../tests/unit/rdp_status.rs"]
mod rdp_status_tests;

/// Convert the names of server methods that have been masked into more readable descriptions. Keep the original protocol tokens intact, so as to facilitate verification of server configurations.
/// @author kongweiguang
fn localized_authentication_methods(methods: &[String]) -> String {
    methods
        .iter()
        .map(|method| match method.as_str() {
            "none" => crate::locale::text("无认证（none）", "No authentication (none)").to_string(),
            "password" => {
                crate::locale::text("密码（password）", "Password (password)").to_string()
            }
            "publickey" => {
                crate::locale::text("公钥（publickey）", "Public key (publickey)").to_string()
            }
            "hostbased" => {
                crate::locale::text("主机认证（hostbased）", "Host-based (hostbased)").to_string()
            }
            "keyboard-interactive" => crate::locale::text(
                "键盘交互（keyboard-interactive）",
                "Keyboard-interactive (keyboard-interactive)",
            )
            .to_string(),
            "gssapi-with-mic" => {
                crate::locale::text("GSSAPI（gssapi-with-mic）", "GSSAPI (gssapi-with-mic)")
                    .to_string()
            }
            other => other.to_owned(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Only translate those error messages that are related to controlled errors. This helps users recover from the connection details, while avoiding the display of credentials, paths, or other underlying errors.
/// @author kongweiguang
pub(super) fn localized_error(error: &AppError) -> String {
    if error.public_code() == PublicErrorCode::AuthenticationFailed
        && let Some(detail) = error.authentication_failure_detail()
    {
        match detail.reason {
            kerminal_core::AuthenticationFailureReason::AdditionalAuthenticationRequired => {
                return if detail.remaining_methods.is_empty() {
                    crate::locale::text(
                        "服务器暂未完成登录，仍要求额外认证。当前认证方式无法继续。",
                        "The server did not complete sign-in and still requires additional authentication. This authentication method cannot continue.",
                    )
                    .to_string()
                } else {
                    let methods = localized_authentication_methods(&detail.remaining_methods);
                    crate::locale::text(
                        format!("服务器暂未完成登录，仍要求额外认证（{methods}）。当前认证方式无法继续。"),
                        format!("The server did not complete sign-in and still requires additional authentication ({methods}). This authentication method cannot continue."),
                    )
                    .to_string()
                };
            }
            kerminal_core::AuthenticationFailureReason::NoAuthRejected => {
                return if detail.remaining_methods.is_empty() {
                    crate::locale::text(
                        "无认证登录未成功，未获得可用的后续认证方式。请检查服务器认证配置。",
                        "No-credential sign-in did not succeed, and no usable follow-up authentication methods were obtained. Check the server's authentication configuration.",
                    )
                    .to_string()
                } else {
                    let methods = localized_authentication_methods(&detail.remaining_methods);
                    crate::locale::text(
                        format!("无认证登录未成功；服务器支持的认证方式：{methods}。请在主机设置中选择匹配的认证方式。"),
                        format!("No-credential sign-in did not succeed. Authentication methods offered by the server: {methods}. Select a matching authentication method in the host settings."),
                    )
                    .to_string()
                };
            }
            kerminal_core::AuthenticationFailureReason::Rejected => {}
        }
    }
    if let Some((chinese, english)) = match error.public_message() {
        "SSH known_hosts atomic commit failed" | "SSH known_hosts 写入任务失败" => {
            Some(("无法写入 known_hosts。", "Could not write to known_hosts."))
        }
        "主机指纹回读不一致，连接未继续" => Some((
            "回读的主机指纹与确认值不一致。",
            "The stored host fingerprint did not match the confirmed key.",
        )),
        "SSH private-key file could not be read" => Some((
            "无法读取私钥文件。请重新选择可读取的私钥文件。",
            "Couldn't read the private key file. Select a readable private key file and try again.",
        )),
        "SSH private-key encoding is invalid" | "SSH private key could not be decoded" => Some((
            "无法打开 SSH 私钥。请确认选择的是私钥而非公钥，并检查私钥格式和口令。",
            "Couldn't open the SSH private key. Check that you selected a private key, then verify its format and passphrase.",
        )),
        _ if error.public_code() == PublicErrorCode::AuthenticationFailed => Some((
            "连接认证失败。请检查用户名和凭据后重试。",
            "Authentication failed. Check the username and credentials, then try again.",
        )),
        _ => None,
    } {
        return crate::locale::text(chinese, english).to_string();
    }
    let message = match error.public_message() {
        "SSH TCP connection failed" => "无法连接 SSH 主机，请检查网络、地址和端口后重试。",
        message => message,
    };
    let english = match message {
        "无法连接 SSH 主机，请检查网络、地址和端口后重试。" => {
            "Cannot connect to the SSH host. Check the network, address and port, then retry."
        }
        "主机名称必须为 1 到 128 个可见字符" => {
            "Host name must contain 1 to 128 visible characters"
        }
        "主机地址不能为空，网络协议需要非零端口" => {
            "Host address is required and network protocols need a non-zero port"
        }
        "此协议需要有效的用户名" => "This protocol requires a valid username",
        "RDP 用户名不能包含控制字符" => "RDP username cannot contain control characters",
        "所选主机分组已不存在，请刷新后重新选择" => {
            "The selected host group no longer exists; refresh and choose again"
        }
        "Windows 远程桌面客户端 mstsc.exe 不可用" => {
            "Windows Remote Desktop client mstsc.exe is unavailable; enable or install the client and retry"
        }
        "macOS LaunchServices open 客户端不可用" => {
            "macOS could not open the RDP file; install or enable a Remote Desktop client and retry"
        }
        "未找到 FreeRDP 图形客户端，请安装 xfreerdp 或 wlfreerdp" => {
            "No FreeRDP client was found; install xfreerdp or wlfreerdp and retry"
        }
        "连接端口必须为 1 到 65535" => "Connection port must be between 1 and 65535",
        "密码认证需要输入新口令或保留已有 vault 凭据。" => {
            "Password authentication needs a new password or an existing vault credential"
        }
        "私钥认证需要配置 key path 或已有私钥凭据。" => {
            "Private-key authentication needs a key path or a saved private-key credential"
        }
        "波特率必须为 300 到 4000000" => "Baud rate must be between 300 and 4000000",
        "串口波特率必须大于零" => "Serial baud rate must be greater than zero",
        "串口连接必须提供完整串口参数" => {
            "Serial connections require complete line settings"
        }
        "串口 endpoint 必须由设备路径投影，且不包含网络端口或用户名" => {
            "Serial target must use a device path without a network port or username"
        }
        "串口设备路径必须能编码为 UTF-8" => "Serial device path must be valid UTF-8",
        "串口设备路径不能为空" => "Serial device path is required",
        "SSH 超时必须为 1 到 600 秒" => "SSH timeout must be between 1 and 600 seconds",
        "SSH 心跳必须为 0 到 600 秒" => "SSH keepalive must be between 0 and 600 seconds",
        "SSH 超时和心跳间隔必须在 1 到 600 秒之间" => {
            "SSH timeout and keepalive must be between 1 and 600 seconds"
        }
        "SSH 终端类型或默认目录无效" => {
            "SSH terminal type or initial directory is invalid"
        }
        "SFTP 主机并发必须为 1 到 8" => "SFTP host concurrency must be between 1 and 8",
        "SFTP 起始目录或主机并发数无效" => {
            "SFTP start directory or host concurrency is invalid"
        }
        "RDP 窗口尺寸必须成对填写且在支持范围内" => {
            "RDP window width and height must be provided together and be in range"
        }
        "代理端口必须为 1 到 65535" => "Proxy port must be between 1 and 65535",
        "跳板端口必须为 1 到 65535" => "Jump host port must be between 1 and 65535",
        "启用代理时必须填写代理地址" => {
            "A proxy address is required when proxy routing is enabled"
        }
        "代理地址或凭据配置无效" => {
            "Proxy address or credential configuration is invalid"
        }
        "代理密码必须绑定有效的代理用户名" => {
            "A proxy password requires a valid proxy username"
        }
        "跳板名称、认证模式或连接地址无效" => {
            "Jump host name, authentication mode, or endpoint is invalid"
        }
        "主机标签不能包含控制字符" => "Host tags cannot contain control characters",
        "标签格式无效；含逗号的标签请用双引号包裹，项内双引号写成两个" => {
            "Invalid tag quotes. Quote tags containing commas and double quotes inside each tag"
        }
        "串口参数必须填写在串口设置中，不能作为主机标签" => {
            "Serial line settings belong in serial options, not host tags"
        }
        "主机认证模式与凭据字段不匹配" => {
            "Host authentication mode does not match its credential fields"
        }
        "RDP 认证不能使用 SSH 凭据字段" => {
            "RDP authentication cannot use SSH credential fields"
        }
        "此协议不接受保存的连接凭据" => {
            "This protocol does not accept saved credentials"
        }
        "私钥路径不能包含控制字符" => {
            "Private-key path cannot contain control characters"
        }
        "只有 SSH 与 SFTP 支持代理或跳板路由" => {
            "Only SSH and SFTP support proxy or jump-host routing"
        }
        "用户名不能为空" => "Username cannot be empty",
        _ => match error.public_code() {
            PublicErrorCode::Invalid => "The connection details are invalid",
            PublicErrorCode::NotFound => "The requested host or group was not found",
            PublicErrorCode::Unsupported | PublicErrorCode::CapabilityNotSupported => {
                "This connection does not support the requested operation"
            }
            PublicErrorCode::Conflict => {
                "Configuration changed; review the latest revision and retry"
            }
            PublicErrorCode::Cancelled => "The operation was cancelled",
            PublicErrorCode::Infrastructure => "The connection operation failed",
            PublicErrorCode::OutcomeUnknown => {
                "The save outcome is unknown; refresh before retrying"
            }
            PublicErrorCode::AuthenticationFailed => "Connection authentication failed",
            PublicErrorCode::Timeout => "The operation timed out",
            PublicErrorCode::RemoteExit => "The remote command exited",
            PublicErrorCode::ConfigurationCorrupt => {
                "Configuration is damaged and requires recovery"
            }
        },
    };
    crate::locale::text(message, english).to_string()
}

/// Only the directory documents corresponding to the host configuration are refreshed; a full re-scroll of events always refreshes all host/group snapshots.
fn host_configuration_changed(paths: &[String], full_rescan_required: bool) -> bool {
    full_rescan_required
        || paths.iter().any(|path| {
            let path = path.replace('\\', "/");
            path == "hosts/groups.toml" || (path.starts_with("hosts/") && path.ends_with(".toml"))
        })
}

/// The local host file and the Host use the same external configuration watcher. A full re-scroll must refresh both types of navigation snapshots simultaneously.
/// @author kongweiguang
fn profile_configuration_changed(paths: &[String], full_rescan_required: bool) -> bool {
    full_rescan_required
        || paths.iter().any(|path| {
            let path = path.replace('\\', "/");
            path.starts_with("profiles/") && path.ends_with(".toml")
        })
}

/// The results of group and individual host deletion are reported separately. The number of deletions and the status of credentials cleanup are also displayed, thereby avoiding unnecessary operations due to retained credentials.
///
/// @author kongweiguang
fn group_cascade_deletion_notice(receipt: &HostGroupCascadeDeletionReceipt) -> String {
    if receipt.deleted_hosts == 0 {
        return crate::locale::text("分组已删除。", "Group deleted.").to_string();
    }
    let deleted = receipt.deleted_hosts;
    match receipt.credential_cleanup {
        CredentialCleanupStatus::Complete => crate::locale::text(
            format!("分组及组内 {deleted} 台主机已删除。"),
            if deleted == 1 {
                "Group and 1 host were deleted.".to_owned()
            } else {
                format!("Group and {deleted} hosts were deleted.")
            },
        )
        .to_string(),
        CredentialCleanupStatus::Deferred { remaining } => crate::locale::text(
            format!(
                "分组及组内 {deleted} 台主机已删除；{remaining} 项凭据仍被其他主机引用或尚未确认清理。"
            ),
            format!(
                "Group and {deleted} {} were deleted; {remaining} credential references remain in use or could not be confirmed as cleaned.",
                if deleted == 1 { "host" } else { "hosts" }
            ),
        )
        .to_string(),
    }
}

/// The success status of the host file deletion is displayed separately from the credentials cleanup results. This ensures that duplicate deletions are avoided due to delayed cleanup processes.
/// @author kongweiguang
fn host_deletion_notice(receipt: HostDeletionReceipt) -> String {
    match receipt.credential_cleanup {
        CredentialCleanupStatus::Complete => crate::locale::text(
            "主机配置已删除，相关凭据清理完成。",
            "Host configuration was deleted and unreferenced credentials were cleaned up.",
        )
        .to_string(),
        CredentialCleanupStatus::Deferred { remaining } => crate::locale::text(
            format!(
                "主机配置已删除；{} 项凭据仍被引用或尚未确认清理，请勿重复删除主机。",
                remaining
            ),
            format!(
                "Host configuration was deleted; {} credential references remain in use or could not be confirmed as cleaned. Do not repeat the host deletion.",
                remaining
            ),
        )
        .to_string(),
    }
}

/// Only rows with matching IDs and protocols within the same snapshot are accepted, to avoid identity drift caused by asynchronous reloading of host configurations.
/// @author kongweiguang
pub(super) fn host_rows_contain_protocol<'a>(
    rows: impl IntoIterator<Item = (&'a HostId, RemoteProtocol)>,
    host_id: &HostId,
    expected_protocol: RemoteProtocol,
) -> bool {
    rows.into_iter()
        .any(|(row_id, protocol)| row_id == host_id && protocol == expected_protocol)
}

/// It only accepts the intentions specified by the original target and protocol. Extended types cannot impersonate already parsed hosts.
fn builtin_host_intent_matches(
    intent: &PluginHostOpenIntent,
    host_id: &HostId,
    protocol: RemoteProtocol,
) -> bool {
    let expected_type = match protocol {
        RemoteProtocol::Ssh => "ssh",
        RemoteProtocol::Sftp => "sftp",
        RemoteProtocol::Telnet => "telnet",
        RemoteProtocol::Serial => "serial",
        RemoteProtocol::Rdp => "rdp",
    };
    matches!(intent, PluginHostOpenIntent::Builtin(intent)
        if &intent.host_id == host_id && intent.configuration_type == expected_type)
}

/// The snapshot must still be the version at the beginning of the request, to prevent old routes from being involved in connection preparation.
fn builtin_host_snapshot_matches(
    host: &ManagedHost,
    host_id: &HostId,
    protocol: RemoteProtocol,
    revision: &ConfigRevision,
) -> bool {
    &host.id == host_id && host.protocol == protocol && &host.revision == revision
}

/// The unified editor requires confirmation of discarding before any cached forms remain “dirty” or the results are saved remotely.
/// @author kongweiguang
pub(super) fn unified_editor_requires_discard(
    remote_dirty: bool,
    local_dirty: bool,
    remote_outcome_unknown: bool,
) -> bool {
    remote_dirty || local_dirty || remote_outcome_unknown
}

/// Only for local forms, dirty navigation confirmation continues the original action; for general cancellations, the entire unified form must be terminated.
/// @author kongweiguang
pub(super) fn should_continue_local_host_action_after_discard(
    local_editor_active: bool,
    pending_local_action: bool,
) -> bool {
    local_editor_active && pending_local_action
}

/// For new host forms, the first protocol available will be selected based on a fixed priority. The
/// order remains consistent with the current default behavior for SSH protocols. As a result,
/// disabling certain protocols no longer results in form opening being impossible. When all
/// protocols are disabled, the form will be rejected by the caller.
///
/// @author kongweiguang
pub(super) fn first_enabled_new_host_protocol(
    enabled: impl Fn(RemoteProtocol) -> bool,
) -> Option<RemoteProtocol> {
    [
        RemoteProtocol::Ssh,
        RemoteProtocol::Sftp,
        RemoteProtocol::Telnet,
        RemoteProtocol::Serial,
        RemoteProtocol::Rdp,
    ]
    .into_iter()
    .find(|protocol| enabled(*protocol))
}

/// The ability to access files using only SFTP is guaranteed by the protocol itself. SSH, on the other hand, is subject to optional settings, and shares the same rules as configurations and queues.
///
/// @author kongweiguang
pub(super) fn host_sftp_capable(protocol: RemoteProtocol, enabled: bool) -> bool {
    kerminal_core::connections::management::HostSftpOptions::enabled_for(protocol, enabled)
}

/// Only the creation process specifically designed for pickers will return successful save notifications. The new host entries in the general sidebar will not automatically be linked to the file management interface.
///
/// @author kongweiguang
pub(super) fn sftp_host_creation_saved_event(
    request_id: Option<String>,
    host_id: HostId,
    protocol: RemoteProtocol,
    sftp_enabled: bool,
) -> Option<ConnectionsEvent> {
    Some(ConnectionsEvent::SftpHostCreationSaved {
        request_id: request_id?,
        host_id,
        can_open_sftp: host_sftp_capable(protocol, sftp_enabled),
    })
}

#[cfg(test)]
#[path = "../../../tests/unit/connections_watch.rs"]
mod connections_watch_tests;

#[cfg(test)]
#[path = "../../../tests/unit/connections_preflight.rs"]
mod connections_preflight_tests;

#[cfg(test)]
#[path = "../../../tests/unit/connections_guardrails.rs"]
mod connections_guardrails_tests;

#[cfg(test)]
#[path = "../../../tests/unit/connections_panel.rs"]
mod connections_panel_tests;

#[cfg(test)]
#[path = "../../../tests/unit/connections_editor_dirty.rs"]
pub(super) mod connections_editor_dirty_tests;

#[cfg(test)]
#[path = "../../../tests/unit/connections_ssh_security.rs"]
mod connections_ssh_security_tests;

#[cfg(test)]
#[path = "../../../tests/unit/connections_probe_host_key.rs"]
mod connections_probe_host_key_tests;
