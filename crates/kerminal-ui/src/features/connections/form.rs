//! The input state and boundary transitions of the host editor; GPUI inputs only generate draft applications for use cases.
//!
//! @author kongweiguang

use std::{collections::HashSet, path::PathBuf};

use gpui_kit::{
    AppContext as _, Context, Entity, EntityId, Focusable as _, ScrollAnchor, ScrollHandle,
    SharedString, Subscription, Window,
    component::{
        input::{InputEvent, InputState, TextareaState},
        searchable_list::SearchableListItem,
        select::{SelectEvent, SelectState},
    },
};
use kerminal_application::{
    AppError,
    connections::management::{
        EditableHostCredentials, HostAuthenticationMode, HostCredentialChange, HostCredentialSlot,
        HostDraft, HostGroup, HostRouteSettings, HostSftpOptions, HostTerminalOptions, ManagedHost,
        ManagedJumpHost, RdpClientMode, RdpDisplayOptions, RdpSharedFolder,
    },
};
use kerminal_domain::{
    connections::{
        CredentialRef, HostEndpoint, ProxyProfile, ProxyProtocol, RemoteProtocol,
        SshAuthentication, SshHostKeyPolicy,
    },
    sessions::{
        SerialDataBits, SerialFlowControl, SerialParity, SerialSessionTarget, SerialStopBits,
    },
};
use zeroize::Zeroizing;

use super::{
    editor_text::{ListSeparator, format_list, parse_list},
    panel::ConnectionsPanel,
};

/// Centralize the storage of host information, authentication data, serial port settings, and proxy form inputs; store secrets separately in a vault, outside of the host draft.
pub(super) struct HostEditor {
    pub(super) original: Option<ManagedHost>,
    pub(super) protocol: RemoteProtocol,
    pub(super) section: HostEditorSection,
    pub(super) validation_issue: Option<HostEditorValidationIssue>,
    pub(super) scroll_handle: ScrollHandle,
    pub(super) validation_anchor: ScrollAnchor,
    pub(super) authentication_mode: HostAuthenticationMode,
    pub(super) private_key_input_mode: PrivateKeyInputMode,
    pub(super) selected_group: Option<String>,
    pub(super) proxy_enabled: bool,
    pub(super) proxy_protocol: ProxyProtocol,
    pub(super) forward_agent: bool,
    pub(super) host_key_policy: SshHostKeyPolicy,
    pub(super) sftp_enabled: bool,
    pub(super) preserve_mtime: bool,
    pub(super) follow_source_symlinks: bool,
    pub(super) rdp_fullscreen: bool,
    pub(super) rdp_client_mode: RdpClientMode,
    pub(super) rdp_shared_folders: Vec<RdpSharedFolder>,
    pub(super) serial_data_bits: SerialDataBits,
    pub(super) serial_stop_bits: SerialStopBits,
    pub(super) serial_parity: SerialParity,
    pub(super) serial_flow_control: SerialFlowControl,
    pub(super) inputs: HostEditorInputs,
    pub(super) jumps: Vec<JumpInputs>,
    /// The user has explicitly chosen the source of the file. The old Vault private key reference will be replaced only if the path is not empty.
    pub(super) private_key_file_source: bool,
    /// Decrypts the saved credential baseline stored in the vault. This is useful for distinguishing between unchanged, modified, and cleared credentials. The value is reset to zero when the form is closed.
    loaded_target_password: Option<Zeroizing<String>>,
    loaded_target_private_key: Option<Zeroizing<String>>,
    loaded_target_passphrase: Option<Zeroizing<String>>,
    loaded_rdp_password: Option<Zeroizing<String>>,
    loaded_proxy_password: Option<Zeroizing<String>>,
    /// The system records the secret input field that was edited by the user before the asynchronous decryption result was returned. This prevents any late-backfill operations from overwriting the user’s input.
    touched_secret_inputs: HashSet<EntityId>,
    pub(super) group_select: Entity<SelectState<Vec<HostGroupOption>>>,
    pub(super) serial_data_bits_select:
        Entity<SelectState<Vec<SerialSelectOption<SerialDataBits>>>>,
    pub(super) serial_stop_bits_select:
        Entity<SelectState<Vec<SerialSelectOption<SerialStopBits>>>>,
    pub(super) serial_parity_select: Entity<SelectState<Vec<SerialSelectOption<SerialParity>>>>,
    pub(super) serial_flow_select: Entity<SelectState<Vec<SerialSelectOption<SerialFlowControl>>>>,
    baseline: HostEditorBaseline,
    protocol_drafts: Vec<(RemoteProtocol, HostProtocolDraft)>,
    _probe_subscriptions: Vec<Subscription>,
    _group_select_subscription: Subscription,
    _serial_select_subscriptions: Vec<Subscription>,
}

/// The source selection only controls the current input interface, and does not add any persistent fields. The file path or encrypted private key is still used for reference during saving.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PrivateKeyInputMode {
    File,
    Paste,
}

/// Let Kit search for stable group IDs through dropdown menus. This ensures that changes in names do not contaminate the host’s draft values.
#[derive(Clone)]
pub(super) struct HostGroupOption {
    id: Option<String>,
    name: SharedString,
}

impl SearchableListItem for HostGroupOption {
    type Value = Option<String>;

    /// Search and accessibility technologies allow for the independent interpretation of group names. Ungrouped items are identified using localized labels.
    /// @author kongweiguang
    fn title(&self) -> SharedString {
        self.name.clone()
    }

    /// Using an empty ID indicates that the item is not grouped, thereby avoiding the introduction of potentially conflicting sentinel strings.
    /// @author kongweiguang
    fn value(&self) -> &Self::Value {
        &self.id
    }
}

/// “Ungrouped” is set as the first item in the list. The subsequent options correspond to the currently verified grouped configurations.
/// @author kongweiguang
pub(super) fn group_select_options(groups: &[HostGroup]) -> Vec<HostGroupOption> {
    let mut options = Vec::with_capacity(groups.len() + 1);
    options.push(HostGroupOption {
        id: None,
        name: crate::locale::text("未分组", "Ungrouped"),
    });
    options.extend(groups.iter().map(|group| HostGroupOption {
        id: Some(group.id.clone()),
        name: SharedString::from(group.name.clone()),
    }));
    options
}

/// The editor’s navigation only shows the currently visible partitions, and does not access the host’s draft or dirty state baseline.
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HostEditorSection {
    Properties,
    Authentication,
    Proxy,
    JumpHosts,
    Terminal,
    Network,
    Transfer,
    Display,
}

impl HostEditorSection {
    /// Returns the form partitions that are actually accessible. Authentication is handled through specific attributes, while network and transmission processes maintain separate entries to avoid any potential concealment issues.
    /// @author kongweiguang
    pub(super) fn for_protocol(protocol: RemoteProtocol) -> &'static [Self] {
        match protocol {
            RemoteProtocol::Ssh => &[
                Self::Properties,
                Self::Proxy,
                Self::JumpHosts,
                Self::Network,
                Self::Terminal,
                Self::Transfer,
            ],
            RemoteProtocol::Sftp => &[
                Self::Properties,
                Self::Proxy,
                Self::JumpHosts,
                Self::Network,
                Self::Transfer,
            ],
            RemoteProtocol::Rdp => &[Self::Properties, Self::Display],
            RemoteProtocol::Serial => &[Self::Properties, Self::Terminal],
            RemoteProtocol::Telnet => &[Self::Properties],
        }
    }

    /// After the protocol is switched, only those partitions supported by the current protocol will be retained. Otherwise, the system will revert to the basic information of the host.
    /// @author kongweiguang
    pub(super) fn normalize(protocol: RemoteProtocol, section: Self) -> Self {
        if Self::for_protocol(protocol).contains(&section) {
            section
        } else {
            Self::Properties
        }
    }
}

/// Field errors only bind the input from the current editor, without modifying the domain validation or persisting the contract in HostDraft.
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum HostEditorField {
    Name,
    Group,
    Host,
    Port,
    Username,
    Authentication,
    PrivateKey,
    Note,
    SerialBaud,
    Network,
    Terminal,
    Transfer,
    SftpRemoteDirectory,
    Display,
    RdpWidth,
    RdpHeight,
    Proxy,
    JumpHosts,
    Tags,
}

/// The application boundary still represents an error authority. The UI only projects the stable, publicly accessible errors onto the corresponding inputs or advanced partitions.
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct HostEditorValidationIssue {
    pub(super) field: HostEditorField,
    pub(super) section: HostEditorSection,
    pub(super) message: String,
}

impl HostEditorValidationIssue {
    /// Unknown errors are retained in the form status bar. No attempts are made to guess the ownership of fields, or to hide information related to failed operations.
    /// @author kongweiguang
    pub(super) fn from_error(error: &AppError, message: String) -> Option<Self> {
        let (field, section) = match error.public_message() {
            "主机名称必须为 1 到 128 个可见字符" => {
                (HostEditorField::Name, HostEditorSection::Properties)
            }
            "所选主机分组已不存在，请刷新后重新选择" => {
                (HostEditorField::Group, HostEditorSection::Properties)
            }
            "主机地址不能为空，网络协议需要非零端口" => {
                (HostEditorField::Host, HostEditorSection::Properties)
            }
            "串口 endpoint 必须由设备路径投影，且不包含网络端口或用户名"
            | "串口设备路径必须能编码为 UTF-8" => {
                (HostEditorField::Host, HostEditorSection::Properties)
            }
            "连接端口必须为 1 到 65535" => {
                (HostEditorField::Port, HostEditorSection::Properties)
            }
            "此协议需要有效的用户名" | "RDP 用户名不能包含控制字符" => {
                (HostEditorField::Username, HostEditorSection::Properties)
            }
            "主机标签不能包含控制字符"
            | "串口参数必须填写在串口设置中，不能作为主机标签"
            | "标签格式无效；含逗号的标签请用双引号包裹，项内双引号写成两个" => {
                (HostEditorField::Tags, HostEditorSection::Properties)
            }
            "波特率必须为 300 到 4000000"
            | "串口连接必须提供完整串口参数"
            | "串口波特率必须大于零" => {
                (HostEditorField::SerialBaud, HostEditorSection::Properties)
            }
            "SSH 超时必须为 1 到 600 秒"
            | "SSH 心跳必须为 0 到 600 秒"
            | "SSH 超时和心跳间隔必须在 1 到 600 秒之间" => {
                (HostEditorField::Network, HostEditorSection::Network)
            }
            "SSH 终端类型或默认目录无效" => {
                (HostEditorField::Terminal, HostEditorSection::Terminal)
            }
            "SFTP 主机并发必须为 1 到 8" | "SFTP 起始目录或主机并发数无效" => {
                (HostEditorField::Transfer, HostEditorSection::Transfer)
            }
            "SFTP 起始目录无效" => (
                HostEditorField::SftpRemoteDirectory,
                HostEditorSection::Transfer,
            ),
            "RDP 宽度必须为 640 到 8192" => {
                (HostEditorField::RdpWidth, HostEditorSection::Display)
            }
            "RDP 高度必须为 480 到 8192" => {
                (HostEditorField::RdpHeight, HostEditorSection::Display)
            }
            "RDP 窗口尺寸必须成对填写且在支持范围内" => {
                (HostEditorField::Display, HostEditorSection::Display)
            }
            "代理端口必须为 1 到 65535"
            | "启用代理时必须填写代理地址"
            | "代理地址或凭据配置无效"
            | "代理密码必须绑定有效的代理用户名"
            | "代理凭据字段与连接路由不匹配" => {
                (HostEditorField::Proxy, HostEditorSection::Proxy)
            }
            "跳板端口必须为 1 到 65535" | "跳板名称、认证模式或连接地址无效" => {
                (HostEditorField::JumpHosts, HostEditorSection::JumpHosts)
            }
            "密码认证需要输入新口令或保留已有 vault 凭据。"
            | "私钥认证需要配置 key path 或已有私钥凭据。"
            | "主机认证模式与凭据字段不匹配"
            | "RDP 认证不能使用 SSH 凭据字段"
            | "此协议不接受保存的连接凭据"
            | "私钥路径不能包含控制字符" => (
                HostEditorField::Authentication,
                HostEditorSection::Properties,
            ),
            "私钥正文与私钥文件路径只能填写一项"
            | "请选择私钥文件或切换为粘贴内容"
            | "请粘贴私钥内容或切换为文件" => {
                (HostEditorField::PrivateKey, HostEditorSection::Properties)
            }
            "主机备注不能超过 4096 个字符或包含不支持的控制字符" => {
                (HostEditorField::Note, HostEditorSection::Properties)
            }
            "只有 SSH 与 SFTP 支持代理或跳板路由" => {
                (HostEditorField::Proxy, HostEditorSection::Proxy)
            }
            _ => return None,
        };
        Some(Self {
            field,
            section,
            message,
        })
    }
}

/// The form baseline only saves non-secret fields. For one-time credentials, the “empty or not” attribute is used to determine the dirty status.
#[derive(Clone, Debug, Eq, PartialEq)]
struct HostEditorBaseline {
    common: HostEditorCommonBaseline,
    protocol: HostProtocolBaseline,
}

