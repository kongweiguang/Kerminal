//! 转发目标文案、拓扑映射、列表排序与代理状态投影的纯单元测试。
//!
//! @author kongweiguang

use super::{
    ForwardBindScope, ForwardListViewState, ForwardProxyAction, ForwardScenarioCard,
    ProxyForwardActionState, SectionPhase, bind_scope_mode, compact_endpoint_label,
    forward_copy_address, forward_direction_labels, forward_failure_reason,
    forward_host_endpoint_label, forward_kind_badge, forward_kind_for_scenario,
    forward_list_view_state, forward_matches_host, forward_proxy_url, forward_route_summary,
    forward_route_tooltip, forward_scenario_card, forward_session_endpoints,
    forward_socks_preview_port, forward_socks_proxy_preview, forward_state_sort_rank,
    forward_topology_arrow, localized_text, missing_forward_recovery_action,
};
use gpui_kit::assets::IconName;
use kerminal_application::PublicErrorCode;
use kerminal_application::operations::ManagedPortForwardSnapshot;
use kerminal_domain::identity::HostId;
use kerminal_domain::operations::{
    ForwardEndpoint, ForwardKind, ForwardState, PortForward, PortForwardConfig, ProxyApplyScope,
    ProxyProtocol,
};

/// 以保存名称作为可见主机标签；无名称或仅有 ID 时回退为中性文案，并去掉已有 SSH 展示前缀。
/// 仅用于测试校验主机名脱敏回退契约，不再留在生产模块中占用 dead_code 豁免。
///
/// @author kongweiguang
fn forward_host_label(host_id: &HostId, display_name: Option<&str>) -> String {
    let display_name = display_name.map(str::trim).filter(|name| !name.is_empty());
    let display_name = display_name
        .and_then(|name| name.strip_prefix("SSH ·").map(str::trim).or(Some(name)))
        .filter(|name| !name.is_empty() && *name != host_id.as_str());
    display_name.map_or_else(|| localized_text("SSH 主机", "SSH host"), str::to_owned)
}

/// 完整 HostId 仅用于单测或专用身份详情，不进入列表或表单的可见主标题和 Tooltip。
///
/// @author kongweiguang
fn forward_host_id_detail(host_id: &HostId) -> String {
    crate::locale::text(
        format!("主机 ID：{}", host_id.as_str()),
        format!("Host ID: {}", host_id.as_str()),
    )
    .to_string()
}

/// 规范化已有目标标签的 SSH 前缀，避免方向摘要再重复协议标识。
///
/// @author kongweiguang
#[test]
fn forward_host_label_strips_duplicate_ssh_prefix() {
    let host_id = HostId::new();

    assert_eq!(
        forward_host_label(&host_id, Some("  SSH · r41 (隔离)  ")),
        "r41 (隔离)"
    );
    assert_eq!(
        forward_host_label(&host_id, Some("Build host")),
        "Build host"
    );
}

/// 隧道页和弹框显示已配置的 SSH 端点，不把 HostNavigation 的协议标记重复展示。
///
/// @author kongweiguang
#[test]
fn forward_host_endpoint_label_strips_only_the_ssh_suffix() {
    assert_eq!(
        forward_host_endpoint_label("alice@build.internal:2222 · SSH"),
        "alice@build.internal:2222"
    );
    assert_eq!(
        forward_host_endpoint_label("build.internal:22"),
        "build.internal:22"
    );
}

/// 无有效保存名称时使用中性标签；HostId 只在专用身份详情中保留。
///
/// @author kongweiguang
#[test]
fn forward_host_label_hides_id_but_keeps_identity_detail() {
    let host_id = HostId::new();
    let id = host_id.as_str();
    let fallback = forward_host_label(&host_id, Some(id));

    assert_ne!(fallback, id);
    assert!(fallback.to_ascii_lowercase().contains("ssh"));
    assert_eq!(forward_host_label(&host_id, Some("  ")), fallback);
    assert!(forward_host_id_detail(&host_id).contains(id));
}

