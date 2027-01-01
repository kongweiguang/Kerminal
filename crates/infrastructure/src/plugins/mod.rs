//! Compatibility re-exports to `kerminal-plugin-host` while `data_migration/plugins.rs` migrates in Wave 2.
//!
//! @author kongweiguang

pub use kerminal_plugin_host::{
    boot, browser, catalog, inspection, installer, layout, process, rpc, store, supervisor,
};