/// Names, tags, groups, and favorites are shared across protocols. They must always be compared to the same baseline when the editor is opened.
#[derive(Clone, Debug, Eq, PartialEq)]
struct HostEditorCommonBaseline {
    name: String,
    tags: String,
    selected_group: Option<String>,
}

/// The hidden protocol only caches the dirty states of its own fields. Shared fields are restored to their original values, and cannot be blocked or disabled by historical markers.
#[derive(Clone, Debug, Eq, PartialEq)]
struct HostProtocolBaseline {
    protocol: RemoteProtocol,
    authentication_mode: HostAuthenticationMode,
    private_key_file_source: bool,
    proxy_enabled: bool,
    proxy_protocol: ProxyProtocol,
    forward_agent: bool,
    host_key_policy: SshHostKeyPolicy,
    sftp_enabled: bool,
    preserve_mtime: bool,
    follow_source_symlinks: bool,
    rdp_fullscreen: bool,
    rdp_client_mode: RdpClientMode,
    rdp_shared_folders: Vec<RdpSharedFolder>,
    serial_data_bits: SerialDataBits,
    serial_stop_bits: SerialStopBits,
    serial_parity: SerialParity,
    serial_flow_control: SerialFlowControl,
    inputs: Vec<String>,
    note: String,
    jumps: Vec<JumpEditorBaseline>,
}

/// Only those fields unique to the aggregation protocol are considered “dirty” states. Shared fields are determined by the editor based on current values, and historical changes cannot be cached.
/// @author kongweiguang
fn has_unsaved_protocol_draft(
    current_protocol_dirty: bool,
    mut cached_protocol_dirty: impl Iterator<Item = bool>,
) -> bool {
    current_protocol_dirty || cached_protocol_dirty.any(|dirty| dirty)
}

/// Manual or native file selection only marks as a replacement source if the path is not empty and there is indeed an reference to the old private key.
/// @author kongweiguang
pub(super) fn private_key_file_source_selected(path: &str, has_saved_private_key: bool) -> bool {
    !path.trim().is_empty() && has_saved_private_key
}

/// Ensures that old credentials are not cleared after the path is emptied. The file source must also point to a non-empty path and a valid private key.
/// @author kongweiguang
fn should_clear_saved_private_key_for_file_source(
    file_source_selected: bool,
    path: &str,
    has_saved_private_key: bool,
) -> bool {
    file_source_selected && !path.trim().is_empty() && has_saved_private_key
}

/// Skip the text describing the dirty state of the jump slice. This prevents the need to copy credentials into the long-term UI interface for comparison purposes.
#[derive(Clone, Debug, Eq, PartialEq)]
struct JumpEditorBaseline {
    authentication_mode: HostAuthenticationMode,
    inputs: Vec<String>,
}

/// Common fields for the main target, secrets for one-time authentication, and serial port baud rate values are entered here. The contents of the decrypted vault are not stored here.
#[derive(Clone)]
pub(super) struct HostEditorInputs {
    pub(super) name: Entity<InputState>,
    pub(super) host: Entity<InputState>,
    pub(super) port: Entity<InputState>,
    pub(super) username: Entity<InputState>,
    pub(super) tags: Entity<InputState>,
    pub(super) secret: Entity<InputState>,
    pub(super) key_path: Entity<InputState>,
    pub(super) private_key: Entity<TextareaState>,
    pub(super) note: Entity<TextareaState>,
    pub(super) passphrase: Entity<InputState>,
    pub(super) serial_baud: Entity<InputState>,
    pub(super) proxy_host: Entity<InputState>,
    pub(super) proxy_port: Entity<InputState>,
    pub(super) proxy_username: Entity<InputState>,
    pub(super) proxy_password: Entity<InputState>,
    pub(super) connect_timeout: Entity<InputState>,
    pub(super) keepalive: Entity<InputState>,
    pub(super) term: Entity<InputState>,
    pub(super) working_directory: Entity<InputState>,
    pub(super) sftp_local_directory: Entity<InputState>,
    pub(super) sftp_remote_directory: Entity<InputState>,
    pub(super) sftp_concurrency: Entity<InputState>,
    pub(super) rdp_width: Entity<InputState>,
    pub(super) rdp_height: Entity<InputState>,
}

/// When creating a new protocol, the cache of the control entity handle is retained, including the input method/selected state, without copying the secret text to the Rust string.
#[derive(Clone)]
struct HostProtocolDraft {
    inputs: HostEditorInputs,
    baseline: HostEditorBaseline,
    protocol_dirty_when_hidden: bool,
    authentication_mode: HostAuthenticationMode,
    private_key_input_mode: PrivateKeyInputMode,
    private_key_file_source: bool,
    proxy_enabled: bool,
    proxy_protocol: ProxyProtocol,
    forward_agent: bool,
    host_key_policy: SshHostKeyPolicy,
    sftp_enabled: bool,
    preserve_mtime: bool,
    follow_source_symlinks: bool,
    rdp_fullscreen: bool,
    rdp_client_mode: RdpClientMode,
    rdp_shared_folders: Vec<RdpSharedFolder>,
    serial_data_bits: SerialDataBits,
    serial_stop_bits: SerialStopBits,
    serial_parity: SerialParity,
    serial_flow_control: SerialFlowControl,
    jumps: Vec<JumpInputs>,
}

impl HostProtocolDraft {
    /// Only the dirty state at the time of departure, which is specific to this protocol, is cached. The shared input will continue to change under other protocols, so it cannot be frozen for evaluation at this point.
    /// @author kongweiguang
    fn capture(editor: &HostEditor, cx: &gpui_kit::App) -> Self {
        Self {
            inputs: editor.inputs.clone(),
            baseline: editor.baseline.clone(),
            protocol_dirty_when_hidden: editor.current_protocol_is_dirty(cx),
            authentication_mode: editor.authentication_mode,
            private_key_input_mode: editor.private_key_input_mode,
            private_key_file_source: editor.private_key_file_source,
            proxy_enabled: editor.proxy_enabled,
            proxy_protocol: editor.proxy_protocol,
            forward_agent: editor.forward_agent,
            host_key_policy: editor.host_key_policy,
            sftp_enabled: editor.sftp_enabled,
            preserve_mtime: editor.preserve_mtime,
            follow_source_symlinks: editor.follow_source_symlinks,
            rdp_fullscreen: editor.rdp_fullscreen,
            rdp_client_mode: editor.rdp_client_mode,
            rdp_shared_folders: editor.rdp_shared_folders.clone(),
            serial_data_bits: editor.serial_data_bits,
            serial_stop_bits: editor.serial_stop_bits,
            serial_parity: editor.serial_parity,
            serial_flow_control: editor.serial_flow_control,
            jumps: editor.jumps.iter().map(JumpInputs::clone).collect(),
        }
    }

    /// The Recovery Protocol field corresponds to its independent baseline. This allows the system to resume using the original values after switching back to the old protocol.
    /// @author kongweiguang
    fn apply(self, editor: &mut HostEditor) {
        editor.inputs = self.inputs;
        editor.baseline = self.baseline;
        editor.authentication_mode = self.authentication_mode;
        editor.private_key_input_mode = self.private_key_input_mode;
        editor.private_key_file_source = self.private_key_file_source;
        editor.proxy_enabled = self.proxy_enabled;
        editor.proxy_protocol = self.proxy_protocol;
        editor.forward_agent = self.forward_agent;
        editor.host_key_policy = self.host_key_policy;
        editor.sftp_enabled = self.sftp_enabled;
        editor.preserve_mtime = self.preserve_mtime;
        editor.follow_source_symlinks = self.follow_source_symlinks;
        editor.rdp_fullscreen = self.rdp_fullscreen;
        editor.rdp_client_mode = self.rdp_client_mode;
        editor.rdp_shared_folders = self.rdp_shared_folders;
        editor.serial_data_bits = self.serial_data_bits;
        editor.serial_stop_bits = self.serial_stop_bits;
        editor.serial_parity = self.serial_parity;
        editor.serial_flow_control = self.serial_flow_control;
        editor.jumps = self.jumps;
    }
}

/// For the serial port dropdown menu, “domain enumeration” is used as the default value. The translation labels are only used for display and searching purposes.
/// @author kongweiguang
#[derive(Clone)]
pub(super) struct SerialSelectOption<T> {
    value: T,
    label: SharedString,
}

impl<T: Clone + PartialEq> SearchableListItem for SerialSelectOption<T> {
    type Value = T;

    /// Return to the short label format, to avoid the four-parameter controls being obscured by the long list of options in narrow windows.
    /// @author kongweiguang
    fn title(&self) -> SharedString {
        self.label.clone()
    }

    /// After confirmation, the system returns a list of domains. The configuration values are displayed in their original language, without any reverse parsing of the text.
    /// @author kongweiguang
    fn value(&self) -> &Self::Value {
        &self.value
    }
}

/// Each jump server retains its own unique identity and authentication credentials. The order of these jump servers corresponds directly to the jump-N credential scope defined in schema v3.
#[derive(Clone)]
pub(super) struct JumpInputs {
    pub(super) name: Entity<InputState>,
    pub(super) host: Entity<InputState>,
    pub(super) port: Entity<InputState>,
    pub(super) username: Entity<InputState>,
    pub(super) secret: Entity<InputState>,
    pub(super) key_path: Entity<InputState>,
    pub(super) passphrase: Entity<InputState>,
    pub(super) authentication_mode: HostAuthenticationMode,
    /// When the editor is opened, the index in the original host’s bootstrap array is used to accurately restore the encrypted credentials after any rearrangements or deletions have been performed.
    original_index: Option<usize>,
    loaded_secret: Option<Zeroizing<String>>,
    loaded_passphrase: Option<Zeroizing<String>>,
    original_authentication: Option<SshAuthentication>,
}

/// Create a common form input collection for default/editor settings, to avoid having two sets of placeholder texts and default values when creating new agreements and switching between them.
/// @author kongweiguang
fn create_host_editor_inputs(
    protocol: RemoteProtocol,
    shared: Option<(Entity<InputState>, Entity<InputState>)>,
    host: Option<&ManagedHost>,
    window: &mut Window,
    cx: &mut Context<ConnectionsPanel>,
) -> HostEditorInputs {
    let endpoint = host.map(|value| &value.endpoint);
    let serial = host.and_then(|value| value.serial.as_ref());
    let serial_device = serial.map(|value| value.device.to_string_lossy().into_owned());
    let proxy = host.and_then(|value| value.route.proxy.as_ref());
    let private_key_path = host
        .and_then(|value| value.authentication.as_ref())
        .and_then(|auth| match auth {
            SshAuthentication::PrivateKey { path, .. } => path.as_ref(),
            _ => None,
        })
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let keepalive_default = kerminal_domain::connections::DEFAULT_SSH_KEEPALIVE_SECONDS;
    let opt_num = |value: Option<u16>| value.map(|v| v.to_string()).unwrap_or_default();
    let is_protocol_switch = shared.is_some();
    let (name, tags) = match shared {
        Some((name, tags)) => (name, tags),
        None => (
            create_input(
                window,
                cx,
                crate::locale::text("主机名称", "Host name"),
                host.map_or("", |value| &value.name),
                false,
            ),
            create_input(
                window,
                cx,
                crate::locale::text(
                    "逗号分隔；含逗号的标签用双引号包裹",
                    "Comma separated; quote tags containing commas",
                ),
                &host.map_or_else(String::new, |value| {
                    format_list(&value.tags, ListSeparator::Commas)
                }),
                false,
            ),
        ),
    };
    let private_key = create_textarea(
        window,
        cx,
        crate::locale::text(
            "粘贴私钥正文（与文件路径二选一）",
            "Paste private key text (choose this or a key file)",
        ),
        "",
    );
    let note = create_textarea(
        window,
        cx,
        crate::locale::text("主机备注（可选）", "Host note (optional)"),
        host.and_then(|value| value.note.as_deref())
            .unwrap_or_default(),
    );
    HostEditorInputs {
        name,
        host: create_input(
            window,
            cx,
            host_input_placeholder(protocol),
            serial_device
                .as_deref()
                .or_else(|| endpoint.map(|value| value.host.as_str()))
                .unwrap_or_default(),
            false,
        ),
        port: create_input(
            window,
            cx,
            crate::locale::text("端口", "Port"),
            &endpoint.map_or_else(|| default_port(protocol), |value| value.port.to_string()),
            false,
        ),
        username: create_input(
            window,
            cx,
            username_input_placeholder(protocol),
            endpoint.map_or("", |value| value.username.as_str()),
            false,
        ),
        tags,
        secret: create_input(
            window,
            cx,
            crate::locale::text("输入密码", "Enter password"),
            "",
            true,
        ),
        key_path: create_input(
            window,
            cx,
            crate::locale::text("私钥文件路径", "Private key file path"),
            &private_key_path,
            false,
        ),
        private_key,
        note,
        passphrase: create_input(
            window,
            cx,
            crate::locale::text("私钥口令（可选）", "Key passphrase (optional)"),
            "",
            true,
        ),
        serial_baud: create_input(
            window,
            cx,
            crate::locale::text("波特率 300–4000000", "Baud rate 300–4000000"),
            &serial.map_or_else(|| "9600".to_owned(), |value| value.baud_rate.to_string()),
            false,
        ),
        proxy_host: create_input(
            window,
            cx,
            crate::locale::text("代理地址", "Proxy address"),
            proxy.map_or("", |value| value.endpoint.host.as_str()),
            false,
        ),
        proxy_port: create_input(
            window,
            cx,
            crate::locale::text("代理端口", "Proxy port"),
            &proxy.map_or_else(
                || "1080".to_owned(),
                |value| value.endpoint.port.to_string(),
            ),
            false,
        ),
        proxy_username: create_input(
            window,
            cx,
            crate::locale::text("代理用户名（可选）", "Proxy username (optional)"),
            proxy.map_or("", |value| value.endpoint.username.as_str()),
            false,
        ),
        proxy_password: create_input(
            window,
            cx,
            crate::locale::text("输入代理密码", "Enter proxy password"),
            "",
            true,
        ),
        connect_timeout: create_input(
            window,
            cx,
            "30",
            &host
                .map_or(30, |value| value.connect_timeout_ms / 1000)
                .to_string(),
            false,
        ),
        keepalive: create_input(
            window,
            cx,
            keepalive_default.to_string(),
            &host
                .map_or(u64::from(keepalive_default), |value| {
                    value.keepalive_interval_ms.unwrap_or(0) / 1000
                })
                .to_string(),
            false,
        ),
        term: create_input(
            window,
            cx,
            "xterm-256color",
            host.and_then(|value| value.terminal_options.term.as_deref())
                .unwrap_or(if is_protocol_switch {
                    "xterm-256color"
                } else {
                    ""
                }),
            false,
        ),
        working_directory: create_input(
            window,
            cx,
            "/home/user",
            host.and_then(|value| value.terminal_options.initial_working_directory.as_deref())
                .unwrap_or_default(),
            false,
        ),
        sftp_local_directory: create_input(
            window,
            cx,
            "",
            &host
                .and_then(|value| value.sftp_options.local_start_directory.as_ref())
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_default(),
            false,
        ),
        sftp_remote_directory: create_input(
            window,
            cx,
            "/",
            host.and_then(|value| value.sftp_options.remote_start_directory.as_deref())
                .unwrap_or(if is_protocol_switch { "/" } else { "" }),
            false,
        ),
        sftp_concurrency: create_input(
            window,
            cx,
            "",
            &opt_num(host.and_then(|value| value.sftp_options.concurrency)),
            false,
        ),
        rdp_width: create_input(
            window,
            cx,
            "1920",
            &opt_num(host.and_then(|value| value.rdp_display.width)),
            false,
        ),
        rdp_height: create_input(
            window,
            cx,
            "1080",
            &opt_num(host.and_then(|value| value.rdp_display.height)),
            false,
        ),
    }
}

