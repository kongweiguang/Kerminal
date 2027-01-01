//! 连接导航状态、异步用例与主机生命周期事件。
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
use kerminal_application::{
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
use kerminal_domain::{
    connections::{CredentialRef, RemoteProtocol, SshAuthentication},
    files::FileEndpoint,
    identity::HostId,
    preferences::{ConfigRevision, ConfigurationMode, ConfigurationRecoveryState},
    sessions::{SessionTarget, SshSessionTarget, TelnetSessionTarget},
};
use tokio_util::sync::CancellationToken;

/// 主机保存成功后推进目录代次，使保存前启动的异步快照不能回写旧列表。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct HostSnapshotReadGeneration(u64);

impl HostSnapshotReadGeneration {
    /// 开始读取时捕获当前代次；完成时只有仍为当前代次的数据可以进入 UI 快照。
    ///
    /// @author kongweiguang
    fn capture(&self) -> u64 {
        self.0
    }

    /// 仅在收到已确认保存回执后推进，阻止更早读取覆盖本地注入的提交结果。
    ///
    /// @author kongweiguang
    fn invalidate_after_confirmed_save(&mut self) {
        self.0 = self.0.wrapping_add(1);
    }

    /// 定向读回是当前 HostId 的权威快照，保存前启动的整目录读取不得覆盖它。
    /// @author kongweiguang
    fn invalidate_after_authoritative_readback(&mut self) {
        self.0 = self.0.wrapping_add(1);
    }

    /// 保存前开始的读取只允许丢弃并重读，不能更新主机、分组或其 revision。
    ///
    /// @author kongweiguang
    fn accepts(&self, read_generation: u64) -> bool {
        self.0 == read_generation
    }
}

/// 同一 HostId 的确认保存替换旧行，新建主机则追加到当前可见快照供后续预检使用。
///
/// @author kongweiguang
fn upsert_saved_host_row(rows: &mut Vec<ManagedHost>, saved_host: ManagedHost) {
    rows.retain(|row| row.id != saved_host.id);
    rows.push(saved_host);
}

/// 仅让当前读取提交完整主机/分组快照；迟到读取不得短暂覆盖保存注入的主机行。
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

/// 字段类别与真实输入句柄一一对应，宽高和目录错误不得都落到分区首项。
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

/// 连接面板只发布带明确 host/target 的事件，Root 不得从当前 Tab 猜测连接目标。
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
    /// 文件面板选择只回投明确请求，不改变共享工作台或侧栏所选主机。
    SftpSelectionReady {
        request_id: String,
        endpoint: FileEndpoint,
        initial_local_directory: Option<PathBuf>,
    },
    /// 请求的取消与失败都必须释放 Root 队列；空原因表示显式取消。
    SftpSelectionFinished {
        request_id: String,
        message: Option<String>,
        /// 另一个连接意图已接管预检通道，队列不能立即覆盖该意图。
        interrupted: bool,
    },
    CreateSftpTransferTabRequested {
        request_id: String,
        endpoint: FileEndpoint,
        title: String,
        initial_local_directory: Option<PathBuf>,
    },
    /// 明确指定主机身份，工作区负责打开属于该主机的内置会话标签。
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

/// 只有确认写入或明确采用读回时才发布导航选中意图，普通列表刷新不改变用户选择。
/// @author kongweiguang
pub(super) fn saved_selection_event(target: SavedSelectionTarget) -> ConnectionsEvent {
    match target {
        SavedSelectionTarget::Host(host_id) => ConnectionsEvent::HostSaved { host_id },
        SavedSelectionTarget::LocalProfile(profile_id) => {
            ConnectionsEvent::LocalProfileSaved { profile_id }
        }
    }
}

/// 保存完成后需要选择的稳定导航目标；远端 HostId 与本地 ProfileId 保持类型区分。
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SavedSelectionTarget {
    Host(HostId),
    LocalProfile(String),
}

/// 文件选择的业务用途由编辑器声明，Root 只负责系统对话框，不自行猜测写回字段。
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum HostFilePickerTarget {
    PrivateKey,
    LocalShell,
    LocalWorkingDirectory,
    SftpLocalDirectory,
    RdpSharedFolder,
}

/// 从原生目录选择结果生成稳定且无重复的共享名；目录根或非法名称使用通用名称。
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

/// 本地与远程共用一个编辑弹层，但草稿各自独立保存以免切换协议覆盖输入。
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ConnectionsEditorKind {
    Remote,
    Local,
}

/// 冲突重读只携带稳定实体 ID；不保存列表快照或表单实体的可变别名。
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ConflictReloadTarget {
    Remote(HostId),
    Local(String),
}

/// 分组内联创建结束后恢复到原主机表单，分组弹层不取得或复制主机草稿所有权。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct GroupEditorReturn {
    editor_kind: ConnectionsEditorKind,
}

/// 通过面板按钮发起的连接动作；完成主机存在性、协议与目标校验后直接交给 Root。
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

/// 仅保存安全、稳定的设备枚举反馈类别，不把底层错误路径透传到面板。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SerialPortScanIssue {
    ServiceUnavailable,
    Cancelled,
    EnumerationFailed,
}

/// 主机删除确认绑定原 revision，列表刷新或外部编辑后不会误删另一版本。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingHostDeletion {
    pub(super) host_id: HostId,
    pub(super) revision: kerminal_domain::preferences::ConfigRevision,
    pub(super) error: Option<String>,
}

/// 分组删除确认保留原 groups.toml revision；默认同时删除组内主机，用户也可在确认卡中切换为仅删除分组。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingGroupDeletion {
    pub(super) group_id: String,
    pub(super) revision: kerminal_domain::preferences::ConfigRevision,
    pub(super) delete_hosts: bool,
    pub(super) error: Option<String>,
}

/// 当左栏刚创建/移动对象或面板正在刷新时触发删除，待最新目录回执到达后再打开确认卡，
/// 避免用过期缓存误报“对象不存在”或展示错误主机数量。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
enum PendingDeleteLookup {
    Host(HostId),
    Group(String),
}

/// 未知分组写入只允许读回并由用户确认后再发起新的保存，不把刷新伪装成提交成功。
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum GroupSaveReconciliation {
    NeedsReadback,
    AwaitingUserDecision,
}

/// 只有成功读回才从“待核对”转入等待用户判断；任何读失败都维持写入封锁。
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

/// 只在编辑器仍显示读回结果时解除未知写入门禁，不把确认动作当作保存回执。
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

/// 未知主机保存只保留非明文候选与旧 revision；凭据动作保留槽位语义，不复制秘密。
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
struct PendingHostSaveRecovery {
    host_id: HostId,
    candidate: HostDraft,
    baseline_revision: Option<ConfigRevision>,
    credential_changes: Vec<(HostCredentialSlot, HostCredentialRecoveryAction)>,
    credential_cleanup: Option<HostSaveRecoveryToken>,
}

