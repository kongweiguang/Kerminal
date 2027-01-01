//! A compact list of SSH port forwarding settings, along with the root modal form.
//!
//! @author kongweiguang

use super::super::forms::{ForwardBindScope, ForwardBindScopeOption};
use super::super::proxy_panel::{ProxyForwardActionState, ProxyReviewScript};
use super::super::state::SectionPhase;
use super::super::{OperationsEvent, OperationsView};
use super::{localized_text, section_page};
use crate::theme::ThemeTokens;
use crate::ui_button::icon_button;
use gpui_kit::{
    AnyElement, ClickEvent, Context, ElementId, Entity, Hsla, IntoElement, Pixels, SharedString,
    Window,
    assets::IconName,
    base::Button as BaseButton,
    component::{
        ActiveTheme as _, Disableable, Icon,
        button::{Button, ButtonVariants},
        input::Input,
        menu::{DropdownMenu as _, PopupMenuItem},
        scroll::ScrollableElement as _,
        select::Select,
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px, relative,
};
use kerminal_application::PublicErrorCode;
use kerminal_application::operations::ManagedPortForwardSnapshot;
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::identity::HostId;
use kerminal_domain::operations::{ForwardKind, ForwardState};
use std::net::IpAddr;

#[path = "forwarding_proxy_scripts.rs"]
mod proxy_scripts;

/// The actions within the tunnel are uniformly executed using `ui_button::icon_button`; additionally, the dimensions of the shared controls are utilized to prevent changes in the hit area during expansion or state transitions.
///
/// @author kongweiguang
fn forward_action_button(
    theme: ThemeTokens,
    id: impl Into<ElementId>,
    icon: IconName,
    label: impl Into<SharedString>,
) -> Button {
    let label = label.into();
    icon_button(id, icon, label.clone())
        .w(theme.metrics.control_height)
        .h(theme.metrics.control_height)
        .rounded(theme.control_radius)
        .tooltip(label)
}

/// The clipboard results are confirmed through read-back. If successful, the operation is not interrupted; if failed, it is temporarily reported to the workspace for notification.
///
/// @author kongweiguang
fn copy_forward_text(value: &str, cx: &mut Context<OperationsView>) {
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(value.to_owned()));
    let verified = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .is_some_and(|text| text == value);
    if !verified {
        cx.emit(OperationsEvent::ForwardError {
            message: crate::locale::text(
                "无法核对剪贴板结果，请重试。",
                "Clipboard could not be verified; retry.",
            )
            .to_string(),
        });
    }
}

use super::super::forms::forward_name_placeholder;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ForwardProxyAction {
    Apply,
    Restore,
    Reconcile,
}

/// Use the same action vocabulary for both projection menus and independent recovery options. This ensures that different operations are represented by similar wording, avoiding confusion between different states.
///
/// @author kongweiguang
fn forward_proxy_action_label(action: ForwardProxyAction) -> SharedString {
    match action {
        ForwardProxyAction::Apply => {
            crate::locale::text("应用到当前终端", "Apply to current terminal")
        }
        ForwardProxyAction::Restore => {
            crate::locale::text("恢复当前终端代理", "Restore current terminal proxy")
        }
        ForwardProxyAction::Reconcile => {
            crate::locale::text("核对当前终端代理", "Check current terminal proxy")
        }
    }
}

/// The icons in the proxy action menu correspond one-to-one with the respective actions. This allows for quick identification of applications, restores, and verifications within the narrow menu structure.
///
/// @author kongweiguang
fn forward_proxy_action_icon(action: ForwardProxyAction) -> IconName {
    match action {
        ForwardProxyAction::Apply => IconName::Terminal,
        ForwardProxyAction::Restore => IconName::Undo2,
        ForwardProxyAction::Reconcile => IconName::RefreshCw,
    }
}

/// The menu item “View scripts based on the shell’s locale” has been unified. This eliminates the need for duplicate definitions of SOCKS settings for remote/local environments.
///
/// @author kongweiguang
fn forward_profile_script_menu_item(
    entity: gpui_kit::Entity<OperationsView>,
    expected: ManagedPortForwardSnapshot,
    menu_generation: u64,
    disabled: bool,
) -> PopupMenuItem {
    PopupMenuItem::new(crate::locale::text(
        "按 Shell 方言查看脚本",
        "View script by shell dialect",
    ))
    .icon(IconName::FileCode)
    .disabled(disabled)
    .on_click(move |_, _, app| {
        entity.update(app, |view, cx| {
            if !forward_menu_target_is_current(view, &expected, menu_generation) || view.busy {
                return;
            }
            if let Some(panel) = view.proxy_panel.clone() {
                panel.update(cx, |panel, cx| {
                    panel.request_profile_script_for_forward(expected.forward.id.clone(), cx);
                });
            }
        });
    })
}

/// Unify the "Cancel in Progress Proxy" menu item, ensuring that remote/local SOCKS cancel messages are consistent with the disabled state.
///
/// @author kongweiguang
fn forward_cancel_proxy_menu_item(
    entity: gpui_kit::Entity<OperationsView>,
    proxy_cancel_requested: bool,
) -> PopupMenuItem {
    PopupMenuItem::new(if proxy_cancel_requested {
        crate::locale::text("正在取消代理…", "Cancelling proxy…")
    } else {
        crate::locale::text("取消进行中代理", "Cancel proxy operation")
    })
    .icon(IconName::X)
    .disabled(proxy_cancel_requested)
    .on_click(move |_, _, app| {
        entity.update(app, |view, cx| {
            if let Some(panel) = view.proxy_panel.clone() {
                panel.update(cx, |panel, cx| panel.request_cancel(cx));
            }
        });
    })
}

/// The menu can remain open during changes in the status of the terminal or proxy. When clicked, it will reassign the original bindings and actions, preventing any interference with other processes.
///
/// @author kongweiguang
fn execute_forward_proxy_action(
    view: &mut OperationsView,
    forward_id: &str,
    binding: Option<&UiSessionBinding>,
    action: ForwardProxyAction,
    cx: &mut Context<OperationsView>,
) {
    let Some(panel) = view.proxy_panel.clone() else {
        cx.emit(OperationsEvent::ForwardError {
            message: crate::locale::text(
                "当前终端代理暂不可用。",
                "Current terminal proxy is unavailable.",
            )
            .to_string(),
        });
        return;
    };
    let current = panel.read(cx);
    if current.current_session().map(|session| &session.binding) != binding
        || (action != ForwardProxyAction::Apply
            && current.current_recovery_forward_id() != Some(forward_id))
    {
        cx.emit(OperationsEvent::ForwardError {
            message: crate::locale::text(
                "当前终端已变化，请重新操作。",
                "The current terminal changed. Try again.",
            )
            .to_string(),
        });
        return;
    }
    let state = current.action_state_for_forward(forward_id);
    let eligible = match action {
        ForwardProxyAction::Apply => state.current_enabled,
        ForwardProxyAction::Restore => state.restore_current && !state.busy,
        ForwardProxyAction::Reconcile => state.reconcile_current && !state.busy,
    };
    if !eligible {
        let message = if action == ForwardProxyAction::Apply {
            state.current_reason
        } else {
            None
        }
        .unwrap_or_else(|| {
            crate::locale::text(
                "当前终端代理状态已变化，请重新操作。",
                "The current terminal proxy state changed. Try again.",
            )
        });
        cx.emit(OperationsEvent::ForwardError {
            message: message.to_string(),
        });
        return;
    }
    panel.update(cx, |panel, cx| match action {
        ForwardProxyAction::Apply => {
            panel.apply_to_current_forward(forward_id.to_owned(), cx);
        }
        ForwardProxyAction::Restore => panel.restore_current(cx),
        ForwardProxyAction::Reconcile => panel.reconcile_current(cx),
    });
}

/// Even when the original distribution channels disappear, these operations that have been verified will still be available. If a row already exists in the menu, only that row will remain available for selection.
///
/// @author kongweiguang
fn missing_forward_recovery_action(
    rows: &[ManagedPortForwardSnapshot],
    forward_id: &str,
    state: &ProxyForwardActionState,
) -> Option<ForwardProxyAction> {
    if rows.iter().any(|row| row.forward.id == forward_id) {
        return None;
    }
    if state.restore_current {
        Some(ForwardProxyAction::Restore)
    } else if state.reconcile_current {
        Some(ForwardProxyAction::Reconcile)
    } else {
        None
    }
}

/// The menu may be refreshed asynchronously across generations; only write operations that still exist in the original target generation are allowed.
///
/// @author kongweiguang
fn forward_menu_target_is_current(
    view: &OperationsView,
    expected: &ManagedPortForwardSnapshot,
    generation: u64,
) -> bool {
    view.active
        && view.target_generation == generation
        && view.forwards.data().is_some_and(|rows| {
            rows.iter().any(|row| {
                row.forward.id == expected.forward.id
                    && row.forward.config == expected.forward.config
                    && row.forward.state == expected.forward.state
                    && row.persistent == expected.persistent
            })
        })
}

/// The runtime manifest is used by global proxies; the right rail must filter by a fixed SSH host separately, and sessions of other hosts cannot be displayed.
///
/// @author kongweiguang
fn forward_matches_host(forward: &ManagedPortForwardSnapshot, host_id: Option<&HostId>) -> bool {
    host_id.is_some_and(|host_id| forward.forward.config.host_id == *host_id)
}

/// The four top-level cards in the form are evenly distributed among the four types of domain forwarding methods. This ensures that each type of forwarding method is represented by a separate card, thereby avoiding any confusion regarding the use of SOCKS proxies during secondary switching processes.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForwardScenarioCard {
    LocalForward,
    RemoteForward,
    LocalSocks,
    RemoteSocks,
}

/// Project each of the four domain types onto the four top-level scenario cards.
///
/// @author kongweiguang
fn forward_scenario_card(kind: ForwardKind) -> ForwardScenarioCard {
    match kind {
        ForwardKind::Local => ForwardScenarioCard::LocalForward,
        ForwardKind::Remote => ForwardScenarioCard::RemoteForward,
        ForwardKind::Dynamic => ForwardScenarioCard::LocalSocks,
        ForwardKind::RemoteDynamic => ForwardScenarioCard::RemoteSocks,
    }
}

/// The four scenario cards directly correspond to specific SSH forwarding methods, eliminating the need for additional secondary direction switches.
///
/// @author kongweiguang
fn forward_kind_for_scenario(scenario: ForwardScenarioCard) -> ForwardKind {
    match scenario {
        ForwardScenarioCard::LocalForward => ForwardKind::Local,
        ForwardScenarioCard::RemoteForward => ForwardKind::Remote,
        ForwardScenarioCard::LocalSocks => ForwardKind::Dynamic,
        ForwardScenarioCard::RemoteSocks => ForwardKind::RemoteDynamic,
    }
}

