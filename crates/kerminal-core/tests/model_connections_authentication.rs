//! Regression for the no-auth SSH domain value and its distinction from the original missing-credentials semantics.
//!
//! @author kongweiguang

use std::path::Path;

use kerminal_core::model::connections::{
    HostEndpoint, SshAuthentication, SshJumpHost, is_valid_private_key_path,
    is_valid_private_key_path_str,
};

/// Explicit no-auth keeps a separate readable name in diagnostic output, not confused with password/private-key redaction labels.
#[test]
fn no_auth_debug_is_distinct_and_does_not_leak_credentials() {
    assert_eq!(format!("{:?}", SshAuthentication::NoAuth), "NoAuth");
    assert_eq!(format!("{:?}", SshAuthentication::Agent), "Agent");
    let password = SshAuthentication::Password {
        secret: kerminal_core::model::connections::CredentialRef::new(
            "credential:kerminal:ssh:host-1:target:password:v1",
        )
        .expect("valid credential reference"),
    };
    assert_eq!(format!("{password:?}"), "Password([redacted])");
}

/// The shared private key path validation rejects whitespace, empty strings, and control characters, while accepting normal absolute or relative paths.
#[test]
fn private_key_path_structure_validation_rejects_blank_and_control_characters() {
    assert!(is_valid_private_key_path_str(
        "/home/tester/.ssh/id_ed25519"
    ));
    assert!(is_valid_private_key_path_str("id_ed25519"));
    assert!(!is_valid_private_key_path_str(""));
    assert!(!is_valid_private_key_path_str("   "));
    assert!(!is_valid_private_key_path_str("/tmp/key\nvalue"));
    assert!(!is_valid_private_key_path_str("/tmp/\u{0007}key"));
    assert!(is_valid_private_key_path(Path::new("/tmp/key")));
    assert!(!is_valid_private_key_path(Path::new("   ")));
}

/// Jump host authentication keeps explicit enum values; no-auth can be saved as an independent jump host auth configuration.
#[test]
fn jump_host_holds_explicit_no_auth_authentication() {
    let jump = SshJumpHost {
        endpoint: HostEndpoint {
            host: "jump.example.invalid".to_owned(),
            port: 22,
            username: "bootstrap".to_owned(),
        },
        authentication: SshAuthentication::NoAuth,
    };
    assert_eq!(jump.authentication, SshAuthentication::NoAuth);
    assert_ne!(jump.authentication, SshAuthentication::Agent);
}
