//! 后台自动同步协调器：订阅配置变更防抖同步并按周期静默拉取远端更新。
//!
//! 协调器在桌面组合根生命周期内托管，复用共享 `ApplicationTaskExecutor` 与
//! 绝对关闭截止时间，绝不在 UI 层自建运行时或阻塞终端操作。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{
    AppError, AppResult, ConfigurationChangeService,
    configuration_changes::ConfigurationChangeMessage,
    configuration_sync::{ConfigurationSyncService, SyncOutcome},
};

/// 启动完成后的首次静默同步延迟，避免与窗口首帧和初始化竞争。
const STARTUP_SYNC_DELAY: Duration = Duration::from_secs(3);
/// 本地配置变更触发自动同步的防抖窗口，合并连续编辑保存。
const LOCAL_CHANGE_DEBOUNCE: Duration = Duration::from_secs(5);
/// 周期轮询唤醒检查的最小步进，用于响应用户动态调整同步频率。
const SCHEDULER_TICK_CAP: Duration = Duration::from_secs(30);
/// 后台同步本地落盘后抑制自身文件监控回声的窗口，避免拉取远端后 5 秒内再白跑一次轮询。
const SELF_APPLY_ECHO_SUPPRESS: Duration = Duration::from_millis(1_500);

/// 管理单个后台自动同步循环的句柄；支持外部变更通知与带截止时间的优雅关闭。
pub struct AutoSyncCoordinator {
    cancellation: CancellationToken,
    local_change_notify: Arc<Notify>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl AutoSyncCoordinator {
    /// 启动后台自动同步循环；实际是否联网同步由最新 `SyncStatusSnapshot` 实时门禁决定。
    ///
    /// @author kongweiguang
    pub fn start(
        sync_service: ConfigurationSyncService,
        changes: ConfigurationChangeService,
        runtime: &tokio::runtime::Handle,
    ) -> Self {
        let cancellation = CancellationToken::new();
        let local_change_notify = Arc::new(Notify::new());
        let task_cancel = cancellation.clone();
        let task_notify = Arc::clone(&local_change_notify);
        let handle = runtime.spawn(async move {
            run_auto_sync_loop(sync_service, changes, task_notify, task_cancel).await;
        });
        Self {
            cancellation,
            local_change_notify,
            task: Some(handle),
        }
    }

    /// 显式提示本机有需要防抖同步的变更（例如 Vault 凭据或偏好更新）。
    pub fn notify_local_change(&self) {
        self.local_change_notify.notify_one();
    }

    /// 在共享关闭截止时间前取消并等待后台循环退出；超时保留句柄不假装已回收。
    ///
    /// @author kongweiguang
    pub async fn shutdown_until(&mut self, deadline: Instant) -> AppResult<()> {
        self.cancellation.cancel();
        let Some(handle) = self.task.as_mut() else {
            return Ok(());
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            if handle.is_finished() {
                let _ = self.task.take();
                return Ok(());
            }
            return Err(AppError::timeout("等待自动同步协调器关闭超时"));
        }
        match tokio::time::timeout(remaining, handle).await {
            Ok(_) => {
                self.task = None;
                Ok(())
            }
            Err(_) => Err(AppError::timeout("等待自动同步协调器关闭超时")),
        }
    }
}

/// 驱动启动首次同步、变更防抖同步与定时周期拉取的单飞事件循环。
async fn run_auto_sync_loop(
    sync_service: ConfigurationSyncService,
    changes: ConfigurationChangeService,
    local_change_notify: Arc<Notify>,
    cancellation: CancellationToken,
) {
    let mut subscription = changes.subscribe();
    let mut debounce_deadline: Option<tokio::time::Instant> =
        Some(tokio::time::Instant::now() + STARTUP_SYNC_DELAY);
    let mut last_attempt = Instant::now();
    let mut suppress_echo_until: Option<Instant> = None;

    loop {
        if cancellation.is_cancelled() {
            break;
        }
        let poll_interval = resolve_poll_interval(&sync_service).await;
        let next_periodic = last_attempt + poll_interval;
        let now_std = Instant::now();
        let periodic_wait = next_periodic
            .saturating_duration_since(now_std)
            .min(SCHEDULER_TICK_CAP);
        let wake_at = match debounce_deadline {
            Some(debounce) => debounce.min(tokio::time::Instant::now() + periodic_wait),
            None => tokio::time::Instant::now() + periodic_wait,
        };

        tokio::select! {
            biased;
            _ = cancellation.cancelled() => break,
            message = subscription.recv(cancellation.clone()) => {
                let in_echo_window = suppress_echo_until
                    .is_some_and(|until| Instant::now() < until);
                match message {
                    ConfigurationChangeMessage::Changed(event) => {
                        if !in_echo_window
                            && (event.relative_paths.iter().any(|path| is_syncable_watch_path(path))
                                || event.full_rescan_required)
                        {
                            debounce_deadline = Some(tokio::time::Instant::now() + LOCAL_CHANGE_DEBOUNCE);
                        }
                    }
                    ConfigurationChangeMessage::RescanRequired => {
                        if !in_echo_window {
                            debounce_deadline = Some(tokio::time::Instant::now() + LOCAL_CHANGE_DEBOUNCE);
                        }
                    }
                    ConfigurationChangeMessage::Cancelled | ConfigurationChangeMessage::Closed => {
                        break;
                    }
                }
            }
            _ = local_change_notify.notified() => {
                debounce_deadline = Some(tokio::time::Instant::now() + LOCAL_CHANGE_DEBOUNCE);
            }
            _ = tokio::time::sleep_until(wake_at) => {
                let due_debounce = debounce_deadline
                    .is_some_and(|deadline| tokio::time::Instant::now() >= deadline);
                let due_periodic = Instant::now() >= last_attempt + poll_interval;
                if due_debounce || due_periodic {
                    debounce_deadline = None;
                    last_attempt = Instant::now();
                    if try_background_sync(&sync_service, cancellation.clone()).await {
                        suppress_echo_until = Some(Instant::now() + SELF_APPLY_ECHO_SUPPRESS);
                    }
                }
            }
        }
    }
}

/// 仅对可能参与同步的配置与凭据路径触发防抖，忽略日志、内部同步状态和缓存。
fn is_syncable_watch_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let normalized = normalized.trim_start_matches("./").trim_start_matches('/');
    normalized == "settings.toml"
        || normalized == "secrets/vault.toml"
        || normalized.starts_with("hosts/")
        || normalized.starts_with("profiles/")
        || normalized.starts_with("snippets/")
        || normalized.starts_with("workflows/")
}

