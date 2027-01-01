//! Use cases for external commands in Docker and Podman.
//!
//! All runtime calls are sent to the command port via structured parameters. Interactive executions are handled by a shared session registry.
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};
use std::time::Duration;

use kerminal_domain::{
    operations::{
        ComposeAction, ComposeActionReceipt, ComposeMetadata, ComposeProjectTarget,
        ContainerAction, ContainerInspect, ContainerListQuery, ContainerMutationReceipt,
        ContainerRuntime, ContainerStats, ContainerStatus, ContainerSummary, ContainerTarget,
    },
    sessions::{
        ContainerSessionTarget as SessionContainerTarget, SessionInfo, SessionOwner, SessionTarget,
        TerminalSize,
    },
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    AppError, AppResult, PublicErrorCode,
    sessions::{CreateSessionRequest, SessionService},
};

use super::{
    CommandExecutionLimits, CommandExecutionTarget, CommandInvocation, OperationsCommandExecutor,
    execute_with_deadline, runtime_program,
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
const JSON_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const LOG_OUTPUT_LIMIT: usize = 2 * 1024 * 1024;

/// Docker/Podman runtime use cases; only remember the verified complete Compose targets, without holding processes or connections.
#[derive(Clone)]
pub struct ContainerRuntimeService {
    commands: Arc<dyn OperationsCommandExecutor>,
    sessions: Arc<dyn SessionService>,
    compose_projects: Arc<Mutex<Vec<ComposeProjectTarget>>>,
}

impl ContainerRuntimeService {
    /// The log PTY runs within the container host, to prevent the docker logs from being sent to the shell inside the container by mistake.
    /// @author kongweiguang
    pub async fn open_logs(
        &self,
        target: ContainerTarget,
        owner: SessionOwner,
        size: TerminalSize,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        validate_container_id(&target.container_id)?;
        let program = runtime_program(target.runtime).to_owned();
        let args = vec![
            "logs".to_owned(),
            "--tail".to_owned(),
            "200".to_owned(),
            "-f".to_owned(),
            target.container_id,
        ];
        let target = if let Some(host_id) = target.host_id {
            SessionTarget::Ssh(kerminal_domain::sessions::SshSessionTarget {
                host_id,
                working_directory: None,
                command: Some(kerminal_domain::sessions::SshInitialCommand::Process {
                    program,
                    args,
                }),
            })
        } else {
            SessionTarget::Local(kerminal_domain::sessions::LocalSessionTarget {
                program: program.into(),
                args: args.into_iter().map(Into::into).collect(),
                working_directory: None,
                environment: Default::default(),
            })
        };
        self.sessions
            .create_cancellable(
                CreateSessionRequest {
                    target,
                    owner,
                    size,
                    initial_palette: None,
                },
                cancellation,
            )
            .await
    }

    /// Inject the same structured command port and unique session registry to avoid read-write cycles on the container terminal.
    pub fn new(
        commands: Arc<dyn OperationsCommandExecutor>,
        sessions: Arc<dyn SessionService>,
    ) -> Self {
        Self {
            commands,
            sessions,
            compose_projects: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Parse the list according to the actual output format during execution. Abnormal or truncated outputs cannot be treated as an empty list.
    ///
    /// Docker outputs JSON objects line by line, while Podman 3.x outputs a JSON array. Therefore,
    /// the parsing process should be performed separately based on the selected runtime. This
    /// ensures that the first element of the Podman array, `[`, is not misinterpreted as an
    /// individual container object.
    ///
    /// @author kongweiguang
    pub async fn list(
        &self,
        query: ContainerListQuery,
        cancel: CancellationToken,
    ) -> AppResult<Vec<ContainerSummary>> {
        let mut arguments = vec!["ps".to_owned(), "--no-trunc".to_owned()];
        if query.include_stopped {
            arguments.push("--all".to_owned());
        }
        arguments.extend(["--format".to_owned(), "{{json .}}".to_owned()]);
        let host_id = query.host_id.clone();
        let output = self
            .execute_runtime(
                host_id.clone(),
                query.runtime,
                arguments,
                JSON_OUTPUT_LIMIT,
                cancel,
            )
            .await?;
        ensure_complete(&output)?;
        ensure_success(&output)?;
        let containers = parse_container_list_output(&output.stdout, host_id, query.runtime)?;
        for container in &containers {
            let Some(metadata) = container.compose.as_ref() else {
                continue;
            };
            let (Some(project), Some(working_dir)) =
                (metadata.project.as_ref(), metadata.working_dir.as_ref())
            else {
                continue;
            };
            let target = ComposeProjectTarget {
                host_id: container.target.host_id.clone(),
                runtime: container.target.runtime,
                project: project.clone(),
                working_dir: working_dir.clone(),
                config_files: metadata.config_files.clone(),
            };
            if validate_compose_target(&target).is_ok() {
                self.remember_compose_project(target)?;
            }
        }
        Ok(containers)
    }

    /// Returns the exact target location from the application sharing directory. After removal, the container can be restarted without using container tags. Paths are determined based on actual locations, not inferred from project names.
    pub fn known_compose_projects(
        &self,
        host_id: &Option<kerminal_domain::identity::HostId>,
        runtime: ContainerRuntime,
    ) -> AppResult<Vec<ComposeProjectTarget>> {
        let projects = self
            .compose_projects
            .lock()
            .map_err(|_| AppError::infrastructure("Compose 项目目录不可用"))?;
        Ok(projects
            .iter()
            .filter(|target| &target.host_id == host_id && target.runtime == runtime)
            .cloned()
            .collect())
    }

    /// Only complete and verified execution ranges are recorded. The order of configuration items is used to determine identity. Items with the same name cannot be merged.
    fn remember_compose_project(&self, target: ComposeProjectTarget) -> AppResult<()> {
        let mut projects = self
            .compose_projects
            .lock()
            .map_err(|_| AppError::infrastructure("Compose 项目目录不可用"))?;
        if !projects.contains(&target) {
            if projects.len() >= 2048 {
                return Err(AppError::conflict(
                    "Compose 项目目录已满，请重启后重新读取目标",
                ));
            }
            projects.push(target);
        }
        Ok(())
    }

    /// Read the complete inspect JSON data. The container identifier is first verified for consistency to avoid ambiguity between the flag parameters and path names.
    pub async fn inspect(
        &self,
        target: ContainerTarget,
        cancel: CancellationToken,
    ) -> AppResult<ContainerInspect> {
        validate_container_id(&target.container_id)?;
        let output = self
            .execute_runtime(
                target.host_id.clone(),
                target.runtime,
                vec![
                    "inspect".to_owned(),
                    "--type".to_owned(),
                    "container".to_owned(),
                    target.container_id.clone(),
                ],
                JSON_OUTPUT_LIMIT,
                cancel,
            )
            .await?;
        ensure_complete(&output)?;
        ensure_success(&output)?;
        let document: Value = serde_json::from_slice(&output.stdout)
            .map_err(|_| AppError::infrastructure("容器检查结果无法解析"))?;
        let item = document
            .as_array()
            .and_then(|items| items.first())
            .ok_or_else(|| AppError::not_found("容器不存在"))?;
        parse_container_inspect(item, target)
    }

    /// Read the statistics for a single instance, without initiating any background polling. This method serves as an additional security measure, particularly useful when dealing with precise cgroup v2 restrictions implemented using Podman.
    ///
    /// The remaining content of stderr should still represent the errors encountered during remote execution, to prevent any potential exposure of host-specific diagnostic information.
    pub async fn stats(
        &self,
        target: ContainerTarget,
        cancel: CancellationToken,
    ) -> AppResult<ContainerStats> {
        validate_container_id(&target.container_id)?;
        let output = self
            .execute_runtime(
                target.host_id.clone(),
                target.runtime,
                vec![
                    "stats".to_owned(),
                    "--no-stream".to_owned(),
                    "--format".to_owned(),
                    "{{json .}}".to_owned(),
                    target.container_id.clone(),
                ],
                JSON_OUTPUT_LIMIT,
                cancel,
            )
            .await?;
        ensure_complete(&output)?;
        ensure_stats_success(&output, target.runtime)?;
        let line = output
            .stdout
            .split(|byte| *byte == b'\n')
            .find(|line| !line.iter().all(u8::is_ascii_whitespace))
            .ok_or_else(|| AppError::not_found("容器统计结果为空"))?;
        let value: Value = serde_json::from_slice(line)
            .map_err(|_| AppError::infrastructure("容器统计结果无法解析"))?;
        Ok(ContainerStats {
            target,
            cpu_percent: json_string(&value, &["CPUPerc", "cpuPercent"]),
            memory_percent: json_string(&value, &["MemPerc", "memoryPercent"]),
            memory_usage: json_string(&value, &["MemUsage", "memoryUsage"]),
            network_io: json_string(&value, &["NetIO", "networkIO"]),
            block_io: json_string(&value, &["BlockIO", "blockIO"]),
            pids: json_string(&value, &["PIDs", "Pids", "pids"]),
            raw: String::from_utf8_lossy(line).into_owned(),
        })
    }

    /// querying logs with bounded tails; retaining both stdout and stderr separately, without mixing these two streams together into a single error stream.
    pub async fn logs(
        &self,
        target: ContainerTarget,
        tail_lines: u32,
        cancel: CancellationToken,
    ) -> AppResult<ContainerLogs> {
        validate_container_id(&target.container_id)?;
        let tail_lines = tail_lines.clamp(1, 10_000);
        let output = self
            .execute_runtime(
                target.host_id.clone(),
                target.runtime,
                vec![
                    "logs".to_owned(),
                    "--timestamps".to_owned(),
                    "--tail".to_owned(),
                    tail_lines.to_string(),
                    target.container_id.clone(),
                ],
                LOG_OUTPUT_LIMIT,
                cancel,
            )
            .await?;
        ensure_success(&output)?;
        Ok(ContainerLogs {
            target,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            truncated: output.truncated,
        })
    }

    /// Executing a finite lifecycle action; deleting a non-existent container is returned as idempotent with applied=false.
    pub async fn mutate(
        &self,
        target: ContainerTarget,
        action: ContainerAction,
        cancel: CancellationToken,
    ) -> AppResult<ContainerMutationReceipt> {
        self.mutate_with_force(target, action, true, cancel).await
    }

    /// When deleting a container, the forced flag is used as an explicit policy. Additionally, when the command response is lost, the caller must read-back the status first.
    pub async fn mutate_with_force(
        &self,
        target: ContainerTarget,
        action: ContainerAction,
        force: bool,
        cancel: CancellationToken,
    ) -> AppResult<ContainerMutationReceipt> {
        validate_container_id(&target.container_id)?;
        let mut arguments = match action {
            ContainerAction::Start => vec!["start".to_owned()],
            ContainerAction::Stop => vec!["stop".to_owned(), "--time".to_owned(), "10".to_owned()],
            ContainerAction::Restart => {
                vec!["restart".to_owned(), "--time".to_owned(), "10".to_owned()]
            }
            ContainerAction::Remove => {
                let mut arguments = vec!["rm".to_owned()];
                if force {
                    arguments.push("--force".to_owned());
                }
                arguments
            }
        };
        arguments.push(target.container_id.clone());
        let output = self
            .execute_runtime(
                target.host_id.clone(),
                target.runtime,
                arguments,
                64 * 1024,
                cancel,
            )
            .await
            .map_err(map_mutation_outcome_error)?;
        let missing_remove = action == ContainerAction::Remove
            && !output.stderr.is_empty()
            && String::from_utf8_lossy(&output.stderr)
                .to_ascii_lowercase()
                .contains("no such container");
        if output.exit_code != Some(0) && !missing_remove {
            return Err(AppError::remote_exit(output.exit_code));
        }
        Ok(ContainerMutationReceipt {
            target,
            action,
            applied: !missing_remove,
            refresh_required: true,
        })
    }

    /// For complete targets, execute Compose; for Stop, keep the container; for Down, remove both the container and the associated project network. No volume deletion parameters are involved in this operation.
    pub async fn compose_action(
        &self,
        target: ComposeProjectTarget,
        action: ComposeAction,
        cancel: CancellationToken,
    ) -> AppResult<ComposeActionReceipt> {
        validate_compose_target(&target)?;
        self.remember_compose_project(target.clone())?;
        let mut arguments = vec![
            "compose".to_owned(),
            "--project-name".to_owned(),
            target.project.clone(),
        ];
        for file in &target.config_files {
            arguments.extend(["--file".to_owned(), file.clone()]);
        }
        match action {
            ComposeAction::Up => arguments.extend(["up".to_owned(), "--detach".to_owned()]),
            ComposeAction::Stop => arguments.push("stop".to_owned()),
            ComposeAction::Down => arguments.push("down".to_owned()),
            ComposeAction::Restart => arguments.push("restart".to_owned()),
        }
        let output = execute_with_deadline(
            self.commands.as_ref(),
            target
                .host_id
                .clone()
                .map_or(CommandExecutionTarget::Local, CommandExecutionTarget::Host),
            CommandInvocation {
                program: runtime_program(target.runtime).to_owned(),
                arguments,
                environment: Default::default(),
                working_directory: Some(target.working_dir.clone()),
            },
            CommandExecutionLimits {
                timeout: Duration::from_secs(10 * 60),
                max_output_bytes: 2 * 1024 * 1024,
            },
            cancel,
        )
        .await
        .map_err(map_mutation_outcome_error)?;
        ensure_complete(&output)?;
        ensure_success(&output)?;
        Ok(ComposeActionReceipt {
            target,
            action,
            refresh_required: true,
        })
    }

    /// Create a cancelable container exec in the unique session registry; specifying target host_id=None clearly indicates that it is a local CLI.
    ///
    /// The cancel signal must be sent during the provider initialization process of SessionManager, to prevent any UI elements from becoming invalid after the PTY has been canceled.
    ///
    /// @author kongweiguang
    pub async fn open_exec(
        &self,
        target: ContainerTarget,
        command: Vec<String>,
        owner: SessionOwner,
        size: TerminalSize,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        validate_container_id(&target.container_id)?;
        if command.is_empty()
            || command
                .iter()
                .any(|part| part.is_empty() || part.chars().any(char::is_control))
        {
            return Err(AppError::invalid("容器 exec 命令无效"));
        }
        let session_target = SessionTarget::Container(SessionContainerTarget {
            host_id: target.host_id,
            runtime: target.runtime,
            container_id: target.container_id,
            command: command.into_iter().map(Into::into).collect(),
        });
        self.sessions
            .create_cancellable(
                CreateSessionRequest {
                    target: session_target,
                    owner,
                    size,
                    initial_palette: None,
                },
                cancellation,
            )
            .await
    }

    /// Call the fixed runtime program using argv; the host can be a local CLI or a saved SSH host.
    async fn execute_runtime(
        &self,
        host_id: Option<kerminal_domain::identity::HostId>,
        runtime: ContainerRuntime,
        arguments: Vec<String>,
        max_output_bytes: usize,
        cancel: CancellationToken,
    ) -> AppResult<super::CommandExecutionResult> {
        execute_with_deadline(
            self.commands.as_ref(),
            host_id.map_or(CommandExecutionTarget::Local, CommandExecutionTarget::Host),
            CommandInvocation::new(runtime_program(runtime), arguments),
            CommandExecutionLimits {
                timeout: COMMAND_TIMEOUT,
                max_output_bytes,
            },
            cancel,
        )
        .await
    }
}

/// After the command enters the runtime boundary, canceling, timeout, or connection failures may cause the receipt of submitted actions to be lost.
fn map_mutation_outcome_error(error: AppError) -> AppError {
    match error.public_code() {
        PublicErrorCode::Cancelled | PublicErrorCode::Timeout | PublicErrorCode::Infrastructure => {
            AppError::outcome_unknown_with_source(
                "容器变更结果未知，请先刷新容器状态再决定是否重试",
                error,
            )
        }
        _ => error,
    }
}

/// Tags are derived from runtime outputs. Only after verification based on structural checks can Compose working directories and configuration parameters be created.
fn validate_compose_target(target: &ComposeProjectTarget) -> AppResult<()> {
    if target.project.is_empty()
        || target.project.len() > 128
        || !target
            .project
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        || !is_absolute_compose_directory(&target.working_dir)
        || target.working_dir.len() > 4096
        || target.working_dir.chars().any(char::is_control)
        || target.config_files.is_empty()
        || target.config_files.len() > 32
        || target
            .config_files
            .iter()
            .any(|path| path.is_empty() || path.len() > 4096 || path.chars().any(char::is_control))
    {
        return Err(AppError::invalid("Compose 项目元数据无效"));
    }
    Ok(())
}

/// Tags must include an absolute execution directory. Cross-host references can use POSIX, drive letters, or UNC formats. However, relative paths are not allowed.
fn is_absolute_compose_directory(path: &str) -> bool {
    if path.starts_with('/') {
        return true;
    }
    let bytes = path.as_bytes();
    let drive_path = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\');
    let unc_path = path.strip_prefix("\\\\").is_some_and(|tail| {
        let mut parts = tail.split('\\').filter(|part| !part.is_empty());
        parts.next().is_some() && parts.next().is_some()
    });
    drive_path || unc_path
}

/// The container log stream maintains two output channels and a truncation marker, which can be displayed separately in the UI by the caller.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContainerLogs {
    pub target: ContainerTarget,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

/// Verifies the conservative character set used for representing container IDs/names, to avoid ambiguity in flag parsing and cross-platform path inputs.
fn validate_container_id(value: &str) -> AppResult<()> {
    let mut characters = value.chars();
    let valid_first = characters
        .next()
        .is_some_and(|character| character.is_ascii_alphanumeric());
    if !valid_first
        || value.len() > 128
        || !characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-')
        })
    {
        return Err(AppError::invalid("容器标识格式无效"));
    }
    Ok(())
}

/// Reject any structured output that cannot be fully processed, to avoid treating incomplete JSON data as successful results or valid states.
fn ensure_complete(output: &super::CommandExecutionResult) -> AppResult<()> {
    if output.truncated {
        Err(AppError::infrastructure("容器命令输出超过读取上限"))
    } else {
        Ok(())
    }
}

/// A non-zero exit code is returned as the result of the remote command execution. This ensures that failures due to Docker/Podman operations are properly reported.
fn ensure_success(output: &super::CommandExecutionResult) -> AppResult<()> {
    if output.exit_code == Some(0) {
        Ok(())
    } else {
        Err(AppError::remote_exit(output.exit_code))
    }
}

/// Only translate the specific text "Podman has confirmed cgroup v2" into English. For other exits, still maintain the remote exit contract.
///
/// The remote stderr is unreliable and may contain host information; only a fixed prefix of the CLI
/// is allowed, followed by an exact match of the diagnostic text. The exit code classification is
/// retained, and the public description is fixed, with no display or search of any remote stderr.
/// The `RemoteExit` machine code is retained, allowing the desktop and MCP callers to avoid
/// migrating existing branch contracts.
/// @author kongweiguang
fn ensure_stats_success(
    output: &super::CommandExecutionResult,
    runtime: ContainerRuntime,
) -> AppResult<()> {
    if output.exit_code == Some(0) {
        return Ok(());
    }

    let mut stderr = output.stderr.as_slice();
    while stderr
        .last()
        .is_some_and(|byte| matches!(*byte, b'\r' | b'\n'))
    {
        stderr = &stderr[..stderr.len() - 1];
    }
    let stderr = stderr.strip_prefix(b"Error: ").unwrap_or(stderr);
    if runtime == ContainerRuntime::Podman
        && output.exit_code == Some(125)
        && stderr == b"Container stats resource only available for cgroup v2"
    {
        let source = AppError::remote_exit(Some(125));
        return Err(AppError::DiagnosticSource {
            code: PublicErrorCode::RemoteExit,
            message: "Podman 容器统计不可用：该环境需要 cgroup v2",
            source: Arc::new(source),
        });
    }

    Err(AppError::remote_exit(output.exit_code))
}

/// Format the object using Docker, or use Podman to create summaries based on the actual field structure of the object. `ListContainer`
///
/// @author kongweiguang
fn parse_container_summary(
    value: &Value,
    host_id: Option<kerminal_domain::identity::HostId>,
    runtime: ContainerRuntime,
) -> AppResult<ContainerSummary> {
    if !value.is_object() {
        return Err(container_list_shape_error());
    }
    let (id, name, image, status_text, labels, ports) = match runtime {
        ContainerRuntime::Docker => (
            required_json_string(value, "ID")?,
            required_json_string(value, "Names")?,
            required_json_string(value, "Image")?,
            required_json_string(value, "Status")?,
            parse_docker_labels(required_json_string(value, "Labels")?.as_str())?,
            parse_docker_ports(required_json_string(value, "Ports")?.as_str()),
        ),
        ContainerRuntime::Podman => (
            required_json_string(value, "Id")?,
            parse_podman_names(value.get("Names").ok_or_else(container_list_shape_error)?)?,
            required_json_string(value, "Image")?,
            required_json_string(value, "Status")?,
            parse_podman_labels(value.get("Labels").ok_or_else(container_list_shape_error)?)?,
            parse_podman_ports(value.get("Ports").ok_or_else(container_list_shape_error)?)?,
        ),
    };
    validate_container_id(&id)?;
    let compose = compose_metadata(&labels);
    Ok(ContainerSummary {
        target: ContainerTarget {
            host_id,
            runtime,
            container_id: id.clone(),
        },
        short_id: id.chars().take(12).collect(),
        name,
        image,
        status: parse_container_status(&status_text),
        status_text,
        ports,
        labels,
        compose,
    })
}

/// Docker outputs each summary as a single line of data, while Podman outputs the same command as a complete array of objects.
///
/// Empty results are handled as legitimate empty outputs under both operating conditions. Any
/// non-empty, abnormal records will cause the entire list to fail. This prevents partial parsing
/// from masking the fact that certain containers or fields have been lost.
///
/// @author kongweiguang
fn parse_container_list_output(
    output: &[u8],
    host_id: Option<kerminal_domain::identity::HostId>,
    runtime: ContainerRuntime,
) -> AppResult<Vec<ContainerSummary>> {
    if output.iter().all(u8::is_ascii_whitespace) {
        return Ok(Vec::new());
    }
    match runtime {
        ContainerRuntime::Docker => output
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
            .map(|line| {
                let value: Value = serde_json::from_slice(line)
                    .map_err(|_| AppError::infrastructure("Docker 容器列表行无法解析"))?;
                parse_container_summary(&value, host_id.clone(), runtime)
            })
            .collect(),
        ContainerRuntime::Podman => {
            let value: Value = serde_json::from_slice(output)
                .map_err(|_| AppError::infrastructure("Podman 容器列表无法解析"))?;
            let rows = value.as_array().ok_or_else(container_list_shape_error)?;
            rows.iter()
                .map(|row| parse_container_summary(row, host_id.clone(), runtime))
                .collect()
        }
    }
}

/// Read the required string from the list object. If the type does not match, an incomplete summary will be rejected.
///
/// @author kongweiguang
fn required_json_string(value: &Value, key: &str) -> AppResult<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(container_list_shape_error)
}