/// 四张顶层场景卡与四种领域转发类型一一对应，不再隐藏 SOCKS 子方向。
///
/// @author kongweiguang
#[test]
fn four_scenario_cards_map_one_to_one_with_forward_kinds() {
    let pairs = [
        (ForwardKind::Local, ForwardScenarioCard::LocalForward, "-L"),
        (
            ForwardKind::Remote,
            ForwardScenarioCard::RemoteForward,
            "-R",
        ),
        (ForwardKind::Dynamic, ForwardScenarioCard::LocalSocks, "-D"),
        (
            ForwardKind::RemoteDynamic,
            ForwardScenarioCard::RemoteSocks,
            "SOCKS",
        ),
    ];
    for (kind, card, badge) in pairs {
        assert_eq!(forward_scenario_card(kind), card);
        assert_eq!(forward_kind_for_scenario(card), kind);
        assert_eq!(forward_kind_badge(kind), badge);
    }
}

/// 左本机、右主机拓扑下：-L/-D 箭头向右（窄窗向下），-R/远端 SOCKS 向左（窄窗向上）。
///
/// @author kongweiguang
#[test]
fn left_local_right_host_topology_arrows_follow_traffic_direction() {
    assert_eq!(
        forward_topology_arrow(ForwardKind::Local, false),
        IconName::ArrowRight
    );
    assert_eq!(
        forward_topology_arrow(ForwardKind::Dynamic, false),
        IconName::ArrowRight
    );
    assert_eq!(
        forward_topology_arrow(ForwardKind::Remote, false),
        IconName::ArrowLeft
    );
    assert_eq!(
        forward_topology_arrow(ForwardKind::RemoteDynamic, false),
        IconName::ArrowLeft
    );

    assert_eq!(
        forward_topology_arrow(ForwardKind::Local, true),
        IconName::ArrowDown
    );
    assert_eq!(
        forward_topology_arrow(ForwardKind::Dynamic, true),
        IconName::ArrowDown
    );
    assert_eq!(
        forward_topology_arrow(ForwardKind::Remote, true),
        IconName::ArrowUp
    );
    assert_eq!(
        forward_topology_arrow(ForwardKind::RemoteDynamic, true),
        IconName::ArrowUp
    );
}

/// 路由摘要将流向与 OpenSSH 参数拆成两行，并保持四种隧道类型各自的方向语义。
///
/// @author kongweiguang
#[test]
fn forward_direction_labels_match_each_tunnel_kind() {
    for (kind, flow_zh, flow_en, openssh) in [
        (ForwardKind::Local, "本机 → 主机", "Local → host", "-L"),
        (ForwardKind::Remote, "主机 → 本机", "Host → local", "-R"),
        (
            ForwardKind::Dynamic,
            "本机 → 主机网络",
            "Local → host network",
            "-D",
        ),
        (
            ForwardKind::RemoteDynamic,
            "主机 → 本机网络",
            "Host → local network",
            "remote -R SOCKS",
        ),
    ] {
        let (flow, option) = forward_direction_labels(kind);
        assert!(flow.as_ref() == flow_zh || flow.as_ref() == flow_en);
        assert_eq!(option.as_ref(), openssh);
    }
}

/// 远端 SOCKS 预览严格按非零 `u16` 校验端口，杜绝小数、`Infinity`、0 或越界端口污染命令。
///
/// @author kongweiguang
#[test]
fn remote_socks_preview_validates_u16_port_and_uses_placeholder_for_invalid_values() {
    assert_eq!(forward_socks_preview_port("1080"), Some(1080));
    assert_eq!(forward_socks_preview_port("0"), None);
    assert_eq!(forward_socks_preview_port("1080.5"), None);
    assert_eq!(forward_socks_preview_port("Infinity"), None);
    assert_eq!(forward_socks_preview_port("-Infinity"), None);
    assert_eq!(forward_socks_preview_port("70000"), None);
    assert_eq!(forward_socks_preview_port("not-a-port"), None);

    assert_eq!(
        forward_socks_proxy_preview("0.0.0.0", "1080"),
        "export ALL_PROXY='socks5h://127.0.0.1:1080'"
    );
    assert_eq!(
        forward_socks_proxy_preview("", "not-a-port"),
        "export ALL_PROXY='socks5h://127.0.0.1:<port>'"
    );
    assert_eq!(
        forward_socks_proxy_preview("127.0.0.1", "1080.5"),
        "export ALL_PROXY='socks5h://127.0.0.1:<port>'"
    );
    assert_eq!(
        forward_socks_proxy_preview("127.0.0.1", "Infinity"),
        "export ALL_PROXY='socks5h://127.0.0.1:<port>'"
    );
    assert_eq!(
        forward_socks_proxy_preview("127.0.0.1", "0"),
        "export ALL_PROXY='socks5h://127.0.0.1:<port>'"
    );
    assert_eq!(
        forward_socks_proxy_preview("::", "1080"),
        "export ALL_PROXY='socks5h://[::1]:1080'"
    );
    assert_eq!(
        forward_socks_proxy_preview("2001:db8::1", "1080"),
        "export ALL_PROXY='socks5h://[2001:db8::1]:1080'"
    );
    assert_eq!(
        forward_socks_proxy_preview("host'name", "22"),
        "export ALL_PROXY='socks5h://host'\\''name:22'"
    );
}

