//! 终端自动重连的无状态资格与退避策略；SessionManager 负责持有唯一运行态和取消任务。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use kerminal_application::AppError;
use kerminal_domain::{
    identity::HostId,
    sessions::{SessionExitStatus, SessionOwner, SessionTarget},
};
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

// 网络闪断常来自坞站/显示器切换或 VPN 抖动；退避预算覆盖约两分钟，仍在有限次数内收敛。
const MAX_ATTEMPTS: u8 = 8;
const INITIAL_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(30);
/// 同一主机两次自动重连尝试间的最小错峰间隔，防止多 Tab/分屏齐发踩爆防爆破限流。
const HOST_RECONNECT_MIN_GAP: Duration = Duration::from_secs(2);
/// 同主机自动重连建连失败时的初始共享冷却与上限（3s → 6s → 12s → 24s → 30s）。
const HOST_FAILURE_INITIAL_COOLDOWN: Duration = Duration::from_secs(3);
const HOST_FAILURE_MAX_COOLDOWN: Duration = Duration::from_secs(30);
const MAX_TRACKED_HOST_RECONNECTS: usize = 64;

/// 供 Manager 在每次断线时重新评估的纯策略；尝试计数与任务生命周期仍由唯一会话 owner 持有。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AutoReconnectPolicy {
    max_attempts: u8,
    initial_delay: Duration,
    maximum_delay: Duration,
}

impl Default for AutoReconnectPolicy {
    /// 限制重试总量和指数退避上限，避免短暂断线造成持续连接风暴。
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            max_attempts: MAX_ATTEMPTS,
            initial_delay: INITIAL_DELAY,
            maximum_delay: MAX_DELAY,
        }
    }
}

/// 单次断线输入；generation 由现有 SessionManager incarnation 递增，不由策略另建状态。
///
/// @author kongweiguang
pub(crate) struct AutoReconnectContext<'a> {
    pub owner: &'a SessionOwner,
    pub target: &'a SessionTarget,
    pub failure: &'a AppError,
    pub manually_closed: bool,
    pub exit_status: Option<&'a SessionExitStatus>,
    pub attempts_started: u8,
    pub session_generation: u64,
}

/// 重连资格拒绝原因可用于内部诊断与策略测试，不映射为面向用户的新错误码。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AutoReconnectSuppression {
    Disabled,
    Cancelled,
    GenerationChanged,
    NotUiOwned,
    NotSsh,
    InitialCommand,
    ManualClose,
    HasExitStatus,
    NotRetryableDisconnect,
    AttemptsExhausted,
}

/// 传给 Manager-owned sleeper 的不可变计划；过期 generation 不得启动新 transport。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AutoReconnectPlan {
    pub attempt: u8,
    pub delay: Duration,
    pub session_generation: u64,
}

/// 资格通过时给出下一次有界尝试；策略本身不创建任务或 second session registry。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AutoReconnectDecision {
    Retry(AutoReconnectPlan),
    Suppressed(AutoReconnectSuppression),
}

impl AutoReconnectPolicy {
    /// 仅允许 UI 拥有的交互式 SSH 会话因 typed disconnect 进入重试队列。
    ///
    /// 设置开关应取当前 `TerminalSettings.auto_reconnect`；每次重试前还需调用
    /// `validate_plan`，这样关闭设置或会话 generation 改变会使已排队计划失效。
    ///
    /// @author kongweiguang
    pub(crate) fn decide(
        self,
        setting_enabled: bool,
        context: AutoReconnectContext<'_>,
    ) -> AutoReconnectDecision {
        if !setting_enabled {
            return AutoReconnectDecision::Suppressed(AutoReconnectSuppression::Disabled);
        }
        if !matches!(context.owner, SessionOwner::Ui { .. }) {
            return AutoReconnectDecision::Suppressed(AutoReconnectSuppression::NotUiOwned);
        }
        match context.target {
            SessionTarget::Ssh(target) if target.command.is_none() => {}
            SessionTarget::Ssh(_) => {
                return AutoReconnectDecision::Suppressed(AutoReconnectSuppression::InitialCommand);
            }
            _ => {
                return AutoReconnectDecision::Suppressed(AutoReconnectSuppression::NotSsh);
            }
        }
        if context.manually_closed {
            return AutoReconnectDecision::Suppressed(AutoReconnectSuppression::ManualClose);
        }
        if context.exit_status.is_some() {
            return AutoReconnectDecision::Suppressed(AutoReconnectSuppression::HasExitStatus);
        }
        // 已进入重试循环后，旧 transport 的收尾超时或重连时的建连失败（如 sshd 重启后的
        // connection refused）仍指向同一次断线，允许继续按退避重试；首次失败的普通超时
        // 与连接错误仍不触发自动重连。认证、host key 和冲突错误不会进入此分支。
        let transport_failure_inside_retry_cycle = context.attempts_started > 0
            && matches!(
                context.failure.public_code(),
                kerminal_application::PublicErrorCode::Timeout
                    | kerminal_application::PublicErrorCode::Infrastructure
            );
        if !context.failure.is_retryable_remote_disconnect()
            && !transport_failure_inside_retry_cycle
        {
            return AutoReconnectDecision::Suppressed(
                AutoReconnectSuppression::NotRetryableDisconnect,
            );
        }
        if context.attempts_started >= self.max_attempts {
            return AutoReconnectDecision::Suppressed(AutoReconnectSuppression::AttemptsExhausted);
        }

        let attempt = context.attempts_started + 1;
        AutoReconnectDecision::Retry(AutoReconnectPlan {
            attempt,
            delay: self.delay_for_attempt(attempt),
            session_generation: context.session_generation,
        })
    }

