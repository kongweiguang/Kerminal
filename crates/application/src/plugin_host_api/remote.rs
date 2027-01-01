//! Plugins have remote operation and maintenance capabilities (`ssh.exec`, `sftp.*`, `port_forward.*`). These capabilities allow for secure bridging to the existing application services’ ports.
//!
//! All requests are protected by cancel tokens, absolute deadlines, and parameter limits. It is strictly forbidden to bypass the application layer and directly access disks, Sockets, or Vaults in plaintext.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

use kerminal_domain::{
    files::{
        FileEndpoint, FileEntryKind, FileRevision, RemotePath, WriteTextRequest, WriteTextStrategy,
    },
    identity::HostId,
    operations::{
        ForwardEndpoint, ForwardKind, PortForwardConfig, ProxyApplyScope, ProxyProtocol,
        RemoteAccessScope,
    },
    plugins::PluginId,
};
use kerminal_plugin_protocol::error_code;
use serde_json::{Map, Value, json};
use tokio::time::{Instant as TokioInstant, timeout_at};
use tokio_util::sync::CancellationToken;

use crate::{
    AppError, AppResult, PublicErrorCode,
    connections::{
        CommandEvent, CommandStreamHandle, ConnectionIntent, ExecRequest, RemoteConnectionLease,
        RemoteConnectionService, ShellScriptRequest,
    },
    files::{FileService, MAX_TEXT_FILE_READ_BYTES},
    operations::{PortForwardService, PortForwardSnapshot},
    plugin_ports::PluginHostError,
};

use super::{host_error, map_app_error};

const DEFAULT_SSH_TIMEOUT_MS: u64 = 30_000;
const MIN_TIMEOUT_MS: u64 = 100;
const MAX_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_SSH_OUTPUT_BYTES: usize = 16 * 1024;
const MIN_SSH_OUTPUT_BYTES: usize = 256;
const MAX_SSH_OUTPUT_BYTES: usize = 128 * 1024;
const MAX_SSH_COMMAND_CHARS: usize = 16 * 1024;
const SSH_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

const DEFAULT_SFTP_LIST_LIMIT: usize = 100;
const MAX_SFTP_LIST_LIMIT: usize = 500;
const DEFAULT_SFTP_READ_BYTES: usize = 1024 * 1024;

const DEFAULT_PORT_FORWARD_START_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_PORT_FORWARD_STOP_TIMEOUT_MS: u64 = 5_000;

struct StreamCapture {
    bytes: Vec<u8>,
    received: usize,
    limit: usize,
}

impl StreamCapture {
    /// Only those outputs that are within the maximum cache size will be stored. Meanwhile, the system continues to count and discard remote streams, thereby avoiding backpressure issues that could block the SSH channel.
    ///
    /// @author kongweiguang
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(limit.min(8 * 1024)),
            received: 0,
            limit,
        }
    }

    /// Record the total number of bytes observed, and only keep those segments that fall within the allowed upper limit.
    ///
    /// @author kongweiguang
    fn push(&mut self, bytes: &[u8]) {
        self.received = self.received.saturating_add(bytes.len());
        let remaining = self.limit.saturating_sub(self.bytes.len());
        let visible = bytes.len().min(remaining);
        self.bytes.extend_from_slice(&bytes[..visible]);
    }

    /// Returns information on whether the intercepted content was actually truncated.
    ///
    /// @author kongweiguang
    fn truncated(&self) -> bool {
        self.received > self.bytes.len()
    }

    /// Lossy UTF-8 decoding is only performed on the final output boundary.
    ///
    /// @author kongweiguang
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

