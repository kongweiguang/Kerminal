//! Reclaiming the startup, handshake, logs, and process tree of a single plugin process.
//! @author kongweiguang

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use kerminal_application::{AppError, AppResult};
use kerminal_domain::plugins::{PluginId, PluginVersion};
use kerminal_plugin_protocol::{
    InitializeParams, InitializeResult, PROTOCOL_VERSION, PluginIdentity,
};
use serde_json::json;
use tokio::{
    fs::{self, OpenOptions},
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    task::JoinHandle,
    time::{Instant as TokioInstant, timeout_at},
};
use tokio_util::sync::CancellationToken;

use super::rpc::{RouterSlot, RpcConnection};
use kerminal_storage::process_tree::{
    ProcessTreeGuard,
    spawn::{ManagedTokioChild, ProcessSpawnOptions},
};

const LOG_LIMIT: u64 = 5 * 1024 * 1024;

/// The path and version come from the frozen startup snapshot. It is not allowed for plugins to specify the executable file in the request.
#[derive(Clone, Debug)]
pub struct PluginProcessSpec {
    pub id: PluginId,
    pub version: PluginVersion,
    pub executable: PathBuf,
    pub arguments: Vec<OsString>,
    pub data_directory: PathBuf,
    pub log_directory: PathBuf,
    pub locale: String,
    pub theme: String,
    pub host_api: String,
}

/// One-shot plugin startup configuration; continues to use immutable process specifications and adds an optional maximum timeout for single executions.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub struct OneshotProcessSpec {
    pub process: PluginProcessSpec,
    pub timeout: Option<Duration>,
}

/// The sub-process must be held onto until the entire process tree is completely completed before it can be released.
pub(crate) struct PluginProcess {
    pub(crate) child: ManagedTokioChild,
    pub(crate) rpc: RpcConnection,
    pub(crate) log: Option<JoinHandle<std::io::Result<()>>>,
    child_reaped: bool,
}

/// Even if the handshake fails, the ownership of the already started process is still retained. Timeout cannot be exploited to pretend that the handle has been reclaimed.
pub(crate) struct StartFailure {
    pub(crate) error: AppError,
    pub(crate) owner: Option<FailedProcess>,
}

/// The pipeline has not been fully completed yet. It is still possible to keep the “child” state, so that cleaning can continue during the subsequent downtime period.
pub(crate) enum FailedProcess {
    Child(ManagedTokioChild),
    Process(PluginProcess),
}

impl From<AppError> for StartFailure {
    /// There are no system processes before starting the process, so there is no need to create fake cleanup objects.
    fn from(error: AppError) -> Self {
        Self { error, owner: None }
    }
}

impl FailedProcess {
    /// If the cleanup process fails, this object will be retained. The supervisor can continue to wait for the new deadline to arrive.
    pub(crate) async fn force_stop(&mut self, deadline: Instant) -> AppResult<()> {
        match self {
            Self::Child(child) => {
                child
                    .terminate_tree_until(TokioInstant::from_std(deadline))
                    .await
                    .map_err(|error| {
                        AppError::infrastructure_with_source("终止插件进程树", error)
                    })?;
                timeout_at(TokioInstant::from_std(deadline), child.wait())
                    .await
                    .map_err(|_| AppError::timeout("回收插件进程"))?
                    .map_err(|error| AppError::infrastructure_with_source("回收插件进程", error))?;
                Ok(())
            }
            Self::Process(process) => process.force_stop(deadline).await,
        }
    }
}

impl PluginProcessSpec {
    /// All paths must be resolved through a trusted root, to prevent changes in the working directory from affecting the startup target.
    pub fn validate(&self) -> AppResult<()> {
        if !self.executable.is_absolute()
            || !self.data_directory.is_absolute()
            || !self.log_directory.is_absolute()
            || self.locale.is_empty()
            || self.theme.is_empty()
            || self.host_api.is_empty()
        {
            return Err(AppError::invalid("插件进程启动配置"));
        }
        Ok(())
    }
}

