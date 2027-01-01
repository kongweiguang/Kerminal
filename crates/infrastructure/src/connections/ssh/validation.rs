//! SSH 连接请求与目标配置校验辅助，在打开 socket 或解析凭据前完成门禁检查。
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

/// 在 profile 缺省 timeout 时使用 30 秒；显式的零值不允许形成无限连接等待。
pub(super) fn connect_timeout(timeout_ms: u64) -> Duration {
    if timeout_ms == 0 {
        DEFAULT_CONNECT_TIMEOUT
    } else {
        Duration::from_millis(timeout_ms)
    }
}

/// 连接能力必须在读取秘密和打开 socket 前完成门禁。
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

/// 验证 host profile 结构，不把未配置的 key、endpoint 或方言自动猜成可连接目标。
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

/// 只允许代理密码引用绑定当前 HostId、proxy-host kind 与密码材料，阻断跨槽复用。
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

/// 接受应用层唯一 scope 的 `proxy-` 加 32 位小写 UUID 形状，拒绝任意扩展 scope。
fn is_proxy_transaction_scope(scope: &str) -> bool {
    let Some(suffix) = scope.strip_prefix("proxy-") else {
        return false;
    };
    suffix.len() == 32
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 限制该 adapter 到 SSH wire protocol；Telnet、Serial 和 RDP 由各自协议适配器处理。
pub(super) fn require_ssh_protocol(profile: &HostConnectionProfile) -> AppResult<()> {
    if matches!(profile.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp) {
        Ok(())
    } else {
        Err(AppError::capability_not_supported("SSH transport"))
    }
}

/// 校验连接地址和登录名的控制字符，避免协议字段被意外拆分。
pub(super) fn validate_endpoint(endpoint: &HostEndpoint) -> AppResult<()> {
    endpoint
        .validate()
        .map_err(|_| AppError::invalid("SSH endpoint is invalid"))
}

/// 校验 direct-tcpip 地址，不把它当 shell 文本或任意本地命令处理。
pub(super) fn validate_tunnel_endpoint(endpoint: &TunnelEndpoint) -> AppResult<()> {
    if endpoint.host.trim().is_empty()
        || endpoint.port == 0
        || endpoint.host.chars().any(char::is_control)
    {
        return Err(AppError::invalid("SSH tunnel destination is invalid"));
    }
    Ok(())
}

/// 检查 remote-forward 的 bind address 字段，以失败关闭未知协议值。
pub(super) fn validate_tunnel_target(endpoint: &HostEndpoint) -> AppResult<()> {
    validate_endpoint(endpoint)
}

/// 将 shell 编码失败转成固定安全文案，不把用户参数写入错误上下文。
pub(super) fn exec_encoding_error(error: ExecEncodingError) -> AppError {
    match error {
        ExecEncodingError::UnknownShellDialect => {
            AppError::unsupported("Remote shell dialect is unknown; structured exec is disabled")
        }
        _ => AppError::invalid("Structured SSH exec request is invalid"),
    }
}
