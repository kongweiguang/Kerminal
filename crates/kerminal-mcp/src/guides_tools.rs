//! Read-only implementation of MCP self-discovery, configuration, and task navigation tools.
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use kerminal_core::model::sessions::SessionInfo;
use kerminal_core::{AppError, preferences::CONFIG_GUIDE, sessions::SessionFilter};
use rmcp::model::CallToolResult;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    McpServices,
    protocol::{tool_catalog_entries, tool_names},
    terminal_tools::{failure, session_summary, success},
};

const SHARED_CONTEXT_FILES: &[&str] = &[
    "AGENTS.md",
    "CLAUDE.md",
    "context/mcp-endpoint.json",
    "context/target-binding.json",
    "context/terminal-snapshot.json",
    "kerminal-config.md",
];

const EDITABLE_CONFIG_FILES: &[&str] = &[
    "settings.toml",
    "profiles/*.toml",
    "hosts/groups.toml",
    "hosts/*.toml",
    "snippets/*.toml",
    "workflows/*.toml",
];

const ABSENT_TOOL_FAMILIES: &[&str] = &[
    "settings_*",
    "external_launch_*",
    "profile_*",
    "remote_host_*",
    "snippet_*",
    "workflow_*",
    "workspace_*",
    "terminal_resolve_current",
    "history_record",
    "history_delete",
    "history_clear",
    "sftp_preview",
    "sftp_rename",
    "sftp_delete",
    "sftp_create_directory",
    "sftp_chmod",
    "container_*",
    "tmux_*",
    "server_info_snapshot",
    "terminal_log_*",
    "terminal_reconnect",
    "diagnostics_*",
    "pending/confirm/approval/audit queues",
];

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ToolHelpArgs {
    tool_id: Option<String>,
    family: Option<String>,
    query: Option<String>,
    include_schemas: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OperationGuideArgs {
    intent: Option<String>,
    goal: Option<String>,
}

/// Dispatch read-only discovery use cases by the fixed catalog; business state comes only
/// from the assembled application services.
pub(crate) async fn dispatch(
    tool_id: &str,
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("MCP discovery request was cancelled"));
    }
    match tool_id {
        tool_names::KERMINAL_HELP => help(services, arguments),
        tool_names::KERMINAL_RUNTIME_SNAPSHOT => {
            runtime_snapshot(services, arguments, cancellation).await
        }
        _ => failure(AppError::invalid("Unknown discovery tool")),
    }
}

/// A single read-only entry point returns existing help by topic; arguments are still strictly
/// validated by the topic DTO and must not trigger execution.
fn help(services: &McpServices, mut arguments: Map<String, Value>) -> CallToolResult {
    let inferred = if ["toolId", "family", "query", "includeSchemas"]
        .iter()
        .any(|key| arguments.contains_key(*key))
    {
        "tools"
    } else if arguments.contains_key("intent") || arguments.contains_key("goal") {
        "operation"
    } else {
        "overview"
    };
    let topic = arguments.remove("topic").unwrap_or_else(|| json!(inferred));
    match topic.as_str() {
        Some("overview") => capabilities(services, arguments),
        Some("app") => app_guide(services, arguments),
        Some("config") => config_guide(arguments),
        Some("tools") => tool_help(services, arguments),
        Some("operation") => operation_guide(services, arguments),
        _ => failure(AppError::invalid("Unknown Kerminal help topic")),
    }
}

/// Return a workflow only when at least one primary tool of the intent is still available;
/// when only core auxiliary tools remain, fall back to overview instead of pretending the
/// requested capability still exists with empty-shell steps.
///
/// @author kongweiguang
fn intent_has_primary_tool(intent: &str, available: &[String]) -> bool {
    let has = |predicate: fn(&str) -> bool| available.iter().map(String::as_str).any(predicate);
    let contains = |target: &str| available.iter().any(|id| id == target);
    match intent {
        "terminal" => has(|id| id.starts_with("terminal_")),
        "session-terminal" => contains(tool_names::KERMINAL_AGENT_TARGET_CONTEXT),
        "ssh-command" | "tmux" | "container" | "server-info" => contains(tool_names::SSH_COMMAND),
        "sftp" => has(|id| id == tool_names::SFTP_LIST || id.starts_with("sftp_transfer_")),
        "port-forward" => has(|id| id.starts_with("port_forward_")),
        "history" => contains(tool_names::HISTORY_SEARCH),
        "credentials" => available.iter().any(|id| {
            matches!(
                id.as_str(),
                tool_names::KERMINAL_HOST_UPSERT_WITH_CREDENTIAL
                    | tool_names::KERMINAL_VAULT_ENCRYPT_SECRET
            )
        }),
        "config" => contains(tool_names::KERMINAL_CONFIG_VALIDATE),
        "plugin" => has(|id| id.starts_with(crate::plugin_tools::PLUGIN_TOOL_PREFIX)),
        _ => true,
    }
}

/// Give an explicit error for help topics that accept no extra arguments, so mixing
/// cross-topic arguments does not produce only a generic error.
///
/// @author kongweiguang
fn reject_unexpected_topic_arguments(
    topic: &str,
    arguments: &Map<String, Value>,
) -> Option<CallToolResult> {
    if arguments.is_empty() {
        return None;
    }
    let mut keys: Vec<&str> = arguments.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let hint = if keys
        .iter()
        .any(|key| matches!(*key, "toolId" | "family" | "query" | "includeSchemas"))
    {
        "toolId / family / query / includeSchemas 仅适用于 topic=\"tools\"。"
    } else if keys.iter().any(|key| matches!(*key, "intent" | "goal")) {
        "intent / goal 仅适用于 topic=\"operation\"。"
    } else {
        "请移除不支持的参数后重试。"
    };
    let message = format!(
        "topic=\"{topic}\" 不接受附加参数：{}。{hint}",
        keys.join(", ")
    );
    Some(crate::helpers::structured_error(
        &message,
        "invalid",
        true,
        json!({ "topic": topic, "unexpectedArguments": keys }),
        Vec::new(),
        vec![hint],
    ))
}

