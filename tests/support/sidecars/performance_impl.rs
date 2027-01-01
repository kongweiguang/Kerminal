// Sidecar business implementation of the continuous view update fixture.
// @author kongweiguang
//
// Flooding must go through real bidirectional RPC to count toward host acknowledgement and backpressure; the fixture keeps a bounded in-flight window,
// and each acknowledgement only updates local counts, never faking acknowledged counts to produce numbers faster.

use std::{
    collections::HashMap,
    fs,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

pub(super) const PLUGIN_ID: &str = "acme.notes";
pub(super) const PLUGIN_VERSION: &str = match option_env!("KERMINAL_PLUGIN_VERSION") {
    Some(version) => version,
    None => "1.0.0",
};
const DEFAULT_START_DELAY_MS: u64 = 8000;
const SEND_WINDOW_MS: u64 = 12000;
const UPDATES_PER_TICK: usize = 24;
const MAX_IN_FLIGHT: usize = 63;
const TICK_MS: u64 = 10;
const SETTLE_WINDOW_MS: u64 = 3000;

static SESSIONS: OnceLock<Mutex<HashMap<String, Arc<AtomicBool>>>> = OnceLock::new();
static STOP: AtomicBool = AtomicBool::new(false);

/// Dispatch accepts only production view methods; unknown methods return protocol errors instead of silently swallowing the load.
pub(super) fn dispatch(ctx: &Ctx, method: &str, params: Value) -> RpcResult {
    match method {
        "view.open" => open(ctx, &params),
        "view.close" => close(&params),
        "view.snapshot" => Ok(json!({"state_version":1,"state":{}})),
        _ => Err((-32601, "method not found".into())),
    }
}

/// The fixture does not respond to host notifications; keep the generic entry.
pub(super) fn on_notification(_ctx: &Ctx, _method: &str, _params: Value) -> Result<(), RpcError> {
    Ok(())
}

/// On exit abort all send timers, avoiding holding host request slots before the process closes.
pub(super) fn on_shutdown(_shared: &Shared) {
    STOP.store(true, Ordering::SeqCst);
    if let Ok(sessions) = sessions().lock() {
        for stop in sessions.values() {
            stop.store(true, Ordering::SeqCst);
        }
    }
}

/// Open registers the instance and starts the send thread per the configured warmup delay; initial data matches the production renderer contract.
fn open(ctx: &Ctx, params: &Value) -> RpcResult {
    let instance = string_param(params, "instance")?;
    let stop = Arc::new(AtomicBool::new(false));
    sessions()
        .lock()
        .map_err(|_| internal("sessions lock unavailable"))?
        .insert(instance.clone(), Arc::clone(&stop));
    let detached = Ctx {
        shared: Arc::clone(&ctx.shared),
        request: String::new(),
    };
    thread::spawn(move || run_flood(detached, instance, stop));
    Ok(json!({"data":{"seq":0,"done":false,"attempted":0,"acknowledged":0,"failed":0,"elapsed_ms":0}}))
}

/// Close first revokes send state; a nonexistent instance returns stale, and closed load cannot be treated as success.
fn close(params: &Value) -> RpcResult {
    let instance = string_param(params, "instance")?;
    let mut sessions = sessions()
        .lock()
        .map_err(|_| internal("sessions lock unavailable"))?;
    let stop = sessions
        .remove(&instance)
        .ok_or_else(|| (-32004, "stale instance".into()))?;
    stop.store(true, Ordering::SeqCst);
    Ok(json!({"state_version":1,"state":{}}))
}

/// The send thread separates window time from final acknowledgement time; late receipts count toward acknowledgement time rather than inflating send rate.
fn run_flood(ctx: Ctx, instance: String, stop: Arc<AtomicBool>) {
    thread::sleep(Duration::from_millis(start_delay_ms()));
    if stop.load(Ordering::SeqCst) || STOP.load(Ordering::SeqCst) {
        return;
    }
    let started = Instant::now();
    let started_unix = unix_ms();
    let in_flight = Arc::new(AtomicUsize::new(0));
    let (settle, outcomes) = std::sync::mpsc::channel::<(bool, Instant)>();
    let mut workers = Vec::new();
    let mut attempted = 0usize;
    let mut acknowledged = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut last_settled = started;
    let mut send_elapsed = 0u64;
    while send_elapsed < SEND_WINDOW_MS {
        if stop.load(Ordering::SeqCst) || STOP.load(Ordering::SeqCst) {
            break;
        }
        send_elapsed = started.elapsed().as_millis() as u64;
        for _ in 0..UPDATES_PER_TICK {
            if stop.load(Ordering::SeqCst) || STOP.load(Ordering::SeqCst) {
                break;
            }
            // Same boundary as the production Sidecar host: keep one slot free until 64 slots are reached; over-limit requests only count and are not sent.
            if in_flight.load(Ordering::SeqCst) >= MAX_IN_FLIGHT {
                skipped += 1;
                continue;
            }
            attempted += 1;
            let seq = attempted;
            in_flight.fetch_add(1, Ordering::SeqCst);
            let ctx = ctx.clone();
            let instance = instance.clone();
            let in_flight = Arc::clone(&in_flight);
            let settle = settle.clone();
            workers.push(thread::spawn(move || {
                let result = ctx.call(
                    "view.update",
                    json!({"instance":instance,"patch":{"seq":seq}}),
                );
                in_flight.fetch_sub(1, Ordering::SeqCst);
                let _ = settle.send((result.is_ok(), Instant::now()));
            }));
        }
        drain_outcomes(
            &outcomes,
            &mut acknowledged,
            &mut failed,
            &mut last_settled,
        );
        thread::sleep(Duration::from_millis(TICK_MS));
    }
    let deadline = Instant::now() + Duration::from_millis(SETTLE_WINDOW_MS);
    if stop.load(Ordering::SeqCst) || STOP.load(Ordering::SeqCst) {
        return;
    }
    while in_flight.load(Ordering::SeqCst) != 0 && Instant::now() < deadline {
        drain_outcomes(
            &outcomes,
            &mut acknowledged,
            &mut failed,
            &mut last_settled,
        );
        thread::sleep(Duration::from_millis(20));
        if stop.load(Ordering::SeqCst) || STOP.load(Ordering::SeqCst) {
            return;
        }
    }
    for worker in workers {
        let _ = worker.join();
    }
    drain_outcomes(
        &outcomes,
        &mut acknowledged,
        &mut failed,
        &mut last_settled,
    );
    let pending = in_flight.load(Ordering::SeqCst);
    let observed = started.elapsed().as_millis() as u64;
    let finished = if pending == 0 {
        send_elapsed.max(last_settled.saturating_duration_since(started).as_millis() as u64)
    } else {
        observed
    };
    let report = json!({
        "instance":instance,
        "patch":{
            "done":true,
            "completed":pending == 0,
            "attempted":attempted,
            "acknowledged":acknowledged,
            "failed":failed,
            "in_flight":pending,
            "skipped_due_to_in_flight_limit":skipped,
            "send_elapsed_ms":send_elapsed,
            "completion_elapsed_ms":finished,
            "started_unix_ms":started_unix,
            "send_finished_unix_ms":started_unix + send_elapsed,
            "finished_unix_ms":started_unix + finished,
            "observed_unix_ms":unix_ms(),
        }
    });
    if ctx.call("view.update", report).is_err() {
        eprintln!("Performance fixture could not deliver its completion status.");
    }
}

/// Receipts are released only after the acknowledgement lands in local counts; failures count too, and success counts must not mask host rejection.
fn drain_outcomes(
    outcomes: &std::sync::mpsc::Receiver<(bool, Instant)>,
    acknowledged: &mut usize,
    failed: &mut usize,
    last_settled: &mut Instant,
) {
    for (ok, at) in outcomes.try_iter() {
        if ok {
            *acknowledged += 1;
        } else {
            *failed += 1;
        }
        *last_settled = at;
    }
}

/// The warmup delay is written into package resources by the acceptance script; the Sidecar reads from its own location rather than the working directory.
fn start_delay_ms() -> u64 {
    let Some(root) = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().and_then(|bin| bin.parent()).map(|root| root.to_owned()))
    else {
        return DEFAULT_START_DELAY_MS;
    };
    let path = root.join("performance.json");
    let Ok(text) = fs::read_to_string(path) else {
        return DEFAULT_START_DELAY_MS;
    };
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|value| value.get("startDelayMs").and_then(Value::as_u64))
        .unwrap_or(DEFAULT_START_DELAY_MS)
}

fn sessions() -> &'static Mutex<HashMap<String, Arc<AtomicBool>>> {
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}