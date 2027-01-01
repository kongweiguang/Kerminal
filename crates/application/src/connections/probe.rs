//! Use case for connection detection with a short lifecycle without saving the host draft.
//!
//! @author kongweiguang

use std::{collections::HashSet, fmt, sync::Arc, time::Duration};

use async_trait::async_trait;
use kerminal_domain::{
    connections::{
        CredentialRef, HostConnectionProfile, HostEndpoint, RemoteProtocol, RemoteShellDialect,
        SshAuthentication, SshJumpHost, SshRoute,
    },
    files::RemotePath,
    sessions::SerialSessionTarget,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{
    host_types::HostConfigurationCatalog,
    management::{
        HostAuthenticationMode, HostCredentialChange, HostCredentialSlot, HostDraft,
        HostSftpOptions, RdpClientMode,
    },
};
use crate::{AppError, AppResult};

/// The timeout boundary for a single detection to avoid keeping the draft in the background for too long.
pub const MIN_PROBE_TIMEOUT: Duration = Duration::from_secs(1);
pub const MAX_PROBE_TIMEOUT: Duration = Duration::from_secs(120);

/// Application-layer detection ports; protocols like socket and known_hosts, along with device operations, are handled by the infrastructure adapter.
#[async_trait]
pub trait ConnectionProbeBackend: Send + Sync {
    /// Perform a bounded detection on the draft version that has already been verified and normalized. Do not persist the profile or temporary credentials.
    async fn probe(
        &self,
        target: ConnectionProbeTarget,
        cancellation: CancellationToken,
    ) -> AppResult<ConnectionProbeOutcome>;
}

/// The input for the connection has not been saved. Changes to credentials are only used for this detection and cannot be passed to host configurations or written to the vault as a use case.
pub struct ConnectionProbeRequest {
    pub draft: HostDraft,
    pub credential_changes: Vec<HostCredentialChange>,
    pub timeout: Duration,
}

/// RDP client available on this machine; remote connectivity or authentication status is not supported.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpClientKind {
    WindowsMstsc,
    LinuxFreeRdp,
}

/// The local RDP startup capability and remote TCP probe results are recorded separately, to prevent one result from overriding the other.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpLocalAvailability {
    /// The built-in mode does not rely on any external initiators. This result does not indicate that the handshake or login process was successful.
    EmbeddedEngineReady,
    ClientAvailable(RdpClientKind),
    SystemLauncherAvailable {
        association_verified: bool,
    },
    Unavailable,
}

/// TCP connection establishment errors are categorized as problems related to the transport layer. The availability of a port is not considered as indicating successful RDP handshake or authentication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpTcpFailure {
    ConnectionRefused,
    TimedOut,
    NetworkError,
}

/// The actual detection results of the remote TCP layer; timeout and cancel errors are still reported separately through application errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpTcpReachability {
    Reachable,
    Unreachable(RdpTcpFailure),
}

/// In one RDP test, we measured the local startup capability and remote TCP results.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RdpConnectivityProbe {
    pub local_availability: RdpLocalAvailability,
    pub remote_tcp: RdpTcpReachability,
    pub remote_port: u16,
}

/// The detection results distinguish between authentication/subsystem operations, Telnet/serial port transfers, and RDP local/remote tests.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConnectionProbeOutcome {
    Verified(ProbeVerificationLevel),
    /// SSH authentication succeeded. The additional SFTP check failed, but this does not affect the main connection status.
    SshAuthenticated {
        sftp: SftpProbeStatus,
    },
    /// There is an error with the fields that can be located before connection. Please use “typed field” to avoid parsing errors in the interface.
    InvalidInput {
        field: ProbeField,
        message: &'static str,
    },
    RdpConnectivity(RdpConnectivityProbe),
}

/// Only those input fields that can be determined before dialing are displayed with precise location information.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbeField {
    SerialDevice,
    SerialBaud,
}

/// The SSH main connection maintains authoritative results, while the optional SFTP capabilities enabled by users are reported separately.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SftpProbeStatus {
    Available,
    Failed {
        code: crate::PublicErrorCode,
        message: &'static str,
    },
}

