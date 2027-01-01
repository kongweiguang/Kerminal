//! External unit tests for use cases where connection detection has not been saved.
//!
//! @author kongweiguang

use super::*;
use crate::connections::credentials::SecretValue;
use crate::connections::management::HostRouteSettings;
use std::path::PathBuf;

/// The construction process does not access any resources, thereby verifying the boundaries of the test detection plan itself.
///
/// @author kongweiguang
fn ssh_draft(mode: HostAuthenticationMode) -> HostDraft {
    HostDraft {
        id: None,
        group_id: None,
        name: "probe test".to_owned(),
        note: None,
        protocol: RemoteProtocol::Ssh,
        endpoint: HostEndpoint {
            host: "example.invalid".to_owned(),
            port: 22,
            username: "user".to_owned(),
        },
        authentication: match mode {
            HostAuthenticationMode::Agent => Some(SshAuthentication::Agent),
            HostAuthenticationMode::Password => None,
            HostAuthenticationMode::PrivateKey => Some(SshAuthentication::PrivateKey {
                path: Some(PathBuf::from("C:/keys/id_ed25519")),
                secret: None,
                passphrase: None,
            }),
            HostAuthenticationMode::NoAuth => Some(SshAuthentication::NoAuth),
        },
        authentication_mode: mode,
        rdp_password: None,
        route: HostRouteSettings::default(),
        serial: None,
        tags: Vec::new(),
        sort_order: 0,
        connect_timeout_ms: 30_000,
        keepalive_interval_ms: Some(60_000),
        terminal_options: Default::default(),
        sftp_options: Default::default(),
        rdp_display: Default::default(),
    }
}

/// Explicit NoAuth detection is denoted as “NoAuth”. Using an ordinary password still results in rejection; NoAuth does not accept any authentication credentials for secret slots either.
/// @author kongweiguang
#[test]
fn probe_plan_supports_no_auth_and_rejects_secret_slots() {
    let built = build_probe_target(request(
        ssh_draft(HostAuthenticationMode::NoAuth),
        Vec::new(),
    ))
    .expect("explicit no-auth probe is valid without credential changes");
    assert_eq!(
        built.profile.authentication,
        Some(SshAuthentication::NoAuth)
    );

    assert!(
        build_probe_target(request(
            ssh_draft(HostAuthenticationMode::Password),
            Vec::new(),
        ))
        .is_err(),
        "ordinary password still requires a secret"
    );
    for change in [
        HostCredentialChange::Replace {
            slot: HostCredentialSlot::TargetPassword,
            secret: SecretValue::new("should-not-apply".to_owned()),
        },
        HostCredentialChange::Clear {
            slot: HostCredentialSlot::TargetPassword,
        },
        HostCredentialChange::Clear {
            slot: HostCredentialSlot::TargetPrivateKey,
        },
    ] {
        assert!(
            build_probe_target(request(
                ssh_draft(HostAuthenticationMode::NoAuth),
                vec![change],
            ))
            .is_err(),
            "no-auth must reject target secret slots"
        );
    }
}

/// The request constructor helps to reduce the number of test concerns. By default, credentials are not provided.
fn request(draft: HostDraft, changes: Vec<HostCredentialChange>) -> ConnectionProbeRequest {
    ConnectionProbeRequest {
        draft,
        credential_changes: changes,
        timeout: Duration::from_secs(10),
    }
}

/// Create one-time secrets using custom strings. Ensure that the detection fixtures are consistent with those used for zeroing credentials.
#[test]
fn probe_plan_uses_ephemeral_reference_for_new_password() {
    let built = build_probe_target(request(
        ssh_draft(HostAuthenticationMode::Password),
        vec![HostCredentialChange::Replace {
            slot: HostCredentialSlot::TargetPassword,
            secret: SecretValue::new("test secret".to_owned()),
        }],
    ))
    .expect("valid SSH probe draft");

    let SshAuthentication::Password { secret } = built
        .profile
        .authentication
        .as_ref()
        .expect("password auth")
    else {
        panic!("password mode must remain password auth");
    };
    assert_eq!(built.transient_credentials.len(), 1);
    assert_eq!(secret, &built.transient_credentials[0].reference);
    let ProbeCredentialMaterial::Password(value) = &built.transient_credentials[0].material else {
        panic!("target password must keep password material");
    };
    assert_eq!(value.as_str(), "test secret");
    assert!(!format!("{:?}", built.transient_credentials[0]).contains("test secret"));
}