/// There is an error in the structure of the unified list. Please ensure that the original output content is not displayed in a way that could cause confusion for users.
///
/// @author kongweiguang
fn container_list_shape_error() -> AppError {
    AppError::infrastructure("容器列表字段格式无效")
}

/// Podman `ListContainer.Names` is an array of strings; all names are retained in the order they appear on the interface summary.
///
/// @author kongweiguang
fn parse_podman_names(value: &Value) -> AppResult<String> {
    let names = value
        .as_array()
        .ok_or_else(container_list_shape_error)?
        .iter()
        .map(|name| {
            name.as_str()
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .ok_or_else(container_list_shape_error)
        })
        .collect::<AppResult<Vec<_>>>()?;
    if names.is_empty() {
        return Err(container_list_shape_error());
    }
    Ok(names.join(", "))
}

/// The Podman list, as well as the inspect function for both types of runtimes, return labels in the form of maps. An empty map or nil map corresponds to an empty label.
///
/// @author kongweiguang
fn parse_podman_labels(value: &Value) -> AppResult<Vec<(String, String)>> {
    let Some(labels) = value.as_object() else {
        return if value.is_null() {
            Ok(Vec::new())
        } else {
            Err(container_list_shape_error())
        };
    };
    let mut parsed = labels
        .iter()
        .map(|(key, value)| {
            value
                .as_str()
                .map(|value| (key.clone(), value.to_owned()))
                .ok_or_else(container_list_shape_error)
        })
        .collect::<AppResult<Vec<_>>>()?;
    parsed.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(parsed)
}