/// Execute a single controlled command via an non-interactive SSH channel under controlled timing and cancel protection.
///
/// @author kongweiguang
pub(super) async fn handle_ssh_exec(
    remote_connections: Option<&Arc<dyn RemoteConnectionService>>,
    object: &Map<String, Value>,
    cancellation: CancellationToken,
) -> Result<Value, PluginHostError> {
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    let remote = remote_connections
        .cloned()
        .ok_or_else(|| host_error(error_code::INTERNAL_ERROR))?;
    let host_id = parse_host_id(object)?;
    let cwd = optional_clean_string(object, "cwd")?;
    let command = optional_script(object, "command")?;
    let program = optional_clean_string(object, "program")?;
    let args = optional_string_array(object, "args")?;
    if command.is_some() == program.is_some() || (command.is_some() && args.is_some()) {
        return Err(host_error(error_code::INVALID_PARAMS));
    }
    let timeout_ms = optional_u64(object, "timeoutMs")?
        .unwrap_or(DEFAULT_SSH_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
    let max_output_bytes = optional_usize(object, "maxOutputBytes")?
        .unwrap_or(DEFAULT_SSH_OUTPUT_BYTES)
        .clamp(MIN_SSH_OUTPUT_BYTES, MAX_SSH_OUTPUT_BYTES);

    let deadline = TokioInstant::now() + Duration::from_millis(timeout_ms);
    let op_cancel = cancellation.child_token();
    let lease = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            op_cancel.cancel();
            return Err(host_error(error_code::CANCELLED));
        }
        result = timeout_at(deadline, remote.connect(host_id.clone(), ConnectionIntent::Exec, op_cancel.clone())) => {
            match result {
                Ok(Ok(lease)) => lease,
                Ok(Err(error)) => return Err(map_app_error(error)),
                Err(_) => {
                    op_cancel.cancel();
                    return Err(host_error(error_code::TIMEOUT));
                }
            }
        }
    };

    let open_future = async {
        if let Some(script) = command {
            let script = apply_working_directory(script, cwd.as_deref())?;
            lease
                .exec_shell(
                    ShellScriptRequest {
                        script,
                        environment: BTreeMap::new(),
                    },
                    op_cancel.clone(),
                )
                .await
        } else if let Some(program) = program {
            lease
                .exec_stream(
                    ExecRequest {
                        program,
                        args: args.unwrap_or_default(),
                        environment: BTreeMap::new(),
                        working_directory: cwd,
                    },
                    op_cancel.clone(),
                )
                .await
        } else {
            Err(AppError::invalid("缺少可执行命令"))
        }
    };

    let mut stream = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            op_cancel.cancel();
            close_lease(&lease, "plugin ssh.exec cancelled").await;
            return Err(host_error(error_code::CANCELLED));
        }
        result = timeout_at(deadline, open_future) => match result {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                op_cancel.cancel();
                close_lease(&lease, "plugin ssh.exec setup failed").await;
                return Err(map_app_error(error));
            }
            Err(_) => {
                op_cancel.cancel();
                close_lease(&lease, "plugin ssh.exec setup timed out").await;
                return Err(host_error(error_code::TIMEOUT));
            }
        }
    };

    let started = Instant::now();
    let output = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            op_cancel.cancel();
            close_stream_and_lease(&mut stream, &lease, "plugin ssh.exec cancelled").await;
            return Err(host_error(error_code::CANCELLED));
        }
        result = timeout_at(deadline, collect_ssh_output(&mut stream, max_output_bytes, started)) => match result {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                op_cancel.cancel();
                close_stream_and_lease(&mut stream, &lease, "plugin ssh.exec stream failed").await;
                return Err(map_app_error(error));
            }
            Err(_) => {
                op_cancel.cancel();
                close_stream_and_lease(&mut stream, &lease, "plugin ssh.exec timed out").await;
                return Err(host_error(error_code::TIMEOUT));
            }
        }
    };

    close_stream_and_lease(&mut stream, &lease, "plugin ssh.exec completed").await;
    Ok(output)
}

