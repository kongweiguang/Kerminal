//! It refers to a bounded memory directory for RDP startup processes. The status of this directory is determined based on the current launcher owner’s tasks.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, Weak},
};

use kerminal_application::{
    AppError, AppResult,
    connections::{
        RdpClientLifecycle,
        rdp_launch_status::{
            RdpLaunchId, RdpLaunchStatus, RdpLaunchStatusMessage, RdpLaunchStatusService,
            RdpLaunchStatusSubscription,
        },
    },
};
use tokio::sync::watch;

/// It’s a bounded state directory. Active launches will not be terminated, and new RDP requests will be rejected if the capacity exceeds the limit.
pub struct RdpLaunchStatusHub {
    capacity: usize,
    terminal_retention: usize,
    registry: Mutex<Registry>,
}

struct Registry {
    entries: HashMap<RdpLaunchId, StatusEntry>,
    terminal_order: VecDeque<RdpLaunchId>,
}

struct StatusEntry {
    current: RdpLaunchStatusMessage,
    sender: watch::Sender<RdpLaunchStatusMessage>,
}

/// Only the handle of the original client’s owner task is released. The subscriber’s cancellation will not affect this handle.
#[derive(Clone)]
pub struct RdpLaunchStatusReporter {
    launch_id: RdpLaunchId,
    lifecycle: RdpClientLifecycle,
    hub: Weak<RdpLaunchStatusHub>,
}

impl RdpLaunchStatusHub {
    /// Limit the total amount of active activities and state records to prevent the accumulation of startup snapshots and watchers over a long period of time.
    pub fn new(capacity: usize, terminal_retention: usize) -> AppResult<Self> {
        if capacity == 0 || terminal_retention == 0 || terminal_retention > capacity {
            return Err(AppError::invalid("RDP 启动状态保留上限无效"));
        }
        Ok(Self {
            capacity,
            terminal_retention,
            registry: Mutex::new(Registry {
                entries: HashMap::new(),
                terminal_order: VecDeque::new(),
            }),
        })
    }

    /// Register the request before spawning, to ensure that there are no unmanaged client processes remaining in case of insufficient capacity.
    pub fn register(
        self: &Arc<Self>,
        lifecycle: RdpClientLifecycle,
    ) -> AppResult<(RdpLaunchId, RdpLaunchStatusReporter)> {
        let mut registry = self.lock_registry()?;
        while registry.entries.len() >= self.capacity {
            if !evict_oldest_terminal(&mut registry) {
                return Err(AppError::conflict("RDP 启动状态目录繁忙，请稍后重试"));
            }
        }

        let launch_id = RdpLaunchId::new();
        let message = RdpLaunchStatusMessage {
            launch_id,
            revision: 0,
            status: RdpLaunchStatus::Requested,
        };
        let (sender, _receiver) = watch::channel(message);
        registry.entries.insert(
            launch_id,
            StatusEntry {
                current: message,
                sender,
            },
        );
        Ok((
            launch_id,
            RdpLaunchStatusReporter {
                launch_id,
                lifecycle,
                hub: Arc::downgrade(self),
            },
        ))
    }

    /// The final state numbers are limited to the upper bound specified. The oldest records are eliminated in the order of their occurrence.
    fn trim_terminal_records(&self, registry: &mut Registry) {
        while registry.terminal_order.len() > self.terminal_retention {
            let _ = evict_oldest_terminal(registry);
        }
    }

    /// The poisoned registry cannot restore the potentially inconsistent lifecycle states. Instead, it will report a controlled error to the caller instead.
    fn lock_registry(&self) -> AppResult<std::sync::MutexGuard<'_, Registry>> {
        self.registry
            .lock()
            .map_err(|_| AppError::infrastructure("RDP 启动状态目录不可用"))
    }
}

impl RdpLaunchStatusReporter {
    /// Only one-way transitions requested to a final state that matches the actual platform lifecycle are allowed.
    pub fn publish(&self, status: RdpLaunchStatus) -> AppResult<RdpLaunchStatusMessage> {
        if !status.is_terminal() || !status_matches_lifecycle(status, self.lifecycle) {
            return Err(AppError::conflict("RDP 启动状态转换无效"));
        }
        let hub = self
            .hub
            .upgrade()
            .ok_or_else(|| AppError::infrastructure("RDP 启动状态目录已关闭"))?;
        let mut registry = hub.lock_registry()?;
        let entry = registry
            .entries
            .get_mut(&self.launch_id)
            .ok_or_else(|| AppError::not_found("RDP 启动状态已过期"))?;
        if entry.current.status.is_terminal() {
            return Err(AppError::conflict("RDP 启动状态已进入终态"));
        }
        let revision = entry
            .current
            .revision
            .checked_add(1)
            .ok_or_else(|| AppError::conflict("RDP 启动状态版本已耗尽"))?;
        let message = RdpLaunchStatusMessage {
            launch_id: self.launch_id,
            revision,
            status,
        };
        entry.current = message;
        entry.sender.send_replace(message);
        registry.terminal_order.push_back(self.launch_id);
        hub.trim_terminal_records(&mut registry);
        Ok(message)
    }
}

impl RdpLaunchStatusService for RdpLaunchStatusHub {
    /// If querying only based on the exact launch ID, the directory will always return “Not Found” after being filtered to hide sensitive information.
    fn query(&self, launch_id: RdpLaunchId) -> AppResult<RdpLaunchStatusMessage> {
        let registry = self.lock_registry()?;
        registry
            .entries
            .get(&launch_id)
            .map(|entry| entry.current)
            .ok_or_else(|| AppError::not_found("RDP 启动状态已过期"))
    }

    /// Clones the watch receiver for a single consumer; the cancellation of the subscription will not be propagated to the launcher owner.
    fn subscribe(&self, launch_id: RdpLaunchId) -> AppResult<RdpLaunchStatusSubscription> {
        let registry = self.lock_registry()?;
        let receiver = registry
            .entries
            .get(&launch_id)
            .map(|entry| entry.sender.subscribe())
            .ok_or_else(|| AppError::not_found("RDP 启动状态已过期"))?;
        Ok(RdpLaunchStatusSubscription::from_receiver(receiver))
    }
}

/// The final state can only be generated when the request is currently active and the client type matches the requirements. It is forbidden to falsely indicate that the delegate is turned off.
fn status_matches_lifecycle(status: RdpLaunchStatus, lifecycle: RdpClientLifecycle) -> bool {
    match status {
        RdpLaunchStatus::DelegatedToSystem => lifecycle == RdpClientLifecycle::DelegatedToSystem,
        RdpLaunchStatus::Closed => lifecycle == RdpClientLifecycle::ManagedProcess,
        RdpLaunchStatus::Failed { .. } => true,
        RdpLaunchStatus::Requested => false,
    }
}

/// Delete the oldest records from the final state queue. Queue IDs that became invalid due to capacity constraints will be ignored.
fn evict_oldest_terminal(registry: &mut Registry) -> bool {
    while let Some(launch_id) = registry.terminal_order.pop_front() {
        let is_terminal = registry
            .entries
            .get(&launch_id)
            .is_some_and(|entry| entry.current.status.is_terminal());
        if is_terminal {
            registry.entries.remove(&launch_id);
            return true;
        }
    }
    false
}
