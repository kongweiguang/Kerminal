//! Plugin events subscribed to by the generation. The source of the events is explicitly published by the composite root.
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Instant,
};

use kerminal_domain::plugins::{PluginId, PluginRuntimeState};
use kerminal_plugin_protocol::error_code;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    AppError, AppResult,
    plugin_ports::{PluginHostError, PluginProcessPort},
};

use super::host_error;

struct Subscription {
    generation: u64,
    names: BTreeSet<String>,
    cancellation: CancellationToken,
}

/// Subscriptions do not hold process instances; when the process ends, the tokens become invalid, and old subscriptions cannot be reused in subsequent generations.
pub struct PluginEventSubscriptions {
    process: Arc<dyn PluginProcessPort>,
    subscriptions: Mutex<BTreeMap<PluginId, Arc<Subscription>>>,
}

impl PluginEventSubscriptions {
    /// Share the same supervisor with the running service. Notifications are always sent according to the generation at the time of subscription.
    pub fn new(process: Arc<dyn PluginProcessPort>) -> Self {
        Self {
            process,
            subscriptions: Mutex::new(BTreeMap::new()),
        }
    }

    /// Only processes that are verified by the router are accepted; an empty set is used to cancel subscriptions, to avoid rewriting the registration of new processes with old requests.
    pub fn subscribe(
        &self,
        plugin: &PluginId,
        generation: u64,
        names: Vec<String>,
        cancellation: CancellationToken,
    ) -> Result<(), PluginHostError> {
        if cancellation.is_cancelled() {
            return Err(host_error(error_code::CANCELLED));
        }
        if names.len() > 128
            || names.iter().any(|name| {
                name.is_empty() || name.len() > 128 || name.chars().any(char::is_control)
            })
        {
            return Err(host_error(error_code::INVALID_PARAMS));
        }
        if self.process.state(plugin).ok() != Some(PluginRuntimeState::Ready { generation }) {
            return Err(host_error(error_code::STALE));
        }
        let mut subscriptions = self
            .subscriptions
            .lock()
            .map_err(|_| host_error(error_code::INTERNAL_ERROR))?;
        if cancellation.is_cancelled() {
            return Err(host_error(error_code::CANCELLED));
        }
        // During the wait for locking period, the process may have been restarted. Therefore, it is necessary to re-check the original generation before writing or canceling.
        if self.process.state(plugin).ok() != Some(PluginRuntimeState::Ready { generation }) {
            return Err(host_error(error_code::STALE));
        }
        if names.is_empty() {
            subscriptions.remove(plugin);
            return Ok(());
        }
        let entry = Arc::new(Subscription {
            generation,
            names: names.into_iter().collect(),
            cancellation,
        });
        subscriptions.insert(plugin.clone(), Arc::clone(&entry));
        drop(subscriptions);
        if entry.cancellation.is_cancelled() {
            self.remove_if_current(plugin, &entry);
            return Err(host_error(error_code::CANCELLED));
        }
        if self.process.state(plugin).ok() != Some(PluginRuntimeState::Ready { generation }) {
            self.remove_if_current(plugin, &entry);
            return Err(host_error(error_code::STALE));
        }
        Ok(())
    }

    /// The publisher is only required to send data that can be made public to all plugins. If there is a failure in transmission, the error message should be returned accordingly. The publisher cannot claim that all recipients have received the data.
    pub async fn publish(&self, name: &str, payload: Value, deadline: Instant) -> AppResult<usize> {
        self.publish_cancellable(name, payload, deadline, CancellationToken::new())
            .await
    }

    /// The cleanup must interrupt notifications that are waiting, and stop subsequent recipients. Events that have been delivered will not be rolled back or replayed.
    pub async fn publish_cancellable(
        &self,
        name: &str,
        payload: Value,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<usize> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件事件发送已取消"));
        }
        if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
            return Err(AppError::invalid("插件事件名称无效"));
        }
        let targets = self
            .subscriptions
            .lock()
            .map_err(|_| AppError::infrastructure("插件事件订阅不可用"))?
            .iter()
            .map(|(plugin, entry)| (plugin.clone(), Arc::clone(entry)))
            .collect::<Vec<_>>();
        let mut delivered = 0;
        let mut failure = None;
        for (plugin, entry) in targets {
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("插件事件发送已取消"));
            }
            if entry.cancellation.is_cancelled()
                || self.process.state(&plugin).ok()
                    != Some(PluginRuntimeState::Ready {
                        generation: entry.generation,
                    })
            {
                self.remove_if_current(&plugin, &entry);
                continue;
            }
            if !entry.names.contains(name) || !self.is_current(&plugin, &entry) {
                continue;
            }
            if Instant::now() >= deadline {
                failure.get_or_insert_with(|| AppError::timeout("插件事件发送"));
                break;
            }
            let result = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(AppError::cancelled("插件事件发送已取消")),
                _ = entry.cancellation.cancelled() => continue,
                result = self.process.notify(
                    &plugin,
                    entry.generation,
                    "event",
                    json!({"name": name, "payload": payload}),
                    deadline,
                ) => result,
            };
            match result {
                Ok(()) => delivered += 1,
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件事件发送已取消"));
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(delivered),
        }
    }

    /// Check that the snapshot is still currently subscribed to, to avoid canceling or replacing it before starting the old notifications again.
    fn is_current(&self, plugin: &PluginId, entry: &Arc<Subscription>) -> bool {
        self.subscriptions
            .lock()
            .ok()
            .and_then(|subscriptions| {
                subscriptions
                    .get(plugin)
                    .map(|current| Arc::ptr_eq(current, entry))
            })
            .unwrap_or(false)
    }

    /// Cleanup requires a comparison of allocation identities. Old generations that are late cannot be deleted along with new subscriptions of the same plugin.
    fn remove_if_current(&self, plugin: &PluginId, entry: &Arc<Subscription>) {
        if let Ok(mut subscriptions) = self.subscriptions.lock()
            && subscriptions
                .get(plugin)
                .is_some_and(|current| Arc::ptr_eq(current, entry))
        {
            subscriptions.remove(plugin);
        }
    }
}