/// 读回只允许比较明确的替换/清除结果，未列出的凭据引用必须原样匹配候选。
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HostCredentialRecoveryAction {
    Replace,
    Clear,
}

/// 成功读回可能确认未提交、确认提交，或需要用户显式采用第三方/凭据状态。
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HostSaveReadbackDecision {
    ConfirmedUnsubmitted,
    ConfirmedCommitted,
    RequiresAdoption,
}

/// 入口替换门禁只由写入进行中或尚未核对的 typed recovery 驱动。
/// @author kongweiguang
fn host_editor_replacement_blocked(
    saving: bool,
    outcome_unknown: bool,
    recovery_present: bool,
) -> bool {
    saving || outcome_unknown || recovery_present
}

/// 重读按钮只在冲突有稳定目标且没有在途操作、确认弹层或未知结果时开放。
/// @author kongweiguang
fn conflict_editor_reload_enabled(has_conflict: bool, has_target: bool, busy: bool) -> bool {
    has_conflict && has_target && !busy
}

/// 重读确认或读回进行时锁定编辑操作，避免有效回执覆盖用户新输入。
/// @author kongweiguang
fn conflict_reload_blocks_editor_mutation(pending_confirmation: bool, in_progress: bool) -> bool {
    pending_confirmation || in_progress
}

/// 远程定向重读仅接受同一 HostId 和 generation 的当前请求，拒绝迟到读取回执。
/// @author kongweiguang
fn conflict_reload_response_matches(
    request_generation: u64,
    current_generation: u64,
    active_target: Option<&ConflictReloadTarget>,
    expected_target: &ConflictReloadTarget,
) -> bool {
    request_generation == current_generation && active_target == Some(expected_target)
}

/// 丢弃旧 HostId、旧代次或已解除的请求回执，避免迟到读取解锁另一份表单。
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

/// 只保存最新一次显式核对结果，包含缺失快照以区分新建尚未落盘和读取未完成。
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
struct HostSaveReadback {
    generation: u64,
    host_id: HostId,
    host: Option<ManagedHost>,
    decision: HostSaveReadbackDecision,
}

/// 供用户审阅的读回摘要只包含连接标识和非秘密配置字段。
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

/// 仅为当前显式核对代次生成只读摘要，避免渲染层接触候选秘密或凭据引用。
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

/// 将受控保存输入的动作转换为不含 SecretValue 的恢复意图。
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

/// 保存门禁按认证模式核对凭据动作；NoAuth 与 Agent 只需结构模式，不要求秘密输入。
/// 密码留空或私钥来源缺失仍必须拦截，避免创建无法认证的连接配置。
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

/// 保存前按本次凭据动作判断有效私钥来源；新粘贴材料尚无 Vault 引用，不能被旧引用检查误拒。
/// 显式清除已有正文时仍需文件或新正文，避免把待删除引用当成可用密钥。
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

/// 比较候选与同 HostId 的读回；replace ref 无法证明底层字节归属，因此转交显式采用。
/// baseline revision 未变或新建 ID 仍缺失时，安全地允许用户明确重试现有草稿。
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

/// 在恢复比较中只接受引用槽位与用户明确动作一致的变化，其它候选字段继续做全量相等比较。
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

/// 读回模型暂投影成同一草稿结构，使持久化结果与提交候选用一个明确相等契约比较。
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

/// 取某个凭据槽位的引用；秘密内容不进入恢复状态或相等比较。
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

/// 将已核对的引用写入候选副本；结构不匹配时拒绝声称读回完整匹配。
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

/// 将核对事实限定到当前草稿，避免用无关分组列表暗示未知提交结果。
/// 创建按仓储实际的大小写不敏感重名规则匹配；编辑按稳定 ID 匹配，结果仅是当前事实。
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

/// 连接面板只区分普通主机选择与分组编辑，主机目录始终由独立左侧导航维护。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum ConnectionsPresentation {
    #[default]
    HostSelection,
    GroupRename,
}

impl ConnectionsPresentation {
    /// 普通主机选择恢复默认展示态，不关闭分组编辑器，避免未提交名称随导航消失。
    ///
    /// @author kongweiguang
    fn show_host_selection(&mut self) {
        if *self != Self::GroupRename {
            *self = Self::HostSelection;
        }
    }

    /// 创建与重命名共用全宽分组编辑器；退出后回到普通展示态。
    ///
    /// @author kongweiguang
    fn show_group_editor(&mut self) {
        *self = Self::GroupRename;
    }

    /// 关闭分组编辑器统一恢复普通展示态；Root generation 决定是否返回原中心工作区。
    ///
    /// @author kongweiguang
    fn finish_group_editor(&mut self) {
        if *self == Self::GroupRename {
            *self = Self::HostSelection;
        }
    }

    /// 专用重命名状态不绘制左侧目录，让名称编辑使用完整工作区宽度。
    ///
    /// @author kongweiguang
    pub(super) fn shows_group_editor(self) -> bool {
        self == Self::GroupRename
    }
}

/// 连接预检把面板取消和应用关闭两种来源合并到同一个底层令牌。
pub(super) struct ConnectionRequestCancellation {
    state: Arc<Mutex<ConnectionRequestCancellationState>>,
}

/// 保留任务令牌，使面板切换目标时能取消已经进入 application executor 的请求。
struct ConnectionRequestCancellationState {
    cancelled: bool,
    operation_token: Option<CancellationToken>,
}

impl Clone for ConnectionRequestCancellation {
    /// 异步回调持有同一取消状态，目标切换后可以中止正在运行的远端握手。
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
        }
    }
}

impl ConnectionRequestCancellation {
    /// 新请求从未取消状态开始，避免不同主机或重试共享旧连接令牌。
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(ConnectionRequestCancellationState {
                cancelled: false,
                operation_token: None,
            })),
        }
    }

    /// 将面板请求令牌绑定为 executor 令牌的子项，同时保留两侧独立取消能力。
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

    /// 取消具体预检任务；若任务尚未启动，后续绑定也会得到已取消令牌。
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

    /// 检查面板或 executor 任一侧是否已取消该请求，以拒绝迟到结果。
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

/// 每次新目标或取消都会使旧结果失效，防止慢速 SSH 预检覆盖当前面板状态。
pub(super) struct ConnectionRequestEpoch {
    generation: u64,
    cancellation: ConnectionRequestCancellation,
}

impl ConnectionRequestEpoch {
    /// 初始状态没有在途任务，首个请求会创建独立 generation 和令牌。
    fn new() -> Self {
        Self {
            generation: 0,
            cancellation: ConnectionRequestCancellation::new(),
        }
    }

    /// 开始新请求前取消旧任务，并返回本次请求唯一的 generation/取消状态。
    fn begin(&mut self) -> (u64, ConnectionRequestCancellation) {
        self.cancellation.cancel();
        self.generation = self.generation.wrapping_add(1);
        self.cancellation = ConnectionRequestCancellation::new();
        (self.generation, self.cancellation.clone())
    }