impl PluginProcess {
    /// The allowlist retains the system paths and necessary user variables that are required during runtime. Once started, ownership is registered to avoid handshake failures and residual processes.
    pub(crate) async fn spawn(
        spec: &PluginProcessSpec,
        generation: u64,
        router: RouterSlot,
    ) -> Result<Self, StartFailure> {
        spec.validate()?;
        fs::create_dir_all(&spec.data_directory)
            .await
            .map_err(|error| AppError::infrastructure_with_source("创建插件数据目录", error))?;
        fs::create_dir_all(&spec.log_directory)
            .await
            .map_err(|error| AppError::infrastructure_with_source("创建插件日志目录", error))?;
        let mut command = Command::new(&spec.executable);
        command
            .args(&spec.arguments)
            .current_dir(&spec.data_directory)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for key in ["PATH", "HOME", "USERPROFILE", "LANG"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        // Winsock uses SystemRoot to determine the path to the system network provider. Only this item needs to be updated, as it is crucial for maintaining isolation between child processes.
        #[cfg(windows)]
        if let Some(root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", root);
        }
        command
            .env("KERMINAL_PLUGIN_ID", spec.id.as_str())
            .env("KERMINAL_PLUGIN_VERSION", spec.version.to_string())
            .env("KERMINAL_HOST_API", &spec.host_api)
            .env("KERMINAL_LOCALE", &spec.locale)
            .env("KERMINAL_THEME", &spec.theme)
            .env("KERMINAL_PLUGIN_DATA", &spec.data_directory);
        let mut child = ProcessTreeGuard::spawn_tokio(
            command,
            ProcessSpawnOptions {
                kill_on_drop: true,
                windows_creation_flags: 0x08000000,
            },
        )
        .map_err(|error| AppError::infrastructure_with_source("启动插件进程", error))?;
        let pipes = (
            child.stdin().take(),
            child.stdout().take(),
            child.stderr().take(),
        );
        let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
            return Err(StartFailure {
                error: AppError::infrastructure("插件进程管道不可用"),
                owner: Some(FailedProcess::Child(child)),
            });
        };
        let rpc = RpcConnection::new(spec.id.clone(), generation, stdout, stdin, router);
        let log_path = spec.log_directory.join(format!("{}.log", spec.id.as_str()));
        let log = tokio::spawn(write_log(stderr, log_path));
        Ok(Self {
            child,
            rpc,
            log: Some(log),
            child_reaped: false,
        })
    }

    /// A handshake only borrows existing processes. Even when canceling, the supervisor can still forcefully terminate processes that have reached their close time or those in the wait state.
    ///
    /// If the child process exits during the handshake process due to a lack of necessary system
    /// DLLs (Windows `0xC0000135`), or because of architecture incompatibility (`0xC000007B`), it’s
    /// important to provide a more specific description of the issue, rather than simply reporting
    /// a general “pipe closure error.”
    ///
    /// @author kongweiguang
    pub(crate) async fn handshake(
        &mut self,
        spec: &PluginProcessSpec,
        generation: u64,
        deadline: Instant,
    ) -> AppResult<()> {
        let request = InitializeParams {
            protocol: PROTOCOL_VERSION,
            host_api: spec.host_api.clone(),
            plugin: PluginIdentity {
                id: spec.id.to_string(),
                version: spec.version.to_string(),
            },
            locale: spec.locale.clone(),
            theme: spec.theme.clone(),
            data_dir: spec.data_directory.to_string_lossy().into_owned(),
            generation,
        };
        let handshake_deadline = deadline.min(Instant::now() + Duration::from_secs(10));
        let params =
            serde_json::to_value(&request).map_err(|_| AppError::invalid("插件握手参数"))?;
        let value = match self
            .rpc
            .request(
                "initialize",
                params,
                handshake_deadline,
                CancellationToken::new(),
            )
            .await
        {
            Ok(value) => value,
            Err(error) => {
                if let Some(diagnostic) = self.diagnose_early_exit(handshake_deadline).await {
                    return Err(diagnostic);
                }
                return Err(error);
            }
        };
        let result: InitializeResult =
            serde_json::from_value(value).map_err(|_| AppError::invalid("插件握手回复"))?;
        result
            .validate_for(&request)
            .map_err(|_| AppError::invalid("插件握手身份不匹配"))?;
        Ok(())
    }

    /// If the handshake fails, the system will briefly check whether the child process has terminated prematurely. If so, the Windows loader’s exit code will be used to provide a clear indication of the issue.
    ///
    /// @author kongweiguang
    async fn diagnose_early_exit(&mut self, deadline: Instant) -> Option<AppError> {
        let status = match self.child.try_wait() {
            Ok(Some(status)) => {
                self.child_reaped = true;
                Some(status)
            }
            Ok(None) => {
                let probe_deadline = deadline.min(Instant::now() + Duration::from_millis(50));
                match timeout_at(TokioInstant::from_std(probe_deadline), self.child.wait()).await {
                    Ok(Ok(status)) => {
                        self.child_reaped = true;
                        Some(status)
                    }
                    _ => None,
                }
            }
            Err(_) => None,
        }?;
        diagnose_plugin_exit_status(status)
    }