/// The overview picks its first calls from the current endpoint's catalog; the right-side
/// assistant reads bindings first, while external callers keep an independent execution entry.
///
/// @author kongweiguang
fn capabilities(services: &McpServices, arguments: Map<String, Value>) -> CallToolResult {
    if let Some(error) = reject_unexpected_topic_arguments("overview", &arguments) {
        return error;
    }
    let catalog = tool_catalog_entries(services);
    let exposed_count = catalog.len();
    let write_ids = catalog
        .iter()
        .filter(|tool| {
            !tool["annotations"]["readOnlyHint"]
                .as_bool()
                .unwrap_or(false)
                && !tool["annotations"]["destructiveHint"]
                    .as_bool()
                    .unwrap_or(false)
        })
        .filter_map(|tool| tool["toolId"].as_str())
        .collect::<Vec<_>>();
    let destructive_ids = catalog
        .iter()
        .filter(|tool| {
            tool["annotations"]["destructiveHint"]
                .as_bool()
                .unwrap_or(false)
        })
        .filter_map(|tool| tool["toolId"].as_str())
        .collect::<Vec<_>>();
    let families = catalog
        .iter()
        .filter_map(|tool| tool["family"].as_str())
        .filter(|family| *family != "discovery")
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|family| {
            json!({
                "id": family,
                "toolIds": catalog.iter()
                    .filter(|tool| tool["family"] == family)
                    .filter_map(|tool| tool["toolId"].as_str())
                    .collect::<Vec<_>>()
            })
        })
        .collect::<Vec<_>>();
    let plugin_tool_ids = catalog
        .iter()
        .filter(|tool| tool["family"] == "plugin")
        .filter_map(|tool| tool["toolId"].as_str())
        .collect::<Vec<_>>();
    let mut recommended_first_calls = vec![
        tool_names::HOST_LIST,
        tool_names::KERMINAL_HELP,
        tool_names::KERMINAL_RUNTIME_SNAPSHOT,
    ];
    if catalog
        .iter()
        .any(|tool| tool["toolId"] == tool_names::KERMINAL_AGENT_TARGET_CONTEXT)
    {
        recommended_first_calls.insert(0, tool_names::KERMINAL_AGENT_TARGET_CONTEXT);
    } else {
        recommended_first_calls.push(tool_names::SSH_COMMAND);
    }
    recommended_first_calls.push(tool_names::TERMINAL_CREATE);
    let external_mcp_default = "非交互 SSH 使用 ssh_command；持久、交互或本地 shell 使用 terminal_create 与明确 sessionId。";

    let kerminal_role = match services.transport_mode {
        crate::McpTransportMode::DesktopHttp => {
            "Kerminal 校验参数、提供桌面 HTTP 服务并执行运行态用例。"
        }
        crate::McpTransportMode::HeadlessStdio => {
            "Kerminal stdio 无窗口进程校验参数并执行后台运行态用例；会话、传输和端口转发归当前子进程所有并在退出时回收。"
        }
    };

    success(
        format!("Kerminal MCP 能力指南已读取：当前暴露 {exposed_count} 个 tools。"),
        json!({
            "schemaVersion": 1,
            "transport": services.transport_mode.as_str(),
            "purpose": "帮助外部 Agent 发现 Kerminal 运行态工具、配置边界与 host 审批职责。",
            "recommendedFirstCalls": recommended_first_calls,
            "sessionWorkspace": {
                "readFirst": SHARED_CONTEXT_FILES,
                "refreshTools": refresh_tools(services),
                "scopeRule": "Agent 会话具有全局运行态能力；targetBinding 只是内置 Agent 首选终端，不是访问权限边界。",
                "terminalWriteRule": "外部 MCP 默认后台执行。持久或交互式 shell 使用 terminal_create 并保存其返回的 sessionId；目标失效时报错，不替换为其他 Tab。",
                "terminalExecutionPolicy": {
                    "scope": "global",
                    "preferredTarget": "targetBinding",
                    "externalMcpDefault": external_mcp_default,
                    "visiblePtyFirst": "内置 Agent 先通过 target_context 的 nextHints 确认执行方式。设置开启时，绑定主机的命令通过 terminal_write 写入同一终端。设置关闭时，可使用后台 SSH 或显式创建后台 PTY。",
                    "otherTerminals": "读取 terminal_list 不会切换 UI Tab；指定目标失效时不回退。",
                    "headlessFallback": "创建后台 PTY 后，使用其明确 sessionId 执行 snapshot、write 和 close。",
                    "backgroundFallback": "后台失败不自动改为向可见终端写入。",
                    "uiTabInteraction": "仅用户明确要求操作可见 Tab 时才选择已确认的 sessionId。",
                    "reconnect": "断开的 UI pane 由界面操作重连，MCP 不提供重连入口。"
                }
            },
            "runtimeToolFamilies": families,
            "externalPluginTools": {
                "family": "plugin",
                "namingPattern": "plugin_<publisher>_<pluginName>_<toolName>",
                "toolCount": plugin_tool_ids.len(),
                "toolIds": plugin_tool_ids,
                "discoveryTopic": "tools",
                "operationIntent": "plugin",
                "rules": [
                    "外部插件工具由已启用插件的 contributes.mcp_tools 动态注册，仅启用插件声明的工具可调用。",
                    "无头 stdio 模式支持 Oneshot 与无界面 Sidecar 工具；依赖桌面弹窗的 ui.* 宿主回调会显式返回不可用错误而不阻塞。"
                ]
            },
            "helpTopics": ["overview", "app", "config", "tools", "operation"],
            "fileFirstConfiguration": {
                "editableFiles": editable_files(),
                "manualGuide": "kerminal-config.md",
                "manualGuideTool": tool_names::KERMINAL_HELP,
                "manualGuideArguments": {"topic":"config"},
                "validator": tool_names::KERMINAL_CONFIG_VALIDATE,
                "secretBoundary": "普通主机 TOML 只保存 vault 引用；密钥通过受管 vault 用例保存。",
                "autoRefresh": "运行时配置由应用装配层观察文件变化；修改后仍应运行 validator。"
            },
            "deliberatelyAbsentToolFamilies": ABSENT_TOOL_FAMILIES,
            "hostPolicy": {
                "approvalOwner": "MCP host 决定确认、权限、hook 与审计策略。",
                "kerminalRole": kerminal_role
            },
            "toolCounts": {"exposed": exposed_count, "write": write_ids.len(), "destructive": destructive_ids.len()},
            "writeToolIds": write_ids,
            "destructiveToolIds": destructive_ids
        }),
        catalog
            .iter()
            .map(|tool| {
                json!({
                    "type": "mcpTool",
                    "id": tool["toolId"],
                    "category": tool["category"],
                    "categoryLabel": category_label(tool["category"].as_str().unwrap_or_default()),
                    "readOnly": tool["annotations"]["readOnlyHint"],
                    "destructive": tool["annotations"]["destructiveHint"],
                    "openWorld": tool["annotations"]["openWorldHint"]
                })
            })
            .collect(),
    )
}

