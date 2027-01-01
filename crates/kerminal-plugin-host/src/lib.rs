//! External plugin runtime supervision, boot convergence, catalog client, and package installer.
//!
//! @author kongweiguang

pub mod browser;
pub mod catalog;
pub mod installer;
pub mod process;
pub mod rpc;
pub mod supervisor;

pub use kerminal_storage::plugin_store::{boot, inspection, layout, store};
