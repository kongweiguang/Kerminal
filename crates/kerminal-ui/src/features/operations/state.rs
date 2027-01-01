//! Independent reading status of various operational capabilities, along with protection against expired requests.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
};

use kerminal_application::ApplicationTaskExecutor;
use kerminal_domain::{
    identity::HostId,
    operations::{
        ComposeProjectTarget, ContainerAction, ContainerRuntime, ContainerStatus, ContainerSummary,
        ContainerTarget, NetworkCounterSnapshot, NetworkRateSnapshot, ServerInfoProbeStatus,
        ServerInfoSnapshot, ServerInfoTarget, TmuxSession, TmuxTarget,
    },
};
use tokio_util::sync::CancellationToken;

use super::{OperationsSection, TmuxDetailState};

const SERVER_HISTORY_CAPACITY: usize = 60;

/// Only the session identity is compared. The number of clients, active time, and changes in the
/// working directory do not cause the normal confirmation to become an expired confirmation. The
/// creation time should be checked together with target_ref to prevent the tmux server from reusing
/// the original ID after restarting.
/// @author kongweiguang
pub(super) fn tmux_confirmation_session_matches(
    expected: &TmuxSession,
    current: Option<&TmuxSession>,
) -> bool {
    current.is_some_and(|current| {
        expected.id == current.id
            && expected.name == current.name
            && expected.created_at == current.created_at
            && expected.target_ref == current.target_ref
    })
}

/// After switching panes with the same target, the kill receipt is suppressed by the viewing
/// generation. Only when the session is confirmed and the identity includes the creation time, will
/// the gate be frozen and cleared. If a stable identity is not available, it is better to retain
/// the old details to avoid mistaking the recreated session with an already deleted object. It also
/// prevents changing the status of the new pane, confirming or selecting the current session.
/// @author kongweiguang
pub(super) struct TmuxKilledDetailGuard {
    target: TmuxTarget,
    target_generation: u64,
    detail_generation: u64,
    session: TmuxSession,
}

impl TmuxKilledDetailGuard {
    /// The details of the session must point to the same ID, and the confirmation session should
    /// include a creation time. Otherwise, it will be impossible to prove that the old details
    /// correspond to the object that was successfully deleted. Subsequent cleanup operations may
    /// accidentally affect sessions with the same ID after reselection or reconstruction.
    /// @author kongweiguang
    pub(super) fn freeze(
        target: &TmuxTarget,
        target_generation: u64,
        details: &TmuxDetailState,
        confirmed_session: Option<&TmuxSession>,
    ) -> Option<Self> {
        let session = confirmed_session?;
        if session.created_at.is_none()
            || details.session_id.as_deref() != Some(session.id.as_str())
        {
            return None;
        }
        Some(Self {
            target: target.clone(),
            target_generation,
            detail_generation: details.generation,
            session: session.clone(),
        })
    }

    /// Only when the complete target, generation, detailed generation, and selected sessions remain
    /// unchanged, and the current list is still usable, can the confirmation be cleared. Clearing
    /// is only allowed after verifying the identity of the original session. In cases where quick
    /// reselection, changes in targets, or unknown identities occur, the records are retained as a
    /// precaution.
    ///
    /// The `session_created` of tmux only has second-level precision. A quick restart of the server
    /// may reuse the ID, name, target, and creation time. When identities collide, the list refresh
    /// does not reload details; the generation remains frozen at the current value. Therefore, what
    /// is cleared here is only the old window/capture of the deleted session when it was submitted.
    /// Any reselection or reloading of the window/spill pane list will increment the generation and
    /// prevent cleanup. Individual capture operations do not increment the generation, but are
    /// still subject to the constraints of the target/view gate. Additionally, after cleanup, the
    /// new target will not be written back with the old record.
    /// @author kongweiguang
    pub(super) fn can_clear(
        &self,
        kill_succeeded: bool,
        target: &TmuxTarget,
        target_generation: u64,
        details: &TmuxDetailState,
        sessions: &[TmuxSession],
    ) -> bool {
        kill_succeeded
            && &self.target == target
            && self.target_generation == target_generation
            && self.detail_generation == details.generation
            && details.session_id.as_deref() == Some(self.session.id.as_str())
            && tmux_confirmation_session_matches(
                &self.session,
                sessions
                    .iter()
                    .find(|session| session.id == self.session.id),
            )
    }
}

/// The tmux return message may take some time to reach the user’s screen, especially if the user
/// switches panes, hides windows, or performs operations in a sequence of A→B→A. The identity must
/// be associated with both the entire query target and the current operation. Otherwise, delayed
/// messages might be mixed up with other profiles/sockets, or overwrite the notifications from
/// previous operations. This example only represents the identity, without any execution status
/// information, and does not trigger any replaying of events.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum TmuxMutationIdentity {
    Create,
    Rename { session_id: String },
    Kill { session_id: String },
    Detach { session_id: String },
}

/// After leaving the original target, a write-back receipt is still pending delivery. Only the
/// content is saved; when restored, only one consumption operation is performed, and the object is
/// removed from memory. This prevents the need to perform write operations again or repeat the
/// notification process when returning to the old target.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct TmuxMutationFeedback {
    pub(super) target: TmuxTarget,
    pub(super) identity: TmuxMutationIdentity,
    pub(super) message: String,
}

/// The number of write-back receipts that can be retained for delivery is limited. In normal usage,
/// there are very few cases where targets need to be removed from the list immediately. If the
/// limit is exceeded, it means that there are already older historical results available; in such
/// cases, simply removing the oldest result will suffice to maintain a finite size of the list. No
/// cumulative storage or persistence mechanisms are used here.
///
/// @author kongweiguang
pub(super) const TMUX_DEFERRED_FEEDBACK_CAPACITY: usize = 8;

/// The number of lost items is incremented when results are discarded due to overflow or
/// overlapping with other entries. Only the total number of items is counted, and the actual text
/// content is not saved. Therefore, the upper limit on the status remains constant, and does not
/// increase over time as historical data accumulates.
///
/// @author kongweiguang
pub(super) type TmuxFeedbackLosses = usize;