/// Navigation only maps existing UI entry points; region IDs and tool families are preserved,
/// so UI consolidation does not break the external discovery contract.
/// Container navigation is bound to a validated SSH host; removing the Context UI entry does
/// not affect Agent target binding, context files, or background tool calls.
/// UI capabilities and the MCP catalog are described separately, so container and tmux panels
/// are not misrepresented as callable tool families.
///
/// @author kongweiguang
fn app_guide(services: &McpServices, arguments: Map<String, Value>) -> CallToolResult {
    if let Some(error) = reject_unexpected_topic_arguments("app", &arguments) {
        return error;
    }
    let areas = vec![
        json!({
            "id": "hosts",
            "location": "left",
            "purpose": "左侧主机导航用于浏览已保存的主机与连接；SSH 工具可在后台直接调用，不要求先打开导航。",
            "toolFamilies": ["ssh", "credentials"]
        }),
        json!({
            "id": "terminal-workspace",
            "location": "center",
            "purpose": "中央工作区承载可见终端 Tab、分屏、文件编辑和完整文件工作区；后台终端和 SSH 调用不要求创建 UI Tab。",
            "toolFamilies": ["terminal"]
        }),
        json!({
            "id": "agent-and-tools",
            "location": "right",
            "purpose": "右侧提供 Agent 与文件、运维工具，按需打开；容器和 tmux 面板属于 UI 能力。通过 MCP 操作 SSH 主机上的容器、tmux 和服务器信息时使用 ssh_command。工具的顺序与内容打开位置可通过工具栏右键菜单调整。",
            "toolFamilies": ["agent-session", "sftp", "ssh", "port-forward", "discovery"]
        }),
        json!({
            "id": "bottom-tools",
            "location": "right",
            "purpose": "命令历史默认从右栏底部图标按需打开；bottom-tools 为兼容保留的区域 ID，不表示终端底部工具区。后台查询不要求打开面板。",
            "toolFamilies": ["history"]
        }),
        json!({
            "id": "configuration-workspace",
            "location": "workspace",
            "purpose": "配置工作区通过文件编辑与 validator 检查；连接凭据由主机连接界面的加密 vault 用例保存。",
            "toolFamilies": ["config"]
        }),
    ];
    let catalog = tool_catalog_entries(services);
    let tool_ids = catalog
        .iter()
        .filter_map(|tool| tool["toolId"].as_str().map(ToOwned::to_owned))
        .collect::<Vec<_>>();
    let plugin_tool_ids = catalog
        .iter()
        .filter(|tool| tool["family"] == "plugin")
        .filter_map(|tool| tool["toolId"].as_str().map(ToOwned::to_owned))
        .collect::<Vec<_>>();
    let payload = json!({
        "schemaVersion": 1,
        "purpose": "帮助外部 Agent 将 Kerminal 的工作区区域映射到对应运行态工具族。",
        "areas": areas,
        "mcpToolIds": tool_ids,
        "sessionWorkspace": {
            "readFirst": SHARED_CONTEXT_FILES,
            "refreshTools": refresh_tools(services),
            "scope": "Agent endpoint 对应一个 live Agent session；普通 Tab 切换不会更新首选目标。"
        },
        "configuration": {"guide": tool_names::KERMINAL_HELP, "guideArguments":{"topic":"config"}, "validator": tool_names::KERMINAL_CONFIG_VALIDATE, "editableFiles":editable_files()},
        "safetyBoundaries": {
            "approval": "MCP host 管理审批、权限、hook 与审计，Kerminal 不添加第二层确认。",
            "background": "外部 MCP 操作不要求先打开终端 Tab。",
            "targetBinding": "首选目标失效时显式报告，不回退到另一个目标。",
            "configuration": "settings/profile/host/snippet/workflow 使用文件编辑与 validator，不通过 MCP CRUD。",
            "secrets": "不读取 vault 文件；普通配置仅保存凭据引用。"
        },
        "externalPlugins": {
            "family": "plugin",
            "namingPattern": "plugin_<publisher>_<pluginName>_<toolName>",
            "exposedToolIds": plugin_tool_ids,
            "headlessBoundary": "kerminal-mcp stdio 与桌面 HTTP MCP 共用同一套插件启用门禁与参数 schema 校验；无头模式下弹窗类 ui.* 请求显式受控失败。"
        },
        "containerPanel": {
            "uiToolId": "containers",
            "location": "right",
            "fixedPosition": false,
            "defaultAfter": "sftp",
            "customization": "在工具栏右键菜单中调整顺序、显示状态和内容打开位置。",
            "binding": "当前活动 SSH pane 或文件 Tab 的已核实宿主",
            "hostMode": "SSH pane 管理对应宿主的容器列表；本机 pane 不提供宿主容器管理。",
            "containerMode": "容器 pane 解析创建时的 SSH 宿主，仍显示该宿主的容器工具；文件 Tab 保留真实宿主身份。",
            "unavailable": "无有效目标、目标身份不一致、本机、Telnet 或串口时显示原因，不回退到左栏选中的主机。"
        }
    });
    success(
        "Kerminal 应用导航指南已读取：返回工作区区域、运行态工具和文件化配置边界。".to_owned(),
        payload,
        Vec::new(),
    )
}