    /// 在 sleeper 醒来后复核实时设置、取消与 generation，避免旧目标或手动关闭后复活。
    ///
    /// @author kongweiguang
    pub(crate) fn validate_plan(
        self,
        plan: AutoReconnectPlan,
        setting_enabled: bool,
        cancelled: bool,
        current_generation: u64,
    ) -> Result<(), AutoReconnectSuppression> {
        if !setting_enabled {
            return Err(AutoReconnectSuppression::Disabled);
        }
        if cancelled {
            return Err(AutoReconnectSuppression::Cancelled);
        }
        if plan.session_generation != current_generation {
            return Err(AutoReconnectSuppression::GenerationChanged);
        }
        Ok(())
    }

    /// 返回当前策略允许的最大自动重连次数，供运行态投影展示进度。
    ///
    /// @author kongweiguang
    pub(crate) fn max_attempts(self) -> u8 {
        self.max_attempts
    }

    /// 按尝试序号指数增长并封顶，确保连续断线既有恢复机会也有有限重试节奏。
    ///
    /// @author kongweiguang
    fn delay_for_attempt(self, attempt: u8) -> Duration {
        let mut delay = self.initial_delay;
        for _ in 1..attempt {
            delay = delay.saturating_mul(2).min(self.maximum_delay);
        }
        delay
    }
}

/// 单台主机的共享自动重连门禁与冷却状态，确保同主机多会话断线时串行试探并错峰恢复。
///
/// @author kongweiguang
struct HostReconnectSlot {
    gate: Arc<AsyncMutex<()>>,
    wake: Arc<Notify>,
    consecutive_failures: u32,
    next_allowed_at: Option<Instant>,
    last_touched: Instant,
}

/// 持有同主机自动重连串行锁的守卫，确保释放前必须登记成功或失败，或由 Drop 安全放行。
///
/// @author kongweiguang
pub(crate) struct HostReconnectPermit {
    _guard: OwnedMutexGuard<()>,
}

/// 按 HostId 协调多会话自动重连，避免多 Tab/分屏同时断线在短窗内并发建连触发服务端封禁。
///
/// 手动重连不经过此门禁，但在成功时会清零对应主机的失败冷却。
///
/// @author kongweiguang
#[derive(Clone)]
pub(crate) struct HostReconnectCoordinator {
    slots: Arc<StdMutex<HashMap<HostId, HostReconnectSlot>>>,
    min_gap: Duration,
    initial_failure_cooldown: Duration,
    max_failure_cooldown: Duration,
}

impl Default for HostReconnectCoordinator {
    /// 使用默认 2 秒同主机错峰间隔与 3s→30s 失败共享冷却。
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self::new(
            HOST_RECONNECT_MIN_GAP,
            HOST_FAILURE_INITIAL_COOLDOWN,
            HOST_FAILURE_MAX_COOLDOWN,
        )
    }
}

