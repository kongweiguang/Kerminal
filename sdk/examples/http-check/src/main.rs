//! Rust Sidecar for the official host-type example: checks example.com and maintains
//! per-instance result labels.
//! @author kongweiguang
//!
//! Once a plugin is enabled it is fully trusted: the Sidecar runs with the current user's
//! privileges and makes network requests directly; the manifest neither declares nor requires
//! network permission, and the actual connectivity scope is constrained by OS network mechanisms.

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

use reqwest::{blocking::Client, redirect::Policy};
use serde_json::{Value, json};

const PLUGIN_ID: &str = "kerminal.http-check";
const PLUGIN_VERSION: &str = match option_env!("KERMINAL_PLUGIN_VERSION") {
    Some(version) => version,
    None => "1.0.0",
};
const PROTOCOL_VERSION: u64 = 1;
const MAX_FRAME: usize = 4 * 1024 * 1024;
const MAX_PENDING: usize = 64;
const DEFAULT_URL: &str = "https://example.com/";

type RpcError = (i32, String);
type RpcResult = Result<Value, RpcError>;

#[derive(Clone)]
struct ResultState {
    url: String,
    message: String,
    ok: bool,
    generation: u64,
}

struct Shared {
    output: Mutex<io::Stdout>,
    pending: Mutex<HashMap<String, mpsc::Sender<Result<Value, RpcError>>>>,
    next: AtomicU64,
    locale: Mutex<String>,
    instances: Mutex<HashMap<String, ResultState>>,
    active: Mutex<HashSet<String>>,
    cancelled: Mutex<HashSet<String>>,
    next_generation: AtomicU64,
}

#[derive(Clone)]
struct Ctx {
    shared: Arc<Shared>,
    request: String,
}

impl Ctx {
    /// Call the host API bidirectionally and poll the cancellation flag, ensuring external links or
    /// view patches do not bypass an already-cancelled action.
    ///
    /// @author kongweiguang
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

    /// Cancellation applies only to the current request; a network call has a 10-second cap, and
    /// the thread is released at latest after that cap.
    fn cancelled(&self) -> bool {
        !self.request.is_empty()
            && self
                .shared
                .cancelled
                .lock()
                .map(|cancelled| cancelled.contains(&self.request))
                .unwrap_or(true)
    }

    /// The handshake locale determines runtime messages; non-Chinese falls back to English.
    fn chinese(&self) -> bool {
        self.shared
            .locale
            .lock()
            .map(|locale| locale.to_lowercase().starts_with("zh"))
            .unwrap_or(false)
    }
}