/// 监听范围按三选项归一化，并将固定范围映射到规范监听地址。
///
/// @author kongweiguang
#[test]
fn bind_scope_modes_follow_main_options_and_resolve_addresses() {
    assert_eq!(bind_scope_mode("127.0.0.1"), ForwardBindScope::Loopback);
    assert_eq!(bind_scope_mode("localhost"), ForwardBindScope::Loopback);
    assert_eq!(bind_scope_mode("::1"), ForwardBindScope::Loopback);
    assert_eq!(bind_scope_mode("0.0.0.0"), ForwardBindScope::AllInterfaces);
    assert_eq!(bind_scope_mode("::"), ForwardBindScope::AllInterfaces);
    assert_eq!(bind_scope_mode("10.0.0.8"), ForwardBindScope::Custom);

    assert_eq!(
        ForwardBindScope::Loopback.resolve_host("10.0.0.8"),
        "127.0.0.1"
    );
    assert_eq!(
        ForwardBindScope::AllInterfaces.resolve_host("127.0.0.1"),
        "0.0.0.0"
    );
    assert_eq!(
        ForwardBindScope::Custom.resolve_host("10.0.0.8"),
        "10.0.0.8"
    );
    assert_eq!(ForwardBindScope::Custom.resolve_host(" "), "127.0.0.1");
}

/// 构造与运行时字段无关的 managed snapshot，专门核对四种 SSH 方向的可见端点映射。
///
/// @author kongweiguang
fn managed_forward(
    kind: ForwardKind,
    bind_host: &str,
    bind_port: u16,
    destination: Option<(&str, u16)>,
    actual_bind: Option<(&str, u16)>,
) -> ManagedPortForwardSnapshot {
    let dynamic = matches!(kind, ForwardKind::Dynamic | ForwardKind::RemoteDynamic);
    let config = PortForwardConfig {
        host_id: HostId::new(),
        name: "Test tunnel".to_owned(),
        kind,
        bind: ForwardEndpoint::new(bind_host, bind_port).expect("valid bind endpoint"),
        destination: destination.map(|(host, port)| {
            ForwardEndpoint::new(host, port).expect("valid destination endpoint")
        }),
        proxy_protocol: dynamic.then_some(ProxyProtocol::Socks5),
        remote_access_scope: None,
        proxy_apply_scope: ProxyApplyScope::None,
    };
    let mut forward = PortForward::starting("forward-id", config);
    forward.state = if actual_bind.is_some() {
        ForwardState::Active
    } else {
        ForwardState::Stopped
    };
    ManagedPortForwardSnapshot {
        forward,
        persistent: true,
        actual_bind: actual_bind.map(|(host, port)| {
            ForwardEndpoint::new(host, port).expect("valid actual bind endpoint")
        }),
        proxy_url: None,
        proxy_application: None,
        failure_code: None,
    }
}

/// 原转发行仍在时由行菜单承接恢复，消失后按已核实状态保留唯一操作入口。
///
/// @author kongweiguang
#[test]
fn missing_forward_keeps_only_the_original_recovery_action() {
    let forward = managed_forward(ForwardKind::RemoteDynamic, "127.0.0.1", 1080, None, None);
    let mut state = ProxyForwardActionState {
        busy: false,
        current_enabled: false,
        current_applied: true,
        current_reason: None,
        future_enabled: false,
        future_active: false,
        future_reason: None,
        restore_current: true,
        reconcile_current: false,
        profile_script_enabled: false,
        can_cancel: false,
        cancel_requested: false,
    };
    assert_eq!(
        missing_forward_recovery_action(&[forward], "forward-id", &state),
        None
    );
    assert_eq!(
        missing_forward_recovery_action(&[], "forward-id", &state),
        Some(ForwardProxyAction::Restore)
    );
    state.busy = true;
    assert_eq!(
        missing_forward_recovery_action(&[], "forward-id", &state),
        Some(ForwardProxyAction::Restore)
    );
    state.restore_current = false;
    state.reconcile_current = true;
    assert_eq!(
        missing_forward_recovery_action(&[], "forward-id", &state),
        Some(ForwardProxyAction::Reconcile)
    );
    state.reconcile_current = false;
    assert_eq!(
        missing_forward_recovery_action(&[], "forward-id", &state),
        None
    );
}

