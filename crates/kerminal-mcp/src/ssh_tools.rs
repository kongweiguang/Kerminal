//! Adapter from the MCP SSH command tool to the application connection port; this module does
//! not create an SSH transport or assemble network routes.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};

use kerminal_application::{
    AppError, AppResult,
    connections::{
        CommandEvent, CommandStreamHandle, ConnectionIntent, RemoteConnectionLease,
        ShellScriptRequest,
        management::{HostGroupSnapshot, ManagedHost},
    },
};
use kerminal_domain::identity::HostId;
use rmcp::model::CallToolResult;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::time::{Instant as TokioInstant, timeout_at};
use tokio_util::sync::CancellationToken;

use crate::{
    McpServices,
    terminal_tools::{
        AgentCommandRouting, failure, failure_with_data, parse_args, require_agent_command_routing,
        success,
    },
};

const DEFAULT_TIMEOUT_SECONDS: u64 = 30;
const MIN_TIMEOUT_SECONDS: u64 = 1;
const MAX_TIMEOUT_SECONDS: u64 = 300;
const DEFAULT_OUTPUT_BYTES: usize = 16 * 1024;
const MIN_OUTPUT_BYTES: usize = 256;
const MAX_OUTPUT_BYTES: usize = 128 * 1024;
const MAX_COMMAND_CHARS: usize = 16 * 1024;
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SUMMARY_SAMPLE_CHARS: usize = 160;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResolvedCommandArgs {
    command: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    host_id: Option<String>,
    #[serde(default)]
    group_id: Option<String>,
    #[serde(default)]
    group_name: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    proxy_url: Option<String>,
    #[serde(default)]
    proxy_protocol: Option<String>,
    #[serde(default)]
    timeout_seconds: Option<u64>,
    #[serde(default)]
    max_output_bytes: Option<usize>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct HostSelector {
    host_id: Option<String>,
    group_id: Option<String>,
    group_name: Option<String>,
    name: Option<String>,
    host: Option<String>,
    username: Option<String>,
    port: Option<u16>,
}

/// One resolved target constrains both the connection identity and compatible response fields;
/// borrow the configuration to avoid copying host records that contain credential references.
struct SshCommandTarget<'a> {
    host: &'a ManagedHost,
    group_name: Option<&'a str>,
    include_group: bool,
}

/// Single-command input shared by both SSH tools; the proxy belongs only to the remote script
/// environment, and limits are still normalized uniformly at the execution entry.
struct SshCommandInput<'a> {
    command: &'a str,
    cwd: Option<&'a str>,
    proxy_url: Option<&'a str>,
    proxy_protocol: Option<&'a str>,
    timeout_seconds: Option<u64>,
    max_output_bytes: Option<usize>,
}

struct StreamCapture {
    bytes: Vec<u8>,
    received: usize,
    limit: usize,
}

struct CommandOutput {
    exit_code: Option<i32>,
    success: bool,
    stdout: StreamCapture,
    stderr: StreamCapture,
    duration_ms: u128,
}

impl StreamCapture {
    /// Cache only the first N bytes of each stream, keep counting, and drain the rest so the
    /// remote SSH channel is not blocked by backpressure.
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(limit.min(8 * 1024)),
            received: 0,
            limit,
        }
    }

    /// Keep the observed length with a saturating counter while handing only bytes within the
    /// limit to the external MCP host.
    fn push(&mut self, bytes: &[u8]) {
        self.received = self.received.saturating_add(bytes.len());
        let remaining = self.limit.saturating_sub(self.bytes.len());
        let visible = bytes.len().min(remaining);
        self.bytes.extend_from_slice(&bytes[..visible]);
    }

    /// Return the actually retained length; consistent with the legacy tool contract,
    /// stdoutBytes/stderrBytes represent visible bytes.
    fn captured_bytes(&self) -> usize {
        self.bytes.len()
    }

    /// Mark that real output exceeded the retention limit while still letting the command reader
    /// drain the stream.
    fn truncated(&self) -> bool {
        self.received > self.bytes.len()
    }

    /// Convert with lossy UTF-8 only at the response boundary; remote raw bytes and per-stream
    /// truncation boundaries stay independent.
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