/// List the contents of the remote SFTP directory at the application layer using `FileService`.
///
/// @author kongweiguang
pub(super) async fn handle_sftp_list(
    files: Option<&FileService>,
    object: &Map<String, Value>,
    cancellation: CancellationToken,
) -> Result<Value, PluginHostError> {
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    let files = files.ok_or_else(|| host_error(error_code::INTERNAL_ERROR))?;
    let host_id = parse_host_id(object)?;
    let limit = optional_usize(object, "limit")?.unwrap_or(DEFAULT_SFTP_LIST_LIMIT);
    if limit == 0 || limit > MAX_SFTP_LIST_LIMIT {
        return Err(host_error(error_code::INVALID_PARAMS));
    }
    let raw_path = match object.get("path") {
        None | Some(Value::Null) => ".",
        Some(value) => value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty() && !text.chars().any(char::is_control))
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?,
    };
    let endpoint = remote_endpoint(&host_id, raw_path)?;
    let listing = files
        .list_directory(cancellation, endpoint)
        .await
        .map_err(map_app_error)?;
    let total_count = listing.entries.len();
    let truncated = total_count > limit;
    let directory = endpoint_path_str(&listing.directory);
    let entries = listing
        .entries
        .into_iter()
        .take(limit)
        .map(|entry| {
            let kind = match entry.kind {
                FileEntryKind::File => "file",
                FileEntryKind::Directory => "directory",
                FileEntryKind::Symlink => "symlink",
                FileEntryKind::Other => "other",
            };
            json!({
                "name": entry.name,
                "path": endpoint_path_str(&entry.endpoint),
                "kind": kind,
                "size": entry.size,
                "modifiedAt": entry.modified,
                "permissions": entry.permissions,
                "isHidden": entry.is_hidden,
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "hostId": host_id.as_str(),
        "directory": directory,
        "entries": entries,
        "count": total_count.min(limit),
        "totalCount": total_count,
        "truncated": truncated,
    }))
}

/// By using the `FileService` layer, it is possible to read the bounded remote SFTP text files along with their revision history.
///
/// @author kongweiguang
pub(super) async fn handle_sftp_read(
    files: Option<&FileService>,
    object: &Map<String, Value>,
    cancellation: CancellationToken,
) -> Result<Value, PluginHostError> {
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    let files = files.ok_or_else(|| host_error(error_code::INTERNAL_ERROR))?;
    let host_id = parse_host_id(object)?;
    let raw_path = required_clean_string(object, "path")?;
    let max_bytes = optional_usize(object, "maxBytes")?
        .unwrap_or(DEFAULT_SFTP_READ_BYTES)
        .clamp(1, MAX_TEXT_FILE_READ_BYTES);
    let endpoint = remote_endpoint(&host_id, &raw_path)?;
    let doc = files
        .read_text_file(cancellation, endpoint, max_bytes)
        .await
        .map_err(map_app_error)?;
    Ok(json!({
        "hostId": host_id.as_str(),
        "path": endpoint_path_str(&doc.endpoint),
        "content": doc.content,
        "readonly": doc.readonly,
        "truncated": doc.truncated,
        "revision": encode_revision(&doc.revision),
    }))
}

/// Write the remote SFTP text file using the `FileService` layer. This will enforce an explicit concurrency strategy (create new files, compare existing files, or explicitly overwrite them).
///
/// @author kongweiguang
pub(super) async fn handle_sftp_write(
    files: Option<&FileService>,
    object: &Map<String, Value>,
    cancellation: CancellationToken,
) -> Result<Value, PluginHostError> {
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    let files = files.ok_or_else(|| host_error(error_code::INTERNAL_ERROR))?;
    let host_id = parse_host_id(object)?;
    let raw_path = required_clean_string(object, "path")?;
    let content = object
        .get("content")
        .and_then(Value::as_str)
        .filter(|text| text.len() <= MAX_TEXT_FILE_READ_BYTES)
        .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?
        .to_owned();
    let strategy = parse_write_strategy(object)?;
    let endpoint = remote_endpoint(&host_id, &raw_path)?;
    let result = files
        .write_text_file(
            cancellation,
            WriteTextRequest {
                endpoint,
                content,
                strategy,
            },
        )
        .await
        .map_err(map_app_error)?;
    Ok(json!({
        "hostId": host_id.as_str(),
        "path": raw_path,
        "bytesWritten": result.bytes_written,
        "revision": encode_revision(&result.revision),
    }))
}