/// The temporary connection detection uses the same SSH security settings as those in the host draft file. This ensures that the detection results do not conflict with the saved profile data.
#[test]
fn ssh_probe_plan_preserves_host_security_options() {
    let mut draft = ssh_draft(HostAuthenticationMode::Agent);
    draft.terminal_options.forward_agent = true;
    draft.terminal_options.host_key_policy = kerminal_domain::connections::SshHostKeyPolicy::Strict;
    let built = build_probe_target(request(draft, Vec::new())).expect("合法 SSH 草稿");
    assert!(built.profile.forward_agent);
    assert_eq!(
        built.profile.host_key_policy,
        kerminal_domain::connections::SshHostKeyPolicy::Strict
    );
}

/// Confirm that the RDP availability check does not involve submitting any sensitive information to the client or network targets.
#[test]
fn probe_plan_drops_rdp_password_without_client_or_network_payload() {
    let mut draft = ssh_draft(HostAuthenticationMode::Agent);
    draft.protocol = RemoteProtocol::Rdp;
    draft.endpoint = HostEndpoint {
        host: "rdp.example.invalid".to_owned(),
        port: 3389,
        username: String::new(),
    };
    draft.authentication = None;

    let built = build_probe_target(request(
        draft,
        vec![HostCredentialChange::Replace {
            slot: HostCredentialSlot::RdpPassword,
            secret: SecretValue::new("must never reach client".to_owned()),
        }],
    ))
    .expect("valid availability-only RDP probe");

    assert!(built.transient_credentials.is_empty());
    assert!(built.profile.rdp_password.is_none());
}

/// The client mode must be enabled when using the draft mode to connect to the adapter. Only the shared directories in the built-in mode are involved in the testing process.
/// @author kongweiguang
#[test]
fn rdp_probe_plan_preserves_mode_and_ignores_external_folder_draft() {
    let mut draft = ssh_draft(HostAuthenticationMode::Agent);
    draft.protocol = RemoteProtocol::Rdp;
    draft.endpoint.port = 3389;
    draft.authentication = None;
    draft.rdp_display.client_mode = RdpClientMode::Embedded;
    let built = build_probe_target(request(draft.clone(), Vec::new())).expect("embedded probe");
    assert_eq!(built.rdp_client_mode, RdpClientMode::Embedded);
    draft
        .rdp_display
        .shared_folders
        .push(crate::connections::management::RdpSharedFolder {
            name: "bad/name".into(),
            path: "relative".into(),
            read_only: false,
        });
    assert!(build_probe_target(request(draft.clone(), Vec::new())).is_err());
    draft.rdp_display.client_mode = RdpClientMode::External;
    let built = build_probe_target(request(draft, Vec::new()))
        .expect("external ignores hidden folder draft");
    assert_eq!(built.rdp_client_mode, RdpClientMode::External);
}

/// Make sure that SFTP detection only transmits the verified root directory. If this option is not configured, it will point to the root directory, which is consistent with the UI setting.
///
/// @author kongweiguang
#[test]
fn sftp_probe_plan_carries_normalized_start_directory_and_root_default() {
    let mut draft = ssh_draft(HostAuthenticationMode::Agent);
    draft.protocol = RemoteProtocol::Sftp;
    draft.sftp_options.remote_start_directory = Some("/srv//workspace/./project".to_owned());
    let configured = build_probe_target(request(draft, Vec::new())).expect("valid SFTP path");
    assert_eq!(
        configured
            .sftp_remote_start_directory
            .as_ref()
            .map(|path| path.as_str()),
        Some("/srv/workspace/project")
    );

    let mut draft = ssh_draft(HostAuthenticationMode::Agent);
    draft.protocol = RemoteProtocol::Sftp;
    let defaulted = build_probe_target(request(draft, Vec::new())).expect("root directory");
    assert_eq!(
        defaulted
            .sftp_remote_start_directory
            .as_ref()
            .map(|path| path.as_str()),
        Some("/")
    );
}

