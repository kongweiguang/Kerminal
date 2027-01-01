// @author kongweiguang

use kerminal_core::model::{
    identity::HostId,
    operations::tmux::TmuxTargetError,
    operations::{
        ForwardEndpoint, ForwardKind, ForwardState, PortForward, PortForwardConfig,
        PortForwardTransitionError, ProxyApplyScope, ProxyProtocol, RemoteAccessScope,
        ServerInfoProbeStatus, ServerInfoSampleTimes, ServerInfoSnapshot, ServerInfoTarget,
        TmuxTarget,
    },
};

/// Allows only a local tmux target to reference a profile, avoiding injecting the local cwd/env into a remote SSH.
#[test]
fn tmux_profile_is_scoped_to_a_local_target() {
    let local = TmuxTarget {
        profile_id: Some("dev-shell".to_owned()),
        ..TmuxTarget::default()
    };
    assert!(local.validate().is_ok());

    let remote = TmuxTarget {
        host_id: Some(HostId::new()),
        profile_id: Some("dev-shell".to_owned()),
        ..TmuxTarget::default()
    };
    assert_eq!(
        remote.validate(),
        Err(TmuxTargetError::ProfileRequiresLocalTarget)
    );
}

/// A blank profile id must not degrade to the default profile or be silently ignored.
#[test]
fn tmux_profile_rejects_empty_identifier() {
    let target = TmuxTarget {
        profile_id: Some("  ".to_owned()),
        ..TmuxTarget::default()
    };
    assert_eq!(target.validate(), Err(TmuxTargetError::InvalidProfileId));
}

/// Verifies that a connection drop during the active phase can enter Failed and then still fully release forwarding resources through Closing.
#[test]
fn active_forward_failure_can_be_closed() {
    let config = PortForwardConfig {
        host_id: HostId::new(),
        name: "local api".to_owned(),
        kind: ForwardKind::Local,
        bind: ForwardEndpoint::new("127.0.0.1", 8080).unwrap(),
        destination: Some(ForwardEndpoint::new("127.0.0.1", 80).unwrap()),
        proxy_protocol: None,
        remote_access_scope: None,
        proxy_apply_scope: Default::default(),
    };
    let mut forward = PortForward::starting("forward-1", config);

    forward.activate().unwrap();
    forward.fail().unwrap();
    assert_eq!(forward.state, ForwardState::Failed);
    forward.begin_close().unwrap();
    forward.stop().unwrap();
    assert_eq!(forward.state, ForwardState::Stopped);
}

/// Verifies a terminal state is not repeatedly marked as a runtime failure, preventing async notifications from rolling back the state after close completes.
#[test]
fn stopped_forward_rejects_late_failure() {
    let config = PortForwardConfig {
        host_id: HostId::new(),
        name: "dynamic".to_owned(),
        kind: ForwardKind::Dynamic,
        bind: ForwardEndpoint::new("127.0.0.1", 1080).unwrap(),
        destination: None,
        proxy_protocol: Some(kerminal_core::model::operations::ProxyProtocol::Socks5),
        remote_access_scope: None,
        proxy_apply_scope: Default::default(),
    };
    let mut forward = PortForward::starting("forward-2", config);
    forward.activate().unwrap();
    forward.begin_close().unwrap();
    forward.stop().unwrap();

    assert_eq!(
        forward.fail(),
        Err(PortForwardTransitionError::InvalidTransition {
            from: ForwardState::Stopped,
            to: ForwardState::Failed,
        })
    );
}

/// Old snapshots missing the uptime field can still be read; unknown values do not expand the MCP JSON, and measured values are output in camelCase.
///
/// @author kongweiguang
#[test]
fn server_info_uptime_is_optional_and_serde_compatible() {
    let known = serde_json::to_value(server_info_snapshot(Some(3_661))).unwrap();
    assert_eq!(known.get("uptimeSeconds"), Some(&serde_json::json!(3_661)));

    let mut legacy = known;
    legacy
        .as_object_mut()
        .expect("snapshot serializes as an object")
        .remove("uptimeSeconds");
    let restored: ServerInfoSnapshot = serde_json::from_value(legacy).unwrap();
    assert_eq!(restored.uptime_seconds, None);

    let unknown = serde_json::to_value(server_info_snapshot(None)).unwrap();
    assert!(
        !unknown
            .as_object()
            .expect("snapshot serializes as an object")
            .contains_key("uptimeSeconds")
    );
}