/// It is possible to prove the authenticity of the connection layer. Do not mistake the use of Telnet TCP or serial ports for remote login attempts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbeVerificationLevel {
    SshAuthenticated,
    SftpSubsystemReady,
    SftpDirectoryAccessible,
    TelnetTransportConnected,
    SerialDeviceOpened,
}

/// Short-lived lifecycle deployment plans; Secret references are limited to either the current memory resolver or the existing vault.
pub struct ConnectionProbeTarget {
    pub profile: HostConnectionProfile,
    /// The read-only root directory used for SFTP detection. If SFTP is not configured, the system will use the default root directory specified in the UI for detection. For other protocols, this parameter will be set to “None”.
    pub sftp_remote_start_directory: Option<RemotePath>,
    /// Whether to enable the SFTP subsystem additionally after successful SSH authentication. If set to “SFTP-only”, only the SFTP subsystem will be used for detection.
    pub check_optional_sftp: bool,
    pub serial: Option<SerialSessionTarget>,
    /// The mode is determined based on the draft that hasn’t been saved yet. This means the adapter doesn’t need to guess how to start up on the local machine from the disk.
    pub rdp_client_mode: RdpClientMode,
    pub timeout: Duration,
    pub transient_credentials: Vec<ProbeCredential>,
}

/// The credentials submitted through the UI cannot be displayed in Debug/Error format.
pub struct ProbeCredential {
    pub reference: CredentialRef,
    pub material: ProbeCredentialMaterial,
}

/// These are credentials with a short lifespan. They are formatted according to the requirements of the specific protocol, and are then passed on to the credential resolver.
pub enum ProbeCredentialMaterial {
    Password(Zeroizing<String>),
    PrivateKey(Zeroizing<Vec<u8>>),
    KeyPassphrase(Zeroizing<String>),
}

impl fmt::Debug for ProbeCredential {
    /// The log only displays the type of material and any masking references. The user’s confidential information is never transmitted in its raw form.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let material = match &self.material {
            ProbeCredentialMaterial::Password(_) => "Password([redacted])",
            ProbeCredentialMaterial::PrivateKey(_) => "PrivateKey([redacted])",
            ProbeCredentialMaterial::KeyPassphrase(_) => "KeyPassphrase([redacted])",
        };
        formatter
            .debug_struct("ProbeCredential")
            .field("reference", &self.reference)
            .field("material", &material)
            .finish()
    }
}

/// Use use cases to explicitly inject probes during creation, preventing the application layer from directly accessing network, device, or file system capabilities.
pub struct ConnectionProbeService {
    backend: Arc<dyn ConnectionProbeBackend>,
    host_types: Option<Arc<HostConfigurationCatalog>>,
}

impl ConnectionProbeService {
    /// Only one execution port can be bound. Make sure that drafts are not saved in a way that bypasses the unified infrastructure connections.
    pub fn new(backend: Arc<dyn ConnectionProbeBackend>) -> Self {
        Self {
            backend,
            host_types: None,
        }
    }

    /// UI use cases are dispatched through the frozen type directory; the provider holds undispatched versions to prevent recursion.
    pub fn with_host_types(mut self, host_types: Arc<HostConfigurationCatalog>) -> Self {
        self.host_types = Some(host_types);
        self
    }

    /// The provider only gets the instance that is no longer distributed. Therefore, if the caller mistakenly sends a wrong version of the directory, it will not cause any recursion issues.
    pub(super) fn direct(&self) -> Self {
        Self::new(self.backend.clone())
    }

    /// First, return the locatable serial port errors. Then, verify the draft and call for a single probe of the port. Cancel if no devices or networks are touched.
    /// @author kongweiguang
    pub async fn probe(
        &self,
        request: ConnectionProbeRequest,
        cancellation: CancellationToken,
    ) -> AppResult<ConnectionProbeOutcome> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("连接测试已取消"));
        }
        if let Some((field, message)) = serial_probe_input_issue(&request.draft) {
            return Ok(ConnectionProbeOutcome::InvalidInput { field, message });
        }
        if let Some(host_types) = &self.host_types {
            let type_id = match request.draft.protocol {
                RemoteProtocol::Ssh => "ssh",
                RemoteProtocol::Sftp => "sftp",
                RemoteProtocol::Telnet => "telnet",
                RemoteProtocol::Serial => "serial",
                RemoteProtocol::Rdp => "rdp",
            };
            let provider = host_types
                .runtime_provider("kerminal", type_id)?
                .ok_or_else(|| AppError::unsupported("内置主机运行提供方不可用"))?;
            let result = provider
                .probe_builtin_draft(request, cancellation.clone())
                .await;
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("连接测试已取消"));
            }
            return result;
        }
        let target = build_probe_target(request)?;
        self.backend.probe(target, cancellation).await
    }
}