/// Maintains multi-line input entities with a tab-based navigation structure.
/// @author kongweiguang
fn create_textarea(
    window: &mut Window,
    cx: &mut Context<ConnectionsPanel>,
    placeholder: impl Into<SharedString>,
    value: &str,
) -> Entity<TextareaState> {
    let placeholder = placeholder.into();
    let textarea = cx.new(|cx| {
        // Form fields with fixed heights ensure that tab/shift-tab navigation is preserved, preventing the loss of tab navigation after switching between PlainText formats.
        TextareaState::new(window, cx)
            .placeholder(placeholder)
            .tab_indent(false)
    });
    if !value.is_empty() {
        textarea.update(cx, |state, cx| {
            state.set_value(value.to_owned(), window, cx)
        });
    }
    textarea
}

/// The logic for creating shared connections among four serial ports, resetting initial values, and changing invalid subscriptions is also included.
/// @author kongweiguang
fn create_serial_select<T: Copy + PartialEq + 'static>(
    items: Vec<SerialSelectOption<T>>,
    selected: T,
    assign: fn(&mut HostEditor, T),
    window: &mut Window,
    cx: &mut Context<ConnectionsPanel>,
) -> (
    Entity<SelectState<Vec<SerialSelectOption<T>>>>,
    Subscription,
) {
    let select = cx.new(|cx| SelectState::new(items, None, window, cx));
    select.update(cx, |state, cx| {
        state.set_selected_value(&selected, window, cx);
    });
    let subscription = cx.subscribe(
        &select,
        move |panel, _, event: &SelectEvent<Vec<SerialSelectOption<T>>>, cx| {
            if let SelectEvent::Confirm(Some(value)) = event {
                if let Some(editor) = panel.editor.as_mut() {
                    assign(editor, *value);
                }
                panel.reset_connection_probe();
                cx.notify();
            }
        },
    );
    (select, subscription)
}

/// Clear the cached passwords, private keys, and other credentials stored in the input fields of the host controls.
/// @author kongweiguang
fn clear_input_secrets(
    inputs: &HostEditorInputs,
    window: &mut Window,
    cx: &mut Context<ConnectionsPanel>,
) {
    clear_input(&inputs.secret, window, cx);
    clear_textarea(&inputs.private_key, window, cx);
    clear_input(&inputs.passphrase, window, cx);
    clear_input(&inputs.proxy_password, window, cx);
}

/// The saved host mappings can now be edited and used as input sources. Saved passwords, private keys, and other credentials are decrypted using the asynchronous Vault system, and then displayed in the corresponding controls.
impl HostEditor {
    /// Create a new or existing host form; the empty blank form hides infrequent metadata, while
    /// those with saved values are displayed for verification and editing purposes. The advanced
    /// options still use the same input/dirty status mechanism; no configuration copies that bypass
    /// the CAS layer are maintained. Previously stored vault private keys are prioritized over
    /// historical paths when displaying their sources.
    /// @author kongweiguang
    pub(super) fn new(
        host: Option<ManagedHost>,
        groups: &[HostGroup],
        window: &mut Window,
        cx: &mut Context<ConnectionsPanel>,
    ) -> Self {
        Self::new_with_protocol(host, groups, RemoteProtocol::Ssh, window, cx)
    }

    /// The new entry uses the selected protocol, and the existing persistent protocol will be used for editing. The placeholder password does not claim to contain any saved credentials.
    ///
    /// @author kongweiguang
    pub(super) fn new_with_protocol(
        host: Option<ManagedHost>,
        groups: &[HostGroup],
        requested_protocol: RemoteProtocol,
        window: &mut Window,
        cx: &mut Context<ConnectionsPanel>,
    ) -> Self {
        let scroll_handle = ScrollHandle::new();
        let validation_anchor = ScrollAnchor::for_handle(scroll_handle.clone());
        let protocol = initial_host_editor_protocol(
            host.as_ref().map(|value| value.protocol),
            requested_protocol,
        );
        let authentication_mode = host.as_ref().map_or_else(
            || default_authentication(protocol),
            |value| value.authentication_mode,
        );
        let selected_group = host
            .as_ref()
            .and_then(|value| value.group_id.clone())
            .filter(|id| groups.iter().any(|group| &group.id == id));
        let group_select =
            cx.new(|cx| SelectState::new(group_select_options(groups), None, window, cx));
        group_select.update(cx, |select, cx| {
            select.set_selected_value(&selected_group, window, cx);
        });
        let group_select_subscription = cx.subscribe(
            &group_select,
            |panel, _, event: &SelectEvent<Vec<HostGroupOption>>, cx| {
                if let SelectEvent::Confirm(Some(group_id)) = event {
                    panel.select_editor_group(group_id.clone(), cx);
                }
            },
        );
        let serial = host.as_ref().and_then(|value| value.serial.as_ref());
        let serial_data_bits = serial.map_or(SerialDataBits::Eight, |value| value.data_bits);
        let serial_stop_bits = serial.map_or(SerialStopBits::One, |value| value.stop_bits);
        let serial_parity = serial.map_or(SerialParity::None, |value| value.parity);
        let serial_flow_control =
            serial.map_or(SerialFlowControl::None, |value| value.flow_control);
        let (serial_data_bits_select, data_bits_sub) = create_serial_select(
            serial_data_bits_options(),
            serial_data_bits,
            |editor, value| editor.serial_data_bits = value,
            window,
            cx,
        );
        let (serial_stop_bits_select, stop_bits_sub) = create_serial_select(
            serial_stop_bits_options(),
            serial_stop_bits,
            |editor, value| editor.serial_stop_bits = value,
            window,
            cx,
        );
        let (serial_parity_select, parity_sub) = create_serial_select(
            serial_parity_options(),
            serial_parity,
            |editor, value| editor.serial_parity = value,
            window,
            cx,
        );
        let (serial_flow_select, flow_sub) = create_serial_select(
            serial_flow_options(),
            serial_flow_control,
            |editor, value| editor.serial_flow_control = value,
            window,
            cx,
        );
        let serial_select_subscriptions = vec![data_bits_sub, stop_bits_sub, parity_sub, flow_sub];
        let proxy = host.as_ref().and_then(|value| value.route.proxy.as_ref());
        let inputs = create_host_editor_inputs(protocol, None, host.as_ref(), window, cx);
        let jumps = host
            .as_ref()
            .map(|value| value.route.jump_hosts.iter().enumerate())
            .into_iter()
            .flatten()
            .map(|(index, jump)| JumpInputs::from_model(index, jump, window, cx))
            .collect();
        let mut editor = Self {
            section: HostEditorSection::Properties,
            validation_issue: None,
            selected_group,
            proxy_enabled: proxy.is_some(),
            proxy_protocol: proxy.map_or(ProxyProtocol::Socks5, |value| value.protocol),
            forward_agent: host
                .as_ref()
                .is_some_and(|value| value.terminal_options.forward_agent),
            host_key_policy: host.as_ref().map_or(SshHostKeyPolicy::AutoTrust, |value| {
                value.terminal_options.host_key_policy
            }),
            sftp_enabled: host.as_ref().is_none_or(|value| {
                HostSftpOptions::enabled_for(value.protocol, value.sftp_options.enabled)
            }),
            preserve_mtime: host
                .as_ref()
                .is_none_or(|value| value.sftp_options.preserve_mtime),
            follow_source_symlinks: host
                .as_ref()
                .is_some_and(|value| value.sftp_options.follow_source_symlinks),
            rdp_fullscreen: host
                .as_ref()
                .is_none_or(|value| value.rdp_display.fullscreen),
            rdp_client_mode: host.as_ref().map_or(RdpClientMode::Embedded, |value| {
                value.rdp_display.client_mode
            }),
            rdp_shared_folders: host
                .as_ref()
                .map(|value| value.rdp_display.shared_folders.clone())
                .unwrap_or_default(),
            serial_data_bits,
            serial_stop_bits,
            serial_parity,
            serial_flow_control,
            protocol,
            authentication_mode,
            private_key_input_mode: if host.as_ref().is_some_and(|host| {
                matches!(
                    host.authentication,
                    Some(SshAuthentication::PrivateKey {
                        secret: Some(_),
                        ..
                    })
                )
            }) {
                PrivateKeyInputMode::Paste
            } else {
                PrivateKeyInputMode::File
            },
            scroll_handle,
            validation_anchor,
            inputs,
            jumps,
            private_key_file_source: false,
            loaded_target_password: None,
            loaded_target_private_key: None,
            loaded_target_passphrase: None,
            loaded_rdp_password: None,
            loaded_proxy_password: None,
            touched_secret_inputs: HashSet::new(),
            group_select,
            serial_data_bits_select,
            serial_stop_bits_select,
            serial_parity_select,
            serial_flow_select,
            original: host,
            baseline: HostEditorBaseline {
                common: HostEditorCommonBaseline {
                    name: String::new(),
                    tags: String::new(),
                    selected_group: None,
                },
                protocol: HostProtocolBaseline {
                    protocol,
                    authentication_mode,
                    private_key_file_source: false,
                    proxy_enabled: false,
                    proxy_protocol: ProxyProtocol::Socks5,
                    forward_agent: false,
                    host_key_policy: SshHostKeyPolicy::AutoTrust,
                    sftp_enabled: true,
                    preserve_mtime: true,
                    follow_source_symlinks: false,
                    rdp_fullscreen: true,
                    rdp_client_mode: RdpClientMode::Embedded,
                    rdp_shared_folders: Vec::new(),
                    serial_data_bits,
                    serial_stop_bits,
                    serial_parity,
                    serial_flow_control,
                    inputs: Vec::new(),
                    note: String::new(),
                    jumps: Vec::new(),
                },
            },
            protocol_drafts: Vec::new(),
            _probe_subscriptions: Vec::new(),
            _group_select_subscription: group_select_subscription,
            _serial_select_subscriptions: serial_select_subscriptions,
        };
        editor.baseline = editor.snapshot(cx);
        editor.subscribe_probe_invalidations(window, cx);
        editor
    }