/// The old feedback messages related to the same target and operation will be overwritten by the
/// new ones. This prevents unnecessary retries or duplicate submissions. When capacity limits are
/// reached, the oldest entry will be removed. All entries that are overwritten or removed have not
/// yet been displayed. If these entries are discarded silently, users may misinterpret “only the
/// latest results” as meaning “there is only one result”. Therefore, each time an entry is
/// discarded, the number of lost entries increases. The view will notify users explicitly when the
/// next available result becomes available. No fake deliveries or automatic re-rendering of data is
/// allowed here.
///
/// @author kongweiguang
pub(super) fn defer_tmux_feedback(
    queue: &mut VecDeque<TmuxMutationFeedback>,
    losses: &mut TmuxFeedbackLosses,
    entry: TmuxMutationFeedback,
) {
    let mut dropped = 0usize;
    queue.retain(|stored| {
        if stored.target == entry.target && stored.identity == entry.identity {
            dropped += 1;
            false
        } else {
            true
        }
    });
    queue.push_back(entry);
    while queue.len() > TMUX_DEFERRED_FEEDBACK_CAPACITY {
        queue.pop_front();
        dropped += 1;
    }
    *losses = losses.saturating_add(dropped);
}

/// Format the discard count as a one-time explicit message. Only report the number of items
/// discarded along with the reasons for discarding them. Do not include information about the
/// target or result’s origin. This prevents falsely reporting the results of discarding items that
/// belong to other targets, and also avoids reperforming any write operations based on such
/// information.
///
/// @author kongweiguang
pub(super) fn tmux_feedback_loss_notice(count: TmuxFeedbackLosses) -> String {
    crate::locale::text(
        format!("另有 {count} 条较早的 tmux 操作结果未展示（暂存有界，已被覆盖或丢弃）。"),
        format!("{count} earlier tmux result(s) were not shown; the bounded backlog dropped them."),
    )
    .to_string()
}

/// When returning to the target, all of the notifications related to that target are retrieved at
/// once. These notifications are then concatenated in the order they were received, and
/// subsequently removed from the system. Once the notifications are retrieved, they disappear from
/// display. It is ensured that each notification is displayed only once; no automatic replay of
/// write operations occurs, and any failed or unknown results of other targets are not included in
/// the display.
///
/// @author kongweiguang
pub(super) fn take_deferred_tmux_feedback(
    queue: &mut VecDeque<TmuxMutationFeedback>,
    target: &TmuxTarget,
) -> Option<String> {
    let mut messages = Vec::new();
    queue.retain(|entry| {
        if &entry.target == target {
            messages.push(entry.message.clone());
            false
        } else {
            true
        }
    });
    (!messages.is_empty()).then(|| messages.join("\n"))
}

/// The server details only display the projected results, without duplicating measurements or discarding any samples from the same target.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ServerInfoPanel {
    #[default]
    Overview,
    Resources,
    Processes,
}

/// The resource page and overview share the same interface scope. By default, the main link is focused, while explicit extended filtering is retained.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::features::operations) enum ServerNetworkFilter {
    #[default]
    Primary,
    All,
    Virtual,
}

/// Disk list filtering range; by default, virtual and loop-mounted points are hidden. Users can switch to view all mounted items at any time.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::features::operations) enum ServerDiskFilter {
    #[default]
    Primary,
    All,
}

/// Determines whether the file system represents a virtual, memory-based, or loopback device. By default, disk views are filtered to highlight actual storage volumes.
///
/// @author kongweiguang
pub(super) fn is_virtual_disk_filesystem(filesystem: &str, mount: &str) -> bool {
    let fs = filesystem.trim().to_ascii_lowercase();
    let mount_lower = mount.trim().to_ascii_lowercase();
    matches!(
        fs.as_str(),
        "tmpfs" | "devtmpfs" | "overlay" | "squashfs" | "proc" | "sysfs" | "cgroup" | "cgroup2"
    ) || fs.starts_with("/dev/loop")
        || fs.starts_with("loop")
        || fs.contains("squashfs")
        || mount_lower.starts_with("/snap/")
}

/// Return disk slice references based on the specified filtering criteria. If all primary filters are satisfied, the original entries will be retained, preventing the page from being mistakenly marked as empty.
///
/// @author kongweiguang
pub(super) fn filtered_disks(
    disks: &[kerminal_domain::operations::DiskSnapshot],
    filter: ServerDiskFilter,
) -> Vec<&kerminal_domain::operations::DiskSnapshot> {
    match filter {
        ServerDiskFilter::All => disks.iter().collect(),
        ServerDiskFilter::Primary => {
            let primary = disks
                .iter()
                .filter(|disk| !is_virtual_disk_filesystem(&disk.filesystem, &disk.mount))
                .collect::<Vec<_>>();
            if primary.is_empty() {
                disks.iter().collect()
            } else {
                primary
            }
        }
    }
}

/// In the YAML composition page, preview the entry source. This allows for the use of a back button to navigate back to the original page or tab.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::features::operations) enum ComposeYamlOrigin {
    #[default]
    Overview,
    Containers,
    List,
}

/// Network interfaces are categorized by name. Those with unknown names are still considered as physical interfaces, to avoid hiding custom-designed network cards.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ServerNetworkRole {
    Bridge,
    Loopback,
    Physical,
    Tunnel,
    Virtual,
}

