// Business implementation of the workspace notes fixture; 1.0 and 1.1 share the source, with capability differences decided by the build-time manifest version.
// @author kongweiguang
//
// The two fixture generations must really restart, save their own drafts and keep legacy instance semantics; copying the example would hide version boundaries,
// so an independent implementation is kept here, reusing only the generic protocol and code-point truncation.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::Duration,
};

use reqwest::{blocking::Client, redirect::Policy};
use serde_json::{Value, json};

pub(super) const PLUGIN_ID: &str = "acme.notes";
pub(super) const PLUGIN_VERSION: &str = match option_env!("KERMINAL_PLUGIN_VERSION") {
    Some(version) => version,
    None => "1.0.0",
};

#[derive(Clone)]
struct Session {
    view: String,
    text: String,
}

static SESSIONS: OnceLock<Mutex<HashMap<String, Session>>> = OnceLock::new();

/// Dispatch accepts only protocol-declared methods; unknown methods return typed errors instead of silently succeeding.
pub(super) fn dispatch(ctx: &Ctx, method: &str, params: Value) -> RpcResult {
    match method {
        "view.open" => open_view(ctx, &params),
        "view.action" => action(ctx, &params),
        "view.snapshot" => snapshot(ctx, &params, false),
        "view.close" => snapshot(ctx, &params, true),
        "command.run" => command(ctx),
        "settings.changed" => {
            settings_changed(ctx, &params)?;
            Ok(json!({}))
        }
        _ => Err((-32601, "method not found".into())),
    }
}

/// Host setting notifications and requests share one implementation; failures only log to stderr and do not change the editor draft.
pub(super) fn on_notification(ctx: &Ctx, method: &str, params: Value) -> Result<(), RpcError> {
    if method == "settings.changed" {
        settings_changed(ctx, &params)?;
    }
    Ok(())
}

/// On exit the process is about to end, so state needs no persistence; keeping the entry clarifies the boundary with the generic protocol.
pub(super) fn on_shutdown(_shared: &Shared) {}

/// Reads plugin state before opening; the instance snapshot takes priority, avoiding overwriting unsaved drafts after restart.
fn open_view(ctx: &Ctx, params: &Value) -> RpcResult {
    let instance = string_param(params, "instance")?;
    let view = params
        .get("view")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let saved = ctx.call("state.get", json!({}))?;
    let saved = saved.get("state").cloned().unwrap_or(saved);
    let saved_text = note_text(saved.get("text").and_then(Value::as_str));
    let restored = params
        .get("state")
        .and_then(|state| state.get("text"))
        .and_then(Value::as_str);
    let text = match restored {
        Some(value) => note_text(Some(value)),
        None => saved_text.clone(),
    };
    sessions()
        .lock()
        .map_err(|_| internal("sessions lock unavailable"))?
        .insert(
            instance,
            Session {
                view: view.clone(),
                text: text.clone(),
            },
        );
    if view == "notes.panel" {
        let reply = ctx.call("settings.get", json!({}))?;
        let settings = reply.get("settings").cloned().unwrap_or(reply);
        let show_preview = settings
            .get("showPreview")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        Ok(json!({"data":{"saved":saved_text,"showPreview":show_preview}}))
    } else {
        let mut data = json!({"text":text,"marker":PLUGIN_VERSION});
        if PLUGIN_VERSION == "1.1.0" {
            data["codePointCount"] = json!("");
        }
        Ok(json!({"data":data}))
    }
}