/// 全局转发清单可混有其它 SSH 主机；切换或失去目标时不能把它们投影到当前右栏。
///
/// @author kongweiguang
#[test]
fn right_rail_forward_projection_is_scoped_to_the_selected_host() {
    let forward = managed_forward(
        ForwardKind::Local,
        "127.0.0.1",
        18080,
        Some(("127.0.0.1", 80)),
        None,
    );
    assert!(forward_matches_host(
        &forward,
        Some(&forward.forward.config.host_id)
    ));
    assert!(!forward_matches_host(&forward, Some(&HostId::new())));
    assert!(!forward_matches_host(&forward, None));
}

/// 普通转发复制入口监听地址，动态 SOCKS（-D 与远端 SOCKS）统一复制 `socks5h://` URL。
///
/// @author kongweiguang
#[test]
fn forward_endpoints_and_copy_address_unify_socks_urls() {
    let local = managed_forward(
        ForwardKind::Local,
        "127.0.0.1",
        18080,
        Some(("build.internal", 8080)),
        Some(("127.0.0.1", 18080)),
    );
    assert_eq!(
        forward_session_endpoints(&local),
        (
            "build.internal:8080".to_owned(),
            "127.0.0.1:18080".to_owned()
        )
    );
    assert_eq!(forward_copy_address(&local), "127.0.0.1:18080");
    assert_eq!(forward_proxy_url(&local), None);

    let remote = managed_forward(
        ForwardKind::Remote,
        "0.0.0.0",
        28080,
        Some(("127.0.0.1", 8080)),
        None,
    );
    assert_eq!(
        forward_session_endpoints(&remote),
        ("0.0.0.0:28080".to_owned(), "127.0.0.1:8080".to_owned())
    );
    assert_eq!(forward_copy_address(&remote), "0.0.0.0:28080");
    assert_eq!(forward_proxy_url(&remote), None);

    let dynamic = managed_forward(
        ForwardKind::Dynamic,
        "127.0.0.1",
        1080,
        None,
        Some(("127.0.0.1", 1080)),
    );
    assert_eq!(
        forward_proxy_url(&dynamic).as_deref(),
        Some("socks5h://127.0.0.1:1080")
    );
    assert_eq!(forward_copy_address(&dynamic), "socks5h://127.0.0.1:1080");

    let dynamic_all_if = managed_forward(ForwardKind::Dynamic, "0.0.0.0", 1081, None, None);
    assert_eq!(
        forward_proxy_url(&dynamic_all_if).as_deref(),
        Some("socks5h://127.0.0.1:1081")
    );
    assert_eq!(
        forward_copy_address(&dynamic_all_if),
        "socks5h://127.0.0.1:1081"
    );
}

/// 远端 SOCKS URL 优先取运行时值，停止态按安全绑定地址回退。
///
/// @author kongweiguang
#[test]
fn remote_socks_proxy_url_uses_runtime_value_or_safe_stopped_bind_fallback() {
    let stopped = managed_forward(ForwardKind::RemoteDynamic, "0.0.0.0", 1080, None, None);
    assert_eq!(
        forward_proxy_url(&stopped).as_deref(),
        Some("socks5h://127.0.0.1:1080")
    );
    assert_eq!(forward_copy_address(&stopped), "socks5h://127.0.0.1:1080");

    let active = managed_forward(
        ForwardKind::RemoteDynamic,
        "127.0.0.1",
        1080,
        None,
        Some(("127.0.0.1", 1080)),
    );
    let mut active_with_proxy = active;
    active_with_proxy.proxy_url = Some("socks5h://127.0.0.1:1080".to_owned());
    assert_eq!(
        forward_proxy_url(&active_with_proxy).as_deref(),
        Some("socks5h://127.0.0.1:1080")
    );
    let local_egress = forward_session_endpoints(&active_with_proxy).1;
    assert!(matches!(
        local_egress.as_str(),
        "Kerminal 本机网络出口" | "Kerminal local network egress"
    ));
}