/// Maps common Linux bridging, loopback, tunneling, and virtual interface prefixes to corresponding roles in the interface configuration.
///
/// @author kongweiguang
pub(super) fn network_interface_role(name: &str) -> ServerNetworkRole {
    let name = name.to_ascii_lowercase();
    if name == "lo" {
        ServerNetworkRole::Loopback
    } else if ["br-", "bridge", "docker", "virbr"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
    {
        ServerNetworkRole::Bridge
    } else if ["tun", "tap", "tailscale", "wg", "zt"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
    {
        ServerNetworkRole::Tunnel
    } else if ["veth", "cni", "flannel", "kube-ipvs", "dummy"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
    {
        ServerNetworkRole::Virtual
    } else {
        ServerNetworkRole::Physical
    }
}

/// First, sort all interfaces based on their throughput or number of calls. Then, filter out those interfaces that belong to certain roles. If there are no physical interfaces available, then choose the highest-ranked interface that isn’t a loopback interface.
///
/// @author kongweiguang
pub(super) fn filtered_network_rates<'a>(
    rates: &'a [NetworkRateSnapshot],
    counters: &[NetworkCounterSnapshot],
    filter: ServerNetworkFilter,
) -> Vec<&'a NetworkRateSnapshot> {
    let has_rate_sample = rates
        .iter()
        .any(|rate| rate.rx_bytes_per_second.is_some() || rate.tx_bytes_per_second.is_some());
    let counter_totals = counters
        .iter()
        .map(|counter| {
            (
                counter.name.as_str(),
                counter.rx_bytes as f64 + counter.tx_bytes as f64,
            )
        })
        .collect::<HashMap<_, _>>();
    let score = |rate: &NetworkRateSnapshot| {
        if has_rate_sample {
            rate.rx_bytes_per_second.unwrap_or(0.0) + rate.tx_bytes_per_second.unwrap_or(0.0)
        } else {
            counter_totals
                .get(rate.name.as_str())
                .copied()
                .unwrap_or(0.0)
        }
    };
    let mut ranked = rates.iter().collect::<Vec<_>>();
    ranked.sort_by(|left, right| {
        score(right)
            .partial_cmp(&score(left))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    match filter {
        ServerNetworkFilter::All => ranked,
        ServerNetworkFilter::Virtual => ranked
            .into_iter()
            .filter(|rate| {
                matches!(
                    network_interface_role(&rate.name),
                    ServerNetworkRole::Bridge
                        | ServerNetworkRole::Tunnel
                        | ServerNetworkRole::Virtual
                )
            })
            .collect(),
        ServerNetworkFilter::Primary => {
            let physical = ranked
                .iter()
                .copied()
                .filter(|rate| network_interface_role(&rate.name) == ServerNetworkRole::Physical)
                .collect::<Vec<_>>();
            if physical.is_empty() {
                ranked
                    .into_iter()
                    .filter(|rate| {
                        network_interface_role(&rate.name) != ServerNetworkRole::Loopback
                    })
                    .take(1)
                    .collect()
            } else {
                physical
            }
        }
    }
}

/// Container state filtering uses domain-specific states, and does not rely on localized status texts to determine the running state of containers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ContainerStatusFilter {
    #[default]
    All,
    Running,
}

/// The confirmed container change request is a single parameter snapshot between the UI and the Root live-context gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerMutationRequest {
    pub(super) target: ContainerTarget,
    pub(super) action: ContainerAction,
    pub(super) force: bool,
}

/// Historical data only preserves the true sampling values at the Fast level; missing fields are set to None, and cannot be represented as zero.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ServerInfoHistorySample {
    pub(super) sampled_at_unix_ms: u64,
    pub(super) cpu_percent: Option<f64>,
    pub(super) memory_percent: Option<f64>,
    pub(super) receive_bytes_per_second: Option<f64>,
    pub(super) transmit_bytes_per_second: Option<f64>,
}

/// The slow-speed resource sequence preserves the actual hierarchical time values. Invalid or missing readings are represented as breakpoints, rather than zero values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ServerInfoMetricSample {
    pub(super) sampled_at_unix_ms: u64,
    pub(super) value: Option<f64>,
}

/// Each panel instance maintains its own bounded sampling queue. Any changes to the target will cause the old target curve to be cleared.
#[derive(Default)]
pub(super) struct ServerInfoHistory {
    target: Option<ServerInfoTarget>,
    samples: VecDeque<ServerInfoHistorySample>,
    disk_samples: VecDeque<ServerInfoMetricSample>,
    gpu_samples: VecDeque<ServerInfoMetricSample>,
    disk_mount: Option<String>,
    last_disk_at_unix_ms: Option<u64>,
    last_gpu_at_unix_ms: Option<u64>,
}

/// Containers in the Compose project groups are maintained in their original order. Containers without any project tags are categorized separately.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ContainerProjectGroup {
    pub(super) project: Option<String>,
    pub(super) compose_group: bool,
    pub(super) target: Option<ComposeProjectTarget>,
    pub(super) containers: Vec<ContainerSummary>,
}

