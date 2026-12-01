//! SSH 端口转发的紧凑列表与根模态表单。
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
    AnyElement, ClickEvent, Context, ElementId, Entity, Hsla, IntoElement, SharedString, Window,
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

/// 隧道动作统一复用 `ui_button::icon_button` 与共享控件尺寸，避免展开或状态切换时改变命中区。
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

/// 剪贴板结果由回读确认；成功不打断操作，失败统一交给工作区短暂提示。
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

/// 隧道名称输入框占位文案；提示留空可自动命名，减少首次创建时的填写负担。
///
/// @author kongweiguang
fn forward_name_placeholder() -> SharedString {
    crate::locale::text("可选，留空自动命名", "Optional, auto-named if empty")
}

/// 在点击打开添加/编辑表单时设置名称占位文案，不干扰草稿与焦点。
///
/// @author kongweiguang
fn apply_forward_name_placeholder(
    view: &OperationsView,
    window: &mut Window,
    cx: &mut Context<OperationsView>,
) {
    if let Some(inputs) = view.inputs.as_ref() {
        inputs.forward_name.update(cx, |state, cx| {
            state.set_placeholder(forward_name_placeholder(), window, cx);
        });
    }
}

/// 同步已初始化名称输入框的占位文案，按当前语言缓存已写入值避免重复触发重绘。
///
/// @author kongweiguang
fn sync_forward_name_placeholder(
    view: &OperationsView,
    window: &mut Window,
    cx: &mut Context<OperationsView>,
) {
    let expected = forward_name_placeholder();
    let applied = window.use_keyed_state("operations-forward-name-placeholder", cx, |_, _| {
        SharedString::default()
    });
    if applied.read(cx) != &expected
        && let Some(inputs) = view.inputs.as_ref()
    {
        inputs.forward_name.update(cx, |state, cx| {
            state.set_placeholder(expected.clone(), window, cx);
        });
        applied.update(cx, |stored, _| *stored = expected);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ForwardProxyAction {
    Apply,
    Restore,
    Reconcile,
}

/// 使用同一动作词汇投影行菜单与独立恢复入口，避免当前状态对应不同操作文案。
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

/// 代理动作菜单图标与动作语义一一对应，帮助在窄菜单中快速区分应用、恢复与核对。
///
/// @author kongweiguang
fn forward_proxy_action_icon(action: ForwardProxyAction) -> IconName {
    match action {
        ForwardProxyAction::Apply => IconName::Terminal,
        ForwardProxyAction::Restore => IconName::Undo2,
        ForwardProxyAction::Reconcile => IconName::RefreshCw,
    }
}

/// 菜单可在终端或代理状态变化期间保持打开，点击时重核原绑定与动作资格，避免改投其它事务。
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

/// 原转发行消失时仍提供唯一已核实事务的操作；已有行时只保留该行菜单入口。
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

/// 菜单可能跨异步刷新存活；只允许原目标代次中仍存在的同一转发执行写操作。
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

/// 运行时清单供全局代理使用；右栏必须单独按固定 SSH 主机过滤，不能显示其它主机的会话。
///
/// @author kongweiguang
fn forward_matches_host(forward: &ManagedPortForwardSnapshot, host_id: Option<&HostId>) -> bool {
    host_id.is_some_and(|host_id| forward.forward.config.host_id == *host_id)
}

/// 表单顶层四张均分场景卡，与四种领域转发类型保持一一映射，避免将 SOCKS 藏进二级切换。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForwardScenarioCard {
    LocalForward,
    RemoteForward,
    LocalSocks,
    RemoteSocks,
}

/// 把四种领域类型一一投影到四张顶层场景卡。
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

/// 四张场景卡直接对应具体 SSH 转发类型，不再依赖额外二级子方向切换。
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

/// 左本机、右主机拓扑下的方向箭头：`-L`/`-D` 自然向右（窄窗向下），`-R`/远端 SOCKS 向左（窄窗向上）。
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

/// 将四种领域方向投影成流向说明与 OpenSSH 参数两行文案。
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

/// 隧道行标题左侧的紧凑类型短标，替代歧义图标并保持固定视觉对齐。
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

/// 列表排序权重：运行中、过渡中与异常隧道优先置顶，已停止项靠后，保留同类稳定顺序。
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

/// 将领域状态映射为语义色与统一中文/英文标签，`Stopped` 统一表述为「已停止」。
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

/// 把底层公共错误码映射为面向用户的可读原因，不向界面暴露原始机器码。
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

/// 区分首次加载、首载失败、已确认空态与有数据列表，避免首次加载失败陷入空白。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForwardListViewState {
    InitialLoading,
    InitialFailed,
    Empty,
    Populated,
}

