//! 插件远程运维能力（`ssh.exec`、`sftp.*`、`port_forward.*`）到既有应用服务端口的安全桥接。
//!
//! 所有请求均受取消令牌、绝对截止时间和参数上限保护，绝不绕过应用层直接访问磁盘、Socket 或 Vault 明文。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex as StdMutex, PoisonError},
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

/// 追踪各插件启动并持有的端口转发实例集合，防止跨插件/跨 UI 越权停用并在进程退出时级联回收。
///
/// @author kongweiguang
#[derive(Clone, Default)]
pub(super) struct PluginForwardOwnership {
    owned: Arc<StdMutex<BTreeMap<PluginId, BTreeSet<String>>>>,
}

impl PluginForwardOwnership {
    /// 登记插件名下新建的端口转发实例；若同 ID 曾被他方持有并已重建，则同步转移归属。
    ///
    /// @author kongweiguang
    fn record(&self, plugin: &PluginId, forward_id: &str) {
        let mut owned = self.owned.lock().unwrap_or_else(PoisonError::into_inner);
        owned.retain(|owner, ids| {
            if owner != plugin {
                ids.remove(forward_id);
            }
            !ids.is_empty() || owner == plugin
        });
        owned
            .entry(plugin.clone())
            .or_default()
            .insert(forward_id.to_owned());
    }

    /// 校验指定端口转发是否归属于当前插件。
    ///
    /// @author kongweiguang
    fn owns(&self, plugin: &PluginId, forward_id: &str) -> bool {
        let owned = self.owned.lock().unwrap_or_else(PoisonError::into_inner);
        owned
            .get(plugin)
            .is_some_and(|ids| ids.contains(forward_id))
    }

    /// 在端口转发已确认停止或失联后移除归属登记。
    ///
    /// @author kongweiguang
    fn remove(&self, plugin: &PluginId, forward_id: &str) {
        let mut owned = self.owned.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(ids) = owned.get_mut(plugin) {
            ids.remove(forward_id);
            if ids.is_empty() {
                owned.remove(plugin);
            }
        }
    }

    /// 采集指定插件名下待级联停止的全部端口转发 ID 快照。
    ///
    /// @author kongweiguang
    fn ids_for_plugin(&self, plugin: &PluginId) -> Vec<String> {
        let owned = self.owned.lock().unwrap_or_else(PoisonError::into_inner);
        owned
            .get(plugin)
            .map(|ids| ids.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// 采集宿主内全部插件持有的端口转发 `(plugin, forward_id)` 清单。
    ///
    /// @author kongweiguang
    fn all_entries(&self) -> Vec<(PluginId, String)> {
        let owned = self.owned.lock().unwrap_or_else(PoisonError::into_inner);
        owned
            .iter()
            .flat_map(|(plugin, ids)| ids.iter().map(move |id| (plugin.clone(), id.clone())))
            .collect()
    }
}

struct StreamCapture {
    bytes: Vec<u8>,
    received: usize,
    limit: usize,
}

impl StreamCapture {
    /// 只缓存上限以内的输出，同时继续计数和排空远端流，避免背压阻塞 SSH channel。
    ///
    /// @author kongweiguang
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(limit.min(8 * 1024)),
            received: 0,
            limit,
        }
    }

    /// 记录观察到的总字节数，并仅保留安全上限内的片段。
    ///
    /// @author kongweiguang
    fn push(&mut self, bytes: &[u8]) {
        self.received = self.received.saturating_add(bytes.len());
        let remaining = self.limit.saturating_sub(self.bytes.len());
        let visible = bytes.len().min(remaining);
        self.bytes.extend_from_slice(&bytes[..visible]);
    }

    /// 返回实际截取内容是否发生过截断。
    ///
    /// @author kongweiguang
    fn truncated(&self) -> bool {
        self.received > self.bytes.len()
    }