/// Actions use only the instance snapshot at initiation time, without overwriting unsaved input from other editors.
fn action(ctx: &Ctx, params: &Value) -> RpcResult {
    let instance = string_param(params, "instance")?;
    let action = params
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "action required".into()))?
        .to_owned();
    let draft = params
        .get("data")
        .and_then(|data| data.get("text"))
        .and_then(Value::as_str)
        .map(|value| note_text(Some(value)));
    let session = {
        let mut sessions = sessions()
            .lock()
            .map_err(|_| internal("sessions lock unavailable"))?;
        let session = sessions
            .get_mut(&instance)
            .ok_or_else(|| (-32004, "stale instance".into()))?;
        if let Some(text) = draft {
            session.text = text;
        }
        session.clone()
    };
    match action.as_str() {
        "save" => {
            let saved_text = session.text.clone();
            ctx.call("state.set", json!({"state":{"text":saved_text}}))?;
            for instance in panel_instances()? {
                ctx.call(
                    "view.update",
                    json!({"instance":instance,"patch":{"saved":saved_text}}),
                )?;
            }
            Ok(json!({"toast":text(ctx, "saved")}))
        }
        "check" => Ok(json!({"toast":check_service(ctx)})),
        // Only 1.1.0 has both the button and real copy behavior; older versions cannot gain capabilities out of thin air.
        "copy" if PLUGIN_VERSION == "1.1.0" => {
            ctx.call("clipboard.write", json!({"text":session.text}))?;
            Ok(json!({"toast":text(ctx, "copied")}))
        }
        // Counting deletes any shared-resource access and only sends the current instance action snapshot's Unicode scalar count back to the view.
        "count-code-points" if PLUGIN_VERSION == "1.1.0" => {
            let count = session.text.chars().count();
            ctx.call(
                "view.update",
                json!({"instance":instance,"patch":{"codePointCount":count}}),
            )?;
            Ok(json!({}))
        }
        _ => Err((-32601, "unknown action".into())),
    }
}

/// Setting changes only affect the sidebar preview, without rewriting the editor draft.
fn settings_changed(ctx: &Ctx, params: &Value) -> Result<(), RpcError> {
    let settings = params.get("settings").cloned().unwrap_or(Value::Null);
    let show_preview = settings
        .get("showPreview")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    for instance in panel_instances()? {
        ctx.call(
            "view.update",
            json!({"instance":instance,"patch":{"showPreview":show_preview}}),
        )?;
    }
    Ok(())
}

/// The snapshot prefers the current data attached by the host; on close, snapshot before cleanup, avoiding state leaking into other tabs.
fn snapshot(_ctx: &Ctx, params: &Value, close: bool) -> RpcResult {
    let instance = string_param(params, "instance")?;
    let current = params
        .get("data")
        .and_then(|data| data.get("text"))
        .and_then(Value::as_str)
        .map(|value| note_text(Some(value)));
    let mut sessions = sessions()
        .lock()
        .map_err(|_| internal("sessions lock unavailable"))?;
    let session = sessions
        .get_mut(&instance)
        .ok_or_else(|| (-32004, "stale instance".into()))?;
    if let Some(text) = current {
        session.text = text;
    }
    let state = json!({"state_version":1,"state":{"text":session.text.clone()}});
    if close {
        sessions.remove(&instance);
    }
    Ok(state)
}

/// The command reuses the same network check; the result is delivered by a host notification rather than changing the current editor draft.
fn command(ctx: &Ctx) -> RpcResult {
    let message = check_service(ctx);
    ctx.call("ui.notify", json!({"level":"info","message":message}))?;
    Ok(json!({}))
}

/// The network check is initiated by the Sidecar itself; there is no host whitelist once the plugin is enabled, and failures still return readable text.
fn check_service(ctx: &Ctx) -> String {
    let client = match Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
    {
        Ok(client) => client,
        Err(_) => return text(ctx, "unavailable"),
    };
    match client.head("https://example.com/").send() {
        Ok(response) if response.status().is_success() => text(ctx, "available"),
        _ => text(ctx, "unavailable"),
    }
}

/// Panel instances filter by the current session snapshot; release the lock before calling the host so the receipt thread does not wait.
fn panel_instances() -> Result<Vec<String>, RpcError> {
    let sessions = sessions()
        .lock()
        .map_err(|_| internal("sessions lock unavailable"))?;
    Ok(sessions
        .iter()
        .filter(|(_, session)| session.view == "notes.panel")
        .map(|(instance, _)| instance.clone())
        .collect())
}

fn sessions() -> &'static Mutex<HashMap<String, Session>> {
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Copy is chosen at runtime by the handshake language; non-Chinese languages fall back to English uniformly.
fn text(ctx: &Ctx, key: &str) -> String {
    let english = match key {
        "available" => "example.com is reachable",
        "unavailable" => "Could not reach example.com",
        "saved" => "Note saved",
        "copied" => "Note copied",
        _ => return String::new(),
    };
    if ctx.chinese() {
        match key {
            "available" => "example.com 可访问",
            "unavailable" => "无法访问 example.com",
            "saved" => "笔记已保存",
            "copied" => "笔记已复制",
            _ => english,
        }
        .into()
    } else {
        english.into()
    }
}