//! Security mapping and field boundary testing for the ops interaction form.
//!
//! @author kongweiguang

use super::{
    ForwardBindScope, ForwardFormDrafts, ForwardFormTransition, OperationsFormError,
    container_command, default_forward_name, forward_config, next_forward_form_open,
};
use kerminal_core::model::{
    identity::HostId,
    operations::{ForwardKind, ProxyApplyScope, ProxyProtocol, RemoteAccessScope},
};

/// The port, endpoint, and listening range of the Add form are consistent with the four main SSH forwarding scenarios.
///
/// @author kongweiguang
#[test]
fn forward_add_defaults_match_main_scenarios() {
    let drafts = ForwardFormDrafts::main_defaults();

    assert_eq!(drafts.local_bind_host, "127.0.0.1");
    assert_eq!(drafts.local_custom_bind_host, "127.0.0.1");
    assert_eq!(drafts.local_bind_scope, ForwardBindScope::Loopback);
    assert_eq!(drafts.local_listen_port, "15432");
    assert_eq!(drafts.host_target_host, "127.0.0.1");
    assert_eq!(drafts.host_target_port, "5432");

    assert_eq!(drafts.remote_bind_host, "127.0.0.1");
    assert_eq!(drafts.remote_custom_bind_host, "127.0.0.1");
    assert_eq!(drafts.remote_bind_scope, ForwardBindScope::Loopback);
    assert_eq!(drafts.remote_listen_port, "18080");
    assert_eq!(drafts.local_target_host, "127.0.0.1");
    assert_eq!(drafts.local_target_port, "3000");
    assert_eq!(drafts.local_socks_port, "1080");
}

/// When the name is left empty, the system will use the main native host name along with the appropriate OpenSSH forwarding flag for submission.
///
/// @author kongweiguang
#[test]
fn unnamed_forward_uses_main_host_and_kind_default() {
    assert_eq!(
        default_forward_name("Build host", ForwardKind::Local),
        "Build host -L"
    );
    assert_eq!(
        default_forward_name("Build host", ForwardKind::Remote),
        "Build host -R"
    );
    assert_eq!(
        default_forward_name("Build host", ForwardKind::Dynamic),
        "Build host -D"
    );
    assert_eq!(
        default_forward_name("Build host", ForwardKind::RemoteDynamic),
        "Build host -R"
    );
}

/// The parameter row retains a separate argv entry. Spaces cannot be interpreted by the UI as shell separators.
#[test]
fn exec_command_keeps_each_argument_as_one_argv_item() {
    let command = container_command(
        "/usr/bin/tool",
        vec!["--label".to_owned(), "two words".to_owned()],
    )
    .expect("valid structured command");
    assert_eq!(command, ["/usr/bin/tool", "--label", "two words"]);
}

/// The name of the container program must not contain spaces, to prevent the shell command line from being misinterpreted as the executable path.
#[test]
fn exec_command_rejects_shell_like_program_text() {
    assert_eq!(
        container_command("sh -c echo", Vec::new()),
        Err(OperationsFormError::InvalidProgram),
    );
}

/// For standard SSH forwarding, it is necessary to have a target endpoint, and the remote listening port must be explicitly set to loopback.
#[test]
fn local_forward_maps_explicit_host_and_endpoints() {
    let host = HostId::parse("host-1").expect("valid host id");
    let config = forward_config(
        Some(host.clone()),
        "database",
        ForwardKind::Local,
        "127.0.0.1",
        "15432",
        "db.internal",
        "5432",
    )
    .expect("valid local forward");
    assert_eq!(config.host_id, host);
    assert_eq!(config.bind.port.get(), 15432);
    assert_eq!(
        config
            .destination
            .as_ref()
            .map(|endpoint| endpoint.port.get()),
        Some(5432)
    );
    assert_eq!(config.remote_access_scope, None);
    assert_eq!(config.proxy_apply_scope, ProxyApplyScope::None);
}

/// The `bind` of Remote is located on the SSH host, while the destination location is the local machine that initiates the SSH connection.
#[test]
fn remote_forward_maps_host_listener_to_local_destination() {
    let config = forward_config(
        Some(HostId::parse("host-remote").expect("valid host id")),
        "local-web",
        ForwardKind::Remote,
        "127.0.0.1",
        "18080",
        "127.0.0.1",
        "3000",
    )
    .expect("valid remote forward");

    assert_eq!(config.bind.host, "127.0.0.1");
    assert_eq!(config.bind.port.get(), 18080);
    let destination = config.destination.expect("remote forward has destination");
    assert_eq!(destination.host, "127.0.0.1");
    assert_eq!(destination.port.get(), 3000);
    assert_eq!(
        config.remote_access_scope,
        Some(RemoteAccessScope::Loopback)
    );
}

/// Local dynamic forwarding always uses SOCKS5 protocol. It does not require any static target addresses or listening ranges.
#[test]
fn local_dynamic_forward_has_no_fixed_destination() {
    let config = forward_config(
        Some(HostId::parse("host-socks").expect("valid host id")),
        "local-socks",
        ForwardKind::Dynamic,
        "127.0.0.1",
        "1080",
        "",
        "",
    )
    .expect("valid local dynamic forward");

    assert_eq!(config.destination, None);
    assert_eq!(config.proxy_protocol, Some(ProxyProtocol::Socks5));
    assert_eq!(config.remote_access_scope, None);
}

