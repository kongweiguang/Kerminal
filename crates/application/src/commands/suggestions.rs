//! Based on local history and user preferences, secure and relevant recommendations are generated.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use kerminal_domain::{
    commands::{
        BroadcastAnalysis, BroadcastRisk, CommandHistoryListRequest, CommandSuggestionActivation,
        CommandSuggestionCandidate, CommandSuggestionReplacementRange, CommandSuggestionRequest,
        CommandSuggestionResult, CommandSuggestionSensitivity, NormalizedCommandHistory,
        SnippetCatalogListRequest, SnippetCatalogOrigin, SuggestionPresentation,
        SuggestionProviderKind, SuggestionQueryMode, SuggestionSourceState, SuggestionSourceStatus,
    },
    identity::{HostId, PaneId, SessionId},
};
use tokio::{sync::mpsc, task::JoinSet};
use tokio_util::sync::CancellationToken;

use crate::plugins::PluginRegistry;

use super::{
    AppError, AppResult, CommandHistoryRepository, CommandSuggestionFeedbackRepository,
    CommandSuggestionProvider, SnippetRepository,
};

/// The weight of individual feedback scores can be adjusted as follows: positive feedback can increase by up to 0.50, while negative feedback can decrease by up to 0.25. This helps prevent outdated preferences from overriding more accurate prefix matching results.
const FEEDBACK_SCORE_STEP: f64 = 0.05;
const FEEDBACK_SCORE_MIN: i64 = -5;
const FEEDBACK_SCORE_MAX: i64 = 10;

/// Clip together various independent suggestion sources and perform unified verification, weighted sorting, deduplication, and clipping within the same request.
pub struct CompositeCommandSuggestionProvider {
    providers: Vec<Arc<dyn CommandSuggestionProvider>>,
    feedback: Option<Arc<dyn CommandSuggestionFeedbackRepository>>,
}

impl CompositeCommandSuggestionProvider {
    /// Check the uniqueness of the provider type, to prevent the same data being output twice by different adapters or causing conflicts in sorting.
    pub fn new(providers: Vec<Arc<dyn CommandSuggestionProvider>>) -> AppResult<Self> {
        let mut seen = HashSet::new();
        for provider in &providers {
            let supported = provider.supported_providers();
            if supported.is_empty() || supported.iter().any(|kind| !seen.insert(*kind)) {
                return Err(AppError::invalid(
                    "命令建议来源为空或由多个 adapter 重复注册",
                ));
            }
        }
        Ok(Self {
            providers,
            feedback: None,
        })
    }

    /// Inject feedback into the end-to-end system to adjust the ranking weights; in case of query failures, it should be handled by failing open, without blocking the display of suggestions at all.
    ///
    /// @author kongweiguang
    pub fn with_feedback(mut self, feedback: Arc<dyn CommandSuggestionFeedbackRepository>) -> Self {
        self.feedback = Some(feedback);
        self
    }