/// Directional arrows in the left-local and right-host topologies: `-L`/`-D` indicate movement to the right (down for narrow windows); `-R`/remote SOCKS indicates movement to the left (up for narrow windows).
///
/// @author kongweiguang
fn forward_topology_arrow(kind: ForwardKind, compact_layout: bool) -> IconName {
    let remote_to_local = matches!(kind, ForwardKind::Remote | ForwardKind::RemoteDynamic);
    match (compact_layout, remote_to_local) {
        (false, false) => IconName::ArrowRight,
        (false, true) => IconName::ArrowLeft,
        (true, false) => IconName::ArrowDown,
        (true, true) => IconName::ArrowUp,
    }
}

/// Project the four directional indicators into flow directions, and present this information along with two lines of text describing the OpenSSH parameters.
///
/// @author kongweiguang
fn forward_direction_labels(kind: ForwardKind) -> (SharedString, SharedString) {
    let (flow_zh, flow_en, option_zh, option_en) = match kind {
        ForwardKind::Local => ("本机 → 主机", "Local → host", "-L", "-L"),
        ForwardKind::Remote => ("主机 → 本机", "Host → local", "-R", "-R"),
        ForwardKind::Dynamic => ("本机 → 主机网络", "Local → host network", "-D", "-D"),
        ForwardKind::RemoteDynamic => (
            "主机 → 本机网络",
            "Host → local network",
            "remote -R SOCKS",
            "remote -R SOCKS",
        ),
    };
    (
        crate::locale::text(flow_zh, flow_en),
        crate::locale::text(option_zh, option_en),
    )
}

/// The compact type icon located on the left side of the tunnel heading serves as an alternative to the ambiguous icon, maintaining consistent visual alignment.
///
/// @author kongweiguang
fn forward_kind_badge(kind: ForwardKind) -> &'static str {
    match kind {
        ForwardKind::Local => "-L",
        ForwardKind::Remote => "-R",
        ForwardKind::Dynamic => "-D",
        ForwardKind::RemoteDynamic => "SOCKS",
    }
}

/// List sorting weights: Running, transitional, and abnormal tunnels are given priority for placement at the top of the list. Stopped items are placed at the bottom, while items of the same category are arranged in a stable order.
///
/// @author kongweiguang
fn forward_state_sort_rank(state: ForwardState) -> u8 {
    match state {
        ForwardState::Active => 0,
        ForwardState::Starting | ForwardState::Closing => 1,
        ForwardState::Failed => 2,
        ForwardState::Stopped => 3,
    }
}

/// The domain status is represented using semantic colors and standardized Chinese/English labels. The value `Stopped` is uniformly denoted as “Stopped”.
///
/// @author kongweiguang
fn forward_state_presentation(state: ForwardState, theme: ThemeTokens) -> (Hsla, SharedString) {
    match state {
        ForwardState::Active => (theme.success, crate::locale::text("运行中", "Running")),
        ForwardState::Starting => (theme.warning, crate::locale::text("启动中", "Starting")),
        ForwardState::Closing => (theme.warning, crate::locale::text("停止中", "Stopping")),
        ForwardState::Stopped => (theme.muted, crate::locale::text("已停止", "Stopped")),
        ForwardState::Failed => (theme.error, crate::locale::text("异常", "Failed")),
    }
}

/// The underlying error codes are mapped into human-readable descriptions, while the original machine-specific codes are not exposed to the user interface.
///
/// @author kongweiguang
fn forward_failure_reason(code: PublicErrorCode) -> SharedString {
    match code {
        PublicErrorCode::Invalid => crate::locale::text(
            "隧道配置无效，请检查监听或目标端口。",
            "Invalid tunnel configuration; check listen or target ports.",
        ),
        PublicErrorCode::NotFound => crate::locale::text(
            "未找到对应主机或隧道定义。",
            "Target host or tunnel definition was not found.",
        ),
        PublicErrorCode::Unsupported => crate::locale::text(
            "当前连接不支持该端口转发类型。",
            "This forwarding mode is not supported on the current connection.",
        ),
        PublicErrorCode::CapabilityNotSupported => crate::locale::text(
            "远端 SSH 服务端未启用转发能力。",
            "The remote SSH server does not allow this forwarding capability.",
        ),
        PublicErrorCode::Conflict => crate::locale::text(
            "监听端口已被占用或存在冲突的隧道。",
            "The listen port is already in use or conflicts with another tunnel.",
        ),
        PublicErrorCode::Cancelled => {
            crate::locale::text("隧道操作已取消。", "Tunnel operation was cancelled.")
        }
        PublicErrorCode::Infrastructure => crate::locale::text(
            "SSH 通道或网络连接异常中断。",
            "The SSH channel or network connection failed.",
        ),
        PublicErrorCode::OutcomeUnknown => crate::locale::text(
            "隧道状态尚未确认，请刷新列表核对。",
            "Tunnel outcome is unknown; refresh the list to verify.",
        ),
        PublicErrorCode::AuthenticationFailed => crate::locale::text(
            "SSH 身份认证失败，请检查主机凭据。",
            "SSH authentication failed; check host credentials.",
        ),
        PublicErrorCode::Timeout => crate::locale::text(
            "建立转发或远端监听超时。",
            "Establishing the forward or remote listener timed out.",
        ),
        PublicErrorCode::RemoteExit => crate::locale::text(
            "远端 SSH 会话已关闭，转发已终止。",
            "The remote SSH session closed and terminated the forward.",
        ),
        PublicErrorCode::ConfigurationCorrupt => crate::locale::text(
            "主机或隧道配置损坏，请检查配置文件。",
            "Host or tunnel configuration is corrupt; check config files.",
        ),
    }
}

/// It is necessary to distinguish between cases where the data is loaded for the first time, failures during the first load, and scenarios where there is data available. This helps prevent situations where the interface appears blank due to failed initial loading.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForwardListViewState {
    InitialLoading,
    InitialFailed,
    Empty,
    Populated,
}

/// Determine the text projection based on existing snapshots and the reading phase; never use error states or placeholder to replace lists when there are existing snapshots.
///
/// @author kongweiguang
fn forward_list_view_state(
    has_data: bool,
    filtered_is_empty: bool,
    phase: SectionPhase,
) -> ForwardListViewState {
    if !has_data {
        return match phase {
            SectionPhase::Failed | SectionPhase::Cancelled => ForwardListViewState::InitialFailed,
            SectionPhase::NotLoaded | SectionPhase::Loading | SectionPhase::Ready => {
                ForwardListViewState::InitialLoading
            }
        };
    }
    if filtered_is_empty {
        ForwardListViewState::Empty
    } else {
        ForwardListViewState::Populated
    }
}

/// In the right rail, common loopback host prefixes should be omitted (e.g., `127.0.0.1:15432` → `:15432`). The full addresses should remain in the details and Tooltips.
///
/// @author kongweiguang
fn compact_endpoint_label(endpoint: &str) -> String {
    for prefix in ["127.0.0.1:", "localhost:", "[::1]:"] {
        if let Some(port) = endpoint.strip_prefix(prefix) {
            return format!(":{port}");
        }
    }
    endpoint.to_owned()
}

/// Generate compact route descriptions with clear role prefixes, along with complete Tooltip information. Internal UUIDs are not exposed to users.
///
/// @author kongweiguang
fn forward_route_summary(forward: &ManagedPortForwardSnapshot) -> (SharedString, SharedString) {
    let (host_endpoint, local_endpoint) = forward_session_endpoints(forward);
    let compact_local = compact_endpoint_label(&local_endpoint);
    let compact_host = compact_endpoint_label(&host_endpoint);
    match forward.forward.config.kind {
        ForwardKind::Local => (
            crate::locale::text(
                format!("本机 {compact_local} → 主机 {compact_host}"),
                format!("Local {compact_local} → Host {compact_host}"),
            ),
            crate::locale::text(
                format!("本机 {local_endpoint} → 主机 {host_endpoint}"),
                format!("Local {local_endpoint} → Host {host_endpoint}"),
            ),
        ),
        ForwardKind::Remote => (
            crate::locale::text(
                format!("主机 {compact_host} → 本机 {compact_local}"),
                format!("Host {compact_host} → Local {compact_local}"),
            ),
            crate::locale::text(
                format!("主机 {host_endpoint} → 本机 {local_endpoint}"),
                format!("Host {host_endpoint} → Local {local_endpoint}"),
            ),
        ),
        ForwardKind::Dynamic => (
            crate::locale::text(
                format!("本机 {compact_local} → 主机网络"),
                format!("Local {compact_local} → Host network"),
            ),
            crate::locale::text(
                format!("本机 {local_endpoint} → 主机网络"),
                format!("Local {local_endpoint} → Host network"),
            ),
        ),
        ForwardKind::RemoteDynamic => (
            crate::locale::text(
                format!("主机 {compact_host} → 本机网络"),
                format!("Host {compact_host} → Local network"),
            ),
            crate::locale::text(
                format!("主机 {host_endpoint} → 本机网络"),
                format!("Host {host_endpoint} → Local network"),
            ),
        ),
    }
}

/// Tooltip for route construction: Only displays the complete endpoint route and reasons for failures. The UUID of the internal host is not disclosed.
///
/// @author kongweiguang
fn forward_route_tooltip(full_route: &str, failure_code: Option<PublicErrorCode>) -> SharedString {
    match failure_code {
        Some(code) => {
            let reason = forward_failure_reason(code);
            crate::locale::text(
                format!("{full_route}\n异常原因：{reason}"),
                format!("{full_route}\nFailure: {reason}"),
            )
        }
        None => SharedString::from(full_route.to_owned()),
    }
}

/// Renders a compact lightweight semantic badge shared by secondary identities such as temporary, current terminal, and auto-new-terminal.
///
/// @author kongweiguang
fn forward_inline_tag(label: SharedString, color: Hsla, theme: ThemeTokens) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .px_1p5()
        .py_0p5()
        .rounded(theme.radius_sm)
        .bg(color.opacity(0.12))
        .text_size(theme.text_xs)
        .line_height(relative(1.2))
        .text_color(color)
        .child(label)
}

impl OperationsView {
    /// The list only displays the status and actions of the tunnel. When refreshed, only the
    /// refresh icon within the original button is retained. In case of a first-time loading
    /// failure, a structured error message and a retry option are provided to prevent the page from
    /// becoming blank. The details can be expanded by clicking on the card header. The details are
    /// fixed at the bottom of the operation bar to eliminate any drifting of the button position.
    ///
    /// @author kongweiguang
    pub(super) fn render_forwards(
        &self,
        theme: ThemeTokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mono_font = cx.theme().mono_font_family.clone();
        let selected_host = super::super::resolve_forward_add_host(
            self.tool_rail_target.as_ref(),
            self.host_target.as_ref(),
        );
        let data_opacity = self.fixed_data_entrance_opacity();
        if self.section_selection.is_fixed() && selected_host.is_none() {
            let (hint_zh, hint_en) =
                super::super::forward_unavailable_hint(self.tool_rail_container_target.as_ref());
            return section_page(
                crate::locale::text("SSH 隧道", "SSH tunnels"),
                crate::ui_surface::panel_empty_state(
                    theme,
                    IconName::Network,
                    crate::locale::text("SSH 隧道", "SSH tunnels"),
                    Some(crate::locale::text(hint_zh, hint_en)),
                ),
                theme,
                self.compact_layout,
                true,
            );
        }

        let mut rows = self
            .forwards
            .data()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|forward| {
                !self.section_selection.is_fixed()
                    || forward_matches_host(forward, selected_host.as_ref())
            })
            .collect::<Vec<_>>();
        rows.sort_by_key(|row| forward_state_sort_rank(row.forward.state));

