//! Agent 会话恢复 checkpoint 元数据 DTO 与编解码，不持久化任何启动命令或文档正文。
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

/// checkpoint 文件只保留 attempt 身份与原始字节 revision，不复制 session/provider 启动数据。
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

/// 磁盘阶段只含两种可核对事实；Unknown 留在业务投影，不序列化为误导性的稳定状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AgentResumeCheckpointFilePhase {
    Prepared,
    Committed,
}

impl AgentResumeCheckpointFile {
    /// 仅把已经由 typed encoder 计算的 revision 写入 marker，禁止持久化任何恢复命令或正文。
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

    /// 把磁盘 schema 与固定路径会话归属校验后转换成无正文公开快照。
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

    /// 比较请求和同一 attempt 的 marker 内容，不能只凭随机 UUID 将不同意图当作幂等重试。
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

/// 把 Missing 与 SHA-256 revision 显式映射到可序列化字段，拒绝携带任意或格式错误值。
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

/// 从 checkpoint 的可选 hash 恢复 CAS 语义；任何非 SHA-256 内容都视为损坏状态。
///
/// @author kongweiguang
pub(super) fn checkpoint_revision(value: Option<&str>) -> AppResult<AgentWorkspaceRevision> {
    match value {
        None => Ok(AgentWorkspaceRevision::Missing),
        Some(hash) if valid_sha256(hash) => Ok(AgentWorkspaceRevision::Sha256(hash.to_owned())),
        Some(_) => Err(AppError::configuration_corrupt("Agent resume checkpoint")),
    }
}

/// 以稳定 JSON 编码极小 metadata marker；私有键只含 ID、阶段与已验证摘要。
///
/// @author kongweiguang
pub(super) fn encode_resume_checkpoint_file(
    file: &AgentResumeCheckpointFile,
) -> AppResult<Vec<u8>> {
    serde_json::to_vec(file).map_err(|error| {
        AppError::infrastructure_with_source("Agent resume checkpoint encoding failed", error)
    })
}

/// 验证固定 checkpoint schema、会话归属和所有哈希后生成与原字节绑定的 snapshot。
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

/// 只从固定 checkpoint 文件读取并解码，不把损坏或未来 schema 当作 absence。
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