/// Dynamic forwarding uses SOCKS5 protocols, and does not support static target addresses. Remote dynamic forwarding still adheres to the limitations related to loopback addresses.
#[test]
fn remote_dynamic_forward_has_no_fixed_destination() {
    let config = forward_config(
        Some(HostId::parse("host-2").expect("valid host id")),
        "socks",
        ForwardKind::RemoteDynamic,
        "127.0.0.1",
        "1080",
        "",
        "",
    )
    .expect("valid remote dynamic forward");
    assert_eq!(config.destination, None);
    assert_eq!(config.proxy_protocol, Some(ProxyProtocol::Socks5));
    assert_eq!(
        config.remote_access_scope,
        Some(RemoteAccessScope::Loopback)
    );
}

/// When the remote listening address uses all interfaces, the domain metadata will accurately reflect the explicitly defined binding range of the user.
#[test]
fn remote_forward_scope_matches_bind_address() {
    let config = forward_config(
        Some(HostId::parse("host-remote").expect("valid host id")),
        "public-socks",
        ForwardKind::RemoteDynamic,
        "0.0.0.0",
        "1080",
        "",
        "",
    )
    .expect("valid remote dynamic forward");
    assert_eq!(
        config.remote_access_scope,
        Some(RemoteAccessScope::AllInterfaces)
    );
}

/// The local loopback address, localhost, should not be included in the custom external listening range.
#[test]
fn remote_localhost_bind_is_classified_as_loopback() {
    let config = forward_config(
        Some(HostId::parse("host-localhost").expect("valid host id")),
        "localhost-only",
        ForwardKind::Remote,
        "localhost",
        "8080",
        "127.0.0.1",
        "3000",
    )
    .expect("valid remote forward");

    assert_eq!(
        config.remote_access_scope,
        Some(RemoteAccessScope::Loopback)
    );
}

/// IPv6 ULA belongs to the private network range. The default hostname does not automatically determine the actual listening interface after resolution.
#[test]
fn remote_scope_handles_ipv6_ula_and_custom_hostname() {
    let host = Some(HostId::parse("host-private").expect("valid host id"));
    let private = forward_config(
        host.clone(),
        "private-v6",
        ForwardKind::Remote,
        "fd12:3456::1",
        "8443",
        "service.internal",
        "443",
    )
    .expect("valid remote forward");
    assert_eq!(
        private.remote_access_scope,
        Some(RemoteAccessScope::PrivateNetwork)
    );

    let custom = forward_config(
        host,
        "custom-host",
        ForwardKind::Remote,
        "gateway.example.test",
        "8443",
        "service.internal",
        "443",
    )
    .expect("valid remote forward");
    assert_eq!(custom.remote_access_scope, Some(RemoteAccessScope::Custom));
}

/// SSH forward does not create a connection from the local host to a default target host. It also does not accept zero-port addresses as targets.
#[test]
fn forward_requires_selected_host_and_nonzero_port() {
    assert_eq!(
        forward_config(
            None,
            "db",
            ForwardKind::Local,
            "127.0.0.1",
            "5432",
            "db",
            "5432"
        ),
        Err(OperationsFormError::MissingSshHost),
    );
    assert_eq!(
        forward_config(
            Some(HostId::parse("host-3").expect("valid host id")),
            "db",
            ForwardKind::Local,
            "127.0.0.1",
            "0",
            "db",
            "5432",
        ),
        Err(OperationsFormError::InvalidBindEndpoint),
    );
    assert_eq!(
        forward_config(
            Some(HostId::parse("host-4").expect("valid host id")),
            "db",
            ForwardKind::Local,
            "127.0.0.1",
            "5432",
            "db.internal",
            "invalid",
        ),
        Err(OperationsFormError::InvalidDestinationEndpoint),
    );
    assert_ne!(
        OperationsFormError::InvalidBindEndpoint.message(),
        OperationsFormError::InvalidDestinationEndpoint.message(),
    );
    assert_eq!(
        forward_config(
            Some(HostId::parse("host-5").expect("valid host id")),
            "db",
            ForwardKind::Local,
            "127.0.0.1",
            "5432",
            "",
            "",
        ),
        Err(OperationsFormError::MissingDestination),
    );
}

/// Failed to create a new form. The form remains in the state where it was created. You can cancel or return to the list state if successful.
///
/// @author kongweiguang
#[test]
fn forward_form_transitions_keep_failure_editable_and_return_after_success() {
    let mut form_open = false;
    form_open = next_forward_form_open(form_open, ForwardFormTransition::Add);
    assert!(form_open);

    form_open = next_forward_form_open(form_open, ForwardFormTransition::CreateFailed);
    assert!(form_open);

    form_open = next_forward_form_open(form_open, ForwardFormTransition::Cancel);
    assert!(!form_open);

    form_open = next_forward_form_open(form_open, ForwardFormTransition::Add);
    assert!(form_open);
    form_open = next_forward_form_open(form_open, ForwardFormTransition::CreateSucceeded);
    assert!(!form_open);
}
