//! The agent submits a contract for single-generation, limited-text submissions to the specified PTY.
//!
//! @author kongweiguang

use std::fmt;

use kerminal_domain::identity::{AgentSessionId, SessionId};

use crate::{AppError, AppResult};

/// The text budget is shared between the one-time paste operation and the Enter key input. The UI allows for previewing the truncated version, but the submission side must not perform any silent clip operations.
///
/// @author kongweiguang
pub const MAX_AGENT_TERMINAL_SUBMISSION_BYTES: usize = 32 * 1024;

/// The agent can only submit text snapshots that have been confirmed by the user. Ultimately, the runtime still needs to perform atomic verification on the owner and generation parameters.
///
/// @author kongweiguang
#[derive(Clone, Eq, PartialEq)]
pub struct AgentTerminalSubmissionRequest {
    pub session_id: SessionId,
    pub agent_session_id: AgentSessionId,
    pub expected_session_generation: u64,
    /// The preview content confirmed by the user is retained with high accuracy. It will not be trimmed or rewritten silently during the writing process.
    pub text: String,
}

impl AgentTerminalSubmissionRequest {
    /// Submissions that contain no text, exceed the budget, or require additional terminal control actions will be rejected. Spaces and tabs should be kept as part of the visible text.
    ///
    /// @author kongweiguang
    pub fn validate(&self) -> AppResult<()> {
        if self.text.is_empty() {
            return Err(AppError::invalid("Agent 终端提交不能为空"));
        }
        if self.text.len() > MAX_AGENT_TERMINAL_SUBMISSION_BYTES {
            return Err(AppError::invalid("Agent 终端提交超过文本长度限制"));
        }
        if self
            .text
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
        {
            return Err(AppError::invalid("Agent 终端提交含不支持的控制字符"));
        }
        Ok(())
    }
}

impl fmt::Debug for AgentTerminalSubmissionRequest {
    /// The agent's text content may include user prompts or credentials. Only log observation capabilities are allowed; no text should be displayed.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentTerminalSubmissionRequest")
            .field("session_id", &self.session_id)
            .field("agent_session_id", &self.agent_session_id)
            .field(
                "expected_session_generation",
                &self.expected_session_generation,
            )
            .field("text_bytes", &self.text.len())
            .field("text", &"<redacted>")
            .finish()
    }
}