    /// Read the current target's candidate net feedback score within the bounded timeout; if cancel, failure, or timeout occurs, silently fall back to an empty mapping.
    ///
    /// @author kongweiguang
    async fn load_feedback_scores(
        &self,
        request: &CommandSuggestionRequest,
        cancellation: &CancellationToken,
    ) -> HashMap<String, i64> {
        let Some(feedback) = &self.feedback else {
            return HashMap::new();
        };
        let remote_host_id = request
            .remote_host_id
            .as_deref()
            .and_then(|raw| HostId::parse(raw).ok());
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => HashMap::new(),
            outcome = tokio::time::timeout(
                Duration::from_millis(200),
                feedback.candidate_scores(request.target, remote_host_id),
            ) => match outcome {
                Ok(Ok(scores)) => scores,
                Ok(Err(error)) => {
                    tracing::debug!(%error, "suggestion feedback score query failed; falling back to base ranking");
                    HashMap::new()
                }
                Err(_) => {
                    tracing::debug!(
                        "suggestion feedback score query timed out; falling back to base ranking"
                    );
                    HashMap::new()
                }
            },
        }
    }

    /// Each source runs independently and pushes the ready snapshot first. If there is a timeout, they will cancel each other and then wait for the resources to be reclaimed within a bounded time frame.
    async fn collect(
        &self,
        request: CommandSuggestionRequest,
        cancellation: CancellationToken,
        updates: Option<mpsc::Sender<CommandSuggestionResult>>,
    ) -> AppResult<CommandSuggestionResult> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("命令建议查询已取消"));
        }
        let operation = cancellation.child_token();
        let mut tasks = JoinSet::new();
        let mut task_sources = HashMap::new();
        let mut sources = Vec::new();
        for provider in &self.providers {
            for kind in provider.supported_providers() {
                if !provider_requested(&request, kind)
                    || !provider.supports_provider_target(kind, request.target)
                {
                    continue;
                }
                let mut source_request = request.clone();
                source_request.providers = Some(vec![kind]);
                let source_provider = Arc::clone(provider);
                let token = operation.clone();
                let handle = tasks
                    .spawn(async move { source_provider.suggest(source_request, token).await });
                task_sources.insert(handle.id(), kind);
                sources.push(SuggestionSourceStatus {
                    provider: kind,
                    state: SuggestionSourceState::Pending,
                });
            }
        }
        let feedback_scores = self.load_feedback_scores(&request, &cancellation).await;
        let mut candidates = Vec::new();
        let deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(deadline);
        let mut cancelled = false;
        while !tasks.is_empty() {
            let joined = tokio::select! {
                biased;
                _ = cancellation.cancelled() => { cancelled = true; break; }
                _ = &mut deadline => break,
                result = tasks.join_next_with_id() => result,
            };
            let Some(joined) = joined else { break };
            let (id, result) = match joined {
                Ok((id, result)) => (id, result),
                Err(error) => (
                    error.id(),
                    Err(AppError::infrastructure("命令建议来源任务异常终止")),
                ),
            };
            let Some(kind) = task_sources.remove(&id) else {
                continue;
            };
            if let Some(status) = sources.iter_mut().find(|status| status.provider == kind) {
                status.state = if result.is_ok() {
                    SuggestionSourceState::Ready
                } else {
                    SuggestionSourceState::Failed
                };
            }
            if let Ok(source_candidates) = result {
                candidates.extend(
                    source_candidates
                        .into_iter()
                        .filter(|item| item.provider == kind),
                );
            }
            if let Some(updates) = &updates {
                let mut snapshot = candidates.clone();
                apply_feedback_scores(&mut snapshot, &feedback_scores);
                filter_rank_and_deduplicate(&request, &mut snapshot);
                let _ = updates.try_send(CommandSuggestionResult {
                    candidates: snapshot,
                    sources: sources.clone(),
                });
            }
        }
        if !tasks.is_empty() {
            operation.cancel();
            let cleanup = async { while tasks.join_next().await.is_some() {} };
            if tokio::time::timeout(Duration::from_millis(4_500), cleanup)
                .await
                .is_err()
            {
                tasks.abort_all();
                let _ = tokio::time::timeout(Duration::from_millis(100), async {
                    while tasks.join_next().await.is_some() {}
                })
                .await;
            }
            for status in &mut sources {
                if status.state == SuggestionSourceState::Pending {
                    status.state = SuggestionSourceState::Failed;
                }
            }
        }
        if cancelled || cancellation.is_cancelled() {
            return Err(AppError::cancelled("命令建议查询已取消"));
        }
        apply_feedback_scores(&mut candidates, &feedback_scores);
        filter_rank_and_deduplicate(&request, &mut candidates);
        Ok(CommandSuggestionResult {
            candidates,
            sources,
        })
    }
}

