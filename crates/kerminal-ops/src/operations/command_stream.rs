//! Ops command bidirectional stream worker; stdout/stderr is bounded backpressure, and resource reclaiming is managed by the executor lifecycle.
//!
//! @author kongweiguang

use std::{
    io,
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};

use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::{CommandEvent, ConnectionIntent, ExecRequest, RemoteConnectionService},
    operations::{
        CommandExecutionLimits, CommandExecutionTarget, CommandInvocation, CommandStreamCompletion,
        CommandStreamEvent, CommandStreamExit, CommandStreamInputMessage, CommandStreamState,
    },
};
use kerminal_storage::process_tree::{
    ProcessTreeGuard,
    spawn::{ManagedTokioChild, ProcessSpawnOptions},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{ChildStdin, Command},
    sync::{mpsc, watch},
    time::{Instant, sleep_until, timeout_at},
};
use tokio_util::sync::CancellationToken;

const OUTPUT_CHUNK_BYTES: usize = 32 * 1024;
const STDERR_CAPTURE_MAX_BYTES: usize = 64 * 1024;
const CLEANUP_FALLBACK: Duration = Duration::from_secs(5);

/// Transfer the signals related to both directions and the lifecycle of the stream as a single set of ownership, thereby avoiding the need to separate cancel operations from completion acknowledgments.
struct StreamWorkerChannels {
    input: mpsc::Receiver<CommandStreamInputMessage>,
    output: mpsc::Sender<CommandStreamEvent>,
    cancellation: CancellationToken,
    cleanup_deadline: watch::Receiver<Option<Instant>>,
    completion_state: watch::Sender<CommandStreamState>,
}

/// The complete inputs required to start the worker. The channel and cancellation/deadline values must come from the same stream creation event.
pub(super) struct StreamWorkerRequest {
    pub(super) remote_connections: Arc<dyn RemoteConnectionService>,
    pub(super) target: CommandExecutionTarget,
    pub(super) invocation: CommandInvocation,
    pub(super) limits: CommandExecutionLimits,
    pub(super) input: mpsc::Receiver<CommandStreamInputMessage>,
    pub(super) output: mpsc::Sender<CommandStreamEvent>,
    pub(super) cancellation: CancellationToken,
    pub(super) cleanup_deadline: watch::Receiver<Option<Instant>>,
    pub(super) completion_state: watch::Sender<CommandStreamState>,
}

/// The caller transfers all the parameters related to the same stream at once. The “spawn owner” holds the permission until the receipt notification is sent, after which they release it.
///
/// @author kongweiguang
pub(super) async fn run_stream_worker(request: StreamWorkerRequest) -> CommandStreamCompletion {
    let StreamWorkerRequest {
        remote_connections,
        target,
        invocation,
        limits,
        input,
        output,
        cancellation,
        cleanup_deadline,
        completion_state,
    } = request;
    match target {
        CommandExecutionTarget::Local => {
            run_local(
                invocation,
                limits,
                input,
                output,
                cancellation,
                cleanup_deadline,
                completion_state,
            )
            .await
        }
        CommandExecutionTarget::Host(host_id) => {
            run_remote(
                remote_connections,
                host_id,
                invocation,
                limits,
                StreamWorkerChannels {
                    input,
                    output,
                    cancellation,
                    cleanup_deadline,
                    completion_state,
                },
            )
            .await
        }
    }
}