        let view_state = forward_list_view_state(
            self.forwards.data().is_some(),
            rows.is_empty(),
            self.forwards.phase(),
        );

        let orphan_recovery = (|| {
            let panel = self.proxy_panel.as_ref()?.read(cx);
            let forward_id = panel.current_recovery_forward_id()?;
            let state = panel.action_state_for_forward(forward_id);
            let action = missing_forward_recovery_action(&rows, forward_id, &state)?;
            let binding = panel.current_session()?.binding.clone();
            Some((forward_id.to_owned(), binding, action, state.busy))
        })();
        let (proxy_can_cancel, proxy_cancel_requested, review_script) = self
            .proxy_panel
            .as_ref()
            .map_or((false, false, None), |panel| {
                let panel = panel.read(cx);
                (
                    panel.can_cancel_operation(),
                    panel.cancel_requested(),
                    panel.review_script().cloned(),
                )
            });

        let target_generation = self.target_generation;
        let endpoint_label = selected_host
            .as_ref()
            .map(|host_id| {
                self.host_subtitles
                    .get(host_id)
                    .map(|subtitle| forward_host_endpoint_label(subtitle.as_ref()).to_owned())
                    .unwrap_or_else(|| self.host_display_label(host_id))
            })
            .unwrap_or_else(|| self.tool_rail_target_label());
        let count_label = self
            .forwards
            .data()
            .map(|_| crate::locale::text(format!("{} 条", rows.len()), format!("{}", rows.len())));
        let endpoint_tooltip = endpoint_label.clone();
        let can_cancel_mutation = self.can_cancel_mutation();
        let mutation_cancel_requested = self.mutation_cancel_requested();