impl ServerInfoHistory {
    /// Each level only adds new points when its sampling time progresses; the overview network curve reuses the Primary interface and the main branch fallback rules.
    ///
    /// @author kongweiguang
    pub(super) fn record(&mut self, snapshot: &ServerInfoSnapshot) -> bool {
        if self.target.as_ref() != Some(&snapshot.target) {
            self.target = Some(snapshot.target.clone());
            self.samples.clear();
            self.disk_samples.clear();
            self.gpu_samples.clear();
            self.disk_mount = None;
            self.last_disk_at_unix_ms = None;
            self.last_gpu_at_unix_ms = None;
        }
        let mut recorded = false;
        if let Some(sampled_at_unix_ms) = snapshot.sample_times.fast_at_unix_ms
            && self
                .samples
                .back()
                .is_none_or(|sample| sample.sampled_at_unix_ms < sampled_at_unix_ms)
        {
            let memory_percent = match (snapshot.memory.used_bytes, snapshot.memory.total_bytes) {
                (Some(used), Some(total)) if total > 0 => {
                    Some((used as f64 * 100.0 / total as f64).clamp(0.0, 100.0))
                }
                _ => None,
            };
            let (receive_bytes_per_second, transmit_bytes_per_second) =
                primary_network_rate_totals(&snapshot.network_rates, &snapshot.network_counters);
            self.samples.push_back(ServerInfoHistorySample {
                sampled_at_unix_ms,
                cpu_percent: bounded_percent(snapshot.cpu.usage_percent),
                memory_percent,
                receive_bytes_per_second,
                transmit_bytes_per_second,
            });
            trim_history(&mut self.samples);
            recorded = true;
        }

        if let Some(sampled_at_unix_ms) = snapshot.sample_times.slow_at_unix_ms
            && self
                .last_disk_at_unix_ms
                .is_none_or(|last| last < sampled_at_unix_ms)
        {
            self.last_disk_at_unix_ms = Some(sampled_at_unix_ms);
            let disk = if snapshot.disk_probe_status == ServerInfoProbeStatus::Available {
                snapshot
                    .disks
                    .iter()
                    .find(|disk| disk.mount == "/")
                    .or_else(|| snapshot.disks.first())
            } else {
                None
            };
            if let Some(disk) = disk
                && self.disk_mount.as_deref() != Some(disk.mount.as_str())
            {
                // Do not combine the capacities of different mount points into a single curve; the current card always corresponds to the same file system.
                self.disk_samples.clear();
                self.disk_mount = Some(disk.mount.clone());
            }
            let value = disk.and_then(|disk| {
                let used = disk.used_bytes?;
                let total = disk.total_bytes?;
                (total > 0).then(|| bounded_percent(Some(used as f64 * 100.0 / total as f64)))?
            });
            self.disk_samples.push_back(ServerInfoMetricSample {
                sampled_at_unix_ms,
                value,
            });
            trim_history(&mut self.disk_samples);
            recorded = true;
        }

        if let Some(sampled_at_unix_ms) = snapshot.sample_times.gpu_at_unix_ms
            && self
                .last_gpu_at_unix_ms
                .is_none_or(|last| last < sampled_at_unix_ms)
        {
            self.last_gpu_at_unix_ms = Some(sampled_at_unix_ms);
            let value = if snapshot.gpu_probe_status == ServerInfoProbeStatus::Available {
                let readings = snapshot
                    .gpus
                    .iter()
                    .filter_map(|gpu| bounded_percent(gpu.utilization_percent))
                    .collect::<Vec<_>>();
                (!readings.is_empty()).then(|| readings.iter().sum::<f64>() / readings.len() as f64)
            } else {
                None
            };
            self.gpu_samples.push_back(ServerInfoMetricSample {
                sampled_at_unix_ms,
                value,
            });
            trim_history(&mut self.gpu_samples);
            recorded = true;
        }
        recorded
    }

    /// Only the current ticket that is still being loaded can simultaneously complete the snapshot process and write data to the curve. Late results will not contaminate the historical targets.
    ///
    /// @author kongweiguang
    pub(super) fn complete_if_current(
        &mut self,
        section: &mut SectionState<ServerInfoSnapshot>,
        ticket: &LoadTicket,
        snapshot: ServerInfoSnapshot,
    ) -> bool {
        if !section.is_current(ticket) {
            return false;
        }
        self.record(&snapshot);
        section.complete(ticket, Ok(snapshot))
    }

    /// Return to the actual historical point. The render layer is only responsible for presenting the results and cannot alter the sampling time.
    ///
    /// @author kongweiguang
    pub(super) fn samples(&self) -> &VecDeque<ServerInfoHistorySample> {
        &self.samples
    }

    /// When the target is switched or reset, all historical data is completely cleared, preventing any old targets or outdated curves from being incorporated into the new target.
    ///
    /// @author kongweiguang
    pub(super) fn clear(&mut self) {
        self.target = None;
        self.samples.clear();
        self.disk_samples.clear();
        self.gpu_samples.clear();
        self.disk_mount = None;
        self.last_disk_at_unix_ms = None;
        self.last_gpu_at_unix_ms = None;
    }

    /// Return the time series data of slow disk readings for use in graphical representations and hover-based notifications.
    ///
    /// @author kongweiguang
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "供 operations_monitor 回归测试核对采样重置")
    )]
    pub(super) fn disk_samples(&self) -> &VecDeque<ServerInfoMetricSample> {
        &self.disk_samples
    }

    /// Return the GPU sampling time series for further analysis through chart hover notifications.
    ///
    /// @author kongweiguang
    pub(super) fn gpu_samples(&self) -> &VecDeque<ServerInfoMetricSample> {
        &self.gpu_samples
    }

    /// Returns the name of the mount point corresponding to the current disk's historical curve.
    ///
    /// @author kongweiguang
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "供 operations_monitor 回归测试核对采样重置")
    )]
    pub(super) fn disk_mount(&self) -> Option<&str> {
        self.disk_mount.as_deref()
    }

    /// Returns the timestamp of the last slow disk sampling event (in Unix milliseconds).
    ///
    /// @author kongweiguang
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "供 operations_monitor 回归测试核对采样重置")
    )]
    pub(super) fn last_disk_at_unix_ms(&self) -> Option<u64> {
        self.last_disk_at_unix_ms
    }

    /// Returns the timestamp of the last GPU sampling event (in Unix milliseconds).
    ///
    /// @author kongweiguang
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "供 operations_monitor 回归测试核对采样重置")
    )]
    pub(super) fn last_gpu_at_unix_ms(&self) -> Option<u64> {
        self.last_gpu_at_unix_ms
    }
}

/// Only those readings that fall within the specified physical percentage range are considered for analysis as potential trends. Data that exceeds these boundaries is treated as breakpoints, and not considered part of the boundary values.
///
/// @author kongweiguang
fn bounded_percent(value: Option<f64>) -> Option<f64> {
    value.filter(|value| value.is_finite() && (0.0..=100.0).contains(value))
}

/// Summarize the values of all non-negative variables. Skip those variables for which no data is available from any interface. Retain trend breakpoints when the direction of the trend is completely unknown.
///
/// @author kongweiguang
fn sum_network_rates(values: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    let mut sum = 0.0;
    let mut count = 0;
    for value in values
        .flatten()
        .filter(|value| value.is_finite() && *value >= 0.0)
    {
        sum += value;
        if !sum.is_finite() {
            return None;
        }
        count += 1;
    }
    (count > 0).then_some(sum)
}

