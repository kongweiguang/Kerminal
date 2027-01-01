// Shared JSON-RPC v1 main loop and bidirectional request skeleton for acceptance Sidecars.
// @author kongweiguang
//
// Test fixtures need real process boundaries but should not each copy protocol details; here only the handshake,
// cancellation, receipt and exit semantics used by the host are kept, with concrete business defined by each fixture's `dispatch` and notification entry.

use std::{
    collections::{HashMap, HashSet},
    io::{self, BufRead, Read, Write},
    process,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use serde_json::{Value, json};

const PROTOCOL_VERSION: u64 = 1;
const MAX_FRAME: usize = 4 * 1024 * 1024;
const MAX_PENDING: usize = 64;

type RpcError = (i32, String);
type RpcResult = Result<Value, RpcError>;

struct Shared {
    output: Mutex<io::Stdout>,
    pending: Mutex<HashMap<String, mpsc::Sender<Result<Value, RpcError>>>>,
    next: AtomicU64,
    locale: Mutex<String>,
    active: Mutex<HashSet<String>>,
    cancelled: Mutex<HashSet<String>>,
}

/// Each business callback carries its own request identity; host cancellation only affects the corresponding action, not the whole plugin.
#[derive(Clone)]
struct Ctx {
    shared: Arc<Shared>,
    request: String,
}

impl Ctx {
    /// Host calls must wait for the receipt before updating counts; keep checking cancellation while waiting, avoiding writing views after close.
    fn call(&self, method: &str, params: Value) -> RpcResult {
        let id = format!("p:{}", self.shared.next.fetch_add(1, Ordering::Relaxed));
        let (sender, receiver) = mpsc::channel();
        self.shared
            .pending
            .lock()
            .map_err(|_| internal("pending lock unavailable"))?
            .insert(id.clone(), sender);
        emit(
            &self.shared,
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )?;
        loop {
            if self.cancelled() {
                if let Ok(mut pending) = self.shared.pending.lock() {
                    pending.remove(&id);
                }
                let _ = emit(
                    &self.shared,
                    &json!({"jsonrpc":"2.0","method":"$/cancel","params":{"id":id}}),
                );
                return Err((-32002, "cancelled".into()));
            }
            match receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(internal("connection closed"));
                }
            }
        }
    }

    /// Cancellation state is kept per request ID; other views in the same process are unaffected.
    fn cancelled(&self) -> bool {
        !self.request.is_empty()
            && self
                .shared
                .cancelled
                .lock()
                .map(|cancelled| cancelled.contains(&self.request))
                .unwrap_or(true)
    }

    /// Fixture copy shares the host UI language; non-Chinese falls back to English uniformly.
    fn chinese(&self) -> bool {
        self.shared
            .locale
            .lock()
            .map(|locale| locale.to_lowercase().starts_with("zh"))
            .unwrap_or(false)
    }
}