/// Convert the UI draft into an isolated profile, and transform the secrets into random references
/// that can only be recognized by the resolver itself. The SFTP root directory is normalized to a
/// domain-based path. The RDP client mode is transmitted along with the draft data to the adapter.
///
/// @author kongweiguang
fn build_probe_target(mut request: ConnectionProbeRequest) -> AppResult<ConnectionProbeTarget> {
    validate_probe_input(&request.draft, request.timeout)?;
    let host_id = request.draft.id.take().unwrap_or_default();
    let transient_credentials =
        apply_transient_credentials(&mut request.draft, request.credential_changes)?;

    let protocol = request.draft.protocol;
    let check_optional_sftp = protocol == RemoteProtocol::Ssh && request.draft.sftp_options.enabled;
    let authentication = if matches!(protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp) {
        Some(resolve_authentication(
            request.draft.authentication.take(),
            request.draft.authentication_mode,
        )?)
    } else {
        None
    };
    let jump_hosts = if matches!(protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp) {
        request
            .draft
            .route
            .jump_hosts
            .into_iter()
            .map(|jump| {
                Ok(SshJumpHost {
                    endpoint: jump.endpoint,
                    authentication: resolve_authentication(
                        jump.authentication,
                        jump.authentication_mode,
                    )?,
                })
            })
            .collect::<AppResult<Vec<_>>>()?
    } else {
        Vec::new()
    };
    let route = if matches!(protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp) {
        SshRoute {
            proxy: request.draft.route.proxy,
            jump_hosts,
        }
    } else {
        SshRoute::default()
    };
    let serial = if protocol == RemoteProtocol::Serial {
        request.draft.serial
    } else {
        None
    };
    let sftp_remote_start_directory = if protocol == RemoteProtocol::Sftp || check_optional_sftp {
        let directory = request
            .draft
            .sftp_options
            .remote_start_directory
            .as_deref()
            .unwrap_or("/");
        Some(RemotePath::parse(directory).map_err(|_| AppError::invalid("SFTP 起始目录无效"))?)
    } else {
        None
    };
    let profile = HostConnectionProfile {
        host_id,
        protocol,
        endpoint: request.draft.endpoint,
        authentication,
        // The RDP detection only establishes TCP connections, without performing any protocol authentication. Therefore, it does not parse or transmit any remote port commands.
        rdp_password: None,
        route,
        shell_dialect: RemoteShellDialect::Unknown,
        connect_timeout_ms: request.timeout.as_millis().min(u64::MAX as u128) as u64,
        keepalive_interval_ms: None,
        forward_agent: request.draft.terminal_options.forward_agent,
        host_key_policy: request.draft.terminal_options.host_key_policy,
    };
    Ok(ConnectionProbeTarget {
        profile,
        sftp_remote_start_directory,
        check_optional_sftp,
        serial,
        rdp_client_mode: request.draft.rdp_display.client_mode,
        timeout: request.timeout,
        transient_credentials,
    })
}

/// Serial input errors that can be directly identified will be returned as stable field IDs, thereby preventing the UI from making incorrect assumptions based on the validation results.
/// @author kongweiguang
fn serial_probe_input_issue(draft: &HostDraft) -> Option<(ProbeField, &'static str)> {
    if draft.protocol != RemoteProtocol::Serial {
        return None;
    }
    let serial = draft.serial.as_ref()?;
    if serial.device.as_os_str().is_empty() {
        Some((ProbeField::SerialDevice, "串口设备路径不能为空"))
    } else if serial.baud_rate == 0 {
        Some((ProbeField::SerialBaud, "串口波特率必须大于零"))
    } else {
        None
    }
}