/// Docker's `ps --format` displays labels as comma-separated strings. Without separating segments,
/// they are simply appended to the previous label value, ensuring that commas in the Compose
/// configuration file paths are preserved.
///
/// @author kongweiguang
fn parse_docker_labels(value: &str) -> AppResult<Vec<(String, String)>> {
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let mut parsed = Vec::new();
    let mut current: Option<(String, String)> = None;
    for part in value.split(',') {
        if let Some((key, label_value)) = part.split_once('=') {
            if key.is_empty() {
                return Err(container_list_shape_error());
            }
            if let Some(previous) = current.replace((key.to_owned(), label_value.to_owned())) {
                parsed.push(previous);
            }
        } else if let Some((_, label_value)) = current.as_mut() {
            label_value.push(',');
            label_value.push_str(part);
        } else {
            return Err(container_list_shape_error());
        }
    }
    if let Some(last) = current {
        parsed.push(last);
    }
    parsed.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(parsed)
}

/// Docker’s ports are presented in a formatted text format, with each binding listed separately, separated by commas and spaces.
///
/// @author kongweiguang
fn parse_docker_ports(value: &str) -> Vec<String> {
    if value.is_empty() {
        Vec::new()
    } else {
        value.split(", ").map(str::to_owned).collect()
    }
}