/// Return the rule body from the application's single configuration guide constant, so the
/// template and MCP docs do not diverge into two sources of truth.
fn config_guide(arguments: Map<String, Value>) -> CallToolResult {
    if let Some(error) = reject_unexpected_topic_arguments("config", &arguments) {
        return error;
    }
    success(
        format!(
            "Kerminal 配置指南已读取：返回同源的 {} 行规则正文。",
            CONFIG_GUIDE.lines().count()
        ),
        json!({
            "schemaVersion": 1,
            "guideFile": "kerminal-config.md",
            "lineCount": CONFIG_GUIDE.lines().count(),
            "purpose": "Expose the same file-backed configuration rules generated in the Kerminal workspace. This tool is read-only and does not perform config CRUD.",
            "markdown": CONFIG_GUIDE,
            "editableFiles": editable_files(),
            "protectedPaths": ["data/command.sqlite", "secrets/vault.toml", "secrets/vault-key.toml", "secrets/sync-secrets.enc", "sync/", "logs/", "cache/", "temp/"],
            "validator": tool_names::KERMINAL_CONFIG_VALIDATE,
            "secretBoundary": "Do not read or edit vault files. Store credentials through authorized encrypted-vault application tools; ordinary host configuration stores secret_ref only.",
            "mcpCrudBoundary": "Configuration is file-first. Edit supported files directly and validate; settings/profile/host/snippet/workflow CRUD tools are intentionally absent.",
            "externalPluginBoundary": "外部插件启停状态保存在 plugins/state.toml 并由插件宿主管理；MCP 不提供插件启停、安装或清单编辑工具，仅暴露已启用插件声明的 plugin_<publisher>_<name>_<tool>。",
            "deliberatelyAbsentToolFamilies": ABSENT_TOOL_FAMILIES,
            "nextActions": [
                "Read the guide before editing file-backed configuration.",
                "Run kerminal_config_validate with the narrowest matching scope after edits.",
                "Use vault application tools for credential material; never place plaintext secrets in TOML."
            ]
        }),
        vec![
            json!({"type":"configGuide","path":"kerminal-config.md","validator": tool_names::KERMINAL_CONFIG_VALIDATE}),
        ],
    )
}

/// Query the current catalog schema by filters, without describing removed tools as callable.
///
/// @author kongweiguang
fn tool_help(services: &McpServices, arguments: Map<String, Value>) -> CallToolResult {
    let args = match crate::terminal_tools::parse_args::<ToolHelpArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    let catalog = tool_catalog_entries(services);
    let requested_id = non_empty(args.tool_id);
    let requested_family = non_empty(args.family);
    let requested_query = non_empty(args.query);
    let include_schemas = args.include_schemas.unwrap_or(true);
    let (match_mode, selected) = if let Some(id) = requested_id.as_deref() {
        (
            "toolId",
            catalog
                .iter()
                .filter(|tool| tool["toolId"] == id)
                .collect::<Vec<_>>(),
        )
    } else if let Some(family) = requested_family.as_deref() {
        (
            "family",
            catalog
                .iter()
                .filter(|tool| family_matches(family, tool["family"].as_str().unwrap_or_default()))
                .collect::<Vec<_>>(),
        )
    } else if let Some(query) = requested_query.as_deref() {
        let query = query.to_lowercase();
        (
            "query",
            catalog
                .iter()
                .filter(|tool| {
                    [
                        tool["toolId"].as_str(),
                        tool["title"].as_str(),
                        tool["description"].as_str(),
                        tool["category"].as_str(),
                    ]
                    .into_iter()
                    .flatten()
                    .any(|value| value.to_lowercase().contains(&query))
                })
                .collect::<Vec<_>>(),
        )
    } else {
        (
            "default",
            catalog
                .iter()
                .filter(|tool| tool["family"] == "discovery")
                .collect::<Vec<_>>(),
        )
    };
    let matched_ids = selected
        .iter()
        .filter_map(|tool| tool["toolId"].as_str())
        .collect::<Vec<_>>();
    let tool_reference = selected
        .iter()
        .map(|tool| {
            let mut reference = (**tool).clone();
            reference["exampleArguments"] = example_arguments(&reference["inputSchema"]);
            // The SSH target condition is a union constraint; generating only schema.required
            // would omit the targets needed for an executable request.
            if reference["toolId"] == tool_names::SSH_COMMAND {
                reference["exampleArguments"]["hostId"] = json!("<saved-host-id>");
                reference["exampleArguments"]["command"] = json!("pwd");
            }
            if !include_schemas && let Some(object) = reference.as_object_mut() {
                object.remove("inputSchema");
            }
            reference
        })
        .collect::<Vec<_>>();
    let missing_ids = requested_id
        .as_deref()
        .filter(|_| selected.is_empty())
        .into_iter()
        .collect::<Vec<_>>();
    let absent = requested_id
        .as_deref()
        .or(requested_family.as_deref())
        .or(requested_query.as_deref())
        .map(matching_absent_families)
        .unwrap_or_default();
    let summary = format!(
        "Kerminal 工具帮助已读取：matchMode={match_mode}，匹配 {} 个当前工具。",
        selected.len()
    );
    success(
        summary,
        json!({
            "schemaVersion":1,
            "purpose":"Return schema-backed help for currently exposed Kerminal MCP tools without executing them.",
            "filters":{"toolId":requested_id,"family":requested_family,"query":requested_query,"includeSchemas":include_schemas},
            "matchMode":match_mode,
            "matchedToolCount":selected.len(),
            "toolReference":tool_reference,
            "availableToolIds":matched_ids,
            "missingToolIds":missing_ids,
            "absentToolMatches":absent,
            "deliberatelyAbsentToolFamilies":ABSENT_TOOL_FAMILIES,
            "fallbacks":[
                "Use kerminal_help with topic=operation when a task needs a sequence of calls.",
                "Use tools/list for the protocol-level catalog.",
                "For configuration, read kerminal_help with topic=config, edit files, then validate.",
                "For file transfer, inspect the sftp_transfer tools; server-side file commands use ssh_command.",
                "If a write result is outcome unknown because its acknowledgement was lost, inspect the affected resource before any retry."
            ],
            "safetyBoundaries":{
                "readOnly":"kerminal_help never invokes the referenced tool.",
                "hostPolicy":"The MCP host owns confirmations, permissions, hooks and audit.",
                "fileFirstConfiguration":"Configuration CRUD tools are intentionally absent.",
                "terminalExecution":"Use background tools by default; explicit sessionId selects a session, and invalid targets are never substituted.",
                "outcomeUnknown":"A lost acknowledgement after a possible write does not prove that the operation failed. Read back state before retrying.",
                "serverOperations":"Use ssh_command for server-side container, tmux and file commands; the SFTP queue accepts local and remote endpoints."
            },
            "nextActions":[
                "Check the selected tool's schema and safety annotations before calling it.",
                "When a write returns outcome unknown, read back state before retrying.",
                "Host-side approval remains the sole approval policy."
            ]
        }),
        matched_ids
            .iter()
            .map(|id| json!({"type":"mcpTool","id":id}))
            .collect(),
    )
}

