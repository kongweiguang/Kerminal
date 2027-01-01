//! Bounded exit sampling for acceptance builds; reads only compile-time task locations and durations, not business state or terminal text.
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use gpui::profiler::{ActiveTiming, GuardedTaskTimings, THREAD_TIMINGS};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
static MAIN_THREAD_TIMINGS: OnceLock<Arc<GuardedTaskTimings>> = OnceLock::new();
static SAMPLING_STARTED: AtomicBool = AtomicBool::new(false);

/// Capture the thread-local profiler from the real GPUI entry so background enumeration does not misidentify threads or hold the global registry lock.
///
/// @author kongweiguang
pub(crate) fn register_main_thread() {
    let timings = THREAD_TIMINGS.with(|timings| Arc::clone(timings));
    let _ = MAIN_THREAD_TIMINGS.set(timings);
}

/// Detach a limited background task only after the first successful Quit receipt; normal exit does not join it, and stopping the runtime discards it.
/// Two samples one second apart can see a poll round that never yields, without creating a long-running monitor or self-waking log loop.
///
/// @author kongweiguang
pub(crate) fn sample_after_successful_quit() {
    if MAIN_THREAD_TIMINGS.get().is_none() || SAMPLING_STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    drop(tokio::spawn(async {
        let mut previous = None;
        for sequence in 1..=2 {
            tokio::time::sleep(SAMPLE_INTERVAL).await;
            previous = sample_main_thread(sequence, previous);
        }
    }));
}

/// Try a non-blocking lock once and immediately copy running metadata; idle and lock-busy are encoded separately and never passed off as a stuck task.
/// phase is 0=no active poll, 1=active poll, 2=profiler lock busy; output only the compile-time basename, never the full path.
///
/// @author kongweiguang
fn sample_main_thread(sequence: u64, previous: Option<ActiveTiming>) -> Option<ActiveTiming> {
    let timings = MAIN_THREAD_TIMINGS.get()?;
    let Some(guard) = timings.try_lock() else {
        tracing::info!(event = "DESKTOP_QUIT_MAIN_TASK_SAMPLE", sequence, phase = 2);
        return None;
    };
    let running = guard.running;
    drop(guard);
    let Some(running) = running else {
        tracing::info!(event = "DESKTOP_QUIT_MAIN_TASK_SAMPLE", sequence, phase = 0);
        return None;
    };
    tracing::info!(
        event = "DESKTOP_QUIT_MAIN_TASK_SAMPLE",
        sequence,
        phase = 1,
        task_source = source_basename(running.location.file()),
        source_line = u64::from(running.location.line()),
        duration_ms = running.start.elapsed().as_millis(),
        same_poll = u64::from(is_same_poll(previous, &running)),
    );
    Some(running)
}

/// Compare poll start and static location exactly to avoid misjudging later short polls on the same spawn line as never returning.
///
/// @author kongweiguang
fn is_same_poll(previous: Option<ActiveTiming>, current: &ActiveTiming) -> bool {
    previous.is_some_and(|previous| {
        previous.start == current.start && previous.location == current.location
    })
}

/// Compiler Location paths may come from any build platform; strip both separators and never expose the build root path in logs.
///
/// @author kongweiguang
fn source_basename(source: &'static str) -> &'static str {
    source.rsplit(['/', '\\']).next().unwrap_or("unknown.rs")
}

#[cfg(test)]
#[path = "../../tests/support/quit_diagnostics_unit.rs"]
mod tests;
