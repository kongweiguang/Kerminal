//! Candidate boundaries, scoring and text-escaping rules shared by the three remote sources.
//!
//! @author kongweiguang

use std::hash::{Hash, Hasher};

use kerminal_core::model::{
    commands::{
        CommandSuggestionActivation, CommandSuggestionCandidate, CommandSuggestionReplacementRange,
        CommandSuggestionRequest, CommandSuggestionSensitivity, SuggestionProviderKind,
    },
    files::RemotePath,
    identity::HostId,
};

use super::RemoteCommandSuggestionProvider;

/// Honor the caller's explicit provider selection; no filter means the current request allows all remote capabilities.
pub(super) fn requested(
    request: &CommandSuggestionRequest,
    provider: SuggestionProviderKind,
) -> bool {
    request
        .providers
        .as_ref()
        .is_none_or(|providers| providers.contains(&provider))
}

/// Uniformly bind request, source and replacement start; candidate display data must never change its session generation.
#[derive(Clone, Copy)]
pub(super) struct CandidateContext<'a> {
    pub(super) request: &'a CommandSuggestionRequest,
    pub(super) provider: SuggestionProviderKind,
    pub(super) token_start: usize,
}

/// When constructing candidates, separate request binding from display payload, ensuring the range always derives from the user's current token.
pub(super) fn candidate(
    context: CandidateContext<'_>,
    display_text: String,
    replacement_text: String,
    description: &'static str,
    score: f64,
    source_identity: &str,
) -> CommandSuggestionCandidate {
    let CandidateContext {
        request,
        provider,
        token_start,
    } = context;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    provider.hash(&mut hasher);
    request.remote_host_id.hash(&mut hasher);
    request.session_id.hash(&mut hasher);
    request.cwd.hash(&mut hasher);
    source_identity.hash(&mut hasher);
    replacement_text.hash(&mut hasher);
    let id = format!("remote:{:016x}", hasher.finish());
    CommandSuggestionCandidate {
        id: id.clone(),
        provider,
        activation: CommandSuggestionActivation::Insert,
        display_text,
        replacement_text,
        replacement_range: CommandSuggestionReplacementRange {
            start: token_start,
            end: request.cursor,
        },
        suffix: String::new(),
        score,
        sensitivity: CommandSuggestionSensitivity::Normal,
        description: Some(description.to_owned()),
        source_explanation: Some(match provider {
            SuggestionProviderKind::RemotePath => "来自当前 SSH 主机的一层目录项".to_owned(),
            SuggestionProviderKind::RemoteCommand => {
                "来自当前 SSH 主机的 PATH 和 shell 命令".to_owned()
            }
            SuggestionProviderKind::Git => "来自当前 SSH 主机的 Git 只读信息".to_owned(),
            _ => "来自远端建议来源".to_owned(),
        }),
        merged_source_explanations: Vec::new(),
        source_id: Some(id),
        allowed_presentations: CommandSuggestionCandidate::allowed_for(
            CommandSuggestionSensitivity::Normal,
        ),
        accept_boundaries: Vec::new(),
        context_key: request.context_key.clone(),
    }
}

/// Constrain Git cache keys to host and working directory, so other SSH hosts with the same path never reuse refs.
pub(super) fn command_cache_key_for_git(
    host_id: &HostId,
    request: &CommandSuggestionRequest,
) -> (String, String) {
    RemoteCommandSuggestionProvider::cwd_cache_key(host_id, request)
}

/// Rank exact short prefixes first, and directories slightly above plain path files.
pub(super) fn prefix_score(prefix: &str, candidate: &str, directory: bool) -> f64 {
    let suffix = candidate
        .chars()
        .count()
        .saturating_sub(prefix.chars().count());
    let length_score = 0.9 - (suffix.min(500) as f64 / 10_000.0);
    length_score + if directory { 0.025 } else { 0.0 }
}

/// Route SFTP paths through the domain normalizer instead of parsing by client OS separators.
pub(super) fn parse_remote_path(value: &str) -> Option<RemotePath> {
    RemotePath::parse(value).ok()
}