    /// When switching languages, the neutral placeholder text is updated in-place, while the input entities and draft content remain intact.
    /// @author kongweiguang
    pub(super) fn refresh_locale(&self, window: &mut Window, cx: &mut Context<ConnectionsPanel>) {
        let placeholders = [
            (
                &self.inputs.name,
                crate::locale::text("主机名称", "Host name"),
            ),
            (&self.inputs.host, host_input_placeholder(self.protocol)),
            (&self.inputs.port, crate::locale::text("端口", "Port")),
            (
                &self.inputs.username,
                username_input_placeholder(self.protocol),
            ),
            (
                &self.inputs.tags,
                crate::locale::text(
                    "逗号分隔；含逗号的标签用双引号包裹",
                    "Comma separated; quote tags containing commas",
                ),
            ),
            (
                &self.inputs.secret,
                crate::locale::text("输入密码", "Enter password"),
            ),
            (
                &self.inputs.key_path,
                crate::locale::text("私钥文件路径", "Private key file path"),
            ),
            (
                &self.inputs.passphrase,
                crate::locale::text("私钥口令（可选）", "Key passphrase (optional)"),
            ),
            (
                &self.inputs.serial_baud,
                crate::locale::text("波特率 300–4000000", "Baud rate 300–4000000"),
            ),
            (
                &self.inputs.proxy_host,
                crate::locale::text("代理地址", "Proxy address"),
            ),
            (
                &self.inputs.proxy_port,
                crate::locale::text("代理端口", "Proxy port"),
            ),
            (
                &self.inputs.proxy_username,
                crate::locale::text("代理用户名（可选）", "Proxy username (optional)"),
            ),
            (
                &self.inputs.proxy_password,
                crate::locale::text("输入代理密码", "Enter proxy password"),
            ),
        ];
        for (input, placeholder) in placeholders {
            set_input_placeholder(input, placeholder, window, cx);
        }
        self.serial_parity_select.update(cx, |select, cx| {
            select.set_items(serial_parity_options(), window, cx);
        });
        self.serial_flow_select.update(cx, |select, cx| {
            select.set_items(serial_flow_options(), window, cx);
        });
        for jump in &self.jumps {
            jump.refresh_locale(window, cx);
        }
    }

    /// When copying hosts, it is necessary to reuse the same field mappings. Additionally, the old aggregate and all references to the vault should be removed to prevent duplicate credentials ownership issues.
    /// @author kongweiguang
    pub(super) fn duplicate(
        host: &ManagedHost,
        groups: &[HostGroup],
        window: &mut Window,
        cx: &mut Context<ConnectionsPanel>,
    ) -> Self {
        let mut editor = Self::new(Some(host.clone()), groups, window, cx);
        editor.original = None;
        for jump in &mut editor.jumps {
            jump.original_index = None;
            jump.loaded_secret = None;
            jump.loaded_passphrase = None;
            jump.original_authentication =
                authentication_without_credentials(jump.original_authentication.take());
        }
        let name = format!("{} - copy", host.name);
        editor
            .inputs
            .name
            .update(cx, |input, cx| input.set_value(name, window, cx));
        editor.baseline = editor.snapshot(cx);
        editor.subscribe_probe_invalidations(window, cx);
        editor
    }