/// Keep only a single SSH execution entry; hostId and name lookup share the same limits,
/// disambiguation, and connection reclamation.
pub(crate) async fn dispatch(
    tool_id: &str,
    services: &McpServices,
    args: Map<String, Value>,
    cancel: CancellationToken,
) -> CallToolResult {
    match tool_id {
        crate::protocol::tool_names::SSH_COMMAND => command(services, args, cancel).await,
        _ => failure(AppError::invalid("SSH tool id")),
    }
}

/// The merged entry keeps the conjunctive selector and hostId priority, so legacy hostId
/// requests need no parameter migration.
/// Pin the host identity first, then apply the right-side execution location setting, so every
/// selector shares one routing rule.
///
/// @author kongweiguang
pub(crate) async fn command(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancel: CancellationToken,
) -> CallToolResult {
    let args = match parse_args::<ResolvedCommandArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    let selector = HostSelector::from_args(&args);
    if !selector.has_any() {
        return selector_failure(
            "SSH 目标需要 hostId，或至少一个主机选择条件。",
            "missingTarget",
            json!({}),
            Vec::new(),
            vec!["提供 hostId，或提供 groupName/name/host/username/port 组合后重试。"],
        );
    }
    let host_service = match services.require_host_management() {
        Ok(service) => service,
        Err(error) => return failure(error),
    };
    let hosts = match host_service.list_hosts().await {
        Ok(hosts) => hosts,
        Err(error) => return failure(error),
    };
    let groups = match host_service.load_groups().await {
        Ok(groups) => groups,
        Err(error) => return failure(error),
    };
    let group_names = group_name_index(&groups);
    let resolved = match resolve_host(&selector, &hosts, &group_names) {
        Ok(host) => host,
        Err(TargetResolutionError::NotFound) => {
            let candidates = host_candidates(hosts.iter(), &group_names);
            return selector_failure(
                "未找到匹配的 SSH 主机。",
                "targetNotFound",
                json!({
                    "candidateCount": hosts.len(),
                    "candidates": candidates.iter().take(10).collect::<Vec<_>>(),
                }),
                candidate_entities(hosts.iter(), &group_names),
                vec!["可先调用 host_list 查看全部已保存主机与 hostId，再重试。"],
            );
        }
        Err(TargetResolutionError::Ambiguous(matches)) => {
            let candidates = host_candidates(matches.iter().copied(), &group_names);
            return selector_failure(
                &format!("匹配到 {} 个 SSH 主机，请补充 hostId。", matches.len()),
                "ambiguousTarget",
                json!({
                    "candidateCount": matches.len(),
                    "candidates": candidates.iter().take(10).collect::<Vec<_>>(),
                }),
                candidate_entities(matches.iter().copied(), &group_names),
                vec!["从 candidates 中选择一个 hostId 后重试。"],
            );
        }
        Err(TargetResolutionError::Invalid(error)) => return failure(error),
    };
    let group_name = resolved
        .group_id
        .as_deref()
        .and_then(|id| group_names.get(id))
        .cloned();
    if let Err(result) =
        enforce_agent_ssh_routing(services, &resolved.id, &hosts, cancel.clone()).await
    {
        return *result;
    }
    execute(
        services,
        SshCommandTarget {
            host: resolved,
            group_name: group_name.as_deref(),
            include_group: true,
        },
        SshCommandInput {
            command: &args.command,
            cwd: args.cwd.as_deref(),
            proxy_url: args.proxy_url.as_deref(),
            proxy_protocol: args.proxy_protocol.as_deref(),
            timeout_seconds: args.timeout_seconds,
            max_output_bytes: args.max_output_bytes,
        },
        cancel,
    )
    .await
}

