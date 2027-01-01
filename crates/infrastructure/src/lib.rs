//! Remaining transport, file, operations, and command adapters (migrating out in Wave 3).
//!
//! @author kongweiguang

pub mod command_history;
pub mod commands;
pub mod connections;
mod diagnostics;
pub mod files;
pub mod local_pty;
pub mod operations;
pub mod platform;
pub mod plugins;
pub mod session_logs;
pub mod sessions;
pub mod shell_integration;

pub use kerminal_storage::{
    configuration, configuration_changes, configuration_sync, data_migration, encode_lower_hex,
    ensure_rustls_ring_provider, process_tree, storage, vault, workspace,
};
