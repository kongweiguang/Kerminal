//! MCP 凭据工具到主机管理与加密 Vault 用例的显式适配。
//!
//! @author kongweiguang

use kerminal_application::{
    AppError,
    connections::{
        credentials::{SaveCredentialRequest, SecretValue},
        management::{
            HostAuthenticationMode, HostCredentialChange, HostCredentialSlot, HostDraft,
            HostManagementService, HostRouteSettings, ManagedHost,
        },
    },
};
use kerminal_domain::{
    connections::{
        CredentialRef, RemoteProtocol, SshAuthentication,
        credentials::{CredentialKind, CredentialMaterial, CredentialScope},
        is_valid_private_key_path,
    },
    identity::HostId,
};
use rmcp::model::CallToolResult;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::{
    McpServices,
    host_tools::remote_protocol_token,
    terminal_tools::{failure, parse_args, success},
};

const MAX_SECRET_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HostUpsertArgs {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    group_id: Option<String>,
    name: String,
    host: String,
    #[serde(default)]
    port: Option<u16>,
    username: String,
    #[serde(default)]
    protocol: Option<String>,
    #[serde(default)]
    auth_type: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    private_key: Option<String>,
    #[serde(default)]
    passphrase: Option<String>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EncryptSecretArgs {
    kind: String,
    host_id: String,
    scope: String,
    material: String,
    plaintext: String,
}

/// 按冻结工具 ID 分派到应用用例；MCP 层不访问配置文件或 Vault adapter。
pub(crate) async fn dispatch(
    tool_id: &str,
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("MCP request was cancelled"));
    }
    match tool_id {
        crate::protocol::tool_names::KERMINAL_HOST_UPSERT_WITH_CREDENTIAL => {
            upsert_host(services, arguments, cancellation).await
        }
        crate::protocol::tool_names::KERMINAL_VAULT_ENCRYPT_SECRET => {
            encrypt_secret(services, arguments, cancellation).await
        }
        _ => failure(AppError::invalid("Unknown credential tool")),
    }
}

/// 主机保存时预期使用的认证材料来源；用于保存前拒绝不完整状态并生成真实回执。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UpsertCredentialSource {
    PasswordVault,
    PrivateKeyVault,
    PrivateKeyFile,
    Agent,
    NoAuth,
}

