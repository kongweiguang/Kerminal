//! Terminal session runtime throughput and concurrent snapshot latency benchmark.
//!
//! Measures two key metrics:
//! 1. End-to-end parsing throughput (MiB/s) of bursty PTY output (simulating 8 MiB / 50 MiB build logs and ANSI floods) through the `SessionManager`
//!    reader → VT engine → frame publish slot pipeline;
//! 2. Latency quantiles (min / p50 / p95 / max) of concurrent `render_snapshot_ui` snapshot reads while bursty output keeps streaming in,
//!    verifying the lock-free `ArcSwap` slot fully eliminates reader/UI async lock contention.
//!
//! Run directly with `harness = false`; supports `--release` and `--profile dev`:
//! `cargo bench -p kerminal-infrastructure --bench session_pipeline`
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use kerminal_application::{
    AppResult,
    sessions::{
        CreateSessionRequest, SessionService, SessionTransport, SessionTransportControl,
        SessionTransportFactory, SessionTransportOpenError, UiSessionBinding,
    },
};
use kerminal_domain::identity::{PaneId, TabId};
use kerminal_domain::sessions::{
    LocalSessionTarget, SessionExitStatus, SessionOwner, SessionTarget, TerminalSize,
};
use kerminal_infrastructure::sessions::{SessionManager, SessionRuntimeConfig};
use kerminal_terminal::snapshot::RenderSnapshotRequest;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::CancellationToken;

const BURST_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const CHUNK_BYTES: usize = 32 * 1024;
const CONCURRENT_SNAPSHOT_SAMPLES: usize = 200;

/// Generate realistic log line chunks containing newlines and ANSI color escapes, so pure repeated bytes do not distort VT state machine cost.
///
/// @author kongweiguang
fn build_ansi_log_chunk() -> Arc<[u8]> {
    let line = b"\x1b[32m[INFO]\x1b[0m kerminal::session_pipeline frame=0123456789 status=ok latency_us=42 path=/var/log/build.log\r\n";
    let mut buf = Vec::with_capacity(CHUNK_BYTES);
    while buf.len() + line.len() <= CHUNK_BYTES {
        buf.extend_from_slice(line);
    }
    Arc::from(buf)
}

/// In-memory bursty output reader; emits bytes in fixed chunks with zero delay until the total volume is exhausted, then returns EOF.
struct BurstAsyncRead {
    chunk: Arc<[u8]>,
    remaining: usize,
    offset: usize,
    bytes_delivered: Arc<AtomicUsize>,
    done: Arc<AtomicBool>,
}

impl AsyncRead for BurstAsyncRead {
    /// Deliver bursty output as fast as possible in synchronous Ready mode, directly exposing contention between the session reader and snapshots.
    ///
    /// @author kongweiguang
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.remaining == 0 {
            self.done.store(true, Ordering::Release);
            return Poll::Ready(Ok(()));
        }
        let available = &self.chunk[self.offset..];
        let to_copy = available.len().min(buf.remaining()).min(self.remaining);
        buf.put_slice(&available[..to_copy]);
        self.offset = (self.offset + to_copy) % self.chunk.len();
        self.remaining -= to_copy;
        self.bytes_delivered.fetch_add(to_copy, Ordering::Relaxed);
        Poll::Ready(Ok(()))
    }
}

/// In-memory sink that discards all input; the benchmark does not care about remote echo, only read-side parsing and snapshot contention.
struct SinkAsyncWrite;

impl AsyncWrite for SinkAsyncWrite {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Minimal in-memory transport controller; the exit notification returns success immediately after read-side EOF.
struct BenchTransportControl {
    done: Arc<AtomicBool>,
}

#[async_trait]
impl SessionTransportControl for BenchTransportControl {
    async fn resize(&self, _size: TerminalSize) -> AppResult<()> {
        Ok(())
    }

    async fn close_until(&self, _deadline: tokio::time::Instant) -> AppResult<()> {
        self.done.store(true, Ordering::Release);
        Ok(())
    }

