//! Minimal JSON-RPC handling for the P0.4 fixture process, independent of graphics or plugin runtime.
//!
//! @author kongweiguang

use serde_json::{Value, json};

const ROW_COUNT: usize = 100_000;
const MAX_PAGE_ROWS: usize = 512;

/// Strictly limit methods and half-open ranges so bad requests cannot masquerade as valid large-collection pages.
pub fn handle(request: &Value) -> Result<Value, &'static str> {
    if request["jsonrpc"] != "2.0" || request["method"] != "view.fetch" {
        return Err("unsupported JSON-RPC request");
    }
    let id = request["id"].as_u64().ok_or("invalid request id")?;
    let parameters = &request["params"];
    if parameters["view"] != "native-probe"
        || parameters["instance"] != "native-probe-instance"
        || parameters["node"] != "rows"
    {
        return Err("invalid view identity");
    }
    let range = parameters["range"].as_array().ok_or("invalid range")?;
    if range.len() != 2 {
        return Err("invalid range");
    }
    let start = usize::try_from(range[0].as_u64().ok_or("invalid range start")?)
        .map_err(|_| "invalid range start")?;
    let end = usize::try_from(range[1].as_u64().ok_or("invalid range end")?)
        .map_err(|_| "invalid range end")?;
    if start >= end || end > ROW_COUNT || end - start > MAX_PAGE_ROWS {
        return Err("range outside bounded collection");
    }
    let rows = (start..end)
        .map(|index| {
            json!({
                "index": index,
                "title": format!("Item {index:06}"),
                "subtitle": format!("/probe/record/{index:06}"),
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {"range": [start, end], "rows": rows},
    }))
}
