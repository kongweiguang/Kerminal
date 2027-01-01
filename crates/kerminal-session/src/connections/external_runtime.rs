//! The short-term memory storage for hosts and credentials used by external launch targets.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use kerminal_core::model::{
    connections::{
        CredentialRef, HostConnectionProfile, RemoteProtocol, RemoteShellDialect,
        SshAuthentication, SshJumpHost, SshRoute, credentials::CredentialMaterial,
    },
    identity::HostId,
};
use kerminal_core::{
    AppError, AppResult,
    connections::{
        CredentialResolver, HostConnectionRepository, ResolvedCredential,
        rdp_session::RdpHostSnapshot,
    },
    platform::external_launch::{
        ExternalAuthenticationHint, ExternalTargetLease, ExternalTargetLeaseOwner,
        ExternalTemporaryTargetRegistry, ExternalTemporaryTargetSpec,
    },
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_TEMPORARY_TARGETS: usize = 64;
const MAX_PASSWORD_BYTES: usize = 1024 * 1024;

struct TemporaryEntry {
    profile: HostConnectionProfile,
    password_reference: Option<CredentialRef>,
    password: Option<Zeroizing<String>>,
    password_version: u64,
    lease_scopes: usize,
}

/// The same short-term storage mechanism is used to manage temporary profiles and passwords. Each individual consumer’s lifecycle is managed according to their own RAII scope.
#[derive(Clone)]
pub struct ExternalRuntimeRegistry {
    saved_hosts: Arc<dyn HostConnectionRepository>,
    saved_credentials: Arc<dyn CredentialResolver>,
    temporary: Arc<Mutex<HashMap<HostId, TemporaryEntry>>>,
}

impl ExternalRuntimeRegistry {
    /// Using the existing host/vault ports as a fallback option; temporary targets are always processed via external ID memory mapping.
    pub fn new(
        saved_hosts: Arc<dyn HostConnectionRepository>,
        saved_credentials: Arc<dyn CredentialResolver>,
    ) -> Self {
        Self {
            saved_hosts,
            saved_credentials,
            temporary: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// It returns the number of external targets still held by consumers, which is useful for capacity boundary testing and operational checks.
    pub async fn active_target_count(&self) -> usize {
        self.temporary.lock().map_or(0, |entries| entries.len())
    }
}

#[async_trait]
impl ExternalTemporaryTargetRegistry for ExternalRuntimeRegistry {
    /// Only the profile within the process is created, and the initial owner is registered. The uniqueness, capacity, and reference count are ensured by the same short lock.
    async fn register(
        &self,
        target: ExternalTemporaryTargetSpec,
    ) -> AppResult<ExternalTargetLease> {
        validate_target(&target)?;
        let host_id_text = format!("external:{}", Uuid::new_v4());
        let host_id = HostId::parse(&host_id_text)
            .map_err(|_| AppError::infrastructure("无法创建临时外部主机标识"))?;
        let (authentication, password_reference) =
            authentication_for(&host_id, target.authentication)?;
        let jump_hosts = target
            .identity
            .jump_hosts
            .into_iter()
            .map(|endpoint| SshJumpHost {
                endpoint,
                authentication: SshAuthentication::Agent,
            })
            .collect();
        let profile = HostConnectionProfile {
            host_id: host_id.clone(),
            protocol: target.identity.protocol,
            endpoint: target.identity.endpoint,
            authentication: Some(authentication),
            rdp_password: None,
            route: SshRoute {
                proxy: None,
                jump_hosts,
            },
            shell_dialect: RemoteShellDialect::Unknown,
            connect_timeout_ms: 30_000,
            keepalive_interval_ms: Some(
                kerminal_core::model::connections::DEFAULT_SSH_KEEPALIVE_MS,
            ),
            forward_agent: false,
            host_key_policy: Default::default(),
        };

        let mut entries = self
            .temporary
            .lock()
            .map_err(|_| AppError::infrastructure("临时外部连接状态不可用"))?;
        if entries.len() >= MAX_TEMPORARY_TARGETS {
            return Err(AppError::unsupported(
                "临时外部连接已达到 64 个上限，请先关闭旧连接",
            ));
        }
        entries.insert(
            host_id.clone(),
            TemporaryEntry {
                profile,
                password_reference,
                password: None,
                password_version: 0,
                lease_scopes: 1,
            },
        );
        drop(entries);
        ExternalTargetLease::new_registered(host_id, Arc::new(self.clone()))
    }

    /// When a user explicitly enters a password, it is allowed for the SSH agent target to
    /// temporarily use that password. Explicitly specified private keys cannot be replaced
    /// implicitly. Credentials are only written to the zeroed memory slots of that external host;
    /// they are not shared with the persistent host.
    ///
    /// @author kongweiguang
    async fn set_password(&self, host_id: &HostId, password: Zeroizing<String>) -> AppResult<()> {
        if password.is_empty()
            || password.len() > MAX_PASSWORD_BYTES
            || password.chars().any(char::is_control)
        {
            return Err(AppError::invalid("外部连接密码无效或超出安全限制"));
        }
        let mut entries = self
            .temporary
            .lock()
            .map_err(|_| AppError::infrastructure("临时外部连接状态不可用"))?;
        let entry = entries
            .get_mut(host_id)
            .ok_or_else(|| AppError::not_found("临时外部连接已关闭"))?;
        if entry.password_reference.is_none() {
            if entry.profile.protocol != RemoteProtocol::Ssh
                || !matches!(
                    &entry.profile.authentication,
                    Some(SshAuthentication::Agent)
                )
            {
                return Err(AppError::invalid("此临时连接不支持切换为密码认证"));
            }
            let (authentication, reference) =
                authentication_for(host_id, ExternalAuthenticationHint::PasswordPrompt)?;
            entry.profile.authentication = Some(authentication);
            entry.password_reference = reference;
        } else if entry.password.is_some() {
            // Only refresh the temporary credential reference version when updating an existing
            // password: Keep the original `password_reference` unchanged when filling in the
            // password for the pre-assigned PasswordPrompt for the first time, to avoid damaging
            // the caller of the already loaded profile. Later, when changing the password, refresh
            // the version so that `HostConnectionProfile` changes, thereby allowing the connection
            // pool to immediately discard old authenticated connections and cancel outdated
            // single-flight connections.
            entry.password_version = entry.password_version.wrapping_add(1).max(1);
            let refreshed_reference = CredentialRef::new(format!(
                "external:{}:target:{}:v{}",
                host_id.as_str(),
                CredentialMaterial::Password.as_str(),
                entry.password_version,
            ))
            .map_err(|_| AppError::invalid("外部临时凭据引用无效"))?;
            entry.profile.authentication = Some(SshAuthentication::Password {
                secret: refreshed_reference.clone(),
            });
            entry.password_reference = Some(refreshed_reference);
        }
        entry.password = Some(password);
        Ok(())
    }

    /// When the application exits, all temporary profiles and Zeroizing passwords are cleared. Previously used leases will be ignored in future security checks.
    async fn clear_all(&self) -> AppResult<()> {
        let removed = {
            let mut entries = self
                .temporary
                .lock()
                .map_err(|_| AppError::infrastructure("临时外部连接状态不可用"))?;
            std::mem::take(&mut *entries)
        };
        drop(removed);
        Ok(())
    }
}

impl ExternalTargetLeaseOwner for ExternalRuntimeRegistry {
    /// Only valid external IDs are allowed to increment the independent consumer count. Targets that have been cleared cannot be restored.
    fn retain_scope(&self, host_id: &HostId) -> AppResult<()> {
        if !host_id.as_str().starts_with("external:") {
            return Err(AppError::invalid("只能保留临时外部连接"));
        }
        let mut entries = self
            .temporary
            .lock()
            .map_err(|_| AppError::infrastructure("临时外部连接状态不可用"))?;
        let entry = entries
            .get_mut(host_id)
            .ok_or_else(|| AppError::not_found("临时外部连接已关闭"))?;
        entry.lease_scopes = entry
            .lease_scopes
            .checked_add(1)
            .ok_or_else(|| AppError::conflict("临时外部连接引用数已耗尽"))?;
        Ok(())
    }

    /// When the last independent consumer releases, the entry is deleted synchronously, ensuring that the zeroization process is executed immediately upon destruction of the credential.
    fn release_scope(&self, host_id: &HostId) {
        if !host_id.as_str().starts_with("external:") {
            return;
        }
        let mut entries = self
            .temporary
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let should_remove = match entries.get_mut(host_id) {
            Some(entry) if entry.lease_scopes > 1 => {
                entry.lease_scopes -= 1;
                false
            }
            Some(_) => true,
            None => false,
        };
        if should_remove {
            entries.remove(host_id);
        }
    }
}

#[async_trait]
impl HostConnectionRepository for ExternalRuntimeRegistry {
    /// The external ID can only hit the snapshot within the process. The caller must hold a lease to ensure that the target remains valid during the reconnect process.
    async fn load(&self, host_id: &HostId) -> AppResult<HostConnectionProfile> {
        if host_id.as_str().starts_with("external:") {
            return self
                .temporary
                .lock()
                .map_err(|_| AppError::infrastructure("临时外部连接状态不可用"))?
                .get(host_id)
                .map(|entry| entry.profile.clone())
                .ok_or_else(|| AppError::not_found("临时外部连接已关闭"));
        }
        self.saved_hosts.load(host_id).await
    }

    /// The memory temporary target only supports SSH/SFTP; saving the host’s RDP snapshot must be delegated to a real storage system.
    async fn load_rdp_host(&self, host_id: &HostId) -> AppResult<RdpHostSnapshot> {
        if host_id.as_str().starts_with("external:") {
            return Err(AppError::capability_not_supported("external RDP host"));
        }
        self.saved_hosts.load_rdp_host(host_id).await
    }
}

#[async_trait]
impl CredentialResolver for ExternalRuntimeRegistry {
    /// Temporary references are only resolved within the registered items; regular references involve encryption vaults, and the cancel status does not cross resolvers.
    async fn resolve(
        &self,
        reference: &CredentialRef,
        cancel: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("外部连接凭据解析已取消"));
        }
        if reference.as_str().starts_with("external:") {
            let entries = self
                .temporary
                .lock()
                .map_err(|_| AppError::infrastructure("临时外部连接状态不可用"))?;
            let Some(entry) = entries
                .values()
                .find(|entry| entry.password_reference.as_ref() == Some(reference))
            else {
                return Err(AppError::not_found("临时外部凭据已关闭"));
            };
            let password = entry
                .password
                .as_ref()
                .ok_or_else(AppError::authentication_failed)?;
            return Ok(ResolvedCredential::Password(password.clone()));
        }
        self.saved_credentials.resolve(reference, cancel).await
    }
}

/// Accept the externally initiated use case, which completes the SSH/SFTP targets with the username, and again limit the input boundaries of the memory port.
fn validate_target(target: &ExternalTemporaryTargetSpec) -> AppResult<()> {
    if !matches!(
        target.identity.protocol,
        RemoteProtocol::Ssh | RemoteProtocol::Sftp
    ) {
        return Err(AppError::capability_not_supported(
            "external launch only supports SSH and SFTP targets",
        ));
    }
    target
        .identity
        .endpoint
        .validate()
        .map_err(|_| AppError::invalid("外部连接目标地址无效"))?;
    if target.identity.jump_hosts.len() > 8
        || target
            .identity
            .jump_hosts
            .iter()
            .any(|endpoint| endpoint.validate().is_err())
    {
        return Err(AppError::invalid("外部跳板链无效或超出 8 个跳板限制"));
    }
    if target
        .display_name
        .as_deref()
        .is_some_and(|name| name.chars().any(char::is_control) || name.chars().count() > 128)
    {
        return Err(AppError::invalid("外部连接显示名称无效"));
    }
    Ok(())
}

/// Map external authentication prompts to runtime profiles and non-persistent password references. The private key path already has a corresponding value, so there is no need for further packaging or copying.
///
/// @author kongweiguang
fn authentication_for(
    host_id: &HostId,
    hint: ExternalAuthenticationHint,
) -> AppResult<(SshAuthentication, Option<CredentialRef>)> {
    match hint {
        ExternalAuthenticationHint::Agent => Ok((SshAuthentication::Agent, None)),
        ExternalAuthenticationHint::PrivateKey { path } => {
            if path.as_os_str().is_empty() {
                return Err(AppError::invalid("外部私钥路径为空"));
            }
            Ok((
                SshAuthentication::PrivateKey {
                    path: Some(path),
                    secret: None,
                    passphrase: None,
                },
                None,
            ))
        }
        ExternalAuthenticationHint::PasswordPrompt => {
            let reference = CredentialRef::new(format!(
                "external:{}:target:{}",
                host_id.as_str(),
                CredentialMaterial::Password.as_str(),
            ))
            .map_err(|_| AppError::invalid("外部临时凭据引用无效"))?;
            Ok((
                SshAuthentication::Password {
                    secret: reference.clone(),
                },
                Some(reference),
            ))
        }
    }
}
