//! Query and display contract for command suggestions.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use super::history::CommandHistoryTarget;

/// Source provider of a command suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SuggestionProviderKind {
    History,
    LocalPath,
    LocalCommand,
    RemotePath,
    RemoteCommand,
    Git,
    Spec,
    Snippet,
}

/// Independent status of each requested source, carrying no underlying error that may contain paths or input text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionSourceState {
    Pending,
    Ready,
    Failed,
}

/// Reports query progress per source, letting callers distinguish no results from a source failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestionSourceStatus {
    pub provider: SuggestionProviderKind,
    pub state: SuggestionSourceState,
}

/// Current aggregate snapshot of one query; later snapshots can keep filling in candidates or source status.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandSuggestionResult {
    pub candidates: Vec<CommandSuggestionCandidate>,
    pub sources: Vec<SuggestionSourceStatus>,
}

/// Action the UI needs to perform after accepting a suggestion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommandSuggestionActivation {
    #[default]
    Insert,
    OpenSnippetPanel,
}

/// Candidate sensitivity determines which display locations it may enter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommandSuggestionSensitivity {
    #[default]
    Normal,
    Sensitive,
    Dangerous,
}

/// The UI may use normal candidates inline or in a menu; dangerous candidates may only appear in the menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SuggestionPresentation {
    Inline,
    Menu,
}

/// The suggestion replacement range is expressed as Unicode scalar offsets, avoiding offset drift in CJK text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandSuggestionReplacementRange {
    pub start: usize,
    pub end: usize,
}

/// A displayable command suggestion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandSuggestionCandidate {
    pub id: String,
    pub provider: SuggestionProviderKind,
    pub activation: CommandSuggestionActivation,
    pub display_text: String,
    pub replacement_text: String,
    pub replacement_range: CommandSuggestionReplacementRange,
    pub suffix: String,
    pub score: f64,
    pub sensitivity: CommandSuggestionSensitivity,
    pub description: Option<String>,
    pub source_explanation: Option<String>,
    pub merged_source_explanations: Vec<String>,
    pub source_id: Option<String>,
    pub allowed_presentations: Vec<SuggestionPresentation>,
    pub accept_boundaries: Vec<usize>,
    pub context_key: Option<String>,
}

impl CommandSuggestionCandidate {
    /// Prevents sensitive candidates from being shown; dangerous commands may only appear in a menu the user explicitly opens.
    pub fn allowed_for(sensitivity: CommandSuggestionSensitivity) -> Vec<SuggestionPresentation> {
        match sensitivity {
            CommandSuggestionSensitivity::Normal => {
                vec![SuggestionPresentation::Inline, SuggestionPresentation::Menu]
            }
            CommandSuggestionSensitivity::Sensitive => Vec::new(),
            CommandSuggestionSensitivity::Dangerous => vec![SuggestionPresentation::Menu],
        }
    }
}

/// Query mode distinguishes low-disturbance inline from an active menu.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SuggestionQueryMode {
    #[default]
    Inline,
    Menu,
}

/// Suggestion query context; the context key is only used to correlate cached/expired responses, not as an authorization basis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandSuggestionRequest {
    pub input: String,
    pub cursor: usize,
    pub target: CommandHistoryTarget,
    pub session_id: Option<String>,
    pub pane_id: Option<String>,
    pub profile_id: Option<String>,
    pub remote_host_id: Option<String>,
    pub cwd: Option<String>,
    pub shell: Option<String>,
    pub providers: Option<Vec<SuggestionProviderKind>>,
    pub limit: Option<usize>,
    pub mode: SuggestionQueryMode,
    pub generation: Option<u64>,
    pub context_key: Option<String>,
}

/// User feedback serves as a local ranking signal, not storing secrets or credentials beyond the full command context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommandSuggestionFeedbackAction {
    Accepted,
    Dismissed,
}

/// User feedback write request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandSuggestionFeedbackRequest {
    pub action: CommandSuggestionFeedbackAction,
    pub provider: SuggestionProviderKind,
    pub replacement_text: String,
    pub input: String,
    pub target: CommandHistoryTarget,
    pub source_id: Option<String>,
    pub session_id: Option<String>,
    pub pane_id: Option<String>,
    pub profile_id: Option<String>,
    pub remote_host_id: Option<String>,
    pub cwd: Option<String>,
    pub shell: Option<String>,
}