    /// 仅在最终返回边界执行有损 UTF-8 解码。
    ///
    /// @author kongweiguang
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

/// 在受控截止时间与取消保护下通过 SSH 非交互通道执行单条受控命令。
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

/// 通过应用层 `FileService` 列举单层远端 SFTP 目录内容。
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

/// 通过应用层 `FileService` 读取有界远端 SFTP 文本文件及修订信息。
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

/// 通过应用层 `FileService` 写入远端 SFTP 文本文件，强制显式并发策略（新建/比较修订/显式覆盖）。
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

/// 列出当前由 `PortForwardService` 持有的端口转发实例快照。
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

/// 启动受控端口转发（支持按已保存 `definitionId` 或结构化配置启动），并在超时/取消时级联回收。
///
/// 启动成功后将 `forward.id` 登记到调用插件名下，供后续 `port_forward.stop` 鉴权与级联关闭使用。
///
/// @author kongweiguang
pub(super) async fn handle_port_forward_start(
    plugin: &PluginId,
    owned_forwards: &PluginForwardOwnership,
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
            result = timeout_at(deadline, service.start_definition(definition_id, op_cancel.clone())) => match result {
                Ok(Ok(snapshot)) => snapshot,
                Ok(Err(error)) => return Err(map_app_error(error)),
                Err(_) => {
                    op_cancel.cancel();
                    return Err(host_error(error_code::TIMEOUT));
                }
            }
        };
        owned_forwards.record(plugin, &snapshot.forward.id);
        return encode_port_forward_snapshot(snapshot);
    }

    let config = parse_port_forward_config(object)?;
    let snapshot = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            op_cancel.cancel();
            return Err(host_error(error_code::CANCELLED));
        }
        result = timeout_at(deadline, service.start(config, op_cancel.clone())) => match result {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(error)) => return Err(map_app_error(error)),
            Err(_) => {
                op_cancel.cancel();
                return Err(host_error(error_code::TIMEOUT));
            }
        }
    };
    owned_forwards.record(plugin, &snapshot.forward.id);
    encode_port_forward_snapshot(snapshot)
}

/// 停止指定 `forwardId` 的端口转发实例；严格校验所有权归属于当前插件，防止跨插件或跨 UI 越权停用。
///
/// @author kongweiguang
pub(super) async fn handle_port_forward_stop(
    plugin: &PluginId,
    owned_forwards: &PluginForwardOwnership,
    port_forwards: Option<&PortForwardService>,
    object: &Map<String, Value>,
    cancellation: CancellationToken,
) -> Result<Value, PluginHostError> {
    if cancellation.is_cancelled() {
        return Err(host_error(error_code::CANCELLED));
    }
    let service = port_forwards.ok_or_else(|| host_error(error_code::INTERNAL_ERROR))?;
    let forward_id = required_clean_string(object, "forwardId")?;
    if !owned_forwards.owns(plugin, &forward_id) {
        return Err(host_error(error_code::PERMISSION_DENIED));
    }
    match service.stop(&forward_id).await {
        Ok(()) => {
            owned_forwards.remove(plugin, &forward_id);
            Ok(json!({
                "forwardId": forward_id,
                "closed": true,
            }))
        }
        Err(error) => {
            if error.public_code() == PublicErrorCode::NotFound {
                owned_forwards.remove(plugin, &forward_id);
            }
            Err(map_app_error(error))
        }
    }
}

/// 在绝对截止时间内级联停止指定插件名下全部自有端口转发，不影响 UI 或其他插件的转发实例。
///
/// @author kongweiguang
pub(super) async fn cleanup_plugin_port_forwards_until(
    port_forwards: Option<&PortForwardService>,
    owned_forwards: &PluginForwardOwnership,
    plugin: &PluginId,
    deadline: TokioInstant,
) -> AppResult<usize> {
    let Some(service) = port_forwards else {
        return Ok(0);
    };
    let targets = owned_forwards
        .ids_for_plugin(plugin)
        .into_iter()
        .map(|forward_id| (plugin.clone(), forward_id))
        .collect();
    stop_owned_forwards_until(service, owned_forwards, targets, deadline).await
}