/// Background pipeline commands must not allow the creation of a Windows console. The creation
/// flags are merged through the wrapper to maintain the Job lifecycle. When spawning, the entire
/// process tree’s owner is obtained, and both the pipe and event backpressure share the command
/// deadline. Any direct child processes that exit first will be reclaimed first, followed by
/// continued draining to retain any written data.
///
/// @author kongweiguang
async fn run_local(
    invocation: CommandInvocation,
    limits: CommandExecutionLimits,
    mut input: mpsc::Receiver<CommandStreamInputMessage>,
    output: mpsc::Sender<CommandStreamEvent>,
    cancellation: CancellationToken,
    mut cleanup_deadline: watch::Receiver<Option<Instant>>,
    completion_state: watch::Sender<CommandStreamState>,
) -> CommandStreamCompletion {
    let mut command = Command::new(&invocation.program);
    command
        .args(&invocation.arguments)
        .envs(&invocation.environment)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let has_working_directory = invocation.working_directory.is_some();
    if let Some(directory) = invocation.working_directory {
        command.current_dir(directory);
    }
    let mut child = match ProcessTreeGuard::spawn_tokio(
        command,
        ProcessSpawnOptions {
            kill_on_drop: true,
            windows_creation_flags: if cfg!(windows) { 0x0800_0000 } else { 0 },
        },
    ) {
        Ok(child) => child,
        Err(source) => {
            return completion(
                Err(local_spawn_failure(
                    &invocation.program,
                    has_working_directory,
                    source,
                )),
                Ok(()),
            );
        }
    };
    let Some(mut stdin) = child.stdin().take() else {
        // During the initialization phase, it is not possible to establish a complete connection. Attempts to retry may be futile; therefore, processes like “finish” cannot be allowed to continue running.
        drop(output);
        let cleanup =
            retry_child_cleanup(&mut child, &mut cleanup_deadline, &completion_state).await;
        return completion(
            Err(AppError::infrastructure("本机命令标准输入管道不可用")),
            cleanup,
        );
    };
    let Some(mut stdout) = child.stdout().take() else {
        // When there are no output channels available, no events can be sent. In such cases, the output should be disconnected first, and then a bounded cleanup process can be initiated to handle any remaining tasks.
        drop(output);
        let cleanup =
            retry_child_cleanup(&mut child, &mut cleanup_deadline, &completion_state).await;
        return completion(
            Err(AppError::infrastructure("本机命令标准输出管道不可用")),
            cleanup,
        );
    };
    let Some(mut stderr) = child.stderr().take() else {
        // When there is a lack of a mechanism for reporting errors, event generation will also be stopped. This helps prevent failures in cleanup from being hidden by the “finish” action.
        drop(output);
        let cleanup =
            retry_child_cleanup(&mut child, &mut cleanup_deadline, &completion_state).await;
        return completion(
            Err(AppError::infrastructure("本机命令错误输出管道不可用")),
            cleanup,
        );
    };

    let writer_task_cancel = cancellation.clone();
    let mut writer = Some(tokio::spawn(async move {
        pump_local_input(&mut stdin, &mut input, writer_task_cancel).await
    }));
    let command_deadline = Instant::now() + limits.timeout;
    let capture_limit = limits.max_output_bytes.clamp(1, STDERR_CAPTURE_MAX_BYTES);
    let mut captured_stderr = Vec::new();
    let mut stderr_truncated = false;
    let mut stdout_done = false;
    let mut stderr_done = false;
    let mut status = None;
    let mut tree_terminated_after_parent_exit = false;
    let mut execution_error = None;
    let mut stdout_buffer = [0; OUTPUT_CHUNK_BYTES];
    let mut stderr_buffer = [0; OUTPUT_CHUNK_BYTES];

    while !(stdout_done && stderr_done && status.is_some()) {
        if status.is_some() && (!stdout_done || !stderr_done) && !tree_terminated_after_parent_exit
        {
            tree_terminated_after_parent_exit = true;
            if let Err(source) = child.terminate_tree_until(command_deadline).await {
                execution_error = Some(AppError::infrastructure_with_source(
                    "本机命令父进程退出后的后代回收失败",
                    source,
                ));
                break;
            }
        }

        tokio::select! {
            _ = cancellation.cancelled() => {
                execution_error = Some(AppError::cancelled("本机运维命令已取消"));
                break;
            }
            _ = sleep_until(command_deadline) => {
                cancellation.cancel();
                execution_error = Some(AppError::timeout("本机运维命令流"));
                break;
            }
            read = stdout.read(&mut stdout_buffer), if !stdout_done => match read {
                Ok(0) => stdout_done = true,
                Ok(count) => {
                    let event = CommandStreamEvent::Stdout(stdout_buffer[..count].to_vec());
                    if let Err(error) = send_output(&output, event, &cancellation, command_deadline).await {
                        execution_error = Some(error);
                        break;
                    }
                }
                Err(source) => {
                    execution_error = Some(AppError::infrastructure_with_source("本机命令 stdout 读取失败", source));
                    break;
                }
            },
            read = stderr.read(&mut stderr_buffer), if !stderr_done => match read {
                Ok(0) => stderr_done = true,
                Ok(count) => {
                    append_stderr_tail(&mut captured_stderr, &stderr_buffer[..count], capture_limit, &mut stderr_truncated);
                    let event = CommandStreamEvent::Stderr(stderr_buffer[..count].to_vec());
                    if let Err(error) = send_output(&output, event, &cancellation, command_deadline).await {
                        execution_error = Some(error);
                        break;
                    }
                }
                Err(source) => {
                    execution_error = Some(AppError::infrastructure_with_source("本机命令 stderr 读取失败", source));
                    break;
                }
            },
            result = child.wait(), if status.is_none() => match result {
                Ok(exit_status) => status = Some(exit_status),
                Err(source) => {
                    execution_error = Some(AppError::infrastructure_with_source("本机运维命令等待失败", source));
                    break;
                }
            },
        }
    }

    if execution_error.is_some() {
        cancellation.cancel();
    }
    cancellation.cancel();
    // After entering the resource cleanup process, which may involve multiple rounds of waiting, no more events will be written to the system. The queued events remain in the receiver until they are fully processed.
    drop(output);
    let terminate_tree =
        execution_error.is_some() || status.is_none() || !stdout_done || !stderr_done;
    let mut cleanup_attempt = 0_u64;
    loop {
        let deadline = resolve_cleanup_deadline(&mut cleanup_deadline);
        let cleanup_result = {
            let mut resources = LocalCleanupResources {
                child: &mut child,
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_done: &mut stdout_done,
                stderr_done: &mut stderr_done,
                status: &mut status,
                writer: &mut writer,
            };
            cleanup_local_resources(&mut resources, terminate_tree, deadline).await
        };
        match cleanup_result {
            Ok(diagnostics) => {
                for error in diagnostics {
                    tracing::warn!(
                        error_code = error.public_code().as_str(),
                        "本机运维命令清理中遇到可恢复诊断"
                    );
                }
                break;
            }
            Err(error) => {
                publish_cleanup_pending(&completion_state, &mut cleanup_attempt, error);
                wait_for_cleanup_retry(&mut cleanup_deadline).await;
            }
        }
    }
    let execution = if let Some(error) = execution_error {
        Err(error)
    } else {
        status
            .as_ref()
            .map(|status| CommandStreamExit {
                exit_code: status.code(),
                stderr: captured_stderr,
                stderr_truncated,
                input_complete: true,
            })
            .ok_or_else(|| AppError::infrastructure("本机命令缺少退出状态"))
    };
    completion(execution, Ok(()))
}