/// 根据已有快照和读取阶段决定正文投影；已有快照时绝不用错误态或占位顶掉列表。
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

/// 在窄右栏中省略常见回环主机前缀（如 `127.0.0.1:15432` → `:15432`），完整地址保留在详情和 Tooltip 中。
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

/// 生成带明确角色前缀的紧凑路线与完整 Tooltip 路线，不向用户暴露内部 UUID。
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

/// 构建路线行 Tooltip：只呈现完整端点路线与失败原因，不泄露内部主机 UUID。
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

/// 渲染紧凑轻量语义标签，供 `临时`、`当前终端`、`新终端自动` 等次级身份共享样式。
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
    /// 列表只展示隧道状态和动作；刷新保留最近成功布局，只旋转原按钮内的刷新图标。
    /// 首次加载失败提供结构化错误空态与重试入口，避免页面陷入空白。
    /// 卡片头部支持点击展开详情，详情固定渲染在操作栏下方以消除按钮位置漂移。
    ///
    /// @author kongweiguang
    pub(super) fn render_forwards(
        &self,
        theme: ThemeTokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        sync_forward_name_placeholder(self, window, cx);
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
                                        apply_forward_name_placeholder(view, window, cx);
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
                                apply_forward_name_placeholder(view, window, cx);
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

    /// 渲染单条隧道卡片：标题右对齐状态徽标、点击头部展开详情、操作栏固定在详情上方消除漂移。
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

        // 高频顺序：[启/停 或 Failed 重试] [复制地址] [展开详情] [更多 ...]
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
                let mut menu = crate::ui_popup::context_menu(menu, theme, Some(px(280.)))
                    .max_h(px(400.))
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
                                        apply_forward_name_placeholder(view, window, cx);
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
                        menu = menu.item(
                            PopupMenuItem::new(crate::locale::text(
                                "按 Shell 方言查看脚本",
                                "View script by shell dialect",
                            ))
                            .icon(IconName::FileCode)
                            .disabled(!profile_script_enabled || menu_busy)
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
                                            panel.update(cx, |panel, cx| {
                                                panel.request_profile_script_for_forward(
                                                    expected.forward.id.clone(),
                                                    cx,
                                                );
                                            });
                                        }
                                    });
                                }
                            }),
                        );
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
                        menu = menu.item(
                            PopupMenuItem::new(if proxy_cancel_requested {
                                crate::locale::text("正在取消代理…", "Cancelling proxy…")
                            } else {
                                crate::locale::text("取消进行中代理", "Cancel proxy operation")
                            })
                            .icon(IconName::X)
                            .disabled(proxy_cancel_requested)
                            .on_click({
                                let entity = entity.clone();
                                move |_, _, app| {
                                    entity.update(app, |view, cx| {
                                        if let Some(panel) = view.proxy_panel.clone() {
                                            panel.update(cx, |panel, cx| {
                                                panel.request_cancel(cx);
                                            });
                                        }
                                    });
                                }
                            }),
                        );
                    }
                } else if is_local_socks && has_proxy_panel {
                    menu = menu.item(PopupMenuItem::separator());
                    menu = menu.item(
                        PopupMenuItem::new(crate::locale::text(
                            "按 Shell 方言查看脚本",
                            "View script by shell dialect",
                        ))
                        .icon(IconName::FileCode)
                        .disabled(!profile_script_enabled || menu_busy)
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
                                        panel.update(cx, |panel, cx| {
                                            panel.request_profile_script_for_forward(
                                                expected.forward.id.clone(),
                                                cx,
                                            );
                                        });
                                    }
                                });
                            }
                        }),
                    );
                    if proxy_can_cancel || proxy_cancel_requested {
                        menu = menu.item(PopupMenuItem::separator());
                        menu = menu.item(
                            PopupMenuItem::new(if proxy_cancel_requested {
                                crate::locale::text("正在取消代理…", "Cancelling proxy…")
                            } else {
                                crate::locale::text("取消进行中代理", "Cancel proxy operation")
                            })
                            .icon(IconName::X)
                            .disabled(proxy_cancel_requested)
                            .on_click({
                                let entity = entity.clone();
                                move |_, _, app| {
                                    entity.update(app, |view, cx| {
                                        if let Some(panel) = view.proxy_panel.clone() {
                                            panel.update(cx, |panel, cx| {
                                                panel.request_cancel(cx);
                                            });
                                        }
                                    });
                                }
                            }),
                        );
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

        // 详情固定渲染在操作栏下方，点击展开/收起绝不挤动按钮位置。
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

    /// 展示按 Shell 方言生成的只读代理配置脚本，支持一键复制与关闭。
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

    /// Root 提供单一玻璃表面、遮罩与焦点；正文保持透明，避免遮住背景采样并在圆角外漏出矩形底色。
    /// 表单采用左本机、右主机直觉拓扑与四张顶层场景卡；失败保留弹窗并在底栏上方固定槽展示原因。
    /// 进行中的写操作可通过底栏取消按钮协作取消，等待真实用例回执。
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
        let (local_title, host_title) = match kind {
            ForwardKind::Local => (
                crate::locale::text("本机监听", "Local listener"),
                crate::locale::text("主机目标服务", "Host destination service"),
            ),
            ForwardKind::Remote => (
                crate::locale::text("本机目标服务", "Local target service"),
                crate::locale::text("主机监听", "Host listener"),
            ),
            ForwardKind::Dynamic => (
                crate::locale::text("本机 SOCKS 监听", "Local SOCKS listener"),
                crate::locale::text("主机网络出口", "Host network egress"),
            ),
            ForwardKind::RemoteDynamic => (
                crate::locale::text("本机网络出口", "Local network egress"),
                crate::locale::text("主机 SOCKS 监听", "Host SOCKS listener"),
            ),
        };
        let (local_description, host_description) = match kind {
            ForwardKind::Local => (
                crate::locale::text("本机应用连接此端口", "Local apps connect here"),
                crate::locale::text("SSH 主机侧实际目标", "Target reachable from SSH host"),
            ),
            ForwardKind::Remote => (
                crate::locale::text("本机真实运行的服务", "Service running on this device"),
                crate::locale::text("远端设备访问此端口", "Remote clients connect here"),
            ),
            ForwardKind::Dynamic => (
                crate::locale::text(
                    "本机应用配置此 SOCKS5 代理",
                    "Configure local apps with SOCKS5",
                ),
                crate::locale::text("经由 SSH 主机转发流量", "Traffic exits via SSH host"),
            ),
            ForwardKind::RemoteDynamic => (
                crate::locale::text("经由本机网络访问外部", "Traffic exits via this device"),
                crate::locale::text("远端终端使用此代理端口", "Remote shell uses this proxy"),
            ),
        };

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
            .when(!compact_layout, |view| view.min_w(px(56.)))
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

        // 左 = 本机（Local），右 = SSH 主机（Remote），与列表方向完全一致。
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
                Button::new("forward-cancel-mutation")
                    .h(theme.metrics.control_height)
                    .text_size(theme.text_sm)
                    .line_height(relative(1.4))
                    .rounded(theme.control_radius)
                    .ghost()
                    .label(if cancel_mutation_requested {
                        crate::locale::text("正在取消…", "Cancelling…")
                    } else {
                        crate::locale::text("取消操作", "Cancel operation")
                    })
                    .disabled(cancel_mutation_requested)
                    .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                        view.cancel_operation_mutation(cx);
                    })),
            );
        }

        if self.forward_save_pending.is_none() {
            footer_actions = footer_actions.child(
                Button::new("forward-cancel")
                    .h(theme.metrics.control_height)
                    .text_size(theme.text_sm)
                    .line_height(relative(1.4))
                    .rounded(theme.control_radius)
                    .ghost()
                    .label(crate::locale::text("取消", "Cancel"))
                    .disabled(cancel_disabled)
                    .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                        view.cancel_forward_form(cx);
                    })),
            );
        }

        if self.forward_save_pending.is_some() {
            footer_actions = footer_actions
                .child(
                    Button::new("forward-archive-review")
                        .h(theme.metrics.control_height)
                        .text_size(theme.text_sm)
                        .line_height(relative(1.4))
                        .rounded(theme.control_radius)
                        .secondary()
                        .label(crate::locale::text("结束核对", "Dismiss review"))
                        .disabled(self.busy)
                        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                            view.archive_forward_save_review(cx);
                        })),
                )
                .child(
                    Button::new("forward-start")
                        .h(theme.metrics.control_height)
                        .text_size(theme.text_sm)
                        .line_height(relative(1.4))
                        .rounded(theme.control_radius)
                        .primary()
                        .icon(IconName::RefreshCw)
                        .loading(self.busy)
                        .loading_icon(IconName::RefreshCw)
                        .label(crate::locale::text("核对保存状态", "Check save status"))
                        .disabled(submit_disabled)
                        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                            view.reconcile_forward_save(cx);
                        })),
                );
        } else if default_start {
            // 新建或编辑运行中隧道：默认主动作「保存并启动」，并提供「仅保存」次动作。
            footer_actions = footer_actions
                .child(
                    Button::new("forward-save-only")
                        .h(theme.metrics.control_height)
                        .text_size(theme.text_sm)
                        .line_height(relative(1.4))
                        .rounded(theme.control_radius)
                        .secondary()
                        .label(crate::locale::text("仅保存", "Save only"))
                        .disabled(submit_disabled)
                        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                            view.save_forward(false, cx);
                        })),
                )
                .child(
                    Button::new("forward-start")
                        .h(theme.metrics.control_height)
                        .text_size(theme.text_sm)
                        .line_height(relative(1.4))
                        .rounded(theme.control_radius)
                        .primary()
                        .icon(if is_edit {
                            IconName::Check
                        } else {
                            IconName::Play
                        })
                        .loading(self.busy)
                        .label(crate::locale::text("保存并启动", "Save & start"))
                        .disabled(submit_disabled)
                        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                            view.save_forward(true, cx);
                        })),
                );
        } else {
            // 编辑已停止或异常隧道：默认主动作「保存修改」不强启，次动作提供「保存并启动」。
            footer_actions = footer_actions
                .child(
                    Button::new("forward-save-and-start")
                        .h(theme.metrics.control_height)
                        .text_size(theme.text_sm)
                        .line_height(relative(1.4))
                        .rounded(theme.control_radius)
                        .secondary()
                        .icon(IconName::Play)
                        .label(crate::locale::text("保存并启动", "Save & start"))
                        .disabled(submit_disabled)
                        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                            view.save_forward(true, cx);
                        })),
                )
                .child(
                    Button::new("forward-start")
                        .h(theme.metrics.control_height)
                        .text_size(theme.text_sm)
                        .line_height(relative(1.4))
                        .rounded(theme.control_radius)
                        .primary()
                        .icon(IconName::Check)
                        .loading(self.busy)
                        .label(crate::locale::text("保存修改", "Save changes"))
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
            .min_h(px(0.))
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
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .child(content),
            )
            .when_some(form_error_banner, |modal, banner| modal.child(banner))
            .child(footer)
            .into_any_element()
    }
}

