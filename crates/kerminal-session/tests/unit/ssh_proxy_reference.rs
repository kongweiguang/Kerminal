//! Private unit tests for the SSH adapter validating proxy credential bindings at the route boundary.
//!
//! @author kongweiguang

use super::validate_profile;
use kerminal_application::AppError;
use kerminal_domain::{
    connections::{
        CredentialRef, HostConnectionProfile, HostEndpoint, ProxyProfile, ProxyProtocol,
        RemoteProtocol, RemoteShellDialect, SshAuthentication, SshRoute,
        credentials::{CredentialKind, CredentialMaterial, CredentialReference, CredentialScope},
    },
    identity::HostId,
};

/// Creates a proxy password ref from test parameters without resolving or exposing it as a secret.
fn credential_ref(
    kind: &str,
    host_id: &HostId,
    scope: &str,
    material: CredentialMaterial,
) -> CredentialRef {
    CredentialReference::new(
        CredentialKind::parse(kind).expect("valid kind"),
        host_id.clone(),
        CredentialScope::parse(scope).expect("valid scope"),
        material,
    )
    .expect("valid typed credential reference")
    .reference()
    .clone()
}

/// Creates a profile with explicit identity and proxy references so validation logic needs no network or user config parsing.
fn profile_with_proxy(
    host_id: HostId,
    username: &str,
    password: Option<CredentialRef>,
) -> HostConnectionProfile {
    HostConnectionProfile {
        host_id,
        protocol: RemoteProtocol::Ssh,
        endpoint: HostEndpoint {
            host: "target.example".to_owned(),
            port: 22,
            username: "target-user".to_owned(),
        },
        authentication: Some(SshAuthentication::Agent),
        rdp_password: None,
        route: SshRoute {
            proxy: Some(ProxyProfile {
                protocol: ProxyProtocol::Socks5,
                endpoint: HostEndpoint {
                    host: "proxy.example".to_owned(),
                    port: 1080,
                    username: username.to_owned(),
                },
                password,
            }),
            jump_hosts: Vec::new(),
        },
        shell_dialect: RemoteShellDialect::Unknown,
        connect_timeout_ms: 10_000,
        keepalive_interval_ms: None,
        forward_agent: false,
        host_key_policy: Default::default(),
    }
}

/// A new business reference passes only when kind, actual HostId, proxy scope, Password, and username all match.
#[test]
fn validates_proxy_reference_at_the_host_route_boundary() {
    let host_id = HostId::new();
    let reference = credential_ref(
        "proxy-host",
        &host_id,
        "proxy-00112233445566778899aabbccddeeff",
        CredentialMaterial::Password,
    );
    let profile = profile_with_proxy(host_id, "proxy-user", Some(reference));

    assert!(validate_profile(&profile).is_ok());
}

/// Wrong slot, wrong host, target scope, non-password material, and a missing proxy username all fail closed.
#[test]
fn rejects_cross_slot_or_unusable_proxy_references() {
    let host_id = HostId::new();
    let other_host_id = HostId::new();
    let invalid_references = [
        credential_ref(
            "ssh-host",
            &host_id,
            "proxy-00112233445566778899aabbccddeeff",
            CredentialMaterial::Password,
        ),
        credential_ref(
            "proxy-host",
            &other_host_id,
            "proxy-00112233445566778899aabbccddeeff",
            CredentialMaterial::Password,
        ),
        credential_ref(
            "proxy-host",
            &host_id,
            "target-unique",
            CredentialMaterial::Password,
        ),
        credential_ref(
            "proxy-host",
            &host_id,
            "proxy-00112233445566778899aabbccddeeff",
            CredentialMaterial::PrivateKey,
        ),
        credential_ref(
            "proxy-host",
            &host_id,
            "proxy-nottransaction",
            CredentialMaterial::Password,
        ),
    ];
    for reference in invalid_references {
        let profile = profile_with_proxy(host_id.clone(), "proxy-user", Some(reference));
        assert!(matches!(
            validate_profile(&profile),
            Err(AppError::Invalid { .. })
        ));
    }

    let password = credential_ref(
        "proxy-host",
        &host_id,
        "proxy-00112233445566778899aabbccddeeff",
        CredentialMaterial::Password,
    );
    let profile = profile_with_proxy(host_id, "", Some(password));
    assert!(matches!(
        validate_profile(&profile),
        Err(AppError::Invalid { .. })
    ));
}
