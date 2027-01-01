//! Pure host authentication field validation shared by startup configuration validation
//! and host configuration parsing, eliminating any cycle between `kerminal-storage` and `kerminal-session`.
//!
//! @author kongweiguang

use kerminal_application::connections::management::HostAuthenticationMode;
use kerminal_domain::connections::RemoteProtocol;

/// Indicates the presence of the three persistent credential fields on host and jump-host authentication configs.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AuthenticationFieldPresence {
    has_secret_ref: bool,
    has_private_key_path: bool,
    has_key_passphrase_ref: bool,
}

impl AuthenticationFieldPresence {
    /// Constructs combined validation inputs from field presence flags so callers do not map field names manually.
    ///
    /// @author kongweiguang
    pub const fn new(
        has_secret_ref: bool,
        has_private_key_path: bool,
        has_key_passphrase_ref: bool,
    ) -> Self {
        Self {
            has_secret_ref,
            has_private_key_path,
            has_key_passphrase_ref,
        }
    }

    /// Returns true if any credential reference or key path field is present.
    const fn any(self) -> bool {
        self.has_secret_ref || self.has_private_key_path || self.has_key_passphrase_ref
    }
}

/// Shared authentication field validation error used by both startup validation and host file parsing.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthenticationFieldError {
    UnsupportedMode,
    InvalidFieldCombination,
}

/// Parses a persisted protocol token string into `RemoteProtocol`.
///
/// @author kongweiguang
pub fn protocol_from_token(value: &str) -> Option<RemoteProtocol> {
    match value {
        "ssh" => Some(RemoteProtocol::Ssh),
        "sftp" => Some(RemoteProtocol::Sftp),
        "telnet" => Some(RemoteProtocol::Telnet),
        "serial" => Some(RemoteProtocol::Serial),
        "rdp" => Some(RemoteProtocol::Rdp),
        _ => None,
    }
}

/// Parses host authentication mode tokens using the shared allowlist.
fn parse_auth_type(value: &str) -> Option<HostAuthenticationMode> {
    match value {
        "agent" => Some(HostAuthenticationMode::Agent),
        "password" => Some(HostAuthenticationMode::Password),
        "key" => Some(HostAuthenticationMode::PrivateKey),
        "none" => Some(HostAuthenticationMode::NoAuth),
        _ => None,
    }
}

/// Checks whether a protocol supports the given persistent authentication mode.
fn authentication_mode_supported(protocol: RemoteProtocol, mode: HostAuthenticationMode) -> bool {
    match protocol {
        RemoteProtocol::Ssh | RemoteProtocol::Sftp => true,
        RemoteProtocol::Rdp => {
            matches!(
                mode,
                HostAuthenticationMode::Agent | HostAuthenticationMode::Password
            )
        }
        RemoteProtocol::Telnet | RemoteProtocol::Serial => {
            matches!(mode, HostAuthenticationMode::Agent)
        }
    }
}

/// Single authoritative validator for `(protocol, auth_type, credential fields)` shared between
/// host parsing and startup configuration validation.
///
/// @author kongweiguang
pub fn validate_authentication_fields(
    protocol: RemoteProtocol,
    auth_type: &str,
    fields: AuthenticationFieldPresence,
) -> Result<HostAuthenticationMode, AuthenticationFieldError> {
    let mode = parse_auth_type(auth_type).ok_or(AuthenticationFieldError::UnsupportedMode)?;
    if !authentication_mode_supported(protocol, mode) {
        return Err(AuthenticationFieldError::UnsupportedMode);
    }
    let valid = match (protocol, mode) {
        (
            RemoteProtocol::Ssh | RemoteProtocol::Sftp,
            HostAuthenticationMode::Agent | HostAuthenticationMode::NoAuth,
        ) => !fields.any(),
        (RemoteProtocol::Ssh | RemoteProtocol::Sftp, HostAuthenticationMode::Password) => {
            !fields.has_private_key_path && !fields.has_key_passphrase_ref
        }
        (RemoteProtocol::Ssh | RemoteProtocol::Sftp, HostAuthenticationMode::PrivateKey) => true,
        (RemoteProtocol::Rdp, HostAuthenticationMode::Agent | HostAuthenticationMode::Password) => {
            !fields.has_private_key_path && !fields.has_key_passphrase_ref
        }
        (RemoteProtocol::Telnet | RemoteProtocol::Serial, HostAuthenticationMode::Agent) => {
            !fields.any()
        }
        _ => false,
    };
    if valid {
        Ok(mode)
    } else {
        Err(AuthenticationFieldError::InvalidFieldCombination)
    }
}

/// Validates authentication fields given a raw protocol token name from configuration text.
///
/// @author kongweiguang
pub fn validate_authentication_fields_for_protocol_name(
    protocol: &str,
    auth_type: &str,
    fields: AuthenticationFieldPresence,
) -> Result<HostAuthenticationMode, AuthenticationFieldError> {
    let protocol =
        protocol_from_token(protocol).ok_or(AuthenticationFieldError::UnsupportedMode)?;
    validate_authentication_fields(protocol, auth_type, fields)
}