/// List the snapshots of port forwarding instances currently held by `PortForwardService`.
///
/// @author kongweiguang
pub(super) async fn handle_port_forward_list(
    port_forwards: Option<&PortForwardService>,
    object: &Map<String, Value>,
    cancellation: CancellationToken,
) -> Result<Value, PluginHostError> {
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    if !object.is_empty() {
        return Err(host_error(error_code::INVALID_PARAMS));
    }
    let service = port_forwards.ok_or_else(|| host_error(error_code::INTERNAL_ERROR))?;
    let snapshots = service.list().await;
    let items = snapshots
        .into_iter()
        .map(encode_port_forward_snapshot)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({ "items": items }))
}

/// Start the controlled port forwarding mechanism (supporting activation based on saved `definitionId` or structured configurations). Also, ensure that the plugin is atomically bound to the corresponding generation when the running directory is written.
///
/// The ownership is directly set to `PortForwardRecord` without the need for an external shadow table. The race condition and UI/MCP with the same ID are recreated by a single truth source.
///
/// @author kongweiguang
pub(super) async fn handle_port_forward_start(
    plugin: &PluginId,
    generation: u64,
    port_forwards: Option<&PortForwardService>,
    object: &Map<String, Value>,
    cancellation: CancellationToken,
) -> Result<Value, PluginHostError> {
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    let service = port_forwards.ok_or_else(|| host_error(error_code::INTERNAL_ERROR))?;
    let timeout_ms = optional_u64(object, "timeoutMs")?
        .unwrap_or(DEFAULT_PORT_FORWARD_START_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
    let deadline = TokioInstant::now() + Duration::from_millis(timeout_ms);
    let op_cancel = cancellation.child_token();

    if let Some(definition_id) = object.get("definitionId") {
        let definition_id = definition_id
            .as_str()
            .filter(|id| !id.trim().is_empty() && !id.chars().any(char::is_control))
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
        let snapshot = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                op_cancel.cancel();
                return Err(host_error(error_code::CANCELLED));
            }
            result = timeout_at(
                deadline,
                service.start_definition_for_owner(
                    definition_id,
                    plugin.clone(),
                    generation,
                    op_cancel.clone(),
                ),
            ) => match result {
                Ok(Ok(snapshot)) => snapshot,
                Ok(Err(error)) => return Err(map_app_error(error)),
                Err(_) => {
                    op_cancel.cancel();
                    return Err(host_error(error_code::TIMEOUT));
                }
            }
        };
        return encode_port_forward_snapshot(snapshot);
    }

    let config = parse_port_forward_config(object)?;
    let snapshot = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            op_cancel.cancel();
            return Err(host_error(error_code::CANCELLED));
        }
        result = timeout_at(
            deadline,
            service.start_for_owner(config, plugin.clone(), generation, op_cancel.clone()),
        ) => match result {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(error)) => return Err(map_app_error(error)),
            Err(_) => {
                op_cancel.cancel();
                return Err(host_error(error_code::TIMEOUT));
            }
        }
    };
    encode_port_forward_snapshot(snapshot)
}

