//! On-disk plugin layout, `state.toml` schema-3 store, 5-step startup convergence,
//! and read-only startup directory inspection.
//!
//! Co-located in `kerminal-storage` so `data_migration` and `kerminal-plugin-host` share a single
//! authoritative disk layout and store implementation without any cyclic crate dependency.
//!
//! @author kongweiguang

pub mod boot;
pub mod inspection;
pub mod layout;
pub mod store;