#[async_trait]
impl CommandSuggestionProvider for CompositeCommandSuggestionProvider {
    /// The registered capabilities are returned in a deterministic order, which facilitates verification by the composition root as to which of the five types of providers are actually enabled.
    fn supported_providers(&self) -> Vec<SuggestionProviderKind> {
        self.providers
            .iter()
            .flat_map(|provider| provider.supported_providers())
            .collect()
    }

    /// The old caller still receives a single batch of candidates. If all sources fail, the errors will be retained as visible issues, rather than being disguised as empty results.
    async fn suggest(
        &self,
        request: CommandSuggestionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<CommandSuggestionCandidate>> {
        let result = self.collect(request, cancellation, None).await?;
        if !result.sources.is_empty()
            && result
                .sources
                .iter()
                .all(|source| source.state == SuggestionSourceState::Failed)
        {
            return Err(AppError::infrastructure("所有命令建议来源均不可用"));
        }
        Ok(result.candidates)
    }

    /// The incremental snapshot does not include detailed information about underlying errors. The caller can only get hints based on the source status to determine the nature of the failure.
    async fn suggest_with_progress(
        &self,
        request: CommandSuggestionRequest,
        cancellation: CancellationToken,
        updates: Option<mpsc::Sender<CommandSuggestionResult>>,
    ) -> AppResult<CommandSuggestionResult> {
        self.collect(request, cancellation, updates).await
    }
}

/// Only local storage that has been injected into the system is used to generate recommendations. No network requests, current tab information, or terminal processes are involved in this process.
pub struct HistoryCommandSuggestionProvider {
    history: Arc<dyn CommandHistoryRepository>,
    snippets: Arc<dyn SnippetRepository>,
}

impl HistoryCommandSuggestionProvider {
    /// By sharing the command history and storing processed results in a file-based repository, the UI can access the same data sources as the MCP queries.
    pub fn new(
        history: Arc<dyn CommandHistoryRepository>,
        snippets: Arc<dyn SnippetRepository>,
    ) -> Self {
        Self { history, snippets }
    }

    /// Compatible with combined root assembly chains. Commands are the core capability, always enabled.
    ///
    /// @author kongweiguang
    pub fn with_plugins(self, _plugins: Arc<PluginRegistry>) -> Self {
        self
    }
}

#[async_trait]
impl CommandSuggestionProvider for HistoryCommandSuggestionProvider {
    /// Combine the historical prefix with the explicit segment panel candidates. Both long queries and segment reads should respond to the same cancel token.
    fn supported_providers(&self) -> Vec<SuggestionProviderKind> {
        vec![
            SuggestionProviderKind::History,
            SuggestionProviderKind::Snippet,
        ]
    }

    /// Merge the historical prefixes with the candidates from the explicit segment panel, and filter out those sensitive or dangerous elements based on the selected strategy.
    async fn suggest(
        &self,
        request: CommandSuggestionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<CommandSuggestionCandidate>> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("命令建议查询已取消"));
        }
        let cursor = request.cursor.min(request.input.chars().count());
        let prefix = request.input.chars().take(cursor).collect::<String>();
        let mut candidates = Vec::new();
        if provider_requested(&request, SuggestionProviderKind::History)
            && !(request.mode == SuggestionQueryMode::Inline && prefix.trim().is_empty())
        {
            candidates.extend(
                self.history_candidates(&request, &prefix, cursor, &cancellation)
                    .await?,
            );
        }
        if provider_requested(&request, SuggestionProviderKind::Snippet) {
            candidates.extend(
                self.snippet_candidates(&request, &prefix, cursor, &cancellation)
                    .await?,
            );
        }
        candidates.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.display_text.cmp(&right.display_text))
        });
        candidates.truncate(request.limit.unwrap_or(20).clamp(1, 100));
        Ok(candidates)
    }
}