/// Only the readings from the Primary interface are summarized. If a certain direction is missing, it is left as null to prevent other roles from using this path as the main link.
///
/// @author kongweiguang
fn primary_network_rate_totals(
    rates: &[NetworkRateSnapshot],
    counters: &[NetworkCounterSnapshot],
) -> (Option<f64>, Option<f64>) {
    let primary = filtered_network_rates(rates, counters, ServerNetworkFilter::Primary);
    let receive = sum_network_rates(primary.iter().map(|rate| rate.rx_bytes_per_second));
    let transmit = sum_network_rates(primary.iter().map(|rate| rate.tx_bytes_per_second));
    (receive, transmit)
}

/// Allow curves at all levels to share a bounded window, without relying on the number of loop refreshes to determine the actual time.
///
/// @author kongweiguang
fn trim_history<T>(samples: &mut VecDeque<T>) {
    while samples.len() > SERVER_HISTORY_CAPACITY {
        samples.pop_front();
    }
}

/// Map the timestamp and data within the specified range to the 0–1 coordinate system. Missing or out-of-bounds samples will be handled by the caller as pen-up breakpoints.
///
/// @author kongweiguang
pub(super) fn time_series_position(
    sampled_at_unix_ms: u64,
    value: f64,
    start_at_unix_ms: u64,
    end_at_unix_ms: u64,
    minimum: f64,
    maximum: f64,
) -> Option<(f64, f64)> {
    if !value.is_finite()
        || value < minimum
        || value > maximum
        || !minimum.is_finite()
        || !maximum.is_finite()
        || maximum <= minimum
    {
        return None;
    }
    let x = if end_at_unix_ms <= start_at_unix_ms {
        0.5
    } else {
        sampled_at_unix_ms.saturating_sub(start_at_unix_ms) as f64
            / end_at_unix_ms.saturating_sub(start_at_unix_ms) as f64
    };
    let y = 1.0 - (value - minimum) / (maximum - minimum);
    Some((x.clamp(0.0, 1.0), y))
}

/// The rate follows the byte conversion and unit labels used in the main configuration. When there is no difference between the first snapshot and previous snapshots, it does not show any sampling during the process.
///
/// @author kongweiguang
pub(super) fn network_rate_label(value: Option<f64>) -> String {
    let Some(value) = value else {
        return crate::locale::text("采样中", "Sampling…").to_string();
    };
    if !value.is_finite() || value < 0.0 {
        return "—".to_owned();
    }
    if value >= 1_099_511_627_776.0 {
        format!("{:.1} TB/s", value / 1_099_511_627_776.0)
    } else if value >= 1_073_741_824.0 {
        format!("{:.1} GB/s", value / 1_073_741_824.0)
    } else if value >= 1_048_576.0 {
        format!("{:.1} MB/s", value / 1_048_576.0)
    } else if value >= 1024.0 {
        format!("{:.1} KB/s", value / 1024.0)
    } else {
        format!("{value:.0} B/s")
    }
}

/// Filter containers based on their operational status and available search fields. The “Stopped” category only includes containers that are no longer running.
///
/// @author kongweiguang
pub(super) fn filter_containers(
    containers: &[ContainerSummary],
    query: &str,
    status_filter: ContainerStatusFilter,
) -> Vec<ContainerSummary> {
    let query = query.trim().to_lowercase();
    containers
        .iter()
        .filter(|container| match status_filter {
            ContainerStatusFilter::All => true,
            ContainerStatusFilter::Running => container.status == ContainerStatus::Running,
        })
        .filter(|container| {
            if query.is_empty() {
                return true;
            }

            let matches = |candidate: &str| candidate.to_lowercase().contains(&query);
            let runtime = match container.target.runtime {
                ContainerRuntime::Docker => "docker",
                ContainerRuntime::Podman => "podman",
            };
            [
                container.name.as_str(),
                container.short_id.as_str(),
                container.target.container_id.as_str(),
                container.image.as_str(),
                container.status_text.as_str(),
                runtime,
            ]
            .into_iter()
            .any(matches)
                || container.ports.iter().any(|port| matches(port))
                || container.compose.as_ref().is_some_and(|compose| {
                    compose
                        .project
                        .iter()
                        .chain(compose.service.iter())
                        .chain(compose.working_dir.iter())
                        .chain(compose.config_files.iter())
                        .chain(compose.config_paths.iter())
                        .any(|candidate| matches(candidate))
                })
        })
        .cloned()
        .collect()
}

/// Construct a complete Compose target from the same row of tags. If any fields are missing, the items will not be merged, and the execution scope will also remain unchanged.
///
/// @author kongweiguang
pub(super) fn compose_target(container: &ContainerSummary) -> Option<ComposeProjectTarget> {
    let metadata = container.compose.as_ref()?;
    Some(ComposeProjectTarget {
        host_id: container.target.host_id.clone(),
        runtime: container.target.runtime,
        project: metadata.project.clone()?,
        working_dir: metadata.working_dir.clone()?,
        // The original order of elements in config_files may represent overlapping semantics. Therefore, these elements are neither sorted nor normalized.
        config_files: (!metadata.config_files.is_empty()).then(|| metadata.config_files.clone())?,
    })
}

/// The containers are precisely grouped according to the complete ComposeProjectTarget structure. Incomplete metadata is retained individually, while standalone instances remain aggregated.
///
/// @author kongweiguang
pub(super) fn group_container_projects(
    containers: Vec<ContainerSummary>,
) -> Vec<ContainerProjectGroup> {
    let mut groups: Vec<ContainerProjectGroup> = Vec::new();
    for container in containers {
        let compose_group = container.compose.is_some();
        let target = compose_target(&container);
        let project = target
            .as_ref()
            .map(|target| target.project.clone())
            .or_else(|| {
                container
                    .compose
                    .as_ref()
                    .and_then(|compose| compose.project.clone())
            });
        let existing_group = if let Some(target) = target.as_ref() {
            groups
                .iter_mut()
                .find(|group| group.target.as_ref() == Some(target))
        } else if !compose_group {
            groups.iter_mut().find(|group| !group.compose_group)
        } else {
            // When project names are the same, but the working directories or configuration files are missing, it’s not possible to ensure that the execution goals are also the same. In such cases, it’s necessary to keep each group of projects as independent entities.
            None
        };
        if let Some(group) = existing_group {
            group.containers.push(container);
        } else {
            groups.push(ContainerProjectGroup {
                project,
                compose_group,
                target,
                containers: vec![container],
            });
        }
    }
    groups
}

