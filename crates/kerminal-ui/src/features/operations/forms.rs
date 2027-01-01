//! The operation form only collects inputs that have clear boundaries. Structured command parameters are not concatenated through the shell.
//!
//! @author kongweiguang

use gpui_kit::{
    AppContext as _, Context, Entity, SharedString, Subscription, Window,
    component::{
        input::{InputEvent, InputState},
        searchable_list::SearchableListItem,
        select::{SelectEvent, SelectState},
    },
};
use kerminal_application::operations::{ManagedPortForwardSnapshot, PortForwardDefinition};
use kerminal_domain::{
    identity::HostId,
    operations::{
        ForwardEndpoint, ForwardKind, ForwardState, PortForwardConfig, ProxyApplyScope,
        ProxyProtocol, RemoteAccessScope,
    },
};
use std::net::IpAddr;

use super::OperationsView;

/// The monitoring range supports semantic-based options. The input text only carries custom addresses, ensuring that the dropdown list matches the actual address being monitored. This helps prevent discrepancies between the displayed options and the actual requested addresses.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ForwardBindScope {
    Loopback,
    AllInterfaces,
    Custom,
}

impl ForwardBindScope {
    /// Known loops and addresses not specified are treated as fixed options. All other addresses are retained as explicitly designated by the user.
    ///
    /// @author kongweiguang
    pub(super) fn from_host(host: &str) -> Self {
        let host = host.trim();
        if host.eq_ignore_ascii_case("localhost") {
            return Self::Loopback;
        }
        match host.parse::<IpAddr>() {
            Ok(address) if address.is_loopback() => Self::Loopback,
            Ok(address) if address.is_unspecified() => Self::AllInterfaces,
            _ => Self::Custom,
        }
    }

    /// Fixed-range mappings are converted to standard addresses; empty custom drafts use the default loopback security settings defined in the main configuration.
    ///
    /// @author kongweiguang
    pub(super) fn resolve_host(self, custom_host: &str) -> String {
        match self {
            Self::Loopback => "127.0.0.1".to_owned(),
            Self::AllInterfaces => "0.0.0.0".to_owned(),
            Self::Custom => {
                let host = custom_host.trim();
                if host.is_empty() {
                    "127.0.0.1".to_owned()
                } else {
                    host.to_owned()
                }
            }
        }
    }
}

/// Keep the draft versions of local endpoints, host endpoints, and SOCKS endpoints that are independent of each other in the main list. This ensures that user inputs during scenario switching are not overwritten.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Eq)]
struct ForwardFormDrafts {
    local_bind_host: String,
    local_custom_bind_host: String,
    local_bind_scope: ForwardBindScope,
    local_listen_port: String,
    remote_bind_host: String,
    remote_custom_bind_host: String,
    remote_bind_scope: ForwardBindScope,
    remote_listen_port: String,
    host_target_host: String,
    host_target_port: String,
    local_target_host: String,
    local_target_port: String,
    local_socks_port: String,
}

impl ForwardFormDrafts {
    /// The initial values for both the port and target are consistent with those in the main configuration. The remote SOCKS server shares the same listening status as the remote service.
    ///
    /// @author kongweiguang
    fn main_defaults() -> Self {
        Self {
            local_bind_host: "127.0.0.1".to_owned(),
            local_custom_bind_host: "127.0.0.1".to_owned(),
            local_bind_scope: ForwardBindScope::Loopback,
            local_listen_port: "15432".to_owned(),
            remote_bind_host: "127.0.0.1".to_owned(),
            remote_custom_bind_host: "127.0.0.1".to_owned(),
            remote_bind_scope: ForwardBindScope::Loopback,
            remote_listen_port: "18080".to_owned(),
            host_target_host: "127.0.0.1".to_owned(),
            host_target_port: "5432".to_owned(),
            local_target_host: "127.0.0.1".to_owned(),
            local_target_port: "3000".to_owned(),
            local_socks_port: "1080".to_owned(),
        }
    }
}

/// The drop-down options carry stable semantic values. The displayed labels are only used for display and search purposes in both Chinese and English.
///
/// @author kongweiguang
#[derive(Clone)]
pub(super) struct ForwardBindScopeOption {
    scope: ForwardBindScope,
    label: SharedString,
}