/// Use a separate task to write to stdin, and allow cancellation to interrupt blocking writes or semi-close stdin to proceed to bounded reclaim.
///
/// @author kongweiguang
async fn pump_local_input(
    stdin: &mut ChildStdin,
    input: &mut mpsc::Receiver<CommandStreamInputMessage>,
    cancellation: CancellationToken,
) -> AppResult<()> {
    loop {
        let message = tokio::select! {
            _ = cancellation.cancelled() => return Err(AppError::cancelled("本机命令 stdin 已取消")),
            message = input.recv() => message,
        };
        match message {
            Some(CommandStreamInputMessage::Data {
                bytes,
                acknowledgement,
            }) => {
                let result = tokio::select! {
                    _ = cancellation.cancelled() => return Err(AppError::cancelled("本机命令 stdin 已取消")),
                    result = stdin.write_all(&bytes) => {
                        result.map_err(|source| AppError::infrastructure_with_source("本机命令 stdin 写入失败", source))
                    },
                };
                let _ = acknowledgement.send(result.clone());
                result?;
            }
            Some(CommandStreamInputMessage::Close { acknowledgement }) => {
                let result = tokio::select! {
                    _ = cancellation.cancelled() => Err(AppError::cancelled("本机命令 stdin 关闭已取消")),
                    result = stdin.shutdown() => result.map_err(|source| {
                        AppError::infrastructure_with_source("本机命令 stdin 关闭失败", source)
                    }),
                };
                let _ = acknowledgement.send(result.clone());
                return result;
            }
            None => {
                return tokio::select! {
                    _ = cancellation.cancelled() => Err(AppError::cancelled("本机命令 stdin 关闭已取消")),
                    result = stdin.shutdown() => result.map_err(|source| {
                        AppError::infrastructure_with_source("本机命令 stdin 关闭失败", source)
                    }),
                };
            }
        }
    }
}