/// 审阅脚本单项：标题紧邻一键复制按钮，代码区限制高度并独立滚动。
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
                .max_h(px(140.))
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

/// 单行输入统一采用共享控件高度、圆角与字号，与 `Select` 保持完全一致的视觉基准。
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

/// 服务地址和端口固定上下全宽，避免宽屏并排挤压字段并保持表单阅读顺序。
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
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap_1()
                .child(field_label(host_label, theme))
                .child(forward_form_input(host_input, theme, disabled)),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap_1()
                .child(field_label(port_label, theme))
                .child(forward_form_input(port_input, theme, disabled)),
        )
}

/// 同一监听端点的字段状态与动作门禁作为一个参数传递，避免调用处错配；只有自定义模式显示地址。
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

/// 同一监听端点由一个规格驱动，确保 `Select` 与 `Input` 共享高度、圆角和字号令牌。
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
    let scope_field = div()
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .child(field_label(scope_label.clone(), theme))
        .child(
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
        );
    let mut address = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .child(scope_field);
    if selected_scope == ForwardBindScope::Custom {
        address = address.child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap_1()
                .child(field_label(
                    crate::locale::text("自定义监听地址", "Custom listen address"),
                    theme,
                ))
                .child(forward_form_input(host_input, theme, disabled)),
        );
    }

    div()
        .id(id_prefix)
        .w_full()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .child(address)
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap_1()
                .child(field_label(port_label, theme))
                .child(forward_form_input(port_input, theme, disabled)),
        )
        .into_any_element()
}