/// 保持冻结的凭据输入契约并扩展私钥/Agent 认证与免密更新；未声明字段保留既有主机配置。
/// 凭据发布仍经过 vault-save→host-CAS，失败时不丢失可核对的旧引用。
///
/// @author kongweiguang
async fn upsert_host(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    let mut args = match parse_args::<HostUpsertArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    let password = match args.password.take().map(secret_value).transpose() {
        Ok(password) => password,
        Err(error) => return failure(error),
    };
    let private_key = match args.private_key.take().map(secret_value).transpose() {
        Ok(private_key) => private_key,
        Err(error) => return failure(error),
    };
    let passphrase = match args.passphrase.take().map(secret_value).transpose() {
        Ok(passphrase) => passphrase,
        Err(error) => return failure(error),
    };
    let hosts = match services.require_host_management() {
        Ok(hosts) => hosts,
        Err(error) => return failure(error),
    };
    let existing = match find_existing_host(hosts, &args).await {
        Ok(host) => host,
        Err(error) => return failure(error),
    };
    let protocol = match args.protocol.as_deref().map(str::trim) {
        None | Some("") => existing
            .as_ref()
            .map_or(RemoteProtocol::Ssh, |host| host.protocol),
        Some(value) => match value.to_ascii_lowercase().as_str() {
            "ssh" => RemoteProtocol::Ssh,
            "sftp" => RemoteProtocol::Sftp,
            _ => return failure(AppError::invalid("protocol must be ssh or sftp")),
        },
    };
    if !matches!(
        protocol,
        RemoteProtocol::Ssh | RemoteProtocol::Sftp | RemoteProtocol::Rdp
    ) {
        return failure(AppError::capability_not_supported(
            "credential upsert supports SSH, SFTP, and RDP hosts",
        ));
    }
    // 更新既有主机且省略可选 port 时保留原端口；新建时按协议取默认端口（RDP=3389，其余=22）。
    let default_port = if protocol == RemoteProtocol::Rdp {
        3389
    } else {
        22
    };
    let port = args
        .port
        .or_else(|| existing.as_ref().map(|host| host.endpoint.port))
        .unwrap_or(default_port);
    if port == 0 {
        return failure(AppError::invalid("port must be between 1 and 65535"));
    }

    let authentication_mode = match resolve_authentication_mode(
        args.auth_type.as_deref(),
        password.is_some(),
        private_key.is_some(),
        existing.as_ref().map(|host| host.authentication_mode),
        protocol,
    ) {
        Ok(mode) => mode,
        Err(error) => return failure(error),
    };
    if authentication_mode != HostAuthenticationMode::PrivateKey && passphrase.is_some() {
        return failure(AppError::invalid(
            "passphrase is only valid when authType is privateKey",
        ));
    }
    if authentication_mode == HostAuthenticationMode::Agent
        && (password.is_some() || private_key.is_some())
    {
        return failure(AppError::invalid(
            "agent authentication cannot be combined with password or privateKey",
        ));
    }
    if authentication_mode == HostAuthenticationMode::NoAuth
        && (password.is_some() || private_key.is_some() || passphrase.is_some())
    {
        return failure(AppError::invalid(
            "none authentication cannot be combined with password, privateKey, or passphrase",
        ));
    }

    let mut credential_changes = Vec::new();
    let expected_source = match authentication_mode {
        HostAuthenticationMode::Password => {
            if let Some(secret) = password {
                let slot = if protocol == RemoteProtocol::Rdp {
                    HostCredentialSlot::RdpPassword
                } else {
                    HostCredentialSlot::TargetPassword
                };
                credential_changes.push(HostCredentialChange::Replace { slot, secret });
            } else {
                // 仅当既有主机原本就在当前协议槽位保存了密码凭据时才允许省略 password。
                let has_existing_password = existing.as_ref().is_some_and(|host| {
                    if protocol == RemoteProtocol::Rdp {
                        host.rdp_password.is_some()
                    } else {
                        matches!(host.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp)
                            && host.authentication_mode == HostAuthenticationMode::Password
                            && matches!(
                                host.authentication,
                                Some(SshAuthentication::Password { .. })
                            )
                    }
                });
                if !has_existing_password {
                    return failure(AppError::invalid(
                        "password authentication requires password when creating a new host or switching from another authType",
                    ));
                }
            }
            UpsertCredentialSource::PasswordVault
        }
        HostAuthenticationMode::PrivateKey => {
            if let Some(secret) = private_key {
                credential_changes.push(HostCredentialChange::Replace {
                    slot: HostCredentialSlot::TargetPrivateKey,
                    secret,
                });
                if let Some(secret) = passphrase {
                    credential_changes.push(HostCredentialChange::Replace {
                        slot: HostCredentialSlot::TargetKeyPassphrase,
                        secret,
                    });
                }
                UpsertCredentialSource::PrivateKeyVault
            } else {
                // 文件私钥与 Vault 私钥都可在未重传 key 时沿用，但无路径且无 Vault 引用的
                // 既有主机不得保存成功后再返回伪成功回执，必须在任何写入前拒绝。
                let existing_source =
                    if matches!(protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp) {
                        existing.as_ref().and_then(existing_private_key_source)
                    } else {
                        None
                    };
                let source = match existing_source {
                    Some(UpsertCredentialSource::PrivateKeyVault) => {
                        UpsertCredentialSource::PrivateKeyVault
                    }
                    Some(UpsertCredentialSource::PrivateKeyFile) => {
                        UpsertCredentialSource::PrivateKeyFile
                    }
                    _ => {
                        return failure(AppError::invalid(
                            "privateKey authentication requires privateKey when creating a new host, switching authType, or when the existing host has no key path or vault credential",
                        ));
                    }
                };
                if let Some(secret) = passphrase {
                    credential_changes.push(HostCredentialChange::Replace {
                        slot: HostCredentialSlot::TargetKeyPassphrase,
                        secret,
                    });
                }
                source
            }
        }
        HostAuthenticationMode::Agent => UpsertCredentialSource::Agent,
        HostAuthenticationMode::NoAuth => UpsertCredentialSource::NoAuth,
    };

    let host_id = existing.as_ref().map(|host| host.id.clone());
    let group_id = requested_group(
        args.group_id,
        existing.as_ref().and_then(|host| host.group_id.clone()),
    );
    let note = match args.note {
        Some(value) if value.trim().is_empty() => None,
        Some(value) => Some(value),
        None => existing.as_ref().and_then(|host| host.note.clone()),
    };
    let tags = match args.tags {
        Some(tags) => tags
            .into_iter()
            .map(|tag| tag.trim().to_owned())
            .filter(|tag| !tag.is_empty())
            .collect(),
        None => existing
            .as_ref()
            .map_or_else(Vec::new, |host| host.tags.clone()),
    };
    // 仅在保持同一认证模式时沿用既有 authentication 引用；切换模式时清空旧变体，
    // 让 save_host_with_credentials 写入新凭据并按原子清理语义回收不再引用的旧密钥。
    let authentication = existing
        .as_ref()
        .filter(|host| {
            protocol != RemoteProtocol::Rdp && host.authentication_mode == authentication_mode
        })
        .and_then(|host| host.authentication.clone());
    let draft = HostDraft {
        id: host_id,
        group_id,
        name: args.name.trim().to_owned(),
        note,
        protocol,
        endpoint: kerminal_domain::connections::HostEndpoint {
            host: args.host.trim().to_owned(),
            port,
            username: args.username.trim().to_owned(),
        },
        authentication,
        authentication_mode,
        rdp_password: existing.as_ref().and_then(|host| host.rdp_password.clone()),
        route: existing
            .as_ref()
            .map_or_else(HostRouteSettings::default, |host| host.route.clone()),
        serial: None,
        tags,
        sort_order: existing.as_ref().map_or(0, |host| host.sort_order),
        connect_timeout_ms: existing
            .as_ref()
            .map_or(30_000, |host| host.connect_timeout_ms),
        keepalive_interval_ms: existing.as_ref().map_or(
            Some(kerminal_domain::connections::DEFAULT_SSH_KEEPALIVE_MS),
            |host| host.keepalive_interval_ms,
        ),
        terminal_options: existing
            .as_ref()
            .map_or_else(Default::default, |host| host.terminal_options.clone()),
        sftp_options: existing
            .as_ref()
            .map_or_else(Default::default, |host| host.sftp_options.clone()),
        rdp_display: existing
            .as_ref()
            .map_or_else(Default::default, |host| host.rdp_display.clone()),
    };
    let expected_revision = existing.as_ref().map(|host| host.revision.clone());
    let receipt = match hosts
        .save_host_with_credentials(draft, expected_revision, credential_changes, cancellation)
        .await
    {
        Ok(receipt) => receipt,
        Err(error) => return failure(error),
    };
    let actual_source = saved_host_credential_source(&receipt.host);
    if receipt.host.authentication_mode != authentication_mode
        || actual_source != Some(expected_source)
    {
        return failure(AppError::infrastructure(
            "已保存主机的认证来源与请求不一致，配置需要重新读取确认",
        ));
    }
    let secret_ref = credential_reference(&receipt.host);
    if matches!(
        expected_source,
        UpsertCredentialSource::PasswordVault | UpsertCredentialSource::PrivateKeyVault
    ) && secret_ref.is_none()
    {
        return failure(AppError::infrastructure(
            "已保存主机缺少凭据引用，配置需要重新读取确认",
        ));
    }
    let cleanup_note = match receipt.cleanup {
        kerminal_application::connections::management::CredentialCleanupStatus::Complete => {
            String::new()
        }
        kerminal_application::connections::management::CredentialCleanupStatus::Deferred {
            remaining,
        } => format!("旧凭据清理暂缓（待核对 {remaining} 条）。"),
    };
    let host = receipt.host;
    let auth_type_str = match host.authentication_mode {
        HostAuthenticationMode::Password => "password",
        HostAuthenticationMode::PrivateKey => "privateKey",
        HostAuthenticationMode::Agent => "agent",
        HostAuthenticationMode::NoAuth => "none",
    };
    let credential_status = match expected_source {
        UpsertCredentialSource::PasswordVault | UpsertCredentialSource::PrivateKeyVault => "vault",
        UpsertCredentialSource::PrivateKeyFile => "file",
        UpsertCredentialSource::Agent => "agent",
        UpsertCredentialSource::NoAuth => "none",
    };
    let summary_detail = match expected_source {
        UpsertCredentialSource::PasswordVault | UpsertCredentialSource::PrivateKeyVault => {
            "凭据已写入或沿用 encrypted vault"
        }
        UpsertCredentialSource::PrivateKeyFile => "使用本机文件私钥认证",
        UpsertCredentialSource::Agent => "使用 SSH Agent 认证",
        UpsertCredentialSource::NoAuth => "使用无认证登录",
    };
    success(
        format!(
            "主机已保存：{}@{}:{}，{}。{}",
            host.endpoint.username,
            host.endpoint.host,
            host.endpoint.port,
            summary_detail,
            cleanup_note
        ),
        json!({
            "hostId": host.id.as_str(),
            "name": host.name,
            "protocol": remote_protocol_token(host.protocol),
            "host": host.endpoint.host,
            "port": host.endpoint.port,
            "username": host.endpoint.username,
            "authType": auth_type_str,
            "secretRef": secret_ref.as_ref().map(CredentialRef::as_str),
            "credentialStatus": credential_status
        }),
        vec![],
    )
}

