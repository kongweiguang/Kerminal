//! The status of retaining, replacing, and explicitly clearing the connection editor proxy password has been restored.
//!
//! @author kongweiguang

use super::super::form_render::{
    endpoint_port_column_min_width_px, network_field_widths_px, protocol_options,
};
use super::{
    HostCredentialChange, HostCredentialSlot, HostEditorField, HostEditorSection,
    HostEditorValidationIssue, append_secret_credential_change, default_authentication,
    has_unsaved_protocol_draft, initial_host_editor_protocol, optional_option_text,
    parse_option_number, private_key_file_source_selected, project_rdp_password,
    proxy_password_matches_route, serial_data_bits_options, serial_flow_options,
    serial_parity_options, serial_stop_bits_options,
    should_clear_saved_private_key_for_file_source,
};
use kerminal_core::model::connections::{
    CredentialRef, HostEndpoint, ProxyProfile, ProxyProtocol, RemoteProtocol,
};
use kerminal_core::model::sessions::{
    SerialDataBits, SerialFlowControl, SerialParity, SerialStopBits,
};
use kerminal_core::{
    AppError,
    connections::management::{HostAuthenticationMode, HostSftpOptions},
};
use zeroize::Zeroizing;

/// The new form only displays those protocols that are enabled. The “Local” option is always available. Even if a protocol is disabled, the original protocol used in the form will still be retained.
/// @author kongweiguang
#[test]
fn disabled_protocols_leave_new_candidates_but_keep_locked_selection() {
    let enabled =
        |protocol: RemoteProtocol| !matches!(protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp);

    let options = protocol_options(enabled, None);
    let protocols = options
        .iter()
        .filter_map(|(protocol, _)| *protocol)
        .collect::<Vec<_>>();
    assert!(!protocols.contains(&RemoteProtocol::Ssh));
    assert!(!protocols.contains(&RemoteProtocol::Sftp));
    assert!(protocols.contains(&RemoteProtocol::Rdp));
    assert!(protocols.contains(&RemoteProtocol::Telnet));
    assert!(protocols.contains(&RemoteProtocol::Serial));
    assert!(options.iter().any(|(protocol, _)| protocol.is_none()));

    // The originally locked agreement will still appear, but the caller will render it as disabled; there is no mandatory switch to the user form.
    let preserved = protocol_options(enabled, Some(RemoteProtocol::Ssh));
    assert!(
        preserved
            .iter()
            .any(|(protocol, _)| *protocol == Some(RemoteProtocol::Ssh))
    );
}

/// When no units are disabled, the order of protocol candidates remains unchanged, and the complete set is preserved. This approach reverts to the existing behavior in non-gate scenarios.
/// @author kongweiguang
#[test]
fn all_enabled_protocols_keep_existing_candidates() {
    let options = protocol_options(|_| true, None);
    assert_eq!(
        options
            .iter()
            .map(|(protocol, label)| (*protocol, *label))
            .collect::<Vec<_>>(),
        vec![
            (Some(RemoteProtocol::Ssh), "SSH"),
            (Some(RemoteProtocol::Sftp), "SFTP"),
            (None, "Local"),
            (Some(RemoteProtocol::Rdp), "RDP"),
            (Some(RemoteProtocol::Telnet), "Telnet"),
            (Some(RemoteProtocol::Serial), "Serial"),
        ]
    );
}

/// Even when the active page is clean, the “dirty” state associated with hidden protocols should still be retained. Only after returning to the previous state can the correct confirmation message for closing the application be displayed.
/// @author kongweiguang
#[test]
fn hidden_protocol_dirty_state_is_aggregated_with_active_draft() {
    assert!(has_unsaved_protocol_draft(false, [true, false].into_iter()));
    assert!(has_unsaved_protocol_draft(true, [false, false].into_iter()));
    assert!(!has_unsaved_protocol_draft(
        false,
        [false, false].into_iter()
    ));
}