/// 将本机侧/主机侧说明包装为同一张轻量端点面板，方向切换只改变端点角色与流向。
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

/// 渲染只读 SOCKS 说明或远端命令预览，可选附带一键复制按钮。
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

/// 严格按非零 16 位无符号端口解析，杜绝小数、负数、溢出或 `Infinity` 进入命令预览。
///
/// @author kongweiguang
fn forward_socks_preview_port(bind_port: &str) -> Option<u16> {
    bind_port
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
}

/// 预览归一化远端可达地址并做 POSIX 单引号转义；无效端口以 `<port>` 占位，不改变隧道配置。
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

/// 表单字段标签统一使用 `theme.text_xs` 与语义次要文字色。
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

/// 以保存名称作为可见主机标签；无名称或仅有 ID 时回退为中性文案，并去掉已有 SSH 展示前缀。
///
/// @author kongweiguang
#[cfg_attr(not(test), allow(dead_code, reason = "由单测覆盖主机名脱敏回退行为"))]
fn forward_host_label(
    host_id: &kerminal_domain::identity::HostId,
    display_name: Option<&str>,
) -> String {
    let display_name = display_name.map(str::trim).filter(|name| !name.is_empty());
    let display_name = display_name
        .and_then(|name| name.strip_prefix("SSH ·").map(str::trim).or(Some(name)))
        .filter(|name| !name.is_empty() && *name != host_id.as_str());
    display_name.map_or_else(|| localized_text("SSH 主机", "SSH host"), str::to_owned)
}