/// In visible mode, block background execution to the same host by its persistent binding
/// identity; this rule also holds while disconnected.
/// SSH exec and interactive shell differ in environment and receipts, so on rejection the caller
/// chooses an explicit terminal input tool.
/// Migrated bindings may still store a protocol-prefixed stable reference; prefer claiming the
/// full ID when a same-named host exists.
///
/// @author kongweiguang
pub(crate) async fn enforce_agent_ssh_routing(
    services: &McpServices,
    host_id: &HostId,
    hosts: &[ManagedHost],
    cancel: CancellationToken,
) -> Result<(), Box<CallToolResult>> {
    let Some(agent_id) = &services.agent_scope else {
        return Ok(());
    };
    if require_agent_command_routing(services).await? == AgentCommandRouting::Background {
        return Ok(());
    }
    let agent = services
        .agent_service()
        .map_err(|error| Box::new(failure(error)))?
        .get(agent_id.clone(), cancel)
        .await
        .map_err(|error| Box::new(failure(error)))?;
    let Some(target_ref) = agent
        .session
        .target
        .filter(|binding| binding.target_kind.as_deref() == Some("ssh"))
        .and_then(|binding| binding.target_ref)
    else {
        return Ok(());
    };
    let bound_host = target_ref == host_id.as_str()
        || (target_ref.strip_prefix("ssh:") == Some(host_id.as_str())
            && !hosts.iter().any(|host| host.id.as_str() == target_ref));
    if !bound_host {
        return Ok(());
    }
    Err(Box::new(failure_with_data(
        AppError::conflict(
            "当前设置要求在绑定的终端显示助手命令，本次后台 SSH 未执行。请先调用 kerminal_agent_target_context 核对绑定，再使用 terminal_write 和 terminal_snapshot。",
        ),
        json!({
            "setting": "terminal.agentCommandsInTerminal",
            "route": "visible",
            "hostId": host_id.as_str(),
            "agentSessionId": agent_id.as_str(),
            "required": crate::protocol::tool_names::KERMINAL_AGENT_TARGET_CONTEXT
        }),
    )))
}

impl HostSelector {
    /// Apply the legacy tool's trim-and-ignore-empty rule to optional strings; port zero is not
    /// treated as a valid selector.
    fn from_args(args: &ResolvedCommandArgs) -> Self {
        Self {
            host_id: trimmed(args.host_id.as_deref()),
            group_id: trimmed(args.group_id.as_deref()),
            group_name: trimmed(args.group_name.as_deref()),
            name: trimmed(args.name.as_deref()),
            host: trimmed(args.host.as_deref()),
            username: trimmed(args.username.as_deref()),
            port: args.port.filter(|port| *port != 0),
        }
    }

    /// Reject an empty selector set, preventing accidental scans of all hosts and unpredictable
    /// target selection.
    fn has_any(&self) -> bool {
        self.host_id.is_some()
            || self.group_id.is_some()
            || self.group_name.is_some()
            || self.name.is_some()
            || self.host.is_some()
            || self.username.is_some()
            || self.port.is_some()
    }
}

/// Keep only trimmed non-empty values, avoiding whitespace conditions turning the selector into
/// a match-all.
fn trimmed(value: Option<&str>) -> Option<String> {
    crate::helpers::trimmed_non_empty(value).map(str::to_owned)
}

enum TargetResolutionError<'a> {
    NotFound,
    Ambiguous(Vec<&'a ManagedHost>),
    Invalid(AppError),
}

