//! Repeatable benchmark for the terminal VT engine, incremental snapshot, streaming throughput, and search/QuickSelect.
//!
//! Runs directly with `harness = false`, outputting raw samples of min/median/max and MB/s per item by default,
//! for before/after comparison at the same optimization level (do not mix dev and release numbers).
//!
//! How to run (manual only):
//! `cargo bench -p kerminal-terminal --bench engine_throughput`
//! `cargo bench -p kerminal-terminal --bench engine_throughput --profile dev`
//!
//! @author kongweiguang

use std::hint::black_box;
use std::time::{Duration, Instant};

use kerminal_domain::identity::SessionId;
use kerminal_domain::sessions::TerminalSize;
use kerminal_terminal::engine::{TerminalEngine, TerminalLimits};
use kerminal_terminal::quick_select::find_quick_select;
use kerminal_terminal::snapshot::{RenderSnapshotRequest, TerminalSearchRequest};

const SNAPSHOT_SAMPLES: usize = 7;
const SNAPSHOT_INNER_ITERS: usize = 200;
const TYPING_SAMPLES: usize = 7;
const TYPING_INNER_ITERS: usize = 100;
const STREAM_TARGET_BYTES: usize = 50 * 1024 * 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const STREAM_SAMPLES: usize = 3;
const PROJECTION_SAMPLES: usize = 5;

/// Builds a real engine instance of the given grid size and prefills readable content to simulate an active session.
///
/// @author kongweiguang
fn seeded_engine(columns: u16, rows: u16, history_rows: usize) -> TerminalEngine {
    let size = TerminalSize::new(columns, rows, 0, 0).expect("positive terminal dimensions");
    let mut engine =
        TerminalEngine::new(SessionId::new(), size, TerminalLimits::default()).expect("engine");
    let mut payload = String::with_capacity(history_rows * (usize::from(columns) + 24));
    for index in 0..history_rows {
        let content = format!(
            "\x1b]133;A\x07\x1b[32muser@host\x1b[0m:\x1b[34m~/src/kerminal\x1b[0m$ https://example.com/item/{index} 192.168.1.{} deadbeef{:04x} crates/terminal/src/engine.rs\r\n",
            index % 250,
            index % 65535,
        );
        payload.push_str(&content);
    }
    engine.process_output(payload.as_bytes());
    engine
}

/// Builds a 64KB synthetic output block mixing VT + ANSI SGR + OSC 133/7 for the 50MB streaming throughput benchmark.
///
/// @author kongweiguang
fn make_vt_chunk() -> Vec<u8> {
    let line = "\x1b]133;A\x07\x1b[1;32minfo\x1b[0m \x1b[36m[session=01]\x1b[0m compiling crate=kerminal-terminal elapsed=12.4ms path=crates/terminal/src/engine.rs status=ok\x1b]133;D;0\x07\r\n";
    let mut chunk = Vec::with_capacity(STREAM_CHUNK_BYTES);
    while chunk.len() + line.len() <= STREAM_CHUNK_BYTES {
        chunk.extend_from_slice(line.as_bytes());
    }
    chunk
}

/// Outputs raw samples and min/median/max (nanoseconds) for a single benchmark run.
///
/// @author kongweiguang
fn report_ns(label: &str, samples: &[Duration], divisor: u128) {
    let mut per_op_ns: Vec<u128> = samples
        .iter()
        .map(|duration| duration.as_nanos() / divisor)
        .collect();
    per_op_ns.sort_unstable();
    let min = per_op_ns[0];
    let median = per_op_ns[per_op_ns.len() / 2];
    let max = per_op_ns[per_op_ns.len() - 1];
    eprintln!(
        "TERM_BENCH {label} min_ns={min} median_ns={median} max_ns={max} samples_ns={per_op_ns:?}"
    );
}

/// Measures steady-state 0-dirty-row `render_snapshot`: covers `since_revision: Some(rev)` and `None`.
///
/// @author kongweiguang
fn bench_steady_snapshot(columns: u16, rows: u16) {
    let mut engine = seeded_engine(columns, rows, usize::from(rows) + 40);
    let initial = engine.render_snapshot(RenderSnapshotRequest::default());
    let known = RenderSnapshotRequest {
        since_revision: Some(initial.revision),
    };

    // Warms up the row cache and snapshot cache.
    black_box(engine.render_snapshot(known));

    let mut known_samples = Vec::with_capacity(SNAPSHOT_SAMPLES);
    for _ in 0..SNAPSHOT_SAMPLES {
        let started = Instant::now();
        for _ in 0..SNAPSHOT_INNER_ITERS {
            black_box(engine.render_snapshot(known));
        }
        known_samples.push(started.elapsed());
    }
    report_ns(
        &format!("steady_0dirty_known_rev_{columns}x{rows}"),
        &known_samples,
        SNAPSHOT_INNER_ITERS as u128,
    );

    let mut full_req_samples = Vec::with_capacity(SNAPSHOT_SAMPLES);
    for _ in 0..SNAPSHOT_SAMPLES {
        let started = Instant::now();
        for _ in 0..SNAPSHOT_INNER_ITERS {
            black_box(engine.render_snapshot(RenderSnapshotRequest::default()));
        }
        full_req_samples.push(started.elapsed());
    }
    report_ns(
        &format!("steady_0dirty_none_rev_{columns}x{rows}"),
        &full_req_samples,
        SNAPSHOT_INNER_ITERS as u128,
    );
}