/// Podman's ports are nullable `[]ocicni.PortMapping`; they are mapped to corresponding JSON fields according to the specifications in 3.4.4.
///
/// @author kongweiguang
fn parse_podman_ports(value: &Value) -> AppResult<Vec<String>> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    value
        .as_array()
        .ok_or_else(container_list_shape_error)?
        .iter()
        .map(parse_podman_port)
        .collect()
}

/// Format the Podman CNI port mapping as a list of summaries. Empty hostIP values will be represented as 0.0.0.0 during runtime. IPv6 addresses are denoted by brackets.
///
/// If a field is missing or its type is incorrect, the entire record will be rejected, preventing any potential loss of port bindings.
///
/// @author kongweiguang
fn parse_podman_port(value: &Value) -> AppResult<String> {
    let integer = |key| {
        value
            .get(key)
            .and_then(Value::as_i64)
            .filter(|port| (0..=u16::MAX as i64).contains(port))
            .map(|port| port.to_string())
            .ok_or_else(container_list_shape_error)
    };
    let host_port = integer("hostPort")?;
    let container_port = integer("containerPort")?;
    let host_ip = required_json_string(value, "hostIP")?;
    let protocol = required_json_string(value, "protocol")?;
    if protocol.is_empty() {
        return Err(container_list_shape_error());
    }
    let formatted_host = if host_ip.is_empty() {
        "0.0.0.0".to_owned()
    } else if host_ip.contains(':') && !host_ip.starts_with('[') {
        format!("[{host_ip}]")
    } else {
        host_ip
    };
    let binding = format!("{formatted_host}:{host_port}");
    Ok(format!("{binding}->{container_port}/{protocol}"))
}