/// Only the fields necessary for connection verification are checked, thereby avoiding the need to
/// call the host’s storage path or exploit its persistent features. SFTP directories and built-in
/// shared directories share the same storage constraints; therefore, external protocols won’t be
/// blocked by hidden directory drafts during verification.
///
/// @author kongweiguang
fn validate_probe_input(draft: &HostDraft, timeout: Duration) -> AppResult<()> {
    if !(MIN_PROBE_TIMEOUT..=MAX_PROBE_TIMEOUT).contains(&timeout) {
        return Err(AppError::invalid("连接测试超时需在 1 到 120 秒之间"));
    }
    match draft.protocol {
        RemoteProtocol::Ssh | RemoteProtocol::Sftp => {
            draft
                .endpoint
                .validate()
                .map_err(|_| AppError::invalid("SSH/SFTP 地址、端口或用户名无效"))?;
            if draft.serial.is_some() {
                return Err(AppError::invalid("网络主机不能携带串口目标"));
            }
            validate_route(draft)?;
        }
        RemoteProtocol::Telnet => {
            validate_network_endpoint(&draft.endpoint, true)?;
            if draft.serial.is_some()
                || draft.authentication.is_some()
                || draft.rdp_password.is_some()
                || !draft.route.jump_hosts.is_empty()
                || draft.route.proxy.is_some()
            {
                return Err(AppError::invalid("Telnet 草稿包含不支持的连接配置"));
            }
        }
        RemoteProtocol::Serial => {
            let serial = draft
                .serial
                .as_ref()
                .ok_or_else(|| AppError::invalid("串口连接参数不完整"))?;
            if serial.device.as_os_str().is_empty() || serial.baud_rate == 0 {
                return Err(AppError::invalid("串口设备或波特率无效"));
            }
            if draft.authentication.is_some()
                || draft.rdp_password.is_some()
                || draft.route.proxy.is_some()
                || !draft.route.jump_hosts.is_empty()
            {
                return Err(AppError::invalid("串口草稿包含不支持的认证或路由配置"));
            }
        }
        RemoteProtocol::Rdp => {
            if draft.endpoint.host.trim().is_empty()
                || draft
                    .endpoint
                    .host
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control())
                || draft.endpoint.port == 0
                || draft.endpoint.username.chars().any(char::is_control)
            {
                return Err(AppError::invalid("RDP 地址、端口或用户名无效"));
            }
            if draft.rdp_display.client_mode == RdpClientMode::Embedded {
                super::management::RdpDisplayOptions::validate_shared_folders(
                    &draft.rdp_display.shared_folders,
                )?;
            }
            if draft.authentication.is_some()
                || draft.serial.is_some()
                || draft.route.proxy.is_some()
                || !draft.route.jump_hosts.is_empty()
            {
                return Err(AppError::invalid("RDP 草稿包含不支持的认证或路由配置"));
            }
        }
    }
    if HostSftpOptions::enabled_for(draft.protocol, draft.sftp_options.enabled)
        && draft
            .sftp_options
            .remote_start_directory
            .as_deref()
            .is_some_and(|path| !super::management::valid_remote_start_directory(path))
    {
        return Err(AppError::invalid("SFTP 起始目录无效"));
    }
    Ok(())
}

/// Ensure that both the proxy and each gateway instances belong to the SSH/SFTP draft category. Also, reject any invalid endpoints before making the connection.
fn validate_route(draft: &HostDraft) -> AppResult<()> {
    if let Some(proxy) = &draft.route.proxy {
        validate_network_endpoint(&proxy.endpoint, false)?;
        if proxy.password.is_some() && proxy.endpoint.username.trim().is_empty() {
            return Err(AppError::invalid("带密码的代理需要用户名"));
        }
    }
    for jump in &draft.route.jump_hosts {
        jump.endpoint
            .validate()
            .map_err(|_| AppError::invalid("SSH 跳板地址、端口或用户名无效"))?;
    }
    Ok(())
}

/// Verifies that the network endpoint does not require a domain username. Additionally, it ensures that both the address and port do not end up in the command interpretation path.
fn validate_network_endpoint(endpoint: &HostEndpoint, require_port: bool) -> AppResult<()> {
    if endpoint.host.trim().is_empty()
        || endpoint.host.chars().any(|ch| ch.is_control())
        || (require_port && endpoint.port == 0)
    {
        return Err(AppError::invalid("网络地址或端口无效"));
    }
    Ok(())
}

