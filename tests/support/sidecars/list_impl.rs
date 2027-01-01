// Sidecar business implementation of the hundred-thousand-row native list fixture.
// @author kongweiguang
//
// Pages are always generated on demand for the host-requested range without pre-allocating the whole table; this way acceptance sees the real RPC
// round-trip cost rather than the fixture pre-holding 100k rows masking the list loading path.

use std::{
    collections::HashSet,
    sync::{Mutex, OnceLock},
};

use serde_json::{Value, json};

pub(super) const PLUGIN_ID: &str = "test.list-performance";
pub(super) const PLUGIN_VERSION: &str = match option_env!("KERMINAL_PLUGIN_VERSION") {
    Some(version) => version,
    None => "1.0.0",
};
const TOTAL_ROWS: usize = 100_000;
const MAX_RANGE: usize = 500;

static INSTANCES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

/// Accepts only protocol-declared methods; unknown methods fail explicitly, avoiding static views and host parameters being silently ignored.
pub(super) fn dispatch(_ctx: &Ctx, method: &str, params: Value) -> RpcResult {
    match method {
        "view.open" => open(&params),
        "view.fetch" => fetch(&params),
        "view.snapshot" => snapshot(&params),
        "view.close" => close(&params),
        _ => Err((-32601, "method not found".into())),
    }
}

/// The list fixture does not respond to notifications; keeping the entry avoids special branches in the generic protocol.
pub(super) fn on_notification(_ctx: &Ctx, _method: &str, _params: Value) -> Result<(), RpcError> {
    Ok(())
}

/// The list fixture has no background threads, so nothing extra to reclaim on exit.
pub(super) fn on_shutdown(_shared: &Shared) {}

/// Open only registers identity for the real instance; initial data stays an empty object for the renderer to request pages itself.
fn open(params: &Value) -> RpcResult {
    let instance = string_param(params, "instance")?;
    instances()
        .lock()
        .map_err(|_| internal("instances lock unavailable"))?
        .insert(instance);
    Ok(json!({"data":{}}))
}

/// Paging strictly matches the production `view.fetch` range, at most five hundred rows per call, truncated to the total row count.
fn fetch(params: &Value) -> RpcResult {
    let instance = string_param(params, "instance")?;
    if !instances()
        .lock()
        .map_err(|_| internal("instances lock unavailable"))?
        .contains(&instance)
    {
        return Err((-32004, "stale list instance".into()));
    }
    if params.get("node").and_then(Value::as_str) != Some("records") {
        return Err((-32602, "node required".into()));
    }
    let range = params
        .get("range")
        .and_then(Value::as_array)
        .ok_or((-32602, "range required".into()))?;
    if range.len() != 2 {
        return Err((-32602, "invalid range".into()));
    }
    let start = range[0]
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .ok_or((-32602, "invalid range".into()))?;
    let end = range[1]
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .ok_or((-32602, "invalid range".into()))?;
    if end <= start || end - start > MAX_RANGE {
        return Err((-32602, "invalid range".into()));
    }
    let mut rows = Vec::new();
    for index in start..end.min(TOTAL_ROWS) {
        rows.push(json!({"id":format!("record-{index}"),"name":format!("Record {index}")}));
    }
    Ok(json!({"total":TOTAL_ROWS,"rows":rows}))
}

/// The snapshot stores only a fixed fixture version; the page cache belongs to the real renderer, and the plugin holds no scroll state.
fn snapshot(params: &Value) -> RpcResult {
    let instance = string_param(params, "instance")?;
    if !instances()
        .lock()
        .map_err(|_| internal("instances lock unavailable"))?
        .contains(&instance)
    {
        return Err((-32004, "stale list instance".into()));
    }
    Ok(json!({"state_version":1,"state":{}}))
}

/// Close revokes the instance per the production protocol; repeated close returns stale instead of faking success.
fn close(params: &Value) -> RpcResult {
    let state = snapshot(params)?;
    let instance = string_param(params, "instance")?;
    instances()
        .lock()
        .map_err(|_| internal("instances lock unavailable"))?
        .remove(&instance);
    Ok(state)
}

fn instances() -> &'static Mutex<HashSet<String>> {
    INSTANCES.get_or_init(|| Mutex::new(HashSet::new()))
}