/// SSH only includes subsystem detection when SFTP is also enabled as an option. Additionally, the same verified initial path is reused throughout the process.
/// @author kongweiguang
#[test]
fn ssh_probe_plan_records_optional_sftp_check_and_directory() {
    let mut draft = ssh_draft(HostAuthenticationMode::Agent);
    draft.sftp_options.remote_start_directory = Some("/srv/files".to_owned());
    let enabled = build_probe_target(request(draft.clone(), Vec::new())).expect("SSH draft");
    assert!(enabled.check_optional_sftp);
    assert_eq!(
        enabled
            .sftp_remote_start_directory
            .as_ref()
            .map(|path| path.as_str()),
        Some("/srv/files")
    );

    draft.sftp_options.enabled = false;
    let disabled = build_probe_target(request(draft, Vec::new())).expect("SSH draft");
    assert!(!disabled.check_optional_sftp);
    assert!(disabled.sftp_remote_start_directory.is_none());
}

/// Serial initialization errors are identified using stable field IDs. When the device or baud rate is invalid, transmission will not proceed to the backend stage.
/// @author kongweiguang
#[test]
fn serial_probe_input_issues_identify_the_invalid_field() {
    let mut draft = ssh_draft(HostAuthenticationMode::Agent);
    draft.protocol = RemoteProtocol::Serial;
    draft.serial = Some(SerialSessionTarget::new(PathBuf::new()));
    assert_eq!(
        serial_probe_input_issue(&draft),
        Some((ProbeField::SerialDevice, "串口设备路径不能为空"))
    );

    let mut serial = SerialSessionTarget::new(PathBuf::from("/dev/ttyUSB0"));
    serial.baud_rate = 0;
    draft.serial = Some(serial);
    assert_eq!(
        serial_probe_input_issue(&draft),
        Some((ProbeField::SerialBaud, "串口波特率必须大于零"))
    );
}

/// Rejected. The probe path attempted to bypass the existing rules and access the SFTP adapter. This could lead to inconsistencies between the detected conditions and the actual configuration requirements.
///
/// @author kongweiguang
#[test]
fn sftp_probe_plan_rejects_relative_and_parent_start_directories() {
    for path in ["relative/path", "/srv/../etc"] {
        let mut draft = ssh_draft(HostAuthenticationMode::Agent);
        draft.protocol = RemoteProtocol::Sftp;
        draft.sftp_options.remote_start_directory = Some(path.to_owned());
        assert!(
            build_probe_target(request(draft, Vec::new())).is_err(),
            "{path}"
        );
    }
}

#[test]
fn probe_plan_rejects_wrong_protocol_credential_slot_and_missing_password() {
    let telnet_draft = HostDraft {
        protocol: RemoteProtocol::Telnet,
        endpoint: HostEndpoint {
            host: "example.invalid".to_owned(),
            port: 23,
            username: String::new(),
        },
        authentication: None,
        serial: None,
        ..ssh_draft(HostAuthenticationMode::Agent)
    };
    assert!(
        build_probe_target(request(
            telnet_draft,
            vec![HostCredentialChange::Clear {
                slot: HostCredentialSlot::TargetPassword,
            }],
        ))
        .is_err()
    );

    assert!(
        build_probe_target(request(
            ssh_draft(HostAuthenticationMode::Password),
            vec![HostCredentialChange::Clear {
                slot: HostCredentialSlot::TargetPassword,
            }],
        ))
        .is_err()
    );
}

#[test]
fn duplicate_credential_slot_is_rejected_before_probe() {
    let changes = vec![
        HostCredentialChange::Clear {
            slot: HostCredentialSlot::TargetPassword,
        },
        HostCredentialChange::Clear {
            slot: HostCredentialSlot::TargetPassword,
        },
    ];
    assert!(
        build_probe_target(request(
            ssh_draft(HostAuthenticationMode::Password),
            changes,
        ))
        .is_err()
    );
}