/// Normalize a task intent into a sequence of usable tools; the right-side assistant queries
/// terminal routing first, avoiding treating SSH as a fixed path.
///
/// @author kongweiguang
fn operation_guide(services: &McpServices, arguments: Map<String, Value>) -> CallToolResult {
    let args = match crate::terminal_tools::parse_args::<OperationGuideArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    let requested_intent = non_empty(args.intent).unwrap_or_else(|| "overview".to_owned());
    let normalized = requested_intent
        .trim()
        .to_ascii_lowercase()
        .replace('_', "-");
    let requested = normalize_intent(&normalized);
    let mut note = (requested != normalized).then(|| {
        format!("Unsupported intent `{requested_intent}` was normalized to `{requested}`.")
    });
    let catalog = tool_catalog_entries(services);
    let calls = intent_calls(requested, &catalog);
    let mut available = calls
        .iter()
        .filter(|id| catalog.iter().any(|tool| tool["toolId"] == **id))
        .cloned()
        .collect::<Vec<_>>();
    // Fall back to overview only when the current endpoint does not expose the corresponding
    // primary tool (e.g. a global endpoint lacks session-only tools or has no enabled external
    // plugin tools).
    let mut intent = requested;
    let endpoint_scope_excludes_primary =
        requested == "session-terminal" && services.agent_scope.is_none();
    if !intent_has_primary_tool(requested, &available) {
        intent = "overview";
        note = Some(if endpoint_scope_excludes_primary {
            format!(
                "Intent `{requested_intent}` is unavailable on the global endpoint because {} is only exposed to Agent session endpoints.",
                tool_names::KERMINAL_AGENT_TARGET_CONTEXT
            )
        } else if requested == "plugin" {
            format!(
                "Intent `{requested_intent}` is unavailable on the current endpoint because no enabled external plugin exposes contributes.mcp_tools."
            )
        } else {
            format!("Intent `{requested_intent}` is unavailable on the current endpoint.")
        });
        available = intent_calls(intent, &catalog)
            .iter()
            .filter(|id| catalog.iter().any(|tool| tool["toolId"] == **id))
            .cloned()
            .collect();
    }
    let resolve_agent_route = available.iter().any(|id| id == tool_names::SSH_COMMAND)
        && catalog
            .iter()
            .any(|tool| tool["toolId"] == tool_names::KERMINAL_AGENT_TARGET_CONTEXT);
    if resolve_agent_route {
        available.insert(0, tool_names::KERMINAL_AGENT_TARGET_CONTEXT.to_owned());
    }
    let calls = intent_calls(intent, &catalog);
    let missing = calls
        .iter()
        .filter(|id| !available.contains(id))
        .cloned()
        .collect::<Vec<_>>();
    let workflow = workflow_steps(intent, &available, &catalog);
    let refs = catalog
        .iter()
        .filter(|tool| {
            let id = tool["toolId"].as_str().unwrap_or_default();
            available.iter().any(|item| item == id)
        })
        .cloned()
        .collect::<Vec<_>>();
    let server_operations = if resolve_agent_route {
        "On an Agent endpoint, follow the live target context hints. In visible mode use terminal_write for the bound host. Use ssh_command in background mode or on an explicitly requested different host."
    } else {
        "Use ssh_command for server-side container, tmux, system and file commands. Local shell tasks use terminal_create with an explicit sessionId."
    };
    success(
        format!(
            "Kerminal 操作指南已读取：intent={intent}；返回 {} 个步骤。",
            workflow.len()
        ),
        json!({
            "schemaVersion":1,
            "intent":intent,
            "requestedIntent":requested_intent,
            "goal":args.goal,
            "note":note,
            "purpose":"为运行态 MCP 调用提供顺序和关键边界；host 仍负责审批。",
            "recommendedFirstCalls":available.iter().take(2).collect::<Vec<_>>(),
            "workflow":workflow,
            "toolReference":refs,
            "requiredContextFiles":SHARED_CONTEXT_FILES,
            "fileFirstConfiguration":{"readBeforeEditing":"kerminal-config.md or kerminal_help(topic=config)","guideTool": tool_names::KERMINAL_HELP,"guideArguments":{"topic":"config"},"editableFiles":editable_files(),"validator": tool_names::KERMINAL_CONFIG_VALIDATE},
            "safetyBoundaries":{
                "hostPolicy":"The MCP host owns confirmation, approval, permissions, hooks, and audit.",
                "terminalWrite":"External MCP defaults to background. Use returned sessionId explicitly; do not substitute a stale target.",
                "outcomeUnknown":"If the acknowledgement to a write is lost, read back the destination before deciding whether to retry.",
                "serverOperations":server_operations,
                "secrets":"Never expose vault content or plaintext credentials."
            },
            "availableReferencedToolIds":available,
            "missingReferencedToolIds":missing,
            "deliberatelyAbsentToolFamilies":ABSENT_TOOL_FAMILIES,
            "stopConditions":["The explicitly selected target is unavailable.","The task requires a deliberately absent configuration CRUD tool.","A write outcome is unknown; inspect state before retrying."]
        }),
        available
            .iter()
            .map(|id| json!({"type":"mcpTool","id":id}))
            .collect(),
    )
}

