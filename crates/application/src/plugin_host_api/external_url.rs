//! There is a unified security policy for verifying external browser links. The same rules are applied to both application layer and infrastructure adapters, ensuring consistent validation without any drift in verification results.
//!
//! @author kongweiguang

use std::net::{Ipv4Addr, Ipv6Addr};

use url::Host;

use crate::{AppError, AppResult};

/// Limit the maximum size of external links to prevent overly long payloads from being transmitted as command parameters or used in system initialization processes.
pub const MAX_EXTERNAL_URL_BYTES: usize = 8192;

/// The `shell.openExternal` target URL has been rigorously verified.
/// - Allow `https://` (excluding embedded credentials, control characters, 0.0.0.0/::, and local link addresses);
/// - Allowing `http://` is only applicable when the host is a loopback address (`127.0.0.0/8`, `::1`, `localhost`) or belongs to a RFC1918 private network IP address (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`).
/// - Clearly reject `169.254.0.0/16`, unspecified addresses `0.0.0.0`/`::`, host's MCP HTTP listening port, userinfo (`user:pass@`), control characters, and other protocols.
///
/// @author kongweiguang
pub fn validate_external_browser_url(
    raw: &str,
    blocked_mcp_port: Option<u16>,
) -> AppResult<url::Url> {
    if raw.is_empty() || raw.len() > MAX_EXTERNAL_URL_BYTES || raw.chars().any(char::is_control) {
        return Err(AppError::invalid("外部链接格式无效"));
    }
    if authority_contains_at(raw) {
        return Err(AppError::invalid("外部链接不允许包含内嵌凭据"));
    }
    let parsed = url::Url::parse(raw).map_err(|_| AppError::invalid("外部链接无法解析"))?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.as_str().chars().any(char::is_control)
    {
        return Err(AppError::invalid("外部链接不允许包含内嵌凭据或控制字符"));
    }
    let Some(host) = parsed.host() else {
        return Err(AppError::invalid("外部链接缺少主机名"));
    };
    if is_forbidden_host(&host) {
        return Err(AppError::invalid("外部链接指向受限地址"));
    }
    match parsed.scheme() {
        "https" => {}
        "http" => {
            if !is_allowed_http_host(&host) {
                return Err(AppError::invalid(
                    "http 外部链接只允许 loopback、localhost 或 RFC1918 内网地址",
                ));
            }
        }
        _ => {
            return Err(AppError::invalid(
                "外部链接只允许 https 或安全的内网/本地 http 协议",
            ));
        }
    }
    if let Some(mcp_port) = blocked_mcp_port
        && parsed.port_or_known_default() == Some(mcp_port)
        && (parsed.scheme() == "http" || is_allowed_http_host(&host))
    {
        return Err(AppError::invalid("外部链接禁止访问宿主 MCP 监听端口"));
    }
    Ok(parsed)
}

/// The listening port is extracted from the MCP running state endpoint (such as `http://127.0.0.1:43123/mcp`), and used for URL filtering and comparison purposes.
///
/// @author kongweiguang
pub fn parse_endpoint_port(endpoint: &str) -> Option<u16> {
    url::Url::parse(endpoint)
        .ok()
        .and_then(|url| url.port_or_known_default())
}

/// Check whether `@` appears in the authority segment before `url::Url::parse` occurs. Intercept any empty userinfo values (such as `https://@host`).
///
/// @author kongweiguang
fn authority_contains_at(raw: &str) -> bool {
    raw.split_once("://")
        .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
        .is_some_and(|authority| authority.contains('@'))
}

/// Reject cloud metadata/local addresses (`169.254.0.0/16`, `fe80::/10`), unspecified addresses (`0.0.0.0/8`, `::`), as well as multicast/broadcast addresses.
///
/// @author kongweiguang
fn is_forbidden_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(_) => false,
        Host::Ipv4(ip) => is_forbidden_ipv4(*ip),
        Host::Ipv6(ip) => is_forbidden_ipv6(*ip),
    }
}

/// Check whether the IPv4 address is an unassigned network address, a local link address, or a non-unicast restricted address.
///
/// @author kongweiguang
fn is_forbidden_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_unspecified()
        || ip.octets()[0] == 0
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
}

/// Check whether the IPv6 address is a null address, a link-local address (`fe80::/10`), or an embedded restricted IPv4 address.
///
/// @author kongweiguang
fn is_forbidden_ipv6(ip: Ipv6Addr) -> bool {
    ip.is_unspecified()
        || ip.is_multicast()
        || ((ip.segments()[0] & 0xffc0) == 0xfe80)
        || ip.to_ipv4_mapped().is_some_and(is_forbidden_ipv4)
}

/// Determine whether the host belongs to the local loopback address or RFC1918 private network address that allows the use of `http://`.
///
/// @author kongweiguang
fn is_allowed_http_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => !is_forbidden_ipv4(*ip) && (ip.is_loopback() || ip.is_private()),
        Host::Ipv6(ip) => {
            !is_forbidden_ipv6(*ip)
                && (ip.is_loopback()
                    || ip.to_ipv4_mapped().is_some_and(|v4| {
                        !is_forbidden_ipv4(v4) && (v4.is_loopback() || v4.is_private())
                    }))
        }
    }
}