        let mut body = div().w_full().flex().flex_col().gap(theme.metrics.gap);
        body = body.child(
            crate::ui_surface::panel_header(theme)
                .id("operations-forward-header-card")
                .w_full()
                .flex_col()
                .items_stretch()
                .gap(theme.metrics.gap / 2.)
                .px_0()
                .pt_0()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(theme.metrics.gap)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(theme.metrics.gap)
                                .child(
                                    Icon::new(IconName::Network)
                                        .size(theme.metrics.icon_size)
                                        .text_color(theme.accent),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(theme.text_sm)
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(theme.foreground)
                                        .child(crate::locale::text("SSH 隧道", "SSH tunnels")),
                                )
                                .when_some(count_label, |row, count| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(theme.text_xs)
                                            .text_color(theme.muted)
                                            .child(count),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    forward_action_button(
                                        theme,
                                        "operations-forward-add",
                                        IconName::Plus,
                                        crate::locale::text("添加隧道", "Add tunnel"),
                                    )
                                    .disabled(
                                        self.busy
                                            || self.forward_save_pending.is_some()
                                            || !self.can_add_forward(),
                                    )
                                    .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                        view.prepare_forward_add(window, cx);
                                    })),
                                )
                                .child(
                                    forward_action_button(
                                        theme,
                                        "operations-forwards-refresh",
                                        IconName::RefreshCw,
                                        crate::locale::text("刷新隧道列表", "Refresh tunnel list"),
                                    )
                                    .debug_selector(|| "rr-forwards-refresh".to_owned())
                                    .loading_icon(IconName::RefreshCw)
                                    .loading(self.forwards.phase() == SectionPhase::Loading)
                                    .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                        view.load_forwards(cx)
                                    })),
                                ),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(theme.metrics.gap)
                        .child(
                            div()
                                .id(format!("forward-panel-target-{}", cx.entity_id().as_u64()))
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(mono_font.clone())
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .tooltip(move |window, cx| {
                                    Tooltip::new(endpoint_tooltip.clone()).build(window, cx)
                                })
                                .child(endpoint_label),
                        )
                        .when(
                            can_cancel_mutation
                                || proxy_can_cancel
                                || proxy_cancel_requested
                                || orphan_recovery.is_some(),
                            |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_1()
                                        .when(can_cancel_mutation, |actions| {
                                            actions.child(
                                                Button::new("operations-forward-cancel-mutation")
                                                    .compact()
                                                    .ghost()
                                                    .label(if mutation_cancel_requested {
                                                        crate::locale::text(
                                                            "正在取消…",
                                                            "Cancelling…",
                                                        )
                                                    } else {
                                                        crate::locale::text(
                                                            "取消操作",
                                                            "Cancel",
                                                        )
                                                    })
                                                    .disabled(mutation_cancel_requested)
                                                    .on_click(cx.listener(
                                                        |view, _: &ClickEvent, _, cx| {
                                                            view.cancel_operation_mutation(cx);
                                                        },
                                                    )),
                                            )
                                        })
                                        .when(proxy_can_cancel || proxy_cancel_requested, |actions| {
                                            actions.child(
                                                Button::new("operations-forward-cancel-proxy")
                                                    .compact()
                                                    .ghost()
                                                    .label(if proxy_cancel_requested {
                                                        crate::locale::text(
                                                            "正在取消代理…",
                                                            "Cancelling proxy…",
                                                        )
                                                    } else {
                                                        crate::locale::text(
                                                            "取消代理",
                                                            "Cancel proxy",
                                                        )
                                                    })
                                                    .disabled(proxy_cancel_requested)
                                                    .on_click(cx.listener(
                                                        |view, _: &ClickEvent, _, cx| {
                                                            if let Some(panel) =
                                                                view.proxy_panel.clone()
                                                            {
                                                                panel.update(cx, |panel, cx| {
                                                                    panel.request_cancel(cx);
                                                                });
                                                            }
                                                        },
                                                    )),
                                            )
                                        })
                                        .when_some(
                                            orphan_recovery,
                                            |actions, (forward_id, binding, action, busy)| {
                                                let label = forward_proxy_action_label(action);
                                                actions.child(
                                                    Button::new(
                                                        "operations-forward-orphan-recovery",
                                                    )
                                                    .compact()
                                                    .secondary()
                                                    .label(label)
                                                    .debug_selector(|| {
                                                        "rr-forward-orphan-recovery".to_owned()
                                                    })
                                                    .disabled(self.busy || busy)
                                                    .on_click(cx.listener(
                                                        move |view, _: &ClickEvent, _, cx| {
                                                            if view.busy {
                                                                return;
                                                            }
                                                            if !view.active
                                                                || view.target_generation
                                                                    != target_generation
                                                            {
                                                                cx.emit(
                                                                    OperationsEvent::ForwardError {
                                                                        message:
                                                                            crate::locale::text(
                                                                                "当前终端已变化，请重新操作。",
                                                                                "The current terminal changed. Try again.",
                                                                            )
                                                                            .to_string(),
                                                                    },
                                                                );
                                                                return;
                                                            }
                                                            execute_forward_proxy_action(
                                                                view,
                                                                &forward_id,
                                                                Some(&binding),
                                                                action,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                            },
                                        ),
                                )
                            },
                        ),
                ),
        );

        let mut sessions = div().w_full().flex().flex_col().gap(theme.metrics.gap);
        match view_state {
            ForwardListViewState::InitialLoading => {
                sessions = sessions.min_h(theme.metrics.control_height * 3.);
            }
            ForwardListViewState::InitialFailed => {
                let title = if self.forwards.phase() == SectionPhase::Cancelled {
                    crate::locale::text("隧道列表加载已取消", "Tunnel list load cancelled")
                } else {
                    crate::locale::text("隧道列表加载失败", "Failed to load tunnel list")
                };
                let detail = self
                    .forwards
                    .error()
                    .map(|error| SharedString::from(error.to_owned()))
                    .or_else(|| {
                        Some(crate::locale::text(
                            "无法获取当前主机的隧道状态，请重试。",
                            "Unable to read tunnel state for this host. Try again.",
                        ))
                    });
                sessions = sessions.child(
                    crate::ui_surface::panel_empty_state(
                        theme,
                        IconName::CircleAlert,
                        title,
                        detail,
                    )
                    .id("operations-forwards-initial-failed")
                    .child(
                        Button::new("operations-forwards-retry")
                            .compact()
                            .outline()
                            .icon(IconName::RotateCw)
                            .label(crate::locale::text("重试", "Retry"))
                            .on_click(
                                cx.listener(|view, _: &ClickEvent, _, cx| view.load_forwards(cx)),
                            ),
                    ),
                );
            }
            ForwardListViewState::Empty => {
                sessions = sessions.child(
                    crate::ui_surface::panel_empty_state(
                        theme,
                        IconName::Network,
                        crate::locale::text("当前主机暂无隧道", "No tunnels on this host"),
                        Some(crate::locale::text(
                            "支持本地转发、远程转发及 SOCKS5 动态代理。",
                            "Supports local/remote port forwarding and SOCKS5 proxies.",
                        )),
                    )
                    .id("operations-forwards-empty")
                    .child(
                        Button::new("operations-forward-empty-add")
                            .compact()
                            .outline()
                            .icon(IconName::Plus)
                            .label(crate::locale::text("添加隧道…", "Add tunnel…"))
                            .disabled(
                                self.busy
                                    || self.forward_save_pending.is_some()
                                    || !self.can_add_forward(),
                            )
                            .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                view.prepare_forward_add(window, cx);
                            })),
                    ),
                );
            }
            ForwardListViewState::Populated => {
                for forward in rows {
                    sessions = sessions.child(self.render_forward_card(
                        forward,
                        theme,
                        mono_font.clone(),
                        window,
                        cx,
                    ));
                }
            }
        }

        body = body.child(sessions.when(data_opacity < 1.0, |sessions| {
            sessions.opacity(data_opacity)
        }));

        if let Some(script) = review_script {
            body = body.child(self.render_proxy_review_script_card(&script, theme, mono_font, cx));
        }

        section_page(
            crate::locale::text("SSH 隧道", "SSH tunnels"),
            body,
            theme,
            self.compact_layout,
            self.section_selection.is_fixed(),
        )
    }

    /// Render individual tunnel cards: The logo is aligned to the right of the title; clicking on the header will reveal more details; the operation bar remains fixed above the details to eliminate drift.
    ///
    /// @author kongweiguang
    fn render_forward_card(
        &self,
        forward: ManagedPortForwardSnapshot,
        theme: ThemeTokens,
        mono_font: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = forward.forward.id.clone();
        let detail_state =
            window.use_keyed_state(format!("operations-forward-details-{id}"), cx, |_, _| false);
        let details_open = *detail_state.read(cx);
        let header_toggle_state = detail_state.clone();
        let button_toggle_state = detail_state;

        let copy_address = forward_copy_address(&forward);
        let kind = forward.forward.config.kind;
        let state = forward.forward.state;
        let is_remote_socks = kind == ForwardKind::RemoteDynamic;
        let is_local_socks = kind == ForwardKind::Dynamic;
        let is_socks = is_remote_socks || is_local_socks;
        let (host_endpoint, local_endpoint) = forward_session_endpoints(&forward);
        let (compact_route, full_route) = forward_route_summary(&forward);
        let failure_reason = forward.failure_code.map(forward_failure_reason);
        let route_tooltip = forward_route_tooltip(full_route.as_ref(), forward.failure_code);
        let route_accessible = route_tooltip.clone();

        let proxy_action_state = self
            .proxy_panel
            .as_ref()
            .map(|panel| panel.read(cx).action_state_for_forward(&id));
        let menu_binding = self.proxy_panel.as_ref().and_then(|panel| {
            panel
                .read(cx)
                .current_session()
                .map(|session| session.binding.clone())
        });
        let proxy_url = forward_proxy_url(&forward);
        let user_setup_script = (is_remote_socks && state == ForwardState::Active)
            .then(|| {
                proxy_url
                    .as_deref()
                    .map(|url| proxy_scripts::user_proxy_setup_script(&id, url))
            })
            .flatten();
        let user_undo_script = is_remote_socks.then(|| proxy_scripts::user_proxy_undo_script(&id));
        let (state_color, state_description) = forward_state_presentation(state, theme);

        let current_applied = proxy_action_state
            .as_ref()
            .is_some_and(|state| state.current_applied);
        let reconcile_current = proxy_action_state
            .as_ref()
            .is_some_and(|state| state.reconcile_current);
        let restore_current = proxy_action_state
            .as_ref()
            .is_some_and(|state| state.restore_current);
        let future_active = proxy_action_state
            .as_ref()
            .is_some_and(|state| state.future_active);
        let proxy_busy = proxy_action_state.as_ref().is_some_and(|state| state.busy);
        let profile_script_enabled = proxy_action_state
            .as_ref()
            .is_some_and(|state| state.profile_script_enabled);
        let proxy_can_cancel = proxy_action_state
            .as_ref()
            .is_some_and(|state| state.can_cancel);
        let proxy_cancel_requested = proxy_action_state
            .as_ref()
            .is_some_and(|state| state.cancel_requested);
        let has_meta_tags =
            !forward.persistent || current_applied || reconcile_current || future_active;

        let header = div()
            .id(format!("operations-forward-card-header-{id}"))
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_1()
            .cursor_pointer()
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                header_toggle_state.update(cx, |expanded, cx| {
                    *expanded = !*expanded;
                    cx.notify();
                });
            }))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_1p5()
                            .py_0p5()
                            .rounded(theme.radius_sm)
                            .bg(theme.surface_hover())
                            .font_family(mono_font.clone())
                            .text_size(theme.text_xs)
                            .line_height(relative(1.2))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(theme.accent)
                            .child(forward_kind_badge(kind)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(theme.text_sm)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(forward.forward.config.name.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_2()
                            .py_0p5()
                            .rounded(theme.radius_sm)
                            .bg(state_color.opacity(0.12))
                            .text_size(theme.text_xs)
                            .line_height(relative(1.2))
                            .text_color(state_color)
                            .child(state_description),
                    ),
            )
            .when(has_meta_tags, |content| {
                content.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .when(!forward.persistent, |tags| {
                            tags.child(forward_inline_tag(
                                crate::locale::text("临时", "Temp"),
                                theme.muted,
                                theme,
                            ))
                        })
                        .when(current_applied, |tags| {
                            tags.child(forward_inline_tag(
                                crate::locale::text("当前终端", "Current terminal"),
                                theme.accent,
                                theme,
                            ))
                        })
                        .when(reconcile_current, |tags| {
                            tags.child(forward_inline_tag(
                                crate::locale::text("待核对", "Needs check"),
                                theme.warning,
                                theme,
                            ))
                        })
                        .when(future_active, |tags| {
                            tags.child(forward_inline_tag(
                                crate::locale::text("新终端自动", "Auto for new"),
                                theme.success,
                                theme,
                            ))
                        }),
                )
            })
            .child(
                div()
                    .id(format!("operations-forward-route-{id}"))
                    .w_full()
                    .min_w_0()
                    .truncate()
                    .text_size(theme.text_xs)
                    .font_family(mono_font.clone())
                    .text_color(theme.muted)
                    .child(compact_route)
                    .tooltip(move |window, cx| {
                        Tooltip::new(route_tooltip.clone()).build(window, cx)
                    })
                    .aria_label(route_accessible),
            )
            .when_some(
                (state == ForwardState::Failed)
                    .then(|| failure_reason.clone())
                    .flatten(),
                |content, reason| {
                    content.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .truncate()
                            .text_size(theme.text_xs)
                            .text_color(theme.error)
                            .child(reason),
                    )
                },
            );

        // High-frequency sequence: [Start/Stop or Retry if failed] [Copy address] [Expand details] [More...]
        let mut actions = div().w_full().flex().flex_wrap().items_center().gap_1();
        match state {
            ForwardState::Stopped if forward.persistent => {
                let start_id = id.clone();
                actions = actions.child(
                    forward_action_button(
                        theme,
                        format!("forward-start-{id}"),
                        IconName::Play,
                        crate::locale::text("启动隧道", "Start tunnel"),
                    )
                    .disabled(self.busy)
                    .on_click(cx.listener(
                        move |view, _: &ClickEvent, _, cx| {
                            view.start_saved_forward(start_id.clone(), cx)
                        },
                    )),
                );
            }
            ForwardState::Stopped => {
                let retry_id = id.clone();
                actions = actions.child(
                    forward_action_button(
                        theme,
                        format!("forward-start-{id}"),
                        IconName::Play,
                        crate::locale::text("启动隧道", "Start tunnel"),
                    )
                    .disabled(self.busy)
                    .on_click(cx.listener(
                        move |view, _: &ClickEvent, _, cx| view.retry_forward(retry_id.clone(), cx),
                    )),
                );
            }
            ForwardState::Failed => {
                let retry_id = id.clone();
                actions = actions.child(
                    forward_action_button(
                        theme,
                        format!("forward-retry-{id}"),
                        IconName::RotateCw,
                        crate::locale::text("重试启动", "Retry tunnel"),
                    )
                    .disabled(self.busy)
                    .on_click(cx.listener(
                        move |view, _: &ClickEvent, _, cx| view.retry_forward(retry_id.clone(), cx),
                    )),
                );
            }
            ForwardState::Starting => {
                actions = actions.child(
                    forward_action_button(
                        theme,
                        format!("forward-starting-{id}"),
                        IconName::LoaderCircle,
                        crate::locale::text("正在启动", "Starting tunnel"),
                    )
                    .loading(true)
                    .disabled(true),
                );
            }
            ForwardState::Closing => {
                actions = actions.child(
                    forward_action_button(
                        theme,
                        format!("forward-closing-{id}"),
                        IconName::LoaderCircle,
                        crate::locale::text("正在停止", "Stopping tunnel"),
                    )
                    .loading(true)
                    .disabled(true),
                );
            }
            ForwardState::Active => {
                let stop_id = id.clone();
                actions = actions.child(
                    forward_action_button(
                        theme,
                        format!("forward-stop-{id}"),
                        IconName::Square,
                        crate::locale::text("停止隧道", "Stop tunnel"),
                    )
                    .disabled(self.busy)
                    .on_click(cx.listener(
                        move |view, _: &ClickEvent, _, cx| view.stop_forward(stop_id.clone(), cx),
                    )),
                );
            }
        }

        let copied_address = copy_address.clone();
        actions = actions.child(
            forward_action_button(
                theme,
                format!("forward-copy-address-{id}"),
                IconName::Copy,
                if is_socks {
                    crate::locale::text("复制代理地址", "Copy proxy URL")
                } else {
                    crate::locale::text("复制地址", "Copy address")
                },
            )
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                copy_forward_text(&copied_address, cx);
            })),
        );

        actions = actions.child(
            forward_action_button(
                theme,
                format!("forward-details-{id}"),
                if details_open {
                    IconName::ChevronUp
                } else {
                    IconName::ChevronDown
                },
                if details_open {
                    crate::locale::text("收起详情", "Hide details")
                } else {
                    crate::locale::text("展开详情", "Show details")
                },
            )
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                button_toggle_state.update(cx, |expanded, cx| {
                    *expanded = !*expanded;
                    cx.notify();
                });
            })),
        );

        let entity = cx.entity().clone();
        let menu_forward = forward.clone();
        let menu_generation = self.target_generation;
        let menu_busy = self.busy;
        let menu_selector = format!("rr-forward-more-{id}");
        let current_action = if reconcile_current {
            ForwardProxyAction::Reconcile
        } else if restore_current {
            ForwardProxyAction::Restore
        } else {
            ForwardProxyAction::Apply
        };
        let has_proxy_panel = self.proxy_panel.is_some();

        actions = actions.child(
            forward_action_button(
                theme,
                format!("forward-more-{id}"),
                IconName::Ellipsis,
                crate::locale::text(
                    format!("更多隧道操作 {}", forward.forward.config.name),
                    format!("More tunnel actions for {}", forward.forward.config.name),
                ),
            )
            .debug_selector(move || menu_selector.clone())
            .dropdown_menu(move |menu, _, _| {
                let mut menu = crate::ui_popup::context_menu(menu, theme, Some(FORWARD_MENU_WIDTH))
                    .max_h(FORWARD_MENU_MAX_HEIGHT)
                    .scrollable(true);
                menu = menu.item(
                    PopupMenuItem::new(crate::locale::text("编辑隧道", "Edit tunnel"))
                        .icon(IconName::Pencil)
                        .disabled(menu_busy)
                        .on_click({
                            let entity = entity.clone();
                            let expected = menu_forward.clone();
                            move |_, window, app| {
                                entity.update(app, |view, cx| {
                                    if forward_menu_target_is_current(
                                        view,
                                        &expected,
                                        menu_generation,
                                    ) {
                                        view.prepare_forward_edit(expected.clone(), window, cx);
                                    }
                                });
                            }
                        }),
                );

                if is_remote_socks {
                    menu = menu.item(PopupMenuItem::separator());
                    let current_label = forward_proxy_action_label(current_action);
                    menu = menu.item(
                        PopupMenuItem::new(current_label)
                            .icon(forward_proxy_action_icon(current_action))
                            .disabled(proxy_busy || menu_busy)
                            .on_click({
                                let entity = entity.clone();
                                let expected = menu_forward.clone();
                                let binding = menu_binding.clone();
                                move |_, _, app| {
                                    entity.update(app, |view, cx| {
                                        if view.busy {
                                            return;
                                        }
                                        if !forward_menu_target_is_current(
                                            view,
                                            &expected,
                                            menu_generation,
                                        ) {
                                            cx.emit(OperationsEvent::ForwardError {
                                                message: crate::locale::text(
                                                    "隧道或当前主机已变化，请重新操作。",
                                                    "The tunnel or current host changed. Try again.",
                                                )
                                                .to_string(),
                                            });
                                            return;
                                        }
                                        execute_forward_proxy_action(
                                            view,
                                            &expected.forward.id,
                                            binding.as_ref(),
                                            current_action,
                                            cx,
                                        );
                                    });
                                }
                            }),
                    );
                    menu = menu.item(
                        PopupMenuItem::new(crate::locale::text(
                            "新终端自动使用",
                            "Use for new terminals",
                        ))
                        .icon(IconName::Sparkles)
                        .checked(future_active)
                        .disabled(proxy_busy || menu_busy)
                        .on_click({
                            let entity = entity.clone();
                            let expected = menu_forward.clone();
                            move |_, _, app| {
                                entity.update(app, |view, cx| {
                                    if !forward_menu_target_is_current(
                                        view,
                                        &expected,
                                        menu_generation,
                                    ) || view.busy
                                    {
                                        return;
                                    }
                                    if let Some(panel) = view.proxy_panel.clone() {
                                        let state = panel
                                            .read(cx)
                                            .action_state_for_forward(&expected.forward.id);
                                        if state.future_active != future_active {
                                            cx.emit(OperationsEvent::ForwardError {
                                                message: crate::locale::text(
                                                    "代理设置已变化，请重新打开菜单。",
                                                    "Proxy settings changed. Reopen the menu.",
                                                )
                                                .to_string(),
                                            });
                                            return;
                                        }
                                        if !state.future_enabled {
                                            cx.emit(OperationsEvent::ForwardError {
                                                message: state
                                                    .future_reason
                                                    .unwrap_or_else(|| {
                                                        crate::locale::text(
                                                            "后续终端代理暂不可用。",
                                                            "Future terminal proxy is unavailable.",
                                                        )
                                                    })
                                                    .to_string(),
                                            });
                                            return;
                                        }
                                        panel.update(cx, |panel, cx| {
                                            panel.toggle_future_for_forward(
                                                expected.forward.id.clone(),
                                                cx,
                                            );
                                        });
                                    } else {
                                        cx.emit(OperationsEvent::ForwardError {
                                            message: crate::locale::text(
                                                "后续终端代理暂不可用。",
                                                "Future terminal proxy is unavailable.",
                                            )
                                            .to_string(),
                                        });
                                    }
                                });
                            }
                        }),
                    );
                    menu = menu.item(PopupMenuItem::separator());
                    if has_proxy_panel {
                        menu = menu.item(forward_profile_script_menu_item(
                            entity.clone(),
                            menu_forward.clone(),
                            menu_generation,
                            !profile_script_enabled || menu_busy,
                        ));
                    }
                    for (script, icon, label) in [
                        (
                            user_setup_script.clone(),
                            IconName::Copy,
                            crate::locale::text("复制配置脚本", "Copy setup script"),
                        ),
                        (
                            user_undo_script.clone(),
                            IconName::Undo2,
                            crate::locale::text("复制撤销脚本", "Copy undo script"),
                        ),
                    ] {
                        if let Some(script) = script {
                            menu = menu.item(PopupMenuItem::new(label).icon(icon).on_click({
                                let entity = entity.clone();
                                let expected = menu_forward.clone();
                                move |_, _, app| {
                                    entity.update(app, |view, cx| {
                                        if forward_menu_target_is_current(
                                            view,
                                            &expected,
                                            menu_generation,
                                        ) {
                                            copy_forward_text(&script, cx);
                                        }
                                    });
                                }
                            }));
                        }
                    }
                    if proxy_can_cancel || proxy_cancel_requested {
                        menu = menu.item(PopupMenuItem::separator());
                        menu = menu.item(forward_cancel_proxy_menu_item(
                            entity.clone(),
                            proxy_cancel_requested,
                        ));
                    }
                } else if is_local_socks && has_proxy_panel {
                    menu = menu.item(PopupMenuItem::separator());
                    menu = menu.item(forward_profile_script_menu_item(
                        entity.clone(),
                        menu_forward.clone(),
                        menu_generation,
                        !profile_script_enabled || menu_busy,
                    ));
                    if proxy_can_cancel || proxy_cancel_requested {
                        menu = menu.item(PopupMenuItem::separator());
                        menu = menu.item(forward_cancel_proxy_menu_item(
                            entity.clone(),
                            proxy_cancel_requested,
                        ));
                    }
                }

                menu = menu.item(PopupMenuItem::separator());
                menu.item(
                    PopupMenuItem::new(if menu_forward.persistent {
                        crate::locale::text("删除隧道", "Delete tunnel")
                    } else {
                        crate::locale::text("停止临时隧道", "Stop temporary tunnel")
                    })
                    .danger()
                    .icon(IconName::Trash)
                    .disabled(menu_busy)
                    .on_click({
                        let entity = entity.clone();
                        let expected = menu_forward.clone();
                        move |_, _, app| {
                            entity.update(app, |view, cx| {
                                if !forward_menu_target_is_current(
                                    view,
                                    &expected,
                                    menu_generation,
                                ) || view.busy
                                {
                                    return;
                                }
                                if expected.persistent {
                                    view.request_delete_forward_definition(
                                        expected.forward.id.clone(),
                                        cx,
                                    );
                                } else {
                                    view.stop_forward(expected.forward.id.clone(), cx);
                                }
                            });
                        }
                    }),
                )
            }),
        );

        let mut card = div()
            .w_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded(theme.radius)
            .border_1()
            .border_color(if state == ForwardState::Failed {
                theme.error.opacity(0.35)
            } else {
                theme.border
            })
            .bg(theme.muted_surface())
            .child(header)
            .child(actions);

        // Details will be fixed at the bottom of the operation bar. Click the expand/collapse button to adjust their position without causing any crowding.
        if details_open {
            let (direction, _) = forward_direction_labels(kind);
            let origin = if forward.persistent {
                crate::locale::text("手动保存", "Saved")
            } else {
                crate::locale::text("MCP 临时", "MCP temporary")
            };
            let facts_grid = div()
                .w_full()
                .grid()
                .grid_cols(if self.compact_layout { 1 } else { 2 })
                .gap(if self.compact_layout {
                    theme.metrics.gap / 2.
                } else {
                    theme.metrics.gap
                })
                .child(forward_detail_fact(
                    crate::locale::text("方向", "Direction"),
                    direction,
                    theme,
                    mono_font.clone(),
                    self.compact_layout,
                ))
                .child(forward_detail_fact(
                    crate::locale::text("来源", "Source"),
                    origin,
                    theme,
                    mono_font.clone(),
                    self.compact_layout,
                ))
                .child(forward_detail_fact(
                    crate::locale::text("本机端点", "Local endpoint"),
                    local_endpoint,
                    theme,
                    mono_font.clone(),
                    self.compact_layout,
                ))
                .child(forward_detail_fact(
                    crate::locale::text("主机端点", "Host endpoint"),
                    host_endpoint,
                    theme,
                    mono_font.clone(),
                    self.compact_layout,
                ));

            let mut details = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(theme.metrics.gap)
                .pt_2()
                .border_t_1()
                .border_color(theme.border)
                .child(facts_grid);

            if let Some(proxy_url) = proxy_url.as_ref()
                && is_socks
            {
                let copy_url = proxy_url.clone();
                details = details.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded(theme.radius_sm)
                        .bg(theme.content_surface())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(theme.text_xs)
                                .font_family(mono_font.clone())
                                .text_color(theme.foreground)
                                .child(proxy_url.clone()),
                        )
                        .child(
                            forward_action_button(
                                theme,
                                format!("forward-detail-copy-proxy-{id}"),
                                IconName::Copy,
                                crate::locale::text("复制代理 URL", "Copy proxy URL"),
                            )
                            .on_click(cx.listener(
                                move |_, _: &ClickEvent, _, cx| {
                                    copy_forward_text(&copy_url, cx);
                                },
                            )),
                        ),
                );
            }

            if let Some(reason) = failure_reason {
                details = details.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_start()
                        .gap_1p5()
                        .px_2()
                        .py_1p5()
                        .rounded(theme.radius_sm)
                        .bg(theme.error.opacity(0.08))
                        .child(
                            Icon::new(IconName::CircleAlert)
                                .size(theme.metrics.icon_size)
                                .text_color(theme.error),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(theme.text_xs)
                                .text_color(theme.error)
                                .child(reason),
                        ),
                );
            }

            card = card.child(details);
        }

        card
    }

    /// It displays the read-only proxy configuration scripts generated using Shell dialects. Users can easily copy and disable these scripts with one click.
    ///
    /// @author kongweiguang
    fn render_proxy_review_script_card(
        &self,
        script: &ProxyReviewScript,
        theme: ThemeTokens,
        mono_font: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let apply_text = script.apply.clone();
        let restore_text = script.restore.clone();
        div()
            .id("operations-forward-proxy-script-review")
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .p_3()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.content_surface())
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(theme.text_sm)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(crate::locale::text(
                                format!("Shell 配置脚本 · {:?}", script.shell_dialect),
                                format!("Shell script · {:?}", script.shell_dialect),
                            )),
                    )
                    .child(
                        forward_action_button(
                            theme,
                            "operations-forward-proxy-script-close",
                            IconName::X,
                            crate::locale::text("关闭脚本预览", "Close script preview"),
                        )
                        .on_click(cx.listener(
                            |view, _: &ClickEvent, _, cx| {
                                if let Some(panel) = view.proxy_panel.clone() {
                                    panel.update(cx, |panel, cx| panel.clear_review_script(cx));
                                }
                            },
                        )),
                    ),
            )
            .child(render_review_script_block(
                "apply",
                crate::locale::text("应用环境脚本", "Apply script"),
                apply_text,
                theme,
                mono_font.clone(),
                cx,
            ))
            .child(render_review_script_block(
                "restore",
                crate::locale::text("恢复环境脚本", "Restore script"),
                restore_text,
                theme,
                mono_font,
                cx,
            ))
            .child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(crate::locale::text(
                        "仅供人工审阅与复制，不会自动修改远端配置文件。",
                        "For manual review and copy only; remote profiles are never modified.",
                    )),
            )
    }

    /// Root provides a single glass surface, masks, and focus points; the text remains transparent
    /// to avoid covering up the background sampling and allowing the rectangular background color
    /// to show through the rounded edges. The form uses an intuitive left-host-right-host topology
    /// and four top-level scenario cards; failure notifications are displayed in pop-ups, with the
    /// reasons listed in a fixed slot above the bottom bar. In-progress write operations can be
    /// canceled using the cancel button at the bottom bar, while waiting for the real use case
    /// response.
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn render_forward_form_modal(
        &self,
        theme: ThemeTokens,
        available_width: f32,
        available_height: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(inputs) = self.inputs.as_ref() else {
            return div()
                .p_4()
                .text_color(theme.foreground)
                .child(crate::locale::text(
                    "表单输入尚未初始化，请关闭后重新打开。",
                    "Form inputs are unavailable. Close this dialog and reopen it.",
                ))
                .into_any_element();
        };

        let mono_font = cx.theme().mono_font_family.clone();
        let compact_layout = available_width.min(1024.) < 720.;
        let kind = self.forward_kind;
        let remote_listener = matches!(kind, ForwardKind::Remote | ForwardKind::RemoteDynamic);
        let host_id = self.forward_form_host_id();
        let host_summary = host_id.as_ref().map_or_else(
            || {
                div()
                    .mt_1()
                    .text_size(theme.text_xs)
                    .line_height(relative(1.4))
                    .text_color(theme.muted)
                    .child(crate::locale::text(
                        "表单没有固定 SSH 主机；请取消后从明确的 SSH 主机重新打开。",
                        "This form has no frozen SSH host. Cancel it and reopen from an explicit SSH host.",
                    ))
                    .into_any_element()
            },
            |host_id| {
                let host_label = self
                    .host_subtitles
                    .get(host_id)
                    .map(|subtitle| forward_host_endpoint_label(subtitle.as_ref()).to_owned())
                    .unwrap_or_else(|| self.host_display_label(host_id));
                let host_tooltip = host_label.clone();
                div()
                    .id("operations-forward-frozen-host-summary")
                    .mt_1()
                    .font_family(mono_font.clone())
                    .text_size(theme.text_xs)
                    .line_height(relative(1.4))
                    .text_color(theme.muted)
                    .truncate()
                    .child(host_label)
                    .tooltip(move |window, cx| {
                        Tooltip::new(host_tooltip.clone()).build(window, cx)
                    })
                    .into_any_element()
            },
        );

        let disabled = self.busy || self.forward_save_pending.is_some();
        let current_scenario = forward_scenario_card(kind);
        let selected_scenario_border = theme.accent.opacity(0.45);
        let mut scenario_picker = div()
            .w_full()
            .grid()
            .grid_cols(if compact_layout { 2 } else { 4 })
            .gap(theme.metrics.gap);

        for (scenario, title, description, option) in [
            (
                ForwardScenarioCard::LocalForward,
                crate::locale::text("本地转发", "Local forward"),
                crate::locale::text("主机服务映射到本机端口", "Host service to local port"),
                "-L",
            ),
            (
                ForwardScenarioCard::RemoteForward,
                crate::locale::text("远程转发", "Remote forward"),
                crate::locale::text("本机服务暴露到主机端口", "Local service to host port"),
                "-R",
            ),
            (
                ForwardScenarioCard::LocalSocks,
                crate::locale::text("本地代理", "Local SOCKS"),
                crate::locale::text("本机开启 SOCKS5 动态代理", "Local SOCKS5 via host"),
                "-D",
            ),
            (
                ForwardScenarioCard::RemoteSocks,
                crate::locale::text("远端代理", "Remote SOCKS"),
                crate::locale::text("主机借用本机网络出口", "Host SOCKS5 via local net"),
                "SOCKS",
            ),
        ] {
            let selected = scenario == current_scenario;
            let next_kind = forward_kind_for_scenario(scenario);
            scenario_picker = scenario_picker.child(
                BaseButton::new(format!("forward-scenario-{scenario:?}"))
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .items_start()
                    .justify_start()
                    .gap_1()
                    .p_3()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.tool_panel_border)
                    .bg(theme.muted_surface())
                    .selected(selected)
                    .styles(|styles| {
                        styles
                            .selected(|style| {
                                style
                                    .border_color(selected_scenario_border)
                                    .bg(theme.surface_selected())
                                    .text_color(theme.selected_foreground)
                            })
                            .disabled(|style| style.opacity(0.55))
                    })
                    .when(!disabled && !selected, |button| {
                        button.hover(|style| {
                            style
                                .border_color(theme.tool_panel_border)
                                .bg(theme.surface_hover())
                        })
                    })
                    .focus_visible(|style| style.border_2().border_color(theme.accent))
                    .accessibility_label(crate::locale::text(
                        format!("{title}（{option}），{description}"),
                        format!("{title} ({option}); {description}"),
                    ))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(theme.text_sm)
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if selected {
                                        theme.selected_foreground
                                    } else {
                                        theme.foreground
                                    })
                                    .child(title),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(theme.radius_sm)
                                    .bg(theme.surface_hover())
                                    .text_size(theme.text_xs)
                                    .line_height(relative(1.2))
                                    .text_color(if selected {
                                        theme.selected_foreground
                                    } else {
                                        theme.muted
                                    })
                                    .font_family(mono_font.clone())
                                    .child(option),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_size(theme.text_xs)
                            .line_height(relative(1.35))
                            .text_color(theme.muted)
                            .child(description),
                    )
                    .disabled(disabled)
                    .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                        view.switch_forward_kind(next_kind, window, cx);
                    })),
            );
        }

        let cancel_disabled = self.busy;
        let header = div()
            .w_full()
            .flex_shrink_0()
            .flex()
            .items_start()
            .justify_between()
            .gap(theme.metrics.section_gap)
            .px(theme.metrics.dialog_padding)
            .py(theme.metrics.section_gap)
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(theme.text_heading)
                            .line_height(relative(1.4))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(if self.forward_edit_expected.is_some() {
                                crate::locale::text("编辑 SSH 隧道", "Edit SSH tunnel")
                            } else {
                                crate::locale::text("添加 SSH 隧道", "Add SSH tunnel")
                            }),
                    )
                    .child(host_summary),
            )
            .child(
                forward_action_button(
                    theme,
                    "forward-form-close",
                    IconName::X,
                    crate::locale::text("关闭弹窗", "Close dialog"),
                )
                .disabled(cancel_disabled)
                .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                    view.cancel_forward_form(cx);
                })),
            );

        let mut content = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.section_gap)
            .px(theme.metrics.dialog_padding)
            .py(theme.metrics.section_gap)
            .child(scenario_picker)
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(field_label(crate::locale::text("名称", "Name"), theme))
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(forward_name_placeholder()),
                            ),
                    )
                    .child(forward_form_input(&inputs.forward_name, theme, disabled)),
            );

        let bind_host = self.input_value(&inputs.forward_bind_host, cx);
        let bind_port = self.input_value(&inputs.forward_bind_port, cx);
        let bind_mode = inputs
            .forward_bind_scope
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or_else(|| bind_scope_mode(&bind_host));
        let bind_fields = bind_address_fields(
            BindAddressFieldSpec {
                scope_label: crate::locale::text(
                    if remote_listener {
                        "主机监听范围"
                    } else {
                        "本机监听范围"
                    },
                    if remote_listener {
                        "Host listen scope"
                    } else {
                        "Local listen scope"
                    },
                ),
                port_label: crate::locale::text(
                    match kind {
                        ForwardKind::Dynamic => "本机 SOCKS 端口",
                        ForwardKind::RemoteDynamic => "主机 SOCKS 端口",
                        ForwardKind::Local => "本机监听端口",
                        ForwardKind::Remote => "主机监听端口",
                    },
                    match kind {
                        ForwardKind::Dynamic => "Local SOCKS port",
                        ForwardKind::RemoteDynamic => "Host SOCKS port",
                        ForwardKind::Local => "Local listen port",
                        ForwardKind::Remote => "Host listen port",
                    },
                ),
                scope_select: &inputs.forward_bind_scope,
                selected_scope: bind_mode,
                host_input: &inputs.forward_bind_host,
                port_input: &inputs.forward_bind_port,
                id_prefix: "forward-bind",
                disabled,
            },
            theme,
        );

        let destination_fields = endpoint_fields(
            crate::locale::text(
                if remote_listener {
                    "本机目标地址"
                } else {
                    "主机目标地址"
                },
                if remote_listener {
                    "Local destination address"
                } else {
                    "Host destination address"
                },
            ),
            &inputs.forward_destination_host,
            &inputs.forward_destination_port,
            crate::locale::text(
                if remote_listener {
                    "本机目标端口"
                } else {
                    "主机目标端口"
                },
                if remote_listener {
                    "Local destination port"
                } else {
                    "Host destination port"
                },
            ),
            theme,
            "forward-destination",
            disabled,
        )
        .into_any_element();

        let host_socks_hint = endpoint_value_preview(
            crate::locale::text("流量出口", "Traffic egress"),
            crate::locale::text(
                "经由 SSH 主机网络访问外部目标",
                "Routes through SSH host network",
            ),
            None,
            theme,
            mono_font.clone(),
        );
        let preview_command = forward_socks_proxy_preview(&bind_host, &bind_port);
        let preview_port_valid = forward_socks_preview_port(&bind_port).is_some();
        let copy_preview_command = preview_command.clone();
        let copy_preview_button = forward_action_button(
            theme,
            "forward-socks-preview-copy",
            IconName::Copy,
            crate::locale::text("复制代理环境变量命令", "Copy proxy export command"),
        )
        .disabled(!preview_port_valid)
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            copy_forward_text(&copy_preview_command, cx);
        }))
        .into_any_element();
        let local_socks_hint = endpoint_value_preview(
            crate::locale::text("远端使用命令预览", "Remote command preview"),
            preview_command,
            Some(copy_preview_button),
            theme,
            mono_font.clone(),
        );

        let (local_content, host_content) = match kind {
            ForwardKind::Local => (bind_fields, destination_fields),
            ForwardKind::Remote => (destination_fields, bind_fields),
            ForwardKind::Dynamic => (bind_fields, host_socks_hint),
            ForwardKind::RemoteDynamic => (local_socks_hint, bind_fields),
        };
        let (local_title, host_title, local_description, host_description) =
            forward_endpoint_panel_copy(kind);

        let local_panel = endpoint_panel(
            crate::locale::text("本机", "Local"),
            local_title,
            local_description,
            local_content,
            theme,
        );
        let host_panel = endpoint_panel(
            crate::locale::text("SSH 主机", "SSH host"),
            host_title,
            host_description,
            host_content,
            theme,
        );
        let (flow_label, openssh_label) = forward_direction_labels(kind);
        let arrow_icon = forward_topology_arrow(kind, compact_layout);
        let direction_arrow = div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(theme.metrics.gap)
            .when(compact_layout, |view| view.w_full())
            .when(!compact_layout, |view| {
                view.min_w(FORWARD_DIRECTION_ARROW_MIN_WIDTH)
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(theme.metrics.control_height)
                    .h(theme.metrics.control_height)
                    .rounded_full()
                    .border_1()
                    .border_color(theme.accent.opacity(0.3))
                    .bg(theme.surface_selected())
                    .text_color(theme.selected_foreground)
                    .child(Icon::new(arrow_icon).size(theme.metrics.icon_size)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .text_size(theme.text_xs)
                    .line_height(relative(1.35))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(theme.muted)
                    .child(flow_label)
                    .child(div().font_family(mono_font).child(openssh_label)),
            );

        // Left = Local machine; Right = Remote SSH host. The direction of selection is exactly the same as that of the list.
        let mut endpoints = div().w_full().gap(theme.metrics.gap);
        endpoints = if compact_layout {
            endpoints.flex().flex_col()
        } else {
            endpoints.flex().items_stretch()
        };
        content = content.child(
            endpoints
                .child(local_panel)
                .child(direction_arrow)
                .child(host_panel),
        );

        if is_exposed_bind(&bind_host) {
            let warning = if remote_listener {
                crate::locale::text(
                    "该地址允许 SSH 主机上的其他设备连接；服务端策略可能仍会限制监听。",
                    "Other devices may reach this listener on the SSH host; server policy can still restrict it.",
                )
            } else {
                crate::locale::text(
                    "该地址可能允许本机网络中的其他设备连接。",
                    "Other devices on the local network may be able to connect.",
                )
            };
            content = content.child(
                div()
                    .w_full()
                    .flex()
                    .items_start()
                    .gap_2()
                    .p_3()
                    .rounded(theme.control_radius)
                    .border_1()
                    .border_color(theme.warning.opacity(0.28))
                    .bg(theme.warning.opacity(0.10))
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(theme.metrics.icon_size)
                            .text_color(theme.warning),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(theme.text_xs)
                            .text_color(theme.warning)
                            .child(warning),
                    ),
            );
        }

        let form_error_banner = self.forward_form_error().map(|message| {
            div()
                .id("forward-form-error-banner")
                .w_full()
                .flex_shrink_0()
                .flex()
                .items_start()
                .gap_2()
                .px(theme.metrics.dialog_padding)
                .py(theme.metrics.gap)
                .border_t_1()
                .border_color(theme.error.opacity(0.28))
                .bg(theme.error.opacity(0.08))
                .child(
                    Icon::new(IconName::CircleAlert)
                        .size(theme.metrics.icon_size)
                        .text_color(theme.error),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(theme.text_xs)
                        .line_height(relative(1.4))
                        .text_color(theme.error)
                        .child(message.to_owned()),
                )
        });

        let submit_disabled =
            self.busy || (self.forward_save_pending.is_none() && !self.can_save_forward());
        let is_edit = self.forward_edit_expected.is_some();
        let default_start = self.default_start_after_forward_save();
        let can_cancel_mutation = self.can_cancel_mutation();
        let cancel_mutation_requested = self.mutation_cancel_requested();

        let mut footer_actions = crate::ui_surface::dialog_actions(theme).w_full();
        if self.busy && can_cancel_mutation {
            footer_actions = footer_actions.child(
                forward_dialog_button(
                    "forward-cancel-mutation",
                    if cancel_mutation_requested {
                        crate::locale::text("正在取消…", "Cancelling…")
                    } else {
                        crate::locale::text("取消操作", "Cancel operation")
                    },
                    theme,
                )
                .ghost()
                .disabled(cancel_mutation_requested)
                .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                    view.cancel_operation_mutation(cx);
                })),
            );
        }

        if self.forward_save_pending.is_none() {
            footer_actions = footer_actions.child(
                forward_dialog_button(
                    "forward-cancel",
                    crate::locale::text("取消", "Cancel"),
                    theme,
                )
                .ghost()
                .disabled(cancel_disabled)
                .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                    view.cancel_forward_form(cx);
                })),
            );
        }

        if self.forward_save_pending.is_some() {
            footer_actions = footer_actions
                .child(
                    forward_dialog_button(
                        "forward-archive-review",
                        crate::locale::text("结束核对", "Dismiss review"),
                        theme,
                    )
                    .secondary()
                    .disabled(self.busy)
                    .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                        view.archive_forward_save_review(cx);
                    })),
                )
                .child(
                    forward_dialog_button(
                        "forward-start",
                        crate::locale::text("核对保存状态", "Check save status"),
                        theme,
                    )
                    .primary()
                    .icon(IconName::RefreshCw)
                    .loading(self.busy)
                    .loading_icon(IconName::RefreshCw)
                    .disabled(submit_disabled)
                    .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                        view.reconcile_forward_save(cx);
                    })),
                );
        } else if default_start {
            // Create or edit an existing tunnel: By default, the action is “Save and Start”. Additionally, there is also a “Save Only” option available.
            footer_actions = footer_actions
                .child(
                    forward_dialog_button(
                        "forward-save-only",
                        crate::locale::text("仅保存", "Save only"),
                        theme,
                    )
                    .secondary()
                    .disabled(submit_disabled)
                    .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                        view.save_forward(false, cx);
                    })),
                )
                .child(
                    forward_dialog_button(
                        "forward-start",
                        crate::locale::text("保存并启动", "Save & start"),
                        theme,
                    )
                    .primary()
                    .icon(if is_edit {
                        IconName::Check
                    } else {
                        IconName::Play
                    })
                    .loading(self.busy)
                    .disabled(submit_disabled)
                    .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                        view.save_forward(true, cx);
                    })),
                );
        } else {
            // The editing of tunnels has been stopped or encountered errors: By default, the default action is to “save changes” without reopening the tunnel. The second action provides an option to “save and restart” the tunnel.
            footer_actions = footer_actions
                .child(
                    forward_dialog_button(
                        "forward-save-and-start",
                        crate::locale::text("保存并启动", "Save & start"),
                        theme,
                    )
                    .secondary()
                    .icon(IconName::Play)
                    .disabled(submit_disabled)
                    .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                        view.save_forward(true, cx);
                    })),
                )
                .child(
                    forward_dialog_button(
                        "forward-start",
                        crate::locale::text("保存修改", "Save changes"),
                        theme,
                    )
                    .primary()
                    .icon(IconName::Check)
                    .loading(self.busy)
                    .disabled(submit_disabled)
                    .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                        view.save_forward(false, cx);
                    })),
                );
        }

        let footer = div()
            .w_full()
            .flex_shrink_0()
            .flex()
            .px(theme.metrics.dialog_padding)
            .py(theme.metrics.section_gap)
            .border_t_1()
            .border_color(theme.border)
            .child(footer_actions);

        div()
            .id("forward-form-modal")
            .w_full()
            .max_h(px(available_height))
            .min_h_0()
            .flex()
            .flex_col()
            .text_color(theme.foreground)
            .when_some(self.confirmation_focus.as_ref(), |view, focus| {
                view.track_focus(focus)
            })
            .child(header)
            .child(
                div()
                    .id("forward-form-modal-content")
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(content),
            )
            .when_some(form_error_banner, |modal, banner| modal.child(banner))
            .child(footer)
            .into_any_element()
    }
}