    /// The connection field causes the probe to become ineffective. Metadata is only cleared for errors related to this field. The path and body remain intact, and the original input entity is preserved.
    /// @author kongweiguang
    pub(super) fn subscribe_probe_invalidations(
        &mut self,
        window: &Window,
        cx: &mut Context<ConnectionsPanel>,
    ) {
        let mut subscriptions: Vec<Subscription> = self
            .input_entities()
            .iter()
            .map(|input| {
                cx.subscribe(input, |panel, changed_input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let is_programmatic_echo = panel.editor.as_mut().is_some_and(|editor| {
                            if editor.is_echoed_secret_input(&changed_input, cx) {
                                true
                            } else {
                                editor.record_touched_secret_input(&changed_input);
                                false
                            }
                        });
                        if !is_programmatic_echo {
                            panel.reset_connection_probe();
                        }
                        cx.notify();
                    }
                })
            })
            .collect();
        for (input, field) in [
            (self.inputs.name.clone(), HostEditorField::Name),
            (self.inputs.tags.clone(), HostEditorField::Tags),
        ] {
            subscriptions.push(cx.subscribe(
                &input,
                move |panel, input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let cleared = panel.editor.as_mut().and_then(|editor| {
                            editor.clear_metadata_validation(field, input.entity_id())
                        });
                        if cleared.is_some() && cleared.as_deref() == panel.status.as_deref() {
                            panel.status = None;
                        }
                        cx.notify();
                    }
                },
            ));
        }
        subscriptions.push(cx.subscribe(
            &self.inputs.note,
            |panel, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let cleared = panel.editor.as_mut().and_then(|editor| {
                        editor.clear_metadata_validation(HostEditorField::Note, input.entity_id())
                    });
                    if cleared.is_some() && cleared.as_deref() == panel.status.as_deref() {
                        panel.status = None;
                    }
                    cx.notify();
                }
            },
        ));
        let private_key = self.inputs.private_key.clone();
        let window_handle = window.window_handle();
        subscriptions.push(cx.subscribe(
            &private_key,
            move |panel, emitted, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let mut is_programmatic_echo = false;
                    let key_path = panel.editor.as_mut().and_then(|editor| {
                        if editor.inputs.private_key.entity_id() != emitted.entity_id() {
                            return None;
                        }
                        let current = editor.inputs.private_key.read(cx).value();
                        if editor
                            .loaded_target_private_key
                            .as_deref()
                            .is_some_and(|saved| saved.as_str() == current.as_ref())
                        {
                            is_programmatic_echo = true;
                            return None;
                        }
                        editor.touched_secret_inputs.insert(emitted.entity_id());
                        if current.trim().is_empty() {
                            return None;
                        }
                        editor.private_key_file_source = false;
                        editor.private_key_input_mode = PrivateKeyInputMode::Paste;
                        Some(editor.inputs.key_path.clone())
                    });
                    if let Some(key_path) = key_path {
                        let _ = cx.update_window(window_handle, move |_, window, app| {
                            key_path.update(app, |input, cx| {
                                input.set_value(String::new(), window, cx)
                            });
                        });
                    }
                    if !is_programmatic_echo {
                        panel.reset_connection_probe();
                    }
                    cx.notify();
                }
            },
        ));
        let key_path = self.inputs.key_path.clone();
        let key_path_window_handle = window.window_handle();
        subscriptions.push(cx.subscribe(
            &key_path,
            move |panel, emitted, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let private_key = panel.editor.as_mut().and_then(|editor| {
                        if editor.inputs.key_path.entity_id() != emitted.entity_id() {
                            return None;
                        }
                        let path = editor.inputs.key_path.read(cx).value().to_string();
                        editor.private_key_file_source = private_key_file_source_selected(
                            &path,
                            editor.has_target_private_key(),
                        );
                        if !path.trim().is_empty() {
                            editor.private_key_input_mode = PrivateKeyInputMode::File;
                        }
                        (!path.trim().is_empty()).then(|| editor.inputs.private_key.clone())
                    });
                    if let Some(private_key) = private_key {
                        let _ = cx.update_window(key_path_window_handle, move |_, window, app| {
                            private_key.update(app, |state, cx| {
                                state.set_value(String::new(), window, cx)
                            });
                        });
                    }
                    panel.reset_connection_probe();
                    cx.notify();
                }
            },
        ));
        self._probe_subscriptions = subscriptions;
    }

    /// When switching explicitly, the input from the other source is cleared. This ensures that only one type of material is effective in the interface, and the focus is placed on the visible controls.
    /// @author kongweiguang
    pub(super) fn select_private_key_input_mode(
        &mut self,
        mode: PrivateKeyInputMode,
        window: &mut Window,
        cx: &mut Context<ConnectionsPanel>,
    ) {
        if self.private_key_input_mode == mode {
            return;
        }
        self.private_key_input_mode = mode;
        let focus = match mode {
            PrivateKeyInputMode::File => {
                self.inputs
                    .private_key
                    .update(cx, |input, cx| input.set_value("", window, cx));
                self.private_key_file_source = private_key_file_source_selected(
                    &read_input(&self.inputs.key_path, cx),
                    self.has_target_private_key(),
                );
                self.inputs.key_path.read(cx).focus_handle(cx)
            }
            PrivateKeyInputMode::Paste => {
                clear_input(&self.inputs.key_path, window, cx);
                self.private_key_file_source = false;
                if self.inputs.private_key.read(cx).value().is_empty()
                    && let Some(saved) = self.loaded_target_private_key.as_ref()
                {
                    let restored = saved.as_str().to_owned();
                    self.inputs
                        .private_key
                        .update(cx, |input, cx| input.set_value(restored, window, cx));
                }
                self.inputs.private_key.read(cx).focus_handle(cx)
            }
        };
        self.validation_issue = None;
        window.focus(&focus, cx);
    }

    /// Identify the errors related to authentication issues and private key fields, and direct the focus to the currently visible sources. This helps prevent the focus from falling on the unmounted input entities.
    /// @author kongweiguang
    pub(super) fn private_key_focus_handle(&self, cx: &gpui_kit::App) -> gpui_kit::FocusHandle {
        match self.private_key_input_mode {
            PrivateKeyInputMode::File => self.inputs.key_path.read(cx).focus_handle(cx),
            PrivateKeyInputMode::Paste => self.inputs.private_key.read(cx).focus_handle(cx),
        }
    }

    /// Only the metadata of the current entity is corrected. Late events do not affect new drafts, and test results related to connection parameters are not revoked.
    /// @author kongweiguang
    fn clear_metadata_validation(
        &mut self,
        field: HostEditorField,
        input: gpui_kit::EntityId,
    ) -> Option<String> {
        let expected = match field {
            HostEditorField::Name => self.inputs.name.entity_id(),
            HostEditorField::Tags => self.inputs.tags.entity_id(),
            HostEditorField::Note => self.inputs.note.entity_id(),
            _ => return None,
        };
        if expected != input
            || !self
                .validation_issue
                .as_ref()
                .is_some_and(|issue| issue.field == field)
        {
            return None;
        }
        self.validation_issue.take().map(|issue| issue.message)
    }

    /// The credentials that have been decrypted from the vault will be restored to the
    /// corresponding fields, and recorded as a baseline. If the user has already edited the field
    /// before the data is loaded asynchronously, only the baseline will be updated, without
    /// overwriting the values entered by the user.
    /// @author kongweiguang
    pub(super) fn apply_loaded_credentials(
        &mut self,
        credentials: EditableHostCredentials,
        window: &mut Window,
        cx: &mut Context<ConnectionsPanel>,
    ) {
        let apply_input = |input: &Entity<InputState>,
                           value: &Zeroizing<String>,
                           touched: &HashSet<EntityId>,
                           window: &mut Window,
                           cx: &mut Context<ConnectionsPanel>| {
            if !touched.contains(&input.entity_id()) {
                input.update(cx, |state, cx| {
                    state.set_value(value.as_str().to_owned(), window, cx);
                });
            }
        };

        match self.protocol {
            RemoteProtocol::Ssh | RemoteProtocol::Sftp => {
                if let Some(password) = credentials.target_password {
                    apply_input(
                        &self.inputs.secret,
                        &password,
                        &self.touched_secret_inputs,
                        window,
                        cx,
                    );
                    self.loaded_target_password = Some(password);
                }
                if let Some(private_key) = credentials.target_private_key {
                    if !self
                        .touched_secret_inputs
                        .contains(&self.inputs.private_key.entity_id())
                    {
                        self.inputs.private_key.update(cx, |state, cx| {
                            state.set_value(private_key.as_str().to_owned(), window, cx);
                        });
                    }
                    self.loaded_target_private_key = Some(private_key);
                }
                if let Some(passphrase) = credentials.target_passphrase {
                    apply_input(
                        &self.inputs.passphrase,
                        &passphrase,
                        &self.touched_secret_inputs,
                        window,
                        cx,
                    );
                    self.loaded_target_passphrase = Some(passphrase);
                }
            }
            RemoteProtocol::Rdp => {
                if let Some(password) = credentials.rdp_password {
                    apply_input(
                        &self.inputs.secret,
                        &password,
                        &self.touched_secret_inputs,
                        window,
                        cx,
                    );
                    self.loaded_rdp_password = Some(password);
                }
            }
            RemoteProtocol::Telnet | RemoteProtocol::Serial => {}
        }

        if let Some(proxy_password) = credentials.proxy_password {
            apply_input(
                &self.inputs.proxy_password,
                &proxy_password,
                &self.touched_secret_inputs,
                window,
                cx,
            );
            self.loaded_proxy_password = Some(proxy_password);
        }

        for jump in &mut self.jumps {
            let Some(index) = jump.original_index else {
                continue;
            };
            if let Some(password) = credentials.jump_passwords.get(&index) {
                apply_input(
                    &jump.secret,
                    password,
                    &self.touched_secret_inputs,
                    window,
                    cx,
                );
                jump.loaded_secret = Some(password.clone());
            }
            if let Some(passphrase) = credentials.jump_passphrases.get(&index) {
                apply_input(
                    &jump.passphrase,
                    passphrase,
                    &self.touched_secret_inputs,
                    window,
                    cx,
                );
                jump.loaded_passphrase = Some(passphrase.clone());
            }
        }
    }

    /// Returns the echoed baseline corresponding to the master password field under the current protocol. SSH/SFTP and RDP use the same input controls.
    /// @author kongweiguang
    fn loaded_primary_secret(&self) -> Option<&Zeroizing<String>> {
        match self.protocol {
            RemoteProtocol::Ssh | RemoteProtocol::Sftp => self.loaded_target_password.as_ref(),
            RemoteProtocol::Rdp => self.loaded_rdp_password.as_ref(),
            RemoteProtocol::Telnet | RemoteProtocol::Serial => None,
        }
    }

    /// Determine whether the change event comes from a saved secret that has just been restored. This helps prevent procedural echoes from triggering resets or overwriting of records.
    /// @author kongweiguang
    fn is_echoed_secret_input(
        &self,
        changed_input: &Entity<InputState>,
        cx: &gpui_kit::App,
    ) -> bool {
        let changed_id = changed_input.entity_id();
        let current = changed_input.read(cx).value();
        let matches_loaded = |loaded: Option<&Zeroizing<String>>| {
            loaded.is_some_and(|saved| saved.as_str() == current.as_ref())
        };
        if self.inputs.secret.entity_id() == changed_id {
            return matches_loaded(self.loaded_primary_secret());
        }
        if self.inputs.passphrase.entity_id() == changed_id {
            return matches_loaded(self.loaded_target_passphrase.as_ref());
        }
        if self.inputs.proxy_password.entity_id() == changed_id {
            return matches_loaded(self.loaded_proxy_password.as_ref());
        }
        for jump in &self.jumps {
            if jump.secret.entity_id() == changed_id {
                return matches_loaded(jump.loaded_secret.as_ref());
            }
            if jump.passphrase.entity_id() == changed_id {
                return matches_loaded(jump.loaded_passphrase.as_ref());
            }
        }
        false
    }

    /// It records the secret controls that have been actively edited by the user, thereby preventing delays in asynchronous Vault decryption processes from overwriting the passwords being entered.
    /// @author kongweiguang
    fn record_touched_secret_input(&mut self, changed_input: &Entity<InputState>) {
        let changed_id = changed_input.entity_id();
        let is_secret_input = self.inputs.secret.entity_id() == changed_id
            || self.inputs.passphrase.entity_id() == changed_id
            || self.inputs.proxy_password.entity_id() == changed_id
            || self.jumps.iter().any(|jump| {
                jump.secret.entity_id() == changed_id || jump.passphrase.entity_id() == changed_id
            });
        if is_secret_input {
            self.touched_secret_inputs.insert(changed_id);
        }
    }

    /// Returns all input entities that may affect the detection of targets or the validation of credentials. The navigation state is not considered in the determination of detection failures.
    /// @author kongweiguang
    fn input_entities(&self) -> Vec<Entity<InputState>> {
        let mut inputs = vec![
            self.inputs.connect_timeout.clone(),
            self.inputs.keepalive.clone(),
            self.inputs.term.clone(),
            self.inputs.working_directory.clone(),
            self.inputs.sftp_local_directory.clone(),
            self.inputs.sftp_remote_directory.clone(),
            self.inputs.sftp_concurrency.clone(),
            self.inputs.rdp_width.clone(),
            self.inputs.rdp_height.clone(),
            self.inputs.host.clone(),
            self.inputs.port.clone(),
            self.inputs.username.clone(),
            self.inputs.secret.clone(),
            self.inputs.key_path.clone(),
            self.inputs.passphrase.clone(),
            self.inputs.serial_baud.clone(),
            self.inputs.proxy_host.clone(),
            self.inputs.proxy_port.clone(),
            self.inputs.proxy_username.clone(),
            self.inputs.proxy_password.clone(),
        ];
        for jump in &self.jumps {
            inputs.extend([
                jump.name.clone(),
                jump.host.clone(),
                jump.port.clone(),
                jump.username.clone(),
                jump.secret.clone(),
                jump.key_path.clone(),
                jump.passphrase.clone(),
            ]);
        }
        inputs
    }

    /// In the left-hand column, there is a button labeled “Create in this group”. This button only sets initial values for the draft version of the project, and resets the baseline so that it cannot be mistaken for something that was modified by users.
    /// @author kongweiguang
    pub(super) fn preselect_group(
        &mut self,
        group_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<ConnectionsPanel>,
    ) {
        self.group_select.update(cx, |select, cx| {
            select.set_selected_value(&group_id, window, cx);
        });
        self.selected_group = group_id;
        self.baseline = self.snapshot(cx);
    }

    /// When creating a new group and returning to the host form, only the optional fields and selected IDs will be updated. Other fields that are still being filled in will not be reset to a clean state.
    /// @author kongweiguang
    pub(super) fn select_group_after_inline_create(
        &mut self,
        groups: &[HostGroup],
        group_id: String,
        window: &mut Window,
        cx: &mut Context<ConnectionsPanel>,
    ) {
        self.group_select.update(cx, |select, cx| {
            select.set_items(group_select_options(groups), window, cx);
            select.set_selected_value(&Some(group_id.clone()), window, cx);
            select.focus(window, cx);
        });
        self.selected_group = Some(group_id);
        self.validation_issue = None;
    }

    /// Common fields are compared with the initial baseline in real time, while protocol-specific fields reflect their respective states. Simply returning these fields to their original values will allow the process to be terminated.
    /// @author kongweiguang
    pub(super) fn is_dirty(&self, cx: &gpui_kit::App) -> bool {
        self.common_snapshot(cx) != self.baseline.common
            || has_unsaved_protocol_draft(
                self.current_protocol_is_dirty(cx),
                self.protocol_drafts
                    .iter()
                    .map(|(_, draft)| draft.protocol_dirty_when_hidden),
            )
    }

    /// During the hiding period, only the shared fields remain susceptible to changes. Therefore, when the process ends, only the differences between the fields unique to this agreement and those involving confidential operations will be preserved.
    /// @author kongweiguang
    fn current_protocol_is_dirty(&self, cx: &gpui_kit::App) -> bool {
        self.protocol_snapshot(cx) != self.baseline.protocol
            || secret_input_is_dirty(&self.inputs.secret, self.loaded_primary_secret(), cx)
            || secret_textarea_is_dirty(
                &self.inputs.private_key,
                self.loaded_target_private_key.as_ref(),
                cx,
            )
            || secret_input_is_dirty(
                &self.inputs.passphrase,
                self.loaded_target_passphrase.as_ref(),
                cx,
            )
            || secret_input_is_dirty(
                &self.inputs.proxy_password,
                self.loaded_proxy_password.as_ref(),
                cx,
            )
            || self.jumps.iter().any(|jump| {
                secret_input_is_dirty(&jump.secret, jump.loaded_secret.as_ref(), cx)
                    || secret_input_is_dirty(&jump.passphrase, jump.loaded_passphrase.as_ref(), cx)
            })
    }

    /// When capturing the baseline of a field, secret inputs should be skipped. Serial port enumeration should be performed based on type, to avoid any interference from translation tags that could lead to incorrect state representations.
    /// @author kongweiguang
    fn snapshot(&self, cx: &gpui_kit::App) -> HostEditorBaseline {
        HostEditorBaseline {
            common: self.common_snapshot(cx),
            protocol: self.protocol_snapshot(cx),
        }
    }

    /// Only the configurations specific to this agreement are read into the system. The status of “draft” remains unchanged, regardless of changes in group names or other settings.
    /// @author kongweiguang
    fn protocol_snapshot(&self, cx: &gpui_kit::App) -> HostProtocolBaseline {
        HostProtocolBaseline {
            protocol: self.protocol,
            authentication_mode: self.authentication_mode,
            private_key_file_source: self.private_key_file_source,
            proxy_enabled: self.proxy_enabled,
            proxy_protocol: self.proxy_protocol,
            forward_agent: self.forward_agent,
            host_key_policy: self.host_key_policy,
            sftp_enabled: self.sftp_enabled,
            preserve_mtime: self.preserve_mtime,
            follow_source_symlinks: self.follow_source_symlinks,
            rdp_fullscreen: self.rdp_fullscreen,
            rdp_client_mode: self.rdp_client_mode,
            rdp_shared_folders: self.rdp_shared_folders.clone(),
            serial_data_bits: self.serial_data_bits,
            serial_stop_bits: self.serial_stop_bits,
            serial_parity: self.serial_parity,
            serial_flow_control: self.serial_flow_control,
            inputs: [
                &self.inputs.connect_timeout,
                &self.inputs.keepalive,
                &self.inputs.term,
                &self.inputs.working_directory,
                &self.inputs.sftp_local_directory,
                &self.inputs.sftp_remote_directory,
                &self.inputs.sftp_concurrency,
                &self.inputs.rdp_width,
                &self.inputs.rdp_height,
                &self.inputs.host,
                &self.inputs.port,
                &self.inputs.username,
                &self.inputs.key_path,
                &self.inputs.serial_baud,
                &self.inputs.proxy_host,
                &self.inputs.proxy_port,
                &self.inputs.proxy_username,
            ]
            .into_iter()
            .map(|input| read_input(input, cx))
            .collect(),
            note: self.inputs.note.read(cx).value().to_string(),
            jumps: self
                .jumps
                .iter()
                .map(|jump| JumpEditorBaseline {
                    authentication_mode: jump.authentication_mode,
                    inputs: [
                        &jump.name,
                        &jump.host,
                        &jump.port,
                        &jump.username,
                        &jump.key_path,
                    ]
                    .into_iter()
                    .map(|input| read_input(input, cx))
                    .collect(),
                })
                .collect(),
        }
    }

    /// Shared metadata only reads the values of the current entity. It avoids treating the user-defined values during protocol switching as new, unmodified initial values.
    /// @author kongweiguang
    fn common_snapshot(&self, cx: &gpui_kit::App) -> HostEditorCommonBaseline {
        HostEditorCommonBaseline {
            name: read_input(&self.inputs.name, cx),
            tags: read_input(&self.inputs.tags, cx),
            selected_group: self.selected_group.clone(),
        }
    }

    /// Only the advanced fields that are applicable according to the current protocol are
    /// displayed; invalid directories hidden by external RDP protocols are retained in the editor,
    /// without causing any save operations to be interrupted. For SFTP, only the key policies in
    /// the terminal settings are modified; all other values remain unchanged or defaulted. The
    /// serial port endpoint is represented solely by its device path. The “SFTP-only” option is
    /// always enabled; if the source of the selected private key has not been determined, these
    /// hidden options will still be available.
    /// @author kongweiguang
    pub(super) fn to_draft(
        &self,
        groups: &[HostGroup],
        cx: &mut Context<ConnectionsPanel>,
    ) -> Result<HostDraft, AppError> {
        let name = read_input(&self.inputs.name, cx).trim().to_owned();
        let host = read_input(&self.inputs.host, cx).trim().to_owned();
        let username = read_input(&self.inputs.username, cx).trim().to_owned();
        let port_text = read_input(&self.inputs.port, cx);
        let port = if self.protocol == RemoteProtocol::Serial {
            0
        } else {
            parse_port(&port_text, self.protocol)?
        };
        let pasted_private_key = self.inputs.private_key.read(cx).value().to_string();
        if matches!(self.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp)
            && self.authentication_mode == HostAuthenticationMode::PrivateKey
            && self.private_key_input_mode == PrivateKeyInputMode::File
            && read_input(&self.inputs.key_path, cx).trim().is_empty()
        {
            return Err(AppError::invalid("请选择私钥文件或切换为粘贴内容"));
        }
        if matches!(self.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp)
            && self.authentication_mode == HostAuthenticationMode::PrivateKey
            && self.private_key_input_mode == PrivateKeyInputMode::Paste
            && (self.loaded_target_private_key.is_some() || !self.has_target_private_key())
            && pasted_private_key.trim().is_empty()
        {
            return Err(AppError::invalid("请粘贴私钥内容或切换为文件"));
        }
        let echoed_saved_private_key = self
            .loaded_target_private_key
            .as_deref()
            .map(String::as_str)
            == Some(pasted_private_key.as_str());
        if matches!(self.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp)
            && self.authentication_mode == HostAuthenticationMode::PrivateKey
            && !echoed_saved_private_key
            && !pasted_private_key.trim().is_empty()
            && !read_input(&self.inputs.key_path, cx).trim().is_empty()
        {
            return Err(AppError::invalid("私钥正文与私钥文件路径只能填写一项"));
        }
        if let Some(group_id) = &self.selected_group
            && !groups.iter().any(|group| &group.id == group_id)
        {
            return Err(AppError::not_found(
                "所选主机分组已不存在，请刷新后重新选择",
            ));
        }
        let original_authentication = self
            .original
            .as_ref()
            .and_then(|value| value.authentication.clone());
        let authentication = match (self.protocol, self.authentication_mode) {
            (RemoteProtocol::Ssh | RemoteProtocol::Sftp, HostAuthenticationMode::Agent) => {
                Some(SshAuthentication::Agent)
            }
            (RemoteProtocol::Ssh | RemoteProtocol::Sftp, HostAuthenticationMode::NoAuth) => {
                Some(SshAuthentication::NoAuth)
            }
            (RemoteProtocol::Ssh | RemoteProtocol::Sftp, HostAuthenticationMode::Password) => {
                match original_authentication {
                    Some(SshAuthentication::Password { secret }) => {
                        Some(SshAuthentication::Password { secret })
                    }
                    _ => None,
                }
            }
            (RemoteProtocol::Ssh | RemoteProtocol::Sftp, HostAuthenticationMode::PrivateKey) => {
                let prior = original_authentication;
                let (secret, passphrase) = match prior {
                    Some(SshAuthentication::PrivateKey {
                        secret, passphrase, ..
                    }) => (secret, passphrase),
                    _ => (None, None),
                };
                Some(SshAuthentication::PrivateKey {
                    path: optional_path(&read_input(&self.inputs.key_path, cx))?,
                    secret,
                    passphrase,
                })
            }
            _ => None,
        };
        let rdp_password = project_rdp_password(
            self.protocol,
            self.original
                .as_ref()
                .and_then(|value| value.rdp_password.clone()),
        );
        let route = self.build_route(cx)?;
        let serial = if self.protocol == RemoteProtocol::Serial {
            let target = SerialSessionTarget {
                device: PathBuf::from(&host),
                baud_rate: parse_baud(&read_input(&self.inputs.serial_baud, cx))?,
                data_bits: self.serial_data_bits,
                stop_bits: self.serial_stop_bits,
                parity: self.serial_parity,
                flow_control: self.serial_flow_control,
            };
            Some(target)
        } else {
            None
        };
        let endpoint = if let Some(serial) = &serial {
            let device = serial
                .device
                .to_str()
                .ok_or_else(|| AppError::invalid("串口设备路径必须能编码为 UTF-8"))?;
            HostEndpoint {
                host: device.to_owned(),
                port: 0,
                username: String::new(),
            }
        } else {
            HostEndpoint {
                host,
                port,
                username,
            }
        };
        let tags = parse_list(&read_input(&self.inputs.tags, cx), ListSeparator::Commas).map_err(
            |_| AppError::invalid("标签格式无效；含逗号的标签请用双引号包裹，项内双引号写成两个"),
        )?;
        Ok(HostDraft {
            id: self.original.as_ref().map(|value| value.id.clone()),
            group_id: self.selected_group.clone(),
            name,
            note: kerminal_application::connections::management::normalize_host_note(Some(
                self.inputs.note.read(cx).value().to_string(),
            )),
            protocol: self.protocol,
            endpoint,
            authentication,
            authentication_mode: self.authentication_mode,
            rdp_password,
            route,
            serial,
            tags,
            sort_order: self.original.as_ref().map_or(0, |value| value.sort_order),
            connect_timeout_ms: if matches!(
                self.protocol,
                RemoteProtocol::Ssh | RemoteProtocol::Sftp
            ) {
                u64::from(
                    parse_option_number(
                        &read_input(&self.inputs.connect_timeout, cx),
                        1,
                        600,
                        "SSH 超时必须为 1 到 600 秒",
                    )?
                    .unwrap_or(30),
                ) * 1000
            } else {
                self.original
                    .as_ref()
                    .map_or(30_000, |host| host.connect_timeout_ms)
            },
            keepalive_interval_ms: if matches!(
                self.protocol,
                RemoteProtocol::Ssh | RemoteProtocol::Sftp
            ) {
                parse_option_number(
                    &read_input(&self.inputs.keepalive, cx),
                    0,
                    600,
                    "SSH 心跳必须为 0 到 600 秒",
                )?
                .or(Some(
                    kerminal_domain::connections::DEFAULT_SSH_KEEPALIVE_SECONDS,
                ))
                .filter(|value| *value != 0)
                .map(|value| u64::from(value) * 1000)
            } else {
                self.original.as_ref().map_or(
                    Some(kerminal_domain::connections::DEFAULT_SSH_KEEPALIVE_MS),
                    |host| host.keepalive_interval_ms,
                )
            },
            terminal_options: if self.protocol == RemoteProtocol::Ssh {
                HostTerminalOptions {
                    term: optional_option_text(&read_input(&self.inputs.term, cx)),
                    initial_working_directory: optional_option_text(&read_input(
                        &self.inputs.working_directory,
                        cx,
                    )),
                    forward_agent: self.forward_agent,
                    host_key_policy: self.host_key_policy,
                }
            } else {
                let mut options = self
                    .original
                    .as_ref()
                    .map(|host| host.terminal_options.clone())
                    .unwrap_or_default();
                if self.protocol == RemoteProtocol::Sftp {
                    options.host_key_policy = self.host_key_policy;
                }
                options
            },
            sftp_options: match self.protocol {
                RemoteProtocol::Ssh if !self.sftp_enabled => {
                    let mut options = self
                        .original
                        .as_ref()
                        .map(|host| host.sftp_options.clone())
                        .unwrap_or_default();
                    options.enabled = false;
                    options
                }
                RemoteProtocol::Ssh | RemoteProtocol::Sftp => HostSftpOptions {
                    enabled: self.protocol == RemoteProtocol::Sftp || self.sftp_enabled,
                    local_start_directory: optional_option_text(&read_input(
                        &self.inputs.sftp_local_directory,
                        cx,
                    ))
                    .map(PathBuf::from),
                    remote_start_directory: optional_option_text(&read_input(
                        &self.inputs.sftp_remote_directory,
                        cx,
                    )),
                    preserve_mtime: self.preserve_mtime,
                    follow_source_symlinks: self.follow_source_symlinks,
                    concurrency: parse_option_number(
                        &read_input(&self.inputs.sftp_concurrency, cx),
                        1,
                        8,
                        "SFTP 主机并发必须为 1 到 8",
                    )?,
                },
                _ => self
                    .original
                    .as_ref()
                    .map(|host| host.sftp_options.clone())
                    .unwrap_or_default(),
            },
            rdp_display: if self.protocol == RemoteProtocol::Rdp {
                let mut display = self
                    .original
                    .as_ref()
                    .map(|host| host.rdp_display.clone())
                    .unwrap_or_default();
                display.client_mode = self.rdp_client_mode;
                display.shared_folders = if self.rdp_client_mode == RdpClientMode::External
                    && RdpDisplayOptions::validate_shared_folders(&self.rdp_shared_folders).is_err()
                {
                    self.original
                        .as_ref()
                        .map(|host| host.rdp_display.shared_folders.clone())
                        .filter(|folders| {
                            RdpDisplayOptions::validate_shared_folders(folders).is_ok()
                        })
                        .unwrap_or_default()
                } else {
                    self.rdp_shared_folders.clone()
                };
                display.fullscreen = self.rdp_fullscreen;
                if !self.rdp_fullscreen {
                    display.width = parse_option_number(
                        &read_input(&self.inputs.rdp_width, cx),
                        640,
                        8192,
                        "RDP 宽度必须为 640 到 8192",
                    )?;
                    display.height = parse_option_number(
                        &read_input(&self.inputs.rdp_height, cx),
                        480,
                        8192,
                        "RDP 高度必须为 480 到 8192",
                    )?;
                } else if self.original.is_none() {
                    // The copy does not have any references to the original host. Only the complete and valid hidden dimensions are restored, while any invalid drafts are prevented from interfering with the full-screen saving process.
                    let width = parse_option_number(
                        &read_input(&self.inputs.rdp_width, cx),
                        640,
                        8192,
                        "RDP 宽度无效",
                    );
                    let height = parse_option_number(
                        &read_input(&self.inputs.rdp_height, cx),
                        480,
                        8192,
                        "RDP 高度无效",
                    );
                    if let (Ok(width), Ok(height)) = (width, height)
                        && width.is_some() == height.is_some()
                    {
                        display.width = width;
                        display.height = height;
                    }
                }
                display
            } else {
                self.original
                    .as_ref()
                    .map(|host| host.rdp_display.clone())
                    .unwrap_or_default()
            },
        })
    }

    /// Only those secrets that have been updated, replaced, or cleared from the baseline are transferred to the Vault. The unchanged values remain as they were before the transfer.
    /// @author kongweiguang
    pub(super) fn credential_changes(
        &mut self,
        cx: &mut Context<ConnectionsPanel>,
    ) -> Vec<HostCredentialChange> {
        let mut changes = Vec::new();
        match self.protocol {
            RemoteProtocol::Ssh | RemoteProtocol::Sftp => match self.authentication_mode {
                HostAuthenticationMode::Password => {
                    append_secret_credential_change(
                        &mut changes,
                        HostCredentialSlot::TargetPassword,
                        self.loaded_target_password.as_ref(),
                        read_input(&self.inputs.secret, cx),
                        true,
                    );
                }
                HostAuthenticationMode::PrivateKey => {
                    let key = self.inputs.private_key.read(cx).value().to_string();
                    if should_clear_saved_private_key_for_file_source(
                        self.private_key_file_source,
                        &read_input(&self.inputs.key_path, cx),
                        self.has_target_private_key(),
                    ) {
                        changes.push(HostCredentialChange::Clear {
                            slot: HostCredentialSlot::TargetPrivateKey,
                        });
                    } else if key.trim().is_empty() {
                        if self.loaded_target_private_key.is_some() {
                            changes.push(HostCredentialChange::Clear {
                                slot: HostCredentialSlot::TargetPrivateKey,
                            });
                        }
                    } else if self
                        .loaded_target_private_key
                        .as_deref()
                        .map(String::as_str)
                        != Some(key.as_str())
                    {
                        push_replace(&mut changes, HostCredentialSlot::TargetPrivateKey, key);
                    }
                    append_secret_credential_change(
                        &mut changes,
                        HostCredentialSlot::TargetKeyPassphrase,
                        self.loaded_target_passphrase.as_ref(),
                        read_input(&self.inputs.passphrase, cx),
                        true,
                    );
                }
                HostAuthenticationMode::Agent | HostAuthenticationMode::NoAuth => {}
            },
            RemoteProtocol::Rdp => {
                append_secret_credential_change(
                    &mut changes,
                    HostCredentialSlot::RdpPassword,
                    self.loaded_rdp_password.as_ref(),
                    read_input(&self.inputs.secret, cx),
                    true,
                );
            }
            RemoteProtocol::Telnet | RemoteProtocol::Serial => {}
        }
        for (index, jump) in self.jumps.iter_mut().enumerate() {
            match jump.authentication_mode {
                HostAuthenticationMode::Agent | HostAuthenticationMode::NoAuth => {}
                HostAuthenticationMode::Password => {
                    append_secret_credential_change(
                        &mut changes,
                        HostCredentialSlot::JumpPassword(index),
                        jump.loaded_secret.as_ref(),
                        read_input(&jump.secret, cx),
                        true,
                    );
                }
                HostAuthenticationMode::PrivateKey => {
                    if jump.uses_replacement_key_file(cx) {
                        changes.push(HostCredentialChange::Clear {
                            slot: HostCredentialSlot::JumpPrivateKey(index),
                        });
                    }
                    append_secret_credential_change(
                        &mut changes,
                        HostCredentialSlot::JumpKeyPassphrase(index),
                        jump.loaded_passphrase.as_ref(),
                        read_input(&jump.passphrase, cx),
                        true,
                    );
                }
            }
        }
        if matches!(self.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp) && self.proxy_enabled
        {
            let keep_existing = self.has_proxy_password(cx);
            append_secret_credential_change(
                &mut changes,
                HostCredentialSlot::ProxyPassword,
                self.loaded_proxy_password.as_ref(),
                read_input(&self.inputs.proxy_password, cx),
                keep_existing,
            );
        }
        changes
    }

    /// The proxy and jump server are only valid for SSH/SFTP. Plaintext does not enter the draft,
    /// and empty inputs are retained in the vault. This mapping only reads the form and constructs
    /// the routing value. `&self` is kept to avoid unnecessary calls by the caller.
    /// @author kongweiguang
    fn build_route(
        &self,
        cx: &mut Context<ConnectionsPanel>,
    ) -> Result<HostRouteSettings, AppError> {
        let proxy = if self.proxy_enabled {
            let host = read_input(&self.inputs.proxy_host, cx).trim().to_owned();
            if host.is_empty() {
                return Err(AppError::invalid("启用代理时必须填写代理地址"));
            }
            let port = read_input(&self.inputs.proxy_port, cx)
                .parse::<u16>()
                .ok()
                .filter(|value| *value != 0)
                .ok_or_else(|| AppError::invalid("代理端口必须为 1 到 65535"))?;
            let username = read_input(&self.inputs.proxy_username, cx)
                .trim()
                .to_owned();
            let original_proxy = self
                .original
                .as_ref()
                .and_then(|value| value.route.proxy.as_ref());
            let password = proxy_password_matches_route(
                original_proxy,
                self.proxy_protocol,
                &host,
                Some(port),
                &username,
            )
            .then(|| original_proxy.and_then(|proxy| proxy.password.clone()))
            .flatten();
            Some(ProxyProfile {
                protocol: self.proxy_protocol,
                endpoint: HostEndpoint {
                    host,
                    port,
                    username,
                },
                password,
            })
        } else {
            None
        };
        let mut jump_hosts = Vec::with_capacity(self.jumps.len());
        for jump in &self.jumps {
            jump_hosts.push(jump.to_model(cx)?);
        }
        Ok(HostRouteSettings { proxy, jump_hosts })
    }

    /// Clear the entered and displayed key and password fields immediately, thereby reducing the duration for which these secrets remain stored in the interface components.
    /// @author kongweiguang
    pub(super) fn clear_secrets(
        &mut self,
        window: &mut Window,
        cx: &mut Context<ConnectionsPanel>,
    ) {
        self.loaded_target_password = None;
        self.loaded_target_private_key = None;
        self.loaded_target_passphrase = None;
        self.loaded_rdp_password = None;
        self.loaded_proxy_password = None;
        self.touched_secret_inputs.clear();
        clear_input_secrets(&self.inputs, window, cx);
        for jump in &mut self.jumps {
            jump.clear_secrets(window, cx);
        }
        for (_, draft) in &mut self.protocol_drafts {
            clear_input_secrets(&draft.inputs, window, cx);
            for jump in &mut draft.jumps {
                jump.clear_secrets(window, cx);
            }
        }
    }

    /// The new protocol only sets default values as a baseline. Shared fields continue to use the
    /// values from the baseline when the application is open. Switching between states prevents
    /// users from making changes to these values, thus keeping them as initial values. This ensures
    /// that the persistent protocol remains unchanged, avoiding any misinterpretation of the
    /// schema’s semantics.
    /// @author kongweiguang
    pub(super) fn switch_new_protocol(
        &mut self,
        protocol: RemoteProtocol,
        window: &mut Window,
        cx: &mut Context<ConnectionsPanel>,
    ) -> bool {
        if self.original.is_some() || self.protocol == protocol {
            return false;
        }
        self.protocol_drafts
            .retain(|(saved_protocol, _)| *saved_protocol != self.protocol);
        self.protocol_drafts
            .push((self.protocol, HostProtocolDraft::capture(self, cx)));
        let restored = self
            .protocol_drafts
            .iter()
            .position(|(saved_protocol, _)| *saved_protocol == protocol)
            .map(|index| self.protocol_drafts.remove(index).1);
        let restored_existing_draft = if let Some(draft) = restored {
            draft.apply(self);
            true
        } else {
            self.inputs = self.new_protocol_inputs(protocol, window, cx);
            self.authentication_mode = default_authentication(protocol);
            self.private_key_input_mode = PrivateKeyInputMode::File;
            self.proxy_enabled = false;
            self.proxy_protocol = ProxyProtocol::Socks5;
            self.forward_agent = false;
            self.host_key_policy = SshHostKeyPolicy::AutoTrust;
            self.sftp_enabled = true;
            self.preserve_mtime = true;
            self.follow_source_symlinks = false;
            self.rdp_fullscreen = true;
            self.rdp_client_mode = RdpClientMode::Embedded;
            self.rdp_shared_folders.clear();
            self.serial_data_bits = SerialDataBits::Eight;
            self.serial_stop_bits = SerialStopBits::One;
            self.serial_parity = SerialParity::None;
            self.serial_flow_control = SerialFlowControl::None;
            self.jumps.clear();
            self.private_key_file_source = false;
            false
        };
        self.protocol = protocol;
        if !restored_existing_draft {
            let common_baseline = self.baseline.common.clone();
            self.baseline = self.snapshot(cx);
            self.baseline.common = common_baseline;
        }
        self.section = HostEditorSection::Properties;
        self.validation_issue = None;
        self.scroll_handle.set_offset(Default::default());
        self.subscribe_probe_invalidations(window, cx);
        true
    }

    /// When switching to a different protocol for the first time, use the same name and tags as before. For all other fields, start with the default values of each protocol, or use empty credentials.
    /// @author kongweiguang
    fn new_protocol_inputs(
        &self,
        protocol: RemoteProtocol,
        window: &mut Window,
        cx: &mut Context<ConnectionsPanel>,
    ) -> HostEditorInputs {
        create_host_editor_inputs(
            protocol,
            Some((self.inputs.name.clone(), self.inputs.tags.clone())),
            None,
            window,
            cx,
        )
    }

    /// Only those opaque vault references that involve saved private key texts are reported. This allows for easy switching between different sources of private keys, while maintaining the same references as those without a vault.
    /// @author kongweiguang
    pub(super) fn has_target_private_key(&self) -> bool {
        self.original.as_ref().is_some_and(|host| {
            matches!(
                host.authentication.as_ref(),
                Some(SshAuthentication::PrivateKey {
                    secret: Some(_),
                    ..
                })
            )
        })
    }

    /// Determines whether the proxy password still corresponds to the saved Vault reference associated with the original route. This is important for deciding whether to re-encrypt the data using the original value during route changes.
    pub(super) fn has_proxy_password(&self, cx: &mut Context<ConnectionsPanel>) -> bool {
        let original_proxy = self
            .original
            .as_ref()
            .and_then(|host| host.route.proxy.as_ref())
            .filter(|proxy| proxy.password.is_some());
        proxy_password_matches_route(
            original_proxy,
            self.proxy_protocol,
            &read_input(&self.inputs.proxy_host, cx),
            read_input(&self.inputs.proxy_port, cx).parse::<u16>().ok(),
            &read_input(&self.inputs.proxy_username, cx),
        )
    }
}

