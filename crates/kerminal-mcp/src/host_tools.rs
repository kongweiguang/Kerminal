//! MCP read-only host catalog discovery adapter, letting external Agents obtain a stable
//! `hostId` and groups without browsing configuration files.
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
    helpers::{failure, parse_args, success, trimmed_non_empty},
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

/// Dispatch only the read-only `host_list`; strictly filter credential references, private-key
/// paths, and plaintext secrets, never leaking vault metadata.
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

/// List saved hosts and group summaries, marking whether each host protocol is currently
/// available per the frozen plugin-enable view.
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
    let query_filter = trimmed_non_empty(args.query.as_deref()).map(str::to_lowercase);
    let group_id_filter = trimmed_non_empty(args.group_id.as_deref());
    let group_name_filter = trimmed_non_empty(args.group_name.as_deref()).map(str::to_lowercase);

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

/// Project a read-only safe host summary that explicitly excludes secrets, private-key paths,
/// and vault references, while marking core protocols as enabled.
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

/// Single mapping table from remote protocol to wire token, eliminating separately maintained
/// branches in `remote_protocol_token` and `parse_protocol`.
const REMOTE_PROTOCOLS: &[(&str, RemoteProtocol)] = &[
    ("ssh", RemoteProtocol::Ssh),
    ("sftp", RemoteProtocol::Sftp),
    ("rdp", RemoteProtocol::Rdp),
    ("telnet", RemoteProtocol::Telnet),
    ("serial", RemoteProtocol::Serial),
];

/// Map the domain remote protocol enum to a stable lowercase wire token, shared by the host
/// catalog and credential tools.
///
/// @author kongweiguang
pub(crate) fn remote_protocol_token(protocol: RemoteProtocol) -> &'static str {
    REMOTE_PROTOCOLS
        .iter()
        .find_map(|(token, item)| (*item == protocol).then_some(*token))
        .unwrap_or("ssh")
}

/// Map an external protocol filter term to the domain protocol enum, rejecting unknown terms
/// so an empty result is not silently returned.
///
/// @author kongweiguang
fn parse_protocol(value: &str) -> Option<RemoteProtocol> {
    let normalized = value.to_ascii_lowercase();
    crate::helpers::lookup_wire_enum(REMOTE_PROTOCOLS, &normalized)
}
