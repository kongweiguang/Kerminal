//! Terminal canvas stability, dirty lines, scrolling behavior, cursor flickering, and overall processing time metrics.
//!
//! Using the custom counting allocator `CountingAlloc` allows for precise tracking of the number of
//! heap allocations per frame, along with the corresponding byte count. This approach compares the
//! results with the old method, which required rerunning
//! `SharedString::from(Arc::<str>::from(text))` + `spans_for_row` + `text_overlay_segments` +
//! temporary `Vec` for each frame. The new method utilizes the `RowLayoutCache` pointer for reuse.
//! + Zero-copy mechanism `Arc<str>` `SharedString`; cursor blinks during processing, skipping entire layers; uses scratch buffer for buffering `.clear()`. Reused when necessary.
//!
//! Operation mode (executed after `[[bench]]` is registered by `@gatekeeper`):
//! `cargo bench -p kerminal-ui --bench terminal_paint --profile dev`
//!
//! @author kongweiguang

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use kerminal_core::model::identity::SessionId;
use kerminal_core::model::sessions::TerminalSize;
use kerminal_terminal::engine::{TerminalEngine, TerminalLimits};
use kerminal_terminal::snapshot::{
    RenderSnapshot, RenderSnapshotRequest, TerminalRow, TerminalRun,
};

struct CountingAlloc;

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

// SAFETY: Only atomic statistical counts are maintained before and after the pass through system distributor. Pointers, alignment, size, and release semantics are not modified.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SECURITY: Consistent with the contract with `GlobalAlloc::alloc`, the caller ensures that the layout is valid.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Consistent with the contract with `GlobalAlloc::dealloc`, ptr/layout is allocated by the System.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        // SAFETY: Consistent with the contract with `GlobalAlloc::realloc`, guaranteed to be valid by the caller.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// Count the actual number of heap allocations and the size of each allocation for a single closure. This function is used only within the benchmark binary code.
fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize, usize, Duration) {
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    let started = Instant::now();
    TRACKING.store(true, Ordering::SeqCst);
    let result = f();
    TRACKING.store(false, Ordering::SeqCst);
    let elapsed = started.elapsed();
    let count = ALLOC_COUNT.load(Ordering::SeqCst);
    let bytes = ALLOC_BYTES.load(Ordering::SeqCst);
    (result, count, bytes, elapsed)
}

/// Create a terminal snapshot that includes real ANSI colors and mixed ASCII/wide-character sequences, simulating high-frequency compilation outputs.
fn build_snapshot(cols: u16, rows: u16) -> RenderSnapshot {
    let size = TerminalSize::new(cols, rows, cols * 8, rows * 18).expect("valid terminal size");
    let mut engine = TerminalEngine::new(SessionId::new(), size, TerminalLimits::default())
        .expect("bounded engine");
    let mut payload = String::new();
    for row in 0..rows {
        payload.push_str(&format!(
            "\x1b[32mINFO\x1b[0m [{row:02}] compiling crate_alpha::module_{row:02} 中文日志 {}ms\r\n",
            row * 7 + 3
        ));
    }
    engine.process_output(payload.as_bytes());
    engine.render_snapshot(RenderSnapshotRequest::default())
}

/// Simulate the old path: Rebuild all `Vec` objects per frame, execute `Arc::<str>::from(&run.text[..])` for each segment, and use temporary spans as needed.
fn legacy_frame_pass(snapshot: &RenderSnapshot) -> usize {
    let mut painted: Vec<Arc<str>> = Vec::new();
    let mut total_bytes = 0usize;
    for row in snapshot.rows.iter() {
        let mut row_spans: Vec<(u16, u16)> = Vec::new();
        let _cloned_spans = row_spans.clone();
        row_spans.push((0, 0));
        for run in row.runs.iter() {
            let mut segments: Vec<(usize, usize)> = Vec::with_capacity(run.cell_spans.len());
            let mut active: Vec<(u16, u16)> = Vec::new();
            for span in run.cell_spans.iter() {
                segments.push((span.byte_range.start, span.byte_range.end));
                active.push((span.column_range.start, span.column_range.end));
            }
            let shared: Arc<str> = Arc::from(run.text.as_ref());
            total_bytes += shared.len() + segments.len() + active.len();
            painted.push(shared);
        }
    }
    total_bytes + painted.len()
}

struct CachedRow {
    runs: Arc<[TerminalRun]>,
    total_bytes: usize,
    last_used_frame: u64,
}

struct BenchRowCache {
    frame: u64,
    last_layer_key: Option<(u64, usize)>,
    entries: Vec<CachedRow>,
    by_viewport: Vec<Option<usize>>,
    by_ptr: HashMap<usize, usize>,
    scratch_bytes: usize,
}

impl BenchRowCache {
    fn new() -> Self {
        Self {
            frame: 0,
            last_layer_key: None,
            entries: Vec::with_capacity(128),
            by_viewport: Vec::with_capacity(128),
            by_ptr: HashMap::with_capacity(128),
            scratch_bytes: 0,
        }
    }