/// Attach the edited form to the random credentials reference. This operation only affects the copy level; no changes are made to the configuration or the vault itself.
fn apply_transient_credentials(
    draft: &mut HostDraft,
    changes: Vec<HostCredentialChange>,
) -> AppResult<Vec<ProbeCredential>> {
    let mut seen = HashSet::new();
    let mut credentials = Vec::new();
    for change in changes {
        let (slot, replacement) = match change {
            HostCredentialChange::Replace { slot, secret } => (slot, Some(secret)),
            HostCredentialChange::Clear { slot } => (slot, None),
        };
        if !seen.insert(slot) {
            return Err(AppError::invalid("同一凭据字段不能重复提交"));
        }
        validate_credential_slot(draft, slot)?;
        let reference = match replacement {
            Some(secret) if slot == HostCredentialSlot::RdpPassword => {
                // The RDP connectivity test does not perform authentication steps, nor does it send any passwords entered into the client or temporary files.
                drop(secret.into_zeroizing());
                None
            }
            Some(secret) => {
                let secret = secret.into_zeroizing();
                if secret.trim().is_empty() {
                    return Err(AppError::invalid("凭据不能为空"));
                }
                let reference = CredentialRef::new(format!("probe-{}", Uuid::new_v4().simple()))
                    .map_err(|_| AppError::invalid("无法生成临时凭据引用"))?;
                let material = transient_material(slot, secret);
                credentials.push(ProbeCredential {
                    reference: reference.clone(),
                    material,
                });
                Some(reference)
            }
            None => None,
        };
        set_credential_reference(draft, slot, reference)?;
    }
    Ok(credentials)
}

/// Verify the category of credentials based on the form slot. This helps prevent issues like incorrect binding of jumpstart passwords to targets or RDP connections.
fn validate_credential_slot(draft: &HostDraft, slot: HostCredentialSlot) -> AppResult<()> {
    let ssh = matches!(draft.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp);
    let valid =
        match slot {
            HostCredentialSlot::RdpPassword => draft.protocol == RemoteProtocol::Rdp,
            HostCredentialSlot::ProxyPassword => ssh && draft.route.proxy.is_some(),
            HostCredentialSlot::TargetPassword => {
                ssh && draft.authentication_mode == HostAuthenticationMode::Password
            }
            HostCredentialSlot::TargetPrivateKey | HostCredentialSlot::TargetKeyPassphrase => {
                ssh && draft.authentication_mode == HostAuthenticationMode::PrivateKey
            }
            HostCredentialSlot::JumpPassword(index) => {
                ssh && draft.route.jump_hosts.get(index).is_some_and(|jump| {
                    jump.authentication_mode == HostAuthenticationMode::Password
                })
            }
            HostCredentialSlot::JumpPrivateKey(index)
            | HostCredentialSlot::JumpKeyPassphrase(index) => {
                ssh && draft.route.jump_hosts.get(index).is_some_and(|jump| {
                    jump.authentication_mode == HostAuthenticationMode::PrivateKey
                })
            }
        };
    if valid {
        Ok(())
    } else {
        Err(AppError::invalid("凭据字段与本次连接草稿不匹配"))
    }
}

/// Convert the disposable string into a format suitable for use as credentials by the adapter.
fn transient_material(
    slot: HostCredentialSlot,
    secret: Zeroizing<String>,
) -> ProbeCredentialMaterial {
    match slot {
        HostCredentialSlot::TargetPrivateKey | HostCredentialSlot::JumpPrivateKey(_) => {
            ProbeCredentialMaterial::PrivateKey(Zeroizing::new(secret.as_bytes().to_vec()))
        }
        HostCredentialSlot::TargetKeyPassphrase | HostCredentialSlot::JumpKeyPassphrase(_) => {
            ProbeCredentialMaterial::KeyPassphrase(secret)
        }
        _ => ProbeCredentialMaterial::Password(secret),
    }
}