/// Aggregate the actual application snapshot of sessions, Agent, and port forwards; failing
/// subsystems are marked separately with redacted diagnostics.
async fn runtime_snapshot(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if !arguments.is_empty() {
        return failure(AppError::invalid("tool arguments"));
    }
    let mut diagnostics = Vec::new();
    let terminal_sessions = match services.sessions.list(SessionFilter::default()).await {
        Ok(sessions) if !cancellation.is_cancelled() => sessions,
        Ok(_) => return failure(AppError::cancelled("Runtime snapshot was cancelled")),
        Err(_) => {
            diagnostics.push(json!({"source": tool_names::TERMINAL_LIST,"code":"terminalSessionsUnavailable","status":"degraded","severity":"warning"}));
            Vec::new()
        }
    };
    let mut terminal_summaries = Vec::with_capacity(terminal_sessions.len());
    for session in &terminal_sessions {
        if cancellation.is_cancelled() {
            return failure(AppError::cancelled("Runtime snapshot was cancelled"));
        }
        terminal_summaries.push(session_summary(services, session).await);
    }
    let agent_sessions = if let Some(agents) = services.agents.as_deref() {
        match agents.list(cancellation.child_token()).await {
            Ok(sessions) => sessions.iter().map(|view| json!({
                "agentSessionId":view.session.agent_session_id.as_str(),
                "provider":view.session.agent_id.as_str(),
                "status":agent_status(view.session.status),
                "terminalStatus":view.terminal.as_ref().map(|session| session_status(session))
            })).collect::<Vec<_>>(),
            Err(_) => {
                diagnostics.push(json!({"source":"agent.sessions","code":"agentSessionsUnavailable","status":"degraded","severity":"warning"}));
                Vec::new()
            }
        }
    } else if services.transport_mode == crate::McpTransportMode::HeadlessStdio {
        // The headless stdio runtime does not wire desktop built-in Agent sessions; this is an
        // expected boundary, not a degraded anomaly.
        Vec::new()
    } else {
        diagnostics.push(json!({"source":"agent.sessions","code":"agentCapabilityUnavailable","status":"degraded","severity":"warning"}));
        Vec::new()
    };
    let forwards = if let Some(operations) = services.operations.as_ref() {
        operations
            .port_forwards
            .list()
            .await
            .into_iter()
            .map(|item| {
                json!({
                    "id": item.forward.id,
                    "status": format!("{:?}", item.forward.state).to_ascii_lowercase(),
                    "failureCode": item.failure_code.map(|code| code.as_str())
                })
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let host_count = if let Some(hosts) = services.host_management.as_ref() {
        match hosts.list_hosts().await {
            Ok(items) => Some(items.len()),
            Err(_) => {
                diagnostics.push(json!({"source": tool_names::HOST_LIST,"code":"hostsUnavailable","status":"degraded","severity":"warning"}));
                None
            }
        }
    } else {
        None
    };
    let families = tool_catalog_entries(services);
    let external_plugin_tools = families
        .iter()
        .filter(|tool| tool["family"] == "plugin")
        .filter_map(|tool| tool["toolId"].as_str())
        .collect::<Vec<_>>();
    let data = json!({
        "schemaVersion":1,
        "runtime":{
            "transport":services.transport_mode.as_str(),
            "hostCount":host_count,
            "terminalSessionCount":terminal_sessions.len(),
            "agentSessionCount":agent_sessions.len(),
            "portForwardCount":forwards.len(),
            "externalPluginToolCount":external_plugin_tools.len()
        },
        "terminalSessions":terminal_summaries,
        "agentSessions":agent_sessions,
        "portForwards":forwards,
        "externalPluginTools":external_plugin_tools,
        "toolFamilies":families.iter()
            .filter_map(|tool| tool["family"].as_str())
            .collect::<BTreeSet<_>>(),
        "diagnostics":diagnostics
    });
    success(
        "Kerminal 运行态快照已读取；所有 session 状态来自实际 application services。".to_owned(),
        data,
        Vec::new(),
    )
}

/// A normal endpoint does not recommend session-only tools, so help does not again guide
/// clients to a hidden entry.
///
/// @author kongweiguang
fn refresh_tools(services: &McpServices) -> Vec<&'static str> {
    if services.agent_scope.is_some() {
        vec![tool_names::KERMINAL_AGENT_TARGET_CONTEXT]
    } else {
        vec![tool_names::TERMINAL_LIST, tool_names::TERMINAL_SNAPSHOT]
    }
}

/// Return a unified path for each open configuration file category; discovery tools must not
/// create new configuration read/write channels.
fn editable_files() -> &'static [&'static str] {
    EDITABLE_CONFIG_FILES
}

/// Generate non-executable placeholder arguments for schema-required fields, so the help tool
/// does not treat examples as real targets.
fn example_arguments(schema: &Value) -> Value {
    let mut example = Map::new();
    if let Some(required) = schema["required"].as_array() {
        for field in required.iter().filter_map(Value::as_str) {
            if let Some(field_schema) = schema["properties"].get(field) {
                example.insert(field.to_owned(), example_value(field, field_schema));
            }
        }
    }
    Value::Object(example)
}

/// Fill hint values by JSON Schema type without leaking data; sensitive fields always use a placeholder.
fn example_value(name: &str, schema: &Value) -> Value {
    if is_sensitive_field(name) {
        return Value::String("<redacted>".to_owned());
    }
    if let Some(values) = schema["enum"].as_array() {
        return values.first().cloned().unwrap_or(Value::Null);
    }
    match schema["type"].as_str() {
        Some("string") => Value::String(format!("<{}>", name)),
        Some("integer") | Some("number") => json!(1),
        Some("boolean") => Value::Bool(false),
        Some("array") => Value::Array(Vec::new()),
        Some("object") => json!({}),
        _ => Value::Null,
    }
}

/// Recognize credential fields so the schema generator does not mistake sensitive information
/// for an ordinary input example.
fn is_sensitive_field(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "password",
        "secret",
        "token",
        "privatekey",
        "passphrase",
        "plaintext",
    ]
    .iter()
    .any(|marker| name.contains(marker))
}

