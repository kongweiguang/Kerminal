//! MCP 只读主机目录发现适配，让外部 Agent 无需翻阅配置文件即可获取稳定 `hostId` 与分组。
//!
//! @author kongweiguang

use std::collections::HashMap;

use kerminal_application::{
    AppError,
    connections::management::{HostAuthenticationMode, HostSftpOptions, ManagedHost},
};
use kerminal_domain::connections::RemoteProtocol;
use rmcp::model::CallToolResult;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    McpServices,
    terminal_tools::{failure, parse_args, success},
};

const DEFAULT_HOST_LIST_LIMIT: usize = 50;
const MAX_HOST_LIST_LIMIT: usize = 200;

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HostListArgs {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    group_id: Option<String>,
    #[serde(default)]
    group_name: Option<String>,
    #[serde(default)]
    protocol: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

/// 仅派发只读 `host_list`；严格过滤凭据引用、私钥路径和明文秘密，永不泄露 Vault 元数据。
///
/// @author kongweiguang
pub(crate) async fn dispatch(
    tool_id: &str,
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if tool_id != crate::protocol::tool_names::HOST_LIST {
        return failure(AppError::invalid("Host tool id"));
    }
    list_hosts(services, arguments, cancellation).await
}

/// 列出已保存的主机与分组摘要，并按冻结插件启用视图标注各主机协议当前是否可用。
///
/// @author kongweiguang
async fn list_hosts(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("Host list request was cancelled"));
    }
    let args = match parse_args::<HostListArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    let limit = args.limit.unwrap_or(DEFAULT_HOST_LIST_LIMIT);
    if limit == 0 || limit > MAX_HOST_LIST_LIMIT {
        return failure(AppError::invalid("limit must be between 1 and 200"));
    }
    let protocol_filter = match args.protocol.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(value) => match parse_protocol(value) {
            Some(protocol) => Some(protocol),
            None => {
                return failure(AppError::invalid(
                    "protocol must be one of ssh, sftp, rdp, telnet, serial",
                ));
            }
        },
    };
    let query_filter = args
        .query
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    let group_id_filter = args
        .group_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let group_name_filter = args
        .group_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);

    let host_service = match services.require_host_management() {
        Ok(service) => service,
        Err(error) => return failure(error),
    };
    let hosts = match host_service.list_hosts().await {
        Ok(hosts) => hosts,
        Err(error) => return failure(error),
    };
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("Host list request was cancelled"));
    }
    let groups_snapshot = match host_service.load_groups().await {
        Ok(groups) => groups,
        Err(error) => return failure(error),
    };
    let group_names: HashMap<&str, &str> = groups_snapshot
        .groups
        .iter()
        .map(|group| (group.id.as_str(), group.name.as_str()))
        .collect();

    let matched: Vec<&ManagedHost> = hosts
        .iter()
        .filter(|host| {
            if let Some(protocol) = protocol_filter
                && host.protocol != protocol
            {
                return false;
            }
            if let Some(group_id) = group_id_filter
                && host.group_id.as_deref() != Some(group_id)
            {
                return false;
            }
            let group_name = host
                .group_id
                .as_deref()
                .and_then(|id| group_names.get(id).copied());
            if let Some(expected_group) = group_name_filter.as_deref()
                && !group_name.is_some_and(|name| name.to_lowercase().contains(expected_group))
            {
                return false;
            }
            if let Some(query) = query_filter.as_deref() {
                let matches_name = host.name.to_lowercase().contains(query);
                let matches_host = host.endpoint.host.to_lowercase().contains(query);
                let matches_user = host.endpoint.username.to_lowercase().contains(query);
                let matches_group =
                    group_name.is_some_and(|name| name.to_lowercase().contains(query));
                let matches_tag = host
                    .tags
                    .iter()
                    .any(|tag| tag.to_lowercase().contains(query));
                let matches_note = host
                    .note
                    .as_deref()
                    .is_some_and(|note| note.to_lowercase().contains(query));
                if !(matches_name
                    || matches_host
                    || matches_user
                    || matches_group
                    || matches_tag
                    || matches_note)
                {
                    return false;
                }
            }
            true
        })
        .collect();

    let total_count = matched.len();
    let truncated = total_count > limit;
    let host_items: Vec<Value> = matched
        .into_iter()
        .take(limit)
        .map(|host| {
            let group_name = host
                .group_id
                .as_deref()
                .and_then(|id| group_names.get(id).copied());
            project_host(host, group_name)
        })
        .collect();
    let group_items: Vec<Value> = groups_snapshot
        .groups
        .iter()
        .map(|group| {
            json!({
                "id": group.id,
                "name": group.name,
                "sortOrder": group.sort_order,
            })
        })
        .collect();
    let entities: Vec<Value> = host_items
        .iter()
        .map(|item| {
            json!({
                "type": "remoteHost",
                "id": item["hostId"],
                "name": item["name"],
                "protocol": item["protocol"],
                "host": item["host"],
                "port": item["port"],
                "username": item["username"],
                "groupId": item["groupId"],
                "groupName": item["groupName"],
            })
        })
        .collect();

    let summary = if host_items.is_empty() {
        "未找到匹配的已保存主机。".to_owned()
    } else if truncated {
        format!(
            "找到 {} 台已保存主机（当前返回前 {} 台）。",
            total_count,
            host_items.len()
        )
    } else {
        format!("找到 {} 台已保存主机。", host_items.len())
    };
    success(
        summary,
        json!({
            "hosts": host_items,
            "groups": group_items,
            "count": host_items.len(),
            "totalCount": total_count,
            "truncated": truncated,
        }),
        entities,
    )
}