    /// 使当前任务失效；即使其 future 尚未开始，后续也不会把旧结果交回面板。
    pub(super) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cancellation.cancel();
    }

    /// 仅接受同一请求世代且两侧均未取消的完成结果。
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

/// 探测、用户确认和仓储回执共用一次请求身份，不持有编辑器或凭据。
#[derive(Clone)]
struct ProbeAttempt {
    generation: u64,
    cancellation: ConnectionRequestCancellation,
    editor_host_input: EntityId,
}

impl ProbeAttempt {
    /// 世代识别输入修改和取消，地址控件身份另外区分重开或切换协议后的编辑器。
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

/// 外部凭据提示卡内的独立消息，避免 root prompt-only 只绘制确认层时普通面板 status 被遮住。
/// 错误与进行中文案共用同一字段但区分样式，提交结束后只由本次提示世代清理。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ExternalPromptMessage {
    pub(super) text: SharedString,
    pub(super) is_error: bool,
}

/// 主机目录和分组快照通过 application 读取；UI 状态只含可安全展示的类型数据。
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
    /// 标记是否已至少完成一次有效目录快照读取，用于区分冷启动空缓存与真实删空后的目录。
    catalog_loaded: bool,
    /// 本地主机的分组归属投影，用于删除分组确认时准确统计组内全部主机数量。
    pub(super) extra_group_memberships: Vec<String>,
    /// 插件主机标识与分组归属投影，用于统计组内主机数及删除后清理 Root 过期选中态。
    pub(super) plugin_host_memberships: Vec<(HostId, Option<String>)>,
    pub(super) groups: Vec<HostGroup>,
    pub(super) group_revision: Option<kerminal_domain::preferences::ConfigRevision>,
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
    /// 仅 Files 选择器发起的 SFTP 新建流程可在明确保存回执后回投工作台。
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
    /// 活动选择必须在被普通连接替换时回报，不能遗留 Root 队列中的悬挂项。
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
    /// Root prompt-only 仅渲染确认层，凭据失败/进度必须随卡片自己的专用字段发布。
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
    editor_group_revision: Option<kerminal_domain::preferences::ConfigRevision>,
    /// 最近一次由用户显式选定的主机分组；新建主机表单只把它当默认值，不写配置、不标记脏状态。
    last_selected_group: Option<String>,
    host_file_picker_gate: RequestGate,
    pending_host_file_picker: Option<(u64, HostFilePickerTarget)>,
}

impl EventEmitter<ConnectionsEvent> for ConnectionsPanel {}

impl ConnectionsPanel {
    /// 注入主机用例和应用 runtime；中央只承载编辑器与本地主机操作，不重复绘制目录。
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

    /// 由桌面组合根注入可选导入服务；缺省保持主机目录可用且不执行导入。
    /// @author kongweiguang
    pub fn set_ssh_config_import_service(&mut self, service: Arc<dyn SshConfigImportService>) {
        self.ssh_config_import_service = Some(service);
    }

    /// 只根据导入回执推进目录代次，结果未知时冻结后续导入并保留当前目录。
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

    /// 用户明确按原主机 ID 完成读回后才解除未知写入门禁，后续导入仍需重新扫描并手动提交。
    /// @author kongweiguang
    pub(super) fn ssh_config_import_reconciled(&mut self, cx: &mut Context<Self>) {
        self.ssh_config_import_unknown = false;
        self.reload(cx);
    }

    /// 刷新面板仍持有的编辑输入占位，不重建实体以免语言切换丢失焦点或草稿。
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

    /// 保存 desktop 注入的共享 watcher；订阅延迟至首次绘制，避免测试和非托管面板重复监听。
    pub fn with_configuration_changes(mut self, service: ConfigurationChangeService) -> Self {
        self.configuration_changes = Some(service);
        self
    }

    /// 持久本地主机与临时终端使用不同存储语义；这里只注入既有 Profile 用例并异步加载列表。
    /// @author kongweiguang
    pub fn with_profiles(mut self, profiles: ProfileService, cx: &mut Context<Self>) -> Self {
        self.local_hosts.set_service(profiles);
        self.reload_local_hosts(cx);
        self
    }

    /// 注入只读串口目录用例；面板本身不依赖平台驱动或枚举 crate。
    /// @author kongweiguang
    pub fn with_serial_port_service(mut self, service: Arc<SerialPortService>) -> Self {
        self.serial_port_service = Some(service);
        self
    }

    /// 注入未保存连接探测用例；缺少服务时不绘制无效的测试按钮。
    /// @author kongweiguang
    pub fn with_connection_probe_service(mut self, service: Arc<ConnectionProbeService>) -> Self {
        self.probe_service = Some(service);
        self
    }

    /// 探测与真实握手共用同一信任仓储，只有能写入并严格回读时才提供首次信任。
    /// @author kongweiguang
    pub fn with_known_hosts(mut self, repository: Arc<dyn KnownHostsRepository>) -> Self {
        self.known_hosts = Some(repository);
        self
    }

    /// 生产连接通过同一主机目录的运行提供方；未注入的隔离测试沿用原预检流程。
    pub fn with_plugin_hosts(mut self, service: PluginHostService) -> Self {
        self.plugin_hosts = Some(service);
        self
    }

    /// 供 Root 选择是否把同一面板实体投影为编辑弹层内容。
    /// @author kongweiguang
    pub fn editor_open(&self) -> bool {
        self.editor.is_some()
            || self.local_hosts.editor.is_some()
            || self.local_hosts.editor_load_intent.is_some()
            || self.plugin_forms.is_open()
    }

    /// 文件选择器发起的创建会在确认保存后继续原选择流程，按钮文案必须体现这一步。
    /// @author kongweiguang
    pub(super) fn is_sftp_host_creation_flow(&self) -> bool {
        self.sftp_host_creation_flow_id.is_some()
    }

    /// 外层 Root 焦点陷阱在嵌套确认或分组弹层打开期间应暂停，焦点由最上层表单拥有。
    /// @author kongweiguang
    pub fn nested_editor_open(&self) -> bool {
        self.pending_editor_discard || self.presentation.shows_group_editor()
    }

    /// 返回当前编辑器是否绑定已保存身份；复制和新建仍可切换协议，避免 UI 与提交策略分叉。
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

    /// 发起带 generation 的原生文件选择请求；Root 只处理当前活动编辑器声明的目标。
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

    /// 仅接受仍绑定当前表单、协议和目标字段的原生选择回执；取消不会清空既有输入。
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

    /// Root 在对话框失败时先询问当前 generation，过期错误不能覆盖新表单状态。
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

    /// 供 Root 的取消/错误回执检查使用；generation、目标和活动表单必须全部一致。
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

