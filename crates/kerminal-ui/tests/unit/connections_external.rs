//! It’s a pure logical test of the external connection actions.
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use kerminal_application::{
    AppResult,
    platform::external_launch::{
        ExternalLaunchIntent, ExternalLaunchOutcome, ExternalRoutedTarget,
        ExternalTargetClassification, ExternalTargetIdentity, ExternalTargetLease,
        ExternalTargetLeaseOwner,
    },
};
use kerminal_domain::{
    connections::{HostEndpoint, RemoteProtocol},
    identity::HostId,
};

use super::{
    external_intent_supported, take_current_external_username_result, validate_external_username,
};

struct CountingLeaseOwner(Arc<AtomicUsize>);

impl ExternalTargetLeaseOwner for CountingLeaseOwner {
    /// Testing the "owner" role does not require any persistent storage measures. The "retain" operation simply simulates the successful creation of valid scopes.
    fn retain_scope(&self, _host_id: &HostId) -> AppResult<()> {
        Ok(())
    }

    /// Record the RAII release process when the expired UI callback discards the last target.
    fn release_scope(&self, _host_id: &HostId) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Only SSH terminals and SFTP transfers are allowed to be associated with each other. This prevents external parameters from being silently converted into other protocols.
#[test]
fn external_intent_requires_its_matching_protocol() {
    let ssh = ExternalLaunchIntent::SshTerminal {
        remote_command: Vec::new(),
    };
    let sftp = ExternalLaunchIntent::SftpTransfer {
        remote_path: "/".to_owned(),
    };

    assert!(external_intent_supported(RemoteProtocol::Ssh, &ssh));
    assert!(external_intent_supported(RemoteProtocol::Sftp, &sftp));
    assert!(!external_intent_supported(RemoteProtocol::Sftp, &ssh));
    assert!(!external_intent_supported(RemoteProtocol::Ssh, &sftp));
    assert!(!external_intent_supported(RemoteProtocol::Telnet, &ssh));
}

/// The explicit username only requires validation at the beginning and end of the string. Case sensitivity is preserved, and null values as well as characters that are used for special purposes are rejected.
#[test]
fn external_username_requires_explicit_safe_input() {
    assert_eq!(
        validate_external_username("  Alice  ").expect("trimmed username is valid"),
        "Alice"
    );
    assert!(validate_external_username("  ").is_err());
    assert!(validate_external_username("alice\nexample").is_err());
}

/// After canceling, any subsequent connections that are delayed will not be allowed to enter the workspace, and the temporary targets associated with those connections must be released.
///
/// @author kongweiguang
#[test]
fn cancelled_username_prompt_drops_late_target_lease() {
    let released = Arc::new(AtomicUsize::new(0));
    let lease = ExternalTargetLease::new_registered(
        HostId::parse("external:late-username-test").expect("external host id is valid"),
        Arc::new(CountingLeaseOwner(Arc::clone(&released))),
    )
    .expect("registered lease is valid");
    let result = Ok(ExternalLaunchOutcome::Ready {
        target: ExternalRoutedTarget {
            lease,
            identity: ExternalTargetIdentity {
                protocol: RemoteProtocol::Ssh,
                endpoint: HostEndpoint {
                    host: "host.example".to_owned(),
                    port: 22,
                    username: "alice".to_owned(),
                },
                jump_hosts: Vec::new(),
            },
            classification: ExternalTargetClassification::RestrictedUnknown,
            intent: ExternalLaunchIntent::SshTerminal {
                remote_command: Vec::new(),
            },
            display_name: None,
            authentication_required: false,
            password_retry_available: true,
            open_sftp_after_connect: false,
        },
    });

    assert!(take_current_external_username_result(3, 4, result).is_none());
    assert_eq!(released.load(Ordering::SeqCst), 1);
}