/// 投影只读安全主机摘要，显式排除密钥、私钥路径和 vault 引用，同时标注核心协议保持启用。
///
/// @author kongweiguang
fn project_host(host: &ManagedHost, group_name: Option<&str>) -> Value {
    let protocol_token = remote_protocol_token(host.protocol);
    let auth_mode = match host.authentication_mode {
        HostAuthenticationMode::Agent => "agent",
        HostAuthenticationMode::Password => "password",
        HostAuthenticationMode::PrivateKey => "privateKey",
        HostAuthenticationMode::NoAuth => "none",
    };
    let sftp_enabled = HostSftpOptions::enabled_for(host.protocol, host.sftp_options.enabled);
    json!({
        "hostId": host.id.as_str(),
        "name": host.name,
        "protocol": protocol_token,
        "protocolEnabled": true,
        "groupId": host.group_id,
        "groupName": group_name,
        "host": host.endpoint.host,
        "port": host.endpoint.port,
        "username": host.endpoint.username,
        "authMode": auth_mode,
        "sftpEnabled": sftp_enabled,
        "tags": host.tags,
        "note": host.note,
    })
}

/// 将领域远程协议枚举映射为稳定小写 wire 标识，供主机目录与凭据工具复用。
///
/// @author kongweiguang
pub(crate) fn remote_protocol_token(protocol: RemoteProtocol) -> &'static str {
    match protocol {
        RemoteProtocol::Ssh => "ssh",
        RemoteProtocol::Sftp => "sftp",
        RemoteProtocol::Rdp => "rdp",
        RemoteProtocol::Telnet => "telnet",
        RemoteProtocol::Serial => "serial",
    }
}

/// 将外部协议筛选词映射为领域协议枚举，拒绝未知协议词避免静默返回空集。
///
/// @author kongweiguang
fn parse_protocol(value: &str) -> Option<RemoteProtocol> {
    match value.to_ascii_lowercase().as_str() {
        "ssh" => Some(RemoteProtocol::Ssh),
        "sftp" => Some(RemoteProtocol::Sftp),
        "rdp" => Some(RemoteProtocol::Rdp),
        "telnet" => Some(RemoteProtocol::Telnet),
        "serial" => Some(RemoteProtocol::Serial),
        _ => None,
    }
}