impl HistoryCommandSuggestionProvider {
    /// Local recall is based on the environment, while SSH recall is strictly based on the host. Session and directory information only affect sorting, without blocking the reuse of new sessions.
    async fn history_candidates(
        &self,
        request: &CommandSuggestionRequest,
        prefix: &str,
        cursor: usize,
        cancellation: &CancellationToken,
    ) -> AppResult<Vec<CommandSuggestionCandidate>> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("命令历史建议已取消"));
        }
        let session_id = parse_optional_id(request.session_id.as_deref(), SessionId::parse)?;
        let pane_id = parse_optional_id(request.pane_id.as_deref(), PaneId::parse)?;
        let remote_host_id = parse_optional_id(request.remote_host_id.as_deref(), HostId::parse)?;
        if request.target == kerminal_domain::commands::CommandHistoryTarget::Ssh
            && remote_host_id.is_none()
        {
            return Ok(Vec::new());
        }
        let reusable_target = matches!(
            request.target,
            kerminal_domain::commands::CommandHistoryTarget::Local
                | kerminal_domain::commands::CommandHistoryTarget::Ssh
        );
        let entries = self
            .history
            .list_prefix(
                CommandHistoryListRequest {
                    query: None,
                    source: None,
                    target: Some(request.target),
                    pane_id: if reusable_target { None } else { pane_id },
                    remote_host_id,
                    session_id: if reusable_target {
                        None
                    } else {
                        session_id.clone()
                    },
                    limit: Some(100),
                },
                prefix.to_owned(),
            )
            .await?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("命令历史建议已取消"));
        }
        let mut frequency = HashMap::<String, usize>::new();
        for entry in &entries {
            if let Ok(command) = NormalizedCommandHistory::new(&entry.command)
                && command.sensitive_skip_reason().is_none()
                && command.command.starts_with(prefix)
                && !command.command.chars().any(char::is_control)
            {
                *frequency.entry(command.command).or_default() += 1;
            }
        }
        let mut candidates = entries
            .into_iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let command = match NormalizedCommandHistory::new(&entry.command) {
                    Ok(command) if command.sensitive_skip_reason().is_none() => command.command,
                    _ => return None,
                };
                if !command.starts_with(prefix) || command.chars().any(char::is_control) {
                    return None;
                }
                let danger = BroadcastAnalysis::analyze(&command, Vec::new())
                    .risks
                    .contains(&BroadcastRisk::Destructive);
                let sensitivity = if danger {
                    CommandSuggestionSensitivity::Dangerous
                } else {
                    CommandSuggestionSensitivity::Normal
                };
                let allowed_presentations = CommandSuggestionCandidate::allowed_for(sensitivity);
                let required_presentation = match request.mode {
                    SuggestionQueryMode::Inline => SuggestionPresentation::Inline,
                    SuggestionQueryMode::Menu => SuggestionPresentation::Menu,
                };
                if !allowed_presentations.contains(&required_presentation) {
                    return None;
                }
                Some(CommandSuggestionCandidate {
                    id: format!("history:{}", entry.id),
                    provider: SuggestionProviderKind::History,
                    activation: CommandSuggestionActivation::Insert,
                    display_text: command.clone(),
                    replacement_text: command.clone(),
                    replacement_range: CommandSuggestionReplacementRange {
                        start: 0,
                        end: cursor,
                    },
                    suffix: command.chars().skip(cursor).collect(),
                    score: 0.5
                        + if request.cwd.is_some() && entry.cwd == request.cwd {
                            0.3
                        } else {
                            0.0
                        }
                        + if request.shell.is_some() && entry.shell == request.shell {
                            0.06
                        } else {
                            0.0
                        }
                        + if session_id.is_some() && entry.session_id == session_id {
                            0.03
                        } else {
                            0.0
                        }
                        + (frequency.get(&command).copied().unwrap_or_default().min(10) as f64
                            * 0.005)
                        + (0.05 / (index as f64 + 1.0)),
                    sensitivity,
                    description: Some("命令历史".to_owned()),
                    source_explanation: Some("来自当前目标的本地命令历史".to_owned()),
                    merged_source_explanations: Vec::new(),
                    source_id: Some(entry.id),
                    allowed_presentations,
                    accept_boundaries: Vec::new(),
                    context_key: request.context_key.clone(),
                })
            })
            .collect::<Vec<_>>();
        candidates.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.id.cmp(&right.id))
        });
        let mut seen = HashSet::new();
        candidates.retain(|candidate| seen.insert(candidate.replacement_text.clone()));
        Ok(candidates)
    }

    /// It is recommended to use this fragment only when the user explicitly enters the `::` prefix. This prevents template variables from being misinterpreted as actual executable commands.
    async fn snippet_candidates(
        &self,
        request: &CommandSuggestionRequest,
        prefix: &str,
        cursor: usize,
        cancellation: &CancellationToken,
    ) -> AppResult<Vec<CommandSuggestionCandidate>> {
        let Some(query) = prefix.strip_prefix("::") else {
            return Ok(Vec::new());
        };
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("命令片段建议已取消"));
        }
        let items = self
            .snippets
            .list(SnippetCatalogListRequest {
                query: (!query.is_empty()).then(|| query.to_owned()),
                origin: Some(SnippetCatalogOrigin::User),
                scope: None,
                limit: Some(50),
            })
            .await?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("命令片段建议已取消"));
        }
        Ok(items
            .into_iter()
            .filter(|item| item.title.to_lowercase().starts_with(&query.to_lowercase()))
            .map(|item| CommandSuggestionCandidate {
                id: format!("snippet:{}", item.id),
                provider: SuggestionProviderKind::Snippet,
                activation: CommandSuggestionActivation::OpenSnippetPanel,
                display_text: item.title,
                replacement_text: item.id.clone(),
                replacement_range: CommandSuggestionReplacementRange {
                    start: 0,
                    end: cursor,
                },
                suffix: String::new(),
                score: 0.75,
                sensitivity: if item.sensitive {
                    CommandSuggestionSensitivity::Sensitive
                } else {
                    CommandSuggestionSensitivity::Normal
                },
                description: Some(item.description),
                source_explanation: Some("打开用户片段面板并填写变量".to_owned()),
                merged_source_explanations: Vec::new(),
                source_id: Some(item.id),
                allowed_presentations: CommandSuggestionCandidate::allowed_for(if item.sensitive {
                    CommandSuggestionSensitivity::Sensitive
                } else {
                    CommandSuggestionSensitivity::Normal
                }),
                accept_boundaries: Vec::new(),
                context_key: request.context_key.clone(),
            })
            .filter(|candidate| {
                let required = match request.mode {
                    SuggestionQueryMode::Inline => SuggestionPresentation::Inline,
                    SuggestionQueryMode::Menu => SuggestionPresentation::Menu,
                };
                candidate.allowed_presentations.contains(&required)
            })
            .collect())
    }
}