/// The file source only requires the old vault keys to be cleared if there are valid paths and existing references. Empty values should not be used to avoid accidentally deleting credentials.
/// @author kongweiguang
#[test]
fn private_key_file_source_clears_only_an_existing_key_for_a_nonempty_path() {
    assert!(private_key_file_source_selected(
        "C:\\keys\\id_ed25519",
        true
    ));
    assert!(!private_key_file_source_selected("", true));
    assert!(!private_key_file_source_selected(
        "C:\\keys\\id_ed25519",
        false
    ));

    assert!(should_clear_saved_private_key_for_file_source(
        true,
        "C:\\keys\\id_ed25519",
        true,
    ));
    assert!(!should_clear_saved_private_key_for_file_source(
        true, "", true
    ));
    assert!(!should_clear_saved_private_key_for_file_source(
        true,
        "C:\\keys\\id_ed25519",
        false,
    ));
    assert!(!should_clear_saved_private_key_for_file_source(
        false,
        "C:\\keys\\id_ed25519",
        true,
    ));
}

/// The layout column can accommodate inline labels, spacing, and at least 80px of input at the same time, to prevent the default port value from being cut off in narrow layouts.
/// @author kongweiguang
#[test]
fn endpoint_port_column_reserves_readable_input_width() {
    assert!(endpoint_port_column_min_width_px() >= 184.0);
}

/// For network tags, reuse the 8rem alignment axis. The description of the range should be placed below the input field. The numerical control elements will still maintain a readable upper limit.
/// @author kongweiguang
#[test]
fn network_numeric_fields_keep_readable_labels_and_bounded_controls() {
    let (label_width, control_max_width) = network_field_widths_px();

    assert_eq!(label_width, 128.0);
    assert!((144.0..=224.0).contains(&control_max_width));
}

/// If the baseline is not displayed and the input is empty, the original reference will remain intact. This prevents the deletion of saved credentials in case of parser or decryption failures.
/// @author kongweiguang
#[test]
fn empty_unloaded_password_keeps_saved_reference() {
    let mut changes = Vec::new();
    append_secret_credential_change(
        &mut changes,
        HostCredentialSlot::ProxyPassword,
        None,
        String::new(),
        true,
    );

    assert!(changes.is_empty());
}

/// The new password only generates replacement requests for the corresponding slots; the plaintext data is not stored in the host’s cache.
/// @author kongweiguang
#[test]
fn entered_proxy_password_replaces_the_proxy_slot() {
    let mut changes = Vec::new();
    append_secret_credential_change(
        &mut changes,
        HostCredentialSlot::ProxyPassword,
        None,
        "one-time secret".to_owned(),
        true,
    );

    assert!(matches!(
        changes.as_slice(),
        [HostCredentialChange::Replace {
            slot: HostCredentialSlot::ProxyPassword,
            ..
        }]
    ));
}

/// After the saved password is displayed, if there are no changes made to the original references, select “Clear” to cancel the submission. If modifications need to be made, choose “Replace” to update the submitted data.
/// @author kongweiguang
#[test]
fn echoed_secret_keeps_clears_or_replaces_based_on_direct_input_edits() {
    let saved = Zeroizing::new("saved-secret".to_owned());
    for slot in [
        HostCredentialSlot::TargetPassword,
        HostCredentialSlot::TargetKeyPassphrase,
        HostCredentialSlot::RdpPassword,
        HostCredentialSlot::ProxyPassword,
        HostCredentialSlot::JumpPassword(0),
        HostCredentialSlot::JumpKeyPassphrase(0),
    ] {
        let mut unchanged = Vec::new();
        append_secret_credential_change(
            &mut unchanged,
            slot,
            Some(&saved),
            "saved-secret".to_owned(),
            true,
        );
        assert!(unchanged.is_empty());

        let mut cleared = Vec::new();
        append_secret_credential_change(&mut cleared, slot, Some(&saved), String::new(), true);
        assert!(matches!(
            cleared.as_slice(),
            [HostCredentialChange::Clear { slot: actual }] if *actual == slot
        ));

        let mut replaced = Vec::new();
        append_secret_credential_change(
            &mut replaced,
            slot,
            Some(&saved),
            "replacement-secret".to_owned(),
            true,
        );
        assert!(matches!(
            replaced.as_slice(),
            [HostCredentialChange::Replace { slot: actual, .. }] if *actual == slot
        ));
    }
}