/// After stopping or removing certain items, empty entries should be restored to their original positions. Items with the same name but in different directories, or those with different configuration orders, will never be merged together.
pub(super) fn group_container_projects_with_retained(
    containers: Vec<ContainerSummary>,
    projects: &[ComposeProjectTarget],
) -> Vec<ContainerProjectGroup> {
    let mut groups = group_container_projects(containers);
    for target in projects {
        if !groups
            .iter()
            .any(|group| group.target.as_ref() == Some(target))
        {
            groups.push(ContainerProjectGroup {
                project: Some(target.project.clone()),
                compose_group: true,
                target: Some(target.clone()),
                containers: Vec::new(),
            });
        }
    }
    groups
}

/// Panels embedded directly in ToolRail can lock their own sections; the full workbench remains accessible and can be switched between freely.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SectionSelection {
    active: OperationsSection,
    fixed: bool,
}

impl SectionSelection {
    /// The complete workspace defaults to displaying the server area, and allows for navigation to change the selected option.
    pub(super) const fn dashboard() -> Self {
        Self {
            active: OperationsSection::ServerInfo,
            fixed: false,
        }
    }

    /// The independent panel is locked to the specified block, ensuring that it remains unaffected by the view states of other rail slots.
    pub(super) const fn fixed(section: OperationsSection) -> Self {
        Self {
            active: section,
            fixed: true,
        }
    }

    /// Only complete switching between workstations is allowed. The return value indicates that the content has indeed changed.
    pub(super) fn select(&mut self, section: OperationsSection) -> bool {
        if self.fixed || self.active == section {
            return false;
        }
        self.active = section;
        true
    }

    /// Returns the currently drawn capability block.
    pub(super) const fn active(self) -> OperationsSection {
        self.active
    }

    /// Determine whether the instance operates on a fixed block panel.
    pub(super) const fn is_fixed(self) -> bool {
        self.fixed
    }

    /// The refresh of a fixed panel only affects the block itself. For the entire workbench, `None` indicates that all elements should be refreshed.
    pub(super) const fn refresh_scope(self) -> Option<OperationsSection> {
        if self.fixed { Some(self.active) } else { None }
    }

    /// Forwarded subscription status can only be held by the full dashboard or the dedicated Ports panel.
    pub(super) const fn watches_forwards(self) -> bool {
        !self.fixed || matches!(self.active, OperationsSection::PortForwards)
    }
}

/// Each section is loaded independently, ensuring that failures in tmux or containers do not interfere with other available monitoring data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SectionPhase {
    /// The target has not been read yet.
    NotLoaded,
    /// The request is in progress; any existing snapshots can continue to be displayed and marked as old data.
    Loading,
    /// The last read was successful.
    Ready,
    /// The last read failed; the old snapshot is still retained for users to identify and retry.
    Failed,
    /// The current query has been canceled; the old snapshot remains retained, and no results are returned, which still does not count as a successful operation.
    Cancelled,
}

/// The request ticket for the current section; the cancel token allows the target to switch and refresh repeatedly, enabling collaborative termination of old requests.
#[derive(Clone)]
pub(super) struct LoadTicket {
    /// The target generation selected when the request was initiated.
    pub(super) target_generation: u64,
    /// The request number increases with each refresh under the same target.
    pub(super) request_id: u64,
    /// It is held by the section and canceled when there is a switch between new requests/targets.
    pub(super) cancellation: CancellationToken,
}

/// The data within a section is separated from the failure status. In case of failure, false
/// positives due to unreadable data are not treated as empty results. The underlying mechanism uses
/// `primitives::RequestGate` to maintain a monotonic non-zero generation and cancellation process
/// for destructors. There is no need to manually manage tokens anymore.
///
/// @author kongweiguang
pub(super) struct SectionState<T> {
    data: Option<T>,
    phase: SectionPhase,
    background_loading: bool,
    error: Option<String>,
    target_generation: u64,
    gate: crate::primitives::RequestGate,
}

/// The sharing details panel only accepts the receipt of the most recent click, and cancels old
/// operations when new requests arrive. The `primitives::RequestGate` is reused directly to
/// maintain a continuous generation and cancellation process; there is no need to manually write
/// the token state machine again.
///
/// @author kongweiguang
#[derive(Default)]
pub(super) struct LatestRequestState {
    gate: crate::primitives::RequestGate,
    in_flight: bool,
}

/// The ticket for a single use case request; the cancel token is also submitted in the application use case.
#[derive(Clone)]
pub(super) struct LatestRequestTicket {
    inner: crate::primitives::RequestTicket,
    pub(super) cancellation: CancellationToken,
}

/// After the record view leaves, there may be changes to the target. When returning, it is necessary to read the authoritative snapshot again.
#[derive(Default)]
pub(super) struct DirtyOperationTargets {
    containers: Vec<(Option<HostId>, ContainerRuntime)>,
    /// It only records the unverified status of the current complete tmux query targets. When a
    /// target is reset, it discards the old snapshot and re-attributes it as unverified. Therefore,
    /// there is no need to retain the “dirty” flag for historical targets when leaving the target.
    /// Even if the first read fails or only indicates that the capability is unavailable, this flag
    /// will still be retained and will continue to be retried upon activation. This ensures that
    /// the state has a fixed upper limit, and also prevents the loss of opportunities for recovery
    /// in case of unknown results after writing.
    tmux_target: Option<TmuxTarget>,
}

/// tmux separates the processes of querying the target list and updating the state of individual panes. This ensures that new panes do not lose information about old targets, thereby avoiding any issues related to dirty lists.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TmuxMutationDisposition {
    pub(super) refresh_current_target: bool,
    pub(super) update_current_view: bool,
}

impl DirtyOperationTargets {
    /// Binding the delay notification for containers to the original host/runtime is required. Only when both semantic targets match is immediate refresh allowed.
    pub(super) fn container_mutation_completed(
        &mut self,
        target_host: Option<HostId>,
        target_runtime: ContainerRuntime,
        current_host: &Option<HostId>,
        current_runtime: ContainerRuntime,
    ) -> bool {
        self.mark_container_dirty(target_host.clone(), target_runtime);
        target_host.as_ref() == current_host.as_ref() && target_runtime == current_runtime
    }

