//! The Agent Workspace file adapter is responsible for generating business documents and managing their lifecycle. These tasks are handled within the application.
//!
//! @author kongweiguang

use std::{collections::HashSet, path::PathBuf};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    agents::{
        AgentProviderSessionSnapshot, AgentResumeCheckpointSnapshot, AgentWorkspaceDocument,
        AgentWorkspaceDocumentContent, AgentWorkspaceDocumentKind, AgentWorkspaceDocumentSnapshot,
        AgentWorkspaceRepository, AgentWorkspaceSessionSnapshot, AgentWorkspaceWriteReceipt,
        CommitAgentResumeCheckpointRequest, PrepareAgentResumeCheckpointRequest,
    },
};
use kerminal_domain::{agents::AgentProviderSession, identity::AgentSessionId};
use tokio_util::sync::CancellationToken;

use kerminal_storage::storage::StorageCoordinator;

use super::store::{
    AgentSessionStore, AgentWorkspaceFile, AgentWorkspaceFileKind, relative_document_path,
};

/// It is responsible only for managing session paths, security-related operations, and journal restoration. It does not store any information related to the agent’s operational status.
pub struct FileAgentWorkspaceRepository {
    store: AgentSessionStore,
}

impl FileAgentWorkspaceRepository {
    /// Retain a compatible construction entry point; use the coordinator with the workspace as the root for independent testing or non-combined root callers.
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            store: AgentSessionStore::new(workspace_root),
        }
    }

    /// Use a shared lock at the multiplexing root to prevent conflicts between operations such as writing to the agent journal, configuration files, and vaults. This ensures that these operations operate within their respective transaction boundaries.
    pub fn with_storage_coordinator(workspace_root: PathBuf, storage: StorageCoordinator) -> Self {
        Self {
            store: AgentSessionStore::with_storage_coordinator(workspace_root, storage),
        }
    }

    /// Map the "kind" attribute of the document to a relative path within the session root. Callers are not allowed to submit any paths that are not valid within this structure.
    fn document_path(
        &self,
        agent_session_id: &AgentSessionId,
        kind: AgentWorkspaceDocumentKind,
    ) -> AppResult<PathBuf> {
        let mut path = self.store.session_root(agent_session_id)?;
        for component in relative_document_path(kind) {
            path.push(component);
        }
        Ok(path)
    }
}

#[async_trait]
impl AgentWorkspaceRepository for FileAgentWorkspaceRepository {
    /// Return the snapshot of the stable path of the root configuration, which is used for subsequent recovery and display by the domain session records.
    fn workspace_root(&self) -> String {
        self.store.workspace_root().to_string_lossy().into_owned()
    }