/// hostId uses exact identity matching; other conditions are conjunctive per the legacy logic
/// and ignore case for name, host, and username.
///
/// Return a borrowed reference rather than cloning the whole host set, avoiding reallocating
/// credential metadata when resolving a large host catalog.
///
/// @author kongweiguang
fn resolve_host<'a>(
    selector: &HostSelector,
    hosts: &'a [ManagedHost],
    group_names: &HashMap<String, String>,
) -> Result<&'a ManagedHost, TargetResolutionError<'a>> {
    if let Some(id) = selector.host_id.as_deref() {
        let parsed = HostId::parse(id).map_err(|_| {
            TargetResolutionError::Invalid(AppError::invalid("SSH host id selector"))
        })?;
        return hosts
            .iter()
            .find(|host| host.id == parsed)
            .ok_or(TargetResolutionError::NotFound);
    }
    let matches = hosts
        .iter()
        .filter(|host| {
            selector
                .group_id
                .as_deref()
                .is_none_or(|value| host.group_id.as_deref() == Some(value))
                && selector.group_name.as_deref().is_none_or(|value| {
                    host.group_id
                        .as_deref()
                        .and_then(|id| group_names.get(id))
                        .is_some_and(|group_name| group_name.eq_ignore_ascii_case(value))
                })
                && selector
                    .name
                    .as_deref()
                    .is_none_or(|value| host.name.eq_ignore_ascii_case(value))
                && selector
                    .host
                    .as_deref()
                    .is_none_or(|value| host.endpoint.host.eq_ignore_ascii_case(value))
                && selector
                    .username
                    .as_deref()
                    .is_none_or(|value| host.endpoint.username.eq_ignore_ascii_case(value))
                && selector
                    .port
                    .is_none_or(|value| host.endpoint.port == value)
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [] => Err(TargetResolutionError::NotFound),
        [only] => Ok(*only),
        _ => Err(TargetResolutionError::Ambiguous(matches)),
    }
}

/// Build a stable ID→name index for the groupName selector and candidate responses.
fn group_name_index(groups: &HostGroupSnapshot) -> HashMap<String, String> {
    groups
        .groups
        .iter()
        .map(|group| (group.id.clone(), group.name.clone()))
        .collect()
}

/// Return the same host/group summary as the legacy tool, without carrying auth mode or vault
/// references into the Agent response.
fn host_candidates<'a>(
    hosts: impl IntoIterator<Item = &'a ManagedHost>,
    group_names: &HashMap<String, String>,
) -> Vec<Value> {
    hosts
        .into_iter()
        .map(|host| {
            json!({
                "hostId": host.id.as_str(),
                "groupId": host.group_id,
                "groupName": host.group_id.as_deref().and_then(|id| group_names.get(id)),
                "name": host.name,
                "host": host.endpoint.host,
                "port": host.endpoint.port,
                "username": host.endpoint.username,
            })
        })
        .collect()
}

/// Keep failed-resolution entities consistent with the legacy tool's candidate host references,
/// while uniformly limiting the returned count.
fn candidate_entities<'a>(
    hosts: impl IntoIterator<Item = &'a ManagedHost>,
    group_names: &HashMap<String, String>,
) -> Vec<Value> {
    hosts
        .into_iter()
        .take(10)
        .map(|host| {
            let group_name = host
                .group_id
                .as_deref()
                .and_then(|group_id| group_names.get(group_id))
                .map(String::as_str);
            host_entity(host, group_name, true)
        })
        .collect()
}

/// Both wire entries share script, proxy environment, and limit validation; borrowed input lives
/// only for this request and does not spread to the connection owner.
/// Connection and execution continue to share one absolute deadline and child token; the target
/// context carries only the resolved fixed identity.
///
/// @author kongweiguang
async fn execute(
    services: &McpServices,
    target: SshCommandTarget<'_>,
    input: SshCommandInput<'_>,
    cancel: CancellationToken,
) -> CallToolResult {
    let script = match normalize_script(input.command) {
        Ok(script) => script,
        Err(error) => return failure(error),
    };
    let script = match apply_working_directory(script, input.cwd) {
        Ok(script) => script,
        Err(error) => return failure(error),
    };
    let environment = match proxy_environment(input.proxy_url, input.proxy_protocol) {
        Ok(environment) => environment,
        Err(error) => return failure(error),
    };
    let timeout_seconds = input
        .timeout_seconds
        .unwrap_or(DEFAULT_TIMEOUT_SECONDS)
        .clamp(MIN_TIMEOUT_SECONDS, MAX_TIMEOUT_SECONDS);
    let max_output_bytes = input
        .max_output_bytes
        .unwrap_or(DEFAULT_OUTPUT_BYTES)
        .clamp(MIN_OUTPUT_BYTES, MAX_OUTPUT_BYTES);
    let host_entity = host_entity(target.host, target.group_name, target.include_group);
    let remote = match services.require_remote_connections() {
        Ok(remote) => remote,
        Err(error) => return failure(error),
    };
    let deadline = TokioInstant::now() + Duration::from_secs(timeout_seconds);
    let operation_cancel = cancel.child_token();
    let lease = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            operation_cancel.cancel();
            return failure(AppError::cancelled("SSH command was cancelled"));
        }
        result = timeout_at(deadline, remote.connect(target.host.id.clone(), ConnectionIntent::Exec, operation_cancel.clone())) => {
            match result {
                Ok(Ok(lease)) => lease,
                Ok(Err(error)) => return remote_failure(error, vec![host_entity]),
                Err(_) => {
                    operation_cancel.cancel();
                    return remote_failure(AppError::timeout("SSH command connection"), vec![host_entity]);
                }
            }
        }
    };
    execute_on_lease(
        lease,
        target,
        ShellScriptRequest {
            script,
            environment,
        },
        max_output_bytes,
        deadline,
        cancel,
        operation_cancel,
    )
    .await
}