    /// It is recorded that the container's state may be modified by external terminals during operation. It is necessary to wait for authoritative confirmation from the corresponding target before proceeding.
    pub(super) fn mark_container_dirty(
        &mut self,
        host_id: Option<HostId>,
        runtime: ContainerRuntime,
    ) {
        if !self
            .containers
            .iter()
            .any(|(host, candidate)| host == &host_id && *candidate == runtime)
        {
            self.containers.push((host_id, runtime));
        }
    }

    /// The dirty flag will only be cleared after the target of the same container is successfully reread. Snapshots that fail will not be considered verified.
    pub(super) fn container_refreshed(
        &mut self,
        host_id: &Option<HostId>,
        runtime: ContainerRuntime,
    ) {
        self.containers
            .retain(|(host, candidate)| host != host_id || *candidate != runtime);
    }

    /// Determine whether there are any container changes on the specified host that have not been updated by an authoritative source.
    ///
    /// @author kongweiguang
    pub(super) fn container_is_dirty(
        &self,
        host_id: &Option<HostId>,
        runtime: ContainerRuntime,
    ) -> bool {
        self.containers
            .iter()
            .any(|(host, candidate)| host == host_id && *candidate == runtime)
    }

    /// Bind the delayed tmux receipt to the original query target. Only when the `TmuxTarget` is
    /// complete, will the current list be refreshed. The pane status still only accepts the same
    /// generation as before, to avoid conflicts between different targets of Local profile or
    /// socket.
    ///
    /// Old target receipts are not cached: When switching back to an old target, the target is
    /// reset and marked as unconfirmed again. As a result, there’s no need to retain an infinite
    /// amount of historical data, and any attempts at retrying after failures are also not lost.
    ///
    /// @author kongweiguang
    pub(super) fn tmux_mutation_completed(
        &mut self,
        target: TmuxTarget,
        current_target: &TmuxTarget,
        mutation_view_generation: u64,
        current_view_generation: u64,
    ) -> TmuxMutationDisposition {
        let refresh_current_target = &target == current_target;
        if refresh_current_target {
            self.mark_tmux_dirty(target);
        }
        TmuxMutationDisposition {
            refresh_current_target,
            update_current_view: refresh_current_target
                && mutation_view_generation == current_view_generation,
        }
    }

    /// Records the uncorrected status of the current target. Any subsequent resets of the target will overwrite this information. Historical data will not be retained.
    ///
    /// @author kongweiguang
    pub(super) fn mark_tmux_dirty(&mut self, target: TmuxTarget) {
        self.tmux_target = Some(target);
    }

    /// Only those unconfirmed items that still belong to the current complete query target can be considered “dirty”.
    ///
    /// @author kongweiguang
    pub(super) fn tmux_is_dirty(&self, target: &TmuxTarget) -> bool {
        self.tmux_target.as_ref() == Some(target)
    }

    /// Once a complete query target is successfully refreshed, any currently unconfirmed targets will be cleared. Failed queries, other targets, or outdated tickets cannot be processed as replacements.
    ///
    /// @author kongweiguang
    pub(super) fn tmux_refreshed(&mut self, target: &TmuxTarget) {
        if self.tmux_is_dirty(target) {
            self.tmux_target = None;
        }
    }
}

impl LatestRequestState {
    /// When starting a new request, it is necessary to cancel the previous request to prevent late network results from overwriting the objects that the user has just selected.
    ///
    /// @author kongweiguang
    pub(super) fn begin(&mut self) -> LatestRequestTicket {
        let inner = self.gate.begin();
        let cancellation = inner.clone_token();
        self.in_flight = true;
        LatestRequestTicket {
            inner,
            cancellation,
        }
    }

    /// Only accepts requests that are still being processed. This prevents the writing of old results after the system has been shut down, retried, or switched to a different target.
    ///
    /// @author kongweiguang
    pub(super) fn is_current(&self, ticket: &LatestRequestTicket) -> bool {
        self.in_flight && self.gate.accepts(&ticket.inner)
    }

    /// Complete the current request and release the active marker. Do not accidentally cancel the tokens that have already been returned, to avoid confusion in observing the cancel state.
    ///
    /// @author kongweiguang
    pub(super) fn complete(&mut self, ticket: &LatestRequestTicket) -> bool {
        if !self.is_current(ticket) {
            return false;
        }
        self.in_flight = false;
        true
    }

    /// When the target context changes, the ongoing requests will be canceled, and their related tickets will become invalid immediately.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_pending(&mut self) {
        if self.in_flight || self.gate.has_active() {
            self.gate.cancel();
            self.in_flight = false;
        }
    }
}

impl<T> SectionState<T> {
    /// Created a capability block that has not yet been read. When there is no data available, the UI should display an indicator indicating that the data is being loaded, rather than showing an empty list.
    ///
    /// @author kongweiguang
    pub(super) fn new() -> Self {
        Self {
            data: None,
            phase: SectionPhase::NotLoaded,
            background_loading: false,
            error: None,
            target_generation: 0,
            gate: crate::primitives::RequestGate::new(),
        }
    }

    /// Start a new request and cancel the previous refresh operation. The data from the last successful attempt will remain intact, allowing for the representation of the stale state.
    ///
    /// @author kongweiguang
    pub(super) fn begin(&mut self, target_generation: u64) -> LoadTicket {
        let ticket = self.gate.begin();
        self.target_generation = target_generation;
        self.phase = SectionPhase::Loading;
        self.background_loading = false;
        self.error = None;
        LoadTicket {
            target_generation,
            request_id: ticket.generation(),
            cancellation: ticket.clone_token(),
        }
    }