    fn run_frame(&mut self, snapshot: &RenderSnapshot, blink_tick_only: bool) -> usize {
        self.frame += 1;
        let layer_key = (snapshot.revision, snapshot.scrollback_offset);
        if blink_tick_only && self.last_layer_key == Some(layer_key) {
            return self.scratch_bytes;
        }
        let mut total = 0usize;
        for row in snapshot.rows.iter() {
            let viewport_index = usize::from(row.viewport_row);
            let slot = self
                .by_viewport
                .get(viewport_index)
                .copied()
                .flatten()
                .filter(|&slot| Arc::ptr_eq(&self.entries[slot].runs, &row.runs))
                .or_else(|| {
                    let ptr_key = Arc::as_ptr(&row.runs) as *const () as usize;
                    self.by_ptr
                        .get(&ptr_key)
                        .copied()
                        .filter(|&slot| Arc::ptr_eq(&self.entries[slot].runs, &row.runs))
                });
            let slot = if let Some(slot) = slot {
                self.entries[slot].last_used_frame = self.frame;
                slot
            } else {
                let bytes = row.runs.iter().map(|run| run.text.len()).sum();
                let slot = self.entries.len();
                let ptr_key = Arc::as_ptr(&row.runs) as *const () as usize;
                self.entries.push(CachedRow {
                    runs: row.runs.clone(),
                    total_bytes: bytes,
                    last_used_frame: self.frame,
                });
                self.by_ptr.insert(ptr_key, slot);
                slot
            };
            if self.by_viewport.len() <= viewport_index {
                self.by_viewport.resize(viewport_index + 1, None);
            }
            self.by_viewport[viewport_index] = Some(slot);
            total += self.entries[slot].total_bytes;
        }
        self.last_layer_key = Some(layer_key);
        self.scratch_bytes = total;
        total
    }
}

fn percentile(samples: &mut [Duration], num: usize, den: usize) -> Duration {
    samples.sort_unstable();
    let idx = (samples.len().saturating_sub(1) * num) / den;
    samples[idx]
}

fn print_stats(label: &str, mut samples: Vec<Duration>, allocs: usize, bytes: usize) {
    let min = *samples.iter().min().unwrap_or(&Duration::ZERO);
    let p50 = percentile(&mut samples, 1, 2);
    let p95 = percentile(&mut samples, 95, 100);
    let max = *samples.iter().max().unwrap_or(&Duration::ZERO);
    println!(
        "{label:<36} min={min:>9.2?} p50={p50:>9.2?} p95={p95:>9.2?} max={max:>9.2?}  allocs={allocs:<4} bytes={bytes}"
    );
}

fn bench_grid(cols: u16, rows: u16) {
    println!("\n=== terminal_paint ({cols}x{rows}) ===");
    let snapshot = build_snapshot(cols, rows);
    let iterations = 60;

    // 1. Legacy uncached baseline
    let mut legacy_times = Vec::with_capacity(iterations);
    let (mut legacy_allocs, mut legacy_bytes) = (0, 0);
    for i in 0..iterations {
        let (work, allocs, bytes, elapsed) = measure_allocs(|| legacy_frame_pass(&snapshot));
        std::hint::black_box(work);
        legacy_times.push(elapsed);
        if i == iterations / 2 {
            legacy_allocs = allocs;
            legacy_bytes = bytes;
        }
    }
    print_stats(
        "legacy_uncached_frame",
        legacy_times.clone(),
        legacy_allocs,
        legacy_bytes,
    );

    // 2. Warm cached steady-state (0 dirty rows)
    let mut cache = BenchRowCache::new();
    let _ = cache.run_frame(&snapshot, false);
    let mut steady_times = Vec::with_capacity(iterations);
    let (mut steady_allocs, mut steady_bytes) = (0, 0);
    for i in 0..iterations {
        let (work, allocs, bytes, elapsed) = measure_allocs(|| cache.run_frame(&snapshot, false));
        std::hint::black_box(work);
        steady_times.push(elapsed);
        if i == iterations / 2 {
            steady_allocs = allocs;
            steady_bytes = bytes;
        }
    }
    print_stats(
        "cached_steady_state",
        steady_times.clone(),
        steady_allocs,
        steady_bytes,
    );

    // 3. Cursor blink / visual bell tick (skips entire row loop)
    let mut blink_times = Vec::with_capacity(iterations);
    let (mut blink_allocs, mut blink_bytes) = (0, 0);
    for i in 0..iterations {
        let (work, allocs, bytes, elapsed) = measure_allocs(|| cache.run_frame(&snapshot, true));
        std::hint::black_box(work);
        blink_times.push(elapsed);
        if i == iterations / 2 {
            blink_allocs = allocs;
            blink_bytes = bytes;
        }
    }
    print_stats(
        "cursor_blink_skip_row_loop",
        blink_times.clone(),
        blink_allocs,
        blink_bytes,
    );

    // 4. Single dirty row (simulating typing 1 character)
    let mut single_dirty = snapshot.clone();
    let mut modified_rows = single_dirty.rows.to_vec();
    let last_idx = modified_rows.len() - 1;
    let old_row = &modified_rows[last_idx];
    modified_rows[last_idx] = TerminalRow {
        viewport_row: old_row.viewport_row,
        absolute_line: old_row.absolute_line,
        wrapped: old_row.wrapped,
        runs: Arc::from(old_row.runs.as_ref()),
    };
    single_dirty.rows = Arc::from(modified_rows);
    single_dirty.revision += 1;
    let (work, dirty_allocs, dirty_bytes, dirty_elapsed) =
        measure_allocs(|| cache.run_frame(&single_dirty, false));
    std::hint::black_box(work);
    print_stats(
        "single_dirty_row",
        vec![dirty_elapsed],
        dirty_allocs,
        dirty_bytes,
    );

    let legacy_p50 = percentile(&mut legacy_times, 1, 2).as_nanos().max(1) as f64;
    let steady_p50 = percentile(&mut steady_times, 1, 2).as_nanos().max(1) as f64;
    let blink_p50 = percentile(&mut blink_times, 1, 2).as_nanos().max(1) as f64;
    println!(
        "speedup: steady={:.1}x, blink_skip={:.1}x, allocs: {} -> {} (steady) / {} (blink)",
        legacy_p50 / steady_p50,
        legacy_p50 / blink_p50,
        legacy_allocs,
        steady_allocs,
        blink_allocs
    );
}

fn main() {
    bench_grid(120, 40);
    bench_grid(200, 60);
}
