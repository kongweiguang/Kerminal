//! Real output counting, PTY/process sampling and per-item measurement model.
//!
//! @author kongweiguang

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::report::AcceptanceReport;
use async_trait::async_trait;
use kerminal_application::sessions::SessionService;
use kerminal_application::sessions::logging::{
    OutputRecordResult, SessionLogState, SessionOutputRecorder,
};
use kerminal_domain::identity::SessionId;
use serde::Serialize;
use sysinfo::{
    CpuRefreshKind, MemoryRefreshKind, Pid, ProcessRefreshKind, ProcessesToUpdate, RefreshKind,
    System,
};
/// A single sample keeps the actual PTY raw output count and separates create, close, echo and throughput operations.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::acceptance) struct SampleRecord {
    pub(in crate::acceptance) scenario: String,
    pub(in crate::acceptance) operation: String,
    pub(in crate::acceptance) iteration: usize,
    pub(in crate::acceptance) elapsed_ms: u128,
    pub(in crate::acceptance) active_sessions: usize,
    pub(in crate::acceptance) create_latency_ms: Option<f64>,
    pub(in crate::acceptance) close_latency_ms: Option<f64>,
    pub(in crate::acceptance) pty_response_latency_ms: Option<f64>,
    pub(in crate::acceptance) pty_output_duration_ms: Option<f64>,
    pub(in crate::acceptance) pty_output_bytes: Option<u64>,
    pub(in crate::acceptance) pty_output_bytes_per_second: Option<f64>,
    pub(in crate::acceptance) process_rss_bytes: Option<u64>,
    pub(in crate::acceptance) pty_children_rss_bytes: Option<u64>,
    pub(in crate::acceptance) process_cpu_percent: Option<f32>,
    pub(in crate::acceptance) pty_children_cpu_percent: Option<f32>,
    pub(in crate::acceptance) host_cpu_percent: Option<f32>,
    pub(in crate::acceptance) total_memory_bytes: Option<u64>,
    pub(in crate::acceptance) pty_process_count: usize,
    pub(in crate::acceptance) unavailable_process_metadata: usize,
}

/// Records failures with stable scenario and operation identifiers, without writing shell output or user config into the report.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::acceptance) struct FailureRecord {
    pub(in crate::acceptance) scenario: String,
    pub(in crate::acceptance) operation: String,
    pub(in crate::acceptance) iteration: Option<usize>,
    pub(in crate::acceptance) error: String,
}

/// Accumulates only real PTY reader bytes, creating no log files or keeping terminal content.
#[derive(Default)]
pub(in crate::acceptance) struct RawOutputCounter {
    sessions: Mutex<HashMap<SessionId, Arc<AtomicU64>>>,
}

/// Refreshes resource data for the current process and the PTY child processes returned by SessionService.
pub(in crate::acceptance) struct ResourceSampler {
    system: System,
    cpu_sample_ready: bool,
}

/// System resource section of each sample; PIDs that cannot be read stay None.
pub(in crate::acceptance) struct ResourceSnapshot {
    process_rss_bytes: Option<u64>,
    pty_children_rss_bytes: Option<u64>,
    process_cpu_percent: Option<f32>,
    pty_children_cpu_percent: Option<f32>,
    host_cpu_percent: Option<f32>,
    total_memory_bytes: Option<u64>,
    pty_process_count: usize,
    unavailable_process_metadata: usize,
}

/// Gathers timing, resource sampler and report for one acceptance round, avoiding missing shared measurement context when writing samples.
///
/// @author kongweiguang
pub(in crate::acceptance) struct SampleRecorder<'a> {
    report: &'a mut AcceptanceReport,
    sampler: &'a mut ResourceSampler,
    service: &'a Arc<dyn SessionService>,
    run_started: Instant,
}

impl<'a> SampleRecorder<'a> {
    /// Borrows the sampling resources shared by the whole round, keeping CPU warmup and timing baseline continuous across scenarios.
    ///
    /// @author kongweiguang
    pub(in crate::acceptance) fn new(
        service: &'a Arc<dyn SessionService>,
        sampler: &'a mut ResourceSampler,
        report: &'a mut AcceptanceReport,
        run_started: Instant,
    ) -> Self {
        Self {
            report,
            sampler,
            service,
            run_started,
        }
    }
}

/// Combines sample measurements with actually available process data into the shared JSON/CSV record.
///
/// @author kongweiguang
pub(in crate::acceptance) async fn append_sample(
    recorder: &mut SampleRecorder<'_>,
    sessions: &[SessionId],
    scenario: &str,
    operation: &str,
    iteration: usize,
    measure: SampleMeasure,
) {
    let resources = recorder.sampler.snapshot(recorder.service, sessions).await;
    recorder.report.samples.push(SampleRecord {
        scenario: scenario.to_owned(),
        operation: operation.to_owned(),
        iteration,
        elapsed_ms: recorder.run_started.elapsed().as_millis(),
        active_sessions: sessions.len(),
        create_latency_ms: measure.create_latency_ms,
        close_latency_ms: measure.close_latency_ms,
        pty_response_latency_ms: measure.pty_response_latency_ms,
        pty_output_duration_ms: measure.pty_output_duration_ms,
        pty_output_bytes: measure.pty_output_bytes,
        pty_output_bytes_per_second: measure.pty_output_bytes_per_second,
        process_rss_bytes: resources.process_rss_bytes,
        pty_children_rss_bytes: resources.pty_children_rss_bytes,
        process_cpu_percent: resources.process_cpu_percent,
        pty_children_cpu_percent: resources.pty_children_cpu_percent,
        host_cpu_percent: resources.host_cpu_percent,
        total_memory_bytes: resources.total_memory_bytes,
        pty_process_count: resources.pty_process_count,
        unavailable_process_metadata: resources.unavailable_process_metadata,
    });
}

