//! Pure computation implementation of the `asset-url` subcommand: batch-validate asset URLs and
//! raw redirect Location values.
//!
//! Shares the same protocol-layer entry as the installer network boundary and can be called offline
//! by the marketplace registration side; this module performs no network requests, reads no
//! credentials, and does not echo the query or userinfo of rejected input in its output. Successful
//! entries carry parser fields for the registration side to reuse, avoiding the marketplace
//! approximating normalized URLs again with Python.
//!
//! @author kongweiguang

use std::io::{self, Read};

use serde::Deserialize;
use serde_json::json;

use kerminal_plugin_protocol::{AssetUrlRejection, validate_asset_url, validate_redirect_target};

/// Batch-validate JSON requests on stdin and output JSON results; invalid input fails the whole
/// run, leaving no partial success.
///
/// Request contract: `{"urls": ["https://...", ...]}`, or `{"base": "...", "locations": [...]}`
/// with a base for redirect Location checks; the two kinds of fields may appear in the same
/// request. An explicitly provided `base` is validated against the shared contract first whether
/// or not `locations` is present, avoiding silently ignoring a bad base.
/// Each entry returns `{"index", "ok"}`: failures include `error` with a fixed classification
/// message; successes include `normalized` (serialized URL, which may contain the caller's own
/// query and must not be treated as non-sensitive), `scheme` (parser lowercase scheme), `host`
/// (parser `host_str()` verbatim, IPv6 with brackets), `port` (`port_or_known_default()` effective
/// port integer, explicit or default). The parser rejects requests containing invalid entries with
/// a non-zero status, avoiding batch scripts mixing failures into success.
pub fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    // serde_json's unknown field / type errors echo the original field name; drop the error
    // details entirely here and keep only the fixed classification message, preventing a caller
    // from writing a credential-bearing URL as a JSON key and leaking it to stderr.
    let request: AssetUrlRequest =
        serde_json::from_str(&input).map_err(|_| "asset-url 请求 JSON 无效".to_string())?;

    // Validate the base uniformly before checking required fields: whenever base is explicitly
    // given, whether or not locations is present, a bad base must fail explicitly rather than being
    // masked by an earlier error such as "missing urls/locations".
    let base = match request.base.as_deref() {
        Some(base) => Some(
            validate_asset_url(base)
                .map_err(|reason| format!("base 不是合法资产地址（{}）", reason.describe()))?,
        ),
        None => None,
    };

    if request.urls.is_none() && request.locations.is_none() {
        return Err("asset-url 请求必须包含 urls 或 locations".into());
    }

    let mut results = Vec::new();
    let mut rejected = false;
    if let Some(urls) = &request.urls {
        for (index, value) in urls.iter().enumerate() {
            let outcome = classify(validate_asset_url(value), |u| {
                (
                    u.scheme().to_owned(),
                    u.host_str().map(str::to_owned),
                    u.port_or_known_default(),
                )
            });
            rejected |= outcome.is_err();
            results.push(entry(index, outcome)?);
        }
    }
    if let Some(locations) = &request.locations {
        let current = base.as_ref().ok_or("locations 检查必须提供 base")?;
        for (index, value) in locations.iter().enumerate() {
            let outcome = classify(validate_redirect_target(current, value), |u| {
                (
                    u.scheme().to_owned(),
                    u.host_str().map(str::to_owned),
                    u.port_or_known_default(),
                )
            });
            rejected |= outcome.is_err();
            results.push(entry(index, outcome)?);
        }
    }

    let payload = json!({ "results": results, "allAccepted": !rejected });
    println!("{payload}");
    if rejected {
        // A non-zero status lets batch callers clearly perceive rejected entries; stdout still keeps
        // per-entry results for diagnosis.
        return Err("asset-url 存在被拒绝的条目".into());
    }
    Ok(())
}

/// Parser field snapshot of a successful entry; all come from the same parsed object returned by
/// the protocol, with no second parse.
struct ParsedFields {
    normalized: String,
    scheme: String,
    host: Option<String>,
    port: Option<u16>,
}

/// Converge the validation product into stable fields; the closure extracts by concrete type at
/// the call site, so the CLI does not depend on the url crate directly, avoiding duplicating the
/// host's locked version in the manifest. Failures return only a fixed classification message
/// without echoing the input.
///
/// The `T: Display` bound supports the serialized output of `normalized`; the extraction closure
/// and serialization share the same parsed object reference, producing no second parse.
fn classify<T: std::fmt::Display>(
    result: Result<T, AssetUrlRejection>,
    extract: impl Fn(&T) -> (String, Option<String>, Option<u16>),
) -> Result<ParsedFields, &'static str> {
    match result {
        Ok(url) => {
            let (scheme, host, port) = extract(&url);
            Ok(ParsedFields {
                normalized: url.to_string(),
                scheme,
                host,
                port,
            })
        }
        Err(reason) => Err(reason.describe()),
    }
}

/// Assemble a single result; the error field appears only on failure, and success entries carry
/// the normalized URL and parser fields.
///
/// Does not receive the raw input: entry-level output never echoes a rejected URL, and the
/// rejection reason comes only from the fixed classification message.
/// Missing host and port cannot happen per contract (guaranteed by the validation entry), but it
/// still fails closed: let the whole command exit with a fixed message instead of fabricating
/// fields or unwrap.
fn entry(
    index: usize,
    outcome: Result<ParsedFields, &'static str>,
) -> Result<serde_json::Value, String> {
    match outcome {
        Ok(fields) => {
            let host = fields
                .host
                .ok_or_else(|| "asset-url 解析结果缺少主机".to_string())?;
            let port = fields
                .port
                .ok_or_else(|| "asset-url 解析结果缺少端口".to_string())?;
            Ok(json!({
                "index": index,
                "ok": true,
                "normalized": fields.normalized,
                "scheme": fields.scheme,
                "host": host,
                "port": port,
            }))
        }
        Err(reason) => Ok(json!({ "index": index, "ok": false, "error": reason })),
    }
}

/// Skeleton of the stdin request; unknown fields are rejected, avoiding callers mistaking
/// misspelled fields for effective ones.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AssetUrlRequest {
    #[serde(default)]
    base: Option<String>,
    #[serde(default)]
    urls: Option<Vec<String>>,
    #[serde(default)]
    locations: Option<Vec<String>>,
}