/// Remote commands follow the same security coding and independent leasing principles as profiles. Stream channels are transferred in groups to ensure unified cancellation and cleanup of deadlines.
///
/// @author kongweiguang
async fn run_remote(
    remote_connections: Arc<dyn RemoteConnectionService>,
    host_id: kerminal_domain::identity::HostId,
    invocation: CommandInvocation,
    limits: CommandExecutionLimits,
    channels: StreamWorkerChannels,
) -> CommandStreamCompletion {
    let StreamWorkerChannels {
        mut input,
        output,
        cancellation,
        mut cleanup_deadline,
        completion_state,
    } = channels;
    let lease = match remote_connections
        .connect(host_id, ConnectionIntent::Exec, cancellation.clone())
        .await
    {
        Ok(lease) => lease,
        Err(error) => return completion(Err(error), Ok(())),
    };
    let request = ExecRequest {
        program: invocation.program,
        args: invocation.arguments,
        environment: invocation.environment,
        working_directory: invocation.working_directory,
    };
    let mut stream = match lease.exec_stream(request, cancellation.clone()).await {
        Ok(stream) => stream,
        Err(error) => {
            // The exec channel was not successfully created. Only the attempt to close the lease will be repeated in the future. No additional events will be reported.
            drop(output);
            let mut attempt = 0_u64;
            loop {
                let deadline = resolve_cleanup_deadline(&mut cleanup_deadline);
                match lease
                    .close_until(deadline, "stream command start failed")
                    .await
                {
                    Ok(()) => return completion(Err(error), Ok(())),
                    Err(cleanup_error) => {
                        publish_cleanup_pending(&completion_state, &mut attempt, cleanup_error);
                        wait_for_cleanup_retry(&mut cleanup_deadline).await;
                    }
                }
            }
        }
    };
    let remote_input = stream.input_handle();
    let writer_task_cancel = cancellation.clone();
    let mut writer = Some(tokio::spawn(async move {
        pump_remote_input(remote_input, &mut input, writer_task_cancel).await
    }));
    let command_deadline = Instant::now() + limits.timeout;
    let capture_limit = limits.max_output_bytes.clamp(1, STDERR_CAPTURE_MAX_BYTES);
    let mut captured_stderr = Vec::new();
    let mut stderr_truncated = false;
    let mut exit_code = None;
    let mut received_exit = false;
    let mut execution_error = None;
    loop {
        let event = tokio::select! {
            _ = cancellation.cancelled() => {
                execution_error = Some(AppError::cancelled("SSH 运维命令已取消"));
                break;
            }
            _ = sleep_until(command_deadline) => {
                cancellation.cancel();
                execution_error = Some(AppError::timeout("SSH 运维命令流"));
                break;
            }
            event = stream.next_event() => match event {
                Ok(event) => event,
                Err(error) => {
                    execution_error = Some(error);
                    break;
                }
            }
        };
        let Some(event) = event else {
            if !received_exit {
                execution_error = Some(AppError::infrastructure("SSH 命令流在退出事件前结束"));
            }
            break;
        };
        let stream_event = match event {
            CommandEvent::Stdout(bytes) => Some(CommandStreamEvent::Stdout(bytes)),
            CommandEvent::Stderr(bytes) => {
                append_stderr_tail(
                    &mut captured_stderr,
                    &bytes,
                    capture_limit,
                    &mut stderr_truncated,
                );
                Some(CommandStreamEvent::Stderr(bytes))
            }
            CommandEvent::Exited { code, .. } => {
                if received_exit {
                    execution_error = Some(AppError::infrastructure("SSH 命令流重复发送退出状态"));
                    break;
                }
                received_exit = true;
                exit_code = code.and_then(|value| i32::try_from(value).ok());
                None
            }
        };
        if let Some(event) = stream_event
            && let Err(error) = send_output(&output, event, &cancellation, command_deadline).await
        {
            execution_error = Some(error);
            break;
        }
    }

    if execution_error.is_some() {
        cancellation.cancel();
    }
    cancellation.cancel();
    // The channel has stopped producing data. Closing the sender will allow “finish” to detect EOF and other status changes during the cleanup period.
    drop(output);
    let mut cleanup_attempt = 0_u64;
    loop {
        let deadline = resolve_cleanup_deadline(&mut cleanup_deadline);
        // The SSH channel is closed simultaneously with the independent lease. If there is a failure, both parties involved will remain on the worker node until the process can be resumed.
        let (stream_close, lease_close) = tokio::join!(
            stream.close_until(deadline),
            lease.close_until(deadline, "stream command complete"),
        );
        match combine_cleanup(stream_close, lease_close) {
            Ok(()) => {
                if let Some(writer_handle) = writer.as_mut() {
                    match timeout_at(deadline, join_remote_writer(writer_handle)).await {
                        Ok(()) => {
                            writer.take();
                            break;
                        }
                        Err(_) => {
                            publish_cleanup_pending(
                                &completion_state,
                                &mut cleanup_attempt,
                                AppError::timeout("SSH 运维命令 stdin worker 回收"),
                            );
                            wait_for_cleanup_retry(&mut cleanup_deadline).await;
                        }
                    }
                } else {
                    break;
                }
            }
            Err(error) => {
                publish_cleanup_pending(&completion_state, &mut cleanup_attempt, error);
                wait_for_cleanup_retry(&mut cleanup_deadline).await;
            }
        }
    }
    let execution = if let Some(error) = execution_error {
        Err(error)
    } else if received_exit {
        Ok(CommandStreamExit {
            exit_code,
            stderr: captured_stderr,
            stderr_truncated,
            input_complete: true,
        })
    } else {
        Err(AppError::infrastructure("SSH 命令流缺少退出状态"))
    };
    completion(execution, Ok(()))
}

