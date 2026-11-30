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

/// 幂等安装进程级 rustls `ring` 加密后端，保证 `reqwest`（`rustls-no-provider`）在任何入口与测试中均可直接建立 TLS 连接。
///
/// @author kongweiguang
pub fn ensure_rustls_ring_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// 将任意摘要字节编码为小写十六进制字符串，统一替代 `sha2 0.10` 中移除的 `LowerHex` 实现。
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