/// Forward the naming layout constants for menus and forms, and unify the definition of single items.
const FORWARD_MENU_WIDTH: Pixels = px(280.);
const FORWARD_MENU_MAX_HEIGHT: Pixels = px(400.);
const FORWARD_DIRECTION_ARROW_MIN_WIDTH: Pixels = px(56.);
const FORWARD_REVIEW_SCRIPT_MAX_HEIGHT: Pixels = px(140.);

/// We have standardized the design of “tag + control” vertical field units, thereby reducing the need for redundant packaging of forms on various interfaces.
///
/// @author kongweiguang
fn forward_labeled_field(
    label: impl IntoElement,
    control: impl IntoElement,
    theme: ThemeTokens,
) -> impl IntoElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .child(field_label(label, theme))
        .child(control)
}

/// End-user interface titles and descriptions for the four types of forwarding methods, with each title corresponding to one of the methods. This prevents duplicate entries within the form, such as multiple entries with the same `match kind` value.
///
/// @author kongweiguang
fn forward_endpoint_panel_copy(
    kind: ForwardKind,
) -> (SharedString, SharedString, SharedString, SharedString) {
    let (lt_zh, lt_en, ht_zh, ht_en, ld_zh, ld_en, hd_zh, hd_en) = match kind {
        ForwardKind::Local => (
            "本机监听",
            "Local listener",
            "主机目标服务",
            "Host destination service",
            "本机应用连接此端口",
            "Local apps connect here",
            "SSH 主机侧实际目标",
            "Target reachable from SSH host",
        ),
        ForwardKind::Remote => (
            "本机目标服务",
            "Local target service",
            "主机监听",
            "Host listener",
            "本机真实运行的服务",
            "Service running on this device",
            "远端设备访问此端口",
            "Remote clients connect here",
        ),
        ForwardKind::Dynamic => (
            "本机 SOCKS 监听",
            "Local SOCKS listener",
            "主机网络出口",
            "Host network egress",
            "本机应用配置此 SOCKS5 代理",
            "Configure local apps with SOCKS5",
            "经由 SSH 主机转发流量",
            "Traffic exits via SSH host",
        ),
        ForwardKind::RemoteDynamic => (
            "本机网络出口",
            "Local network egress",
            "主机 SOCKS 监听",
            "Host SOCKS listener",
            "经由本机网络访问外部",
            "Traffic exits via this device",
            "远端终端使用此代理端口",
            "Remote shell uses this proxy",
        ),
    };
    (
        crate::locale::text(lt_zh, lt_en),
        crate::locale::text(ht_zh, ht_en),
        crate::locale::text(ld_zh, ld_en),
        crate::locale::text(hd_zh, hd_en),
    )
}