/// 读取当前同步周期配置；未启用或读取失败时回退安全长间隔。
async fn resolve_poll_interval(sync_service: &ConfigurationSyncService) -> Duration {
    match sync_service.status().await {
        Ok(status) if status.enabled && status.preferences.schedule.auto_sync => {
            Duration::from_secs(u64::from(status.preferences.schedule.interval_minutes) * 60)
        }
        _ => Duration::from_secs(15 * 60),
    }
}

/// 后台静默同步只在已启用、开启自动同步、可写、无待处理冲突且无未知结果时执行。
///
/// 返回 `true` 表示本次同步向本地磁盘写入或删除了配置，调用方据此短窗抑制自身文件监控回声。
async fn try_background_sync(
    sync_service: &ConfigurationSyncService,
    cancellation: CancellationToken,
) -> bool {
    let Ok(status) = sync_service.status().await else {
        return false;
    };
    if !status.enabled
        || !status.preferences.schedule.auto_sync
        || !status.writable
        || status.outcome_unknown
        || !status.conflicts.is_empty()
    {
        return false;
    }
    match sync_service.try_background_synchronize(cancellation).await {
        Ok(Some(report)) => {
            if matches!(
                report.outcome,
                SyncOutcome::Succeeded | SyncOutcome::Conflict | SyncOutcome::OutcomeUnknown
            ) {
                tracing::info!(
                    event = "AUTO_SYNC_COMPLETED",
                    outcome = ?report.outcome,
                    uploaded = report.uploaded_count,
                    downloaded = report.downloaded_count,
                    conflicts = report.conflict_count,
                );
            }
            report.outcome == SyncOutcome::Succeeded
                && (report.downloaded_count > 0 || report.deleted_count > 0)
        }
        Ok(None) => false,
        Err(error) => {
            tracing::warn!(
                event = "AUTO_SYNC_FAILED",
                code = error.public_code().as_str(),
            );
            false
        }
    }
}
