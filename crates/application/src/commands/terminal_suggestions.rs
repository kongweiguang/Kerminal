//! Enter the context information in a trusted terminal to query inline content and menu recommendations.
//!
//! @author kongweiguang

use std::time::Duration;

use kerminal_domain::{
    commands::{
        CommandSuggestionActivation, CommandSuggestionCandidate, CommandSuggestionRequest,
        NormalizedCommandHistory, SuggestionProviderKind, SuggestionQueryMode,
        SuggestionSourceState, SuggestionSourceStatus,
    },
    preferences::ConfigurationMode,
    sessions::{SessionLifecycle, SessionOwner, SessionTarget},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    AppError, AppResult,
    preferences::{
        TerminalCommandSuggestionPresentation, TerminalCommandSuggestionRemoteRefresh,
        TerminalInlineSuggestionSettings,
    },
    sessions::{
        SHELL_EDITING_MAX_INPUT_CHARACTERS, SHELL_EDITING_MAX_SUFFIX_BYTES, ShellEditingShell,
        ShellEditingSnapshot, TerminalCommandAvailability, TerminalCommandContextVersion,
        UiSessionBinding,
    },
};

use super::{CommandsService, execution};

/// Query the binding session's owner, prompt, and generation. If the generation does not match, no candidates should be displayed as a result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalSuggestionQuery {
    pub binding: UiSessionBinding,
    pub expected_context: TerminalCommandContextVersion,
    pub request_generation: u64,
    pub input: String,
    /// The cursor position uses Unicode scalar indices, thereby avoiding any UTF-8 byte offsets that may result from Chinese characters or mixed input.
    pub cursor: usize,
    pub mode: SuggestionQueryMode,
}

/// The query results are bound to the complete session/prompt/input version and cannot be reused across tabs or after reconnection.
#[derive(Clone, Debug, PartialEq)]
pub struct TerminalSuggestionBatch {
    pub binding: UiSessionBinding,
    pub expected_context: TerminalCommandContextVersion,
    pub request_generation: u64,
    pub candidates: Vec<CommandSuggestionCandidate>,
}

/// The incremental or final result of a trusted snapshot editing operation; the source status does not include any underlying errors.
#[derive(Clone, Debug, PartialEq)]
pub struct TerminalSuggestionProgress {
    pub batch: TerminalSuggestionBatch,
    pub snapshot_revision: u64,
    pub sources: Vec<SuggestionSourceStatus>,
}

/// The bounded progress exit hides the channel type during runtime. The interface does not require reliance on Tokio or additional executors.
#[derive(Clone)]
pub struct TerminalSuggestionProgressPublisher(mpsc::Sender<TerminalSuggestionProgress>);

/// Subscribers only consume the incremental data currently queried; the final result is still provided by the original use case receipt. Channel congestion will not cause the completion state to be lost.
pub struct TerminalSuggestionProgressSubscription(mpsc::Receiver<TerminalSuggestionProgress>);

impl TerminalSuggestionProgressPublisher {
    /// Fixed the backlog in the slow interface due to limited small-capacity limits. Data submission now occurs without waiting for the main thread to complete, thereby avoiding reverse blocking of queries.
    pub fn channel() -> (Self, TerminalSuggestionProgressSubscription) {
        let (sender, receiver) = mpsc::channel(8);
        (
            Self(sender),
            TerminalSuggestionProgressSubscription(receiver),
        )
    }

    /// The intermediate frames can be completely covered by the subsequent projections. The final state is returned by the use cases. Discarding congested frames does not result in false success or failure.
    fn try_publish(&self, progress: TerminalSuggestionProgress) {
        let _ = self.0.try_send(progress);
    }
}

impl TerminalSuggestionProgressSubscription {
    /// Wait for the next frame related to this query. The process will end once all publishers have exited, without creating a separate runtime environment.
    pub async fn recv(&mut self) -> Option<TerminalSuggestionProgress> {
        self.0.recv().await
    }
}

impl CommandsService {
    /// The old entry no longer impersonates the real-time directory as the startup directory; new interfaces should use entries with Shell snapshots.
    pub async fn terminal_suggestions(
        &self,
        query: TerminalSuggestionQuery,
        request_cancellation: CancellationToken,
        task_cancellation: CancellationToken,
    ) -> AppResult<TerminalSuggestionBatch> {
        let result = self
            .terminal_suggestions_internal(
                query,
                None,
                request_cancellation,
                task_cancellation,
                None,
            )
            .await?;
        if !result.sources.is_empty()
            && result
                .sources
                .iter()
                .all(|source| source.state == SuggestionSourceState::Failed)
        {
            return Err(AppError::infrastructure("所有终端建议来源均不可用"));
        }
        Ok(result.batch)
    }

