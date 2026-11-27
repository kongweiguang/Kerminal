//! 外部浏览器链接的统一安全策略校验；应用层与基础设施适配器共用同一规则，避免校验漂移。
//!
//! @author kongweiguang

use std::net::{Ipv4Addr, Ipv6Addr};

use url::Host;

use crate::{AppError, AppResult};

/// 限制外部链接最大字节数，防止超长 payload 传入系统启动器或命令参数。
pub const MAX_EXTERNAL_URL_BYTES: usize = 8192;

/// 严格校验 `shell.openExternal` 目标 URL：
/// - 允许 `https://`（不含内嵌凭据、控制字符、0.0.0.0/:: 及链路本地地址）；
/// - 允许 `http://` 仅当主机为 loopback（`127.0.0.0/8`、`::1`、`localhost`）或 RFC1918 内网 IP（`10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16`）；
/// - 明确拒绝 `169.254.0.0/16`、未指定地址 `0.0.0.0`/`::`、宿主 MCP HTTP 监听端口、userinfo (`user:pass@`)、控制字符及其他协议。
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

/// 从 MCP 运行态 endpoint（如 `http://127.0.0.1:43123/mcp`）提取监听端口供 URL 拦截比对。
///
/// @author kongweiguang
pub fn parse_endpoint_port(endpoint: &str) -> Option<u16> {
    url::Url::parse(endpoint)
        .ok()
        .and_then(|url| url.port_or_known_default())
}

/// 在 `url::Url::parse` 之前检查 authority 段中是否出现 `@`，拦截空 userinfo（如 `https://@host`）。
///
/// @author kongweiguang
fn authority_contains_at(raw: &str) -> bool {
    raw.split_once("://")
        .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
        .is_some_and(|authority| authority.contains('@'))
}

/// 拒绝云元数据/链路本地（`169.254.0.0/16`、`fe80::/10`）、未指定地址（`0.0.0.0/8`、`::`）及多播/广播地址。
///
/// @author kongweiguang
fn is_forbidden_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(_) => false,
        Host::Ipv4(ip) => is_forbidden_ipv4(*ip),
        Host::Ipv6(ip) => is_forbidden_ipv6(*ip),
    }
}

/// 检查 IPv4 是否属于未指定网络、链路本地或非单播受限地址。
///
/// @author kongweiguang
fn is_forbidden_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_unspecified()
        || ip.octets()[0] == 0
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
}

/// 检查 IPv6 是否属于未指定地址、链路本地（`fe80::/10`）或内嵌受限 IPv4 映射地址。
///
/// @author kongweiguang
fn is_forbidden_ipv6(ip: Ipv6Addr) -> bool {
    ip.is_unspecified()
        || ip.is_multicast()
        || ((ip.segments()[0] & 0xffc0) == 0xfe80)
        || ip.to_ipv4_mapped().is_some_and(is_forbidden_ipv4)
}

/// 判断主机是否属于允许使用 `http://` 的本地回环或 RFC1918 私有内网地址。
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
