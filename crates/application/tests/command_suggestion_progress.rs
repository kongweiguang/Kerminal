//! Verify the incremental, isolated, and general replacement contracts of multi-source candidates.
//!
//! @author kongweiguang

use std::sync::Arc;

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    commands::{CommandSuggestionProvider, CompositeCommandSuggestionProvider},
};
use kerminal_domain::commands::{
    CommandHistoryTarget, CommandSuggestionActivation, CommandSuggestionCandidate,
    CommandSuggestionReplacementRange, CommandSuggestionRequest, CommandSuggestionSensitivity,
    SuggestionProviderKind, SuggestionQueryMode, SuggestionSourceState,
};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

struct Provider {
    kind: SuggestionProviderKind,
    values: Vec<CommandSuggestionCandidate>,
    gate: Option<Arc<Notify>>,
    fail: bool,
}

#[async_trait]
impl CommandSuggestionProvider for Provider {
    /// Each fixture only relies on one source of data, thereby avoiding any dependencies on the order in which the aggregators operate.
    fn supported_providers(&self) -> Vec<SuggestionProviderKind> {
        vec![self.kind]
    }

    /// Use cancelable explicit gates to simulate slow sources, avoiding reliance on unstable real networks.
    async fn suggest(
        &self,
        _request: CommandSuggestionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<CommandSuggestionCandidate>> {
        if let Some(gate) = &self.gate {
            tokio::select! {
                _ = cancellation.cancelled() => return Err(AppError::cancelled("测试来源已取消")),
                _ = gate.notified() => {}
            }
        }
        if self.fail {
            return Err(AppError::infrastructure("测试来源失败"));
        }
        Ok(self.values.clone())
    }
}

/// The input for testing is fixed as the prefix of the command. This makes it easier to check for case sensitivity and proper range validation.
fn request() -> CommandSuggestionRequest {
    CommandSuggestionRequest {
        input: "gi".to_owned(),
        cursor: 2,
        target: CommandHistoryTarget::Local,
        session_id: Some("session-test".to_owned()),
        pane_id: None,
        profile_id: None,
        remote_host_id: None,
        cwd: None,
        shell: None,
        providers: None,
        limit: Some(20),
        mode: SuggestionQueryMode::Inline,
        generation: Some(1),
        context_key: Some("context".to_owned()),
    }
}

/// It retains the identifiable source suffix, ensuring that the shared aggregator does not alter the normal draft candidates without permission.
fn candidate(
    kind: SuggestionProviderKind,
    id: &str,
    replacement: &str,
) -> CommandSuggestionCandidate {
    CommandSuggestionCandidate {
        id: id.to_owned(),
        provider: kind,
        activation: CommandSuggestionActivation::Insert,
        display_text: replacement.to_owned(),
        replacement_text: replacement.to_owned(),
        replacement_range: CommandSuggestionReplacementRange { start: 0, end: 2 },
        suffix: "untrusted".to_owned(),
        score: 1.0,
        sensitivity: CommandSuggestionSensitivity::Normal,
        description: None,
        source_explanation: Some(format!("{kind:?}")),
        merged_source_explanations: Vec::new(),
        source_id: None,
        allowed_presentations: CommandSuggestionCandidate::allowed_for(
            CommandSuggestionSensitivity::Normal,
        ),
        accept_boundaries: Vec::new(),
        context_key: None,
    }
}

/// The local candidates will be delivered before those from the blocking source. At the same time, the blocking source will remain in the “Pending” state.
#[tokio::test]
async fn ready_candidates_are_published_before_a_slow_source() {
    let gate = Arc::new(Notify::new());
    let provider = Arc::new(
        CompositeCommandSuggestionProvider::new(vec![
            Arc::new(Provider {
                kind: SuggestionProviderKind::History,
                values: vec![candidate(
                    SuggestionProviderKind::History,
                    "history",
                    "git status",
                )],
                gate: None,
                fail: false,
            }),
            Arc::new(Provider {
                kind: SuggestionProviderKind::Spec,
                values: vec![],
                gate: Some(gate.clone()),
                fail: false,
            }),
        ])
        .unwrap(),
    );
    let (sender, mut receiver) = mpsc::channel(8);
    let task = tokio::spawn(async move {
        provider
            .suggest_with_progress(request(), CancellationToken::new(), Some(sender))
            .await
    });
    let first = tokio::time::timeout(std::time::Duration::from_secs(1), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.candidates[0].suffix, "untrusted");
    assert!(
        first
            .sources
            .iter()
            .any(|source| source.provider == SuggestionProviderKind::Spec
                && source.state == SuggestionSourceState::Pending)
    );
    gate.notify_one();
    let final_result = task.await.unwrap().unwrap();
    assert!(
        final_result
            .sources
            .iter()
            .all(|source| source.state == SuggestionSourceState::Ready)
    );
}

/// The source of the failure is unclear. Please clear other sources. The shared aggregation still retains the option of using non-prefix replacements, which are available for regular drafts.
#[tokio::test]
async fn failures_are_isolated_and_generic_replacements_survive() {
    let provider = CompositeCommandSuggestionProvider::new(vec![
        Arc::new(Provider {
            kind: SuggestionProviderKind::History,
            values: vec![
                candidate(SuggestionProviderKind::History, "history", "git status"),
                candidate(SuggestionProviderKind::History, "wrong-case", "Git status"),
            ],
            gate: None,
            fail: false,
        }),
        Arc::new(Provider {
            kind: SuggestionProviderKind::Spec,
            values: vec![candidate(
                SuggestionProviderKind::Spec,
                "spec",
                "git status",
            )],
            gate: None,
            fail: false,
        }),
        Arc::new(Provider {
            kind: SuggestionProviderKind::Git,
            values: vec![],
            gate: None,
            fail: true,
        }),
    ])
    .unwrap();
    let result = provider
        .suggest_with_progress(request(), CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(result.candidates.len(), 2);
    let history = result
        .candidates
        .iter()
        .find(|item| item.id == "history")
        .unwrap();
    assert_eq!(history.suffix, "untrusted");
    assert_eq!(history.merged_source_explanations.len(), 1);
    assert!(result.candidates.iter().any(|item| item.id == "wrong-case"));
    assert!(
        result
            .sources
            .iter()
            .any(|source| source.provider == SuggestionProviderKind::Git
                && source.state == SuggestionSourceState::Failed)
    );
}

/// Normal drafts can replace existing text areas even when the cursor is not at the end of the line. They are not subject to any terminal-specific restrictions or policies.
#[tokio::test]
async fn generic_query_preserves_middle_of_line_replacement() {
    let provider = CompositeCommandSuggestionProvider::new(vec![Arc::new(Provider {
        kind: SuggestionProviderKind::History,
        values: vec![candidate(
            SuggestionProviderKind::History,
            "history",
            "git status",
        )],
        gate: None,
        fail: false,
    })])
    .unwrap();
    let mut query = request();
    query.input = "gi tail".to_owned();
    query.cursor = 2;

    let result = provider
        .suggest_with_progress(query, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(result.candidates.len(), 1);
    assert_eq!(result.candidates[0].replacement_text, "git status");
    assert_eq!(result.candidates[0].suffix, "untrusted");
}

/// After the user cancels the query, they must pass the cancellation to the slow source. The cancellation cannot be treated as a successful operation with an empty result.
#[tokio::test]
async fn cancellation_reaches_a_slow_source() {
    let provider = Arc::new(
        CompositeCommandSuggestionProvider::new(vec![Arc::new(Provider {
            kind: SuggestionProviderKind::History,
            values: vec![],
            gate: Some(Arc::new(Notify::new())),
            fail: false,
        })])
        .unwrap(),
    );
    let cancellation = CancellationToken::new();
    let child = cancellation.clone();
    let task =
        tokio::spawn(async move { provider.suggest_with_progress(request(), child, None).await });
    tokio::task::yield_now().await;
    cancellation.cancel();
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
}

struct StubFeedback {
    scores: std::collections::HashMap<String, i64>,
    fail: bool,
}

#[async_trait]
impl kerminal_application::commands::CommandSuggestionFeedbackRepository for StubFeedback {
    async fn record_feedback(
        &self,
        _request: kerminal_domain::commands::CommandSuggestionFeedbackRequest,
    ) -> AppResult<()> {
        Ok(())
    }

    async fn candidate_scores(
        &self,
        _target: CommandHistoryTarget,
        _remote_host_id: Option<kerminal_domain::identity::HostId>,
    ) -> AppResult<std::collections::HashMap<String, i64>> {
        if self.fail {
            return Err(AppError::infrastructure("模拟反馈查询失败"));
        }
        Ok(self.scores.clone())
    }

    async fn prune_expired(
        &self,
        _feedback_retention_days: u32,
        _audit_retention_days: u32,
    ) -> AppResult<kerminal_application::commands::CommandSuggestionRetentionResult> {
        Ok(Default::default())
    }
}

/// It is verified that the net feedback score can be used to adjust the candidate ranking in an end-to-end manner. Additionally, when the feedback query fails (fail-open), it does not affect the recommended results.
///
/// @author kongweiguang
#[tokio::test]
async fn feedback_scores_rerank_candidates_and_fail_open_on_error() {
    let base = vec![
        candidate(SuggestionProviderKind::History, "a", "git status"),
        candidate(SuggestionProviderKind::History, "b", "git stash"),
        candidate(SuggestionProviderKind::History, "c", "git switch"),
    ];
    let provider = CompositeCommandSuggestionProvider::new(vec![Arc::new(Provider {
        kind: SuggestionProviderKind::History,
        values: base.clone(),
        gate: None,
        fail: false,
    })])
    .unwrap()
    .with_feedback(Arc::new(StubFeedback {
        scores: std::collections::HashMap::from([
            ("git status".to_owned(), -3),
            ("git switch".to_owned(), 4),
        ]),
        fail: false,
    }));
    let ranked = provider
        .suggest_with_progress(request(), CancellationToken::new(), None)
        .await
        .unwrap();
    let order: Vec<&str> = ranked
        .candidates
        .iter()
        .map(|item| item.replacement_text.as_str())
        .collect();
    assert_eq!(order, vec!["git switch", "git stash", "git status"]);

    let resilient = CompositeCommandSuggestionProvider::new(vec![Arc::new(Provider {
        kind: SuggestionProviderKind::History,
        values: base,
        gate: None,
        fail: false,
    })])
    .unwrap()
    .with_feedback(Arc::new(StubFeedback {
        scores: std::collections::HashMap::new(),
        fail: true,
    }));
    let fallback = resilient
        .suggest_with_progress(request(), CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(fallback.candidates.len(), 3);
}
