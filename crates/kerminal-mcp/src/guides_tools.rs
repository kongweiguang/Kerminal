//! MCP 自发现、配置与任务导航工具的只读实现。
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use kerminal_application::{AppError, preferences::CONFIG_GUIDE, sessions::SessionFilter};
use kerminal_domain::sessions::SessionInfo;
use rmcp::model::CallToolResult;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    McpServices,
    protocol::{tool_catalog_entries, tool_names},
    terminal_tools::{failure, session_summary, success},
};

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

/// 按固定 catalog 分派只读发现用例；业务状态只从已装配的 application service 获取。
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

/// 一个只读入口按主题返回已有帮助；参数仍由对应主题 DTO 严格校验，不能触发执行。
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

/// 意图的主工具至少有一个仍可用时才返回工作流；仅剩核心辅助工具时
/// 回到 overview，避免用空壳步骤冒充请求的能力仍存在。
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

/// 对仅接受无附加参数的帮助主题给出明确错误提示，避免跨主题混传参数时只报笼统错误。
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
    Some(CallToolResult::structured_error(json!({
        "summary": message,
        "error": message,
        "data": { "topic": topic, "unexpectedArguments": keys },
        "entities": [],
        "errorKind": "invalid",
        "recoverable": true,
        "nextHints": [hint]
    })))
}

/// 概览从当前 endpoint 的目录选择首呼，右栏助手先读取绑定，外部调用方保留独立执行入口。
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
                "readFirst": ["AGENTS.md", "CLAUDE.md", "context/mcp-endpoint.json",
                    "context/target-binding.json", "context/terminal-snapshot.json", "kerminal-config.md"],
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

/// 导航只映射现有 UI 入口；保留区域 ID 与工具族，避免界面收敛破坏外部发现契约。
/// 容器导航绑定经过校验的 SSH 宿主；Context UI 入口移除不影响 Agent 目标绑定、context 文件或后台工具调用。
/// UI 能力与 MCP 目录分别描述，避免把容器和 tmux 面板误写成可调用工具族。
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
            "readFirst": ["AGENTS.md", "CLAUDE.md", "context/mcp-endpoint.json", "context/target-binding.json", "context/terminal-snapshot.json", "kerminal-config.md"],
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

/// 从 application 唯一配置指南常量返回规则正文，避免模板和 MCP 文档产生两份事实源。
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

/// 根据筛选条件查询当前目录的 schema，不将已移除工具描述为可调用。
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
            // SSH 的目标条件是联合约束；仅生成 schema.required 会遗漏可执行请求必需的目标。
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

/// 将任务意图归一成可用工具序列，右栏助手先查询终端路由，避免把 SSH 当作固定路径。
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
    // 仅当当前 endpoint 未暴露对应主工具（如全局 endpoint 缺少会话专用工具或无已启用外部插件工具）时回落到 overview。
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
            "requiredContextFiles":["AGENTS.md","CLAUDE.md","context/mcp-endpoint.json","context/target-binding.json","context/terminal-snapshot.json","kerminal-config.md"],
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

/// 汇总 session 与 Agent / port forward 的实际应用快照；失败子系统用脱敏诊断单独标出。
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
        // 无窗口 stdio 运行时不装配桌面内置 Agent 会话，属于预期边界而非降级异常。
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

/// 普通 endpoint 不推荐会话专用工具，避免帮助再次引导客户端调用隐藏入口。
///
/// @author kongweiguang
fn refresh_tools(services: &McpServices) -> Vec<&'static str> {
    if services.agent_scope.is_some() {
        vec![tool_names::KERMINAL_AGENT_TARGET_CONTEXT]
    } else {
        vec![tool_names::TERMINAL_LIST, tool_names::TERMINAL_SNAPSHOT]
    }
}

/// 为每个开放的配置文件类别返回统一路径，禁止 discovery 工具创造新的配置读写通道。
fn editable_files() -> [&'static str; 6] {
    [
        "settings.toml",
        "profiles/*.toml",
        "hosts/groups.toml",
        "hosts/*.toml",
        "snippets/*.toml",
        "workflows/*.toml",
    ]
}

/// 给 schema 中的必填字段生成非可执行占位参数，避免帮助工具把示例误当真实目标。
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

/// 根据 JSON Schema 类型填入不会泄露数据的提示值，敏感字段永远使用占位符。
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

/// 识别凭据字段，防止从 schema 生成器把敏感信息误当作普通输入示例。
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

/// 匹配仍受支持的帮助族别名，且始终按当前 catalog 顺序返回结果。
///
/// @author kongweiguang
fn family_matches(requested: &str, family: &str) -> bool {
    let requested = requested.trim().to_ascii_lowercase().replace('_', "-");
    match requested.as_str() {
        "guide" | "guides" => family == "discovery",
        "host" | "hosts" => family == "hosts",
        "agent" | "session" => family == "agent-session",
        "ssh-command" => family == "ssh",
        "port" | "port-forwarding" => family == "port-forward",
        "credential" | "vault" | "secret" => family == "credentials",
        "plugin" | "plugins" | "external-plugin" | "external-plugins" | "plugin-tools" => {
            family == "plugin"
        }
        _ => requested == family,
    }
}

/// 将用户筛选与已移除族名统一归一化，避免点号、下划线或连字符差异掩盖缺席能力。
///
/// 过滤掉纯分隔符输入，避免 `.` / `_` 归一化为 `-` 后误命中全部缺席族。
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

