//! Built-in Agent session orchestration, workspace persistence, and launcher probing.
//!
//! @author kongweiguang

mod history;
mod launch;
mod launcher_availability;
mod repository;
mod session_matching;
mod session_service;
mod store;
mod workspace_documents;
mod workspace_repository;

pub use launch::{
    AgentLaunchResolver, AgentLauncherInstallationProbe, ResolvedAgentLauncher,
    builtin_resume_argv, initial_provider_session, resolve_agent_launcher,
};
pub use launcher_availability::PathAgentLauncherInstallationProbe;
pub use repository::{
    AgentProviderSessionSnapshot, AgentProviderSessionStatus, AgentResumeCheckpoint,
    AgentResumeCheckpointPhase, AgentResumeCheckpointSnapshot, AgentWorkspaceDocument,
    AgentWorkspaceDocumentContent, AgentWorkspaceDocumentKind, AgentWorkspaceDocumentSnapshot,
    AgentWorkspaceRepository, AgentWorkspaceRevision, AgentWorkspaceSessionSnapshot,
    AgentWorkspaceWriteReceipt, CommitAgentResumeCheckpointRequest,
    PrepareAgentResumeCheckpointRequest,
};
pub use session_matching::find_reusable_agent_session;
pub use session_service::AgentSessionService;
pub use workspace_repository::FileAgentWorkspaceRepository;
