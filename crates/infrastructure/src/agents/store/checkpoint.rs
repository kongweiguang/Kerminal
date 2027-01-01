//! The metadata DTO of the agent session recovery checkpoint is related to the codec, but no startup commands or document text are persisted.
//!
//! @author kongweiguang

use std::path::Path;

use kerminal_application::{
    AppError, AppResult,
    agents::{
        AgentResumeCheckpoint, AgentResumeCheckpointPhase, AgentResumeCheckpointSnapshot,
        AgentWorkspaceRevision,
    },
};
use kerminal_domain::identity::{AgentSessionId, SessionId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    RESUME_CHECKPOINT_FILE, RESUME_CHECKPOINT_SCHEMA_VERSION,
    fs_helpers::{read_optional_file, revision_for_bytes, valid_sha256},
};

/// The checkpoint file only retains the identity of the “attempt” and the original byte revisions. It does not copy the session/provider initialization data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct AgentResumeCheckpointFile {
    pub(super) schema_version: u32,
    pub(super) agent_session_id: AgentSessionId,
    pub(super) attempt_id: Uuid,
    pub(super) terminal_session_id: SessionId,
    pub(super) base_session_revision: Option<String>,
    pub(super) base_provider_revision: Option<String>,
    pub(super) intended_session_revision: String,
    pub(super) intended_provider_revision: String,
    pub(super) phase: AgentResumeCheckpointFilePhase,
}

/// The disk phase involves only two verifiable facts: “Unknown” remains in the business projection, and does not become a stable state that could lead to misleading conclusions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AgentResumeCheckpointFilePhase {
    Prepared,
    Committed,
}

impl AgentResumeCheckpointFile {
    /// Only the revisions that have been calculated by the typed encoder are written to the markers. Any persistent storage of recovery commands or actual text is prohibited.
    ///
    /// @author kongweiguang
    pub(super) fn from_checkpoint(
        agent_session_id: &AgentSessionId,
        checkpoint: AgentResumeCheckpoint,
    ) -> AppResult<Self> {
        Ok(Self {
            schema_version: RESUME_CHECKPOINT_SCHEMA_VERSION,
            agent_session_id: agent_session_id.clone(),
            attempt_id: checkpoint.attempt_id,
            terminal_session_id: checkpoint.terminal_session_id,
            base_session_revision: checkpoint_revision_hash(
                &checkpoint.base_session_revision,
                true,
            )?,
            base_provider_revision: checkpoint_revision_hash(
                &checkpoint.base_provider_revision,
                true,
            )?,
            intended_session_revision: checkpoint_revision_hash(
                &checkpoint.intended_session_revision,
                false,
            )?
            .ok_or_else(|| AppError::invalid("Agent resume session intent is missing"))?,
            intended_provider_revision: checkpoint_revision_hash(
                &checkpoint.intended_provider_revision,
                false,
            )?
            .ok_or_else(|| AppError::invalid("Agent resume provider intent is missing"))?,
            phase: match checkpoint.phase {
                AgentResumeCheckpointPhase::Prepared => AgentResumeCheckpointFilePhase::Prepared,
                AgentResumeCheckpointPhase::Committed => AgentResumeCheckpointFilePhase::Committed,
            },
        })
    }

    /// After verifying the ownership of the disk schema and fixed-path sessions, it is converted into a snapshot that can be publicly accessed without any text content.
    ///
    /// @author kongweiguang
    pub(super) fn to_checkpoint(
        &self,
        agent_session_id: &AgentSessionId,
    ) -> AppResult<AgentResumeCheckpoint> {
        if self.schema_version != RESUME_CHECKPOINT_SCHEMA_VERSION
            || self.agent_session_id != *agent_session_id
            || !valid_sha256(&self.intended_session_revision)
            || !valid_sha256(&self.intended_provider_revision)
        {
            return Err(AppError::configuration_corrupt("Agent resume checkpoint"));
        }
        Ok(AgentResumeCheckpoint {
            attempt_id: self.attempt_id,
            terminal_session_id: self.terminal_session_id.clone(),
            base_session_revision: checkpoint_revision(self.base_session_revision.as_deref())?,
            base_provider_revision: checkpoint_revision(self.base_provider_revision.as_deref())?,
            intended_session_revision: AgentWorkspaceRevision::Sha256(
                self.intended_session_revision.clone(),
            ),
            intended_provider_revision: AgentWorkspaceRevision::Sha256(
                self.intended_provider_revision.clone(),
            ),
            phase: match self.phase {
                AgentResumeCheckpointFilePhase::Prepared => AgentResumeCheckpointPhase::Prepared,
                AgentResumeCheckpointFilePhase::Committed => AgentResumeCheckpointPhase::Committed,
            },
        })
    }