impl SearchableListItem for ForwardBindScopeOption {
    type Value = ForwardBindScope;

    /// Instructions for using search and accessibility technologies should be provided in a comprehensive manner, to avoid any confusion caused by individual address numbers.
    ///
    /// @author kongweiguang
    fn title(&self) -> SharedString {
        self.label.clone()
    }

    /// The selector hands over the range enumeration to the form, instead of attempting to reverse-parse the localized text.
    ///
    /// @author kongweiguang
    fn value(&self) -> &Self::Value {
        &self.scope
    }
}

/// The listening range options are consistent with those in the main form. Fixed options use secure and predictable binding addresses.
///
/// @author kongweiguang
fn forward_bind_scope_options() -> Vec<ForwardBindScopeOption> {
    [
        (
            ForwardBindScope::Loopback,
            crate::locale::text("仅本机 (127.0.0.1)", "Local only (127.0.0.1)"),
        ),
        (
            ForwardBindScope::AllInterfaces,
            crate::locale::text("全部接口 (0.0.0.0)", "All interfaces (0.0.0.0)"),
        ),
        (
            ForwardBindScope::Custom,
            crate::locale::text("自定义地址", "Custom address"),
        ),
    ]
    .into_iter()
    .map(|(scope, label)| ForwardBindScopeOption { scope, label })
    .collect()
}

/// The input control is persisted after its first rendering, preventing loss of the port or session name during re-drawing operations.
pub(super) struct OperationsInputs {
    pub(super) container_search: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
    pub(super) tmux_name: Entity<InputState>,
    pub(super) tmux_working_directory: Entity<InputState>,
    pub(super) tmux_rename: Entity<InputState>,
    pub(super) forward_name: Entity<InputState>,
    pub(super) forward_bind_scope: Entity<SelectState<Vec<ForwardBindScopeOption>>>,
    pub(super) forward_bind_host: Entity<InputState>,
    pub(super) forward_bind_port: Entity<InputState>,
    pub(super) forward_destination_host: Entity<InputState>,
    pub(super) forward_destination_port: Entity<InputState>,
    forward_drafts: ForwardFormDrafts,
    pub(super) forward_form_open: bool,
}

impl OperationsInputs {
    /// Before a form is closed, archived, or reopened, the port forwarding draft should be cleared to prevent any remaining drafts from causing issues during window migration.
    ///
    /// @author kongweiguang
    pub(super) fn reset_forward_drafts(&mut self) {
        self.forward_drafts = ForwardFormDrafts::main_defaults();
    }

    /// Window migration is only prevented when the port forwarding configuration page is actually
    /// enabled. The pop-up window for creating or renaming a tmux session is directly controlled by
    /// `OperationsView::window_transfer_blocked` through the gate mechanism, thereby avoiding the
    /// possibility of leaving any pre-filled text behind after closing the pop-up window, which
    /// could potentially lock out window migration permanently.
    ///
    /// @author kongweiguang
    pub(super) fn window_transfer_blocked(&self, _cx: &gpui_kit::App) -> bool {
        self.forward_form_open
    }

    /// It only replaces the placeholder of the existing controls. The entity and subscriptions remain unchanged, and the draft state as well as the focus are still maintained by the original input state.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_locale(&self, window: &mut Window, cx: &mut Context<OperationsView>) {
        let bind_scope = self
            .forward_bind_scope
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or(ForwardBindScope::Loopback);
        self.forward_bind_scope.update(cx, |select, cx| {
            select.set_items(forward_bind_scope_options(), window, cx);
            select.set_selected_value(&bind_scope, window, cx);
        });
        self.container_search.update(cx, |state, cx| {
            state.set_placeholder(container_search_placeholder(), window, cx);
        });
        self.tmux_name.update(cx, |state, cx| {
            state.set_placeholder(
                crate::locale::text("tmux session 名称", "tmux session name"),
                window,
                cx,
            );
        });
        self.tmux_working_directory.update(cx, |state, cx| {
            state.set_placeholder(
                crate::locale::text("工作目录（可选）", "Working directory (optional)"),
                window,
                cx,
            );
        });
        self.tmux_rename.update(cx, |state, cx| {
            state.set_placeholder(
                crate::locale::text("新的 session 名称", "New session name"),
                window,
                cx,
            );
        });
        self.forward_name.update(cx, |state, cx| {
            state.set_placeholder(forward_name_placeholder(), window, cx);
        });
    }
}

