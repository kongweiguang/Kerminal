//! It involves pure unit testing for the forwarding of target messages, topological mappings, list sorting, and proxy status projections.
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

/// Use the saved name as the visible host tag; if there is no name or only an ID, fallback to a
/// neutral description, and remove the existing SSH display prefix. This is only used for testing
/// and verifying the host name masking mechanism. It will not be retained in the production module,
/// thus avoiding the need for a dead_code exemption.
///
/// @author kongweiguang
fn forward_host_label(host_id: &HostId, display_name: Option<&str>) -> String {
    let display_name = display_name.map(str::trim).filter(|name| !name.is_empty());
    let display_name = display_name
        .and_then(|name| name.strip_prefix("SSH ·").map(str::trim).or(Some(name)))
        .filter(|name| !name.is_empty() && *name != host_id.as_str());
    display_name.map_or_else(|| localized_text("SSH 主机", "SSH host"), str::to_owned)
}

/// The complete HostId is only used for testing purposes or to describe specific identities. It does not appear in the list or the main title of the form, nor in any tooltips.
///
/// @author kongweiguang
fn forward_host_id_detail(host_id: &HostId) -> String {
    crate::locale::text(
        format!("主机 ID：{}", host_id.as_str()),
        format!("Host ID: {}", host_id.as_str()),
    )
    .to_string()
}

/// Standardize the SSH prefix for existing target labels, to avoid duplication of protocol identifiers in direction summaries.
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

/// The tunnel page and pop-up window will display the configured SSH endpoints. Any duplicate entries related to the HostNavigation protocol markers will be avoided.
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

/// If there is no valid save name, a neutral label will be used; the HostId is only retained in details related to dedicated identities.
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

/// The four top-level scenario cards correspond to four types of domain forwarding methods. The SOCKS sub-direction is no longer hidden.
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

/// In the topology where the left machine acts as the host, and the right machine acts as the remote host: the -L/-D arrows point to the right (with the narrow window facing down), while the -R/remote SOCKS connections point to the left (with the narrow window facing up).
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

/// The routing summary separates the directions of the flows from the OpenSSH parameters into two lines, while still maintaining the directional semantics for each of the four types of tunnels.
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

/// The remote SOCKS proxy verifies the port number strictly using the non-zero `u16` value. This ensures that commands are not affected by ports with decimal values, `Infinity`, 0, or any other invalid port numbers.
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

/// The listening range is normalized based on the three options provided. Fixed ranges are then mapped to the standard listening addresses.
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

/// It creates a managed snapshot that remains independent of the runtime environment, specifically designed to handle mappings of visible endpoints in four different SSH directions.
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

/// The original distribution channel will continue to be handled by the current distribution platform. Once it disappears, only one entry point for restoration remains, as confirmed by subsequent verification.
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

/// The global forwarding list can include other SSH hosts; when switching or losing the target, these hosts cannot be projected into the current right rail.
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

/// Listening address for ordinary forwarding replication. Dynamic SOCKS settings (-D and remote SOCKS settings) are used for unified replication of `socks5h://` URLs.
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

/// For the remote SOCKS URL, the runtime value is prioritized. In the stopped state, the address bound to the security connection is used as a fallback option.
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

/// If the first load fails or cancel is triggered, it will enter a visible retry state. If there is already data, the refresh will fail, but the original list will remain unchanged to avoid any jitter.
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

/// The list is sorted in a way that tunnels that are running or experiencing errors are listed first, while those that have been stopped are placed at the end of the list.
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

/// The compact route eliminates the need for loop prefixes. Tooltips provide detailed information about the entire route, along with any reasons for failures during the mapping process. Additionally, no internal HostId information is disclosed.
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