    /// Bind the real Shell buffer, real-time directory, and generation; use the same snapshot version for incremental results and final results.
    pub async fn terminal_suggestions_from_snapshot(
        &self,
        snapshot: ShellEditingSnapshot,
        request_generation: u64,
        mode: SuggestionQueryMode,
        request_cancellation: CancellationToken,
        task_cancellation: CancellationToken,
        updates: Option<TerminalSuggestionProgressPublisher>,
    ) -> AppResult<TerminalSuggestionProgress> {
        let query = TerminalSuggestionQuery {
            binding: snapshot.binding.clone(),
            expected_context: snapshot.context,
            request_generation,
            input: snapshot.input.clone(),
            cursor: snapshot.cursor,
            mode,
        };
        self.terminal_suggestions_internal(
            query,
            Some(snapshot),
            request_cancellation,
            task_cancellation,
            updates,
        )
        .await
    }

    /// Cancel the newly added entries and the exits of applications, and give a limited time to complete the cancellation and resource reclaiming.
    async fn terminal_suggestions_internal(
        &self,
        query: TerminalSuggestionQuery,
        snapshot: Option<ShellEditingSnapshot>,
        request_cancellation: CancellationToken,
        task_cancellation: CancellationToken,
        updates: Option<TerminalSuggestionProgressPublisher>,
    ) -> AppResult<TerminalSuggestionProgress> {
        let provider_cancellation = CancellationToken::new();
        let query_future = self.query_terminal_suggestions(
            query,
            snapshot,
            provider_cancellation.clone(),
            updates,
        );
        tokio::pin!(query_future);
        tokio::select! {
            biased;
            _ = request_cancellation.cancelled() => {
                provider_cancellation.cancel();
                let _ = tokio::time::timeout(Duration::from_millis(4_750), &mut query_future).await;
                Err(AppError::cancelled("终端建议查询已过期"))
            }
            _ = task_cancellation.cancelled() => {
                provider_cancellation.cancel();
                let _ = tokio::time::timeout(Duration::from_millis(4_750), &mut query_future).await;
                Err(AppError::cancelled("终端建议任务已停止"))
            }
            result = &mut query_future => result,
        }
    }

    /// Use the latest UI settings for previewing the results. Ensure that both the UI owner and trusted contexts are verified before and after processing the request. Any failed requests will result in an empty candidate being returned.
    async fn query_terminal_suggestions(
        &self,
        query: TerminalSuggestionQuery,
        snapshot: Option<ShellEditingSnapshot>,
        cancellation: CancellationToken,
        updates: Option<TerminalSuggestionProgressPublisher>,
    ) -> AppResult<TerminalSuggestionProgress> {
        validate_query(&query)?;
        let revision = snapshot.as_ref().map_or(0, |snapshot| snapshot.revision);
        let empty = || TerminalSuggestionProgress {
            batch: TerminalSuggestionBatch {
                binding: query.binding.clone(),
                expected_context: query.expected_context,
                request_generation: query.request_generation,
                candidates: Vec::new(),
            },
            snapshot_revision: revision,
            sources: Vec::new(),
        };
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端建议查询已取消"));
        }
        if !query.input.is_empty() && is_sensitive_input(&query.input) {
            return Ok(empty());
        }
        if snapshot
            .as_ref()
            .is_some_and(|snapshot| !snapshot.cursor_at_end())
        {
            return Ok(empty());
        }