/// The placeholder text for the container search input field should be defined separately to prevent text drift during initialization or language changes.
///
/// @author kongweiguang
pub(super) fn container_search_placeholder() -> SharedString {
    crate::locale::text(
        "搜索应用、服务、镜像、端口或 ID",
        "Search projects, services, images, ports, or IDs",
    )
}

/// The placeholder text is for the tunnel name input field. It indicates that leaving it empty will allow the system to automatically assign a name, thereby reducing the burden of filling in the information during the first creation.
///
/// @author kongweiguang
pub(super) fn forward_name_placeholder() -> SharedString {
    crate::locale::text("可选，留空自动命名", "Optional, auto-named if empty")
}

/// Form field errors are returned in a stable format to prevent unvalidated inputs from being sent to remote use cases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OperationsFormError {
    EmptyProgram,
    InvalidProgram,
    InvalidArgument,
    MissingSshHost,
    InvalidForwardName,
    InvalidBindEndpoint,
    InvalidDestinationEndpoint,
    MissingDestination,
}

impl OperationsFormError {
    /// The error message indicates the direction of repair. It ensures that no errors related to infrastructure or special characters in input are exposed.
    pub(super) fn message(self) -> String {
        let (zh, en) = match self {
            Self::EmptyProgram => (
                "请输入容器内可执行程序。",
                "Enter a program inside the container.",
            ),
            Self::InvalidProgram => (
                "程序名不能包含空白或控制字符。",
                "The program cannot contain whitespace or control characters.",
            ),
            Self::InvalidArgument => (
                "参数不能包含控制字符。",
                "Arguments cannot contain control characters.",
            ),
            Self::MissingSshHost => (
                "端口转发需要先选择明确的 SSH 主机。",
                "Select an explicit SSH host before creating a forward.",
            ),
            Self::InvalidForwardName => (
                "请填写不含控制字符的转发名称。",
                "Enter a forward name without control characters.",
            ),
            Self::InvalidBindEndpoint => (
                "监听地址或端口无效，端口需在 1–65535 之间。",
                "The listen address or port is invalid; port must be between 1 and 65535.",
            ),
            Self::InvalidDestinationEndpoint => (
                "目标地址或端口无效，端口需在 1–65535 之间。",
                "The destination address or port is invalid; port must be between 1 and 65535.",
            ),
            Self::MissingDestination => (
                "此类型需要填写目标地址和端口。",
                "This forward type requires a destination endpoint.",
            ),
        };
        crate::locale::text(zh, en).to_string()
    }
}

/// Events related to the visibility of the port forwarding configuration form. The entered entities remain in the “Inputs” section, and do not reappear when the page is switched between pages.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ForwardFormTransition {
    Add,
    Cancel,
    CreateSucceeded,
    CreateFailed,
}

/// Only the visibility status of the list/form is changed. If it fails, the draft remains. If successful or cancel is clicked, the list is returned.
///
/// @author kongweiguang
pub(super) fn next_forward_form_open(
    currently_open: bool,
    transition: ForwardFormTransition,
) -> bool {
    match transition {
        ForwardFormTransition::Add => true,
        ForwardFormTransition::Cancel | ForwardFormTransition::CreateSucceeded => false,
        ForwardFormTransition::CreateFailed => currently_open,
    }
}