/// The replacement or deletion operations are applied to the draft copy, without needing to contact the vault or configure any storage settings.
fn set_credential_reference(
    draft: &mut HostDraft,
    slot: HostCredentialSlot,
    reference: Option<CredentialRef>,
) -> AppResult<()> {
    match slot {
        HostCredentialSlot::RdpPassword => draft.rdp_password = reference,
        HostCredentialSlot::ProxyPassword => {
            draft
                .route
                .proxy
                .as_mut()
                .ok_or_else(|| AppError::invalid("代理凭据没有对应的代理配置"))?
                .password = reference;
        }
        HostCredentialSlot::TargetPassword => {
            draft.authentication = reference.map(|secret| SshAuthentication::Password { secret });
        }
        HostCredentialSlot::TargetPrivateKey | HostCredentialSlot::TargetKeyPassphrase => {
            let (path, mut secret, mut passphrase) = take_private_key(draft.authentication.take())?;
            if slot == HostCredentialSlot::TargetPrivateKey {
                secret = reference;
            } else {
                passphrase = reference;
            }
            draft.authentication = Some(SshAuthentication::PrivateKey {
                path,
                secret,
                passphrase,
            });
        }
        HostCredentialSlot::JumpPassword(index)
        | HostCredentialSlot::JumpPrivateKey(index)
        | HostCredentialSlot::JumpKeyPassphrase(index) => {
            let jump = draft
                .route
                .jump_hosts
                .get_mut(index)
                .ok_or_else(|| AppError::not_found("凭据所属跳板不存在"))?;
            if matches!(slot, HostCredentialSlot::JumpPassword(_)) {
                jump.authentication =
                    reference.map(|secret| SshAuthentication::Password { secret });
            } else {
                let (path, mut secret, mut passphrase) =
                    take_private_key(jump.authentication.take())?;
                if matches!(slot, HostCredentialSlot::JumpPrivateKey(_)) {
                    secret = reference;
                } else {
                    passphrase = reference;
                }
                jump.authentication = Some(SshAuthentication::PrivateKey {
                    path,
                    secret,
                    passphrase,
                });
            }
        }
    }
    Ok(())
}

/// It identifies the source of the private key, and prevents any attempts to modify the private key field during password authentication.
fn take_private_key(
    authentication: Option<SshAuthentication>,
) -> AppResult<(
    Option<std::path::PathBuf>,
    Option<CredentialRef>,
    Option<CredentialRef>,
)> {
    match authentication {
        Some(SshAuthentication::PrivateKey {
            path,
            secret,
            passphrase,
        }) => Ok((path, secret, passphrase)),
        None => Ok((None, None, None)),
        _ => Err(AppError::invalid("私钥凭据字段与认证模式不匹配")),
    }
}

/// The form authentication mode has been set to SSH authentication, which is required at runtime. If authentication credentials are not provided, the request will be rejected before it can even be processed.
fn resolve_authentication(
    authentication: Option<SshAuthentication>,
    mode: HostAuthenticationMode,
) -> AppResult<SshAuthentication> {
    match (mode, authentication) {
        (HostAuthenticationMode::Agent, None | Some(SshAuthentication::Agent)) => {
            Ok(SshAuthentication::Agent)
        }
        (
            HostAuthenticationMode::Password,
            Some(authentication @ SshAuthentication::Password { .. }),
        ) => Ok(authentication),
        (HostAuthenticationMode::NoAuth, None | Some(SshAuthentication::NoAuth)) => {
            Ok(SshAuthentication::NoAuth)
        }
        (
            HostAuthenticationMode::PrivateKey,
            Some(authentication @ SshAuthentication::PrivateKey { .. }),
        ) => {
            let SshAuthentication::PrivateKey { path, secret, .. } = &authentication else {
                return Err(AppError::invalid("SSH 私钥认证模式与草稿凭据不匹配"));
            };
            if path.is_none() && secret.is_none() {
                return Err(AppError::invalid("SSH 私钥认证尚未提供私钥文件或内容"));
            }
            Ok(authentication)
        }
        _ => Err(AppError::invalid("SSH 认证模式与草稿凭据不匹配")),
    }
}

#[cfg(test)]
#[path = "../../tests/support/connections_probe.rs"]
mod tests;