/// Cached enters the JSON only when a real value is sampled; old snapshots missing the field remain readable and unknown values do not expand the MCP output.
///
/// @author kongweiguang
#[test]
fn server_info_cached_memory_is_optional_and_serde_compatible() {
    let mut known = server_info_snapshot(None);
    known.memory.cached_bytes = Some(16 * 1024 * 1024);
    let encoded = serde_json::to_value(known).unwrap();
    assert_eq!(
        encoded["memory"]["cachedBytes"],
        serde_json::json!(16 * 1024 * 1024)
    );

    let mut legacy = encoded;
    legacy["memory"]
        .as_object_mut()
        .expect("memory serializes as an object")
        .remove("cachedBytes");
    let restored: ServerInfoSnapshot = serde_json::from_value(legacy).unwrap();
    assert_eq!(restored.memory.cached_bytes, None);

    let unknown = serde_json::to_value(server_info_snapshot(None)).unwrap();
    assert!(
        !unknown["memory"]
            .as_object()
            .expect("memory serializes as an object")
            .contains_key("cachedBytes")
    );
}

/// Uniformly constructs a minimal ServerInfo snapshot, so serialization regressions focus only on the compatibility semantics of new fields.
///
/// @author kongweiguang
fn server_info_snapshot(uptime_seconds: Option<u64>) -> ServerInfoSnapshot {
    ServerInfoSnapshot {
        target: ServerInfoTarget::Local,
        captured_at_unix_ms: 1,
        sample_times: ServerInfoSampleTimes::default(),
        uptime_seconds,
        hostname: None,
        operating_system: None,
        architecture: None,
        kernel: None,
        cpu: Default::default(),
        memory: Default::default(),
        disks: Vec::new(),
        network_counters: Vec::new(),
        network_rates: Vec::new(),
        process_count: None,
        running_process_count: None,
        processes: Vec::new(),
        disk_probe_status: ServerInfoProbeStatus::NotSampled,
        network_probe_status: ServerInfoProbeStatus::NotSampled,
        process_probe_status: ServerInfoProbeStatus::NotSampled,
        gpu_probe_status: ServerInfoProbeStatus::NotSampled,
        gpus: Vec::new(),
        npu_probe_status: ServerInfoProbeStatus::NotSampled,
        npus: Vec::new(),
    }
}

/// Verifies structured endpoint output brackets IPv6, avoiding ambiguity in the address and port boundary.
#[test]
fn forward_endpoint_formats_ipv6_without_ambiguity() {
    let endpoint = ForwardEndpoint::new("2001:db8::1", 443).unwrap();
    assert_eq!(endpoint.to_string(), "[2001:db8::1]:443");
}

/// Old configurations missing the newly added scope field can still be read; new requests save explicit proxy-intent metadata.
#[test]
fn port_forward_scope_metadata_is_backward_compatible() {
    let config = PortForwardConfig {
        host_id: HostId::new(),
        name: "scope roundtrip".to_owned(),
        kind: ForwardKind::RemoteDynamic,
        bind: ForwardEndpoint::new("127.0.0.1", 1080).unwrap(),
        destination: None,
        proxy_protocol: Some(ProxyProtocol::Socks5),
        remote_access_scope: Some(RemoteAccessScope::PrivateNetwork),
        proxy_apply_scope: ProxyApplyScope::ToolOnly,
    };
    let mut document = serde_json::to_value(&config).expect("serialize forward config");
    let fields = document
        .as_object_mut()
        .expect("forward config serializes as an object");
    fields.remove("proxyProtocol");
    fields.remove("remoteAccessScope");
    fields.remove("proxyApplyScope");

    let legacy: PortForwardConfig =
        serde_json::from_value(document).expect("legacy config receives defaults");
    assert_eq!(legacy.proxy_protocol, None);
    assert_eq!(legacy.remote_access_scope, None);
    assert_eq!(legacy.proxy_apply_scope, ProxyApplyScope::None);

    let serialized = serde_json::to_value(config).expect("serialize scoped forward config");
    assert_eq!(serialized["proxyProtocol"], "socks5");
    assert_eq!(serialized["remoteAccessScope"], "privateNetwork");
    assert_eq!(serialized["proxyApplyScope"], "toolOnly");
}