impl OperationsView {
    /// The input and Enter operations for subscription are only created once and are held by the view. It is necessary to confirm that the entry retains the original target and any unknown data, while also checking the gate.
    ///
    /// @author kongweiguang
    pub(super) fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.inputs.is_some() {
            return;
        }
        let container_search =
            cx.new(|cx| InputState::new(window, cx).placeholder(container_search_placeholder()));
        let search_subscription = cx.subscribe(&container_search, |view, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                view.container_search = input.read(cx).value().to_string();
                cx.notify();
            }
        });
        let forward_bind_host = cx.new(|cx| InputState::new(window, cx));
        let bind_host_change_subscription =
            cx.subscribe(&forward_bind_host, |view, input, event, cx| {
                if matches!(event, InputEvent::Change) {
                    let custom_scope = view.inputs.as_ref().is_some_and(|inputs| {
                        inputs
                            .forward_bind_scope
                            .read(cx)
                            .selected_value()
                            .is_some_and(|scope| *scope == ForwardBindScope::Custom)
                    });
                    if custom_scope {
                        let host = input.read(cx).value().to_string();
                        if let Some(inputs) = view.inputs.as_mut() {
                            match view.forward_kind {
                                ForwardKind::Local | ForwardKind::Dynamic => {
                                    inputs.forward_drafts.local_custom_bind_host = host;
                                }
                                ForwardKind::Remote | ForwardKind::RemoteDynamic => {
                                    inputs.forward_drafts.remote_custom_bind_host = host;
                                }
                            }
                        }
                    }
                    cx.notify();
                }
            });
        let forward_bind_scope = cx.new(|cx| {
            SelectState::new(
                forward_bind_scope_options(),
                Some(gpui_kit::component::IndexPath::new(0)),
                window,
                cx,
            )
        });
        let bind_scope_subscription = cx.subscribe_in(
            &forward_bind_scope,
            window,
            |view, _, event: &SelectEvent<Vec<ForwardBindScopeOption>>, window, cx| {
                let SelectEvent::Confirm(Some(scope)) = event else {
                    return;
                };
                let Some(inputs) = view.inputs.as_ref() else {
                    return;
                };
                let current_host = inputs
                    .forward_bind_host
                    .update(cx, |state, _| state.value().to_string());
                let next_host = if *scope == ForwardBindScope::Custom {
                    match view.forward_kind {
                        ForwardKind::Local | ForwardKind::Dynamic => {
                            inputs.forward_drafts.local_custom_bind_host.clone()
                        }
                        ForwardKind::Remote | ForwardKind::RemoteDynamic => {
                            inputs.forward_drafts.remote_custom_bind_host.clone()
                        }
                    }
                } else {
                    scope.resolve_host(&current_host)
                };
                inputs
                    .forward_bind_host
                    .update(cx, |state, cx| state.set_value(next_host, window, cx));
                cx.notify();
            },
        );
        let mut inputs = OperationsInputs {
            container_search,
            _subscriptions: vec![
                search_subscription,
                bind_scope_subscription,
                bind_host_change_subscription,
            ],
            tmux_name: cx.new(|cx| {
                InputState::new(window, cx).placeholder(crate::locale::text(
                    "tmux session 名称",
                    "tmux session name",
                ))
            }),
            tmux_working_directory: cx.new(|cx| {
                InputState::new(window, cx).placeholder(crate::locale::text(
                    "工作目录（可选）",
                    "Working directory (optional)",
                ))
            }),
            tmux_rename: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(crate::locale::text("新的 session 名称", "New session name"))
            }),
            forward_name: cx
                .new(|cx| InputState::new(window, cx).placeholder(forward_name_placeholder())),
            forward_bind_scope,
            forward_bind_host,
            forward_bind_port: cx.new(|cx| InputState::new(window, cx)),
            forward_destination_host: cx.new(|cx| InputState::new(window, cx)),
            forward_destination_port: cx.new(|cx| InputState::new(window, cx)),
            forward_drafts: ForwardFormDrafts::main_defaults(),
            forward_form_open: false,
        };
        // The change in the tmux window title must be reflected immediately, to prevent the submission button from remaining disabled due to the previous value being retained.
        for input in [inputs.tmux_name.clone(), inputs.tmux_rename.clone()] {
            inputs
                ._subscriptions
                .push(cx.subscribe(&input, |_, _, event, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                }));
        }
        for input in [
            inputs.tmux_name.clone(),
            inputs.tmux_working_directory.clone(),
            inputs.tmux_rename.clone(),
            inputs.forward_name.clone(),
            inputs.forward_bind_host.clone(),
            inputs.forward_bind_port.clone(),
            inputs.forward_destination_host.clone(),
            inputs.forward_destination_port.clone(),
        ] {
            inputs
                ._subscriptions
                .push(cx.subscribe(&input, |view, _, event, cx| {
                    if !matches!(
                        event,
                        InputEvent::PressEnter {
                            secondary: false,
                            shift: false
                        }
                    ) {
                        return;
                    }
                    if view.tmux_dialog_context.is_some()
                        || view
                            .inputs
                            .as_ref()
                            .is_some_and(|inputs| inputs.forward_form_open)
                    {
                        view.confirm_root_confirmation(cx);
                    }
                }));
        }
        self.inputs = Some(inputs);
    }

    /// Before changing the session name, initialize the input entities explicitly and restore the current target name.
    pub(super) fn prepare_tmux_rename(
        &mut self,
        session_id: String,
        session_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_inputs(window, cx);
        if let Some(inputs) = &self.inputs {
            inputs.tmux_rename.update(cx, |state, cx| {
                state.set_value(session_name, window, cx);
            });
        }
        self.tmux_rename_target = Some(session_id);
        cx.notify();
    }

    /// When a new form is created, all previous drafts are cleared, and the SSH HostId value remains frozen. Even if the target column is switched between different forms, the definition of the SSH HostId still remains unchanged.
    ///
    /// @author kongweiguang
    pub(crate) fn prepare_forward_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.forward_save_pending.is_some() {
            return;
        }
        let Some(add_host_expected) = super::resolve_forward_add_host(
            self.tool_rail_target.as_ref(),
            self.host_target.as_ref(),
        ) else {
            return;
        };
        self.ensure_inputs(window, cx);
        if let Some(inputs) = self.inputs.as_ref() {
            inputs
                .forward_name
                .update(cx, |state, cx| state.set_value(String::new(), window, cx));
            if let Some(inputs) = self.inputs.as_mut() {
                inputs.forward_drafts = ForwardFormDrafts::main_defaults();
                inputs.forward_form_open =
                    next_forward_form_open(inputs.forward_form_open, ForwardFormTransition::Add);
            }
        }
        self.forward_kind = ForwardKind::Local;
        self.restore_forward_form_draft(ForwardKind::Local, window, cx);
        self.forward_edit_expected = None;
        self.forward_edit_was_active = false;
        self.forward_edit_transient_id = None;
        self.forward_add_host_expected = Some(add_host_expected);
        self.forward_form_error = None;
        self.forward_save_pending = None;
        self.compose_pending_down = None;
        self.compose_pending_context = None;
        self.confirmed_compose_down = None;
        self.forward_pending_delete = None;
        self.status = None;
        self.status_is_success = false;
        cx.emit(super::OperationsEvent::RootConfirmationChanged);
        cx.notify();
    }

    /// Editing is only allowed for the original host and with the original ID. The values of
    /// reserved fields should be set before displaying the form, to prevent implicit re-binding
    /// during editing. Resetting the draft at the beginning helps to avoid residual effects from
    /// previous edits affecting other types of operations and window migrations. Recording the
    /// original operating state is necessary to prevent items that have been stopped from being
    /// restarted unexpectedly.
    ///
    /// @author kongweiguang
    pub(super) fn prepare_forward_edit(
        &mut self,
        forward: ManagedPortForwardSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.forward_save_pending.is_some() {
            return;
        }
        self.ensure_inputs(window, cx);
        if let Some(inputs) = self.inputs.as_mut() {
            inputs.reset_forward_drafts();
        }
        if let Some(inputs) = self.inputs.as_ref() {
            let config = &forward.forward.config;
            inputs.forward_name.update(cx, |state, cx| {
                state.set_value(config.name.clone(), window, cx)
            });
            inputs.forward_bind_host.update(cx, |state, cx| {
                state.set_value(config.bind.host.clone(), window, cx)
            });
            inputs.forward_bind_scope.update(cx, |select, cx| {
                select.set_selected_value(
                    &ForwardBindScope::from_host(&config.bind.host),
                    window,
                    cx,
                );
            });
            inputs.forward_bind_port.update(cx, |state, cx| {
                state.set_value(config.bind.port.get().to_string(), window, cx)
            });
            let (destination_host, destination_port) = config.destination.as_ref().map_or_else(
                || (String::new(), String::new()),
                |destination| (destination.host.clone(), destination.port.get().to_string()),
            );
            inputs.forward_destination_host.update(cx, |state, cx| {
                state.set_value(destination_host, window, cx)
            });
            inputs.forward_destination_port.update(cx, |state, cx| {
                state.set_value(destination_port, window, cx)
            });
            if let Some(inputs) = self.inputs.as_mut() {
                inputs.forward_form_open = true;
            }
            self.forward_kind = config.kind;
            self.forward_edit_was_active = matches!(
                forward.forward.state,
                ForwardState::Active | ForwardState::Starting
            );
            self.forward_edit_transient_id =
                (!forward.persistent).then(|| forward.forward.id.clone());
            self.forward_edit_expected = Some(PortForwardDefinition {
                id: forward.forward.id.clone(),
                config: config.clone(),
            });
            self.forward_add_host_expected = None;
            self.forward_form_error = None;
            self.forward_save_pending = None;
            self.compose_pending_down = None;
            self.compose_pending_context = None;
            self.confirmed_compose_down = None;
            self.forward_pending_delete = None;
            self.status = None;
            self.status_is_success = false;
            cx.emit(super::OperationsEvent::RootConfirmationChanged);
            cx.notify();
        }
        self.capture_forward_form_draft(forward.forward.config.kind, cx);
    }

    /// The dropdown menu for the listening range is the only source of request semantics. Empty entries are only mapped to masked host names and SSH flags during submission.
    ///
    /// @author kongweiguang
    pub(super) fn input_value(&self, input: &Entity<InputState>, cx: &mut Context<Self>) -> String {
        let value = input.update(cx, |state, _| state.value().to_string());
        let Some(inputs) = self.inputs.as_ref().filter(|inputs| {
            inputs.forward_bind_host.entity_id() == input.entity_id()
                || inputs.forward_name.entity_id() == input.entity_id()
        }) else {
            return value;
        };
        if inputs.forward_name.entity_id() == input.entity_id() {
            if value.trim().is_empty() {
                let Some(host_id) = self.forward_form_host_id() else {
                    return value;
                };
                let host_name = self.host_display_label(&host_id);
                return default_forward_name(&host_name, self.forward_kind);
            }
            return value;
        }
        let scope = inputs
            .forward_bind_scope
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or_else(|| ForwardBindScope::from_host(&value));
        scope.resolve_host(&value)
    }

    /// Save the current endpoint before switching the forwarding type. The target type will revert to its default value or the unsubmitted drafts.
    ///
    /// @author kongweiguang
    pub(super) fn switch_forward_kind(
        &mut self,
        next_kind: ForwardKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.forward_kind == next_kind {
            return;
        }
        self.capture_forward_form_draft(self.forward_kind, cx);
        self.forward_kind = next_kind;
        self.restore_forward_form_draft(next_kind, window, cx);
        cx.notify();
    }

    /// Only syncs the drafts when each type of forwarding uses the same set of endpoints. The remote-R/SOCKS shares the host listening address values.
    ///
    /// @author kongweiguang
    fn capture_forward_form_draft(&mut self, kind: ForwardKind, cx: &mut Context<Self>) {
        let Some(inputs) = self.inputs.as_ref() else {
            return;
        };
        let bind_host = inputs
            .forward_bind_host
            .update(cx, |state, _| state.value().to_string());
        let bind_port = inputs
            .forward_bind_port
            .update(cx, |state, _| state.value().to_string());
        let bind_scope = inputs
            .forward_bind_scope
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or(ForwardBindScope::from_host(&bind_host));
        let destination_host = inputs
            .forward_destination_host
            .update(cx, |state, _| state.value().to_string());
        let destination_port = inputs
            .forward_destination_port
            .update(cx, |state, _| state.value().to_string());
        let Some(inputs) = self.inputs.as_mut() else {
            return;
        };
        let drafts = &mut inputs.forward_drafts;

        match kind {
            ForwardKind::Local => {
                drafts.local_bind_host = bind_host;
                if bind_scope == ForwardBindScope::Custom {
                    drafts.local_custom_bind_host = drafts.local_bind_host.clone();
                }
                drafts.local_bind_scope = bind_scope;
                drafts.local_listen_port = bind_port;
                drafts.host_target_host = destination_host;
                drafts.host_target_port = destination_port;
            }
            ForwardKind::Remote => {
                drafts.remote_bind_host = bind_host;
                if bind_scope == ForwardBindScope::Custom {
                    drafts.remote_custom_bind_host = drafts.remote_bind_host.clone();
                }
                drafts.remote_bind_scope = bind_scope;
                drafts.remote_listen_port = bind_port;
                drafts.local_target_host = destination_host;
                drafts.local_target_port = destination_port;
            }
            ForwardKind::Dynamic => {
                drafts.local_bind_host = bind_host;
                if bind_scope == ForwardBindScope::Custom {
                    drafts.local_custom_bind_host = drafts.local_bind_host.clone();
                }
                drafts.local_bind_scope = bind_scope;
                drafts.local_socks_port = bind_port;
            }
            ForwardKind::RemoteDynamic => {
                drafts.remote_bind_host = bind_host;
                if bind_scope == ForwardBindScope::Custom {
                    drafts.remote_custom_bind_host = drafts.remote_bind_host.clone();
                }
                drafts.remote_bind_scope = bind_scope;
                drafts.remote_listen_port = bind_port;
            }
        }
    }

    /// Restores the independent draft corresponding to the current type. The shared remote listener remains consistent with the remote SOCKS configuration.
    ///
    /// @author kongweiguang
    fn restore_forward_form_draft(
        &mut self,
        kind: ForwardKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(inputs) = self.inputs.as_ref() else {
            return;
        };
        let drafts = inputs.forward_drafts.clone();
        let (bind_host, bind_scope, bind_port, destination_host, destination_port) = match kind {
            ForwardKind::Local => (
                drafts.local_bind_host,
                drafts.local_bind_scope,
                drafts.local_listen_port,
                drafts.host_target_host,
                drafts.host_target_port,
            ),
            ForwardKind::Remote => (
                drafts.remote_bind_host,
                drafts.remote_bind_scope,
                drafts.remote_listen_port,
                drafts.local_target_host,
                drafts.local_target_port,
            ),
            ForwardKind::Dynamic => (
                drafts.local_bind_host,
                drafts.local_bind_scope,
                drafts.local_socks_port,
                String::new(),
                String::new(),
            ),
            ForwardKind::RemoteDynamic => (
                drafts.remote_bind_host,
                drafts.remote_bind_scope,
                drafts.remote_listen_port,
                String::new(),
                String::new(),
            ),
        };
        inputs
            .forward_bind_host
            .update(cx, |state, cx| state.set_value(bind_host, window, cx));
        inputs
            .forward_bind_port
            .update(cx, |state, cx| state.set_value(bind_port, window, cx));
        inputs.forward_bind_scope.update(cx, |select, cx| {
            select.set_selected_value(&bind_scope, window, cx)
        });
        inputs.forward_destination_host.update(cx, |state, cx| {
            state.set_value(destination_host, window, cx)
        });
        inputs.forward_destination_port.update(cx, |state, cx| {
            state.set_value(destination_port, window, cx)
        });
    }
}