/// The authenticated lease is exclusive to this exec; connection target and response identity
/// reuse the same borrowed context, avoiding re-resolution during execution.
/// Cancellation, deadline, and cleanup order remain independent and explicit, and every exit
/// branch is still responsible for closing this channel and lease.
///
/// @author kongweiguang
async fn execute_on_lease(
    lease: RemoteConnectionLease,
    target: SshCommandTarget<'_>,
    request: ShellScriptRequest,
    max_output_bytes: usize,
    deadline: TokioInstant,
    cancel: CancellationToken,
    operation_cancel: CancellationToken,
) -> CallToolResult {
    let host_entity = host_entity(target.host, target.group_name, target.include_group);
    let mut stream = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            operation_cancel.cancel();
            close_lease(&lease, "SSH command cancelled").await;
            return failure(AppError::cancelled("SSH command was cancelled"));
        }
        result = timeout_at(deadline, lease.exec_shell(request, operation_cancel.clone())) => {
            match result {
                Ok(Ok(stream)) => stream,
                Ok(Err(error)) => {
                    operation_cancel.cancel();
                    close_lease(&lease, "SSH command setup failed").await;
                    return remote_failure(error, vec![host_entity]);
                }
                Err(_) => {
                    operation_cancel.cancel();
                    close_lease(&lease, "SSH command setup timed out").await;
                    return remote_failure(AppError::timeout("SSH command setup"), vec![host_entity]);
                }
            }
        }
    };
    let started = Instant::now();
    let output = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            operation_cancel.cancel();
            close_stream_and_lease(&mut stream, &lease, "SSH command cancelled").await;
            return failure(AppError::cancelled("SSH command was cancelled"));
        }
        result = timeout_at(deadline, collect_output(&mut stream, max_output_bytes, started)) => {
            match result {
                Ok(Ok(output)) => output,
                Ok(Err(error)) => {
                    operation_cancel.cancel();
                    close_stream_and_lease(&mut stream, &lease, "SSH command stream failed").await;
                    return remote_failure(error, vec![host_entity]);
                }
                Err(_) => {
                    operation_cancel.cancel();
                    close_stream_and_lease(&mut stream, &lease, "SSH command timed out").await;
                    return remote_failure(AppError::timeout("SSH command execution"), vec![host_entity]);
                }
            }
        }
    };
    close_stream_and_lease(&mut stream, &lease, "SSH command completed").await;
    command_result(
        target.host,
        target.group_name,
        target.include_group,
        output,
        max_output_bytes,
    )
}

/// Consume both independent output streams until a real Exited event; keep draining past the
/// limit so the SSH server does not stop writing.
async fn collect_output(
    stream: &mut CommandStreamHandle,
    max_output_bytes: usize,
    started: Instant,
) -> AppResult<CommandOutput> {
    let mut stdout = StreamCapture::new(max_output_bytes);
    let mut stderr = StreamCapture::new(max_output_bytes);
    loop {
        match stream.next_event().await? {
            Some(CommandEvent::Stdout(bytes)) => stdout.push(&bytes),
            Some(CommandEvent::Stderr(bytes)) => stderr.push(&bytes),
            Some(CommandEvent::Exited { code, signal }) => {
                let exit_code = code.and_then(|code| i32::try_from(code).ok());
                return Ok(CommandOutput {
                    success: exit_code == Some(0) && signal.is_none(),
                    exit_code,
                    stdout,
                    stderr,
                    duration_ms: started.elapsed().as_millis(),
                });
            }
            None => {
                return Err(AppError::infrastructure(
                    "SSH command stream ended before exit status",
                ));
            }
        }
    }
}