/// 在宿主退出或批量清理时按绝对截止时间停止所有插件持有的端口转发实例。
///
/// @author kongweiguang
pub(super) async fn cleanup_all_plugin_port_forwards_until(
    port_forwards: Option<&PortForwardService>,
    owned_forwards: &PluginForwardOwnership,
    deadline: TokioInstant,
) -> AppResult<usize> {
    let Some(service) = port_forwards else {
        return Ok(0);
    };
    let targets = owned_forwards.all_entries();
    stop_owned_forwards_until(service, owned_forwards, targets, deadline).await
}

/// 逐一关闭已筛选出的插件端口转发；超时或失败仍保留所有权以便后续重试，并回传首个错误。
///
/// @author kongweiguang
async fn stop_owned_forwards_until(
    service: &PortForwardService,
    owned_forwards: &PluginForwardOwnership,
    targets: Vec<(PluginId, String)>,
    deadline: TokioInstant,
) -> AppResult<usize> {
    let mut closed = 0;
    let mut first_error = None;
    for (plugin, forward_id) in targets {
        match timeout_at(deadline, service.stop(&forward_id)).await {
            Ok(Ok(())) => {
                owned_forwards.remove(&plugin, &forward_id);
                closed += 1;
            }
            Ok(Err(error)) if error.public_code() == PublicErrorCode::NotFound => {
                owned_forwards.remove(&plugin, &forward_id);
            }
            Ok(Err(error)) => {
                first_error.get_or_insert(error);
            }
            Err(_) => {
                first_error.get_or_insert_with(|| AppError::timeout("停止插件端口转发"));
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(closed),
    }
}

/// 消费 SSH exec 输出流直至真实退出事件，防止输出截断或半关闭时阻塞远端通道。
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

/// 用同一绝对关闭期限回收 exec channel 与独立 SSH lease。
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

/// 在未能打开 exec channel 的失败路径上关闭独立 SSH lease。
///
/// @author kongweiguang
async fn close_lease(lease: &RemoteConnectionLease, reason: &'static str) {
    let deadline = TokioInstant::now() + SSH_CLOSE_TIMEOUT;
    if let Err(error) = lease.close_until(deadline, reason).await {
        tracing::warn!(%error, "插件 ssh.exec lease 关闭失败");
    }
}

/// 将单引号转义后的工作目录应用到远程 shell 命令前缀。
///
/// @author kongweiguang
fn apply_working_directory(script: String, cwd: Option<&str>) -> AppResult<String> {
    let Some(cwd) = cwd else {
        return Ok(script);
    };
    let escaped = cwd.replace('\'', "'\\''");
    Ok(format!("cd -- '{escaped}' && {script}"))
}

/// 构造 `FileEndpoint::Remote`；拒绝空路径或包含控制字符的非法路径。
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

/// 提取各类 `FileEndpoint` 的规范路径文本用于响应投影。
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

/// 将 `FileRevision` 投影为标准 camelCase JSON。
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

/// 解析 SFTP 写入并发策略，禁止同时传入互相冲突的策略字段。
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

/// 从 JSON 对象构造并校验 `PortForwardConfig`。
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

/// 将 `PortForwardSnapshot` 编码为脱敏的协议 JSON。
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

/// 解析必填 `hostId` 参数并按领域规则校验。
///
/// @author kongweiguang
fn parse_host_id(object: &Map<String, Value>) -> Result<HostId, PluginHostError> {
    let raw = object
        .get("hostId")
        .and_then(Value::as_str)
        .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
    HostId::parse(raw).map_err(|_| host_error(error_code::INVALID_PARAMS))
}

/// 读取必填的非空无控制字符字符串字段。
///
/// @author kongweiguang
fn required_clean_string(
    object: &Map<String, Value>,
    key: &str,
) -> Result<String, PluginHostError> {
    optional_clean_string(object, key)?.ok_or_else(|| host_error(error_code::INVALID_PARAMS))
}

/// 读取可选非空无控制字符字符串字段。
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

/// 读取可选 shell 命令脚本（允许换行但拒绝 NUL 与空串）。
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

/// 读取可选纯字符串参数数组（拒绝控制字符）。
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

/// 读取可选无符号 64 位整数。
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

/// 读取可选 `usize` 数值。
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