/// Stop forwarding instances for the specified `forwardId` port. The
/// `PortForwardService::stop_for_owner_until` component will verify ownership and generation to
/// prevent unauthorized disabling of the UI, other plugins, or restarting of new generations'
/// forwarding instances. Additionally, reuse the unified deadline set by the host.
///
/// @author kongweiguang
pub(super) async fn handle_port_forward_stop(
    plugin: &PluginId,
    generation: u64,
    port_forwards: Option<&PortForwardService>,
    object: &Map<String, Value>,
    cancellation: CancellationToken,
) -> Result<Value, PluginHostError> {
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    let service = port_forwards.ok_or_else(|| host_error(error_code::INTERNAL_ERROR))?;
    let forward_id = required_clean_string(object, "forwardId")?;
    let timeout_ms = optional_u64(object, "timeoutMs")?
        .unwrap_or(DEFAULT_PORT_FORWARD_STOP_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
    let deadline = TokioInstant::now() + Duration::from_millis(timeout_ms);
    match tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Err(host_error(error_code::CANCELLED)),
        result = service.stop_for_owner_until(&forward_id, plugin, Some(generation), deadline) => result,
    } {
        Ok(()) => Ok(json!({
            "forwardId": forward_id,
            "closed": true,
        })),
        Err(error) if error.public_code() == PublicErrorCode::NotFound => {
            Err(host_error(error_code::STALE))
        }
        Err(error) => Err(map_app_error(error)),
    }
}

/// Cascade stops forwarding of own ports that meet the generation limit under the specified plugin within the absolute deadline. This does not affect the forwarding instances of the UI or other plugins/new generations.
///
/// @author kongweiguang
pub(super) async fn cleanup_plugin_port_forwards_until(
    port_forwards: Option<&PortForwardService>,
    plugin: &PluginId,
    max_generation: Option<u64>,
    deadline: TokioInstant,
) -> AppResult<usize> {
    let Some(service) = port_forwards else {
        return Ok(0);
    };
    service
        .cleanup_plugin_forwards_until(plugin, max_generation, deadline)
        .await
}

/// When the host exits or performs batch cleanup, stop all port forwarding instances held by plugins at the absolute deadline. This will not affect the UI/MCP forwarding.
///
/// @author kongweiguang
pub(super) async fn cleanup_all_plugin_port_forwards_until(
    port_forwards: Option<&PortForwardService>,
    deadline: TokioInstant,
) -> AppResult<usize> {
    let Some(service) = port_forwards else {
        return Ok(0);
    };
    service.cleanup_all_plugin_forwards_until(deadline).await
}

/// Consume the SSH exec output stream until a real exit event occurs, to prevent blocking of the remote channel during output truncation or half-closure.
///
/// @author kongweiguang
async fn collect_ssh_output(
    stream: &mut CommandStreamHandle,
    max_output_bytes: usize,
    started: Instant,
) -> AppResult<Value> {
    let mut stdout = StreamCapture::new(max_output_bytes);
    let mut stderr = StreamCapture::new(max_output_bytes);
    loop {
        match stream.next_event().await? {
            Some(CommandEvent::Stdout(bytes)) => stdout.push(&bytes),
            Some(CommandEvent::Stderr(bytes)) => stderr.push(&bytes),
            Some(CommandEvent::Exited { code, signal }) => {
                let exit_code = code.and_then(|value| i32::try_from(value).ok());
                let success = exit_code == Some(0) && signal.is_none();
                return Ok(json!({
                    "exitCode": exit_code,
                    "signal": signal,
                    "success": success,
                    "stdout": stdout.text(),
                    "stderr": stderr.text(),
                    "stdoutTruncated": stdout.truncated(),
                    "stderrTruncated": stderr.truncated(),
                    "durationMs": started.elapsed().as_millis(),
                }));
            }
            None => {
                return Err(AppError::infrastructure(
                    "SSH command stream ended before exit status",
                ));
            }
        }
    }
}

/// Reclaim both the exec channel and independent SSH leases using the same absolute expiration period.
///
/// @author kongweiguang
async fn close_stream_and_lease(
    stream: &mut CommandStreamHandle,
    lease: &RemoteConnectionLease,
    reason: &'static str,
) {
    let deadline = TokioInstant::now() + SSH_CLOSE_TIMEOUT;
    if let Err(error) = stream.close_until(deadline).await {
        tracing::warn!(%error, "插件 ssh.exec channel 关闭失败");
    }
    if let Err(error) = lease.close_until(deadline, reason).await {
        tracing::warn!(%error, "插件 ssh.exec lease 关闭失败");
    }
}