/// Map the stdin message to a separate SSH writer; canceling will interrupt the writing process and cause the reader to remain in a semi-closed state. The reader is still responsible for draining the data until EOF.
///
/// @author kongweiguang
async fn pump_remote_input(
    remote_input: kerminal_application::connections::CommandInputHandle,
    input: &mut mpsc::Receiver<CommandStreamInputMessage>,
    cancellation: CancellationToken,
) -> AppResult<()> {
    loop {
        let message = tokio::select! {
            _ = cancellation.cancelled() => return Err(AppError::cancelled("SSH 命令 stdin 已取消")),
            message = input.recv() => message,
        };
        match message {
            Some(CommandStreamInputMessage::Data {
                bytes,
                acknowledgement,
            }) => {
                let result = tokio::select! {
                    _ = cancellation.cancelled() => return Err(AppError::cancelled("SSH 命令 stdin 已取消")),
                    result = remote_input.write_stdin(bytes) => result,
                };
                let _ = acknowledgement.send(result.clone());
                result?;
            }
            Some(CommandStreamInputMessage::Close { acknowledgement }) => {
                let result = tokio::select! {
                    _ = cancellation.cancelled() => Err(AppError::cancelled("SSH 命令 stdin 关闭已取消")),
                    result = remote_input.close_stdin() => result,
                };
                let _ = acknowledgement.send(result.clone());
                return result;
            }
            None => {
                return tokio::select! {
                    _ = cancellation.cancelled() => Err(AppError::cancelled("SSH 命令 stdin 关闭已取消")),
                    result = remote_input.close_stdin() => result,
                };
            }
        }
    }
}

/// Only the last few bytes are stored in the stderr response message; all remaining bytes are still sent to the UI or the transmission consumer.
fn append_stderr_tail(captured: &mut Vec<u8>, bytes: &[u8], limit: usize, truncated: &mut bool) {
    if bytes.len() >= limit {
        captured.clear();
        captured.extend_from_slice(&bytes[bytes.len() - limit..]);
        *truncated = true;
        return;
    }
    let excess = captured
        .len()
        .saturating_add(bytes.len())
        .saturating_sub(limit);
    if excess > 0 {
        captured.drain(..excess);
        *truncated = true;
    }
    captured.extend_from_slice(bytes);
}