/// The protocols used by the host should not be overridden by any entry points. Only when creating a new draft, can the default protocol requested by the entry point be used.
///
/// @author kongweiguang
pub(super) fn initial_host_editor_protocol(
    saved_protocol: Option<RemoteProtocol>,
    requested_protocol: RemoteProtocol,
) -> RemoteProtocol {
    saved_protocol.unwrap_or(requested_protocol)
}

/// Copy the authentication mode and the public key path, but remove all vault references. Users are
/// required to re-enter the secret for the copy. When credentials are missing, only password
/// authentication is allowed to access the draft use case; existing vault references are not
/// overwritten.
/// @author kongweiguang
fn authentication_without_credentials(
    authentication: Option<SshAuthentication>,
) -> Option<SshAuthentication> {
    match authentication {
        Some(SshAuthentication::Password { .. }) => None,
        Some(SshAuthentication::PrivateKey { path, .. }) => Some(SshAuthentication::PrivateKey {
            path,
            secret: None,
            passphrase: None,
        }),
        Some(SshAuthentication::Agent) => Some(SshAuthentication::Agent),
        Some(SshAuthentication::NoAuth) => Some(SshAuthentication::NoAuth),
        None => None,
    }
}

/// Only when all parameters such as the proxy protocol, address, port, and username match exactly with the original values will the old reference be retained. This prevents the situation where passwords are accidentally reused after routing settings are modified.
fn proxy_password_matches_route(
    original: Option<&ProxyProfile>,
    protocol: ProxyProtocol,
    host: &str,
    port: Option<u16>,
    username: &str,
) -> bool {
    original.is_some_and(|proxy| {
        proxy.password.is_some()
            && proxy.protocol == protocol
            && proxy.endpoint.host == host.trim()
            && Some(proxy.endpoint.port) == port
            && proxy.endpoint.username == username.trim()
    })
}