/// Candidates are ranked based on their net feedback scores, with those who are accepted being placed at the top of the list, while those who are rejected are placed at the bottom. At the same time, the total number of candidates remains limited.
///
/// @author kongweiguang
fn apply_feedback_scores(
    candidates: &mut [CommandSuggestionCandidate],
    scores: &HashMap<String, i64>,
) {
    if scores.is_empty() {
        return;
    }
    for candidate in candidates {
        if !candidate.score.is_finite() {
            continue;
        }
        // SQLite stores fragment feedback in a masked format, using the `@snippet:<id>` key. This information needs to be matched separately from historical/command-line candidates.
        let net = if candidate.provider == SuggestionProviderKind::Snippet {
            let snippet_key = format!("@snippet:{}", candidate.replacement_text);
            scores
                .get(&snippet_key)
                .or_else(|| scores.get(&candidate.replacement_text))
                .copied()
        } else {
            scores.get(&candidate.replacement_text).copied()
        };
        if let Some(net) = net {
            let delta =
                net.clamp(FEEDBACK_SCORE_MIN, FEEDBACK_SCORE_MAX) as f64 * FEEDBACK_SCORE_STEP;
            candidate.score += delta;
        }
    }
}

/// Only those candidates that are currently enabled in the display mode, have valid ranges, and belong to this context will be retained. Duplicate entries will then be merged together during the sorting process.
/// @author kongweiguang
fn filter_rank_and_deduplicate(
    request: &CommandSuggestionRequest,
    candidates: &mut Vec<CommandSuggestionCandidate>,
) {
    let input_chars = request.input.chars().count();
    let wanted = match request.mode {
        SuggestionQueryMode::Inline => SuggestionPresentation::Inline,
        SuggestionQueryMode::Menu => SuggestionPresentation::Menu,
    };
    candidates.retain_mut(|candidate| {
        if !candidate.score.is_finite()
            || candidate.id.is_empty()
            || candidate.id.chars().count() > 256
            || candidate.replacement_text.chars().count() > 8_000
            || candidate.display_text.chars().count() > 8_000
            || candidate.replacement_range.start > candidate.replacement_range.end
            || candidate.replacement_range.end > input_chars
            || !candidate.allowed_presentations.contains(&wanted)
        {
            return false;
        }
        candidate.context_key = request.context_key.clone();
        candidate.accept_boundaries.retain(|boundary| {
            *boundary > 0 && *boundary <= candidate.replacement_text.chars().count()
        });
        true
    });
    candidates.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| provider_order(left.provider).cmp(&provider_order(right.provider)))
            .then_with(|| left.display_text.cmp(&right.display_text))
            .then_with(|| left.id.cmp(&right.id))
    });

    let mut deduplicated = Vec::<CommandSuggestionCandidate>::with_capacity(candidates.len());
    for candidate in candidates.drain(..) {
        let existing = deduplicated.iter_mut().find(|existing| {
            existing.activation == candidate.activation
                && existing.replacement_range == candidate.replacement_range
                && existing.replacement_text == candidate.replacement_text
        });
        if let Some(existing) = existing {
            if let Some(explanation) = candidate.source_explanation
                && !existing.merged_source_explanations.contains(&explanation)
            {
                existing.merged_source_explanations.push(explanation);
            }
        } else {
            deduplicated.push(candidate);
        }
    }
    deduplicated.truncate(request.limit.unwrap_or(20).clamp(1, 100));
    *candidates = deduplicated;
}

