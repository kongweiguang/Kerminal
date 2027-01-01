//! Controlled argument mapping for the four SSH port-forwarding tool categories.
//!
//! @author kongweiguang

use kerminal_application::{AppError, operations::PortForwardSnapshot};
use kerminal_domain::{
    identity::HostId,
    operations::{
        ForwardEndpoint, ForwardKind, PortForwardConfig, ProxyApplyScope, ProxyProtocol,
        RemoteAccessScope,
    },
};
use rmcp::model::CallToolResult;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    McpServices,
    helpers::{failure, lookup_wire_enum, parse_args, success},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateArgs {
    host_id: String,
    kind: String,
    source_port: u16,
    name: Option<String>,
    bind_host: Option<String>,
    local_bind_host: Option<String>,
    remote_bind_host: Option<String>,
    target_host: Option<String>,
    target_port: Option<u16>,
    proxy_protocol: Option<String>,
    remote_access_scope: Option<String>,
    proxy_apply_scope: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyArgs {}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CloseArgs {
    forward_id: String,
}

/// Externally accept only the three tool IDs in the frozen contract; close and list hold no
/// extra forwarding state.
///
/// @author kongweiguang
pub(crate) async fn dispatch(
    tool_id: &str,
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    match tool_id {
        crate::protocol::tool_names::PORT_FORWARD_CREATE => {
            create(services, arguments, cancellation).await
        }
        crate::protocol::tool_names::PORT_FORWARD_LIST => list(services, arguments).await,
        crate::protocol::tool_names::PORT_FORWARD_CLOSE => {
            close(services, arguments, cancellation).await
        }
        _ => failure(AppError::unsupported("未注册的端口转发工具")),
    }
}

/// Preserve the effective proxy protocol and scope metadata, and resolve the bind address and
/// forwarding direction by the existing endpoint priority.
async fn create(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    let result = async {
        let args: CreateArgs = parse_args(arguments)?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("端口转发创建已取消"));
        }
        let mut kind = parse_kind(&args.kind)?;
        match args.proxy_protocol.as_deref() {
            Some("socks5") | None => {}
            Some(_) => return Err(AppError::unsupported("只支持 SOCKS5 动态转发")),
        }
        if kind == ForwardKind::Remote
            && args.proxy_protocol.as_deref() == Some("socks5")
            && args.target_host.is_none()
            && args.target_port.is_none()
        {
            kind = ForwardKind::RemoteDynamic;
        }
        let host_id =
            HostId::parse(&args.host_id).map_err(|_| AppError::invalid("端口转发 hostId 无效"))?;
        let is_remote = matches!(kind, ForwardKind::Remote | ForwardKind::RemoteDynamic);
        let bind_host = select_bind_host(&args, is_remote)?;
        let bind = ForwardEndpoint::new(bind_host, args.source_port)
            .map_err(|_| AppError::invalid("端口转发监听地址或端口无效"))?;
        let dynamic = matches!(kind, ForwardKind::Dynamic | ForwardKind::RemoteDynamic);
        if dynamic && (args.target_host.is_some() || args.target_port.is_some()) {
            return Err(AppError::invalid("动态转发不能指定固定目标端点"));
        }
        let destination = if dynamic {
            None
        } else {
            let host = args
                .target_host
                .as_deref()
                .filter(|host| !host.trim().is_empty())
                .ok_or_else(|| AppError::invalid("普通端口转发必须提供 targetHost"))?;
            let port = args
                .target_port
                .ok_or_else(|| AppError::invalid("普通端口转发必须提供 targetPort"))?;
            Some(
                ForwardEndpoint::new(host, port)
                    .map_err(|_| AppError::invalid("端口转发目标地址或端口无效"))?,
            )
        };
        let name = args
            .name
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| format!("{kind:?} {}", args.source_port));
        let proxy_apply_scope = parse_proxy_apply_scope(args.proxy_apply_scope.as_deref())?;
        let remote_access_scope = match args.remote_access_scope.as_deref() {
            Some(scope) => Some(parse_remote_access_scope(scope)?),
            None if is_remote => Some(infer_remote_access_scope(&bind.host)),
            None => None,
        };
        let config = PortForwardConfig {
            host_id,
            name,
            kind,
            bind,
            destination,
            proxy_protocol: (args.proxy_protocol.is_some() || dynamic)
                .then_some(ProxyProtocol::Socks5),
            remote_access_scope,
            proxy_apply_scope,
        };
        config
            .validate()
            .map_err(|_| AppError::invalid("端口转发配置无效"))?;
        let snapshot = services
            .require_operations()?
            .port_forwards
            .start(config, cancellation)
            .await?;
        snapshot_value(snapshot)
    }
    .await;

    match result {
        Ok(data) => success("端口转发已启动".to_owned(), data.clone(), vec![data]),
        Err(error) => failure(error),
    }
}

/// Local or remote listening prefers the corresponding bindHost, then the generic bindHost;
/// scope does not implicitly rewrite the address.
fn select_bind_host(args: &CreateArgs, is_remote: bool) -> Result<String, AppError> {
    let preferred = if is_remote {
        args.remote_bind_host.as_deref()
    } else {
        args.local_bind_host.as_deref()
    };
    Ok(preferred
        .or(args.bind_host.as_deref())
        .filter(|host| !host.trim().is_empty())
        .unwrap_or("127.0.0.1")
        .to_owned())
}

