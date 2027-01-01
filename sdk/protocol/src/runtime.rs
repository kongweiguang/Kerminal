//! Bidirectional message shapes and host method support list for Kerminal Plugin RPC v1.
//! @author kongweiguang

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ProtocolError, invalid};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_RPC_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_PENDING_REQUESTS: usize = 64;
pub const MAX_STATE_BYTES: usize = 1024 * 1024;
pub const MAX_VIEW_STATE_BYTES: usize = 256 * 1024;
pub const MAX_VIEW_PATCH_BYTES: usize = 1024 * 1024;
/// The standard JSON-RPC method name for the host to call a plugin MCP tool.
pub const PLUGIN_METHOD_MCP_CALL: &str = "mcp.call";
/// Structural validation limits for `HostOpenResult::Terminal`, preventing unbounded arguments and
/// environment variable injection.
pub const MAX_TERMINAL_OPEN_ARGS: usize = 128;
pub const MAX_TERMINAL_OPEN_ARG_BYTES: usize = 8192;
pub const MAX_TERMINAL_OPEN_PROGRAM_BYTES: usize = 1024;
pub const MAX_TERMINAL_OPEN_CWD_BYTES: usize = 4096;
pub const MAX_TERMINAL_OPEN_ENV_ENTRIES: usize = 64;
pub const MAX_TERMINAL_OPEN_ENV_KEY_BYTES: usize = 256;
pub const MAX_TERMINAL_OPEN_ENV_VALUE_BYTES: usize = 8192;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum RpcMessage {
    Request(RpcRequest),
    Notification(RpcNotification),
    Response(RpcResponse),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RpcPeer {
    Host,
    Plugin,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RpcRequest {
    pub jsonrpc: String,
    pub id: String,
    pub method: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_params"
    )]
    pub params: Option<Value>,
}

impl RpcRequest {
    /// The request ID is explicitly named by the initiator; counters of bidirectional RPC must not
    /// overwrite each other.
    pub fn new(id: impl Into<String>, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id: id.into(),
            method: method.into(),
            params: Some(params),
        }
    }

    /// Validate only the envelope and direction; the host that receives the message validates
    /// instance, generation, and arguments.
    pub fn validate(&self, peer: RpcPeer) -> Result<(), ProtocolError> {
        validate_header(&self.jsonrpc, &self.method, self.params.as_ref())?;
        let prefix = match peer {
            RpcPeer::Host => "h:",
            RpcPeer::Plugin => "p:",
        };
        if !self.id.starts_with(prefix)
            || self.id.len() <= prefix.len()
            || self.id.len() > 128
            || self.id.chars().any(char::is_control)
        {
            return Err(invalid("rpc.id", "请求 ID 与发起方不匹配"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RpcNotification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_params"
    )]
    pub params: Option<Value>,
}

impl RpcNotification {
    /// Notifications have no ID and never accidentally consume request quota or count as replies.
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            method: method.into(),
            params: Some(params),
        }
    }

    /// Protocol-reserved $/ methods are likewise allowed through the envelope check.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        validate_header(&self.jsonrpc, &self.method, self.params.as_ref())
    }
}

/// Preserve explicit null so envelope validation distinguishes invalid parameters from omitted ones.
fn present_params<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// JSON-RPC parameters accept only objects or arrays; concrete methods still validate their
/// corresponding parameter structure.
fn validate_header(
    version: &str,
    method: &str,
    params: Option<&Value>,
) -> Result<(), ProtocolError> {
    if version != "2.0"
        || method.is_empty()
        || method.len() > 128
        || method.chars().any(char::is_control)
        || params.is_some_and(|value| !value.is_object() && !value.is_array())
    {
        return Err(invalid("rpc", "无效的 JSON-RPC 信封"));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RpcResponse {
    pub jsonrpc: String,
    #[serde(deserialize_with = "present_response_id")]
    pub id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_result"
    )]
    pub result: Option<Value>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_error"
    )]
    pub error: Option<RpcError>,
}

/// A response must explicitly include id, even as null when the request cannot be identified.
fn present_response_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)
}

/// null is a valid success result and must not be merged with a missing result.
fn present_result<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// An explicit null is not a valid error object and must not be treated as a missing field.
fn present_error<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<RpcError>, D::Error> {
    RpcError::deserialize(deserializer).map(Some)
}

impl RpcResponse {
    /// A reply must have exactly one outcome; only an error reply may use an empty ID when the
    /// request cannot be identified.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.jsonrpc != "2.0"
            || self.result.is_some() == self.error.is_some()
            || self.id.as_ref().is_some_and(|id| {
                id.len() < 3
                    || id.len() > 128
                    || id.chars().any(char::is_control)
                    || !(id.starts_with("h:") || id.starts_with("p:"))
            })
            || (self.id.is_none() && self.error.is_none())
        {
            return Err(invalid("rpc.response", "无效的 JSON-RPC 回复"));
        }
        Ok(())
    }
}