/// When the proxy routing changes cause the original password to become invalid, any remaining echoed passwords in the input field must be re-sealed and saved properly.
/// @author kongweiguang
#[test]
fn unchanged_echoed_proxy_password_reseals_when_route_identity_changes() {
    let saved = Zeroizing::new("proxy-secret".to_owned());
    let mut changes = Vec::new();
    append_secret_credential_change(
        &mut changes,
        HostCredentialSlot::ProxyPassword,
        Some(&saved),
        "proxy-secret".to_owned(),
        false,
    );

    assert!(matches!(
        changes.as_slice(),
        [HostCredentialChange::Replace {
            slot: HostCredentialSlot::ProxyPassword,
            ..
        }]
    ));
}

/// Only when all aspects of the original proxy protocol, address, port, and username match exactly, will the old vault password be retained.
#[test]
fn proxy_password_is_not_reused_after_route_identity_changes() {
    let original = ProxyProfile {
        protocol: ProxyProtocol::Socks5,
        endpoint: HostEndpoint {
            host: "proxy.example".to_owned(),
            port: 1080,
            username: "proxy-user".to_owned(),
        },
        password: Some(CredentialRef::new("test:proxy-password").expect("valid test ref")),
    };

    assert!(proxy_password_matches_route(
        Some(&original),
        ProxyProtocol::Socks5,
        " proxy.example ",
        Some(1080),
        "proxy-user",
    ));
    assert!(!proxy_password_matches_route(
        Some(&original),
        ProxyProtocol::Socks5,
        "other.example",
        Some(1080),
        "proxy-user",
    ));
    assert!(!proxy_password_matches_route(
        Some(&original),
        ProxyProtocol::HttpConnect,
        "proxy.example",
        Some(1080),
        "proxy-user",
    ));
    assert!(!proxy_password_matches_route(
        Some(&original),
        ProxyProtocol::Socks5,
        "proxy.example",
        Some(1080),
        "other-user",
    ));
}

/// The editing sidebar lists all actual settings according to the protocol. Information related to identity and authentication is located on the first property page. This page can be accessed after switching between protocols.
///
/// @author kongweiguang
#[test]
fn editor_sections_follow_protocol_capabilities() {
    assert_eq!(
        HostEditorSection::for_protocol(RemoteProtocol::Ssh),
        &[
            HostEditorSection::Properties,
            HostEditorSection::Proxy,
            HostEditorSection::JumpHosts,
            HostEditorSection::Network,
            HostEditorSection::Terminal,
            HostEditorSection::Transfer,
        ]
    );
    assert!(
        !HostEditorSection::for_protocol(RemoteProtocol::Sftp)
            .contains(&HostEditorSection::Terminal)
    );
    assert!(
        HostEditorSection::for_protocol(RemoteProtocol::Sftp)
            .contains(&HostEditorSection::Transfer)
    );
    assert_eq!(
        HostEditorSection::for_protocol(RemoteProtocol::Rdp),
        &[HostEditorSection::Properties, HostEditorSection::Display]
    );
    assert_eq!(
        HostEditorSection::for_protocol(RemoteProtocol::Telnet),
        &[HostEditorSection::Properties]
    );
    assert_eq!(
        HostEditorSection::for_protocol(RemoteProtocol::Serial),
        &[HostEditorSection::Properties, HostEditorSection::Terminal,]
    );
    assert_eq!(
        HostEditorSection::normalize(RemoteProtocol::Rdp, HostEditorSection::Proxy),
        HostEditorSection::Properties
    );
    assert_eq!(
        HostEditorSection::normalize(RemoteProtocol::Ssh, HostEditorSection::Proxy),
        HostEditorSection::Proxy
    );
}

/// The SFTP-only protocol always allows access to the file panel. Only when SSH is enabled can the SFTP option be selected.
/// @author kongweiguang
#[test]
fn sftp_capability_uses_protocol_and_optional_ssh_flag() {
    assert!(HostSftpOptions::enabled_for(RemoteProtocol::Sftp, false));
    assert!(HostSftpOptions::enabled_for(RemoteProtocol::Ssh, true));
    assert!(!HostSftpOptions::enabled_for(RemoteProtocol::Ssh, false));
}