/// Replace/Clear: Based on the previously displayed baseline, with the current input projection.
/// - If the baseline has been updated, but the values remain unchanged: When
///   `keep_existing_when_unchanged` is true, the original Vault reference is retained. Otherwise
///   (e.g., if the proxy routing identifier changes), the system will use the current valid password
///   to re-encrypt the data.
/// - The baseline has been echoed, and the user has cleared the input fields. Please submit `Clear` to remove the saved credentials.
/// - If there is already a baseline that has been reflected in the output, and the user has manually updated it to a new value; or if no baseline exists at all, and a non-empty value is entered: submit `Replace`;
/// - No baseline is displayed, and the input is empty: No changes will be committed to avoid accidentally deleting existing references in case of parser or decryption failures.
///
/// @author kongweiguang
fn append_secret_credential_change(
    changes: &mut Vec<HostCredentialChange>,
    slot: HostCredentialSlot,
    loaded: Option<&Zeroizing<String>>,
    current: String,
    keep_existing_when_unchanged: bool,
) {
    if let Some(saved) = loaded {
        if current == saved.as_str() {
            if !keep_existing_when_unchanged && !current.is_empty() {
                push_replace(changes, slot, current);
            }
            return;
        }
        if current.is_empty() {
            changes.push(HostCredentialChange::Clear { slot });
        } else {
            push_replace(changes, slot, current);
        }
    } else if !current.is_empty() {
        push_replace(changes, slot, current);
    }
}

