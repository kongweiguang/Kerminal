//! Ephemeral redacted text previews and atomic, non-replayed command-block submission to Agent CLIs.
//!
//! @author kongweiguang

use kerminal_application::{
    AppError, AppResult,
    agents::{
        AgentResumeRecoveryStatus, AgentTextPreview, AgentTextSubmissionReceipt,
        SendAgentCommandRequest,
    },
    sessions::{
        AgentTerminalSubmissionRequest, MAX_AGENT_TERMINAL_SUBMISSION_BYTES, SessionFilter,
        logging::redact_terminal_text,
    },
};
use kerminal_domain::{
    agents::AgentSessionStatus,
    identity::AgentSessionId,
    sessions::{SessionLifecycle, SessionOwner},
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use super::{AgentSessionService, find_agent_terminal, truncate_utf8};

impl AgentSessionService {
    /// Generate a short-lifecycle masking text preview for the specified agent. Only verify the existence of the session, without parsing the target or writing to the workspace.
    ///
    /// @author kongweiguang
    pub async fn preview_text(
        &self,
        agent_session_id: AgentSessionId,
        text: String,
        max_bytes: usize,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTextPreview> {
        let _gate = self
            .acquire_operation(&cancellation, "Agent text preview was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent text preview was cancelled")?;
        let stored = self.read_session(agent_session_id, &cancellation).await?;
        if stored.session.status == AgentSessionStatus::Archived {
            return Err(AppError::conflict(
                "Archived Agent session cannot preview text",
            ));
        }
        self.ensure_request_active(&cancellation, "Agent text preview was cancelled")?;
        project_agent_text_preview(text, max_bytes)
    }

    /// First, read-back the unresolved issues within the Agent operation gate. Then, verify the running owner/generation, and finally submit a single Paste+Enter operation.
    ///
    /// @author kongweiguang
    pub async fn send_command_block_text(
        &self,
        request: SendAgentCommandRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentTextSubmissionReceipt> {
        let SendAgentCommandRequest {
            agent_session_id,
            terminal_session_id,
            expected_session_generation,
            text,
        } = request;
        let submission = AgentTerminalSubmissionRequest {
            session_id: terminal_session_id.clone(),
            agent_session_id: agent_session_id.clone(),
            expected_session_generation,
            text,
        };
        submission.validate()?;
        validate_agent_text_is_reviewed(&submission.text)?;

        let _gate = self
            .acquire_operation(&cancellation, "Agent text submission was cancelled")
            .await?;
        self.ensure_request_active(&cancellation, "Agent text submission was cancelled")?;
        let stored = self
            .read_session(agent_session_id.clone(), &cancellation)
            .await?;
        if stored.session.status != AgentSessionStatus::Active {
            return Err(AppError::conflict("Agent session is not active"));
        }

        let live = self.sessions.list(SessionFilter::default()).await?;
        let current_agent_terminal = find_agent_terminal(&live, &agent_session_id);
        if let Some(recovery) = self
            .resume_recovery_for_view(
                &stored.session,
                current_agent_terminal.as_ref(),
                &cancellation,
            )
            .await?
        {
            let context = match recovery.status {
                AgentResumeRecoveryStatus::Pending => {
                    "Agent resume metadata is pending confirmation; query the session before sending"
                }
                AgentResumeRecoveryStatus::Unknown => {
                    "Agent resume outcome is unknown; query the session before sending"
                }
            };
            return Err(AppError::outcome_unknown(context));
        }

        let terminal = live
            .iter()
            .find(|candidate| candidate.session_id == terminal_session_id)
            .ok_or_else(|| AppError::not_found("Agent CLI session not found"))?;
        if terminal.lifecycle != SessionLifecycle::Running
            || terminal.owner
                != (SessionOwner::Agent {
                    agent_session_id: agent_session_id.clone(),
                })
        {
            return Err(AppError::conflict(
                "Specified terminal is not the running CLI for this Agent",
            ));
        }

        let snapshot = self
            .sessions
            .command_block_snapshot(terminal_session_id.clone(), &cancellation)
            .await?;
        if snapshot.session_id != terminal_session_id
            || snapshot.session_generation != expected_session_generation
        {
            return Err(AppError::conflict(
                "Agent CLI session generation changed; refresh the preview before sending",
            ));
        }
        self.ensure_request_active(&cancellation, "Agent text submission was cancelled")?;

        // After entering the writer, do not select/drop Future; the adapter is responsible for distinguishing between canceled operations and unknown ACKs. The caller must not replay these operations.
        let receipt = self
            .sessions
            .write_agent_submission(submission, cancellation)
            .await?;
        Ok(AgentTextSubmissionReceipt {
            acknowledged_bytes: receipt.acknowledged_bytes,
        })
    }
}

/// It is necessary to restrict the visual text content to only include LF, TAB, and regular characters. This helps prevent terminal control sequences from being mixed into the confirmation text.
///
/// @author kongweiguang
pub(super) fn validate_agent_text_controls(text: &str) -> AppResult<()> {
    if text
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
    {
        return Err(AppError::invalid(
            "Agent text may contain only line feed and tab control characters",
        ));
    }
    Ok(())
}

/// The sender no longer needs to rewrite the text that the user confirms. If the central rules still detect any secret elements in the data, then it is required to display a masked preview of the data again.
///
/// @author kongweiguang
pub(super) fn validate_agent_text_is_reviewed(text: &str) -> AppResult<()> {
    let (_, redacted_again) = redact_terminal_text(text);
    if redacted_again {
        return Err(AppError::invalid(
            "Agent text changed during safety review; preview it again before sending",
        ));
    }
    Ok(())
}

/// Generate bounded previews using the central masking rules uniformly. First, reject control characters, then clip the text according to the UTF-8 boundaries. Never silently rewrite the confirmed text.
///
/// @author kongweiguang
pub(super) fn project_agent_text_preview(
    text: String,
    max_bytes: usize,
) -> AppResult<AgentTextPreview> {
    if max_bytes == 0 || max_bytes > MAX_AGENT_TERMINAL_SUBMISSION_BYTES {
        return Err(AppError::invalid(
            "Agent text preview limit must be between 1 and 32768",
        ));
    }
    validate_agent_text_controls(&text)?;
    let source = Zeroizing::new(text);
    let (safe, redacted) = redact_terminal_text(source.as_str());
    let (text, truncated) = truncate_utf8(safe.as_str(), max_bytes);
    Ok(AgentTextPreview {
        text,
        redacted,
        truncated,
    })
}
