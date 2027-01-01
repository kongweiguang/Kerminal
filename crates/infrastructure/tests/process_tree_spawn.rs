//! It serves as the external integration testing interface for the “spawn adapter” in the managed process tree.
//!
//! Detailed regression and helper functions are stored under the `pending/support` directory, so that they can be explicitly executed for a single Cargo target.
//! @author kongweiguang

#[path = "pending/process_tree_spawn.rs"]
mod process_tree_spawn;