    /// 校验 picker 意图与可见编辑器协议相符，异步完成不能写入已切换到的另一表单。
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

    /// 关闭、替换或切换编辑器时使 native dialog 的迟到结果立即失效。
    /// @author kongweiguang
    pub(super) fn invalidate_host_file_picker(&mut self) {
        self.host_file_picker_gate.cancel();
        self.pending_host_file_picker = None;
    }

    /// 仅聚焦当前分区实际可编辑的字段；无可输入项时留在分区容器，避免焦点落入隐藏表单。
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

    /// 确认层夺取焦点前保留当前分区内的实际控件，连续关闭请求不能把确认层当成返回目标。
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

    /// Root 的 Escape/遮罩关闭请求复用面板自己的脏草稿保护，不直接丢弃表单。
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

    /// 退出检查跨越当前可见表单，避免切换到另一协议后遗留的脏草稿或未知写入被窗口关闭丢弃。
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

    /// 复用平台 launcher 的只读状态服务，面板只观察状态而不控制客户端或临时文件所有权。
    pub fn with_rdp_launch_status_service(
        mut self,
        service: Arc<dyn RdpLaunchStatusService>,
    ) -> Self {
        self.rdp_status_service = Some(service);
        self
    }

    /// 注入共享外部启动用例；密码提示只写入本次进程内目标，不进入 vault 或 host 文件。
    pub fn with_external_launch_service(mut self, service: ExternalLaunchService) -> Self {
        self.external_launch = Some(service);
        self
    }

    /// 首次绘制或由 Root 组装后订阅共享配置事件，借用面板取消令牌管理监听任务生命周期。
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

    /// 更新外部恢复门禁；主机文件变更时保留脏草稿并重读干净快照。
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

    /// 通道溢出时按共享仓储恢复态刷新完整主机快照，不猜测丢失的路径集合。
    fn apply_configuration_rescan(
        &mut self,
        recovery: ConfigurationRecoveryState,
        cx: &mut Context<Self>,
    ) {
        self.recovery = recovery;
        self.refresh_for_external_change(cx);
        self.reload_local_hosts(cx);
    }

    /// 外部改动保留脏输入和旧 revision，让下一次保存经 CAS 返回明确冲突。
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

    /// 向运维栏查询当前选择，返回副本以免外部保存可变借用或推断工作区当前 Tab。
    pub fn selected_host_id(&self) -> Option<HostId> {
        self.selected_host.clone()
    }

    /// 订阅当前启动身份；状态写入 Root 全局反馈，取消 watcher 不关闭外部客户端或清理其文件。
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

    /// 外部快照仅重建干净表单并保留元信息区手动开关；脏表单保留旧 revision 交由 CAS 决定冲突。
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

    /// 仅把当前带外部冲突标记且仍有稳定身份的编辑表单作为重读目标。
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

    /// 重读入口在任何保存、探测、恢复、删除或配置事务中关闭，避免竞争写入和目标切换。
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

    /// 脏表单先进入既有 discard 确认；确认后按稳定 ID 重读，失败则保留原 Entity 和秘密。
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

    /// 远程读回期间只保留请求身份；表单替换必须等相同 HostId 的有效回执。
    /// @author kongweiguang
    pub(super) fn conflicted_host_editor_reload_in_progress(&self) -> bool {
        self.conflict_reload_in_progress.is_some()
    }

    /// 清除确认/读取意图并推进代次；关闭编辑器后旧回执不能重开或替换新目标。
    /// @author kongweiguang
    fn invalidate_conflicted_host_reload(&mut self) {
        self.conflict_reload_gate.cancel();
        self.pending_conflict_reload_after_discard = None;
        self.conflict_reload_in_progress = None;
    }

    /// 仅在用户确认丢弃或当前表单干净后读取远程 HostId，错误时不改动旧编辑器。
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

    /// 只有同 HostId/generation 的成功读取替换远程表单；NotFound 与错误保留草稿供处理。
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

    /// Local 冲突读取复用 ProfileService 的 stable-ID 编辑加载路径，不提前丢弃原 Entity。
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

    /// 重读主机与分组完整快照；任一配置错误会显示恢复提示而不呈现部分成功列表。
    /// @author kongweiguang
    pub(crate) fn reload(&mut self, cx: &mut Context<Self>) {
        self.reload_with_group_save_review(false, cx);
    }

    /// 供多窗口广播调用：在未处于保存或编辑表单态时刷新主机与分组目录，防止跨窗口 CAS revision 冲突。
    ///
    /// @author kongweiguang
    pub(crate) fn sync_from_peer_window(&mut self, cx: &mut Context<Self>) {
        if !self.saving && !self.editor_open() && !self.presentation.shows_group_editor() {
            self.reload(cx);
        }
    }