/// 加密保存独立凭据并返回旧版 secretRef 与索引元数据字段。
async fn encrypt_secret(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    let args = match parse_args::<EncryptSecretArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    let plaintext = match secret_value(args.plaintext) {
        Ok(plaintext) => plaintext,
        Err(error) => return failure(error),
    };
    let kind_value = args.kind.trim();
    if !matches!(kind_value, "ssh-host" | "jump-host" | "rdp-host") {
        return failure(AppError::invalid("credential kind"));
    }
    let kind = match CredentialKind::parse(kind_value) {
        Ok(kind) => kind,
        Err(_) => return failure(AppError::invalid("credential kind")),
    };
    let host_id = match HostId::parse(args.host_id.trim()) {
        Ok(host_id) => host_id,
        Err(_) => return failure(AppError::invalid("host id")),
    };
    let scope = match CredentialScope::parse(args.scope.trim()) {
        Ok(scope) => scope,
        Err(_) => return failure(AppError::invalid("credential scope")),
    };
    let material = match CredentialMaterial::parse(args.material.trim()) {
        Ok(material) => material,
        Err(_) => return failure(AppError::invalid("credential material")),
    };
    let credentials = match services.require_credentials() {
        Ok(credentials) => credentials,
        Err(error) => return failure(error),
    };
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("MCP request was cancelled"));
    }
    let receipt = match credentials
        .save_with_metadata(SaveCredentialRequest {
            kind,
            host_id,
            scope,
            material,
            secret: plaintext,
        })
        .await
    {
        Ok(receipt) => receipt,
        Err(error) => return failure(error),
    };
    success(
        format!(
            "Secret 已加密保存到 Kerminal vault：{}。",
            receipt.reference.as_str()
        ),
        json!({
            "secretRef": receipt.reference.as_str(),
            "entryId": receipt.entry_id,
            "kind": receipt.kind,
            "keyId": receipt.key_id,
            "updatedAt": receipt.updated_at
        }),
        vec![],
    )
}