/// While monitoring the cancel events and command absolute deadlines, queue backpressure should not prevent command timeouts from occurring.
///
/// @author kongweiguang
async fn send_output(
    sender: &mpsc::Sender<CommandStreamEvent>,
    event: CommandStreamEvent,
    cancellation: &CancellationToken,
    command_deadline: Instant,
) -> AppResult<()> {
    tokio::select! {
        _ = cancellation.cancelled() => Err(AppError::cancelled("运维命令输出消费已取消")),
        _ = sleep_until(command_deadline) => Err(AppError::timeout("运维命令输出队列")),
        result = sender.send(event) => result.map_err(|_| AppError::cancelled("运维命令输出端已关闭")),
    }
}

/// It is ensured that the direct child process exits within the absolute deadline by reconstructing the `wait()` future. No reliance is placed on SIGCHLD signals for revival of the process.
///
/// When `try_wait` of `process-wrap` returns ECHILD and there is no cache status, `Ok(None)` will
/// be returned. This cannot be used as a criterion for "exited". In contrast, tokio's `Child::wait`
/// first `inner.wait()` internally (writing to the `exit_status` cache in process-wrap when
/// successful), then proceeds through the platform's `wait_imp`. Ultimately, it still ends with
/// `try_wait` polling. Rebuilding the future every 10ms forces tokio Reaper to `try_wait` again.
/// Therefore, even if the SIGCHLD signal on macOS is missed, the exited child processes can still
/// be confirmed in the next round. The semantics and error classification of deadline remain
/// unchanged: timeout still returns `Timeout`, and waiting for failure still retains the underlying
/// source.
/// @author kongweiguang
async fn wait_child_until(
    child: &mut ManagedTokioChild,
    deadline: Instant,
) -> AppResult<ExitStatus> {
    const REAP_POLL_INTERVAL: Duration = Duration::from_millis(10);
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(AppError::timeout("本机命令子进程回收"));
        }
        let poll_deadline = (now + REAP_POLL_INTERVAL).min(deadline);
        tokio::select! {
            result = child.wait() => {
                return result.map_err(|source| {
                    AppError::infrastructure_with_source("本机运维命令回收失败", source)
                });
            }
            _ = sleep_until(poll_deadline) => {
                if Instant::now() >= deadline {
                    return Err(AppError::timeout("本机命令子进程回收"));
                }
            }
        }
    }
}

/// Failed to terminate the process tree. Instead, a fixed message with a system error code is displayed, making it easier for the CI tool to determine the correct errno value.
///
/// Only `ErrorKind` and `raw_os_error` are concatenated together. Both are stable system
/// identifiers/integers, containing no path, commands, or credentials information. Any underlying
/// errors are still recorded as sources, and other errors are not ignored.
///
/// @author kongweiguang
fn process_tree_termination_error(source: io::Error) -> AppError {
    let os = source
        .raw_os_error()
        .map_or_else(|| "none".to_owned(), |code| code.to_string());
    let detail = format!("kind={:?}, os={os}", source.kind());
    AppError::infrastructure_with_detail("本机命令进程树终止失败", detail, source)
}

/// Failed to initialize the pipeline. The managed child process and process tree are retained until explicitly waited for or reaped. Only after such actions will the worker’s permission be released.
async fn retry_child_cleanup(
    child: &mut ManagedTokioChild,
    cleanup_deadline: &mut watch::Receiver<Option<Instant>>,
    completion_state: &watch::Sender<CommandStreamState>,
) -> AppResult<()> {
    let mut attempt = 0_u64;
    loop {
        let deadline = resolve_cleanup_deadline(cleanup_deadline);
        let cleanup = async {
            child
                .terminate_tree_until(deadline)
                .await
                .map_err(process_tree_termination_error)?;
            wait_child_until(child, deadline).await?;
            Ok::<(), AppError>(())
        };
        match cleanup.await {
            Ok(()) => return Ok(()),
            Err(error) => {
                publish_cleanup_pending(completion_state, &mut attempt, error);
                wait_for_cleanup_retry(cleanup_deadline).await;
            }
        }
    }
}

