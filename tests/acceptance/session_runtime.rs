//! Collects terminal runtime acceptance data through the real SessionService and a local PTY.
//!
//! This example only uses an isolated temp directory and synthetic shell output; it starts no GPUI, reads no user config,
//! and PTY response and raw output throughput do not pose as UI frame latency.
//!
//! @author kongweiguang

#[path = "session_runtime/mod.rs"]
mod acceptance;

/// Starts the async runtime and hands the acceptance flow to the orchestration module.
#[tokio::main]
async fn main() {
    acceptance::run().await;
}
