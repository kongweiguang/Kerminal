//! Configuration and lifecycle of local and remote tunnels.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};
use std::{fmt, net::IpAddr, num::NonZeroU16};

use crate::model::identity::HostId;

/// Port forwarding types map to the four different SSH listen/connect directions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ForwardKind {
    Local,
    Remote,
    Dynamic,
    RemoteDynamic,
}

/// Requested scope of a remote listen; the actually reachable address is always governed by the server-confirmed bind endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoteAccessScope {
    Loopback,
    PrivateNetwork,
    AllInterfaces,
    Custom,
}

/// Requested application scope of a dynamic SOCKS5 forward; this value only describes the caller intent, not that it was injected into the target environment.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProxyApplyScope {
    #[default]
    None,
    CurrentTerminal,
    FutureTerminals,
    UserProfile,
    ToolOnly,
}

/// Currently supported dynamic proxy protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProxyProtocol {
    Socks5,
}

/// Explicit reason the caller can use to correct the next action when proxy application did not occur.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProxyApplicationReason {
    TunnelOnly,
    CallerMustApplyProxyUrl,
    NoProxyEndpoint,
    NoTerminalTarget,
    NoFutureTerminalIntegration,
    NoExplicitProfileTarget,
}

/// Tunnel state and proxy application state are returned separately, avoiding misreporting a started forward as an injected proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyApplicationOutcome {
    pub scope: ProxyApplyScope,
    pub applied: bool,
    pub reason: ProxyApplicationReason,
}

impl ProxyApplicationOutcome {
    /// Builds a not-applied result from the request scope; current use cases do not modify the terminal environment or user profile.
    pub const fn not_applied(scope: ProxyApplyScope, has_proxy_endpoint: bool) -> Self {
        let reason = match scope {
            ProxyApplyScope::None => ProxyApplicationReason::TunnelOnly,
            ProxyApplyScope::ToolOnly if has_proxy_endpoint => {
                ProxyApplicationReason::CallerMustApplyProxyUrl
            }
            ProxyApplyScope::ToolOnly => ProxyApplicationReason::NoProxyEndpoint,
            ProxyApplyScope::CurrentTerminal => ProxyApplicationReason::NoTerminalTarget,
            ProxyApplyScope::FutureTerminals => ProxyApplicationReason::NoFutureTerminalIntegration,
            ProxyApplyScope::UserProfile => ProxyApplicationReason::NoExplicitProfileTarget,
        };
        Self {
            scope,
            applied: false,
            reason,
        }
    }
}

/// Bind or destination endpoint; the port must already be parsed as non-zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardEndpoint {
    pub host: String,
    pub port: NonZeroU16,
}

impl ForwardEndpoint {
    /// Normalizes an IP literal; hostnames stay as-is to support remote DNS.
    pub fn new(host: impl Into<String>, port: u16) -> Result<Self, PortForwardTransitionError> {
        let host = host.into().trim().to_owned();
        let port = NonZeroU16::new(port).ok_or(PortForwardTransitionError::InvalidPort)?;
        if host.is_empty() || host.chars().any(char::is_control) {
            return Err(PortForwardTransitionError::InvalidHost);
        }
        let host = host
            .parse::<IpAddr>()
            .map_or(host.clone(), |ip| ip.to_string());
        Ok(Self { host, port })
    }
}

impl fmt::Display for ForwardEndpoint {
    /// IPv6 addresses are bracketed to avoid host:port text ambiguity.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host.contains(':') && !self.host.starts_with('[') {
            write!(formatter, "[{}]:{}", self.host, self.port)
        } else {
            write!(formatter, "{}:{}", self.host, self.port)
        }
    }
}

/// User-requested persisted configuration; runtime handles do not enter this type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortForwardConfig {
    pub host_id: HostId,
    pub name: String,
    pub kind: ForwardKind,
    pub bind: ForwardEndpoint,
    pub destination: Option<ForwardEndpoint>,
    /// Dynamic forwarding protocol of the original MCP protocol; defaults to SOCKS5 for dynamic forwarding when not explicitly provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_protocol: Option<ProxyProtocol>,
    /// Preserves the caller-declared remote listen scope; the actual listen address is decided by bind and the actual endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_access_scope: Option<RemoteAccessScope>,
    /// Preserves the proxy application intent; any unapplied scope is clearly explained in the run result.
    #[serde(default)]
    pub proxy_apply_scope: ProxyApplyScope,
}

impl PortForwardConfig {
    /// Ensures the SOCKS type has no fixed destination, while a normal forward must carry a destination endpoint.
    pub fn validate(&self) -> Result<(), PortForwardTransitionError> {
        let dynamic = matches!(self.kind, ForwardKind::Dynamic | ForwardKind::RemoteDynamic);
        if dynamic == self.destination.is_some() {
            return Err(PortForwardTransitionError::DestinationMismatch);
        }
        if self.name.trim().is_empty() || self.name.chars().any(char::is_control) {
            return Err(PortForwardTransitionError::InvalidName);
        }
        Ok(())
    }
}

/// Runtime state; after closing it cannot return to active, and restarting creates a new runtime handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ForwardState {
    Starting,
    Active,
    Closing,
    Stopped,
    Failed,
}

/// A stateful port forwarding instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortForward {
    pub id: String,
    pub config: PortForwardConfig,
    pub state: ForwardState,
}

impl PortForward {
    /// Marks Starting when creating the instance; activates only after the underlying tunnel is established.
    pub fn starting(id: impl Into<String>, config: PortForwardConfig) -> Self {
        Self {
            id: id.into(),
            config,
            state: ForwardState::Starting,
        }
    }

    /// Only allows Starting to enter Active; repeated activation means ownership is already corrupted.
    pub fn activate(&mut self) -> Result<(), PortForwardTransitionError> {
        self.transition(ForwardState::Active, &[ForwardState::Starting])
    }

    /// Explicitly enters Closing before closing, so the UI can show the resource-releasing state.
    pub fn begin_close(&mut self) -> Result<(), PortForwardTransitionError> {
        self.transition(
            ForwardState::Closing,
            &[
                ForwardState::Starting,
                ForwardState::Active,
                ForwardState::Failed,
            ],
        )
    }

    /// Fixes to Stopped after close completes; repeated close is treated as idempotent success.
    pub fn stop(&mut self) -> Result<(), PortForwardTransitionError> {
        if self.state == ForwardState::Stopped {
            return Ok(());
        }
        self.transition(ForwardState::Stopped, &[ForwardState::Closing])
    }

    /// A connection drop can also occur while active, so a running forward may enter Failed and be released by the caller.
    pub fn fail(&mut self) -> Result<(), PortForwardTransitionError> {
        self.transition(
            ForwardState::Failed,
            &[
                ForwardState::Starting,
                ForwardState::Active,
                ForwardState::Closing,
            ],
        )
    }

    /// Uniformly checks state transitions, keeping the tunnel handle in sync with the business state.
    fn transition(
        &mut self,
        next: ForwardState,
        allowed: &[ForwardState],
    ) -> Result<(), PortForwardTransitionError> {
        if !allowed.contains(&self.state) {
            return Err(PortForwardTransitionError::InvalidTransition {
                from: self.state,
                to: next,
            });
        }
        self.state = next;
        Ok(())
    }
}

/// Port forwarding domain constraint error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortForwardTransitionError {
    InvalidPort,
    InvalidHost,
    InvalidName,
    DestinationMismatch,
    InvalidTransition {
        from: ForwardState,
        to: ForwardState,
    },
}