/// The cleanup process always borrows the same child process, two pipes, and stdin worker, without transferring the resource ownership.
struct LocalCleanupResources<'a, Stdout, Stderr> {
    child: &'a mut ManagedTokioChild,
    stdout: &'a mut Stdout,
    stderr: &'a mut Stderr,
    stdout_done: &'a mut bool,
    stderr_done: &'a mut bool,
    status: &'a mut Option<std::process::ExitStatus>,
    writer: &'a mut Option<tokio::task::JoinHandle<AppResult<()>>>,
}

/// Attempt to clean up all the child/pipe/writer owners within a single absolute deadline. If this fails, the original worker will be used to retry the operation safely.
///
/// @author kongweiguang
async fn cleanup_local_resources<Stdout, Stderr>(
    resources: &mut LocalCleanupResources<'_, Stdout, Stderr>,
    terminate_tree: bool,
    deadline: Instant,
) -> AppResult<Vec<AppError>>
where
    Stdout: AsyncRead + Unpin,
    Stderr: AsyncRead + Unpin,
{
    let child = &mut *resources.child;
    let stdout = &mut *resources.stdout;
    let stderr = &mut *resources.stderr;
    let stdout_done = &mut *resources.stdout_done;
    let stderr_done = &mut *resources.stderr_done;
    let status = &mut *resources.status;
    let writer = &mut *resources.writer;
    let mut diagnostics = Vec::new();
    if terminate_tree {
        child
            .terminate_tree_until(deadline)
            .await
            .map_err(process_tree_termination_error)?;
    }
    if status.is_none() {
        *status = Some(wait_child_until(child, deadline).await?);
    }
    if !*stdout_done {
        match timeout_at(deadline, drain_pipe(stdout)).await {
            Err(_) => return Err(AppError::timeout("本机 stdout 管道回收")),
            Ok(Ok(())) => *stdout_done = true,
            Ok(Err(error)) => {
                diagnostics.push(error);
                *stdout_done = true;
            }
        }
    }
    if !*stderr_done {
        match timeout_at(deadline, drain_pipe(stderr)).await {
            Err(_) => return Err(AppError::timeout("本机 stderr 管道回收")),
            Ok(Ok(())) => *stderr_done = true,
            Ok(Err(error)) => {
                diagnostics.push(error);
                *stderr_done = true;
            }
        }
    }
    if let Some(handle) = writer.as_mut() {
        let result = timeout_at(deadline, join_local_writer(handle))
            .await
            .map_err(|_| AppError::timeout("本机命令 stdin worker 回收"))?;
        writer.take();
        if let Err(error) = result {
            diagnostics.push(error);
        }
    }
    Ok(diagnostics)
}

/// Every time the cleanup attempt fails, an attempt notification is sent out. The caller can then use this notification to notify the resource owner and schedule the next attempt at a later date.
fn publish_cleanup_pending(
    sender: &watch::Sender<CommandStreamState>,
    attempt: &mut u64,
    error: AppError,
) {
    *attempt = attempt.saturating_add(1);
    sender.send_replace(CommandStreamState::CleanupPending {
        attempt: *attempt,
        error,
    });
}

/// If the resource cleanup fails, the worker/permit will continue to exist until either the caller or the application shuts down, allowing a new absolute deadline to be set.
async fn wait_for_cleanup_retry(deadline: &mut watch::Receiver<Option<Instant>>) {
    if deadline.changed().await.is_err() {
        tokio::time::sleep(CLEANUP_FALLBACK).await;
    }
}

/// After cancellation, continue to drain the pipes left by the closed processes, to prevent child processes from exiting while they are still occupied by the pipes.
async fn drain_pipe<R>(reader: &mut R) -> AppResult<()>
where
    R: AsyncRead + Unpin,
{
    let mut buffer = [0; OUTPUT_CHUNK_BYTES];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "运维命令输出管道回收失败",
                    source,
                ));
            }
        }
    }
}