/// Updated the style of the button at the bottom of the dialog box used to construct the translation table. The button’s height has been adjusted, rounded corners added, and font size modified to prevent any drift in the layout across different branches.
///
/// @author kongweiguang
fn forward_dialog_button(id: &'static str, label: SharedString, theme: ThemeTokens) -> Button {
    Button::new(id)
        .h(theme.metrics.control_height)
        .text_size(theme.text_sm)
        .line_height(relative(1.4))
        .rounded(theme.control_radius)
        .label(label)
}

/// Reviewing script items: The title is located next to the one-click copy button. The code area has a limited height, and it scrolls independently.
///
/// @author kongweiguang
fn render_review_script_block(
    id: &'static str,
    title: SharedString,
    script: String,
    theme: ThemeTokens,
    mono_font: SharedString,
    cx: &mut Context<OperationsView>,
) -> impl IntoElement {
    let copy_script = script.clone();
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(theme.muted)
                        .child(title.clone()),
                )
                .child(
                    forward_action_button(
                        theme,
                        format!("operations-forward-copy-review-script-{id}"),
                        IconName::Copy,
                        crate::locale::text(format!("复制{title}"), format!("Copy {title}")),
                    )
                    .disabled(copy_script.is_empty())
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        copy_forward_text(&copy_script, cx);
                    })),
                ),
        )
        .child(
            div()
                .w_full()
                .max_h(FORWARD_REVIEW_SCRIPT_MAX_HEIGHT)
                .overflow_y_scrollbar()
                .p_2()
                .rounded(theme.radius_sm)
                .border_1()
                .border_color(theme.border)
                .bg(theme.code_surface())
                .font_family(mono_font)
                .text_size(theme.text_xs)
                .text_color(theme.foreground)
                .child(script),
        )
}