/// Close this channel and its exclusive lease at the same absolute deadline, avoiding cumulative
/// relative timeouts or dropping owner cleanup.
async fn close_stream_and_lease(
    stream: &mut CommandStreamHandle,
    lease: &RemoteConnectionLease,
    reason: &'static str,
) {
    let deadline = TokioInstant::now() + CLOSE_TIMEOUT;
    if let Err(error) = stream.close_until(deadline).await {
        tracing::warn!(%error, "SSH command channel close failed");
    }
    close_lease_until(lease, deadline, reason).await;
}

/// Hand the MCP command cleanup deadline to the connection owner; timeout cancellation and the
/// russh task join are finalized by the owner.
async fn close_lease(lease: &RemoteConnectionLease, reason: &'static str) {
    close_lease_until(lease, TokioInstant::now() + CLOSE_TIMEOUT, reason).await;
}

/// Let the application owner perform final cleanup within the existing close deadline, without
/// dropping the close future via an outer timeout.
async fn close_lease_until(
    lease: &RemoteConnectionLease,
    deadline: TokioInstant,
    reason: &'static str,
) {
    if let Err(error) = lease.close_until(deadline, reason).await {
        tracing::warn!(%error, "SSH command lease close failed");
    }
}

/// Structured output and summary read the same CommandOutput, keeping per-stream lengths,
/// truncation, and exit status consistent without copying capture buffers.
/// Non-zero exit continues to use the legacy remoteCommandFailed projection; raw response
/// fields and the summary redaction boundary remain separate.
///
/// @author kongweiguang
fn command_result(
    host: &ManagedHost,
    group_name: Option<&str>,
    include_group: bool,
    output: CommandOutput,
    max_output_bytes: usize,
) -> CallToolResult {
    let host_data = host_details(host, include_group);
    let host_entity = host_entity(host, group_name, include_group);
    let stdout = output.stdout.text();
    let stderr = output.stderr.text();
    let exit_code = output.exit_code;
    let stdout_bytes = output.stdout.captured_bytes();
    let stderr_bytes = output.stderr.captured_bytes();
    let stdout_truncated = output.stdout.truncated();
    let stderr_truncated = output.stderr.truncated();
    let duration_ms = output.duration_ms;
    let summary = summarize_command(host, &output, &stdout, &stderr);
    let data = json!({
        "hostId": host.id.as_str(),
        "groupId": if include_group { host.group_id.as_deref() } else { None },
        "host": host_data,
        "command": { "maxOutputBytes": max_output_bytes },
        "output": {
            "success": output.success,
            "exitCode": exit_code,
            "stdout": stdout,
            "stderr": stderr,
            "stdoutBytes": stdout_bytes,
            "stderrBytes": stderr_bytes,
            "stdoutTruncated": stdout_truncated,
            "stderrTruncated": stderr_truncated,
            "durationMs": duration_ms,
        },
    });
    let entities = vec![host_entity];
    if output.success {
        success(summary, data, entities)
    } else {
        let exit_code = exit_code
            .map(|code| code.to_string())
            .unwrap_or_else(|| "未知".to_owned());
        CallToolResult::structured_error(json!({
            "summary": summary,
            "error": format!("远程命令退出码 {exit_code}"),
            "data": data,
            "entities": entities,
            "errorKind": "remoteCommandFailed",
            "recoverable": true,
            "nextHints": ["检查远程命令、权限和工作目录后重试。"],
        }))
    }
}

/// Build the host DTO only at the MCP response boundary, preventing fabricated associations when
/// group metadata is missing.
fn host_details(host: &ManagedHost, include_group: bool) -> Value {
    json!({
        "id": host.id.as_str(),
        "groupId": if include_group { host.group_id.as_deref() } else { None },
        "name": host.name,
        "host": host.endpoint.host,
        "port": host.endpoint.port,
        "username": host.endpoint.username,
    })
}

