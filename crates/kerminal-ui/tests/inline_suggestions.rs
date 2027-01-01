//! Inline suggestion controller generation, safety, and replacement tests.
//!
//! @author kongweiguang

use kerminal_application::{
    commands::TerminalSuggestionBatch,
    sessions::{
        TerminalCommandAvailability, TerminalCommandContext, TerminalCommandContextVersion,
        TerminalCommandUnavailableReason, UiSessionBinding,
    },
};
use kerminal_domain::{
    commands::{
        CommandSuggestionActivation, CommandSuggestionCandidate, CommandSuggestionReplacementRange,
        CommandSuggestionSensitivity, SuggestionPresentation, SuggestionProviderKind,
        SuggestionQueryMode,
    },
    connections::RemoteShellDialect,
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};
use kerminal_terminal::input::TerminalInputEvent;
use kerminal_ui::features::commands::inline_suggestions::InlineSuggestionController;

/// Build a UI owner context containing only runtime-verifiable data, so tests never forge prompts with screen text.
fn available_context(
    session_name: &str,
    session_generation: u64,
    prompt_epoch: u64,
    input_generation: u64,
) -> TerminalCommandContext {
    TerminalCommandContext {
        session_id: SessionId::parse(session_name).expect("valid session ID"),
        owner: SessionOwner::Ui {
            tab_id: TabId::parse("tab-main").expect("valid tab ID"),
            pane_id: PaneId::parse("pane-main").expect("valid pane ID"),
        },
        session_generation,
        prompt_epoch,
        input_generation,
        shell_dialect: RemoteShellDialect::Posix,
        prompt_ready: true,
        prompt_line_empty: true,
        alternate_screen: false,
        screen_epoch: 0,
        availability: TerminalCommandAvailability::Available,
    }
}

/// Create plain suggestions allowed to show both inline and menu, so tests focus on the controller rather than provider ordering.
fn candidate() -> CommandSuggestionCandidate {
    CommandSuggestionCandidate {
        id: "spec:git:checkout".to_owned(),
        provider: SuggestionProviderKind::Spec,
        activation: CommandSuggestionActivation::Insert,
        display_text: "checkout".to_owned(),
        replacement_text: "checkout".to_owned(),
        replacement_range: CommandSuggestionReplacementRange { start: 4, end: 7 },
        suffix: "ckout".to_owned(),
        score: 0.9,
        sensitivity: CommandSuggestionSensitivity::Normal,
        description: None,
        source_explanation: None,
        merged_source_explanations: Vec::new(),
        source_id: Some("git".to_owned()),
        allowed_presentations: vec![SuggestionPresentation::Inline, SuggestionPresentation::Menu],
        accept_boundaries: vec![4, 8],
        context_key: Some("current-query".to_owned()),
    }
}

/// Bind all three generations in the version; a late batch must not override newer input or same-ID sessions after reconnect.
fn batch(
    query: &kerminal_application::commands::TerminalSuggestionQuery,
    candidates: Vec<CommandSuggestionCandidate>,
) -> TerminalSuggestionBatch {
    TerminalSuggestionBatch {
        binding: query.binding.clone(),
        expected_context: query.expected_context,
        request_generation: query.request_generation,
        candidates,
    }
}

/// Menu and ghost jointly reject whole lines or UTF-8 suffixes the writer is bound to reject; emoji within boundaries are still acceptable.
#[test]
fn candidates_respect_shell_append_size_limits_before_display() {
    let context = available_context("session-size", 3, 12, 4);
    for (input, suffix, expected) in [
        ("echo ".to_owned(), "😀".repeat(1_024), true),
        ("echo ".to_owned(), "😀".repeat(1_025), false),
        ("x".repeat(3_999), "a".to_owned(), true),
        ("x".repeat(3_999), "ab".to_owned(), false),
    ] {
        let mut controller = InlineSuggestionController::new();
        let cursor = input.chars().count();
        let (query, _) = controller
            .update_input(&context, input, cursor, SuggestionQueryMode::Menu)
            .unwrap();
        let mut value = candidate();
        value.replacement_text = suffix;
        value.replacement_range = CommandSuggestionReplacementRange {
            start: cursor,
            end: cursor,
        };
        assert!(controller.apply_batch(batch(&query, vec![value])));
        assert_eq!(!controller.candidates().is_empty(), expected);
    }
}