/// Consolidate family aliases, intent normalization, and static tool chains into declarative
/// tables, avoiding drift from separate `match` sites.
const FAMILY_ALIASES: &[(&str, &str)] = &[
    ("guide", "discovery"),
    ("guides", "discovery"),
    ("host", "hosts"),
    ("hosts", "hosts"),
    ("agent", "agent-session"),
    ("session", "agent-session"),
    ("ssh-command", "ssh"),
    ("port", "port-forward"),
    ("port-forwarding", "port-forward"),
    ("credential", "credentials"),
    ("vault", "credentials"),
    ("secret", "credentials"),
    ("plugin", "plugin"),
    ("plugins", "plugin"),
    ("external-plugin", "plugin"),
    ("external-plugins", "plugin"),
    ("plugin-tools", "plugin"),
];

const INTENT_TOOL_CHAINS: &[(&str, &[&str])] = &[
    (
        "terminal",
        &[
            tool_names::TERMINAL_CREATE,
            tool_names::TERMINAL_SNAPSHOT,
            tool_names::TERMINAL_WRITE,
            tool_names::TERMINAL_CLOSE,
        ],
    ),
    (
        "session-terminal",
        &[
            tool_names::KERMINAL_AGENT_TARGET_CONTEXT,
            tool_names::TERMINAL_SNAPSHOT,
        ],
    ),
    (
        "ssh-command",
        &[tool_names::HOST_LIST, tool_names::SSH_COMMAND],
    ),
    (
        "sftp",
        &[
            tool_names::HOST_LIST,
            tool_names::SFTP_LIST,
            tool_names::SFTP_TRANSFER_ENQUEUE,
            tool_names::SFTP_TRANSFER_LIST,
            tool_names::SFTP_TRANSFER_RETRY,
            tool_names::SFTP_TRANSFER_CANCEL,
        ],
    ),
    ("tmux", &[tool_names::HOST_LIST, tool_names::SSH_COMMAND]),
    (
        "container",
        &[tool_names::HOST_LIST, tool_names::SSH_COMMAND],
    ),
    (
        "port-forward",
        &[
            tool_names::HOST_LIST,
            tool_names::PORT_FORWARD_LIST,
            tool_names::PORT_FORWARD_CREATE,
            tool_names::PORT_FORWARD_CLOSE,
        ],
    ),
    (
        "server-info",
        &[tool_names::HOST_LIST, tool_names::SSH_COMMAND],
    ),
    ("history", &[tool_names::HISTORY_SEARCH]),
    (
        "config",
        &[
            tool_names::KERMINAL_HELP,
            tool_names::KERMINAL_CONFIG_VALIDATE,
        ],
    ),
    (
        "credentials",
        &[
            tool_names::KERMINAL_HELP,
            tool_names::KERMINAL_HOST_UPSERT_WITH_CREDENTIAL,
            tool_names::KERMINAL_VAULT_ENCRYPT_SECRET,
        ],
    ),
    ("diagnostics", &[tool_names::KERMINAL_RUNTIME_SNAPSHOT]),
];

const CATEGORY_LABELS: &[(&str, &str)] = &[
    ("diagnostics", "诊断与发现"),
    ("history", "命令历史"),
    ("plugin", "外部插件工具"),
    ("portForward", "端口转发"),
    ("sftp", "文件传输"),
    ("ssh", "SSH 命令"),
    ("terminal", "终端"),
];

/// Match help family aliases that are still supported, always returning results in current
/// catalog order.
///
/// @author kongweiguang
fn family_matches(requested: &str, family: &str) -> bool {
    let requested = requested.trim().to_ascii_lowercase().replace('_', "-");
    let canonical =
        crate::helpers::lookup_wire_enum(FAMILY_ALIASES, &requested).unwrap_or(requested.as_str());
    canonical == family
}

/// Normalize the user filter and removed family names uniformly, so dot, underscore, or hyphen
/// differences do not hide absent capabilities.
///
/// Filter out separator-only input, so `.` / `_` normalized to `-` does not falsely match all
/// absent families.
///
/// @author kongweiguang
fn matching_absent_families(filter: &str) -> Vec<&'static str> {
    let normalized = filter.trim().to_ascii_lowercase().replace(['_', '.'], "-");
    if normalized.trim_matches('-').is_empty() {
        return Vec::new();
    }
    ABSENT_TOOL_FAMILIES
        .iter()
        .copied()
        .filter(|family| {
            let family = family.to_ascii_lowercase().replace(['_', '.'], "-");
            let prefix = family.trim_end_matches('*').trim_end_matches('-');
            normalized.contains(prefix) || family.contains(&normalized)
        })
        .collect()
}