/// Use a fixed order for selecting products to avoid ties in the voting process. This ensures that the order in which providers register doesn’t affect the final results.
fn provider_order(provider: SuggestionProviderKind) -> u8 {
    match provider {
        SuggestionProviderKind::History => 0,
        SuggestionProviderKind::LocalPath | SuggestionProviderKind::RemotePath => 1,
        SuggestionProviderKind::LocalCommand | SuggestionProviderKind::RemoteCommand => 2,
        SuggestionProviderKind::Git => 3,
        SuggestionProviderKind::Spec => 4,
        SuggestionProviderKind::Snippet => 5,
    }
}

/// Provider filter absent means “all available local providers”; explicit empty means none.
fn provider_requested(
    request: &CommandSuggestionRequest,
    provider: SuggestionProviderKind,
) -> bool {
    request
        .providers
        .as_ref()
        .is_none_or(|providers| providers.contains(&provider))
}

/// Convert the external string ID into a typed identifier. Reject any corrupted contexts, without attempting to reassign them to other terminals.
fn parse_optional_id<T>(
    value: Option<&str>,
    parse: impl FnOnce(&str) -> Result<T, kerminal_domain::DomainError>,
) -> AppResult<Option<T>> {
    value.map(parse).transpose().map_err(Into::into)
}
