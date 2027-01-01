//! Connection domain model: describes connection targets and protocol capabilities, holding no runtime credentials.
//!
//! @author kongweiguang

pub mod credentials;

use std::{
    fmt,
    path::{Path, PathBuf},
};

use crate::model::identity::HostId;

/// Shared structural constraint for a private key file path: non-empty, not purely whitespace, and containing no control characters.
///
/// Config validation, historical metadata decoding, pre-connection checks, and MCP updates all share this entry point, avoiding relying on `Some`
/// alone to allow a blank path and only failing when actually reading the file; when no path is configured, the caller still keeps `None` semantics.
pub fn is_valid_private_key_path_str(value: &str) -> bool {
    !value.trim().is_empty() && !value.chars().any(char::is_control)
}

/// Path-shape wrapper for [`is_valid_private_key_path_str`]; non-UTF-8 paths cannot be reliably written to TOML.
pub fn is_valid_private_key_path(path: &Path) -> bool {
    path.to_str().is_some_and(is_valid_private_key_path_str)
}

/// Default seconds (30s) used when a new or imported SSH host does not explicitly configure a keepalive,
/// chosen to penetrate the 30-60s idle-reclaim boundary of common intranet NAT, VPN, and firewalls.
pub const DEFAULT_SSH_KEEPALIVE_SECONDS: u16 = 30;

/// Millisecond constant corresponding to [`DEFAULT_SSH_KEEPALIVE_SECONDS`], as the single definition source for the repo-wide default keepalive.
pub const DEFAULT_SSH_KEEPALIVE_MS: u64 = (DEFAULT_SSH_KEEPALIVE_SECONDS as u64) * 1000;

/// Remote host protocol. SFTP still uses the SSH transport, but the permission boundary has no shell capability.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemoteProtocol {
    Ssh,
    Sftp,
    Telnet,
    Serial,
    Rdp,
}

/// Executable capabilities corresponding to a protocol, for the application layer to reject unauthorized requests before connecting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConnectionCapabilities {
    pub terminal: bool,
    pub exec: bool,
    pub sftp: bool,
    pub tunnel: bool,
    pub launch_rdp: bool,
}

impl ConnectionCapabilities {
    /// Keeps a pure-SFTP host from being misused as a shell host; capabilities are derived uniquely from the protocol.
    pub const fn for_protocol(protocol: RemoteProtocol) -> Self {
        match protocol {
            RemoteProtocol::Ssh => Self {
                terminal: true,
                exec: true,
                sftp: true,
                tunnel: true,
                launch_rdp: false,
            },
            RemoteProtocol::Sftp => Self {
                terminal: false,
                exec: false,
                sftp: true,
                tunnel: false,
                launch_rdp: false,
            },
            RemoteProtocol::Telnet | RemoteProtocol::Serial => Self {
                terminal: true,
                exec: false,
                sftp: false,
                tunnel: false,
                launch_rdp: false,
            },
            RemoteProtocol::Rdp => Self {
                terminal: false,
                exec: false,
                sftp: false,
                tunnel: false,
                launch_rdp: true,
            },
        }
    }
}

/// Resource isolation class of an SSH channel; bulk transfers use a dedicated channel to avoid blocking interactive input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelLane {
    Interactive,
    Exec,
    Bulk,
    Tunnel,
}

/// The platform shell dialect must be explicit before a remote exec, avoiding splicing structured arguments into a command without escaping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemoteShellDialect {
    Posix,
    Fish,
    PowerShell,
    Unknown,
}

/// Network endpoint without authentication material.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostEndpoint {
    pub host: String,
    pub port: u16,
    pub username: String,
}

impl HostEndpoint {
    /// Rejects control characters and empty fields, avoiding ambiguity in the connection identifier and protocol handshake.
    pub fn validate(&self) -> Result<(), String> {
        if self.host.trim().is_empty() || self.username.trim().is_empty() || self.port == 0 {
            return Err("host, username and nonzero port are required".to_owned());
        }
        if self
            .host
            .chars()
            .chain(self.username.chars())
            .any(char::is_control)
        {
            return Err("host and username cannot contain control characters".to_owned());
        }
        Ok(())
    }
}