/// Close the independent SSH lease at the failure point where the exec channel could not be opened.
///
/// @author kongweiguang
async fn close_lease(lease: &RemoteConnectionLease, reason: &'static str) {
    let deadline = TokioInstant::now() + SSH_CLOSE_TIMEOUT;
    if let Err(error) = lease.close_until(deadline, reason).await {
        tracing::warn!(%error, "插件 ssh.exec lease 关闭失败");
    }
}

/// Apply the escaped working directory marked with single quotes as the prefix of remote shell commands.
///
/// @author kongweiguang
fn apply_working_directory(script: String, cwd: Option<&str>) -> AppResult<String> {
    let Some(cwd) = cwd else {
        return Ok(script);
    };
    let escaped = cwd.replace('\'', "'\\''");
    Ok(format!("cd -- '{escaped}' && {script}"))
}

/// Constructed `FileEndpoint::Remote`; reject invalid paths that contain empty strings or characters that serve as control characters.
///
/// @author kongweiguang
fn remote_endpoint(host_id: &HostId, raw_path: &str) -> Result<FileEndpoint, PluginHostError> {
    let normalized = raw_path.replace('\\', "/");
    let path =
        RemotePath::parse(&normalized).map_err(|_| host_error(error_code::INVALID_PARAMS))?;
    Ok(FileEndpoint::Remote {
        host_id: host_id.clone(),
        path,
    })
}

/// Extract the standard path texts of various `FileEndpoint` elements, which will be used in the response.
///
/// @author kongweiguang
fn endpoint_path_str(endpoint: &FileEndpoint) -> String {
    match endpoint {
        FileEndpoint::Remote { path, .. } | FileEndpoint::Container { path, .. } => {
            path.as_str().to_owned()
        }
        FileEndpoint::Local { path } => path.to_string_lossy().into_owned(),
    }
}

/// Project `FileRevision` as a standard CamelCase JSON format.
///
/// @author kongweiguang
fn encode_revision(revision: &FileRevision) -> Value {
    json!({
        "size": revision.size,
        "modified": revision.modified,
        "permissions": revision.permissions,
        "contentDigest": revision.content_digest,
    })
}

/// The concurrency strategy for SFTP writes has been optimized. It is now ensured that conflicting policy fields are not allowed to be submitted simultaneously.
///
/// @author kongweiguang
fn parse_write_strategy(object: &Map<String, Value>) -> Result<WriteTextStrategy, PluginHostError> {
    let create_only = match object.get("createOnly") {
        None => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?,
    };
    let overwrite = match object.get("overwrite") {
        None => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?,
    };
    let expected = object.get("expectedRevision");
    if create_only && overwrite {
        return Err(host_error(error_code::INVALID_PARAMS));
    }
    if expected.is_some() && (create_only || overwrite) {
        return Err(host_error(error_code::INVALID_PARAMS));
    }
    if let Some(expected) = expected {
        let rev = expected
            .as_object()
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
        let size = rev
            .get("size")
            .and_then(Value::as_u64)
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
        let modified = optional_clean_string(rev, "modified")?;
        let permissions = match rev.get("permissions") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .and_then(|num| u32::try_from(num).ok())
                    .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?,
            ),
        };
        let content_digest = optional_clean_string(rev, "contentDigest")?;
        return Ok(WriteTextStrategy::CompareRevision(FileRevision {
            size,
            modified,
            permissions,
            content_digest,
        }));
    }
    if overwrite {
        Ok(WriteTextStrategy::ExplicitOverwrite)
    } else {
        Ok(WriteTextStrategy::CreateNew)
    }
}