/// By examining all the fields required for the complete inspection of the structure mapping UI, we
/// keep the command array separate from the shell text. The tags and other details are shared in
/// this inspection report to avoid combining data from different generations that may have expired.
fn parse_container_inspect(value: &Value, target: ContainerTarget) -> AppResult<ContainerInspect> {
    let config = value.get("Config").unwrap_or(&Value::Null);
    let state = value.get("State").unwrap_or(&Value::Null);
    let id = json_string(value, &["Id", "ID"])
        .ok_or_else(|| AppError::infrastructure("容器检查缺少标识"))?;
    let name = json_string(value, &["Name"])
        .unwrap_or_else(|| target.container_id.clone())
        .trim_start_matches('/')
        .to_owned();
    Ok(ContainerInspect {
        target,
        id,
        name,
        image: json_string(config, &["Image"]).unwrap_or_default(),
        status: json_string(state, &["Status"]).unwrap_or_default(),
        running: state
            .get("Running")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        created: json_string(value, &["Created"]),
        started_at: json_string(state, &["StartedAt"]),
        finished_at: json_string(state, &["FinishedAt"]),
        entrypoint: json_array_strings(config, "Entrypoint"),
        command: json_array_strings(config, "Cmd"),
        working_dir: json_string(config, &["WorkingDir"]),
        user: json_string(config, &["User"]),
        ports: value
            .pointer("/NetworkSettings/Ports")
            .and_then(Value::as_object)
            .map(|ports| ports.keys().cloned().collect())
            .unwrap_or_default(),
        networks: value
            .pointer("/NetworkSettings/Networks")
            .and_then(Value::as_object)
            .map(|networks| networks.keys().cloned().collect())
            .unwrap_or_default(),
        labels: parse_podman_labels(config.get("Labels").unwrap_or(&Value::Null))?,
    })
}

