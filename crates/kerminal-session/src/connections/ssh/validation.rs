//! Validation helpers for SSH connection requests and target configuration, gating before any socket is opened or credential is resolved.
//!
//! @author kongweiguang

use std::time::Duration;

use kerminal_application::{AppError, AppResult, connections::ConnectionIntent};
use kerminal_domain::connections::{
    ConnectionCapabilities, HostConnectionProfile, HostEndpoint, RemoteProtocol, TunnelEndpoint,
    credentials::{CredentialMaterial, CredentialReference},
};

use super::{DEFAULT_CONNECT_TIMEOUT, peer_specs};
use crate::connections::exec::ExecEncodingError;

/// Uses 30 seconds when the profile omits a timeout; an explicit zero must not become an infinite connection wait.
pub(super) fn connect_timeout(timeout_ms: u64) -> Duration {
    if timeout_ms == 0 {
        DEFAULT_CONNECT_TIMEOUT
    } else {
        Duration::from_millis(timeout_ms)
    }
}

/// Connection capability checks must gate before secrets are read and sockets are opened.
pub(super) fn require_capability(
    capabilities: ConnectionCapabilities,
    intent: ConnectionIntent,
) -> AppResult<()> {
    let (supported, name) = match intent {
        ConnectionIntent::Terminal => (capabilities.terminal, "terminal"),
        ConnectionIntent::Exec => (capabilities.exec, "exec"),
        ConnectionIntent::Sftp => (capabilities.sftp, "sftp"),
        ConnectionIntent::Tunnel => (capabilities.tunnel, "tunnel"),
    };
    if supported {
        Ok(())
    } else {
        Err(AppError::capability_not_supported(name))
    }
}

/// Validates the host profile structure, never guessing an unconfigured key, endpoint, or dialect into a connectable target.
pub(super) fn validate_profile(profile: &HostConnectionProfile) -> AppResult<()> {
    validate_endpoint(&profile.endpoint)?;
    validate_proxy_credential_reference(profile)?;
    if profile.connect_timeout_ms > 10 * 60 * 1000 {
        return Err(AppError::invalid(
            "SSH connection timeout exceeds the supported limit",
        ));
    }
    peer_specs(profile)?;
    Ok(())
}

/// Only allows proxy password references bound to the current HostId, the proxy-host kind, and password material, blocking cross-slot reuse.
pub(super) fn validate_proxy_credential_reference(
    profile: &HostConnectionProfile,
) -> AppResult<()> {
    let Some(proxy) = profile.route.proxy.as_ref() else {
        return Ok(());
    };
    let Some(reference) = proxy.password.as_ref() else {
        return Ok(());
    };
    let parsed = CredentialReference::parse(reference.clone())
        .map_err(|_| AppError::invalid("代理凭据引用无效"))?;
    if parsed.kind().as_str() != "proxy-host"
        || parsed.host_id() != &profile.host_id
        || parsed.material() != CredentialMaterial::Password
        || !is_proxy_transaction_scope(parsed.scope().as_str())
        || proxy.endpoint.username.trim().is_empty()
    {
        return Err(AppError::invalid("代理凭据引用与当前连接不匹配"));
    }
    Ok(())
}

/// Accepts only the application-level scope shape of `proxy-` plus a 32-digit lowercase UUID, rejecting arbitrary extended scopes.
fn is_proxy_transaction_scope(scope: &str) -> bool {
    let Some(suffix) = scope.strip_prefix("proxy-") else {
        return false;
    };
    suffix.len() == 32
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Restricts this adapter to the SSH wire protocol; Telnet, Serial, and RDP are handled by their own protocol adapters.
pub(super) fn require_ssh_protocol(profile: &HostConnectionProfile) -> AppResult<()> {
    if matches!(profile.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp) {
        Ok(())
    } else {
        Err(AppError::capability_not_supported("SSH transport"))
    }
}

/// Validates control characters in the connection address and login name, preventing accidental splitting of protocol fields.
pub(super) fn validate_endpoint(endpoint: &HostEndpoint) -> AppResult<()> {
    endpoint
        .validate()
        .map_err(|_| AppError::invalid("SSH endpoint is invalid"))
}

/// Validates direct-tcpip addresses, never treating them as shell text or arbitrary local commands.
pub(super) fn validate_tunnel_endpoint(endpoint: &TunnelEndpoint) -> AppResult<()> {
    if endpoint.host.trim().is_empty()
        || endpoint.port == 0
        || endpoint.host.chars().any(char::is_control)
    {
        return Err(AppError::invalid("SSH tunnel destination is invalid"));
    }
    Ok(())
}

/// Checks the bind address field of remote forwards, failing closed on unknown protocol values.
pub(super) fn validate_tunnel_target(endpoint: &HostEndpoint) -> AppResult<()> {
    validate_endpoint(endpoint)
}

/// Converts shell encoding failures into fixed safe messages, never writing user arguments into error context.
pub(super) fn exec_encoding_error(error: ExecEncodingError) -> AppError {
    match error {
        ExecEncodingError::UnknownShellDialect => {
            AppError::unsupported("Remote shell dialect is unknown; structured exec is disabled")
        }
        _ => AppError::invalid("Structured SSH exec request is invalid"),
    }
}