    /// Create a exclusive new workspace; after completion, even if the token is canceled, the path will still be returned, allowing the application to handle the rollback process.
    async fn create_session_root(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<String> {
        ensure_not_cancelled(&cancellation)?;
        let root = self.store.create_session_root(&agent_session_id).await?;
        Ok(root.to_string_lossy().into_owned())
    }

    /// Only the exact ID created by this use case will be rolled back, while other sessions and user workspace contents will remain intact.
    async fn rollback_created_session_root(
        &self,
        agent_session_id: AgentSessionId,
    ) -> AppResult<()> {
        self.store
            .remove_created_session_root(&agent_session_id)
            .await
    }

    /// The session is read from a data object that has been explicitly validated using DTOs and domain-specific restoration mechanisms. Damaged or outdated sessions are not accepted.
    async fn read_session(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentWorkspaceSessionSnapshot> {
        ensure_not_cancelled(&cancellation)?;
        let (session, revision) = self.store.read_session(&agent_session_id).await?;
        ensure_not_cancelled(&cancellation)?;
        Ok(AgentWorkspaceSessionSnapshot { session, revision })
    }

    /// Enumerate persistent sessions and retain an explicit failure semantics for corrupted records in the store.
    async fn list_sessions(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<AgentWorkspaceSessionSnapshot>> {
        ensure_not_cancelled(&cancellation)?;
        let sessions = self
            .store
            .list_sessions()
            .await?
            .into_iter()
            .map(|(session, revision)| AgentWorkspaceSessionSnapshot { session, revision })
            .collect();
        ensure_not_cancelled(&cancellation)?;
        Ok(sessions)
    }

    /// Only ordinary files of the specified type are read. Symbolic links and paths that go beyond the configured root directory are rejected.
    async fn read_document(
        &self,
        agent_session_id: AgentSessionId,
        kind: AgentWorkspaceDocumentKind,
        cancellation: CancellationToken,
    ) -> AppResult<AgentWorkspaceDocumentSnapshot> {
        ensure_not_cancelled(&cancellation)?;
        let path = self.document_path(&agent_session_id, kind)?;
        let (contents, revision) = self
            .store
            .read_document(&agent_session_id, kind, path)
            .await?;
        ensure_not_cancelled(&cancellation)?;
        Ok(AgentWorkspaceDocumentSnapshot { contents, revision })
    }

    /// Returns the provider’s diagnostic status and CAS baseline after locking the file. Ensures that corrupted files are not misrepresented as missing.
    async fn read_provider_session(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentProviderSessionSnapshot> {
        ensure_not_cancelled(&cancellation)?;
        let snapshot = self.store.read_provider_session(&agent_session_id).await?;
        ensure_not_cancelled(&cancellation)?;
        Ok(snapshot)
    }

    /// The typed provider value is sent to the unified session journal. This prevents the dedicated port from using an alternative path to submit requests via CAS.
    ///
    /// @author kongweiguang
    async fn write_provider_session(
        &self,
        agent_session_id: AgentSessionId,
        provider_session: AgentProviderSession,
        expected_revision: kerminal_application::agents::AgentWorkspaceRevision,
        cancellation: CancellationToken,
    ) -> AppResult<AgentWorkspaceWriteReceipt> {
        ensure_not_cancelled(&cancellation)?;
        let contents = super::store::encode_agent_provider_document(&provider_session)?;
        let path = self.document_path(&agent_session_id, AgentWorkspaceDocumentKind::Provider)?;
        let receipts = self
            .store
            .write_files(
                agent_session_id,
                vec![AgentWorkspaceFile {
                    kind: AgentWorkspaceFileKind::Document(AgentWorkspaceDocumentKind::Provider),
                    path,
                    contents,
                    expected_revision,
                }],
            )
            .await?;
        receipts.into_iter().next().ok_or_else(|| {
            AppError::infrastructure("Agent provider session commit returned no receipt")
        })
    }

    /// The revision value obtained during reading is also sent to the journal store. After the writing process begins, any future changes are not discarded, ensuring that the true results remain intact.
    ///
    /// @author kongweiguang
    async fn write_documents(
        &self,
        agent_session_id: AgentSessionId,
        documents: Vec<AgentWorkspaceDocument>,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<AgentWorkspaceWriteReceipt>> {
        ensure_not_cancelled(&cancellation)?;
        let mut kinds = HashSet::with_capacity(documents.len());
        let mut files = Vec::with_capacity(documents.len());
        for document in documents {
            if !kinds.insert(document.kind) {
                return Err(AppError::invalid(
                    "Agent workspace transaction contains a duplicate document kind",
                ));
            }
            let contents = match (document.kind, document.content) {
                (
                    AgentWorkspaceDocumentKind::Session,
                    AgentWorkspaceDocumentContent::Session(session),
                ) => super::store::encode_agent_session_document(&session)?,
                (
                    AgentWorkspaceDocumentKind::Provider,
                    AgentWorkspaceDocumentContent::Provider(provider),
                ) => super::store::encode_agent_provider_document(&provider)?,
                (AgentWorkspaceDocumentKind::Session | AgentWorkspaceDocumentKind::Provider, _) => {
                    return Err(AppError::invalid(
                        "Agent metadata documents require typed session/provider content",
                    ));
                }
                (_, AgentWorkspaceDocumentContent::Text(contents)) => contents.into_bytes(),
                (_, _) => {
                    return Err(AppError::invalid(
                        "Text documents cannot contain typed session/provider content",
                    ));
                }
            };
            files.push(AgentWorkspaceFile {
                kind: AgentWorkspaceFileKind::Document(document.kind),
                path: self.document_path(&agent_session_id, document.kind)?,
                contents,
                expected_revision: document.expected_revision,
            });
        }
        self.store.write_files(agent_session_id, files).await
    }

    /// The managed storage mechanism persists the masking checkpoint before starting the CLI process, ensuring that the business system has a backup plan in case of failures.
    ///
    /// @author kongweiguang
    async fn prepare_resume_checkpoint(
        &self,
        request: PrepareAgentResumeCheckpointRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentResumeCheckpointSnapshot> {
        ensure_not_cancelled(&cancellation)?;
        self.store.prepare_resume_checkpoint(request).await
    }

    /// The original typed intentions should be written into the existing journal, along with any session/provider-related data. This prevents changes from being overwritten by third-party modifications during the reconstruction process.
    ///
    /// @author kongweiguang
    async fn commit_resume_checkpoint(
        &self,
        request: CommitAgentResumeCheckpointRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentResumeCheckpointSnapshot> {
        ensure_not_cancelled(&cancellation)?;
        self.store.commit_resume_checkpoint(request).await
    }

    /// Return the typed projection of the marker, along with its original revision. The damage status is indicated by errors in the storage system, rather than being indicated as “non-existent”.
    ///
    /// @author kongweiguang
    async fn read_resume_checkpoint(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<Option<AgentResumeCheckpointSnapshot>> {
        ensure_not_cancelled(&cancellation)?;
        let snapshot = self.store.read_resume_checkpoint(&agent_session_id).await?;
        ensure_not_cancelled(&cancellation)?;
        Ok(snapshot)
    }

    /// Only the exact attempt/revision provided by the caller is removed; the security check performed by the owner remains the responsibility of the application.
    ///
    /// @author kongweiguang
    async fn clear_resume_checkpoint(
        &self,
        agent_session_id: AgentSessionId,
        expected: AgentResumeCheckpointSnapshot,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        ensure_not_cancelled(&cancellation)?;
        self.store
            .clear_resume_checkpoint(&agent_session_id, expected)
            .await
    }
}

/// Cancel only during I/O boundary checks; after submission, it remains in the “future” state until the write transaction returns its true status.
fn ensure_not_cancelled(cancellation: &CancellationToken) -> AppResult<()> {
    if cancellation.is_cancelled() {
        Err(AppError::cancelled(
            "Agent workspace operation was cancelled",
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/support/agent_workspace_repository_unit.rs"]
mod tests;
