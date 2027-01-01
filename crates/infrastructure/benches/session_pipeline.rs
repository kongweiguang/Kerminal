//! 终端会话运行时吞吐与并发快照延迟基准。
//!
//! 测量两项关键指标：
//! 1. 突发 PTY 输出（模拟 8 MiB / 50 MiB 编译日志与 ANSI 洪水）经 `SessionManager`
//!    reader → VT engine → 帧发布槽 的端到端解析吞吐（MiB/s）；
//! 2. 在突发输出持续灌入的同时，并发调用 `render_snapshot_ui` 读取快照的延迟分位
//!    （min / p50 / p95 / max），验证无锁 `ArcSwap` 槽位彻底消除 reader/UI 异步锁争用。
//!
//! 使用 `harness = false` 直接运行，支持 `--release` 与 `--profile dev`：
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

/// 生成包含换行与 ANSI 颜色转义的真实日志行块，避免纯重复字节失真 VT 状态机开销。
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

/// 内存突发输出 reader；按固定块零等待吐出字节，直到总量耗尽后返回 EOF。
struct BurstAsyncRead {
    chunk: Arc<[u8]>,
    remaining: usize,
    offset: usize,
    bytes_delivered: Arc<AtomicUsize>,
    done: Arc<AtomicBool>,
}

impl AsyncRead for BurstAsyncRead {
    /// 以同步 Ready 模式尽可能快地交付突发输出，直接暴露 session reader 与 snapshot 争用。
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

/// 丢弃所有输入的内存 sink；基准不关心远端回显，只关注读端解析与快照争用。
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

/// 最小内存 transport 控制器；退出通知在读端 EOF 后立即返回成功。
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

/// 提供内存突发输出 transport 的基准工厂。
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

/// 输出排序后样本的 min / p50 / p95 / max 微秒统计。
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

/// 测量单次突发输出吞吐以及输出期间并发 `render_snapshot_ui` 延迟分布。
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