/// 用显式 ID 或历史 host/user/port 精确匹配既有条目，避免误建重复主机。
async fn find_existing_host(
    hosts: &HostManagementService,
    args: &HostUpsertArgs,
) -> kerminal_application::AppResult<
    Option<kerminal_application::connections::management::ManagedHost>,
> {
    if let Some(value) = args
        .id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let id = HostId::parse(value).map_err(|_| AppError::invalid("host id"))?;
        return hosts
            .load_host(&id)
            .await?
            .map(Some)
            .ok_or_else(|| AppError::not_found("主机不存在"));
    }
    let port = args.port.unwrap_or(22);
    Ok(hosts
        .list_hosts()
        .await?
        .iter()
        .find(|host| {
            host.endpoint.host == args.host.trim()
                && host.endpoint.username == args.username.trim()
                && host.endpoint.port == port
        })
        .cloned())
}

/// 空 groupId 表示清除分组，省略时保留现有分组归属。
fn requested_group(requested: Option<String>, existing: Option<String>) -> Option<String> {
    match requested {
        Some(group) if group.trim().is_empty() => None,
        Some(group) => Some(group.trim().to_owned()),
        None => existing,
    }
}

/// 按显式 authType、传入凭据与既有主机状态推导认证模式，拒绝互相矛盾的凭据组合。
///
/// @author kongweiguang
fn resolve_authentication_mode(
    requested: Option<&str>,
    has_password: bool,
    has_private_key: bool,
    existing: Option<HostAuthenticationMode>,
    protocol: RemoteProtocol,
) -> Result<HostAuthenticationMode, AppError> {
    if has_password && has_private_key {
        return Err(AppError::invalid(
            "password and privateKey cannot both be provided in the same request",
        ));
    }
    // 先对所有协议统一严格解析显式 authType；协议能力判断不得把非法 token 静默降级。
    let requested = parse_requested_authentication_mode(requested)?;
    if protocol == RemoteProtocol::Rdp {
        if has_private_key
            || matches!(
                requested,
                Some(
                    HostAuthenticationMode::PrivateKey
                        | HostAuthenticationMode::Agent
                        | HostAuthenticationMode::NoAuth
                )
            )
        {
            return Err(AppError::invalid(
                "RDP hosts only support password authentication",
            ));
        }
        return Ok(HostAuthenticationMode::Password);
    }
    match requested {
        Some(HostAuthenticationMode::Password) => {
            if has_private_key {
                return Err(AppError::invalid(
                    "privateKey is not valid when authType is password",
                ));
            }
            Ok(HostAuthenticationMode::Password)
        }
        Some(HostAuthenticationMode::PrivateKey) => {
            if has_password {
                return Err(AppError::invalid(
                    "password is not valid when authType is privateKey",
                ));
            }
            Ok(HostAuthenticationMode::PrivateKey)
        }
        Some(HostAuthenticationMode::Agent) => Ok(HostAuthenticationMode::Agent),
        Some(HostAuthenticationMode::NoAuth) => Err(AppError::invalid(
            "authType must be password, privateKey, or agent",
        )),
        None => {
            if has_private_key {
                Ok(HostAuthenticationMode::PrivateKey)
            } else if has_password {
                Ok(HostAuthenticationMode::Password)
            } else if let Some(existing) = existing {
                Ok(existing)
            } else {
                Ok(HostAuthenticationMode::Password)
            }
        }
    }
}