/// Normal mode exchanges protocol frames only over stdin/stdout; diagnostics go only to stderr.
fn main() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    if let Err(error) = run() {
        eprintln!("http-check: {error}");
        process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let shared = Arc::new(Shared {
        output: Mutex::new(io::stdout()),
        pending: Mutex::new(HashMap::new()),
        next: AtomicU64::new(1),
        locale: Mutex::new("en".into()),
        instances: Mutex::new(HashMap::new()),
        active: Mutex::new(HashSet::new()),
        cancelled: Mutex::new(HashSet::new()),
        next_generation: AtomicU64::new(1),
    });
    let mut initialized = false;
    let mut jobs: Vec<JoinHandle<()>> = Vec::new();
    let stdin = io::stdin();
    let mut input = stdin.lock();
    loop {
        reap(&mut jobs);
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
            // Notifications such as view.visibility have no business side effects, and capabilities
            // must not be widened before initialization either.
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
                json!({"protocol":PROTOCOL_VERSION,"plugin":{"id":PLUGIN_ID,"version":PLUGIN_VERSION}}),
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
            cancel_all(&shared);
            join_all(&mut jobs);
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
            let result = dispatch(&ctx, &method, params);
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
    cancel_all(&shared);
    join_all(&mut jobs);
    Ok(())
}

/// Business dispatch accepts only the methods listed by the protocol; unknown methods return a
/// typed error rather than silent success.
fn dispatch(ctx: &Ctx, method: &str, params: Value) -> RpcResult {
    match method {
        "host.test" => test_host(ctx, &params),
        "host.open" => open_host(ctx, &params),
        "view.open" => open_view(ctx, &params),
        "view.action" => action(ctx, &params),
        "view.snapshot" => snapshot(ctx, &params, false),
        "view.close" => snapshot(ctx, &params, true),
        "mcp.call" => mcp_call(ctx, &params),
        _ => Err((-32601, "method not found".into())),
    }
}

/// Respond to the host-bridged `mcp.call` and probe target addresses within the allowlist per the
/// manifest's `contributes.mcp_tools`.
///
/// @author kongweiguang
fn mcp_call(ctx: &Ctx, params: &Value) -> RpcResult {
    let tool = string_param(params, "tool")?;
    if tool != "check_endpoint" {
        return Err((-32601, "unknown mcp tool".into()));
    }
    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
    let url = endpoint(ctx, &arguments).map_err(|message| (-32602, message))?;
    let state = probe(ctx, &url);
    Ok(json!({
        "content": [{"type": "text", "text": format!("{} ({})", state.message, state.url)}],
        "structured_content": {
            "url": state.url,
            "ok": state.ok,
            "message": state.message
        },
        "is_error": !state.ok
    }))
}

/// The connection test accepts only explicitly allowed addresses; network failures are not
/// disguised as success.
fn test_host(ctx: &Ctx, params: &Value) -> RpcResult {
    let result = match endpoint(ctx, &params.get("config").cloned().unwrap_or(Value::Null)) {
        Ok(url) => probe(ctx, &url),
        Err(message) => ResultState {
            url: DEFAULT_URL.into(),
            message,
            ok: false,
            generation: 0,
        },
    };
    Ok(json!({"ok":result.ok,"message":result.message}))
}

/// Opening a connection obtains the actual result first; the label state includes the original
/// address and result for restore after restart.
fn open_host(ctx: &Ctx, params: &Value) -> RpcResult {
    let url = endpoint(ctx, &params.get("config").cloned().unwrap_or(Value::Null))
        .map_err(|message| (-32100, message))?;
    let state = probe(ctx, &url);
    Ok(json!({"tab":"http-result","state":state_json(&state)}))
}

/// When restoring a missing state, give only the default address, avoiding using an unverified
/// arbitrary network target.
fn open_view(ctx: &Ctx, params: &Value) -> RpcResult {
    let instance = string_param(params, "instance")?;
    let saved = params.get("state").cloned().unwrap_or(Value::Null);
    let url = saved
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| allowed(url))
        .unwrap_or(DEFAULT_URL)
        .to_owned();
    let state = ResultState {
        url,
        message: saved
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        ok: saved.get("ok").and_then(Value::as_bool).unwrap_or(false),
        generation: ctx.shared.next_generation.fetch_add(1, Ordering::Relaxed),
    };
    ctx.shared
        .instances
        .lock()
        .map_err(|_| internal("instances lock unavailable"))?
        .insert(instance, state.clone());
    Ok(json!({"data":state_json(&state)}))
}

/// Handle view actions: `refresh` re-probes the instance address, and `open_external` opens in the
/// system browser through the safe external-link API.
fn action(ctx: &Ctx, params: &Value) -> RpcResult {
    let instance = string_param(params, "instance")?;
    let current = {
        let instances = ctx
            .shared
            .instances
            .lock()
            .map_err(|_| internal("instances lock unavailable"))?;
        instances
            .get(&instance)
            .cloned()
            .ok_or_else(|| (-32004, "stale instance".into()))?
    };
    let action_name = params
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match action_name {
        "open_external" => {
            if !allowed(&current.url) {
                let message = text(ctx, "invalid");
                let _ = ctx.call(
                    "view.update",
                    json!({"instance": instance, "patch": {"actionError": message, "hasError": true}}),
                );
                return Err((-32100, message));
            }
            ctx.call("shell.openExternal", json!({"url": current.url}))?;
            Ok(json!({"patch": {"actionError": "", "hasError": false}}))
        }
        "refresh" => {
            let mut result = probe(ctx, &current.url);
            if ctx.cancelled() {
                return Err((-32002, "cancelled".into()));
            }
            result.generation = ctx.shared.next_generation.fetch_add(1, Ordering::Relaxed);
            let mut instances = ctx
                .shared
                .instances
                .lock()
                .map_err(|_| internal("instances lock unavailable"))?;
            let session = instances
                .get_mut(&instance)
                .ok_or_else(|| (-32004, "stale instance".into()))?;
            if session.generation != current.generation {
                return Err((-32004, "stale instance".into()));
            }
            *session = result.clone();
            Ok(json!({"patch": state_json(&result)}))
        }
        _ => Err((-32601, "stale or unknown action".into())),
    }
}

/// The state snapshot carries the current result; on close, take the snapshot before releasing the
/// instance so a late network receipt cannot rewrite it.
fn snapshot(ctx: &Ctx, params: &Value, close: bool) -> RpcResult {
    let instance = string_param(params, "instance")?;
    let mut instances = ctx
        .shared
        .instances
        .lock()
        .map_err(|_| internal("instances lock unavailable"))?;
    let state = instances
        .get(&instance)
        .cloned()
        .ok_or_else(|| (-32004, "stale instance".into()))?;
    if close {
        instances.remove(&instance);
    }
    Ok(json!({"state_version":1,"state":state_json(&state)}))
}