    /// First, a normal exit request is made, with a grace period of up to two seconds. After that, a forced kill is performed, and the process waits for the same duration.
    pub(crate) async fn stop(&mut self, deadline: Instant) -> AppResult<()> {
        let grace = deadline.min(Instant::now() + Duration::from_secs(2));
        let _ = self
            .rpc
            .request("shutdown", json!({}), grace, CancellationToken::new())
            .await;
        let _ = timeout_at(TokioInstant::from_std(grace), self.child.wait()).await;
        self.force_stop(deadline).await
    }

    /// Both “strong kill” and “wait” use the absolute deadline provided by the caller. In case of failure, the caller continues to hold ownership of the resource.
    pub(crate) async fn force_stop(&mut self, deadline: Instant) -> AppResult<()> {
        self.rpc.close();
        if !self.child_reaped {
            self.child
                .terminate_tree_until(TokioInstant::from_std(deadline))
                .await
                .map_err(|error| AppError::infrastructure_with_source("终止插件进程树", error))?;
            timeout_at(TokioInstant::from_std(deadline), self.child.wait())
                .await
                .map_err(|_| AppError::timeout("回收插件进程"))?
                .map_err(|error| AppError::infrastructure_with_source("回收插件进程", error))?;
            self.child_reaped = true;
        }
        self.finish_log(deadline).await?;
        self.rpc.close_until(deadline).await
    }

    /// After a one-shot request is completed, wait for a short period until the process naturally exits. If the timeout occurs, forcibly terminate the process tree and wait indefinitely to ensure no zombie processes remain.
    ///
    /// @author kongweiguang
    pub(crate) async fn finish_oneshot(
        &mut self,
        grace_deadline: Instant,
        reap_deadline: Instant,
    ) -> AppResult<()> {
        self.rpc.close();
        if !self.child_reaped {
            let grace = grace_deadline.min(Instant::now() + Duration::from_millis(200));
            if let Ok(Ok(_)) = timeout_at(TokioInstant::from_std(grace), self.child.wait()).await {
                self.child_reaped = true;
            }
        }
        self.force_stop(reap_deadline).await
    }

    /// The error messages written to the stderr cannot be treated as logged. The caller still holds the handle even after the timeout occurs.
    async fn finish_log(&mut self, deadline: Instant) -> AppResult<()> {
        let Some(log) = self.log.as_mut() else {
            return Ok(());
        };
        let result = timeout_at(TokioInstant::from_std(deadline), log)
            .await
            .map_err(|_| AppError::timeout("回收插件日志"))?;
        self.log = None;
        result
            .map_err(|_| AppError::infrastructure("插件日志任务终止"))?
            .map_err(|error| AppError::infrastructure_with_source("写入插件日志", error))
    }
}

/// The exit code of the operating system loader, which can be clearly attributed to specific actions, will be transformed into a masked and readable message. This helps to avoid confusing missing DLL errors with general pipeline failures.
///
/// @author kongweiguang
fn diagnose_plugin_exit_status(status: std::process::ExitStatus) -> Option<AppError> {
    let code = status.code()? as u32;
    match code {
        0xC000_0135 => Some(AppError::infrastructure(
            "插件缺少系统运行库（DLL），无法启动（0xC0000135）",
        )),
        0xC000_007B => Some(AppError::infrastructure(
            "插件二进制与当前系统架构不兼容（0xC000007B）",
        )),
        _ => None,
    }
}

/// Three files were scrolled by byte. The maximum size of data that can be written to the stderr stream at once is 5 MiB per file.
async fn write_log<R: AsyncRead + Unpin>(mut stderr: R, path: PathBuf) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .await?;
    let mut size = file.metadata().await?.len();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = stderr.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        let mut offset = 0;
        while offset < read {
            if size >= LOG_LIMIT {
                file.flush().await?;
                drop(file);
                rotate_logs(&path).await?;
                file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .await?;
                size = 0;
            }
            let remaining = (LOG_LIMIT - size) as usize;
            let length = remaining.min(read - offset);
            file.write_all(&buffer[offset..offset + length]).await?;
            offset += length;
            size += length as u64;
        }
    }
    file.flush().await
}

/// First, remove the oldest version, then rename the files in order. The presence of missing files indicates a successful rollback, not a failure.
async fn rotate_logs(path: &Path) -> std::io::Result<()> {
    let first = path.with_extension("log.1");
    let second = path.with_extension("log.2");
    remove_if_exists(&second).await?;
    rename_if_exists(&first, &second).await?;
    rename_if_exists(path, &first).await
}

/// Only cases where the target actually does not exist will be ignored. Other file errors will be handled by the process supervisor.
async fn remove_if_exists(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// The first iteration after restarting may not include any old files, but it still cannot cover up errors related to permissions, etc.
async fn rename_if_exists(from: &Path, to: &Path) -> std::io::Result<()> {
    match fs::rename(from, to).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