/// Reclaim the stdin worker; Canceling is to clean up the expected results of the path. Any other write operations or Join failures will be retained for diagnosis purposes.
///
/// @author kongweiguang
async fn join_local_writer(writer: &mut tokio::task::JoinHandle<AppResult<()>>) -> AppResult<()> {
    match writer.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) if error.public_code() == PublicErrorCode::Cancelled => Ok(()),
        Ok(Err(error)) => Err(error),
        Err(source) => Err(AppError::infrastructure_with_source(
            "本机运维命令 stdin worker 未正常结束",
            source,
        )),
    }
}

/// SSH errors related to pump operations do not cause the independent channels/leases to be interrupted. Logs only record static error categories, without providing information on the source of the errors.
async fn join_remote_writer(writer: &mut tokio::task::JoinHandle<AppResult<()>>) {
    match writer.await {
        Ok(Ok(())) => {}
        Ok(Err(error)) if error.public_code() == PublicErrorCode::Cancelled => {}
        Ok(Err(error)) => {
            tracing::warn!(
                error_code = error.public_code().as_str(),
                "SSH stdin pump 已终结并返回写入错误"
            );
        }
        Err(source) => {
            let failure_kind = if source.is_cancelled() {
                "cancelled"
            } else if source.is_panic() {
                "panic"
            } else {
                "other"
            };
            tracing::warn!(failure_kind, "SSH stdin pump 已终结但 join 返回异常");
        }
    }
}

/// If the caller has not provided a deadline, the fixed reclaim budget will be used for the error path of ordinary commands; the shutdown deadline is passed as it is.
fn resolve_cleanup_deadline(deadline: &mut watch::Receiver<Option<Instant>>) -> Instant {
    deadline
        .borrow_and_update()
        .unwrap_or_else(|| Instant::now() + CLEANUP_FALLBACK)
}

/// The completion of execution and cleaning results are transmitted separately. It is allowed for `close_until` to ignore the exit code, but it cannot ignore failures related to reclaiming resources.
fn completion(
    execution: AppResult<CommandStreamExit>,
    cleanup: AppResult<()>,
) -> CommandStreamCompletion {
    CommandStreamCompletion { execution, cleanup }
}

/// Also, errors that occur during operations like stream close, lease close, and writer join are retained.
fn combine_cleanup<T>(result: AppResult<T>, cleanup: AppResult<()>) -> AppResult<T> {
    match (result, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(operation), Err(cleanup)) => Err(operation.with_source(cleanup)),
    }
}

/// When there are errors during the startup of the packaging machine’s CLI, the infrastructure code and original source files are retained. Only those fixed prompts that can be safely confirmed as correct will be displayed.
///
/// @author kongweiguang
fn local_spawn_failure(program: &str, has_working_directory: bool, source: io::Error) -> AppError {
    let context = local_spawn_failure_context(program, has_working_directory, source.kind());
    AppError::infrastructure_with_source(context, source)
}

/// Only those errors related to Docker/Podman native CLI commands that have no ambiguity regarding the custom working directory are marked as recoverable errors.
///
/// For CWD, custom executable files, and other errors, continue using the original prompts. Do not display command parameters or local paths.
///
/// @author kongweiguang
fn local_spawn_failure_context(
    program: &str,
    has_working_directory: bool,
    error_kind: io::ErrorKind,
) -> &'static str {
    if has_working_directory {
        return "本机运维命令启动失败";
    }

    let (missing, denied) = match program {
        "docker" => (
            "无法找到或启动本机 Docker CLI（docker），请确认已安装且命令位于 PATH 中",
            "本机 Docker CLI（docker）启动被拒绝，请检查可执行权限或系统安全策略",
        ),
        "podman" => (
            "无法找到或启动本机 Podman CLI（podman），请确认已安装且命令位于 PATH 中",
            "本机 Podman CLI（podman）启动被拒绝，请检查可执行权限或系统安全策略",
        ),
        _ => return "本机运维命令启动失败",
    };

    match error_kind {
        io::ErrorKind::NotFound => missing,
        io::ErrorKind::PermissionDenied => denied,
        _ => "本机运维命令启动失败",
    }
}

#[cfg(test)]
#[path = "../../tests/support/command_spawn_error_context.rs"]
mod command_spawn_error_context_tests;