/// Empty names follow the same naming convention as those in the “main” section. For remote dynamic SOCKS connections, OpenSSH uses the `-R` identifier to distinguish them.
///
/// @author kongweiguang
pub(super) fn default_forward_name(host_name: &str, kind: ForwardKind) -> String {
    let flag = match kind {
        ForwardKind::Local => "-L",
        ForwardKind::Remote | ForwardKind::RemoteDynamic => "-R",
        ForwardKind::Dynamic => "-D",
    };
    format!("{} {flag}", host_name.trim())
}

/// Verify the boundaries between the container program and the argv array, to prevent mistakenly interpreting entire lines of user input as shell commands.
pub(super) fn container_command(
    program: &str,
    arguments: Vec<String>,
) -> Result<Vec<String>, OperationsFormError> {
    let program = program.trim();
    if program.is_empty() {
        return Err(OperationsFormError::EmptyProgram);
    }
    if program.chars().any(char::is_whitespace) || program.chars().any(char::is_control) {
        return Err(OperationsFormError::InvalidProgram);
    }
    if arguments
        .iter()
        .any(|argument| argument.chars().any(char::is_control))
    {
        return Err(OperationsFormError::InvalidArgument);
    }
    let mut command = Vec::with_capacity(arguments.len() + 1);
    command.push(program.to_owned());
    command.extend(arguments);
    Ok(command)
}