    /// For systems that already have snapshots, the background polling will not convert the stage
    /// into “Loading” state, to avoid inconsistencies in the page header status and text cycles.
    /// For the first samples without snapshots, the process will still proceed through the explicit
    /// “Loading” stage.
    ///
    /// @author kongweiguang
    pub(super) fn begin_background(&mut self, target_generation: u64) -> LoadTicket {
        if self.data.is_none() {
            return self.begin(target_generation);
        }
        let ticket = self.gate.begin();
        self.target_generation = target_generation;
        self.background_loading = true;
        LoadTicket {
            target_generation,
            request_id: ticket.generation(),
            cancellation: ticket.clone_token(),
        }
    }

    /// It only receives acknowledgments for current targets and requests. Older requests that end later cannot override the new results.
    ///
    /// @author kongweiguang
    pub(super) fn complete(&mut self, ticket: &LoadTicket, result: Result<T, String>) -> bool {
        if !self.is_current(ticket) {
            return false;
        }
        self.background_loading = false;
        match result {
            Ok(data) => {
                self.data = Some(data);
                self.phase = SectionPhase::Ready;
                self.error = None;
            }
            Err(error) => {
                self.phase = SectionPhase::Failed;
                self.error = Some(error);
            }
        }
        true
    }

    /// Cancel the ongoing cancel requests and retain the most recently successful data, to prevent
    /// the block from remaining in the loading state indefinitely. The background will silently
    /// refresh canceled requests, and those with existing snapshots will remain in their original
    /// state, avoiding jitter in the status points.
    ///
    /// @author kongweiguang
    pub(super) fn cancel(&mut self, ticket: &LoadTicket) -> bool {
        if !self.is_current(ticket) {
            return false;
        }
        self.gate.cancel();
        let was_background = std::mem::replace(&mut self.background_loading, false);
        if !was_background || self.data.is_none() {
            self.phase = SectionPhase::Cancelled;
            self.error = None;
        }
        true
    }

    /// When switching targets, any unfinished reads are canceled, and old target data is cleared to prevent incorrect targets from being displayed as the current state.
    ///
    /// @author kongweiguang
    pub(super) fn reset(&mut self, target_generation: u64) {
        self.gate.cancel();
        self.target_generation = target_generation;
        self.data = None;
        self.phase = SectionPhase::NotLoaded;
        self.background_loading = false;
        self.error = None;
    }

    /// Return the current data snapshot; if there is a failure, the data may come from the last successful refresh.
    pub(super) fn data(&self) -> Option<&T> {
        self.data.as_ref()
    }

    /// Return to the block loading phase. The caller will then display either an empty state, a loading state, a successful state, or an error state.
    pub(super) const fn phase(&self) -> SectionPhase {
        self.phase
    }

    /// Determine whether there are any ongoing requests for the current block (including explicit loading and background polling processes).
    ///
    /// @author kongweiguang
    pub(super) const fn is_loading(&self) -> bool {
        matches!(self.phase, SectionPhase::Loading) || self.background_loading
    }

    /// Determine whether the block is in a background silent refresh mode, so that the rendering layer can decide whether to keep it in this quiet state.
    ///
    /// @author kongweiguang
    pub(super) const fn is_background_loading(&self) -> bool {
        self.background_loading
    }

    /// The acceptance and unit testing read requests are handled at the generation level. The decision to collapse or switch panes is based on actual production readings, to avoid unexpected refreshes.
    /// @author kongweiguang
    #[cfg(any(test, feature = "right-rail-acceptance"))]
    pub(super) fn acceptance_request_id(&self) -> u64 {
        self.gate.generation()
    }

    /// Returns the masking text that failed to be read last time.
    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Determine whether the receipt still corresponds to the most recent request. This helps prevent late results from affecting the current dashboard display after the target has been changed.
    ///
    /// @author kongweiguang
    pub(super) fn is_current(&self, ticket: &LoadTicket) -> bool {
        self.target_generation == ticket.target_generation
            && self.gate.matches(ticket.request_id)
            && (self.phase == SectionPhase::Loading || self.background_loading)
    }

    /// Cancel the section request and immediately invalidate the old tickets, so as to avoid
    /// displaying “Loading” indefinitely while waiting for delayed receipts. When canceling a
    /// ticket that already has a snapshot, keep the original stage unchanged to prevent flickering.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_pending(&mut self) {
        if self.gate.has_active() {
            self.gate.cancel();
            let was_background = std::mem::replace(&mut self.background_loading, false);
            if !was_background || self.data.is_none() {
                self.phase = SectionPhase::Cancelled;
                self.error = None;
            }
        }
    }
}

impl<T> Default for SectionState<T> {
    /// The new section corresponds to the explicitly marked “not read” states. There’s no need to use an empty collection as a substitute for a successfully completed query.
    fn default() -> Self {
        Self::new()
    }
}

/// Bind the section request to both the page task tracking and the cancel token. Notify the underlying use case actively when canceling.
pub(super) async fn run_section_request<T, F, Fut>(
    executor: ApplicationTaskExecutor,
    request_cancellation: CancellationToken,
    operation: F,
) -> kerminal_application::AppResult<Option<T>>
where
    T: Send + 'static,
    F: FnOnce(CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = kerminal_application::AppResult<T>> + Send + 'static,
{
    executor
        .run(move |application_cancellation| {
            run_cancellable_request(application_cancellation, request_cancellation, operation)
        })
        .await
}

/// Cancel the execution of the executor and the cancellation of the UI target together, maintaining the boundaries of the application tasks without requiring any tokio macro features.
pub(super) async fn run_cancellable_request<T, F, Fut>(
    application_cancellation: CancellationToken,
    request_cancellation: CancellationToken,
    operation: F,
) -> kerminal_application::AppResult<Option<T>>
where
    T: Send + 'static,
    F: FnOnce(CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = kerminal_application::AppResult<T>> + Send + 'static,
{
    let operation_cancellation = application_cancellation.child_token();
    let operation = operation(operation_cancellation.clone());
    match application_cancellation
        .run_until_cancelled(request_cancellation.run_until_cancelled(operation))
        .await
    {
        Some(Some(result)) => result.map(Some),
        _ => {
            operation_cancellation.cancel();
            Ok(None)
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/operations_state.rs"]
mod tests;