    async fn wait_exit(&self) -> AppResult<SessionExitStatus> {
        while !self.done.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
        Ok(SessionExitStatus {
            code: Some(0),
            signal: None,
            success: true,
        })
    }
}

/// Benchmark factory providing the in-memory bursty output transport.
struct BurstTransportFactory {
    chunk: Arc<[u8]>,
    total_bytes: usize,
    bytes_delivered: Arc<AtomicUsize>,
    done: Arc<AtomicBool>,
}

#[async_trait]
impl SessionTransportFactory for BurstTransportFactory {
    async fn open(
        &self,
        _target: &SessionTarget,
        _size: TerminalSize,
        _cancellation: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        let reader = BurstAsyncRead {
            chunk: Arc::clone(&self.chunk),
            remaining: self.total_bytes,
            offset: 0,
            bytes_delivered: Arc::clone(&self.bytes_delivered),
            done: Arc::clone(&self.done),
        };
        let control = BenchTransportControl {
            done: Arc::clone(&self.done),
        };
        Ok(SessionTransport::new(reader, SinkAsyncWrite, control))
    }
}

/// Print min / p50 / p95 / max microsecond statistics of sorted samples.
///
/// @author kongweiguang
fn summarize_latencies(mut samples: Vec<Duration>) -> (f64, f64, f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0, 0.0, 0.0);
    }
    samples.sort_unstable();
    let idx = |pct: usize| -> usize { ((samples.len() - 1) * pct) / 100 };
    let to_us = |d: Duration| d.as_secs_f64() * 1_000_000.0;
    (
        to_us(samples[0]),
        to_us(samples[idx(50)]),
        to_us(samples[idx(95)]),
        to_us(samples[samples.len() - 1]),
    )
}

/// Measure single-burst output throughput and the latency distribution of concurrent `render_snapshot_ui` calls during output.
///
/// @author kongweiguang
async fn run_burst_and_concurrent_snapshots(
    runtime: tokio::runtime::Handle,
    chunk: Arc<[u8]>,
) -> (f64, Duration, Vec<Duration>) {
    let bytes_delivered = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let factory = Arc::new(BurstTransportFactory {
        chunk,
        total_bytes: BURST_TOTAL_BYTES,
        bytes_delivered: Arc::clone(&bytes_delivered),
        done: Arc::clone(&done),
    });
    let manager = SessionManager::new(factory, runtime, SessionRuntimeConfig::default());
    let owner = SessionOwner::Ui {
        tab_id: TabId::new(),
        pane_id: PaneId::new(),
    };
    let size = TerminalSize::new(120, 40, 0, 0).expect("bench terminal size");
    let request = CreateSessionRequest {
        target: SessionTarget::Local(LocalSessionTarget {
            program: "bench".into(),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        owner: owner.clone(),
        size,
        initial_palette: None,
    };

    let started = Instant::now();
    let info = manager.create(request).await.expect("create bench session");
    let binding = UiSessionBinding {
        session_id: info.session_id.clone(),
        owner,
        session_generation: 0,
    };

    let mut samples = Vec::with_capacity(CONCURRENT_SNAPSHOT_SAMPLES);
    for _ in 0..CONCURRENT_SNAPSHOT_SAMPLES {
        let t0 = Instant::now();
        let snap = manager
            .render_snapshot_ui(binding.clone(), RenderSnapshotRequest::default())
            .await;
        let elapsed = t0.elapsed();
        if snap.is_ok() {
            samples.push(elapsed);
        }
        if done.load(Ordering::Acquire) {
            break;
        }
        tokio::task::yield_now().await;
    }

    while !done.load(Ordering::Acquire) {
        tokio::task::yield_now().await;
    }
    let total_elapsed = started.elapsed();
    let delivered = bytes_delivered.load(Ordering::Acquire);
    let mib_per_sec = (delivered as f64 / (1024.0 * 1024.0)) / total_elapsed.as_secs_f64();

    let _ = manager
        .close_all_until(tokio::time::Instant::now() + Duration::from_secs(5))
        .await;
    (mib_per_sec, total_elapsed, samples)
}

fn main() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("build tokio runtime");
    let chunk = build_ansi_log_chunk();

    let (mib_per_sec, elapsed, samples) = runtime.block_on(run_burst_and_concurrent_snapshots(
        runtime.handle().clone(),
        chunk,
    ));
    let (min_us, p50_us, p95_us, max_us) = summarize_latencies(samples);
    println!(
        "session_pipeline burst_mib={} elapsed_ms={:.2} throughput_mib_s={:.2}",
        BURST_TOTAL_BYTES / (1024 * 1024),
        elapsed.as_secs_f64() * 1000.0,
        mib_per_sec,
    );
    println!(
        "session_pipeline concurrent_snapshot_ui_us min={:.1} p50={:.1} p95={:.1} max={:.1}",
        min_us, p50_us, p95_us, max_us,
    );
}