/// 首次加载失败或取消进入可见重试态，已有数据时刷新失败保留原列表不抖动。
///
/// @author kongweiguang
#[test]
fn forward_list_view_state_handles_initial_failure_and_preserves_existing_data() {
    assert_eq!(
        forward_list_view_state(false, true, SectionPhase::NotLoaded),
        ForwardListViewState::InitialLoading
    );
    assert_eq!(
        forward_list_view_state(false, true, SectionPhase::Loading),
        ForwardListViewState::InitialLoading
    );
    assert_eq!(
        forward_list_view_state(false, true, SectionPhase::Failed),
        ForwardListViewState::InitialFailed
    );
    assert_eq!(
        forward_list_view_state(false, true, SectionPhase::Cancelled),
        ForwardListViewState::InitialFailed
    );
    assert_eq!(
        forward_list_view_state(true, true, SectionPhase::Ready),
        ForwardListViewState::Empty
    );
    assert_eq!(
        forward_list_view_state(true, false, SectionPhase::Failed),
        ForwardListViewState::Populated
    );
}

/// 列表排序保证运行中与异常隧道优先，已停止项排在末尾。
///
/// @author kongweiguang
#[test]
fn forward_state_sort_rank_prioritizes_active_and_failed_over_stopped() {
    assert!(
        forward_state_sort_rank(ForwardState::Active)
            < forward_state_sort_rank(ForwardState::Failed)
    );
    assert!(
        forward_state_sort_rank(ForwardState::Starting)
            < forward_state_sort_rank(ForwardState::Stopped)
    );
    assert!(
        forward_state_sort_rank(ForwardState::Closing)
            < forward_state_sort_rank(ForwardState::Stopped)
    );
    assert!(
        forward_state_sort_rank(ForwardState::Failed)
            < forward_state_sort_rank(ForwardState::Stopped)
    );
}

/// 紧凑路线省略回环前缀、Tooltip 展示完整路线与映射后的失败原因，且绝不泄露内部 HostId。
///
/// @author kongweiguang
#[test]
fn forward_route_summary_and_failure_reason_are_human_readable_without_uuid() {
    assert_eq!(compact_endpoint_label("127.0.0.1:15432"), ":15432");
    assert_eq!(compact_endpoint_label("localhost:3000"), ":3000");
    assert_eq!(compact_endpoint_label("[::1]:1080"), ":1080");
    assert_eq!(
        compact_endpoint_label("db.internal:5432"),
        "db.internal:5432"
    );

    let mut local = managed_forward(
        ForwardKind::Local,
        "127.0.0.1",
        15432,
        Some(("127.0.0.1", 5432)),
        Some(("127.0.0.1", 15432)),
    );
    local.failure_code = Some(PublicErrorCode::Conflict);
    let host_uuid = local.forward.config.host_id.as_str().to_owned();
    let (compact, full) = forward_route_summary(&local);
    assert!(compact.contains(":15432") && compact.contains(":5432"));
    assert!(full.contains("127.0.0.1:15432") && full.contains("127.0.0.1:5432"));

    let tooltip = forward_route_tooltip(full.as_ref(), local.failure_code);
    assert!(!tooltip.contains(&host_uuid));
    assert!(tooltip.contains(forward_failure_reason(PublicErrorCode::Conflict).as_ref()));

    for code in [
        PublicErrorCode::Invalid,
        PublicErrorCode::NotFound,
        PublicErrorCode::Unsupported,
        PublicErrorCode::CapabilityNotSupported,
        PublicErrorCode::Conflict,
        PublicErrorCode::Cancelled,
        PublicErrorCode::Infrastructure,
        PublicErrorCode::OutcomeUnknown,
        PublicErrorCode::AuthenticationFailed,
        PublicErrorCode::Timeout,
        PublicErrorCode::RemoteExit,
        PublicErrorCode::ConfigurationCorrupt,
    ] {
        let reason = forward_failure_reason(code);
        assert!(!reason.is_empty());
        assert_ne!(reason.as_ref(), code.as_str());
    }
}
