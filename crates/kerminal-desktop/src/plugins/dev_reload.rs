//! Only explicit dev mode reads CLI reload signals; formal install directories still apply after restart.
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use kerminal_application::{
    AppError, AppResult, executor::ApplicationTaskExecutor, external_contributions::PreparedPlugin,
    plugin_runtime::PluginRuntimeService,
};
use kerminal_domain::plugins::PluginSource;
use kerminal_infrastructure::plugins::boot::{BootPackageValidator, ProtocolBootValidator};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use super::startup::{HOST_API, StartupPlugins, current_platform};

const MAX_SIGNAL_BYTES: u64 = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(150);
const RELOAD_BUDGET: Duration = Duration::from_secs(10);

/// Task ownership stays with the desktop composition root; exit must await real cleanup and cannot merely drop the JoinHandle.
pub struct DevPluginReloader {
    cancellation: CancellationToken,
    task: Option<JoinHandle<AppResult<()>>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReloadSignal {
    generation: u64,
    plugin_dir: PathBuf,
}

#[derive(Default)]
struct ReloadCursor {
    payload: Option<Vec<u8>>,
    generation: u64,
}

impl DevPluginReloader {
    /// Switch and target come from startup arguments; without --dev-plugin not even the signal file is read.
    pub fn start(
        startup: &StartupPlugins,
        root: &Path,
        runtime: Arc<PluginRuntimeService>,
        executor: ApplicationTaskExecutor,
    ) -> AppResult<Option<Self>> {
        let Some(directory) = &startup.options.dev_plugin else {
            return Ok(None);
        };
        let frozen = startup
            .enabled
            .iter()
            .find(|plugin| plugin.directory == *directory)
            .cloned()
            .ok_or_else(|| AppError::not_found("开发插件启动快照不存在"))?;
        let signal = root.join("plugins/dev-reload.json");
        let receipt = root.join("plugins/dev-reload-result.json");
        let cancellation = CancellationToken::new();
        let worker_cancel = cancellation.clone();
        let task = tokio::spawn(async move {
            executor
                .run_cancellable(worker_cancel, move |shutdown| async move {
                    watch(signal, receipt, frozen, runtime, shutdown).await
                })
                .await
        });
        Ok(Some(Self {
            cancellation,
            task: Some(task),
        }))
    }

    /// Shares the absolute deadline with process shutdown; on timeout keep the handle so the next exit round can keep waiting.
    pub async fn shutdown_until(&mut self, deadline: Instant) -> AppResult<()> {
        self.cancellation.cancel();
        if let Some(task) = self.task.as_mut() {
            let result = tokio::time::timeout_at(deadline.into(), task)
                .await
                .map_err(|_| AppError::timeout("开发插件监听退出"))?;
            // A JoinHandle is consumed once returned; clear the owner first so the error path cannot poll it again.
            self.task = None;
            result.map_err(|source| {
                AppError::infrastructure_with_source("开发插件监听异常退出", source)
            })??;
        }
        Ok(())
    }
}

impl Drop for DevPluginReloader {
    /// Abnormal exit still notifies managed tasks to clean up; the normal path is retained and the owner verified by shutdown_until.
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

/// Handle one generation at a time; when builds are fast, the next round reads the latest file directly without piling up old process restarts.
async fn watch(
    signal: PathBuf,
    receipt: PathBuf,
    frozen: Arc<PreparedPlugin>,
    runtime: Arc<PluginRuntimeService>,
    cancellation: CancellationToken,
) -> AppResult<()> {
    let mut cursor = ReloadCursor::default();
    let mut interval = tokio::time::interval(POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Ok(()),
            _ = interval.tick() => {},
        }
        let payload = match read_signal(&signal).await {
            Ok(Some(payload)) => payload,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(
                    event = "PLUGIN_DEV_SIGNAL_FAILED",
                    code = error.public_code().as_str()
                );
                return Err(error);
            }
        };
        if cursor.payload.as_ref() == Some(&payload) {
            continue;
        }
        cursor.payload = Some(payload.clone());
        let request = match decode_signal(&payload, cursor.generation) {
            Ok(Some(request)) => request,
            Ok(None) => continue,
            Err(error) => {
                write_receipt(&receipt, None, Err(&error)).await?;
                continue;
            }
        };
        // Invalid new builds also consume the generation, preventing automatic retry of the same failed side effect.
        cursor.generation = request.generation;
        let generation = request.generation;
        let prepared = validate_reload(frozen.clone(), request, cancellation.clone()).await;
        let result = match prepared {
            Ok(prepared) => {
                runtime
                    .dev_reload(
                        Arc::new(prepared),
                        Instant::now() + RELOAD_BUDGET,
                        cancellation.clone(),
                    )
                    .await
            }
            Err(error) => Err(error),
        };
        if cancellation.is_cancelled() {
            return Ok(());
        }
        write_receipt(&receipt, Some(generation), result.as_ref().map(|_| ())).await?;
        match result {
            Ok(_) => tracing::info!(event = "PLUGIN_DEV_RELOADED", plugin = %frozen.id, generation),
            Err(error) => {
                tracing::warn!(event = "PLUGIN_DEV_RELOAD_FAILED", plugin = %frozen.id, generation, code = error.public_code().as_str())
            }
        }
    }
}