    /// 主机与分组共享一份读代次；已确认主机保存会使此前启动的读取失效并触发同意图重读。
    /// 仅明确发起的分组核对回执可推进未知分组保存状态，过期读取不承担确认语义。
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
                        .into_iter()
                        .filter_map(|host| host.group_id)
                        .collect::<Vec<_>>();
                    let plugin_host_memberships = catalog
                        .plugin_hosts
                        .into_iter()
                        .map(|host| (host.id, host.group_id))
                        .collect::<Vec<_>>();
                    Ok((
                        catalog.hosts,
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
                            // 若已有新的重读排队（reload_pending），说明本次回执仍是请求前的旧快照，
                            // 必须等到最新一轮读取落定后再解析待删目标，避免用旧缓存误报“已不存在”。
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

    /// 丢弃失效读取并立即重读；显式分组核对标记随重试保留，旧回执不参与核对推进。
    ///
    /// @author kongweiguang
    fn restart_stale_host_snapshot_read(
        &mut self,
        explicitly_requested_review: bool,
        cx: &mut Context<Self>,
    ) {
        self.loading = false;
        // 这轮强制重读已覆盖在途期间排队的普通刷新请求，避免旧代次回执再启动第三轮。
        self.reload_pending = false;
        self.reload_with_group_save_review(explicitly_requested_review, cx);
    }

    /// 普通主机选择会接管连接通道，因此先通知传输选择队列取消，避免后续请求覆盖新连接。
    ///
    /// @author kongweiguang
    pub(super) fn select_host(&mut self, host_id: HostId, cx: &mut Context<Self>) {
        self.cancel_connection_request(cx);
        self.status = None;
        self.selected_host = Some(host_id.clone());
        cx.emit(ConnectionsEvent::HostSelected { host_id });
        cx.notify();
    }

    /// 新连接独占新的请求世代，旧请求即使稍后返回也不能发布连接结果。
    fn begin_connection_request(&mut self) -> (u64, ConnectionRequestCancellation) {
        self.connection_request.begin()
    }

    /// 选择、取消或替换目标时报告文件选择的取消，确保另一侧等待的意图能继续处理。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_connection_request(&mut self, cx: &mut Context<Self>) {
        self.cancel_connection_request_with_reason(true, cx);
    }

    /// 区分用户取消与其他连接抢占，防止文件队列重新覆盖刚发起的终端连接。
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

    /// 文件选择不改写侧栏选中主机，主机存在性与协议校验通过后直接交给 Root。
    ///
    /// SFTP 单元关闭后即便旧行仍留在列表中，也不能再读取远端目录；SSH 主机还依赖 SSH
    /// 连接能力，必须一并核对冻结启用视图。拒绝统一走原回执出口并刷新目录，避免把
    /// 失效主机行当成可继续排队的目标。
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

    /// 被门禁拒绝的选择只回投失败并刷新主机目录；不写入 `sftp_selection_request_id`，
    /// 因此 Root 队列会立即推进，后续连接意图不会被一个从未真正开始的预检占住。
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

    /// 取消指定选择只结束同一请求身份，迟到结果不会再进入工作台。
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_sftp_selection(&mut self, request_id: &str, cx: &mut Context<Self>) {
        if self.sftp_selection_request_id.as_deref() != Some(request_id) {
            return;
        }
        self.cancel_connection_request_with_reason(false, cx);
        cx.notify();
    }

    /// 由独立主机导航请求连接时复用当前协议映射与主机校验流程。
    pub fn request_connect_host(&mut self, host_id: &HostId, cx: &mut Context<Self>) {
        self.select_host(host_id.clone(), cx);
        self.connect_selected(false, cx);
    }

    /// Root 已核对提供方意图时只执行原连接流程，避免再次分派导致递归。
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

    /// 保留侧栏容器请求的独立身份交给 Root；主机存在性与 SSH 协议在此同步校验。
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
        // 同步发出后不再有后续预检回执；保留意图让 Root 仍按原 ID 绑定成功/失败结果。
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

    /// 组合根只需知道原请求是否仍有效；取消或失败后立即释放续接意图。
    /// @author kongweiguang
    pub(crate) fn sidebar_container_intent_is_current(&self, intent_id: &str) -> bool {
        self.sidebar_container_intent.as_deref() == Some(intent_id)
    }

    /// 错误只回投原侧栏请求；普通连接或后来请求不能借用旧失败，也不向 Root 暴露私有诊断。
    /// @author kongweiguang
    pub(crate) fn sidebar_container_failure(&self, intent_id: &str) -> Option<&str> {
        self.sidebar_container_failure
            .as_ref()
            .filter(|(id, _)| id == intent_id)
            .map(|(_, message)| message.as_str())
    }

    /// 使用菜单打开时捕获的协议校验当前面板快照，防止异步重载后同一 HostId 被解释为另一协议。
    /// 匹配后同步复用既有连接流程；目标缺失或协议变化时不修改选择，也不触发连接。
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

    /// 临时切换客户端只影响这次请求，并继续经过主机提供方和协议启用校验。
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

    /// 由独立主机导航请求 SFTP 时复用现有协议与主机校验，且不从活动终端推断目标。
    pub fn request_open_sftp_host(&mut self, host_id: &HostId, cx: &mut Context<Self>) {
        self.select_host(host_id.clone(), cx);
        self.connect_selected(true, cx);
    }

    /// 创建 transfer tab 仍使用同一连接校验，只有最终消费端不同于右栏文件面板。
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

    /// 从左栏事件选择主机，并让运维目标继续接收显式选择的 HostId。
    /// 提交在途的删除事务不能因普通选择而被清掉待确认上下文。
    /// @author kongweiguang
    fn select_saved_host(&mut self, host_id: &HostId, cx: &mut Context<Self>) {
        if !self.configuration_mutation_busy {
            self.pending_host_deletion = None;
            self.pending_group_deletion = None;
        }
        self.presentation.show_host_selection();
        self.select_host(host_id.clone(), cx);
    }

    /// 左栏编辑动作复用当前列表快照与同一 revision CAS 表单。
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

    /// 复制只复用可公开编辑字段；表单立即断开源 aggregate 和所有 vault 引用。
    /// @author kongweiguang
    pub fn duplicate_saved_host(
        &mut self,
        host_id: &HostId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.duplicate_saved_host_with_protocol(host_id, None, window, cx);
    }

    /// SFTP 可显式派生 SSH 新草稿，复用地址/分组等字段但不继承源凭据或覆盖源主机。
    /// @author kongweiguang
    pub fn duplicate_saved_host_as_ssh(
        &mut self,
        host_id: &HostId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.duplicate_saved_host_with_protocol(host_id, Some(RemoteProtocol::Ssh), window, cx);
    }

    /// 两类复制共享草稿替换、只读与存在性门禁；协议转换在构造干净基线前完成。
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
        // 复制会创建一个待保存的新主机，目标协议同样不能绕过新建门禁；即使原主机仍在，
        // 禁用协议下的副本也无法连接，因此拒绝打开编辑器而不复制凭据材料。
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

    /// 从具体行或分组入口创建主机：命中分组（含未分组）作为干净草稿初值，不是持久化副作用。
    /// 替换被拒绝时保留原表单，不预选也不改写用户的草稿分组。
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
        // 从具体行新建等同于用户显式选定该目标，后续“添加主机”沿用同一默认值。
        self.last_selected_group = group_id.map(str::to_owned);
        cx.notify();
    }

    /// 是否已至少完成一次有效目录快照加载；Root 仅在目录就绪后同步清理过期选中态。
    ///
    /// @author kongweiguang
    pub(crate) fn catalog_loaded(&self) -> bool {
        self.catalog_loaded
    }

    /// 判断当前已加载目录快照中是否仍存在指定远端主机，用于删除后及时清理 Root 过期选中态。
    ///
    /// @author kongweiguang
    pub(crate) fn contains_remote_host(&self, host_id: &HostId) -> bool {
        self.rows.iter().any(|host| &host.id == host_id)
    }

    /// 判断当前已加载目录快照中是否仍存在指定插件主机，用于分组级联删除后清理 Root 过期选中态。
    ///
    /// @author kongweiguang
    pub(crate) fn contains_plugin_host(&self, host_id: &HostId) -> bool {
        self.plugin_host_memberships
            .iter()
            .any(|(id, _)| id == host_id)
    }

    /// 删除确认打开前的共用门禁：防止只读恢复、提交在途、异步核对或叠开第二个删除确认。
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

    /// 目录异步刷新完成后继续打开挂起的删除确认；若最新快照中仍不存在该目标，再给出明确提示。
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

    /// 绑定主机删除确认到列表中的 revision；若当前正在刷新或目标刚变更尚未进入缓存，
    /// 先完成一次最新目录读取再打开确认卡，且不取消其它主机的在途连接请求。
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