/// Protocol errors go only to stderr, and stdout always carries only complete NDJSON frames.
fn main() {
    if let Err(error) = run() {
        eprintln!("{}: {error}", plugin::PLUGIN_ID);
        process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let shared = Arc::new(Shared {
        output: Mutex::new(io::stdout()),
        pending: Mutex::new(HashMap::new()),
        next: AtomicU64::new(1),
        locale: Mutex::new("en".into()),
        active: Mutex::new(HashSet::new()),
        cancelled: Mutex::new(HashSet::new()),
    });
    let mut initialized = false;
    let mut jobs: Vec<JoinHandle<()>> = Vec::new();
    let mut notifications: Vec<JoinHandle<()>> = Vec::new();
    let stdin = io::stdin();
    let mut input = stdin.lock();
    loop {
        reap(&mut jobs);
        reap(&mut notifications);
        let mut line = Vec::new();
        let size = (&mut input)
            .take((MAX_FRAME + 2) as u64)
            .read_until(b'\n', &mut line)
            .map_err(|error| error.to_string())?;
        if size == 0 {
            break;
        }
        if line.last() != Some(&b'\n') || size > MAX_FRAME + 1 {
            return Err("invalid or oversized frame".into());
        }
        let frame: Value = match serde_json::from_slice(&line) {
            Ok(frame) => frame,
            Err(_) => {
                emit(
                    &shared,
                    &json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}),
                )
                .map_err(|(_, message)| message)?;
                continue;
            }
        };
        if frame.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            continue;
        }
        let Some(method) = frame.get("method").and_then(Value::as_str) else {
            handle_response(&shared, &frame);
            continue;
        };
        let method = method.to_owned();
        let params = frame.get("params").cloned().unwrap_or_else(|| json!({}));
        if method == "$/cancel" {
            if let Some(target) = params.get("id").and_then(Value::as_str)
                && let Ok(mut cancelled) = shared.cancelled.lock()
            {
                cancelled.insert(target.into());
            }
            continue;
        }
        let Some(id) = frame.get("id").and_then(Value::as_str).map(str::to_owned) else {
            // Notifications such as setting changes do not occupy request slots; failures stay on stderr and must not fake success receipts.
            if initialized {
                let ctx = Ctx {
                    shared: Arc::clone(&shared),
                    request: String::new(),
                };
                let method = method.clone();
                let params = params.clone();
                notifications.push(thread::spawn(move || {
                    if let Err((_, message)) = plugin::on_notification(&ctx, &method, params) {
                        eprintln!("{}: notification failed: {message}", plugin::PLUGIN_ID);
                    }
                }));
            }
            continue;
        };
        if method == "initialize" {
            if initialized {
                let _ = emit_error(&shared, &id, -32600, "already initialized");
                continue;
            }
            if !valid_identity(&params) {
                let _ = emit_error(&shared, &id, -32602, "invalid plugin identity");
                continue;
            }
            if let Some(locale) = params.get("locale").and_then(Value::as_str)
                && let Ok(mut current) = shared.locale.lock()
            {
                *current = locale.into();
            }
            initialized = true;
            let _ = emit_result(
                &shared,
                &id,
                json!({"protocol":PROTOCOL_VERSION,"plugin":{"id":plugin::PLUGIN_ID,"version":plugin::PLUGIN_VERSION}}),
            );
            continue;
        }
        if !initialized {
            let _ = emit_error(&shared, &id, -32600, "not initialized");
            continue;
        }
        if method == "$/ping" {
            let _ = emit_result(&shared, &id, json!({}));
            continue;
        }
        if method == "shutdown" {
            plugin::on_shutdown(&shared);
            cancel_all(&shared);
            join_all(&mut jobs);
            join_all(&mut notifications);
            let _ = emit_result(&shared, &id, json!({}));
            break;
        }
        if !id.starts_with("h:") {
            continue;
        }
        {
            let mut active = shared
                .active
                .lock()
                .map_err(|_| "active lock unavailable")?;
            if active.contains(&id) {
                drop(active);
                let _ = emit_error(&shared, &id, -32600, "duplicate request");
                continue;
            }
            if active.len() >= MAX_PENDING {
                drop(active);
                let _ = emit_error(&shared, &id, -32003, "overloaded");
                continue;
            }
            active.insert(id.clone());
        }
        let ctx = Ctx {
            shared: Arc::clone(&shared),
            request: id.clone(),
        };
        let frame_id = id.clone();
        jobs.push(thread::spawn(move || {
            let result = plugin::dispatch(&ctx, &method, params);
            let cancelled = ctx.cancelled();
            if let Ok(mut active) = ctx.shared.active.lock() {
                active.remove(&frame_id);
            }
            if let Ok(mut pending) = ctx.shared.cancelled.lock() {
                pending.remove(&frame_id);
            }
            let frame = if cancelled {
                json!({"jsonrpc":"2.0","id":frame_id,"error":{"code":-32002,"message":"cancelled"}})
            } else {
                match result {
                    Ok(value) => json!({"jsonrpc":"2.0","id":frame_id,"result":value}),
                    Err((code, message)) => {
                        json!({"jsonrpc":"2.0","id":frame_id,"error":{"code":code,"message":message}})
                    }
                }
            };
            let _ = emit(&ctx.shared, &frame);
        }));
    }
    plugin::on_shutdown(&shared);
    cancel_all(&shared);
    join_all(&mut jobs);
    join_all(&mut notifications);
    Ok(())
}