/// The four types of port forwarding involve sharing a verified configuration. For remote monitoring, it is recommended to use the loopback range by default.
pub(super) fn forward_config(
    host_id: Option<HostId>,
    name: &str,
    kind: ForwardKind,
    bind_host: &str,
    bind_port: &str,
    destination_host: &str,
    destination_port: &str,
) -> Result<PortForwardConfig, OperationsFormError> {
    let host_id = host_id.ok_or(OperationsFormError::MissingSshHost)?;
    let name = name.trim();
    if name.is_empty() || name.chars().any(char::is_control) {
        return Err(OperationsFormError::InvalidForwardName);
    }
    let bind = endpoint(
        bind_host,
        bind_port,
        OperationsFormError::InvalidBindEndpoint,
    )?;
    let dynamic = matches!(kind, ForwardKind::Dynamic | ForwardKind::RemoteDynamic);
    let destination = if dynamic {
        None
    } else if destination_host.trim().is_empty() && destination_port.trim().is_empty() {
        return Err(OperationsFormError::MissingDestination);
    } else {
        Some(endpoint(
            destination_host,
            destination_port,
            OperationsFormError::InvalidDestinationEndpoint,
        )?)
    };
    let remote_access_scope = remote_access_scope(kind, bind_host);
    Ok(PortForwardConfig {
        host_id,
        name: name.to_owned(),
        kind,
        bind,
        destination,
        proxy_protocol: dynamic.then_some(ProxyProtocol::Socks5),
        remote_access_scope,
        proxy_apply_scope: ProxyApplyScope::None,
    })
}