/// For single-line input, a common control height, rounded corners, and font size are used. These aspects follow the same visual standards as used in `Select`.
///
/// @author kongweiguang
fn forward_form_input(
    input: &Entity<gpui_kit::component::input::InputState>,
    theme: ThemeTokens,
    disabled: bool,
) -> AnyElement {
    gpui_kit::Styled::h(
        Input::new(input).disabled(disabled).w_full(),
        theme.metrics.control_height,
    )
    .px(theme.metrics.gap * 1.5)
    .rounded(theme.control_radius)
    .border_1()
    .border_color(theme.strong_border())
    .bg(theme.field_surface())
    .text_size(theme.text_sm)
    .line_height(relative(1.4))
    .font_weight(gpui_kit::FontWeight::MEDIUM)
    .when(!disabled, |input| {
        input.hover_style(gpui_kit::StyleRefinement::default().bg(theme.field_hover_surface()))
    })
    .into_any_element()
}

/// The service address and port are fixed in both horizontal and vertical positions, ensuring that the fields are not squeezed together when displayed in wide format. This also helps maintain the order in which the form elements appear when read.
///
/// @author kongweiguang
fn endpoint_fields(
    host_label: impl IntoElement,
    host_input: &Entity<gpui_kit::component::input::InputState>,
    port_input: &Entity<gpui_kit::component::input::InputState>,
    port_label: impl IntoElement,
    theme: ThemeTokens,
    id_prefix: &'static str,
    disabled: bool,
) -> impl IntoElement {
    div()
        .id(id_prefix)
        .w_full()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .child(forward_labeled_field(
            host_label,
            forward_form_input(host_input, theme, disabled),
            theme,
        ))
        .child(forward_labeled_field(
            port_label,
            forward_form_input(port_input, theme, disabled),
            theme,
        ))
}