/// The error in serial devices and baud rates is located on the regular page. Ensure that test errors correspond to the new layout.
/// @author kongweiguang
#[test]
fn serial_connection_errors_point_to_general_fields() {
    for (error, field) in [
        (
            AppError::invalid("串口设备路径必须能编码为 UTF-8"),
            HostEditorField::Host,
        ),
        (
            AppError::invalid("串口波特率必须大于零"),
            HostEditorField::SerialBaud,
        ),
    ] {
        let issue = HostEditorValidationIssue::from_error(&error, "test".to_owned())
            .expect("serial error should map to a visible field");
        assert_eq!(issue.field, field);
        assert_eq!(issue.section, HostEditorSection::Properties);
    }
}

/// For RDP, errors related to size are reported in the width and height fields. Errors related to SFTP directories are reported in the remote directory field of the transfer partition.
/// @author kongweiguang
#[test]
fn display_and_sftp_directory_errors_map_to_precise_fields() {
    for (error, field, section) in [
        (
            AppError::invalid("RDP 宽度必须为 640 到 8192"),
            HostEditorField::RdpWidth,
            HostEditorSection::Display,
        ),
        (
            AppError::invalid("RDP 高度必须为 480 到 8192"),
            HostEditorField::RdpHeight,
            HostEditorSection::Display,
        ),
        (
            AppError::invalid("SFTP 起始目录无效"),
            HostEditorField::SftpRemoteDirectory,
            HostEditorSection::Transfer,
        ),
    ] {
        let issue = HostEditorValidationIssue::from_error(&error, "test".to_owned())
            .expect("known field error should be localizable");
        assert_eq!(issue.field, field);
        assert_eq!(issue.section, section);
    }
}

/// For known verification errors, the issue is identified and addressed at the level of the actual input data or advanced partitions. For unknown errors, the responsibility is passed on to the general status feedback mechanism for handling those cases.
/// @author kongweiguang
#[test]
fn editor_validation_errors_project_to_local_fields_without_guessing_unknowns() {
    let name_error = AppError::invalid("主机名称必须为 1 到 128 个可见字符");
    let name_issue = HostEditorValidationIssue::from_error(
        &name_error,
        "Host name must contain 1 to 128 visible characters".to_owned(),
    )
    .expect("known name validation is localizable");
    assert_eq!(name_issue.field, HostEditorField::Name);
    assert_eq!(name_issue.section, HostEditorSection::Properties);

    let timeout_error = AppError::invalid("SSH 超时必须为 1 到 600 秒");
    let timeout_issue = HostEditorValidationIssue::from_error(
        &timeout_error,
        "SSH timeout must be between 1 and 600 seconds".to_owned(),
    )
    .expect("known timeout validation is localizable");
    assert_eq!(timeout_issue.field, HostEditorField::Network);
    assert_eq!(timeout_issue.section, HostEditorSection::Network);

    let unknown_error = AppError::invalid("a validation not mapped by the editor");
    assert!(
        HostEditorValidationIssue::from_error(&unknown_error, "safe message".to_owned()).is_none()
    );
}

/// Groups and tags are always located in the visible attribute partitions. If the verification fails, you can directly focus on the current form.
/// @author kongweiguang
#[test]
fn group_and_tag_validation_errors_point_to_visible_properties() {
    let group_error = AppError::not_found("所选主机分组已不存在，请刷新后重新选择");
    let group_issue = HostEditorValidationIssue::from_error(
        &group_error,
        "The selected host group no longer exists".to_owned(),
    )
    .expect("known group validation is localizable");
    assert_eq!(group_issue.field, HostEditorField::Group);
    assert_eq!(group_issue.section, HostEditorSection::Properties);

    let tags_error = AppError::invalid("主机标签不能包含控制字符");
    let tags_issue = HostEditorValidationIssue::from_error(
        &tags_error,
        "Host tags cannot contain control characters".to_owned(),
    )
    .expect("known tag validation is localizable");
    assert_eq!(tags_issue.field, HostEditorField::Tags);
    assert_eq!(tags_issue.section, HostEditorSection::Properties);
}

/// When using SFTP Picker to create a new connection, the system automatically selects the SFTP interface. For editing existing connections, the disk protocol is still used by default.
/// @author kongweiguang
#[test]
fn requested_initial_protocol_only_applies_to_new_hosts() {
    assert_eq!(
        initial_host_editor_protocol(None, RemoteProtocol::Sftp),
        RemoteProtocol::Sftp
    );
    assert_eq!(
        initial_host_editor_protocol(Some(RemoteProtocol::Ssh), RemoteProtocol::Sftp),
        RemoteProtocol::Ssh
    );
}