/// Construct and verify `PortForwardConfig` from the JSON object.
///
/// @author kongweiguang
fn parse_port_forward_config(
    object: &Map<String, Value>,
) -> Result<PortForwardConfig, PluginHostError> {
    let host_id = parse_host_id(object)?;
    let kind_str = object
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
    let mut kind = match kind_str {
        "local" => ForwardKind::Local,
        "remote" => ForwardKind::Remote,
        "dynamic" => ForwardKind::Dynamic,
        "remoteDynamic" => ForwardKind::RemoteDynamic,
        _ => return Err(host_error(error_code::INVALID_PARAMS)),
    };
    let source_port = object
        .get("sourcePort")
        .and_then(Value::as_u64)
        .and_then(|port| u16::try_from(port).ok())
        .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
    let proxy_protocol = match object.get("proxyProtocol").and_then(Value::as_str) {
        None => None,
        Some("socks5") => Some(ProxyProtocol::Socks5),
        Some(_) => return Err(host_error(error_code::INVALID_PARAMS)),
    };
    let target_host = optional_clean_string(object, "targetHost")?;
    let target_port = match object.get("targetPort") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
                .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?,
        ),
    };
    if kind == ForwardKind::Remote
        && proxy_protocol == Some(ProxyProtocol::Socks5)
        && target_host.is_none()
        && target_port.is_none()
    {
        kind = ForwardKind::RemoteDynamic;
    }
    let is_remote = matches!(kind, ForwardKind::Remote | ForwardKind::RemoteDynamic);
    let preferred_bind = if is_remote {
        optional_clean_string(object, "remoteBindHost")?
    } else {
        optional_clean_string(object, "localBindHost")?
    };
    let bind_host = match preferred_bind {
        Some(host) => host,
        None => optional_clean_string(object, "bindHost")?.unwrap_or_else(|| "127.0.0.1".into()),
    };
    let bind = ForwardEndpoint::new(bind_host, source_port)
        .map_err(|_| host_error(error_code::INVALID_PARAMS))?;
    let dynamic = matches!(kind, ForwardKind::Dynamic | ForwardKind::RemoteDynamic);
    if dynamic && (target_host.is_some() || target_port.is_some()) {
        return Err(host_error(error_code::INVALID_PARAMS));
    }
    let destination = if dynamic {
        None
    } else {
        let host = target_host.ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
        let port = target_port.ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
        Some(ForwardEndpoint::new(host, port).map_err(|_| host_error(error_code::INVALID_PARAMS))?)
    };
    let name =
        optional_clean_string(object, "name")?.unwrap_or_else(|| format!("{kind:?} {source_port}"));
    let proxy_apply_scope = match object.get("proxyApplyScope").and_then(Value::as_str) {
        None | Some("none") => ProxyApplyScope::None,
        Some("currentTerminal") => ProxyApplyScope::CurrentTerminal,
        Some("futureTerminals") => ProxyApplyScope::FutureTerminals,
        Some("userProfile") => ProxyApplyScope::UserProfile,
        Some("toolOnly") => ProxyApplyScope::ToolOnly,
        Some(_) => return Err(host_error(error_code::INVALID_PARAMS)),
    };
    let remote_access_scope = match object.get("remoteAccessScope").and_then(Value::as_str) {
        None => None,
        Some("loopback") => Some(RemoteAccessScope::Loopback),
        Some("privateNetwork") => Some(RemoteAccessScope::PrivateNetwork),
        Some("allInterfaces") => Some(RemoteAccessScope::AllInterfaces),
        Some("custom") => Some(RemoteAccessScope::Custom),
        Some(_) => return Err(host_error(error_code::INVALID_PARAMS)),
    };
    let config = PortForwardConfig {
        host_id,
        name,
        kind,
        bind,
        destination,
        proxy_protocol: if dynamic {
            Some(ProxyProtocol::Socks5)
        } else {
            proxy_protocol
        },
        remote_access_scope,
        proxy_apply_scope,
    };
    config
        .validate()
        .map_err(|_| host_error(error_code::INVALID_PARAMS))?;
    Ok(config)
}