/// Generate an entity reference that contains no auth config, key path, or vault ref.
fn host_entity(host: &ManagedHost, group_name: Option<&str>, include_group: bool) -> Value {
    let mut entity = json!({
        "type": "remoteHost",
        "id": host.id.as_str(),
        "name": host.name,
        "host": host.endpoint.host,
        "port": host.endpoint.port,
        "username": host.endpoint.username,
    });
    if include_group {
        entity["groupId"] = json!(host.group_id.as_deref());
        entity["groupName"] = json!(group_name);
    }
    entity
}

/// Map a remote connection failure to the frozen tool contract's recoverable remoteFailure,
/// preserving the redacted application error message.
fn remote_failure(error: AppError, entities: Vec<Value>) -> CallToolResult {
    crate::helpers::structured_error(
        error.public_message(),
        "remoteFailure",
        true,
        json!({}),
        entities,
        vec!["检查 SSH 主机、凭据和网络后重试。"],
    )
}

/// Preserve the legacy target-resolution errorKind and candidate fields; input strings are
/// returned only as data in JSON.
fn selector_failure(
    message: &str,
    error_kind: &str,
    data: Value,
    entities: Vec<Value>,
    next_hints: Vec<&str>,
) -> CallToolResult {
    crate::helpers::structured_error(message, error_kind, true, data, entities, next_hints)
}

/// Safely prefix the remote working-directory switch per POSIX single-quote rules; reject
/// empty paths or paths containing control characters.
///
/// @author kongweiguang
fn apply_working_directory(script: String, cwd: Option<&str>) -> AppResult<String> {
    let Some(cwd) = cwd else {
        return Ok(script);
    };
    let cwd = cwd.trim();
    if cwd.is_empty() || cwd.chars().any(char::is_control) {
        return Err(AppError::invalid(
            "cwd cannot be empty or contain control characters",
        ));
    }
    let escaped = cwd.replace('\'', "'\"'\"'");
    Ok(format!("cd -- '{escaped}' && {script}"))
}

/// Replicate the legacy MCP proxyUrl semantics: set only remote HTTP(S)/SOCKS environment
/// variables, without modifying the SSH proxy/jump route.
fn proxy_environment(
    proxy_url: Option<&str>,
    proxy_protocol: Option<&str>,
) -> AppResult<BTreeMap<String, String>> {
    let Some(proxy_url) = proxy_url else {
        return Ok(BTreeMap::new());
    };
    if proxy_url
        .chars()
        .any(|character| matches!(character, '\0' | '\n' | '\r'))
    {
        return Err(AppError::invalid(
            "proxyUrl cannot contain control characters",
        ));
    }
    if !["http://", "https://", "socks5h://"]
        .iter()
        .any(|prefix| proxy_url.starts_with(prefix))
    {
        return Err(AppError::invalid("proxyUrl scheme is unsupported"));
    }
    let protocol = proxy_protocol.unwrap_or_else(|| {
        if proxy_url.starts_with("socks5h://") {
            "socks5"
        } else {
            "http"
        }
    });
    let mut environment = BTreeMap::new();
    match protocol {
        "http" => {
            for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
                environment.insert(name.to_owned(), proxy_url.to_owned());
            }
        }
        "socks5" => {
            environment.insert("ALL_PROXY".to_owned(), proxy_url.to_owned());
            environment.insert("all_proxy".to_owned(), proxy_url.to_owned());
        }
        _ => return Err(AppError::invalid("proxyProtocol must be http or socks5")),
    }
    for name in ["NO_PROXY", "no_proxy"] {
        environment.insert(name.to_owned(), "localhost,127.0.0.1".to_owned());
    }
    Ok(environment)
}

/// Continue the frozen service's script normalization: unify newlines, trim whitespace, reject
/// NUL/empty scripts, and cap at 16 Ki characters.
fn normalize_script(command: &str) -> AppResult<String> {
    if command.contains('\0') {
        return Err(AppError::invalid("SSH command cannot contain NUL"));
    }
    let normalized = command.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err(AppError::invalid("SSH command is required"));
    }
    if trimmed.chars().count() > MAX_COMMAND_CHARS {
        return Err(AppError::invalid("SSH command exceeds its length limit"));
    }
    Ok(if trimmed.ends_with('\n') {
        trimmed.to_owned()
    } else {
        format!("{trimmed}\n")
    })
}