/// 主机导航的 SSH 副标题已带协议后缀；隧道 UI 只显示连接端点。
///
/// @author kongweiguang
fn forward_host_endpoint_label(subtitle: &str) -> &str {
    subtitle.strip_suffix(" · SSH").unwrap_or(subtitle)
}

/// 完整 HostId 仅用于单测或专用身份详情，不进入列表或表单的可见主标题和 Tooltip。
///
/// @author kongweiguang
#[cfg_attr(not(test), allow(dead_code, reason = "保留供单测校验内部 ID 隔离策略"))]
fn forward_host_id_detail(host_id: &kerminal_domain::identity::HostId) -> String {
    crate::locale::text(
        format!("主机 ID：{}", host_id.as_str()),
        format!("Host ID: {}", host_id.as_str()),
    )
    .to_string()
}

/// 非回环或无法判定的绑定地址默认提示风险；不会替用户改写监听目标。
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

/// 从实际输入推导范围选择态，避免范围标签与提交给 SSH 的监听地址发生漂移。
///
/// @author kongweiguang
fn bind_scope_mode(host: &str) -> ForwardBindScope {
    ForwardBindScope::from_host(host)
}

/// 展开详情键值项：窄右栏采用紧凑单行对齐避免空间浪费，宽视图采用两列网格对齐。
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

/// 按端点语义投影主机侧和本机侧端点；SOCKS 的动态目的地使用固定说明文案。
/// 返回 `(host_endpoint, local_endpoint)`。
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

/// 本机与远端 SOCKS 隧道统一提供 `socks5h://` URL；优先取运行态值，停止态按监听地址安全回退。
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

/// 复制语义统一：SOCKS（`-D` / 远端 SOCKS）统一复制 `socks5h://` URL，普通转发取入口监听端点。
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