/// Measures the 1-dirty-row incremental snapshot cost caused by single-character input.
///
/// @author kongweiguang
fn bench_single_char_typing(columns: u16, rows: u16) {
    let mut engine = seeded_engine(columns, rows, usize::from(rows) + 20);
    engine.process_output(b"\r\n$ ");
    let mut prev_rev = engine
        .render_snapshot(RenderSnapshotRequest::default())
        .revision;

    let mut samples = Vec::with_capacity(TYPING_SAMPLES);
    for _ in 0..TYPING_SAMPLES {
        let started = Instant::now();
        for step in 0..TYPING_INNER_ITERS {
            // Overwrites back to the line start every 32 characters, ensuring only one row stays dirty and full-screen scroll is not triggered.
            if step % 32 == 0 {
                engine.process_output(b"\r$ ");
            }
            engine.process_output(b"a");
            let snapshot = engine.render_snapshot(RenderSnapshotRequest {
                since_revision: Some(prev_rev),
            });
            prev_rev = snapshot.revision;
            black_box(snapshot);
        }
        samples.push(started.elapsed());
    }
    report_ns(
        &format!("typing_1dirty_{columns}x{rows}"),
        &samples,
        TYPING_INNER_ITERS as u128,
    );
}

/// Measures 50MB mixed VT + ANSI + OSC133 streaming parse throughput (MB/s).
///
/// @author kongweiguang
fn bench_stream_throughput() {
    let chunk = make_vt_chunk();
    let chunks_needed = STREAM_TARGET_BYTES.div_ceil(chunk.len());
    let total_bytes = chunks_needed * chunk.len();
    let mut mb_per_sec = Vec::with_capacity(STREAM_SAMPLES);
    let mut elapsed_ms = Vec::with_capacity(STREAM_SAMPLES);

    for _ in 0..STREAM_SAMPLES {
        let size = TerminalSize::new(120, 40, 0, 0).expect("positive terminal dimensions");
        let mut engine =
            TerminalEngine::new(SessionId::new(), size, TerminalLimits::default()).expect("engine");
        let started = Instant::now();
        for _ in 0..chunks_needed {
            black_box(engine.process_output(&chunk));
        }
        let elapsed = started.elapsed();
        let throughput = (total_bytes as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64();
        mb_per_sec.push(throughput);
        elapsed_ms.push(elapsed.as_millis());
    }
    let mut sorted = mb_per_sec.clone();
    sorted.sort_by(f64::total_cmp);
    let median = sorted[sorted.len() / 2];
    eprintln!(
        "TERM_BENCH vt_ansi_osc133_stream_50mb total_bytes={total_bytes} median_mb_s={median:.2} samples_mb_s={mb_per_sec:?} elapsed_ms={elapsed_ms:?}"
    );
}

/// Measures regex/literal search, projection match, and QuickSelect entity extraction time over 1,000 lines of history.
///
/// @author kongweiguang
fn bench_search_and_quick_select() {
    let mut engine = seeded_engine(120, 40, 1000);
    let snapshot = engine.render_snapshot(RenderSnapshotRequest::default());
    let request = TerminalSearchRequest {
        query: "kerminal".to_owned(),
        case_sensitive: true,
        regex: false,
        backwards: false,
        max_matches: 512,
    };

    let mut search_samples = Vec::with_capacity(PROJECTION_SAMPLES);
    let mut last_result = None;
    for _ in 0..PROJECTION_SAMPLES {
        let started = Instant::now();
        let result = engine.search(&request).expect("search succeeds");
        search_samples.push(started.elapsed());
        last_result = Some(result);
    }
    report_ns("search_literal_1000lines", &search_samples, 1);

    let search_result = last_result.expect("search result");
    let mut proj_samples = Vec::with_capacity(PROJECTION_SAMPLES);
    for _ in 0..PROJECTION_SAMPLES {
        let started = Instant::now();
        black_box(search_result.project_visible_matches(&snapshot));
        proj_samples.push(started.elapsed());
    }
    report_ns("search_project_visible_120x40", &proj_samples, 1);

    let mut qs_samples = Vec::with_capacity(PROJECTION_SAMPLES);
    for _ in 0..PROJECTION_SAMPLES {
        let started = Instant::now();
        black_box(find_quick_select(&snapshot).expect("quick select succeeds"));
        qs_samples.push(started.elapsed());
    }
    report_ns("quick_select_120x40", &qs_samples, 1);
}

/// Runs all terminal engine benchmarks in order, outputting machine-readable raw data for before/after comparison.
///
/// @author kongweiguang
fn main() {
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    eprintln!(
        "TERM_BENCH meta os={} arch={} profile={profile}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    bench_steady_snapshot(120, 40);
    bench_steady_snapshot(200, 60);
    bench_single_char_typing(120, 40);
    bench_single_char_typing(200, 60);
    bench_stream_throughput();
    bench_search_and_quick_select();
}