/// Vault references are only used to resolve credentials; Debug intentionally hides the reference itself to avoid logs exposing the vault index.
#[derive(Clone, Eq, PartialEq)]
pub struct CredentialRef(String);

impl CredentialRef {
    /// Accepts only non-empty opaque references without control characters; does not interpret the vault format at the domain layer.
    pub fn new(value: impl Into<String>) -> Result<Self, String> {
        let value = value.into();
        if value.trim().is_empty() || value.chars().any(char::is_control) {
            return Err("credential reference is invalid".to_owned());
        }
        Ok(Self(value))
    }

    /// Returns the opaque token used by the vault adapter; callers must not write this value to ordinary logs.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for CredentialRef {
    /// Hides the vault index, preventing diagnostic output from leaking the association.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CredentialRef([redacted])")
    }
}

/// SSH authentication type and credential location; the actual secret can only be resolved at runtime by the vault/agent adapter.
#[derive(Clone, Eq, PartialEq)]
pub enum SshAuthentication {
    Password {
        secret: CredentialRef,
    },
    PrivateKey {
        path: Option<PathBuf>,
        secret: Option<CredentialRef>,
        passphrase: Option<CredentialRef>,
    },
    Agent,
    /// Explicit no-auth login; strictly distinguished from the unconfigured/missing-credential semantics of `None`.
    NoAuth,
}

impl fmt::Debug for SshAuthentication {
    /// Hides the private key path and all credential references, preventing a connection profile from being expanded into diagnostic logs.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Password { .. } => formatter.write_str("Password([redacted])"),
            Self::PrivateKey { .. } => formatter.write_str("PrivateKey([redacted])"),
            Self::Agent => formatter.write_str("Agent"),
            Self::NoAuth => formatter.write_str("NoAuth"),
        }
    }
}

/// HTTP CONNECT or SOCKS5 proxy configuration, without an embedded password.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProxyProfile {
    pub protocol: ProxyProtocol,
    pub endpoint: HostEndpoint,
    pub password: Option<CredentialRef>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProxyProtocol {
    HttpConnect,
    Socks5,
}

/// SSH endpoint and credential reference on one jump host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SshJumpHost {
    pub endpoint: HostEndpoint,
    pub authentication: SshAuthentication,
}

/// Explicit network path, ordered proxy -> jump_hosts[0..n] -> target.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SshRoute {
    pub proxy: Option<ProxyProfile>,
    pub jump_hosts: Vec<SshJumpHost>,
}

/// SSH host key policy as a pure domain contract; when configuration is absent, keeps the current auto-trust behavior.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SshHostKeyPolicy {
    #[default]
    AutoTrust,
    Strict,
}

/// Connection target resolved by the repository. This value holds only configuration and references and cannot store secrets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostConnectionProfile {
    pub host_id: HostId,
    pub protocol: RemoteProtocol,
    pub endpoint: HostEndpoint,
    pub authentication: Option<SshAuthentication>,
    /// RDP passwords keep only a vault reference; the runtime launcher can briefly resolve the plaintext secret.
    pub rdp_password: Option<CredentialRef>,
    pub route: SshRoute,
    pub shell_dialect: RemoteShellDialect,
    pub connect_timeout_ms: u64,
    pub keepalive_interval_ms: Option<u64>,
    /// SSH Agent forwarding is off by default; the connection adapter decides whether to enable it per explicit policy.
    pub forward_agent: bool,
    /// Host key policy is passed along with the host configuration; absence stays compatible with the existing auto-trust behavior.
    pub host_key_policy: SshHostKeyPolicy,
}

/// TCP endpoint for a local/remote tunnel; hostnames remain data, never shell text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TunnelEndpoint {
    pub host: String,
    pub port: u16,
}