        let preferences = self
            .preferences
            .as_ref()
            .ok_or_else(|| AppError::capability_not_supported("终端建议未装配设置读取端口"))?;
        let settings = match self.suggestion_settings_preview.current() {
            Some(settings) => settings,
            None => {
                preferences
                    .load_settings()
                    .await?
                    .settings
                    .terminal
                    .inline_suggestion
            }
        };
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端建议查询已取消"));
        }
        if !settings.enabled || !presentation_enabled(settings.presentation, query.mode) {
            return Ok(empty());
        }
        if !matches!(&query.binding.owner, SessionOwner::Ui { .. }) {
            return Ok(empty());
        }

        let session = match self.session_info(query.binding.session_id.clone()).await {
            Ok(session) => session,
            Err(error) if error.public_code() == crate::PublicErrorCode::NotFound => {
                return Ok(empty());
            }
            Err(error) => return Err(error),
        };
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端建议查询已取消"));
        }
        if session.lifecycle != SessionLifecycle::Running || session.owner != query.binding.owner {
            return Ok(empty());
        }
        let runtime = self
            .sessions
            .terminal_command_context(query.binding.session_id.clone())
            .await?;
        if !context_matches(&query, &runtime) {
            return Ok(empty());
        }

        let runtime_available = preferences.recovery_state().mode == ConfigurationMode::ReadWrite;
        let providers = selected_providers(
            &settings,
            query.mode,
            &query.input,
            matches!(&session.target, SessionTarget::Local(_)),
            matches!(&session.target, SessionTarget::Ssh(_)),
            runtime_available,
        );
        if providers.is_empty() {
            return Ok(empty());
        }
        let context_key = format!(
            "{}:{}:{}:{}:{}",
            query.binding.session_id.as_str(),
            query.expected_context.session_generation,
            query.expected_context.prompt_epoch,
            query.expected_context.input_generation,
            query.request_generation
        );
        let request = CommandSuggestionRequest {
            input: query.input.clone(),
            cursor: query.cursor,
            target: execution::history_target(&session.target),
            session_id: Some(query.binding.session_id.as_str().to_owned()),
            pane_id: execution::owner_pane(&session.owner).map(|id| id.as_str().to_owned()),
            profile_id: None,
            remote_host_id: execution::target_host(&session.target)
                .map(|id| id.as_str().to_owned()),
            cwd: snapshot.as_ref().and_then(|snapshot| snapshot.cwd.clone()),
            shell: snapshot
                .as_ref()
                .map(|snapshot| snapshot_shell_name(snapshot.shell).to_owned()),
            providers: Some(providers),
            // Leave some extra space for filtering purposes, to prevent unnecessary elimination of potential candidates due to premature replacement by non-terminal candidates.
            limit: Some(100),
            mode: query.mode,
            generation: Some(query.request_generation),
            context_key: Some(context_key),
        };
        let (progress_sender, mut progress_receiver) = mpsc::channel(8);
        let provider = self.suggestions.suggest_with_progress(
            request,
            cancellation.clone(),
            updates.as_ref().map(|_| progress_sender),
        );
        tokio::pin!(provider);
        let result = loop {
            tokio::select! {
                result = &mut provider => break result?,
                Some(partial) = progress_receiver.recv(), if updates.is_some() => {
                    let latest = self.sessions.terminal_command_context(query.binding.session_id.clone()).await;
                    if !latest.as_ref().is_ok_and(|latest| context_matches(&query, latest)) {
                        cancellation.cancel();
                        let _ = tokio::time::timeout(Duration::from_millis(4_600), &mut provider).await;
                        return match latest {
                            Ok(_) => Ok(empty()),
                            Err(error) => Err(error),
                        };
                    }
                    if let Some(sender) = &updates {
                        let mut progress = empty();
                        progress.batch.candidates = terminal_candidates(&query, partial.candidates);
                        progress.sources = partial.sources;
                        sender.try_publish(progress);
                    }
                }
            }
        };
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端建议查询已取消"));
        }
        let latest = self
            .sessions
            .terminal_command_context(query.binding.session_id.clone())
            .await?;
        if !context_matches(&query, &latest) {
            return Ok(empty());
        }
        let mut progress = empty();
        progress.batch.candidates = terminal_candidates(&query, result.candidates);
        progress.sources = result.sources;
        Ok(progress)
    }
}

/// The terminal only allows additions within the maximum number of bytes per entry and within the limit of a whole line at a time. Results that are determined to be unacceptable will be filtered out before being displayed. Shared drafts can still be used for replacement purposes.
fn terminal_candidates(
    query: &TerminalSuggestionQuery,
    candidates: Vec<CommandSuggestionCandidate>,
) -> Vec<CommandSuggestionCandidate> {
    let mut retained = Vec::<CommandSuggestionCandidate>::new();
    for mut candidate in candidates {
        if candidate.activation == CommandSuggestionActivation::Insert {
            if query.cursor != query.input.chars().count()
                || candidate.replacement_range.end != query.cursor
                || candidate.replacement_range.start > query.cursor
            {
                continue;
            }
            let typed = query
                .input
                .chars()
                .skip(candidate.replacement_range.start)
                .collect::<String>();
            let Some(suffix) = candidate.replacement_text.strip_prefix(&typed) else {
                continue;
            };
            if suffix.is_empty()
                || suffix.len() > SHELL_EDITING_MAX_SUFFIX_BYTES
                || query.cursor + suffix.chars().count() > SHELL_EDITING_MAX_INPUT_CHARACTERS
                || suffix.chars().any(char::is_control)
            {
                continue;
            }
            candidate.suffix = suffix.to_owned();
        } else if query.mode != SuggestionQueryMode::Menu || !query.input.starts_with("::") {
            continue;
        }

        let existing = retained.iter_mut().find(|existing| {
            existing.activation == candidate.activation
                && if candidate.activation == CommandSuggestionActivation::Insert {
                    existing.suffix == candidate.suffix
                } else {
                    existing.replacement_range == candidate.replacement_range
                        && existing.replacement_text == candidate.replacement_text
                }
        });
        if let Some(existing) = existing {
            for explanation in candidate
                .source_explanation
                .into_iter()
                .chain(candidate.merged_source_explanations)
            {
                if !existing.merged_source_explanations.contains(&explanation) {
                    existing.merged_source_explanations.push(explanation);
                }
            }
        } else {
            retained.push(candidate);
        }
    }
    retained.truncate(20);
    retained
}

