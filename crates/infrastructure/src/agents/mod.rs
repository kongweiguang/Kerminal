//! File storage adaptation for Agent workspaces; lifecycle and session orchestration belong to application.
//!
//! @author kongweiguang

mod launcher_availability;
mod store;
mod workspace_repository;

pub use launcher_availability::PathAgentLauncherInstallationProbe;
pub use workspace_repository::FileAgentWorkspaceRepository;