    /// 面板是否停在一个尚未提交的删除确认上。
    /// Root 用它判断 Escape 的归属，避免按键穿透到终端或全局快捷键。
    ///
    /// @author kongweiguang
    pub(crate) fn has_pending_deletion_confirmation(&self) -> bool {
        self.pending_host_deletion.is_some()
            || self.pending_group_deletion.is_some()
            || self.local_hosts.pending_delete.is_some()
    }

    /// 面板是否存在任意已打开或异步核对中的删除流程；作为全部互斥门禁、退出阻断与导入阻断的单一定义源。
    ///
    /// @author kongweiguang
    pub(crate) fn has_active_or_pending_deletion(&self) -> bool {
        self.has_pending_deletion_confirmation()
            || self.pending_delete_lookup.is_some()
            || self.local_hosts.delete_checking
    }

    /// 取消最上层的删除确认；写入门禁、未知回执和只读恢复仍由各取消入口裁决。
    /// Root 模态 Escape、面板 Escape 与遮罩点击统一复用此入口，避免多处取消反馈漂移。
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

    /// 重载成功后核对待删目标是否仍在最新快照里；目标消失时必须走既有取消路径清 pending
    /// 和 Root return surface，避免 active=true 但确认层为空。写入在途时保留确认，
    /// 由回执收尾，同时给出可见原因。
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

    /// 撤销尚未提交的删除确认；无后台删除任务时不会触碰持久数据。
    /// @author kongweiguang
    pub fn cancel_host_deletion(&mut self, cx: &mut Context<Self>) {
        if !self.configuration_mutation_busy {
            self.pending_host_deletion = None;
            cx.emit(ConnectionsEvent::HostDeletionDismissed);
            cx.notify();
        }
    }

    /// 用户确认后只提交一次原 revision 删除，后续密文清理由 application 安全检查。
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

    /// 统计分组内全部主机数量（远端、本地与插件主机），确保删除确认展示真实影响范围。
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

    /// 切换分组删除是否连同组内主机一并删除；提交进行中禁止更改语义。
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

    /// 分组删除确认捕获当前文件 revision；默认勾选级联删除组内主机，并允许用户切换为仅删分组。
    /// 若面板正在刷新或分组刚创建尚未进入缓存，先等待最新快照再打开确认卡，避免误报“分组已不存在”。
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

    /// 取消分组删除弹层时保留原组和主机归属，不执行配置写入。
    /// @author kongweiguang
    pub fn cancel_group_deletion(&mut self, cx: &mut Context<Self>) {
        if !self.configuration_mutation_busy {
            self.pending_group_deletion = None;
            cx.notify();
        }
    }

    /// 按确认卡选定策略在单次原子配置事务中删除分组：默认连同组内主机一并删除并清理无引用凭据，
    /// 取消勾选时仅删除分组并将组内主机归入未分组。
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

    /// 左栏的新建入口复用完整宽度编辑器；配置写入仍由已有 save_group/CAS 按钮执行。
    /// @author kongweiguang
    pub fn begin_create_group(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.begin_create_group_internal(false, window, cx)
    }

    /// 主机编辑器内创建分组仅暂借 presentation，原主机 Entity 和草稿始终留在 panel 中。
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

    /// 统一普通入口与编辑器内入口的配置/删除/未知结果门禁，调用方只能选择是否保留主机表单。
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
            // 未知事务期间重入只恢复原草稿与核对界面，不替换名字或自动重放。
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

    /// 显式核对只读回当前分组快照；读回完成后仍需用户另行决定是否提交新请求。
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

    /// 用户看过成功读回的配置后才解除重试封锁；这里只准许新点击，不自动重放旧事务。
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

    /// 验证分组稳定 ID 后进入全宽重命名编辑；共享草稿只在取消或保存回执时结束。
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