/// The remote listening range is determined based on the bind address provided by the user. This ensures that the Loopback metadata aligns properly with the external listening addresses.
///
/// @author kongweiguang
fn remote_access_scope(kind: ForwardKind, bind_host: &str) -> Option<RemoteAccessScope> {
    if !matches!(kind, ForwardKind::Remote | ForwardKind::RemoteDynamic) {
        return None;
    }
    if bind_host.trim().eq_ignore_ascii_case("localhost") {
        return Some(RemoteAccessScope::Loopback);
    }
    let Ok(address) = bind_host.trim().parse::<IpAddr>() else {
        return Some(RemoteAccessScope::Custom);
    };
    Some(match address {
        IpAddr::V4(address) if address.is_loopback() => RemoteAccessScope::Loopback,
        IpAddr::V6(address) if address.is_loopback() => RemoteAccessScope::Loopback,
        IpAddr::V4(address) if address.is_unspecified() => RemoteAccessScope::AllInterfaces,
        IpAddr::V6(address) if address.is_unspecified() => RemoteAccessScope::AllInterfaces,
        IpAddr::V4(address) if address.is_private() => RemoteAccessScope::PrivateNetwork,
        IpAddr::V6(address) if address.segments()[0] & 0xfe00 == 0xfc00 => {
            RemoteAccessScope::PrivateNetwork
        }
        _ => RemoteAccessScope::Custom,
    })
}

/// Endpoints only accept explicit host names and non-zero 16-bit port numbers. The default listening range is not dynamically determined, and clear errors are returned based on whether the request comes from the listener side or the target side.
///
/// @author kongweiguang
fn endpoint(
    host: &str,
    port: &str,
    error_kind: OperationsFormError,
) -> Result<ForwardEndpoint, OperationsFormError> {
    let port = port.trim().parse::<u16>().map_err(|_| error_kind)?;
    ForwardEndpoint::new(host, port).map_err(|_| error_kind)
}

#[cfg(test)]
#[path = "../../../tests/unit/operations_forms.rs"]
mod tests;