/// Normalize a supported intent; unsupported values fall back to overview while the response
/// keeps the original value and note.
///
/// @author kongweiguang
fn normalize_intent(intent: &str) -> &'static str {
    if matches!(
        intent,
        "plugin" | "plugins" | "external-plugin" | "external-plugins"
    ) {
        return "plugin";
    }
    INTENT_TOOL_CHAINS
        .iter()
        .find_map(|(name, _)| (*name == intent).then_some(*name))
        .unwrap_or("overview")
}

/// Provide a set of real catalog ids per intent; external plugin tools are aggregated
/// dynamically from the currently enabled catalog.
///
/// @author kongweiguang
fn intent_calls(intent: &str, catalog: &[Value]) -> Vec<String> {
    if intent == "plugin" {
        return catalog
            .iter()
            .filter(|tool| tool["family"] == "plugin")
            .filter_map(|tool| tool["toolId"].as_str().map(ToOwned::to_owned))
            .collect();
    }
    INTENT_TOOL_CHAINS
        .iter()
        .find_map(|(name, ids)| (*name == intent).then_some(*ids))
        .unwrap_or(&[
            tool_names::KERMINAL_HELP,
            tool_names::KERMINAL_RUNTIME_SNAPSHOT,
        ])
        .iter()
        .copied()
        .map(ToOwned::to_owned)
        .collect()
}

/// Generate concise workflow steps for a tool sequence, without pretending a success path
/// exists when real usable tools are missing.
fn workflow_steps(intent: &str, tool_ids: &[String], catalog: &[Value]) -> Vec<Value> {
    tool_ids.iter().enumerate().map(|(index, tool_id)| json!({
        "id":format!("step-{}", index + 1),
        "toolId":tool_id,
        "description":step_description(intent, tool_id),
        "requiredArguments":required_arguments(tool_id, catalog),
        "safety":"Use only the explicitly selected target. If a write outcome is unknown, inspect state before retrying."
    })).collect()
}

/// Provide only fixed step descriptions; right-side routing is decided by live hints, so free
/// text does not interfere with target selection.
///
/// @author kongweiguang
fn step_description(intent: &str, tool_id: &str) -> &'static str {
    if tool_id.starts_with(crate::plugin_tools::PLUGIN_TOOL_PREFIX) {
        return "调用已启用外部插件声明的 `plugin_<publisher>_<name>_<tool>` 工具，确保参数满足其 inputSchema 并检查返回状态。";
    }
    match tool_id {
        tool_names::HOST_LIST => "只读列出已保存的主机与分组，获取精确 hostId（不包含密钥）。",
        tool_names::SFTP_LIST => "只读列出一层远端 SFTP 目录内容，确认路径后再传输。",
        tool_names::TERMINAL_CREATE => "创建一个无需 UI Tab 的后台终端并记录返回 sessionId。",
        tool_names::TERMINAL_WRITE => "只向显式 sessionId 写入已授权的终端输入。",
        tool_names::TERMINAL_SNAPSHOT => "读取已选 session 的有界文本快照。",
        tool_names::TERMINAL_CLOSE => "完成任务后关闭同一 sessionId 创建的后台终端。",
        tool_names::KERMINAL_AGENT_TARGET_CONTEXT => "核对绑定目标并按 nextHints 选择执行路径。",
        tool_names::SSH_COMMAND if intent == "container" => {
            "通过保存的 SSH 目标执行容器运行时命令；文件写入结果未知时先回读。"
        }
        tool_names::SSH_COMMAND if intent == "tmux" => "通过保存的 SSH 目标执行 tmux 命令。",
        tool_names::SSH_COMMAND if intent == "server-info" => {
            "通过保存的 SSH 目标执行服务器信息查询命令。"
        }
        tool_names::SSH_COMMAND => "通过保存的 SSH 目标执行一次非交互命令。",
        tool_names::SFTP_TRANSFER_ENQUEUE => "提交传输任务；请求受理不代表文件已传输完成。",
        tool_names::SFTP_TRANSFER_LIST => {
            "按 transferId 查询直到终态；failureKind=commitUnknown 时先检查目标，不要自动重试。"
        }
        tool_names::SFTP_TRANSFER_RETRY => {
            "仅在查询明确返回 retryable=true 时重试，并继续查询返回的后继 transferId。"
        }
        tool_names::SFTP_TRANSFER_CANCEL => {
            "取消请求受理不代表任务已停止；继续查询同一 transferId 直到终态。"
        }
        tool_names::KERMINAL_CONFIG_VALIDATE => "检查文件化配置并处理返回的错误或警告。",
        tool_names::HISTORY_SEARCH => "只读查询与当前任务相关的历史命令。",
        _ if intent == "overview" => "先确认当前运行态和工具能力，再继续具体操作。",
        _ => "调用对应的只读或运行态工具，并核对目标与返回状态。",
    }
}

/// Read required fields from the same catalog snapshot of this request, so workflows and help
/// use the same exposed set.
fn required_arguments(tool_id: &str, catalog: &[Value]) -> Vec<String> {
    catalog
        .iter()
        .find(|tool| tool["toolId"] == tool_id)
        .and_then(|tool| tool["inputSchema"]["required"].as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Generate readable category names for each application domain, preserving the catalog's
/// original category field.
///
/// @author kongweiguang
fn category_label(category: &str) -> &'static str {
    crate::helpers::lookup_wire_enum(CATEGORY_LABELS, category).unwrap_or("运行态工具")
}

/// Drop empty-string query terms; priority is fixed by the toolHelp handler as toolId, family,
/// then query.
fn non_empty(value: Option<String>) -> Option<String> {
    crate::helpers::trimmed_owned(value)
}

/// Return the Agent lifecycle enum through MCP wire fields, avoiding direct domain state
/// serialization.
fn agent_status(status: kerminal_core::model::agents::AgentSessionStatus) -> &'static str {
    crate::helpers::agent_status_wire(status)
}

/// Return the terminal lifecycle through MCP wire fields, without exposing PTY runtime
/// internals.
fn session_status(session: &SessionInfo) -> &'static str {
    crate::helpers::session_lifecycle_wire(session.lifecycle)
}