    /// 紧凑抽屉收起并归还前置焦点后，重新把焦点落回分组名称输入框，保证键盘输入立即可用。
    ///
    /// @author kongweiguang
    pub(crate) fn focus_group_name_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.presentation.shows_group_editor() {
            self.group_name_input
                .update(cx, |input, cx| input.focus(window, cx));
        }
    }

    /// 取消创建/重命名均不写配置；未知提交时保留草稿供用户离开后重新核对。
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

    /// 关闭内联分组层后把焦点交回原表单的分组选项，避免焦点落到已卸载的分组输入。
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

    /// 删除回执区分已删除配置和凭据清理状态；未知提交刷新读取但不会自动重试。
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

    /// 事务回执只更新分组快照和未分组提示；结果未知时由上层读取恢复，不补发事务。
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
                self.pending_group_deletion = None;
                self.groups = receipt.groups.groups;
                self.group_revision = receipt.groups.revision;
                self.status_after_reload = Some(message.clone());
                self.reload(cx);
                self.reload_local_hosts(cx);
                cx.emit(ConnectionsEvent::GroupDeletionFinished { message });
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
                self.pending_group_deletion = None;
                self.status_after_reload = Some(message.clone());
                self.external_conflict = false;
                self.reload(cx);
                self.reload_local_hosts(cx);
                cx.emit(ConnectionsEvent::GroupDeletionFinished { message });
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

    /// 级联删除分组及组内主机的回执处理；区分已删除数量与凭据延迟清理，未知结果只刷新不重试。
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
                self.status_after_reload = Some(message.clone());
                self.reload(cx);
                self.reload_local_hosts(cx);
                cx.emit(ConnectionsEvent::GroupDeletionFinished { message });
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
                self.pending_group_deletion = None;
                self.status_after_reload = Some(message.clone());
                self.external_conflict = false;
                self.reload(cx);
                self.reload_local_hosts(cx);
                cx.emit(ConnectionsEvent::GroupDeletionFinished { message });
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

    /// 主机默认目录只用于新工作区，禁用的 SFTP 在预检前拒绝；现存面板位置不在此重置。
    ///
    /// @author kongweiguang
    pub(super) fn connect_selected(&mut self, sftp: bool, cx: &mut Context<Self>) {
        self.connect_selected_with_destination(sftp, false, None, None, cx);
    }

    /// 保留现有协议和连接准备，仅将 SSH 新传输意图记入待连接动作而非共享右栏面板。
    ///
    /// @author kongweiguang
    fn connect_selected_for_transfer_tab(&mut self, cx: &mut Context<Self>) {
        self.connect_selected_with_destination(true, true, None, None, cx);
    }

    /// 先由注册提供方核对主机，再交给原连接预检；取消和目标切换使迟到结果失效。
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

    /// 复用旧入口时不覆盖已保存模式，供内置协议和既有调用保持相同行为。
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

    /// 保留原协议、SFTP 与容器意图；客户端覆盖只属于当前明确请求。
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
                // 面板内直接启动 RDP 不经过 Root 的 ConnectRequested 门禁；这里必须在创建
                // 请求与平台进程前复查启用视图，禁用时只复用现有状态反馈。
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

    /// 创建一个纯表单草稿；已有凭据只显示关联状态，不从加密 vault 回填。
    /// 返回是否真正打开新草稿，供调用方在替换被拒绝时保留原表单状态。
    /// 默认协议取第一个启用项，避免新建表单展示被禁用的协议；全部禁用时不打开表单。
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

    /// 复用通用表单构造，只允许明确的 picker 入口覆盖新主机协议默认值。
    /// 显式协议同样受启用视图约束，禁用时不打开表单并保留原编辑器状态。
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
        // 下拉默认回填上次显式选定的分组，让连续添加减少一次选择；未分组仍是最外层呈现，
        // 预选只写入表单初值并重置基线，不改变配置，也不会让新表单一开始就是脏状态。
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

    /// 为 Root 左栏底部的真实新增入口打开同一连接编辑器，避免暴露或复制草稿构造逻辑。
    /// @author kongweiguang
    pub fn begin_create_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.create_host(window, cx);
    }

    /// 从共享文件选择器创建 SFTP 主机；拒绝覆盖现有草稿并携带一次性 Root 回投身份。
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

    /// 放弃专用创建草稿时通知 Root 撤销回投资格，迟到成功只能保留已保存主机。
    ///
    /// @author kongweiguang
    fn cancel_sftp_host_creation_intent(&mut self, cx: &mut Context<Self>) {
        if let Some(request_id) = self.sftp_host_creation_flow_id.take() {
            cx.emit(ConnectionsEvent::SftpHostCreationCancelled { request_id });
        }
    }

    /// 未知保存与冲突重读期间拒绝替换编辑目标，保持原表单和恢复请求身份稳定。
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

    /// 冲突重读确认或读回期间拒绝保存、探测及目标切换，防止有效回执覆盖当前操作。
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

    /// 取消编辑时先清空输入框中的短生命周期秘密，再丢弃尚未保存的草稿。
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

    /// 优先继续显式冲突重读，其次才处理本地导航或整体关闭；普通丢弃只在确认后清秘密。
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

    /// 继续编辑恢复仍挂载在当前分区的原焦点；目标失效时使用当前分区字段而非隐藏名称。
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

    /// 结束统一表单时使冲突重读失效并清理所有协议草稿与发现任务，避免迟到快照复活表单。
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

    /// 编辑指定主机的当前 revision 快照；保存时仓储以该 revision 执行 CAS。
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

    /// 取消旧的主机凭据解密回填任务并推进代次，避免迟到回执写入新打开的表单。
    /// @author kongweiguang
    fn cancel_editor_credentials_load(&mut self) {
        self.editor_credentials_generation = self.editor_credentials_generation.wrapping_add(1);
        self.editor_credentials_cancellation.cancel();
    }

    /// 编辑已有主机时通过应用执行器异步解密已保存的密码与私钥正文并回填到对应输入框。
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

    /// 取消旧的设备快照请求并使它的迟到结果失效。
    /// @author kongweiguang
    fn cancel_serial_port_scan(&mut self) {
        self.serial_port_scan_generation = self.serial_port_scan_generation.wrapping_add(1);
        self.serial_port_scan_cancellation.cancel();
        self.serial_ports_loading = false;
    }

    /// 刷新只替换成功快照；扫描期间或失败时保留旧候选和手工路径，避免列表闪空。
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

    /// 只选择当前枚举快照中的名称；设备路径输入仍允许直接编辑。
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

    /// 仅用当前未保存草稿执行短生命周期 probe，不创建主机记录、会话 Tab 或 vault 写入。
    /// @author kongweiguang
    pub(super) fn test_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.refuse_conflict_reload_mutation(cx) {
            return;
        }
        self.run_connection_probe(false, window, cx);
    }

    /// 用户取消是中性终态，撤销当前世代并保留表单，迟到结果不能冒充成功或失败。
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

    /// 以当前草稿启动一次探测，首次信任后的探测仍执行严格握手，但不会再次征求信任。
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

    /// 展示本次握手返回的端点和指纹。变化密钥只能查看拒绝原因，首次未知密钥才可写入。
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

    /// 确认后在共享执行器写入并回读原公钥，只有仍指向同一草稿的成功回执可触发一次重试。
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

    /// 输入或目标变化时取消旧 probe，并清除它或旧校验对应的草稿反馈。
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

    /// 把稳定公开的输入错误放回对应控件；未知错误仍留在状态区，不做猜测。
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

    /// 按字段错误挂载的同一 ScrollAnchor 先滚动到可见坐标，再聚焦对应控件。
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

    /// 提交只接受一次在途事务，包含键盘重复触发；凭据和 CAS 仍由 application 编排。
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
        // 保存前再次核对冻结启用视图：表单打开后协议可能被外部禁用，不能在提交时才暴露
        // 一个永远无法连接的配置，也不能提前分配新主机 ID 或触碰凭据。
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

    /// 只有已知 host CAS 成功后才关闭表单；先使旧目录读取失效并注入回执主机，避免自动回投读到旧行。
    /// Conflict 保留用户字段供刷新后重新应用。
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
                    kerminal_application::connections::management::CredentialCleanupStatus::Complete => crate::locale::text("主机和凭据已保存。", "Host and credentials saved.").to_string(),
                    kerminal_application::connections::management::CredentialCleanupStatus::Deferred { remaining } => crate::locale::text(format!("主机已保存；{} 个旧凭据待安全清理。", remaining), format!("Host saved; {} old credentials still need secure cleanup.", remaining)).to_string(),
                };
                // 用已确认的保存回执短暂补齐当前行，供 Root 在重读完成前安全启动同一 HostId 预检。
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

    /// 只按本次保存捕获的 HostId 定向读回；普通列表刷新和旧回执都不能解除未知结果门禁。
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

    /// 渲染层只读核对进度，不访问或复制恢复快照。
    /// @author kongweiguang
    pub(super) fn unknown_host_save_review_in_progress(&self) -> bool {
        self.save_outcome_unknown && self.host_save_readback_in_progress
    }

    /// 只有本次恢复代次读到且仍绑定同一 HostId 的冲突快照才允许显式采用。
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

    /// 只向渲染层提供当前恢复快照的非秘密摘要，且只允许审阅需要用户采用的读回。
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

    /// 用户明确采用当前读回快照后才丢弃旧草稿与秘密；缺失快照代表该 HostId 已不存在。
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

    /// Vault 清理回执绑定同一次定向读回；清理失败继续保留 token 和未知门禁供显式重试。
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

    /// 丢弃迟到回执；只有仍处于同一未知保存和显式读回代次的结果可以影响恢复状态。
    /// 先让应用层保护已引用凭据并清理本次孤立引用，完成后才允许重试、确认提交或采用快照。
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

    /// 创建分组由 application 写入整份 groups.toml 并按 revision CAS，UI 不写配置文件。
    /// 返回结果只有在该编辑器仍可见且草稿未变时才结束视图；隐藏旧编辑器不得继续提交。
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
                                        // 表单内新建分组就是用户显式指定的目标，后续新建主机默认沿用它。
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

    /// 只让活跃编辑器中 ID 与名称均匹配的成功回执关闭视图；创建也不能仅凭 None ID 结束。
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

    /// 协议草稿替换输入实体后立即交接焦点，避免按键仍派发给已卸载字段；重复选择保留焦点。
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

    /// 跨编辑器类型时恢复草稿焦点和滚动起点；模板列表沿用配置目录的刷新机制。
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

    /// 切出 Local 保留默认目标意图，并将焦点交给远程可见字段；重复协议点击不打断浏览。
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

    /// 分区真实切换后同步滚动与可见焦点，保证 Esc、Tab 继续从当前表单派发；重复选择不变。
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

    /// 认证字段卸载前交接到新模式的可见来源；Agent 没有秘密字段时保留表单按键路径。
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

    /// 用户显式切换分组时只改变草稿归属，不立即写文件或覆盖另一个配置 revision。
    /// 同时记住这次选择：下次新建主机时用它做下拉默认值，未分组（None）同样被记住。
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

    /// 新跳板输入同样订阅测试失效；只有显式保存才经 CAS 发布路由及凭据作用域。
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

    /// 删除跳板后释放秘密并聚焦相邻路由，避免保留已卸载字段焦点或跳回列表首项。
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

    /// 顺序调整移动原实体及其凭据，不克隆秘密；焦点跟随被移动项，旧测试随路由变化失效。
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

    /// 测试不锁住整张表单；修改输入会取消旧测试，仅持久化和恢复事务需要禁用编辑。
    /// @author kongweiguang
    pub(super) fn host_editor_fields_disabled(&self) -> bool {
        self.recovery.mode == ConfigurationMode::ReadOnlyRecovery
            || self.saving
            || self.conflicted_host_editor_reload_in_progress()
            || self.save_outcome_unknown
    }

    /// 把已验证的目标事件交给 Root，并随传输目标保留其 HostId；SFTP 工作台和传输标签共用首轮
    /// 预检前分配的请求 ID，本地起点仍只作为初始建议，不改现存目录或隐式终端目标。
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
    /// 两种 SFTP 去向都在交给 Root 前发布稳定 ID，后续流程不得新建请求身份。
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
    /// 关闭面板时取消观察、远端请求并使迟到的用户名续接结果失效。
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