/// The field status and action of the same listening endpoint are passed as a parameter to avoid mismatches during calls; only the custom mode displays the address.
///
/// @author kongweiguang
struct BindAddressFieldSpec<'a> {
    scope_label: SharedString,
    port_label: SharedString,
    scope_select: &'a Entity<gpui_kit::component::select::SelectState<Vec<ForwardBindScopeOption>>>,
    selected_scope: ForwardBindScope,
    host_input: &'a Entity<gpui_kit::component::input::InputState>,
    port_input: &'a Entity<gpui_kit::component::input::InputState>,
    id_prefix: &'static str,
    disabled: bool,
}

/// The same listening endpoint is controlled by a single driver, ensuring that `Select` and `Input` share the same height, rounded corners, and font size properties.
///
/// @author kongweiguang
fn bind_address_fields(fields: BindAddressFieldSpec<'_>, theme: ThemeTokens) -> AnyElement {
    let BindAddressFieldSpec {
        scope_label,
        port_label,
        scope_select,
        selected_scope,
        host_input,
        port_input,
        id_prefix,
        disabled,
    } = fields;
    let scope_field = forward_labeled_field(
        scope_label.clone(),
        Select::new(scope_select)
            .w_full()
            .h(theme.metrics.control_height)
            .rounded(theme.control_radius)
            .border_1()
            .border_color(theme.strong_border())
            .bg(theme.field_surface())
            .text_size(theme.text_sm)
            .line_height(relative(1.4))
            .when(!disabled, |select| {
                select.hover_style(
                    gpui_kit::StyleRefinement::default().bg(theme.field_hover_surface()),
                )
            })
            .disabled(disabled)
            .accessibility_label(scope_label),
        theme,
    );
    let mut address = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .child(scope_field);
    if selected_scope == ForwardBindScope::Custom {
        address = address.child(forward_labeled_field(
            crate::locale::text("自定义监听地址", "Custom listen address"),
            forward_form_input(host_input, theme, disabled),
            theme,
        ));
    }

    div()
        .id(id_prefix)
        .w_full()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .child(address)
        .child(forward_labeled_field(
            port_label,
            forward_form_input(port_input, theme, disabled),
            theme,
        ))
        .into_any_element()
}

/// The local/local-side instructions are packaged together in one lightweight endpoint panel. The direction switch simply changes the role of the endpoints and the flow direction.
///
/// @author kongweiguang
fn endpoint_panel(
    side: impl IntoElement,
    title: impl IntoElement,
    description: impl IntoElement,
    content: AnyElement,
    theme: ThemeTokens,
) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .items_start()
        .gap(theme.metrics.gap)
        .p_3()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.tool_panel_border)
        .child(
            div()
                .flex()
                .px_2()
                .py_0p5()
                .rounded(theme.radius_sm)
                .border_1()
                .border_color(theme.tool_panel_border)
                .bg(theme.field_surface())
                .text_size(theme.text_xs)
                .line_height(relative(1.3))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(side),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .line_height(relative(1.4))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .line_height(relative(1.35))
                        .text_color(theme.muted)
                        .child(description),
                ),
        )
        .child(div().w_full().child(content))
}

/// Render read-only SOCKS descriptions or remote command previews, with the option to include a one-click copy button.
///
/// @author kongweiguang
fn endpoint_value_preview(
    label: impl IntoElement,
    value: impl IntoElement,
    trailing_action: Option<AnyElement>,
    theme: ThemeTokens,
    mono_font: SharedString,
) -> AnyElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .child(field_label(label, theme))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .px_3()
                .py_2()
                .rounded(theme.control_radius)
                .border_1()
                .border_color(theme.tool_panel_border)
                .bg(theme.field_surface())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(theme.text_xs)
                        .line_height(relative(1.45))
                        .font_family(mono_font)
                        .text_color(theme.foreground)
                        .whitespace_normal()
                        .child(value),
                )
                .when_some(trailing_action, |box_div, action| box_div.child(action)),
        )
        .into_any_element()
}

/// It is strictly resolved as a non-zero 16-bit unsigned port. Decimal numbers, negative numbers, overflow conditions, and `Infinity` values are not allowed during command previewing.
///
/// @author kongweiguang
fn forward_socks_preview_port(bind_port: &str) -> Option<u16> {
    bind_port
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
}

/// Preview the normalized remote accessible address and apply POSIX single quote escape characters; invalid ports are replaced with `<port>`, without changing the tunnel configuration.
///
/// @author kongweiguang
fn forward_socks_proxy_preview(bind_host: &str, bind_port: &str) -> String {
    let host = match bind_host.trim() {
        "" | "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        host => host,
    };
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let port = forward_socks_preview_port(bind_port)
        .map_or_else(|| "<port>".to_owned(), |port| port.to_string());
    let proxy_url = format!("socks5h://{host}:{port}");
    let quoted_proxy_url = format!("'{}'", proxy_url.replace('\'', "'\\''"));
    format!("export ALL_PROXY={quoted_proxy_url}")
}

/// Form field labels are uniformly styled using `theme.text_xs`, along with semantic secondary text colors.
///
/// @author kongweiguang
fn field_label(label: impl IntoElement, theme: ThemeTokens) -> impl IntoElement {
    div()
        .text_size(theme.text_xs)
        .line_height(relative(1.35))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(theme.muted)
        .child(label)
}

/// The SSH subtitle in the host navigation interface includes the protocol suffix; the tunnel UI only displays the connection endpoints.
///
/// @author kongweiguang
fn forward_host_endpoint_label(subtitle: &str) -> &str {
    subtitle.strip_suffix(" · SSH").unwrap_or(subtitle)
}

/// For binding addresses that are not loopbacks or cannot be determined, a risk notification is displayed by default. The system will not attempt to automatically rewrite the listening target for the user.
///
/// @author kongweiguang
fn is_exposed_bind(host: &str) -> bool {
    let host = host.trim();
    if host.eq_ignore_ascii_case("localhost") {
        return false;
    }
    match host.parse::<IpAddr>() {
        Ok(address) => !address.is_loopback(),
        Err(_) => !host.is_empty(),
    }
}

/// Derive the state based on the actual input range, to avoid any discrepancies between the specified range and the listening address submitted to SSH.
///
/// @author kongweiguang
fn bind_scope_mode(host: &str) -> ForwardBindScope {
    ForwardBindScope::from_host(host)
}

/// Expand details key-value items: The narrow right rail uses compact single-line alignment to avoid wasted space, while the wide view uses two-column grid alignment.
///
/// @author kongweiguang
fn forward_detail_fact(
    label: SharedString,
    value: impl Into<SharedString>,
    theme: ThemeTokens,
    mono_font: SharedString,
    compact_layout: bool,
) -> impl IntoElement {
    let value: SharedString = value.into();
    if compact_layout {
        div()
            .w_full()
            .min_w_0()
            .flex()
            .items_baseline()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(label),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(theme.text_xs)
                    .font_family(mono_font)
                    .text_color(theme.foreground)
                    .child(value),
            )
    } else {
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(
                div()
                    .w_full()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(label),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .truncate()
                    .text_size(theme.text_xs)
                    .font_family(mono_font)
                    .text_color(theme.foreground)
                    .child(value),
            )
    }
}

/// Project the host-side and local endpoints according to their semantics. SOCKS dynamic
/// destinations use fixed descriptions. Returns `(host_endpoint, local_endpoint)`.
///
/// @author kongweiguang
fn forward_session_endpoints(
    forward: &kerminal_application::operations::ManagedPortForwardSnapshot,
) -> (String, String) {
    let config = &forward.forward.config;
    let listener = forward
        .actual_bind
        .as_ref()
        .unwrap_or(&config.bind)
        .to_string();
    let destination = || {
        config
            .destination
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| localized_text("未设置", "Not set"))
    };

    match config.kind {
        ForwardKind::Local => (destination(), listener),
        ForwardKind::Remote => (listener, destination()),
        ForwardKind::Dynamic => (
            localized_text("主机网络出口", "Host network egress"),
            listener,
        ),
        ForwardKind::RemoteDynamic => (
            listener,
            localized_text("Kerminal 本机网络出口", "Kerminal local network egress"),
        ),
    }
}

/// This machine and the remote SOCKS tunnel both provide the `socks5h://` URL. The value in operation mode will be prioritized, while in stop mode, the safe fallback will be based on the listening address.
///
/// @author kongweiguang
fn forward_proxy_url(
    forward: &kerminal_application::operations::ManagedPortForwardSnapshot,
) -> Option<String> {
    if !matches!(
        forward.forward.config.kind,
        ForwardKind::Dynamic | ForwardKind::RemoteDynamic
    ) {
        return None;
    }
    if let Some(proxy_url) = forward
        .proxy_url
        .as_deref()
        .filter(|proxy_url| proxy_url.starts_with("socks5h://"))
    {
        return Some(proxy_url.to_owned());
    }

    let bind = forward
        .actual_bind
        .as_ref()
        .unwrap_or(&forward.forward.config.bind);
    let host = match bind.host.as_str() {
        "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        host => host,
    };
    kerminal_domain::operations::ForwardEndpoint::new(host, bind.port.get())
        .ok()
        .map(|endpoint| format!("socks5h://{endpoint}"))
}

/// Uniform replication semantics: SOCKS (`-D` / remote SOCKS) allows for uniform replication of `socks5h://` URLs. For ordinary forwarding, the entry point listening endpoint is used as the destination.
///
/// @author kongweiguang
fn forward_copy_address(
    forward: &kerminal_application::operations::ManagedPortForwardSnapshot,
) -> String {
    if let Some(proxy_url) = forward_proxy_url(forward) {
        return proxy_url;
    }
    let (host_endpoint, local_endpoint) = forward_session_endpoints(forward);
    if forward.forward.config.kind == ForwardKind::Remote {
        host_endpoint
    } else {
        local_endpoint
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/operations_render_forwarding.rs"]
mod tests;