/// 归一化已支持的 intent；不支持的值回落到 overview 并在响应中保留原值和 note。
///
/// @author kongweiguang
fn normalize_intent(intent: &str) -> &'static str {
    match intent {
        "terminal" => "terminal",
        "session-terminal" => "session-terminal",
        "ssh-command" => "ssh-command",
        "sftp" => "sftp",
        "tmux" => "tmux",
        "container" => "container",
        "port-forward" => "port-forward",
        "server-info" => "server-info",
        "history" => "history",
        "config" => "config",
        "credentials" => "credentials",
        "diagnostics" => "diagnostics",
        "plugin" | "plugins" | "external-plugin" | "external-plugins" => "plugin",
        _ => "overview",
    }
}

/// 按 intent 提供一组真实 catalog ids；外部插件工具按当前启用目录动态聚合。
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
    let static_ids: Vec<&'static str> = match intent {
        "terminal" => vec![
            tool_names::TERMINAL_CREATE,
            tool_names::TERMINAL_SNAPSHOT,
            tool_names::TERMINAL_WRITE,
            tool_names::TERMINAL_CLOSE,
        ],
        "session-terminal" => vec![
            tool_names::KERMINAL_AGENT_TARGET_CONTEXT,
            tool_names::TERMINAL_SNAPSHOT,
        ],
        "ssh-command" => vec![tool_names::HOST_LIST, tool_names::SSH_COMMAND],
        "sftp" => vec![
            tool_names::HOST_LIST,
            tool_names::SFTP_LIST,
            tool_names::SFTP_TRANSFER_ENQUEUE,
            tool_names::SFTP_TRANSFER_LIST,
            tool_names::SFTP_TRANSFER_RETRY,
            tool_names::SFTP_TRANSFER_CANCEL,
        ],
        "tmux" | "container" | "server-info" => {
            vec![tool_names::HOST_LIST, tool_names::SSH_COMMAND]
        }
        "port-forward" => vec![
            tool_names::HOST_LIST,
            tool_names::PORT_FORWARD_LIST,
            tool_names::PORT_FORWARD_CREATE,
            tool_names::PORT_FORWARD_CLOSE,
        ],
        "history" => vec![tool_names::HISTORY_SEARCH],
        "config" => vec![
            tool_names::KERMINAL_HELP,
            tool_names::KERMINAL_CONFIG_VALIDATE,
        ],
        "credentials" => vec![
            tool_names::KERMINAL_HELP,
            tool_names::KERMINAL_HOST_UPSERT_WITH_CREDENTIAL,
            tool_names::KERMINAL_VAULT_ENCRYPT_SECRET,
        ],
        "diagnostics" => vec![tool_names::KERMINAL_RUNTIME_SNAPSHOT],
        _ => vec![
            tool_names::KERMINAL_HELP,
            tool_names::KERMINAL_RUNTIME_SNAPSHOT,
        ],
    };
    static_ids.into_iter().map(ToOwned::to_owned).collect()
}

/// 为工具序列生成简洁工作步骤，并在缺少真实可用工具时不伪称成功路径存在。
fn workflow_steps(intent: &str, tool_ids: &[String], catalog: &[Value]) -> Vec<Value> {
    tool_ids.iter().enumerate().map(|(index, tool_id)| json!({
        "id":format!("step-{}", index + 1),
        "toolId":tool_id,
        "description":step_description(intent, tool_id),
        "requiredArguments":required_arguments(tool_id, catalog),
        "safety":"Use only the explicitly selected target. If a write outcome is unknown, inspect state before retrying."
    })).collect()
}

/// 只提供固定步骤说明，右栏路由由 live 提示决定，避免自由文本干预目标选择。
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

/// 从本次请求的同一目录快照读取必填项，避免流程与帮助使用不同的暴露集合。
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

/// 生成各类应用领域可读类别名，保留 catalog 的原始 category 字段。
///
/// @author kongweiguang
fn category_label(category: &str) -> &'static str {
    match category {
        "diagnostics" => "诊断与发现",
        "history" => "命令历史",
        "plugin" => "外部插件工具",
        "portForward" => "端口转发",
        "sftp" => "文件传输",
        "ssh" => "SSH 命令",
        "terminal" => "终端",
        _ => "运行态工具",
    }
}

/// 去掉空字符串查询项；优先级由 toolHelp handler 固定为 toolId、family、query。
fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// 以 MCP wire 字段返回 Agent 生命周期枚举，避免领域状态直接序列化。
fn agent_status(status: kerminal_domain::agents::AgentSessionStatus) -> &'static str {
    match status {
        kerminal_domain::agents::AgentSessionStatus::Active => "active",
        kerminal_domain::agents::AgentSessionStatus::Archived => "archived",
        kerminal_domain::agents::AgentSessionStatus::Stale => "stale",
    }
}

/// 以 MCP wire 字段返回 terminal lifecycle，不暴露 PTY runtime 内部细节。
fn session_status(session: &SessionInfo) -> &'static str {
    use kerminal_domain::sessions::SessionLifecycle;
    match session.lifecycle {
        SessionLifecycle::Starting => "starting",
        SessionLifecycle::Running => "running",
        SessionLifecycle::Closing => "closing",
        SessionLifecycle::Exited => "exited",
        SessionLifecycle::Closed => "closed",
        SessionLifecycle::Failed => "failed",
    }
}
