//! Establishing an HTTP CONNECT connection via SOCKS5 stream; authentication credentials are stored temporarily in a cache.
//!
//! @author kongweiguang

use std::fmt::Write as _;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use kerminal_application::{
    AppError, AppResult,
    connections::{AsyncDuplex, CredentialResolver, ResolvedCredential},
};
use kerminal_domain::connections::{HostEndpoint, ProxyProfile, ProxyProtocol};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

/// First, connect to the proxy, and then use the proxy to establish a raw byte stream with the first SSH peer. Each protocol branch returns the same result type.
///
/// @author kongweiguang
pub(super) async fn connect_via_proxy(
    proxy: &ProxyProfile,
    target: &HostEndpoint,
    credentials: &dyn CredentialResolver,
    cancel: &CancellationToken,
) -> AppResult<Box<dyn AsyncDuplex>> {
    validate_proxy_endpoint(&proxy.endpoint)?;
    validate_target(target)?;
    let password = if let Some(reference) = &proxy.password {
        match credentials.resolve(reference, cancel).await? {
            ResolvedCredential::Password(secret) => Some(secret),
            _ => return Err(AppError::invalid("代理凭据类型无效")),
        }
    } else {
        None
    };
    let mut stream = tokio::select! {
        _ = cancel.cancelled() => return Err(AppError::cancelled("代理连接已取消")),
        result = TcpStream::connect((proxy.endpoint.host.as_str(), proxy.endpoint.port)) => {
            result.map_err(|error| AppError::infrastructure_with_source("无法连接代理服务器", error))?
        }
    };
    super::ssh::configure_ssh_tcp_socket(&stream)
        .map_err(|error| AppError::infrastructure_with_source("代理 socket 初始化失败", error))?;

    match proxy.protocol {
        ProxyProtocol::HttpConnect => {
            http_connect(
                &mut stream,
                proxy,
                target,
                password.as_ref().map(|value| value.as_str()),
                cancel,
            )
            .await?;
            let stream: Box<dyn AsyncDuplex> = Box::new(stream);
            Ok(stream)
        }
        ProxyProtocol::Socks5 => {
            socks5_connect(
                stream,
                proxy,
                target,
                password.as_ref().map(|value| value.as_str()),
                cancel,
            )
            .await
        }
    }
}

/// Use CONNECT to establish a proxy tunnel, and read the response headers byte by byte to avoid capturing the SSH handshake data.
///
/// @author kongweiguang
async fn http_connect(
    stream: &mut TcpStream,
    proxy: &ProxyProfile,
    target: &HostEndpoint,
    password: Option<&str>,
    cancel: &CancellationToken,
) -> AppResult<()> {
    let authority = format_authority(&target.host, target.port);
    let mut request = Zeroizing::new(String::new());
    // Writing `fmt::Write` to `String` is only subject to the constraints imposed by OOM. Grammatically, it cannot result in `fmt::Error`.
    let _ = write!(
        request,
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n"
    );
    if let Some(password) = password {
        if proxy
            .endpoint
            .username
            .chars()
            .any(|character| matches!(character, '\r' | '\n'))
            || password
                .chars()
                .any(|character| matches!(character, '\r' | '\n'))
        {
            return Err(AppError::invalid("代理认证字段无效"));
        }
        let basic = Zeroizing::new(format!("{}:{}", proxy.endpoint.username, password));
        let encoded = Zeroizing::new(STANDARD.encode(basic.as_bytes()));
        let _ = write!(
            request,
            "Proxy-Authorization: Basic {}\r\n",
            encoded.as_str()
        );
    }
    request.push_str("Connection: keep-alive\r\n\r\n");
    tokio::select! {
        _ = cancel.cancelled() => return Err(AppError::cancelled("代理握手已取消")),
        result = stream.write_all(request.as_bytes()) => result.map_err(|error| AppError::infrastructure_with_source("HTTP CONNECT 请求发送失败", error))?,
    }
    let mut response = Vec::with_capacity(128);
    let mut byte = [0_u8; 1];
    while response.len() < 8192 {
        tokio::select! {
            _ = cancel.cancelled() => return Err(AppError::cancelled("代理握手已取消")),
            result = stream.read_exact(&mut byte) => result.map_err(|error| AppError::infrastructure_with_source("HTTP CONNECT 响应读取失败", error))?,
        };
        response.push(byte[0]);
        if response.ends_with(b"\r\n\r\n") {
            let status = response
                .split(|byte| *byte == b'\n')
                .next()
                .unwrap_or_default();
            let status = String::from_utf8_lossy(status);
            if status.split_whitespace().nth(1) == Some("200") {
                return Ok(());
            }
            return Err(AppError::infrastructure("HTTP 代理拒绝 CONNECT 请求"));
        }
    }
    Err(AppError::infrastructure("HTTP 代理响应头超出限制"))
}

/// Reuse the authentication and protocol implementation of tokio-socks, while retaining the cancel function of this adapter and the boundary for target address verification.
async fn socks5_connect(
    stream: TcpStream,
    proxy: &ProxyProfile,
    target: &HostEndpoint,
    password: Option<&str>,
    cancel: &CancellationToken,
) -> AppResult<Box<dyn AsyncDuplex>> {
    validate_target(target)?;
    let connected = tokio::select! {
        _ = cancel.cancelled() => return Err(AppError::cancelled("SOCKS5 proxy handshake cancelled")),
        result = connect_socks5(stream, proxy, target, password) => result.map_err(|error| AppError::infrastructure_with_source("SOCKS5 proxy handshake failed", error))?,
    };
    Ok(Box::new(connected.into_inner()))
}

/// Assign authentication methods within a single future to prevent discrepancies in the opaque future type from being leaked during cancellation.
async fn connect_socks5(
    stream: TcpStream,
    proxy: &ProxyProfile,
    target: &HostEndpoint,
    password: Option<&str>,
) -> Result<tokio_socks::tcp::socks5::Socks5Stream<TcpStream>, tokio_socks::Error> {
    if let Some(password) = password {
        tokio_socks::tcp::socks5::Socks5Stream::connect_with_password_and_socket(
            stream,
            (target.host.as_str(), target.port),
            proxy.endpoint.username.as_str(),
            password,
        )
        .await
    } else {
        tokio_socks::tcp::socks5::Socks5Stream::connect_with_socket(
            stream,
            (target.host.as_str(), target.port),
        )
        .await
    }
}

/// The check proxy only requires a host/IP address and port. The username can be left empty, indicating that there is no authentication required for the proxy.
fn validate_proxy_endpoint(endpoint: &HostEndpoint) -> AppResult<()> {
    if endpoint.host.trim().is_empty()
        || endpoint.port == 0
        || endpoint.host.chars().any(char::is_control)
        || endpoint.username.chars().any(char::is_control)
    {
        return Err(AppError::invalid("代理 endpoint 无效"));
    }
    Ok(())
}

/// Verify the SSH target host and port, ensuring that their authority does not affect the HTTP or SOCKS protocol.
fn validate_target(target: &HostEndpoint) -> AppResult<()> {
    target
        .validate()
        .map_err(|_| AppError::invalid("SSH endpoint 无效"))
}

/// Appends square brackets to the IPv6 literal, thereby generating the authority required for HTTP CONNECT requests.
fn format_authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

#[cfg(test)]
#[path = "../../tests/unit/proxy.rs"]
mod tests;