/// End-of-line partial acceptance sends only the missing suffix, preserving the original command and generating no execution key.
#[test]
fn partial_accept_builds_a_versioned_edit_plan() {
    let context = available_context("session-test", 3, 12, 4);
    let mut controller = InlineSuggestionController::new();
    let (query, _) = controller
        .update_input(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("trusted prompt should allow a suggestion query");
    assert!(controller.apply_batch(batch(&query, vec![candidate()])));

    let acceptance = controller
        .accept("spec:git:checkout", true)
        .expect("current candidate should be accepted");

    assert_eq!(acceptance.binding.session_id, context.session_id);
    assert_eq!(acceptance.expected_context.session_generation, 3);
    assert_eq!(acceptance.expected_context.prompt_epoch, 12);
    assert_eq!(acceptance.expected_context.input_generation, 4);
    assert_eq!(acceptance.replacement_text, "chec");
    assert_eq!(acceptance.input_after, "git chec");
    assert_eq!(acceptance.cursor_after, 8);
    assert_eq!(
        acceptance.events,
        vec![TerminalInputEvent::Paste("c".to_owned())]
    );
    assert!(controller.accept("spec:git:checkout", false).is_none());
}

/// A new input generation cancels the old query and rejects provider batches returned only after that query.
#[test]
fn newer_input_cancels_and_rejects_stale_batch() {
    let context = available_context("session-test", 3, 12, 4);
    let mut controller = InlineSuggestionController::new();
    let (old_query, old_cancellation) = controller
        .update_input(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("trusted prompt should allow a query");
    let late_batch = batch(&old_query, vec![candidate()]);

    let mut next_context = context;
    next_context.input_generation += 1;
    let (current_query, _) = controller
        .update_input(
            &next_context,
            "git check".to_owned(),
            9,
            SuggestionQueryMode::Inline,
        )
        .expect("tracked input should keep the prompt available");

    assert!(old_cancellation.is_cancelled());
    assert!(!controller.apply_batch(late_batch));
    assert!(controller.apply_batch(batch(&current_query, vec![candidate()])));
}

/// Candidates can be revoked as soon as input is enqueued; even a late result carrying the original generation must not reopen acceptance.
#[test]
fn pending_input_suspends_query_and_rejects_late_results() {
    let context = available_context("session-pending", 3, 12, 4);
    let mut controller = InlineSuggestionController::new();
    let (query, cancellation) = controller
        .update_input(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("trusted prompt should allow a suggestion query");
    let late = batch(&query, vec![candidate()]);
    assert!(controller.apply_batch(late.clone()));

    controller.suspend_query();
    assert!(cancellation.is_cancelled());
    assert!(controller.is_suspended());
    assert!(controller.candidates().is_empty());
    assert!(!controller.apply_batch(late));
    assert!(controller.accept("spec:git:checkout", false).is_none());

    let (next, _) = controller
        .update_input(
            &context,
            "git chec".to_owned(),
            8,
            SuggestionQueryMode::Inline,
        )
        .expect("a new confirmed input resumes querying");
    assert!(!controller.is_suspended());
    assert!(controller.is_request_active());
    assert_ne!(query.request_generation, next.request_generation);
}

/// Session switch, raw input or untrusted prompt state clears all candidates and transient input.
#[test]
fn unavailable_context_cannot_accept_a_previous_candidate() {
    let context = available_context("session-test", 3, 12, 4);
    let mut controller = InlineSuggestionController::new();
    let (query, _) = controller
        .update_input(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("trusted prompt should allow a query");
    assert!(controller.apply_batch(batch(&query, vec![candidate()])));

    let mut unavailable = context;
    unavailable.input_generation += 1;
    unavailable.availability = TerminalCommandAvailability::Unavailable(
        TerminalCommandUnavailableReason::ExternalInputObserved,
    );
    assert!(!controller.observe_context(&unavailable));

    assert!(controller.candidates().is_empty());
    assert!(controller.accept("spec:git:checkout", false).is_none());
}

/// A session_generation change isolates reconnection results of the same SessionId.
#[test]
fn reconnect_generation_invalidates_a_batch() {
    let context = available_context("session-test", 3, 12, 4);
    let mut controller = InlineSuggestionController::new();
    let (query, _) = controller
        .update_input(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("trusted prompt should allow a query");
    let late_batch = batch(&query, vec![candidate()]);

    let reconnected = available_context("session-test", 4, 12, 4);
    assert!(controller.observe_context(&reconnected));
    assert!(!controller.apply_batch(late_batch));
    assert!(controller.accept("spec:git:checkout", false).is_none());
}

/// Control characters outside the input buffer cursor or overlong candidates are never converted into writable terminal events.
#[test]
fn invalid_input_and_control_candidate_are_rejected() {
    let context = available_context("session-test", 3, 12, 4);
    let mut controller = InlineSuggestionController::new();
    assert!(
        controller
            .update_input(
                &context,
                "git\ncheckout".to_owned(),
                12,
                SuggestionQueryMode::Inline,
            )
            .is_none()
    );

    let (query, _) = controller
        .update_input(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("valid input can be queried");
    let mut unsafe_candidate = candidate();
    unsafe_candidate.replacement_text = "checkout\r\n".to_owned();
    assert!(controller.apply_batch(batch(&query, vec![unsafe_candidate])));
    assert!(controller.candidates().is_empty());
}

/// Even if the provider's display whitelist is wrong, dangerous candidates may only appear in a menu the user actively opens.
#[test]
fn dangerous_candidate_is_never_inline() {
    let context = available_context("session-test", 3, 12, 4);
    let mut controller = InlineSuggestionController::new();
    let (query, _) = controller
        .update_input(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("trusted prompt should allow a query");
    let mut dangerous = candidate();
    dangerous.sensitivity = CommandSuggestionSensitivity::Dangerous;
    assert!(controller.apply_batch(batch(&query, vec![dangerous])));
    assert!(controller.candidates().is_empty());
}

/// Neither mid-line cursors nor non-prefix candidates may rewrite existing input.
#[test]
fn non_tail_and_non_prefix_candidates_are_rejected() {
    let context = available_context("session-test", 3, 12, 4);
    let mut controller = InlineSuggestionController::new();
    let (query, _) = controller
        .update_input(
            &context,
            "git che --force".to_owned(),
            9,
            SuggestionQueryMode::Menu,
        )
        .expect("trusted prompt should allow a query");
    assert!(controller.apply_batch(batch(&query, vec![candidate()])));

    assert!(controller.candidates().is_empty());
    assert!(controller.accept("spec:git:checkout", false).is_none());

    let (query, _) = controller
        .update_input(&context, "git che".to_owned(), 7, SuggestionQueryMode::Menu)
        .expect("valid tail input can be queried");
    let mut mismatch = candidate();
    mismatch.replacement_text = "change".to_owned();
    assert!(controller.apply_batch(batch(&query, vec![mismatch])));
    assert!(controller.candidates().is_empty());
}

/// Combining-character boundaries use Unicode graphemes rather than bytes or lone combining marks, and acceptance results append only once.
#[test]
fn unicode_partial_accept_preserves_grapheme_clusters() {
    let context = available_context("session-test", 3, 12, 4);
    let mut controller = InlineSuggestionController::new();
    let (query, _) = controller
        .update_input(&context, "cd 中".to_owned(), 4, SuggestionQueryMode::Inline)
        .expect("Unicode input is trusted");
    let mut unicode = candidate();
    unicode.replacement_text = "中e\u{301}/路径".to_owned();
    unicode.replacement_range = CommandSuggestionReplacementRange { start: 3, end: 4 };
    unicode.suffix = "untrusted".to_owned();
    unicode.accept_boundaries = vec![2, 3];
    assert!(controller.apply_batch(batch(&query, vec![unicode])));
    let acceptance = controller
        .accept("spec:git:checkout", true)
        .expect("safe partial result");
    assert_eq!(acceptance.input_after, "cd 中e\u{301}");
    assert_eq!(
        acceptance.events,
        vec![TerminalInputEvent::Paste("e\u{301}".to_owned())]
    );
}

/// The context version used by suggestion queries shares the same field order and value types as terminal UI write requests.
#[test]
fn binding_context_version_is_the_acceptance_write_version() {
    let context = available_context("session-test", 7, 5, 9);
    let mut controller = InlineSuggestionController::new();
    let (query, _) = controller
        .update_input(&context, "git che".to_owned(), 7, SuggestionQueryMode::Menu)
        .expect("trusted prompt should allow a query");
    assert_eq!(
        query.expected_context,
        TerminalCommandContextVersion {
            session_generation: 7,
            prompt_epoch: 5,
            input_generation: 9,
        }
    );
    assert_eq!(
        query.binding,
        UiSessionBinding {
            session_id: context.session_id,
            owner: context.owner,
            session_generation: 7,
        }
    );
}