/// Enforce a small fixed limit before parsing so dev signals cannot exhaust memory via a bad file.
async fn read_signal(path: &Path) -> AppResult<Option<Vec<u8>>> {
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "读取开发插件重载信号失败",
                source,
            ));
        }
    };
    let mut bytes = Vec::new();
    file.take(MAX_SIGNAL_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|source| {
            AppError::infrastructure_with_source("读取开发插件重载信号失败", source)
        })?;
    if bytes.len() as u64 > MAX_SIGNAL_BYTES {
        return Err(AppError::invalid("开发插件重载信号过大"));
    }
    Ok(Some(bytes))
}

/// Generations increase monotonically; late stale files do not re-close an already recovered plugin.
fn decode_signal(bytes: &[u8], current: u64) -> AppResult<Option<ReloadSignal>> {
    let signal: ReloadSignal =
        serde_json::from_slice(bytes).map_err(|_| AppError::invalid("开发插件重载信号无效"))?;
    if signal.generation == 0 || !signal.plugin_dir.is_absolute() {
        return Err(AppError::invalid("开发插件重载身份无效"));
    }
    Ok((signal.generation > current).then_some(signal))
}

/// Package verification is blocking disk work; respond to cancellation only after it truly returns, avoiding orphaned background verification.
async fn validate_reload(
    frozen: Arc<PreparedPlugin>,
    signal: ReloadSignal,
    cancellation: CancellationToken,
) -> AppResult<PreparedPlugin> {
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("开发插件重载已取消"));
    }
    let result =
        tokio::task::spawn_blocking(move || {
            let expected = frozen.directory.canonicalize().map_err(|source| {
                AppError::infrastructure_with_source("开发插件目录不可用", source)
            })?;
            let requested = signal.plugin_dir.canonicalize().map_err(|source| {
                AppError::infrastructure_with_source("开发插件目录不可用", source)
            })?;
            if expected != requested {
                return Err(AppError::conflict("重载目标与开发插件不一致"));
            }
            let replacement = ProtocolBootValidator {
                host_api: HOST_API.into(),
                platform: current_platform()?,
            }
            .validate(
                &requested,
                &frozen.id,
                &frozen.version,
                PluginSource::Official,
            )
            .map_err(|_| AppError::invalid("开发插件包无效或清单已改变，请重新启动开发会话"))?;
            validate_frozen_contract(&frozen, &replacement)?;
            Ok(replacement)
        })
        .await
        .map_err(|source| AppError::infrastructure_with_source("开发插件校验异常退出", source))?;
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("开发插件重载已取消"));
    }
    result
}

/// Registry, config codec, and authorization freeze at startup; hot reload only replaces logic and UI resource bodies.
pub(super) fn validate_frozen_contract(
    frozen: &PreparedPlugin,
    replacement: &PreparedPlugin,
) -> AppResult<()> {
    if frozen.id != replacement.id
        || frozen.version != replacement.version
        || frozen.package.manifest != replacement.package.manifest
        || frozen.package.configuration_schemas != replacement.package.configuration_schemas
        || frozen.localizations != replacement.localizations
    {
        return Err(AppError::conflict(
            "插件清单、配置或贡献已改变，请重新启动开发会话",
        ));
    }
    Ok(())
}

/// Receipts contain only the generation and controlled errors; CLI/acceptance can distinguish requested from completed without leaking local paths.
///
/// Ensure the `plugins/` directory exists before writing, keeping the same path contract as `sdk/cli` writing `plugins/dev-reload.json` and the migration whitelist.
///
/// @author kongweiguang
async fn write_receipt(
    path: &Path,
    generation: Option<u64>,
    result: Result<(), &AppError>,
) -> AppResult<()> {
    let value: Value = match result {
        Ok(()) => json!({"generation": generation, "status": "reloaded"}),
        Err(error) => {
            json!({"generation": generation, "status": "rejected", "message": error.public_message()})
        }
    };
    let bytes = serde_json::to_vec(&value).map_err(|source| {
        AppError::infrastructure_with_source("编码开发插件重载回执失败", source)
    })?;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|source| {
            AppError::infrastructure_with_source("创建开发插件重载目录失败", source)
        })?;
    }
    // Write a same-directory temp file and flush before replacing, so CLI listeners never read half-written JSON.
    let target = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> AppResult<()> {
        let parent = target
            .parent()
            .ok_or_else(|| AppError::invalid("开发插件重载回执路径无效"))?;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let temp_path = parent.join(format!(
            ".dev-reload-result.{}.{}.tmp",
            std::process::id(),
            nonce
        ));
        let write_result = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temp_path)?;
            std::io::Write::write_all(&mut file, &bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temp_path, &target)?;
            Ok(())
        })();
        if let Err(source) = write_result {
            let _ = std::fs::remove_file(&temp_path);
            return Err(AppError::infrastructure_with_source(
                "保存开发插件重载回执失败",
                source,
            ));
        }
        Ok(())
    })
    .await
    .map_err(|source| {
        AppError::infrastructure_with_source("保存开发插件重载回执任务失败", source)
    })?
}

#[cfg(test)]
#[path = "../../tests/support/plugin_dev_reload_unit.rs"]
mod tests;