/// Identity echo must match the compile-time manifest identity; arbitrary executables cannot be attached to a host-declared plugin.
fn valid_identity(params: &Value) -> bool {
    params
        .get("plugin")
        .is_some_and(|plugin| {
            plugin.get("id").and_then(Value::as_str) == Some(plugin::PLUGIN_ID)
                && plugin.get("version").and_then(Value::as_str) == Some(plugin::PLUGIN_VERSION)
        })
        && params.get("protocol").and_then(Value::as_u64) == Some(PROTOCOL_VERSION)
}

/// All output shares one lock and complete lines, so worker threads never splice two JSON frames.
fn emit(shared: &Shared, frame: &Value) -> Result<(), RpcError> {
    let mut bytes = serde_json::to_vec(frame).map_err(|_| internal("encode failed"))?;
    if bytes.len() + 1 > MAX_FRAME {
        return Err((-32100, "frame too large".into()));
    }
    bytes.push(b'\n');
    let mut output = shared
        .output
        .lock()
        .map_err(|_| internal("output lock unavailable"))?;
    output
        .write_all(&bytes)
        .and_then(|_| output.flush())
        .map_err(|_| internal("output write failed"))
}

fn emit_result(shared: &Shared, id: &str, result: Value) -> Result<(), RpcError> {
    emit(shared, &json!({"jsonrpc":"2.0","id":id,"result":result}))
}

fn emit_error(shared: &Shared, id: &str, code: i32, message: &str) -> Result<(), RpcError> {
    emit(
        shared,
        &json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}),
    )
}

/// Host receipts settle only the corresponding request; late or unknown IDs do not affect other views.
fn handle_response(shared: &Shared, frame: &Value) {
    let Some(id) = frame.get("id").and_then(Value::as_str) else {
        return;
    };
    let Some(sender) = shared
        .pending
        .lock()
        .ok()
        .and_then(|mut pending| pending.remove(id))
    else {
        return;
    };
    let result = match frame.get("error") {
        Some(error) => Err((
            error
                .get("code")
                .and_then(Value::as_i64)
                .unwrap_or(-32100) as i32,
            error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("host error")
                .into(),
        )),
        None => Ok(frame.get("result").cloned().unwrap_or(Value::Null)),
    };
    let _ = sender.send(result);
}

/// Close and EOF both cancel all requests first, then wait for thread reclamation, avoiding leftover in-flight actions when the process exits early.
fn cancel_all(shared: &Shared) {
    if let Ok(mut cancelled) = shared.cancelled.lock()
        && let Ok(active) = shared.active.lock()
    {
        cancelled.extend(active.iter().cloned());
    }
}

/// Finished threads are reclaimed promptly, avoiding handle accumulation in long runs.
fn reap(jobs: &mut Vec<JoinHandle<()>>) {
    let mut index = 0;
    while index < jobs.len() {
        if jobs[index].is_finished() {
            let handle = jobs.swap_remove(index);
            let _ = handle.join();
        } else {
            index += 1;
        }
    }
}

fn join_all(jobs: &mut Vec<JoinHandle<()>>) {
    for handle in jobs.drain(..) {
        let _ = handle.join();
    }
}

fn internal(message: &str) -> RpcError {
    (-32100, message.into())
}

/// Missing string arguments return typed protocol errors, avoiding treating empty instances as valid identity.
fn string_param(params: &Value, name: &str) -> Result<String, RpcError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or((-32602, format!("{name} required")))
}