/// Only the RDP draft version inherits the original RDP credentials. For protocol conversion, any outdated references that are not applicable should be removed from the new host’s reference set.
/// @author kongweiguang
fn project_rdp_password(
    protocol: RemoteProtocol,
    existing: Option<CredentialRef>,
) -> Option<CredentialRef> {
    if protocol == RemoteProtocol::Rdp {
        existing
    } else {
        None
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/connections_form.rs"]
mod tests;

impl JumpInputs {
    /// Refresh the placeholder text entered in the existing jumpstart, without changing the address or secrets that the user is currently editing.
    /// @author kongweiguang
    fn refresh_locale(&self, window: &mut Window, cx: &mut Context<ConnectionsPanel>) {
        let placeholders = [
            (
                &self.name,
                crate::locale::text("跳板名称", "Jump host name"),
            ),
            (
                &self.host,
                crate::locale::text("跳板地址", "Jump host address"),
            ),
            (&self.port, crate::locale::text("SSH 端口", "SSH port")),
            (
                &self.username,
                crate::locale::text("SSH 用户名", "SSH username"),
            ),
            (
                &self.secret,
                crate::locale::text("输入跳板密码", "Enter jump host password"),
            ),
            (
                &self.key_path,
                crate::locale::text("跳板私钥路径", "Jump host private key path"),
            ),
            (
                &self.passphrase,
                crate::locale::text("私钥口令（可选）", "Key passphrase (optional)"),
            ),
        ];
        for (input, placeholder) in placeholders {
            set_input_placeholder(input, placeholder, window, cx);
        }
    }

    /// The mapped jump server’s public path and authentication mode are specified, along with the original credentials, which are used for asynchronously submitting the corresponding Vault passwords and tokens.
    /// @author kongweiguang
    fn from_model(
        index: usize,
        jump: &ManagedJumpHost,
        window: &mut Window,
        cx: &mut Context<ConnectionsPanel>,
    ) -> Self {
        Self::build(Some((index, jump)), window, cx)
    }

    /// The new “jump board” starts with the Agent and empty credentials. When the authentication method is changed, no prompt for existing passwords will be displayed.
    pub(super) fn empty(window: &mut Window, cx: &mut Context<ConnectionsPanel>) -> Self {
        Self::build(None, window, cx)
    }

    /// Unify the placeholder input control for assembly, to avoid drift in placeholder prompts when creating new paths and displaying them again.
    /// @author kongweiguang
    fn build(
        model: Option<(usize, &ManagedJumpHost)>,
        window: &mut Window,
        cx: &mut Context<ConnectionsPanel>,
    ) -> Self {
        let (
            name,
            host,
            port,
            username,
            key_path,
            authentication_mode,
            original_index,
            original_authentication,
        ) = match model {
            Some((index, jump)) => {
                let path = jump
                    .authentication
                    .as_ref()
                    .and_then(|auth| match auth {
                        SshAuthentication::PrivateKey { path, .. } => path.as_ref(),
                        _ => None,
                    })
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default();
                (
                    jump.name.as_str(),
                    jump.endpoint.host.as_str(),
                    jump.endpoint.port.to_string(),
                    jump.endpoint.username.as_str(),
                    path,
                    jump.authentication_mode,
                    Some(index),
                    jump.authentication.clone(),
                )
            }
            None => (
                "Jump",
                "",
                "22".to_owned(),
                "",
                String::new(),
                HostAuthenticationMode::Agent,
                None,
                Some(SshAuthentication::Agent),
            ),
        };
        Self {
            name: create_input(
                window,
                cx,
                crate::locale::text("跳板名称", "Jump host name"),
                name,
                false,
            ),
            host: create_input(
                window,
                cx,
                crate::locale::text("跳板地址", "Jump host address"),
                host,
                false,
            ),
            port: create_input(
                window,
                cx,
                crate::locale::text("SSH 端口", "SSH port"),
                &port,
                false,
            ),
            username: create_input(
                window,
                cx,
                crate::locale::text("SSH 用户名", "SSH username"),
                username,
                false,
            ),
            secret: create_input(
                window,
                cx,
                crate::locale::text("输入跳板密码", "Enter jump host password"),
                "",
                true,
            ),
            key_path: create_input(
                window,
                cx,
                crate::locale::text("跳板私钥路径", "Jump host private key path"),
                &key_path,
                false,
            ),
            passphrase: create_input(
                window,
                cx,
                crate::locale::text("私钥口令（可选）", "Key passphrase (optional)"),
                "",
                true,
            ),
            authentication_mode,
            original_index,
            loaded_secret: None,
            loaded_passphrase: None,
            original_authentication,
        }
    }

    /// Only the new file path is replaced with the original Vault private key. If you decide to restore the original path, the existing references will still be maintained, allowing for easy undo before saving.
    /// @author kongweiguang
    fn uses_replacement_key_file(&self, cx: &gpui_kit::App) -> bool {
        let path = read_input(&self.key_path, cx);
        let path = path.trim();
        if path.is_empty() {
            return false;
        }
        match self.original_authentication.as_ref() {
            Some(SshAuthentication::PrivateKey {
                path: original_path,
                secret: Some(_),
                ..
            }) => original_path.as_deref() != Some(std::path::Path::new(path)),
            _ => false,
        }
    }

    /// The draft and credentials use cases share the same file source determination mechanism, ensuring that new paths are not obscured by the old Vault private key during detection.
    /// @author kongweiguang
    fn to_model(&self, cx: &mut Context<ConnectionsPanel>) -> Result<ManagedJumpHost, AppError> {
        let name = read_input(&self.name, cx).trim().to_owned();
        let host = read_input(&self.host, cx).trim().to_owned();
        let port = read_input(&self.port, cx)
            .parse::<u16>()
            .ok()
            .filter(|value| *value != 0)
            .ok_or_else(|| AppError::invalid("跳板端口必须为 1 到 65535"))?;
        let username = read_input(&self.username, cx).trim().to_owned();
        let authentication = match (
            self.authentication_mode,
            self.original_authentication.clone(),
        ) {
            (HostAuthenticationMode::Agent, _) => Some(SshAuthentication::Agent),
            (HostAuthenticationMode::NoAuth, _) => Some(SshAuthentication::NoAuth),
            (HostAuthenticationMode::Password, Some(SshAuthentication::Password { secret })) => {
                Some(SshAuthentication::Password { secret })
            }
            (HostAuthenticationMode::Password, _) => None,
            (HostAuthenticationMode::PrivateKey, prior) => {
                let (secret, passphrase) = match prior {
                    Some(SshAuthentication::PrivateKey {
                        secret, passphrase, ..
                    }) => (secret, passphrase),
                    _ => (None, None),
                };
                Some(SshAuthentication::PrivateKey {
                    path: optional_path(&read_input(&self.key_path, cx))?,
                    secret: if self.uses_replacement_key_file(cx) {
                        None
                    } else {
                        secret
                    },
                    passphrase,
                })
            }
        };
        Ok(ManagedJumpHost {
            name,
            endpoint: HostEndpoint {
                host,
                port,
                username,
            },
            authentication,
            authentication_mode: self.authentication_mode,
        })
    }

    /// Clear the secret texts and echoed baselines still stored in the jumpstart form. This ensures that credentials remaining in the cache after the route is deleted will not remain on the UI interface.
    /// @author kongweiguang
    pub(super) fn clear_secrets(
        &mut self,
        window: &mut Window,
        cx: &mut Context<ConnectionsPanel>,
    ) {
        self.loaded_secret = None;
        self.loaded_passphrase = None;
        clear_input(&self.secret, window, cx);
        clear_input(&self.passphrase, window, cx);
    }
}

/// Refresh the placeholder text that has been entered. Only the display prompt will be changed, and the input state will not be recreated or cleared.
/// @author kongweiguang
pub(super) fn set_input_placeholder(
    input: &Entity<InputState>,
    placeholder: SharedString,
    window: &mut Window,
    cx: &mut Context<ConnectionsPanel>,
) {
    input.update(cx, |state, cx| {
        state.set_placeholder(placeholder, window, cx)
    });
}

/// The optional number field only accepts decimal integers. Empty values retain their inherited semantics. Errors will not be silently replaced with the user’s input.
///
/// @author kongweiguang
fn parse_option_number(
    value: &str,
    minimum: u16,
    maximum: u16,
    message: &'static str,
) -> Result<Option<u16>, AppError> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    value
        .parse::<u16>()
        .ok()
        .filter(|value| (minimum..=maximum).contains(value))
        .map(Some)
        .ok_or_else(|| AppError::invalid(message))
}

/// Blank advanced fields indicate inheritance; non-empty values only remove the form boundary spaces. The validity of the paths is still determined by the use cases.
///
/// @author kongweiguang
fn optional_option_text(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Create a GPUI Kit with placeholder text. The secret fields will immediately be masked in the native editor state.
pub(super) fn create_input(
    window: &mut Window,
    cx: &mut Context<ConnectionsPanel>,
    placeholder: impl Into<SharedString>,
    value: &str,
    masked: bool,
) -> Entity<InputState> {
    let placeholder = placeholder.into();
    let input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder.clone())
            .default_value(value)
    });
    if masked {
        input.update(cx, |state, cx| state.set_masked(true, window, cx));
    }
    input
}

/// Only one short-lived copy of the input value is created when it is read. The caller must not attempt to write this copy to logs or as a host draft.
pub(super) fn read_input(input: &Entity<InputState>, cx: &gpui_kit::App) -> String {
    input.read(cx).value().to_string()
}

/// Compare the secret text with the previously displayed baseline, to avoid misjudging unchanged values as being “dirty” states.
/// @author kongweiguang
fn secret_value_is_dirty(value: &str, loaded: Option<&Zeroizing<String>>) -> bool {
    match loaded {
        Some(saved) => value != saved.as_str(),
        None => !value.is_empty(),
    }
}

/// Compare the single-line secret input with the baseline value that was displayed earlier. If there is no change, the displayed password will not trigger a dirty state.
/// @author kongweiguang
fn secret_input_is_dirty(
    input: &Entity<InputState>,
    loaded: Option<&Zeroizing<String>>,
    cx: &gpui_kit::App,
) -> bool {
    secret_value_is_dirty(input.read(cx).value().as_ref(), loaded)
}

/// Compare the multiple lines of private key inputs with those from the baseline. This helps ensure that any changes are recognized properly, preventing incorrect judgments due to accidental overwriting of the private key.
/// @author kongweiguang
fn secret_textarea_is_dirty(
    input: &Entity<TextareaState>,
    loaded: Option<&Zeroizing<String>>,
    cx: &gpui_kit::App,
) -> bool {
    secret_value_is_dirty(input.read(cx).value().as_ref(), loaded)
}

/// After the save is completed or the form is canceled, any secret text still stored in the input component will be cleared.
/// @author kongweiguang
pub(super) fn clear_input(
    input: &Entity<InputState>,
    window: &mut Window,
    cx: &mut Context<ConnectionsPanel>,
) {
    input.update(cx, |state, cx| state.set_value(String::new(), window, cx));
}

/// Clean up multiple secret controls to prevent the private key text from remaining in the input field after the application is closed or saved.
/// @author kongweiguang
pub(super) fn clear_textarea(
    input: &Entity<TextareaState>,
    window: &mut Window,
    cx: &mut Context<ConnectionsPanel>,
) {
    input.update(cx, |state, cx| state.set_value(String::new(), window, cx));
}

/// Ignore empty placeholders. Only the newly entered secrets will trigger the write operation to the unique-scope vault.
/// @author kongweiguang
fn push_replace(changes: &mut Vec<HostCredentialChange>, slot: HostCredentialSlot, secret: String) {
    if !secret.is_empty() {
        changes.push(HostCredentialChange::Replace {
            slot,
            secret: kerminal_application::connections::credentials::SecretValue::new(secret),
        });
    }
}

/// When the port field is left blank, the default values specified by each network protocol will be used. The Serial interface does not utilize network ports.
fn parse_port(value: &str, protocol: RemoteProtocol) -> Result<u16, AppError> {
    if protocol == RemoteProtocol::Serial {
        return Ok(0);
    }
    value
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .ok_or_else(|| AppError::invalid("连接端口必须为 1 到 65535"))
}

/// Only the public key path is saved; the private key’s actual content is not accessed or recorded through the UI.
fn optional_path(value: &str) -> Result<Option<PathBuf>, AppError> {
    let value = value.trim();
    if value.chars().any(char::is_control) {
        return Err(AppError::invalid("私钥路径不能包含控制字符"));
    }
    Ok((!value.is_empty()).then(|| PathBuf::from(value)))
}

/// This setting restricts the baud rate range for the current serial port, preventing the adapter from receiving values that are rejected by the platform driver.
fn parse_baud(value: &str) -> Result<u32, AppError> {
    let baud = value
        .parse::<u32>()
        .ok()
        .filter(|baud| (300..=4_000_000).contains(baud))
        .ok_or_else(|| AppError::invalid("波特率必须为 300 到 4000000"))?;
    Ok(baud)
}

/// Return to the default port used by the protocol. Values from previous files that have been explicitly saved will still be prioritized for return.
/// @author kongweiguang
fn default_port(protocol: RemoteProtocol) -> String {
    match protocol {
        RemoteProtocol::Ssh | RemoteProtocol::Sftp => "22",
        RemoteProtocol::Telnet => "23",
        RemoteProtocol::Rdp => "3389",
        RemoteProtocol::Serial => "0",
    }
    .to_owned()
}

/// Follow the instructions in the agreement regarding the required username field. Avoid leaving the SSH/SFTP fields empty, as this could lead to incorrect settings.
/// @author kongweiguang
pub(super) fn username_input_placeholder(protocol: RemoteProtocol) -> SharedString {
    match protocol {
        RemoteProtocol::Ssh | RemoteProtocol::Sftp => {
            crate::locale::text("SSH 用户名", "SSH username")
        }
        RemoteProtocol::Rdp | RemoteProtocol::Telnet => {
            crate::locale::text("用户名（可选）", "Username (optional)")
        }
        RemoteProtocol::Serial => crate::locale::text("用户名", "Username"),
    }
}

/// Enter the host address or serial device path as prompted by the protocol; switching protocols only changes the placeholder prompt, without affecting the user input.
/// @author kongweiguang
pub(super) fn host_input_placeholder(protocol: RemoteProtocol) -> SharedString {
    match protocol {
        RemoteProtocol::Serial => crate::locale::text("设备路径", "Device path"),
        RemoteProtocol::Ssh
        | RemoteProtocol::Sftp
        | RemoteProtocol::Telnet
        | RemoteProtocol::Rdp => crate::locale::text("主机地址", "Host address"),
    }
}

/// The serial data bit options use short numerical labels, thereby reducing the horizontal space required by the dropdown menus and compact forms.
/// @author kongweiguang
fn serial_data_bits_options() -> Vec<SerialSelectOption<SerialDataBits>> {
    [
        (SerialDataBits::Five, "5"),
        (SerialDataBits::Six, "6"),
        (SerialDataBits::Seven, "7"),
        (SerialDataBits::Eight, "8"),
    ]
    .into_iter()
    .map(|(value, label)| SerialSelectOption {
        value,
        label: SharedString::from(label),
    })
    .collect()
}

/// The serial port stop bit only allows the use of integer values in the configuration settings. This prevents the UI from displaying floating-point values that are not supported by the platform.
/// @author kongweiguang
fn serial_stop_bits_options() -> Vec<SerialSelectOption<SerialStopBits>> {
    [(SerialStopBits::One, "1"), (SerialStopBits::Two, "2")]
        .into_iter()
        .map(|(value, label)| SerialSelectOption {
            value,
            label: SharedString::from(label),
        })
        .collect()
}

/// The dropdown menu displays the short localized name for verification purposes. However, after confirmation, the stable list of domains is transmitted instead.
/// @author kongweiguang
fn serial_parity_options() -> Vec<SerialSelectOption<SerialParity>> {
    [
        (SerialParity::None, crate::locale::text("无校验", "None")),
        (SerialParity::Even, crate::locale::text("偶校验", "Even")),
        (SerialParity::Odd, crate::locale::text("奇校验", "Odd")),
    ]
    .into_iter()
    .map(|(value, label)| SerialSelectOption { value, label })
    .collect()
}

/// For flow control dropdown menus, only the values for “none”, “software”, and “hardware” are retained. These values are localized into user-friendly labels.
/// @author kongweiguang
fn serial_flow_options() -> Vec<SerialSelectOption<SerialFlowControl>> {
    [
        (
            SerialFlowControl::None,
            crate::locale::text("无流控", "None"),
        ),
        (
            SerialFlowControl::Software,
            crate::locale::text("软件流控", "Software flow control"),
        ),
        (
            SerialFlowControl::Hardware,
            crate::locale::text("硬件流控", "Hardware flow control"),
        ),
    ]
    .into_iter()
    .map(|(value, label)| SerialSelectOption { value, label })
    .collect()
}

/// For new SSH/SFTP connections, priority is given to password authentication. Existing configurations will be overwritten by the saved settings during editing. Other protocols remain unaffected.
/// @author kongweiguang
pub(super) fn default_authentication(protocol: RemoteProtocol) -> HostAuthenticationMode {
    match protocol {
        RemoteProtocol::Ssh | RemoteProtocol::Sftp | RemoteProtocol::Rdp => {
            HostAuthenticationMode::Password
        }
        RemoteProtocol::Telnet | RemoteProtocol::Serial => HostAuthenticationMode::Agent,
    }
}