/// Encode `PortForwardSnapshot` into a masked protocol JSON format.
///
/// @author kongweiguang
fn encode_port_forward_snapshot(snapshot: PortForwardSnapshot) -> Result<Value, PluginHostError> {
    let forward = snapshot.forward;
    Ok(json!({
        "id": forward.id,
        "config": serde_json::to_value(forward.config).map_err(|_| host_error(error_code::INTERNAL_ERROR))?,
        "state": serde_json::to_value(forward.state).map_err(|_| host_error(error_code::INTERNAL_ERROR))?,
        "actualBind": serde_json::to_value(snapshot.actual_bind).map_err(|_| host_error(error_code::INTERNAL_ERROR))?,
        "proxyUrl": snapshot.proxy_url,
        "proxyApplication": serde_json::to_value(snapshot.proxy_application).map_err(|_| host_error(error_code::INTERNAL_ERROR))?,
        "failureCode": snapshot.failure_code.map(|code| code.as_str()),
    }))
}

/// Parse the required parameter `hostId` and verify it according to domain rules.
///
/// @author kongweiguang
fn parse_host_id(object: &Map<String, Value>) -> Result<HostId, PluginHostError> {
    let raw = object
        .get("hostId")
        .and_then(Value::as_str)
        .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
    HostId::parse(raw).map_err(|_| host_error(error_code::INVALID_PARAMS))
}

/// Read the required field, which must be a non-empty string and free of any control characters.
///
/// @author kongweiguang
fn required_clean_string(
    object: &Map<String, Value>,
    key: &str,
) -> Result<String, PluginHostError> {
    optional_clean_string(object, key)?.ok_or_else(|| host_error(error_code::INVALID_PARAMS))
}

/// Read the optional string field that does not contain any control characters.
///
/// @author kongweiguang
fn optional_clean_string(
    object: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, PluginHostError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .filter(|text| !text.trim().is_empty() && !text.chars().any(char::is_control))
            .map(|text| Some(text.to_owned()))
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS)),
    }
}

/// Read the specified shell command script. Newlines are allowed, but NUL characters and empty strings are not permitted.
///
/// @author kongweiguang
fn optional_script(
    object: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, PluginHostError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let text = value
                .as_str()
                .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
            if text.contains('\0') {
                return Err(host_error(error_code::INVALID_PARAMS));
            }
            let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
            let trimmed = normalized.trim();
            if trimmed.is_empty() || trimmed.chars().count() > MAX_SSH_COMMAND_CHARS {
                return Err(host_error(error_code::INVALID_PARAMS));
            }
            Ok(Some(if trimmed.ends_with('\n') {
                trimmed.to_owned()
            } else {
                format!("{trimmed}\n")
            }))
        }
    }
}

/// Read an optional array of pure string parameters (parameters that do not contain control characters).
///
/// @author kongweiguang
fn optional_string_array(
    object: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, PluginHostError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_array()
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?
            .iter()
            .map(|item| {
                item.as_str()
                    .filter(|text| !text.chars().any(char::is_control))
                    .map(str::to_owned)
                    .ok_or_else(|| host_error(error_code::INVALID_PARAMS))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
    }
}

/// Reads a optional 64-bit unsigned integer.
///
/// @author kongweiguang
fn optional_u64(object: &Map<String, Value>, key: &str) -> Result<Option<u64>, PluginHostError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS)),
    }
}

/// Read the optional `usize` value.
///
/// @author kongweiguang
fn optional_usize(
    object: &Map<String, Value>,
    key: &str,
) -> Result<Option<usize>, PluginHostError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|number| usize::try_from(number).ok())
            .map(Some)
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS)),
    }
}