/// Converts individual statistics from Docker/Podman into readable text format. Does not calculate values for non-existent metrics.
fn json_string(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value.get(*key).and_then(|field| match field {
            Value::String(value) => Some(value.clone()),
            Value::Number(value) => Some(value.to_string()),
            _ => None,
        })
    })
}

/// Read the argv array specified in the configuration. Non-string items will be ignored, and any nested JSON data will not be converted into commands.
fn json_array_strings(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// Construct the projection from the Compose standard tags, without relying on the local cache of
/// the Compose process. Standard project.config_files take precedence; older tags are only used as
/// a fallback option to avoid losing the YAML management entry for the actual project.
fn compose_metadata(labels: &[(String, String)]) -> Option<ComposeMetadata> {
    let get = |key: &str| {
        labels
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
    };
    let project = get("com.docker.compose.project");
    let service = get("com.docker.compose.service");
    if project.is_none() && service.is_none() {
        return None;
    }
    let config_files = get("com.docker.compose.project.config_files")
        .or_else(|| get("com.docker.compose.config_files"))
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_owned)
                .collect::<Vec<String>>()
        })
        .unwrap_or_default();
    let config_paths = config_files.clone();
    Some(ComposeMetadata {
        project,
        service,
        working_dir: get("com.docker.compose.project.working_dir"),
        config_files,
        config_paths,
        container_number: get("com.docker.compose.container-number"),
        oneoff: get("com.docker.compose.oneoff")
            .is_some_and(|value| value.eq_ignore_ascii_case("true")),
    })
}

/// Common runtime states are mapped to stable enumeration values. At the same time, original state descriptions are retained for use in product presentations.
fn parse_container_status(status: &str) -> ContainerStatus {
    let status = status.trim().to_ascii_lowercase();
    if status.starts_with("up ") || status == "running" {
        ContainerStatus::Running
    } else if status.starts_with("exited") {
        ContainerStatus::Exited
    } else if status.starts_with("paused") {
        ContainerStatus::Paused
    } else if status.starts_with("restarting") {
        ContainerStatus::Restarting
    } else if status.starts_with("created") {
        ContainerStatus::Created
    } else if status.starts_with("dead") {
        ContainerStatus::Dead
    } else {
        ContainerStatus::Unknown
    }
}