/// 显式 authType 白名单只在空串沿用省略语义；不修剪空白，避免 `" none "`
/// 或未知 token 被静默映射为默认认证模式。
fn parse_requested_authentication_mode(
    requested: Option<&str>,
) -> Result<Option<HostAuthenticationMode>, AppError> {
    match requested {
        None | Some("") => Ok(None),
        Some("password") => Ok(Some(HostAuthenticationMode::Password)),
        Some("privateKey") => Ok(Some(HostAuthenticationMode::PrivateKey)),
        Some("agent") => Ok(Some(HostAuthenticationMode::Agent)),
        Some(_) => Err(AppError::invalid(
            "authType must be password, privateKey, or agent",
        )),
    }
}

/// 判定既有主机的私钥来源；Vault 引用优先于同存的文件路径，与运行时解析顺序一致。
fn existing_private_key_source(host: &ManagedHost) -> Option<UpsertCredentialSource> {
    if host.authentication_mode != HostAuthenticationMode::PrivateKey {
        return None;
    }
    match host.authentication.as_ref() {
        Some(SshAuthentication::PrivateKey {
            secret: Some(_), ..
        }) => Some(UpsertCredentialSource::PrivateKeyVault),
        Some(SshAuthentication::PrivateKey {
            path: Some(path),
            secret: None,
            ..
        }) if is_valid_private_key_path(path) => Some(UpsertCredentialSource::PrivateKeyFile),
        _ => None,
    }
}

/// 从保存后的主机快照重新判定真实来源，禁止把文件私钥或缺失材料伪报成 Vault 回执。
fn saved_host_credential_source(host: &ManagedHost) -> Option<UpsertCredentialSource> {
    match host.authentication_mode {
        HostAuthenticationMode::Password => {
            if host.protocol == RemoteProtocol::Rdp {
                host.rdp_password
                    .as_ref()
                    .map(|_| UpsertCredentialSource::PasswordVault)
            } else if matches!(host.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp) {
                matches!(
                    host.authentication.as_ref(),
                    Some(SshAuthentication::Password { .. })
                )
                .then_some(UpsertCredentialSource::PasswordVault)
            } else {
                None
            }
        }
        HostAuthenticationMode::PrivateKey
            if matches!(host.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp) =>
        {
            existing_private_key_source(host)
        }
        HostAuthenticationMode::Agent
            if matches!(host.authentication, None | Some(SshAuthentication::Agent)) =>
        {
            Some(UpsertCredentialSource::Agent)
        }
        HostAuthenticationMode::NoAuth
            if matches!(host.authentication, None | Some(SshAuthentication::NoAuth)) =>
        {
            Some(UpsertCredentialSource::NoAuth)
        }
        _ => None,
    }
}

/// 从成功保存的类型化主机快照取出当前认证模式对应的 opaque 凭据引用。
fn credential_reference(
    host: &kerminal_application::connections::management::ManagedHost,
) -> Option<CredentialRef> {
    if host.protocol == RemoteProtocol::Rdp {
        return host.rdp_password.clone();
    }
    match host.authentication.as_ref() {
        Some(SshAuthentication::Password { secret }) => Some(secret.clone()),
        Some(SshAuthentication::PrivateKey { secret, .. }) => secret.clone(),
        _ => None,
    }
}

/// 先把一次性输入纳入零化容器，再校验大小，避免失败分支遗留普通明文字符串。
fn secret_value(secret: String) -> Result<SecretValue, AppError> {
    let mut secret = Zeroizing::new(secret);
    if secret.trim().is_empty() || secret.len() > MAX_SECRET_BYTES {
        return Err(AppError::invalid("凭据不能为空或超过 1 MiB 的安全限制"));
    }
    Ok(SecretValue::new(std::mem::take(&mut *secret)))
}

#[cfg(test)]
#[path = "../tests/unit/credentials_tools_host.rs"]
mod host_tests;
