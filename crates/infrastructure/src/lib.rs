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
pub mod session_logs;
pub mod sessions;
pub mod shell_integration;
pub mod vault;
pub mod workspace;

pub use kerminal_storage::{
    encode_lower_hex, ensure_rustls_ring_provider, process_tree, storage,
};