    /// It is necessary to compare the content of the request with the marker of the same attempt. Different intentions cannot be treated as idempotent retries based solely on a random UUID.
    ///
    /// @author kongweiguang
    pub(super) fn matches_snapshot(&self, snapshot: &AgentResumeCheckpointSnapshot) -> bool {
        self.attempt_id == snapshot.checkpoint.attempt_id
            && self.terminal_session_id == snapshot.checkpoint.terminal_session_id
            && checkpoint_revision_hash(&snapshot.checkpoint.base_session_revision, true).ok()
                == Some(self.base_session_revision.clone())
            && checkpoint_revision_hash(&snapshot.checkpoint.base_provider_revision, true).ok()
                == Some(self.base_provider_revision.clone())
            && checkpoint_revision_hash(&snapshot.checkpoint.intended_session_revision, false).ok()
                == Some(Some(self.intended_session_revision.clone()))
            && checkpoint_revision_hash(&snapshot.checkpoint.intended_provider_revision, false).ok()
                == Some(Some(self.intended_provider_revision.clone()))
            && matches!(
                (self.phase, snapshot.checkpoint.phase),
                (
                    AgentResumeCheckpointFilePhase::Prepared,
                    AgentResumeCheckpointPhase::Prepared
                ) | (
                    AgentResumeCheckpointFilePhase::Committed,
                    AgentResumeCheckpointPhase::Committed
                )
            )
    }
}

/// Explicitly map the "Missing" field to serializable fields. Values that are not valid or have incorrect formats will be rejected.
///
/// @author kongweiguang
fn checkpoint_revision_hash(
    revision: &AgentWorkspaceRevision,
    allow_missing: bool,
) -> AppResult<Option<String>> {
    match revision {
        AgentWorkspaceRevision::Missing if allow_missing => Ok(None),
        AgentWorkspaceRevision::Sha256(hash) if valid_sha256(hash) => Ok(Some(hash.clone())),
        _ => Err(AppError::invalid(
            "Agent resume checkpoint revision is invalid",
        )),
    }
}

/// Restoration of CAS semantics using the optional hash from the checkpoint; any content that does not follow SHA-256 algorithm standards is considered to be corrupted.
///
/// @author kongweiguang
pub(super) fn checkpoint_revision(value: Option<&str>) -> AppResult<AgentWorkspaceRevision> {
    match value {
        None => Ok(AgentWorkspaceRevision::Missing),
        Some(hash) if valid_sha256(hash) => Ok(AgentWorkspaceRevision::Sha256(hash.to_owned())),
        Some(_) => Err(AppError::configuration_corrupt("Agent resume checkpoint")),
    }
}

/// Stabilize the JSON encoding of the minimal metadata markers. The private keys contain only the ID, stage information, and verified digest.
///
/// @author kongweiguang
pub(super) fn encode_resume_checkpoint_file(
    file: &AgentResumeCheckpointFile,
) -> AppResult<Vec<u8>> {
    serde_json::to_vec(file).map_err(|error| {
        AppError::infrastructure_with_source("Agent resume checkpoint encoding failed", error)
    })
}

/// Verify the fixed checkpoint schema, the session ownership, and all hashes, then generate a snapshot that is bound to the original bytes.
///
/// @author kongweiguang
pub(super) fn decode_resume_checkpoint_snapshot(
    bytes: &[u8],
    agent_session_id: &AgentSessionId,
) -> AppResult<AgentResumeCheckpointSnapshot> {
    let file = serde_json::from_slice::<AgentResumeCheckpointFile>(bytes).map_err(|error| {
        AppError::configuration_corrupt("Agent resume checkpoint").with_source(error)
    })?;
    let checkpoint = file.to_checkpoint(agent_session_id)?;
    Ok(AgentResumeCheckpointSnapshot {
        checkpoint,
        revision: revision_for_bytes(bytes),
    })
}

/// Only the data from the fixed checkpoint files is read and decoded. Damaged or outdated data is not considered valid.
///
/// @author kongweiguang
pub(super) fn read_resume_checkpoint_snapshot(
    root: &Path,
    session_root: &Path,
    agent_session_id: &AgentSessionId,
) -> AppResult<Option<AgentResumeCheckpointSnapshot>> {
    let path = session_root.join(RESUME_CHECKPOINT_FILE);
    read_optional_file(root, session_root, &path)?
        .map(|bytes| decode_resume_checkpoint_snapshot(&bytes, agent_session_id))
        .transpose()
}