/// The serial port selector displays short labels, but the field enumeration process remains frozen. The configuration is not parsed from the translated text.
/// @author kongweiguang
#[test]
fn serial_selectors_keep_typed_values_and_compact_labels() {
    assert_eq!(
        serial_data_bits_options()
            .into_iter()
            .map(|option| (option.value, option.label.to_string()))
            .collect::<Vec<_>>(),
        vec![
            (SerialDataBits::Five, "5".to_owned()),
            (SerialDataBits::Six, "6".to_owned()),
            (SerialDataBits::Seven, "7".to_owned()),
            (SerialDataBits::Eight, "8".to_owned()),
        ]
    );
    assert_eq!(
        serial_stop_bits_options()
            .into_iter()
            .map(|option| (option.value, option.label.to_string()))
            .collect::<Vec<_>>(),
        vec![
            (SerialStopBits::One, "1".to_owned()),
            (SerialStopBits::Two, "2".to_owned()),
        ]
    );
    assert_eq!(
        serial_parity_options()
            .into_iter()
            .map(|option| option.value)
            .collect::<Vec<_>>(),
        vec![SerialParity::None, SerialParity::Even, SerialParity::Odd]
    );
    assert_eq!(
        serial_flow_options()
            .into_iter()
            .map(|option| option.value)
            .collect::<Vec<_>>(),
        vec![
            SerialFlowControl::None,
            SerialFlowControl::Software,
            SerialFlowControl::Hardware,
        ]
    );
}

/// It is necessary to distinguish between inherited settings, disabled settings, and invalid inputs. This helps prevent issues where advanced settings are silently set to their default values during saving.
///
/// @author kongweiguang
#[test]
fn optional_host_numbers_reject_invalid_values_without_coercion() {
    assert_eq!(
        parse_option_number("", 1, 8, "invalid").expect("empty inherits"),
        None
    );
    assert_eq!(
        parse_option_number("0", 0, 600, "invalid").expect("zero disables"),
        Some(0)
    );
    assert!(parse_option_number("0", 1, 8, "invalid").is_err());
    assert!(parse_option_number("1.5", 1, 8, "invalid").is_err());
    assert!(parse_option_number("9", 1, 8, "invalid").is_err());
    assert_eq!(optional_option_text("  "), None);
    assert_eq!(
        optional_option_text(" xterm-256color ").as_deref(),
        Some("xterm-256color")
    );
}

/// When saving files in RDP format, the original credentials should be retained. When switching to Telnet or Serial protocols, no references to the RDP vault should be carried over.
/// @author kongweiguang
#[test]
fn rdp_credential_is_retained_only_for_rdp_drafts() {
    let reference = CredentialRef::new("test:rdp-password").expect("valid test ref");
    assert_eq!(
        project_rdp_password(RemoteProtocol::Rdp, Some(reference.clone())),
        Some(reference.clone())
    );
    for protocol in [RemoteProtocol::Telnet, RemoteProtocol::Serial] {
        assert_eq!(
            project_rdp_password(protocol, Some(reference.clone())),
            None
        );
    }
}

/// When creating a new SSH/SFTP connection, use the default password authentication method. The editor will retain any previously saved authentication settings.
/// @author kongweiguang
#[test]
fn new_ssh_and_sftp_default_to_password_authentication() {
    for protocol in [RemoteProtocol::Ssh, RemoteProtocol::Sftp] {
        assert_eq!(
            default_authentication(protocol),
            HostAuthenticationMode::Password
        );
    }
}

/// The device path is already displayed on the main screen. There is no need to redirect users to the serial port page that only contains wired connections.
/// @author kongweiguang
#[test]
fn serial_device_validation_targets_general_section() {
    let issue = HostEditorValidationIssue::from_error(
        &AppError::invalid("串口设备路径必须能编码为 UTF-8"),
        "设备路径无效".to_owned(),
    )
    .expect("serial device errors are mapped locally");

    assert_eq!(issue.field, HostEditorField::Host);
    assert_eq!(issue.section, HostEditorSection::Properties);
}
