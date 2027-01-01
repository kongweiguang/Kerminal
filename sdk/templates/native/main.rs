//! The official Rust SDK uniformly handles framing, handshake, heartbeat, concurrent requests,
//! cancellation, and exit.
//! @author kongweiguang

use std::io;

use kerminal_plugin_sdk::{Error, Router};
use serde_json::json;

/// The template keeps a static view with no external resources; business routes do not
/// reimplement the SDK's protocol and lifecycle.
///
/// Once a plugin is enabled it is fully trusted: the Sidecar runs with the current user's
/// privileges and has full file, network, and process capabilities; the manifest no longer gates
/// capabilities, and permissions only remain descriptive.
#[tokio::main]
async fn main() -> io::Result<()> {
    let id = option_env!("KERMINAL_PLUGIN_ID").unwrap_or("__PLUGIN_ID__");
    let version = option_env!("KERMINAL_PLUGIN_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
    let mut router = Router::new(id, version);
    router
        .method("view.open", |_, _, _| async { Ok(json!({"data": {}})) })
        .map_err(route_error)?;
    for method in ["view.snapshot", "view.close"] {
        router
            .method(method, |_, _, _| async {
                Ok(json!({"state_version": 1, "state": {}}))
            })
            .map_err(route_error)?;
    }
    router.run().await
}

/// Registration failure is a startup failure; keep the SDK message on stderr and never write
/// diagnostics into the stdout protocol stream.
fn route_error(error: Error) -> io::Error {
    io::Error::other(error.message)
}