/// Limit the input length, control characters, and the boundaries of Unicode cursors. This helps ensure that the provider receives complete and valid context information.
fn validate_query(query: &TerminalSuggestionQuery) -> AppResult<()> {
    let char_count = query.input.chars().count();
    if char_count > SHELL_EDITING_MAX_INPUT_CHARACTERS
        || query.input.len() > 32_000
        || query.cursor > char_count
        || query.input.chars().any(char::is_control)
    {
        return Err(AppError::invalid("终端建议输入上下文无效或超过长度限制"));
    }
    Ok(())
}

/// Runtime is only accepted when the complete availability state provided by B fully matches the query triple generation.
fn context_matches(
    query: &TerminalSuggestionQuery,
    runtime: &crate::sessions::TerminalCommandContext,
) -> bool {
    runtime.availability == TerminalCommandAvailability::Available
        && runtime.session_id == query.binding.session_id
        && runtime.owner == query.binding.owner
        && runtime.session_generation == query.binding.session_generation
        && runtime.version() == query.expected_context
        && runtime.prompt_ready
        && !runtime.alternate_screen
}

/// Continues to use the historical filter for domain identification. If parsing fails, potential credentials will not be provided to the provider.
fn is_sensitive_input(input: &str) -> bool {
    match NormalizedCommandHistory::new(input) {
        Ok(normalized) => normalized.sensitive_skip_reason().is_some(),
        Err(_) => true,
    }
}

/// Inline and active menus are restricted based on global presentation preferences.
fn presentation_enabled(
    configured: TerminalCommandSuggestionPresentation,
    requested: SuggestionQueryMode,
) -> bool {
    matches!(
        (configured, requested),
        (
            TerminalCommandSuggestionPresentation::Inline
                | TerminalCommandSuggestionPresentation::InlineAndMenu,
            SuggestionQueryMode::Inline
        ) | (
            TerminalCommandSuggestionPresentation::InlineAndMenu,
            SuggestionQueryMode::Menu
        )
    )
}

/// Only those sources that meet the current query configurations should be selected as the source of the connection. For remote detection, it is also necessary for the target to be in a state where SSH communication is possible, security settings can be updated, and the system can perform write operations.
fn selected_providers(
    settings: &TerminalInlineSuggestionSettings,
    mode: SuggestionQueryMode,
    input: &str,
    is_local: bool,
    is_ssh: bool,
    runtime_available: bool,
) -> Vec<SuggestionProviderKind> {
    let mut providers = Vec::with_capacity(8);
    if settings.providers.history {
        providers.push(SuggestionProviderKind::History);
    }
    if settings.providers.spec {
        providers.push(SuggestionProviderKind::Spec);
    }
    if mode == SuggestionQueryMode::Menu && input.starts_with("::") {
        providers.push(SuggestionProviderKind::Snippet);
    }
    if is_local {
        providers.push(SuggestionProviderKind::LocalPath);
        providers.push(SuggestionProviderKind::LocalCommand);
        if settings.providers.git {
            providers.push(SuggestionProviderKind::Git);
        }
    }
    let remote_enabled = runtime_available
        && settings.remote_probe_enabled
        && settings.remote_refresh == TerminalCommandSuggestionRemoteRefresh::Safe;
    if remote_enabled && is_ssh {
        if settings.providers.remote_path {
            providers.push(SuggestionProviderKind::RemotePath);
        }
        if settings.providers.remote_command {
            providers.push(SuggestionProviderKind::RemoteCommand);
        }
        if settings.providers.git {
            providers.push(SuggestionProviderKind::Git);
        }
    }
    providers
}

/// Only the accurately identified Shell identities within the session are projected; generalized POSIX dialects are not used to infer Bash identities.
fn snapshot_shell_name(shell: ShellEditingShell) -> &'static str {
    match shell {
        ShellEditingShell::Bash => "bash",
        ShellEditingShell::Zsh => "zsh",
        ShellEditingShell::Fish => "fish",
        ShellEditingShell::PowerShell => "powershell",
    }
}

#[cfg(test)]
#[path = "../../tests/unit/terminal_suggestion_policy.rs"]
mod tests;
