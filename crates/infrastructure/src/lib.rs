//! Adapters for persistence, operating-system services, and remote transports.
//!
//! @author kongweiguang

pub mod agents;
pub mod command_history;
pub mod commands;
pub mod configuration;
pub mod configuration_changes;
pub mod configuration_sync;
pub mod connections;
pub mod data_migration;
mod diagnostics;
pub mod files;
pub mod local_pty;
pub mod operations;
pub mod platform;
pub mod plugins;
pub(crate) mod process_tree;
pub mod session_logs;
pub mod sessions;
pub mod shell_integration;
pub mod storage;
pub mod vault;
pub mod workspace;

/// Idempotently installs the process-wide rustls `ring` crypto provider so that `reqwest` (`rustls-no-provider`) can establish TLS connections from any entry point or test.
///
/// @author kongweiguang
pub fn ensure_rustls_ring_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Encodes arbitrary digest bytes as a lowercase hex string, uniformly replacing the `LowerHex` implementation removed in `sha2 0.10`.
///
/// @author kongweiguang
pub fn encode_lower_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}