const PROXY_APPLY_SCOPES: &[(&str, ProxyApplyScope)] = &[
    ("none", ProxyApplyScope::None),
    ("currentTerminal", ProxyApplyScope::CurrentTerminal),
    ("futureTerminals", ProxyApplyScope::FutureTerminals),
    ("userProfile", ProxyApplyScope::UserProfile),
    ("toolOnly", ProxyApplyScope::ToolOnly),
];

const REMOTE_ACCESS_SCOPES: &[(&str, RemoteAccessScope)] = &[
    ("loopback", RemoteAccessScope::Loopback),
    ("privateNetwork", RemoteAccessScope::PrivateNetwork),
    ("allInterfaces", RemoteAccessScope::AllInterfaces),
    ("custom", RemoteAccessScope::Custom),
];

const FORWARD_KINDS: &[(&str, ForwardKind)] = &[
    ("local", ForwardKind::Local),
    ("remote", ForwardKind::Remote),
    ("dynamic", ForwardKind::Dynamic),
    ("remoteDynamic", ForwardKind::RemoteDynamic),
];

/// Normalize the legacy remote+socks5 protocol with no fixed target into a remote dynamic forward.
fn parse_proxy_apply_scope(value: Option<&str>) -> Result<ProxyApplyScope, AppError> {
    lookup_wire_enum(PROXY_APPLY_SCOPES, value.unwrap_or("none"))
        .ok_or_else(|| AppError::invalid("proxyApplyScope 无效"))
}

/// Parse the remote listen scope from the frozen MCP schema; it is echoed as request metadata
/// and does not replace the actual bind.
fn parse_remote_access_scope(value: &str) -> Result<RemoteAccessScope, AppError> {
    lookup_wire_enum(REMOTE_ACCESS_SCOPES, value)
        .ok_or_else(|| AppError::invalid("remoteAccessScope 无效"))
}

/// When no scope is given explicitly, classify by bind address; dynamic address resolution and
/// interface probing are not fabricated by this use case.
fn infer_remote_access_scope(host: &str) -> RemoteAccessScope {
    let host = host.trim();
    if host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
    {
        return RemoteAccessScope::Loopback;
    }
    if matches!(host, "0.0.0.0" | "::") {
        return RemoteAccessScope::AllInterfaces;
    }
    if host
        .parse::<std::net::IpAddr>()
        .is_ok_and(|address| matches!(address, std::net::IpAddr::V4(ip) if ip.is_private()))
    {
        return RemoteAccessScope::PrivateNetwork;
    }
    RemoteAccessScope::Custom
}

/// Map the lowercase wire value to the fixed four forwarding directions; an unknown value is
/// never downgraded to a local forward.
fn parse_kind(value: &str) -> Result<ForwardKind, AppError> {
    lookup_wire_enum(FORWARD_KINDS, value).ok_or_else(|| AppError::invalid("端口转发 kind 无效"))
}

/// Convert the recorded instance into stable JSON, preserving the actual assigned endpoint and
/// runtime failure code.
fn snapshot_value(snapshot: PortForwardSnapshot) -> Result<Value, AppError> {
    let forward = snapshot.forward;
    Ok(json!({
        "id": forward.id,
        "config": serde_json::to_value(forward.config)
            .map_err(|_| AppError::infrastructure("端口转发配置无法编码"))?,
        "state": serde_json::to_value(forward.state)
            .map_err(|_| AppError::infrastructure("端口转发状态无法编码"))?,
        "actualBind": serde_json::to_value(snapshot.actual_bind)
            .map_err(|_| AppError::infrastructure("端口转发监听地址无法编码"))?,
        "proxyUrl": snapshot.proxy_url,
        "proxyApplication": serde_json::to_value(snapshot.proxy_application)
            .map_err(|_| AppError::infrastructure("代理应用状态无法编码"))?,
        "failureCode": snapshot.failure_code.map(|code| code.as_str())
    }))
}

/// The list uses one snapshot as data while also projecting each instance as an MCP entity.
async fn list(services: &McpServices, arguments: Map<String, Value>) -> CallToolResult {
    let result = async {
        let _: EmptyArgs = parse_args(arguments)?;
        let snapshots = services.require_operations()?.port_forwards.list().await;
        snapshots
            .into_iter()
            .map(snapshot_value)
            .collect::<Result<Vec<_>, _>>()
    }
    .await;
    match result {
        Ok(items) => success(
            format!("当前有 {} 个端口转发", items.len()),
            json!({ "items": items }),
            items,
        ),
        Err(error) => failure(error),
    }
}

/// Stop the specified forward; the idempotent semantics of stop are managed by the application
/// lifecycle.
async fn close(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    let result = async {
        let args: CloseArgs = parse_args(arguments)?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("端口转发关闭已取消"));
        }
        services
            .require_operations()?
            .port_forwards
            .stop(&args.forward_id)
            .await?;
        Ok(json!({ "forwardId": args.forward_id, "closed": true }))
    }
    .await;
    match result {
        Ok(data) => success("端口转发已关闭".to_owned(), data.clone(), vec![data]),
        Err(error) => failure(error),
    }
}