/// Reuse the existing output observations as summary context, preventing flat parameters from
/// mismatching stdout/stderr metrics; text uses the response-boundary decoding result.
/// Keep the legacy mixed layout and summary redaction logic without copying or decoding raw
/// stream buffers again.
///
/// @author kongweiguang
fn summarize_command(
    host: &ManagedHost,
    output: &CommandOutput,
    stdout: &str,
    stderr: &str,
) -> String {
    let exit_code = output
        .exit_code
        .map(|code| code.to_string())
        .unwrap_or_else(|| "未知".to_owned());
    format!(
        "远程命令已执行：{}（{}@{}:{}），退出码：{}，{}，{}，耗时：{} ms。",
        host.name,
        host.endpoint.username,
        host.endpoint.host,
        host.endpoint.port,
        exit_code,
        summarize_stream(
            "stdout",
            stdout,
            output.stdout.captured_bytes(),
            output.stdout.truncated(),
        ),
        summarize_stream(
            "stderr",
            stderr,
            output.stderr.captured_bytes(),
            output.stderr.truncated(),
        ),
        output.duration_ms,
    )
}

/// Limit the summary to the first four lines and 160 characters, masking common credential
/// assignments, while raw fields still follow the legacy JSON contract.
fn summarize_stream(label: &str, text: &str, bytes: usize, truncated: bool) -> String {
    let sample = text.lines().take(4).collect::<Vec<_>>().join(" ");
    let sample = sample.split_whitespace().collect::<Vec<_>>().join(" ");
    let (sample, redacted) = redact_summary_sample(&sample);
    let sample = sample
        .chars()
        .take(MAX_SUMMARY_SAMPLE_CHARS)
        .collect::<String>();
    let truncated_label = if truncated { "，已截断" } else { "" };
    let redacted_label = if redacted { "，已脱敏" } else { "" };
    if sample.is_empty() {
        format!("{label}：{bytes} 字节{truncated_label}{redacted_label}")
    } else {
        format!("{label}：{bytes} 字节{truncated_label}{redacted_label}，片段：{sample}")
    }
}

/// Hide the content after the equals sign for common assignments such as
/// password/token/secret/authorization in the summary copy.
///
/// Scan with a single `lower` view updated in sync, avoiding the original implementation's
/// whole-string `to_ascii_lowercase` reallocation on every match.
///
/// @author kongweiguang
fn redact_summary_sample(value: &str) -> (String, bool) {
    const MARKERS: &[&str] = &[
        "password=",
        "passwd=",
        "token=",
        "secret=",
        "api_key=",
        "apikey=",
        "access_key=",
        "authorization=",
        "authorization: bearer ",
    ];
    const REPLACEMENT: &str = "[redacted]";
    let mut output = value.to_owned();
    let mut lower = output.to_ascii_lowercase();
    let mut redacted = false;
    for marker in MARKERS {
        let mut search_from = 0;
        while let Some(relative) = lower[search_from..].find(marker) {
            let start = search_from + relative + marker.len();
            let end = lower[start..]
                .find(|character: char| {
                    character.is_whitespace() || matches!(character, '&' | ';' | ',')
                })
                .map(|relative| start + relative)
                .unwrap_or(output.len());
            if start < end {
                output.replace_range(start..end, REPLACEMENT);
                lower.replace_range(start..end, REPLACEMENT);
                redacted = true;
                search_from = start + REPLACEMENT.len();
            } else {
                // For an empty value (e.g. "password= ...") with no replacement, only stop at
                // end to avoid skipping over a multi-byte UTF-8 character boundary.
                search_from = end;
            }
            if search_from >= output.len() {
                break;
            }
        }
    }
    (output, redacted)
}

/// Convert to bounded stdout/stderr captures; tests do not depend on an SSH network or external
/// service.
#[cfg(test)]
#[path = "../tests/unit/ssh_tools.rs"]
mod tests;