impl HostReconnectCoordinator {
    /// 供产品默认和单元测试构造指定错峰/冷却参数的协调器。
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        min_gap: Duration,
        initial_failure_cooldown: Duration,
        max_failure_cooldown: Duration,
    ) -> Self {
        Self {
            slots: Arc::new(StdMutex::new(HashMap::new())),
            min_gap,
            initial_failure_cooldown,
            max_failure_cooldown,
        }
    }

    /// 获取同主机串行自动重连许可，并等待主机级错峰/失败冷却窗口到期；
    /// 取消或手动建连/重连成功清零冷却时立即唤醒，不把同主机会话困在旧冷却睡眠里。
    ///
    /// @author kongweiguang
    pub(crate) async fn acquire(
        &self,
        host_id: &HostId,
        cancellation: &CancellationToken,
    ) -> Option<HostReconnectPermit> {
        let (gate, wake) = self.host_gate(host_id);
        let guard = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return None,
            guard = gate.lock_owned() => guard,
        };
        loop {
            let notified = wake.notified();
            let wait_until = self.next_allowed_at(host_id);
            let Some(deadline) = wait_until else {
                break;
            };
            let now = Instant::now();
            if deadline <= now {
                break;
            }
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => return None,
                _ = notified => continue,
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
        if cancellation.is_cancelled() {
            return None;
        }
        Some(HostReconnectPermit { _guard: guard })
    }

    /// 一次自动重连成功：归零失败冷却，并保留短错峰间隔让同主机其他断线会话有序恢复。
    ///
    /// @author kongweiguang
    pub(crate) fn record_auto_success(&self, host_id: &HostId) {
        let now = Instant::now();
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = slots.get_mut(host_id) {
            slot.consecutive_failures = 0;
            slot.next_allowed_at = (!self.min_gap.is_zero()).then_some(now + self.min_gap);
            slot.last_touched = now;
        }
    }

    /// 一次自动重连建连/超时/认证失败：推进该主机共享冷却窗口，阻止同主机其他会话继续撞墙。
    ///
    /// @author kongweiguang
    pub(crate) fn record_auto_failure(&self, host_id: &HostId) {
        let now = Instant::now();
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = slots
            .entry(host_id.clone())
            .or_insert_with(|| HostReconnectSlot {
                gate: Arc::new(AsyncMutex::new(())),
                wake: Arc::new(Notify::new()),
                consecutive_failures: 0,
                next_allowed_at: None,
                last_touched: now,
            });
        slot.consecutive_failures = slot.consecutive_failures.saturating_add(1);
        let shift = slot.consecutive_failures.saturating_sub(1).min(4);
        let cooldown = self
            .initial_failure_cooldown
            .saturating_mul(1_u32 << shift)
            .min(self.max_failure_cooldown)
            .max(self.min_gap);
        slot.next_allowed_at = Some(now + cooldown);
        slot.last_touched = now;
    }

    /// 手动建连或手动重连成功时立刻解除旧的主机冷却状态，并唤醒正在等待旧冷却的同主机任务。
    ///
    /// @author kongweiguang
    pub(crate) fn clear_cooldown(&self, host_id: &HostId) {
        let now = Instant::now();
        let wake = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slots.get_mut(host_id).map(|slot| {
                slot.consecutive_failures = 0;
                slot.next_allowed_at = None;
                slot.last_touched = now;
                Arc::clone(&slot.wake)
            })
        };
        if let Some(wake) = wake {
            wake.notify_waiters();
        }
    }

    /// 读取当前主机的串行 gate 与唤醒器，并在超容量时淘汰已空闲的最旧槽位，防止表无界增长。
    ///
    /// @author kongweiguang
    fn host_gate(&self, host_id: &HostId) -> (Arc<AsyncMutex<()>>, Arc<Notify>) {
        let now = Instant::now();
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = slots.get_mut(host_id) {
            slot.last_touched = now;
            return (Arc::clone(&slot.gate), Arc::clone(&slot.wake));
        }
        while slots.len() >= MAX_TRACKED_HOST_RECONNECTS {
            let victim = slots
                .iter()
                .filter(|(_, slot)| {
                    Arc::strong_count(&slot.gate) == 1
                        && slot.next_allowed_at.is_none_or(|deadline| deadline <= now)
                })
                .min_by_key(|(_, slot)| slot.last_touched)
                .map(|(id, _)| id.clone());
            let Some(victim) = victim else {
                break;
            };
            slots.remove(&victim);
        }
        let gate = Arc::new(AsyncMutex::new(()));
        let wake = Arc::new(Notify::new());
        slots.insert(
            host_id.clone(),
            HostReconnectSlot {
                gate: Arc::clone(&gate),
                wake: Arc::clone(&wake),
                consecutive_failures: 0,
                next_allowed_at: None,
                last_touched: now,
            },
        );
        (gate, wake)
    }

    /// 返回目标主机当前的共享冷却截止时刻；不持锁跨越任何异步等待。
    ///
    /// @author kongweiguang
    fn next_allowed_at(&self, host_id: &HostId) -> Option<Instant> {
        let slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slots.get(host_id).and_then(|slot| slot.next_allowed_at)
    }
}
