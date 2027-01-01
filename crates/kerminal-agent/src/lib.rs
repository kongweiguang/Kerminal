//! Built-in Agent session orchestration, workspace persistence, and launcher probing.
//!
//! @author kongweiguang

mod launcher_availability;
mod store;
mod workspace_repository;

pub use launcher_availability::PathAgentLauncherInstallationProbe;
pub use workspace_repository::FileAgentWorkspaceRepository;