/// 将只读 RDP 运行态翻译成准确提示；系统委派完成不表示外部客户端已启动或登录。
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

/// 把已脱敏的服务端方法名转换为可读说明，并保留原始 protocol token 便于核对服务器配置。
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

/// 只翻译受控错误文案，让用户从连接详情恢复，同时避免显示凭据、路径或底层错误。
/// @author kongweiguang
pub(super) fn localized_error(error: &AppError) -> String {
    if error.public_code() == PublicErrorCode::AuthenticationFailed
        && let Some(detail) = error.authentication_failure_detail()
    {
        match detail.reason {
            kerminal_application::AuthenticationFailureReason::AdditionalAuthenticationRequired => {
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
            kerminal_application::AuthenticationFailureReason::NoAuthRejected => {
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
            kerminal_application::AuthenticationFailureReason::Rejected => {}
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

/// 只刷新主机配置对应的目录文档；完整重扫事件始终刷新全部 host/group 快照。
fn host_configuration_changed(paths: &[String], full_rescan_required: bool) -> bool {
    full_rescan_required
        || paths.iter().any(|path| {
            let path = path.replace('\\', "/");
            path == "hosts/groups.toml" || (path.starts_with("hosts/") && path.ends_with(".toml"))
        })
}

/// 本地主机文件与 Host 使用同一外部配置 watcher；全量重扫必须同时刷新两类导航快照。
/// @author kongweiguang
fn profile_configuration_changed(paths: &[String], full_rescan_required: bool) -> bool {
    full_rescan_required
        || paths.iter().any(|path| {
            let path = path.replace('\\', "/");
            path.starts_with("profiles/") && path.ends_with(".toml")
        })
}

/// 分组及组内主机级联删除结果分开表达配置删除数量和凭据清理状态，避免凭据保留诱发重复操作。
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
            if deleted == 1 {
                format!(
                    "Group and 1 host were deleted; {remaining} credential references remain in use or could not be confirmed as cleaned."
                )
            } else {
                format!(
                    "Group and {deleted} hosts were deleted; {remaining} credential references remain in use or could not be confirmed as cleaned."
                )
            },
        )
        .to_string(),
    }
}

/// 主机文件删除成功与凭据清理结果分开呈现，避免清理延迟诱发重复删除。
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

/// 只接受同一快照中 ID 与协议均匹配的行，避免主机配置异步重载造成目标身份漂移。
/// @author kongweiguang
pub(super) fn host_rows_contain_protocol<'a>(
    rows: impl IntoIterator<Item = (&'a HostId, RemoteProtocol)>,
    host_id: &HostId,
    expected_protocol: RemoteProtocol,
) -> bool {
    rows.into_iter()
        .any(|(row_id, protocol)| row_id == host_id && protocol == expected_protocol)
}

/// 仅接收原目标和协议的内置意图，扩展类型不能冒充已经解析的内置主机。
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

/// 目录快照必须仍是请求开始时的版本，防止旧路由参与连接准备。
fn builtin_host_snapshot_matches(
    host: &ManagedHost,
    host_id: &HostId,
    protocol: RemoteProtocol,
    revision: &ConfigRevision,
) -> bool {
    &host.id == host_id && host.protocol == protocol && &host.revision == revision
}

/// 统一编辑器只要任一缓存表单仍 dirty 或远程保存结果未知，就必须先经过丢弃确认。
/// @author kongweiguang
pub(super) fn unified_editor_requires_discard(
    remote_dirty: bool,
    local_dirty: bool,
    remote_outcome_unknown: bool,
) -> bool {
    remote_dirty || local_dirty || remote_outcome_unknown
}

/// 只有本地表单的脏导航确认继续原动作；普通取消确认必须结束整个统一表单。
/// @author kongweiguang
pub(super) fn should_continue_local_host_action_after_discard(
    local_editor_active: bool,
    pending_local_action: bool,
) -> bool {
    local_editor_active && pending_local_action
}

/// 新主机表单按固定优先级选择首个启用协议；顺序保持既有 SSH 默认，同时让禁用协议
/// 不再成为无法连接的表单初值，全部禁用时由调用方拒绝打开表单。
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

/// SFTP-only 的文件能力由协议保证；SSH 才受可选开关约束，与配置和队列共用同一规则。
///
/// @author kongweiguang
pub(super) fn host_sftp_capable(protocol: RemoteProtocol, enabled: bool) -> bool {
    kerminal_application::connections::management::HostSftpOptions::enabled_for(protocol, enabled)
}

/// 仅 picker 专用创建流程回传保存成功；通用侧栏新增主机不会隐式绑定文件工作台。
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