pub mod error_code {
    pub const PARSE_ERROR: i32 = -32700;
    pub const INVALID_REQUEST: i32 = -32600;
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL_ERROR: i32 = -32603;
    pub const PERMISSION_DENIED: i32 = -32001;
    pub const CANCELLED: i32 = -32002;
    pub const OVERLOADED: i32 = -32003;
    pub const STALE: i32 = -32004;
    pub const TIMEOUT: i32 = -32005;
    pub const PLUGIN_BUSINESS_MIN: i32 = -32199;
    pub const PLUGIN_BUSINESS_MAX: i32 = -32100;
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginIdentity {
    pub id: String,
    pub version: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InitializeParams {
    pub protocol: u32,
    pub host_api: String,
    pub plugin: PluginIdentity,
    pub locale: String,
    pub theme: String,
    pub data_dir: String,
    pub generation: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InitializeResult {
    pub protocol: u32,
    pub plugin: PluginIdentity,
}

impl InitializeResult {
    /// The process must prove it corresponds to this manifest; an old process cannot reuse identity
    /// across a restart.
    pub fn validate_for(&self, request: &InitializeParams) -> Result<(), ProtocolError> {
        if self.protocol != PROTOCOL_VERSION
            || self.protocol != request.protocol
            || self.plugin != request.plugin
        {
            return Err(invalid("initialize", "插件协议或身份不匹配"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewOpenParams {
    pub view: String,
    pub instance: String,
    pub scope: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewOpenResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewVisibilityParams {
    pub instance: String,
    pub visible: bool,
    pub focused: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewActionParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<String>,
    pub instance: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_key: Option<String>,
    pub data: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewActionResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toast: Option<Value>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewFetchParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<String>,
    pub instance: String,
    pub node: String,
    pub range: [u64; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<ViewFetchSort>,
}

/// Table sorting passes only the column key and direction; host and plugin use the same wire type.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewFetchSort {
    pub column: String,
    pub direction: ViewSortDirection,
}

/// Explicit direction enum, avoiding the host and plugin interpreting different strings inconsistently.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ViewSortDirection {
    Asc,
    Desc,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewFetchResult {
    pub total: u64,
    pub rows: Vec<Value>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewInstanceParams {
    pub instance: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewStateResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewUpdateParams {
    pub instance: String,
    pub patch: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandRunParams {
    pub command: String,
    pub context: CommandContext,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostOperationParams {
    pub host_type: String,
    pub config: Value,
    pub secrets: Value,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostTestResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Fixed type marker of the terminal open payload, strictly distinguishing it from the legacy
/// content-tab result in union deserialization.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum HostOpenTerminalKind {
    Terminal,
}

/// Result when a plugin's `host.open` opens a native content tab.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostOpenTabResult {
    pub tab: String,
    pub state: Value,
}

/// Result when a plugin's `host.open` requests the host to launch a controlled local terminal; it
/// must not carry any plaintext credential.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostOpenTerminalResult {
    pub kind: HostOpenTerminalKind,
    pub program: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

impl HostOpenTerminalResult {
    /// Structurally validate the terminal launch payload: limit length and control characters,
    /// require an absolute working directory, and forbid injection-like environment variables and
    /// plaintext credentials.
    ///
    /// @author kongweiguang
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.program.trim().is_empty()
            || self.program.len() > MAX_TERMINAL_OPEN_PROGRAM_BYTES
            || self.program.chars().any(char::is_control)
        {
            return Err(invalid("host_open.program", "终端程序名无效"));
        }
        if self.args.len() > MAX_TERMINAL_OPEN_ARGS {
            return Err(invalid("host_open.args", "终端启动参数数量超限"));
        }
        for arg in &self.args {
            if arg.len() > MAX_TERMINAL_OPEN_ARG_BYTES
                || arg.chars().any(char::is_control)
                || contains_inline_secret_material(arg)
            {
                return Err(invalid("host_open.args", "终端启动参数无效或包含敏感材料"));
            }
        }
        if let Some(cwd) = &self.cwd
            && (cwd.trim().is_empty()
                || cwd.len() > MAX_TERMINAL_OPEN_CWD_BYTES
                || cwd.chars().any(char::is_control)
                || cwd.split(['/', '\\']).any(|segment| segment == "..")
                || !is_absolute_cwd(cwd))
        {
            return Err(invalid("host_open.cwd", "终端工作目录必须是安全绝对路径"));
        }
        if self.env.len() > MAX_TERMINAL_OPEN_ENV_ENTRIES {
            return Err(invalid("host_open.env", "终端环境变量数量超限"));
        }
        for (key, value) in &self.env {
            if key.is_empty()
                || key.len() > MAX_TERMINAL_OPEN_ENV_KEY_BYTES
                || !key
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic() && byte != b'=')
                || is_forbidden_terminal_env_key(key)
            {
                return Err(invalid("host_open.env", "终端环境变量名无效或受限"));
            }
            if value.len() > MAX_TERMINAL_OPEN_ENV_VALUE_BYTES
                || value.chars().any(char::is_control)
                || contains_inline_secret_material(value)
            {
                return Err(invalid("host_open.env", "终端环境变量值无效或包含敏感材料"));
            }
        }
        Ok(())
    }
}

/// Cross-platform absolute working directory check at the protocol layer (supports POSIX `/` paths,
/// Windows drive paths, and UNC paths).
///
/// @author kongweiguang
fn is_absolute_cwd(path: &str) -> bool {
    if path.starts_with('/') {
        return true;
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return true;
    }
    path.starts_with("\\\\") && path.len() > 2
}

/// Prevent hijacking dynamic libraries/interpreters through injection-like environment variables, or
/// smuggling plaintext credentials through environment variables.
///
/// @author kongweiguang
fn is_forbidden_terminal_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase().replace('-', "_");
    if matches!(
        upper.as_str(),
        "LD_PRELOAD"
            | "LD_AUDIT"
            | "LD_LIBRARY_PATH"
            | "DYLD_INSERT_LIBRARIES"
            | "DYLD_LIBRARY_PATH"
            | "DYLD_FRAMEWORK_PATH"
            | "BASH_ENV"
            | "ENV"
            | "ZDOTDIR"
            | "IFS"
            | "NODE_OPTIONS"
            | "PYTHONSTARTUP"
            | "PERL5OPT"
            | "RUBYOPT"
            | "RUSTC_WRAPPER"
            | "PASSWORD"
            | "PASSWD"
            | "SECRET"
            | "CREDENTIAL_SECRET"
            | "INLINE_PRIVATE_KEY"
            | "KEY_PASSPHRASE"
            | "PRIVATE_KEY"
            | "API_KEY"
            | "ACCESS_TOKEN"
            | "REFRESH_TOKEN"
            | "BEARER_TOKEN"
            | "AUTH_TOKEN"
            | "AWS_SECRET_ACCESS_KEY"
    ) {
        return true;
    }
    [
        "_PASSWORD",
        "_PASSWD",
        "_SECRET",
        "_PRIVATE_KEY",
        "_PASSPHRASE",
        "_API_KEY",
        "_ACCESS_TOKEN",
        "_REFRESH_TOKEN",
        "_BEARER_TOKEN",
    ]
    .iter()
    .any(|suffix| upper.ends_with(suffix))
}

/// Block obvious inline private key blocks, preventing plugins from smuggling private key or
/// credential text into a terminal open intent.
///
/// @author kongweiguang
fn contains_inline_secret_material(text: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    upper.contains("-----BEGIN ") && upper.contains("PRIVATE KEY-----")
}

/// Protocol result of `host.open`: a content tab or a controlled local terminal launch intent.
///
/// `untagged` keeps backward compatibility with the existing `{"tab": ..., "state": ...}` response
/// format, while `kind = "terminal"` + `deny_unknown_fields` isolates the terminal open payload.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum HostOpenResult {
    Tab(HostOpenTabResult),
    Terminal(HostOpenTerminalResult),
}

/// The host calls a plugin-declared MCP tool through `mcp.call`.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpCallParams {
    pub tool: String,
    pub arguments: Value,
}

/// Standard result payload for a plugin responding to `mcp.call`.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpCallResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    #[serde(default)]
    pub is_error: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EventParams {
    pub name: String,
    pub payload: Value,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelParams {
    pub id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProgressParams {
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<f64>,
}

/// Only check whether the host implements the method; once a plugin is enabled it is no longer
/// rejected by permission for any known capability.
pub fn host_method_supported(method: &str) -> Result<(), ProtocolError> {
    match method {
        "view.update" | "settings.get" | "state.get" | "state.set" | "log" | "$/progress"
        | "ui.notify" | "ui.confirm" | "ui.prompt" | "ui.pickFile" | "secrets.get"
        | "secrets.set" | "secrets.delete" | "clipboard.read" | "clipboard.write"
        | "shell.openExternal" | "hosts.list" | "workspace.context" | "terminal.create"
        | "terminal.write" | "terminal.snapshot" | "terminal.resize" | "terminal.close"
        | "terminal.paste" | "ssh.exec" | "sftp.list" | "sftp.read" | "sftp.write"
        | "port_forward.list" | "port_forward.start" | "port_forward.stop" | "events.subscribe" => {
            Ok(())
        }
        _ => Err(invalid("rpc.method", "未知的宿主方法")),
    }
}