/// Explicitly separates create, close, PTY response and output throughput values, avoiding missing samples written as fake zeros.
#[derive(Default)]
pub(in crate::acceptance) struct SampleMeasure {
    pub(in crate::acceptance) create_latency_ms: Option<f64>,
    pub(in crate::acceptance) close_latency_ms: Option<f64>,
    pub(in crate::acceptance) pty_response_latency_ms: Option<f64>,
    pub(in crate::acceptance) pty_output_duration_ms: Option<f64>,
    pub(in crate::acceptance) pty_output_bytes: Option<u64>,
    pub(in crate::acceptance) pty_output_bytes_per_second: Option<f64>,
}
impl ResourceSampler {
    /// Loads bounded CPU, memory and process fields first, avoiding reading user command lines or process environments.
    pub(in crate::acceptance) fn new() -> Self {
        let system = System::new_with_specifics(
            RefreshKind::nothing()
                .with_cpu(CpuRefreshKind::nothing().with_usage())
                .with_memory(MemoryRefreshKind::everything()),
        )
        .expect("initialize sysinfo sampler");
        Self {
            system,
            cpu_sample_ready: false,
        }
    }

    /// Queries only the PTY pid explicitly returned by SessionService and the runner itself, without enumerating other processes.
    async fn snapshot(
        &mut self,
        service: &Arc<dyn SessionService>,
        sessions: &[SessionId],
    ) -> ResourceSnapshot {
        let own_pid = Pid::from_u32(std::process::id());
        let mut child_pids = Vec::with_capacity(sessions.len());
        let mut unavailable = 0usize;
        for session_id in sessions {
            match service.runtime_metadata(session_id.clone()).await {
                Ok(metadata) => match metadata.process_id {
                    Some(pid) => child_pids.push(Pid::from_u32(pid)),
                    None => unavailable += 1,
                },
                Err(_) => unavailable += 1,
            }
        }
        let mut process_ids = Vec::with_capacity(child_pids.len() + 1);
        process_ids.push(own_pid);
        process_ids.extend(child_pids.iter().copied());
        self.system
            .refresh_memory_specifics(MemoryRefreshKind::everything());
        self.system
            .refresh_cpu_specifics(CpuRefreshKind::nothing().with_usage());
        let cpu_sample_ready = self.cpu_sample_ready;
        self.cpu_sample_ready = true;
        self.system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&process_ids),
            true,
            ProcessRefreshKind::nothing().with_cpu().with_memory(),
        );
        let process = self.system.process(own_pid);
        let child_processes = child_pids
            .iter()
            .filter_map(|pid| self.system.process(*pid))
            .collect::<Vec<_>>();
        let children_measured = unavailable == 0 && child_processes.len() == child_pids.len();
        ResourceSnapshot {
            process_rss_bytes: process.map(|process| process.memory()),
            pty_children_rss_bytes: children_measured
                .then(|| child_processes.iter().map(|process| process.memory()).sum()),
            process_cpu_percent: cpu_sample_ready
                .then(|| process.map(|process| process.cpu_usage()))
                .flatten(),
            pty_children_cpu_percent: (children_measured && cpu_sample_ready).then(|| {
                child_processes
                    .iter()
                    .map(|process| process.cpu_usage())
                    .sum()
            }),
            host_cpu_percent: cpu_sample_ready.then(|| self.system.global_cpu_usage()),
            total_memory_bytes: reported_nonzero(self.system.total_memory()),
            pty_process_count: child_processes.len(),
            unavailable_process_metadata: unavailable,
        }
    }
}

/// Treats sysinfo's uncollected zeros as unavailable, keeping the difference between real zero memory and missing samples.
fn reported_nonzero(value: u64) -> Option<u64> {
    (value > 0).then_some(value)
}

#[async_trait]
impl SessionOutputRecorder for RawOutputCounter {
    /// Only short locks and atomic counters, no queued disk I/O, and no terminal content retained.
    fn try_record_output(
        &self,
        session_id: &SessionId,
        _sequence: u64,
        bytes: &[u8],
    ) -> OutputRecordResult {
        let counter = {
            let mut sessions = self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            sessions
                .entry(session_id.clone())
                .or_insert_with(|| Arc::new(AtomicU64::new(0)))
                .clone()
        };
        counter.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        OutputRecordResult::Ignored
    }

    /// The output counter has no persistent writer; close only returns the inactive state from the old contract.
    async fn finish_session(
        &self,
        _session_id: &SessionId,
        _deadline: Instant,
    ) -> kerminal_application::AppResult<SessionLogState> {
        Ok(SessionLogState::inactive())
    }

    /// The counter owns no background tasks, so shutdown has no resources to wait for or release.
    async fn shutdown_until(&self, _deadline: Instant) -> kerminal_application::AppResult<()> {
        Ok(())
    }
}

impl RawOutputCounter {
    /// Reads the current session's total reader bytes; returns a real zero count when nothing has been output.
    pub(in crate::acceptance) fn bytes(&self, session_id: &SessionId) -> u64 {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .map(|counter| counter.load(Ordering::Relaxed))
            .unwrap_or(0)
    }
}

/// Converts actual PTY output bytes and command end-to-end observation time into bytes/s.
pub(in crate::acceptance) fn throughput(bytes: u64, elapsed_ms: f64) -> Option<f64> {
    (elapsed_ms > 0.0).then(|| bytes as f64 * 1000.0 / elapsed_ms)
}

/// Records absolute time as UTC Unix epoch milliseconds, independent of system locale or local timezone.
pub(in crate::acceptance) fn unix_time_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
