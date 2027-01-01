//! Local GPU probe shared with server resource monitoring, so no collection or archiving remains for the removed MCP diagnostics entry.
//!
//! @author kongweiguang

pub(crate) mod gpu;

#[cfg(test)]
#[path = "../tests/support/diagnostics_health.rs"]
mod gpu_tests;