/// Access only explicitly declared domains; also reject credentials, ports, fragments, and
/// obfuscated host names.
fn endpoint(ctx: &Ctx, config: &Value) -> Result<String, String> {
    let url = config
        .as_object()
        .and_then(|config| config.get("url"))
        .and_then(Value::as_str)
        .filter(|url| allowed(url))
        .ok_or_else(|| text(ctx, "invalid"))?;
    Ok(url.into())
}

/// Equivalent to the old example's regex: only https://example.com itself or its slash paths,
/// without accepting fragments or ports.
fn allowed(raw: &str) -> bool {
    raw.strip_prefix("https://example.com")
        .is_some_and(|rest| rest.is_empty() || (rest.starts_with('/') && !rest.contains('#')))
}

/// Every check has a bounded wait and never disguises network failures or redirects as success.
fn probe(ctx: &Ctx, url: &str) -> ResultState {
    let failed = || ResultState {
        url: url.into(),
        message: text(ctx, "failed"),
        ok: false,
        generation: 0,
    };
    let client = match Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(client) => client,
        Err(_) => return failed(),
    };
    match client.get(url).send() {
        Ok(response) if !response.status().is_redirection() => {
            let status = response.status();
            ResultState {
                url: url.into(),
                ok: status.is_success(),
                message: format!("{}: {}", text(ctx, "ok"), status.as_u16()),
                generation: 0,
            }
        }
        _ => failed(),
    }
}

fn state_json(state: &ResultState) -> Value {
    json!({
        "url": state.url,
        "message": state.message,
        "ok": state.ok,
        "actionError": "",
        "hasError": false
    })
}

/// Messages are chosen at runtime by the handshake locale; non-Chinese languages fall back to
/// English.
fn text(ctx: &Ctx, key: &str) -> String {
    match (ctx.chinese(), key) {
        (true, "ok") => "HTTP 状态码".into(),
        (true, "failed") => "无法访问此服务".into(),
        (true, "invalid") => "仅支持 https://example.com 地址".into(),
        (_, "ok") => "HTTP status".into(),
        (_, "failed") => "Could not reach this endpoint".into(),
        (_, "invalid") => "Only https://example.com URLs are allowed".into(),
        _ => String::new(),
    }
}

fn string_param(params: &Value, name: &str) -> Result<String, RpcError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| (-32602, format!("{name} required")))
}

fn valid_identity(params: &Value) -> bool {
    params.get("protocol").and_then(Value::as_u64) == Some(PROTOCOL_VERSION)
        && params
            .get("plugin")
            .and_then(|plugin| plugin.get("id"))
            .and_then(Value::as_str)
            == Some(PLUGIN_ID)
        && params
            .get("plugin")
            .and_then(|plugin| plugin.get("version"))
            .and_then(Value::as_str)
            == Some(PLUGIN_VERSION)
}

/// All output shares one lock and complete lines, so worker threads never interleave two JSON frames.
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

/// Host receipts settle only the corresponding pending reverse RPC request.
///
/// @author kongweiguang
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
            error.get("code").and_then(Value::as_i64).unwrap_or(-32100) as i32,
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

/// Both shutdown and EOF cancel all requests first, then wait for threads to reclaim, avoiding
/// the process exiting early and leaving in-flight actions.
fn cancel_all(shared: &Shared) {
    if let Ok(mut cancelled) = shared.cancelled.lock()
        && let Ok(active) = shared.active.lock()
    {
        cancelled.extend(active.iter().cloned());
    }
}

/// Reap finished threads promptly, avoiding continuously accumulating handles in long-running use.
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The host type accepts only targets allowed by the original example; calling directly while
    /// bypassing the form must not widen the network scope either.
    #[test]
    fn endpoint_allowlist_matches_previous_example() {
        for url in [
            "https://example.com",
            "https://example.com/",
            "https://example.com/health",
            "https://example.com/a?b=1",
        ] {
            assert!(allowed(url), "{url}");
        }
        for url in [
            "https://example.com.evil/",
            "https://user@example.com/",
            "https://example.com:443/",
            "http://example.com/",
            "https://EXAMPLE.com/",
            "https://example.com/#fragment",
            "https://example.com\n.evil",
        ] {
            assert!(!allowed(url), "{url}");
        }
    }

    /// Missing state falls back to the default address, avoiding restoring an unverified target.
    #[test]
    fn default_url_stays_on_the_allowlist() {
        assert!(allowed(DEFAULT_URL));
        assert!(!allowed("https://example.com.evil/"));
    }
}
