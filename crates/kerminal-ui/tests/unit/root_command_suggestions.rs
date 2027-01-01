//! Root command-suggestion bridge cancellation, filtering, ghost, and CAS contract tests.
//!
//! @author kongweiguang

use kerminal_core::model::{
    commands::{
        CommandSuggestionActivation, CommandSuggestionCandidate, CommandSuggestionReplacementRange,
        CommandSuggestionSensitivity, SuggestionPresentation, SuggestionProviderKind,
        SuggestionQueryMode, SuggestionSourceState, SuggestionSourceStatus,
    },
    connections::RemoteShellDialect,
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};
use kerminal_core::{
    commands::{TerminalSuggestionBatch, TerminalSuggestionProgress, TerminalSuggestionQuery},
    preferences::{
        TerminalCommandSuggestionPresentation, TerminalInlineSuggestionAcceptKey,
        TerminalInlineSuggestionSettings,
    },
    sessions::{
        ShellEditingAvailability, ShellEditingShell, ShellEditingSnapshot,
        ShellEditingUnavailableReason, TerminalCommandAvailability, TerminalCommandContext,
        TerminalCommandUnavailableReason, UiInputProjection,
    },
};
use kerminal_terminal::input::{
    InputModifiers, KeyPhase, TerminalInputEvent, TerminalKey, TerminalKeyEvent,
};

use super::{
    AcceptanceInputProgress, TerminalCommandSuggestionBridge, TerminalSuggestionJob,
    TerminalSuggestionQueryState,
};

impl TerminalCommandSuggestionBridge {
    /// Reuses the real controller when regressing the old projection state machine, without compiling the test entry into production modules.
    pub fn tracked_input_written(
        &mut self,
        context: &TerminalCommandContext,
        event: &TerminalInputEvent,
        mode: SuggestionQueryMode,
    ) -> Option<TerminalSuggestionJob> {
        if self.pending_acceptance.is_some() {
            self.clear();
            return None;
        }
        if !self.mode_enabled(mode) {
            self.clear();
            return None;
        }
        let Some((query, request_cancellation)) =
            self.controller.apply_tracked_input(context, event, mode)
        else {
            self.query_state = TerminalSuggestionQueryState::Closed;
            return None;
        };
        self.query_state = TerminalSuggestionQueryState::Loading;
        Some(TerminalSuggestionJob {
            query,
            request_cancellation,
            snapshot: None,
        })
    }

    /// Keeps the shortcut-to-test-query association, ensuring extracted helpers do not change existing assertion semantics.
    pub fn request_menu_on_key(
        &mut self,
        event: TerminalKeyEvent,
        context: &TerminalCommandContext,
    ) -> Option<TerminalSuggestionJob> {
        if !self.is_menu_shortcut(event) {
            return None;
        }
        self.request_current(context, SuggestionQueryMode::Menu)
    }

    /// Existing tests request menus through the same controller projection; no dedicated entry is kept in product code.
    pub fn request_menu(
        &mut self,
        context: &TerminalCommandContext,
    ) -> Option<TerminalSuggestionJob> {
        self.request_current(context, SuggestionQueryMode::Menu)
    }

    /// Preserves the test batch's original binding and query-generation validation, avoiding bypassing the controller.
    pub fn apply_batch(&mut self, batch: TerminalSuggestionBatch) -> bool {
        if !self.is_enabled() || !self.controller.apply_batch(batch) {
            return false;
        }
        self.query_state = if self.controller.candidates().is_empty() {
            TerminalSuggestionQueryState::Empty
        } else {
            TerminalSuggestionQueryState::Ready
        };
        true
    }
}

/// Creates test targets with trusted OSC context, avoiding screen text acting as shell-prompt evidence.
fn available_context(
    session_name: &str,
    session_generation: u64,
    prompt_epoch: u64,
    input_generation: u64,
) -> TerminalCommandContext {
    TerminalCommandContext {
        session_id: SessionId::parse(session_name).expect("valid session id"),
        owner: SessionOwner::Ui {
            tab_id: TabId::parse("tab-main").expect("valid tab id"),
            pane_id: PaneId::parse("pane-main").expect("valid pane id"),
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

/// Creates plain inline-insertable candidates; the test checks whether the bridge honors the controller's safety filtering.
fn candidate(query: &TerminalSuggestionQuery) -> CommandSuggestionCandidate {
    let typed_length = query.cursor.saturating_sub(4).min(8);
    let replacement = "checkout";
    CommandSuggestionCandidate {
        id: "spec:git:checkout".to_owned(),
        provider: SuggestionProviderKind::Spec,
        activation: CommandSuggestionActivation::Insert,
        display_text: "checkout".to_owned(),
        replacement_text: replacement.to_owned(),
        replacement_range: CommandSuggestionReplacementRange {
            start: 4,
            end: 4 + typed_length,
        },
        suffix: replacement.chars().skip(typed_length).collect(),
        score: 0.9,
        sensitivity: CommandSuggestionSensitivity::Normal,
        description: None,
        source_explanation: None,
        merged_source_explanations: Vec::new(),
        source_id: Some("git".to_owned()),
        allowed_presentations: vec![SuggestionPresentation::Inline, SuggestionPresentation::Menu],
        accept_boundaries: vec![typed_length.saturating_add(1), replacement.chars().count()],
        context_key: Some("query".to_owned()),
    }
}

/// Backfills job query fields into provider batches, ensuring tests cover the real association contract between batch and request.
fn batch(query: &TerminalSuggestionQuery) -> TerminalSuggestionBatch {
    TerminalSuggestionBatch {
        binding: query.binding.clone(),
        expected_context: query.expected_context,
        request_generation: query.request_generation,
        candidates: vec![candidate(query)],
    }
}

/// Enables default preferences so suggestion lifecycle tests share the same product settings.
fn enabled_bridge() -> TerminalCommandSuggestionBridge {
    let mut bridge = TerminalCommandSuggestionBridge::new();
    bridge.set_settings(Some(TerminalInlineSuggestionSettings::default()));
    bridge
}

/// Unloaded settings, disabled settings, and switching away from the session all leave no drawable or acceptable candidates.
/// Disabled preferences are fixed at construction; everything else uses product defaults, ensuring cancellation is triggered by the preference toggle.
///
/// @author kongweiguang
#[test]
fn settings_and_context_loss_cancel_and_clear_suggestions() {
    let context = available_context("session-a", 1, 2, 3);
    let mut bridge = TerminalCommandSuggestionBridge::new();
    assert!(
        bridge
            .request(
                &context,
                "git che".to_owned(),
                7,
                SuggestionQueryMode::Inline
            )
            .is_none()
    );

    bridge.set_settings(Some(TerminalInlineSuggestionSettings::default()));
    let job = bridge
        .request(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("enabled settings allow a trusted request");
    let cancellation = job.request_cancellation.clone();
    assert!(bridge.apply_batch(batch(&job.query)));
    assert!(bridge.inline_ghost().is_some());

    let disabled = TerminalInlineSuggestionSettings {
        enabled: false,
        presentation: TerminalCommandSuggestionPresentation::Off,
        ..TerminalInlineSuggestionSettings::default()
    };
    bridge.set_settings(Some(disabled));
    assert!(cancellation.is_cancelled());
    assert!(bridge.inline_ghost().is_none());
    assert!(
        bridge
            .request(
                &context,
                "git che".to_owned(),
                7,
                SuggestionQueryMode::Inline
            )
            .is_none()
    );

    bridge.set_settings(Some(TerminalInlineSuggestionSettings::default()));
    let job = bridge
        .request(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("settings may be enabled again");
    let cancellation = job.request_cancellation.clone();
    let mut unavailable = context;
    unavailable.availability = TerminalCommandAvailability::Unavailable(
        TerminalCommandUnavailableReason::ExternalInputObserved,
    );
    assert!(!bridge.observe_context(Some(&unavailable)));
    assert!(cancellation.is_cancelled());
    assert!(bridge.inline_ghost().is_none());
    assert!(!bridge.observe_context(None));
}

/// New input cancels old provider tokens and rejects batches returned by stale generations.
#[test]
fn newer_request_cancels_old_query_and_rejects_its_batch() {
    let context = available_context("session-a", 1, 2, 3);
    let mut bridge = enabled_bridge();
    let old_job = bridge
        .request(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("trusted input allows a query");
    let old_cancellation = old_job.request_cancellation.clone();
    let late_batch = batch(&old_job.query);

    let current_job = bridge
        .request(
            &context,
            "git check".to_owned(),
            9,
            SuggestionQueryMode::Inline,
        )
        .expect("new input replaces the query");

    assert!(old_cancellation.is_cancelled());
    assert!(!bridge.apply_batch(late_batch));
    assert!(bridge.apply_batch(batch(&current_job.query)));
    assert_eq!(
        bridge
            .inline_ghost()
            .expect("current candidate has a suffix")
            .text,
        "out"
    );
    assert!(bridge.is_request_current(current_job.request_generation()));
    assert!(!bridge.is_request_current(old_job.request_generation()));
}

/// Ghost only appears when the cursor is at the replacement tail of a plain candidate; dangerous or non-inline candidates never overwrite terminal content.
#[test]
fn ghost_requires_inline_safe_candidate_at_cursor() {
    let context = available_context("session-a", 1, 2, 3);
    let mut bridge = enabled_bridge();
    let job = bridge
        .request(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("trusted prompt allows request");
    assert!(bridge.apply_batch(batch(&job.query)));
    let ghost = bridge.inline_ghost().expect("suffix is drawable");
    assert_eq!(ghost.binding.session_id, context.session_id);
    assert_eq!(ghost.expected_context, context.version());
    assert_eq!(ghost.request_generation, job.request_generation());
    assert_eq!(ghost.candidate_id, "spec:git:checkout");

    let mut menu_only = candidate(&job.query);
    menu_only.allowed_presentations = vec![SuggestionPresentation::Menu];
    let mut menu_batch = batch(&job.query);
    menu_batch.candidates = vec![menu_only];
    assert!(bridge.apply_batch(menu_batch));
    assert!(bridge.inline_ghost().is_none());
}

/// Even with segmented accept enabled, plain Right arrow appends fully, bound to the original session/context.
///
/// @author kongweiguang
#[test]
fn configured_accept_key_builds_per_event_cas_requests() {
    let context = available_context("session-a", 4, 10, 11);
    let settings = TerminalInlineSuggestionSettings {
        accept_key: TerminalInlineSuggestionAcceptKey::RightArrow,
        partial_accept: true,
        ..TerminalInlineSuggestionSettings::default()
    };
    let mut bridge = TerminalCommandSuggestionBridge::new();
    bridge.set_settings(Some(settings));
    let job = bridge
        .request(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("enabled inline settings allow request");
    assert!(bridge.apply_batch(batch(&job.query)));

    let acceptance = bridge
        .accept_on_key(
            TerminalKeyEvent {
                key: TerminalKey::Right,
                phase: KeyPhase::Press,
                modifiers: InputModifiers::default(),
            },
            &context,
        )
        .expect("configured key accepts current ghost");
    assert_eq!(acceptance.binding.session_id, context.session_id);
    assert_eq!(acceptance.expected_context, context.version());
    assert_eq!(acceptance.input_after, "git checkout");
    assert_eq!(
        acceptance.events,
        vec![TerminalInputEvent::Paste("ckout".to_owned())]
    );

    let request = bridge
        .acceptance_input_request(&acceptance, 0, &context)
        .expect("first event is bound to the accepted session and version");
    assert_eq!(request.binding, acceptance.binding);
    assert_eq!(request.expected_context, Some(context.version()));
    assert_eq!(request.projection, UiInputProjection::Tracked);
    assert_eq!(request.event, acceptance.events[0]);
    assert!(
        bridge
            .acceptance_input_request(&acceptance, 1, &context)
            .is_none()
    );
    assert!(bridge.inline_ghost().is_none());
}

/// Alt+Right intercepts only when the user enables segmentation, and the suffix derives from current input rather than the provider's display field.
#[test]
fn alt_right_accepts_one_segment_and_ghost_ignores_untrusted_suffix() {
    let context = available_context("session-a", 4, 10, 11);
    let mut bridge = TerminalCommandSuggestionBridge::new();
    bridge.set_settings(Some(TerminalInlineSuggestionSettings {
        partial_accept: true,
        ..TerminalInlineSuggestionSettings::default()
    }));
    let job = bridge
        .request(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("trusted prompt");
    let mut result = batch(&job.query);
    result.candidates[0].suffix = "misleading".to_owned();
    assert!(bridge.apply_batch(result));
    assert_eq!(bridge.inline_ghost().expect("valid ghost").text, "ckout");
    let acceptance = bridge
        .accept_on_key(
            TerminalKeyEvent {
                key: TerminalKey::Right,
                phase: KeyPhase::Press,
                modifiers: InputModifiers {
                    alt: true,
                    ..InputModifiers::default()
                },
            },
            &context,
        )
        .expect("enabled partial acceptance");
    assert_eq!(
        acceptance.events,
        vec![TerminalInputEvent::Paste("c".to_owned())]
    );
}

/// The accept plan advances the input generation of the same session per event, never querying mid-plan, re-querying only at the final step.
/// Only accept keys are overridden; everything else uses defaults, preventing tests from substituting per-event receipt advancement rules.
///
/// @author kongweiguang
#[test]
fn acceptance_events_require_fifo_context_compare_and_swap() {
    let mut context = available_context("session-a", 4, 10, 11);
    let settings = TerminalInlineSuggestionSettings {
        accept_key: TerminalInlineSuggestionAcceptKey::RightArrow,
        ..TerminalInlineSuggestionSettings::default()
    };
    let mut bridge = TerminalCommandSuggestionBridge::new();
    bridge.set_settings(Some(settings));
    let job = bridge
        .request(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("trusted prompt allows request");
    assert!(bridge.apply_batch(batch(&job.query)));
    let acceptance = bridge
        .accept_on_key(
            TerminalKeyEvent {
                key: TerminalKey::Right,
                phase: KeyPhase::Press,
                modifiers: InputModifiers::default(),
            },
            &context,
        )
        .expect("current ghost can be accepted");
    let mut observed_request_generations = Vec::new();

    for (event_index, expected_event) in acceptance.events.iter().enumerate() {
        let request = bridge
            .acceptance_input_request(&acceptance, event_index, &context)
            .expect("only the next event can be requested");
        assert_eq!(&request.event, expected_event);
        assert_eq!(request.expected_context, Some(context.version()));
        assert!(
            bridge
                .acceptance_input_request(&acceptance, event_index + 1, &context)
                .is_none()
        );

        context.input_generation += 1;
        context.prompt_line_empty = false;
        match bridge.acceptance_input_written(
            &acceptance,
            event_index,
            &context,
            SuggestionQueryMode::Inline,
        ) {
            AcceptanceInputProgress::Next { event_index: next } => {
                assert_eq!(next, event_index + 1);
                observed_request_generations.push(context.input_generation);
            }
            AcceptanceInputProgress::Complete { follow_up } => {
                assert_eq!(event_index + 1, acceptance.events.len());
                assert!(follow_up.is_some(), "final text should trigger one refresh");
                observed_request_generations.push(context.input_generation);
            }
            AcceptanceInputProgress::Invalidated => panic!("matching CAS result must advance"),
        }
    }

    assert_eq!(
        observed_request_generations,
        (12..=11 + acceptance.events.len() as u64).collect::<Vec<_>>()
    );
    assert!(
        bridge
            .acceptance_input_request(&acceptance, acceptance.events.len(), &context)
            .is_none()
    );
}

/// Changing the active pane invalidates accepted plans; delayed candidates must not be written into old or new sessions.
#[test]
fn switching_session_invalidates_pending_acceptance() {
    let context = available_context("session-a", 4, 10, 11);
    let mut bridge = enabled_bridge();
    let job = bridge
        .request(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("trusted prompt allows request");
    assert!(bridge.apply_batch(batch(&job.query)));
    let acceptance = bridge
        .accept_on_key(
            TerminalKeyEvent {
                key: TerminalKey::Right,
                phase: KeyPhase::Press,
                modifiers: InputModifiers::default(),
            },
            &context,
        )
        .expect("current ghost can be accepted");

    let next_context = available_context("session-b", 1, 1, 1);
    assert!(!bridge.observe_context(Some(&next_context)));
    assert!(
        bridge
            .acceptance_input_request(&acceptance, 0, &context)
            .is_none()
    );
    assert!(bridge.inline_ghost().is_none());
}

/// Accept keys are fixed explicitly; everything else uses defaults; modifiers and repeat keys must continue to normal terminal input.
///
/// @author kongweiguang
#[test]
fn accept_key_only_consumes_unmodified_press() {
    let context = available_context("session-a", 1, 2, 3);
    let settings = TerminalInlineSuggestionSettings {
        accept_key: TerminalInlineSuggestionAcceptKey::RightArrow,
        ..TerminalInlineSuggestionSettings::default()
    };
    let mut bridge = TerminalCommandSuggestionBridge::new();
    bridge.set_settings(Some(settings));
    let job = bridge
        .request(
            &context,
            "git che".to_owned(),
            7,
            SuggestionQueryMode::Inline,
        )
        .expect("trusted input allows request");
    assert!(bridge.apply_batch(batch(&job.query)));

    assert!(
        bridge
            .accept_on_key(
                TerminalKeyEvent {
                    key: TerminalKey::Right,
                    phase: KeyPhase::Repeat,
                    modifiers: InputModifiers::default(),
                },
                &context
            )
            .is_none()
    );
    assert!(
        bridge
            .accept_on_key(
                TerminalKeyEvent {
                    key: TerminalKey::Right,
                    phase: KeyPhase::Press,
                    modifiers: InputModifiers {
                        shift: true,
                        ..InputModifiers::default()
                    },
                },
                &context
            )
            .is_none()
    );
    assert!(bridge.inline_ghost().is_some());
}

/// Moving left before `e` then inserting `c` should yield `git chce`, preventing tests from mistaking cursor edits for appended input.
/// @author kongweiguang
#[test]
fn tracked_input_events_update_one_projection_and_cancel_old_work() {
    let mut context = available_context("session-a", 1, 2, 3);
    let mut bridge = enabled_bridge();
    assert!(bridge.observe_context(Some(&context)));

    context.input_generation += 1;
    context.prompt_line_empty = false;
    let first = bridge
        .tracked_input_written(
            &context,
            &TerminalInputEvent::Text("git che".to_owned()),
            SuggestionQueryMode::Inline,
        )
        .expect("tracked text creates a query");
    assert_eq!(first.query.input, "git che");
    assert_eq!(first.query.cursor, 7);
    let first_cancellation = first.request_cancellation.clone();

    context.input_generation += 1;
    let key_release = bridge
        .tracked_input_written(
            &context,
            &TerminalInputEvent::Key(TerminalKeyEvent {
                key: TerminalKey::Left,
                phase: KeyPhase::Release,
                modifiers: InputModifiers::default(),
            }),
            SuggestionQueryMode::Inline,
        )
        .expect("a key release that reached the writer refreshes the versioned query");
    assert!(first_cancellation.is_cancelled());
    assert_eq!(key_release.query.input, "git che");
    assert_eq!(key_release.query.cursor, 7);
    let key_release_cancellation = key_release.request_cancellation.clone();

    context.input_generation += 1;
    let moved = bridge
        .tracked_input_written(
            &context,
            &TerminalInputEvent::Key(TerminalKeyEvent {
                key: TerminalKey::Left,
                phase: KeyPhase::Press,
                modifiers: InputModifiers::default(),
            }),
            SuggestionQueryMode::Inline,
        )
        .expect("known cursor movement remains trackable");
    assert!(key_release_cancellation.is_cancelled());
    assert_eq!(moved.query.input, "git che");
    assert_eq!(moved.query.cursor, 6);

    context.input_generation += 1;
    let inserted = bridge
        .tracked_input_written(
            &context,
            &TerminalInputEvent::Text("c".to_owned()),
            SuggestionQueryMode::Inline,
        )
        .expect("tracked text updates the cursor projection");
    assert_eq!(inserted.query.input, "git chce");
    assert_eq!(inserted.query.cursor, 7);
}

/// Keys that change shell interaction state like Enter are untracked, preventing the next line or history input masquerading as the current command.
/// @author kongweiguang
#[test]
fn unsupported_edit_invalidates_projection_and_query() {
    let mut context = available_context("session-a", 1, 2, 3);
    let mut bridge = enabled_bridge();
    assert!(bridge.observe_context(Some(&context)));
    context.input_generation += 1;
    context.prompt_line_empty = false;
    let job = bridge
        .tracked_input_written(
            &context,
            &TerminalInputEvent::Text("git che".to_owned()),
            SuggestionQueryMode::Inline,
        )
        .expect("tracked text creates a query");
    let cancellation = job.request_cancellation.clone();

    context.input_generation += 1;
    context.availability =
        TerminalCommandAvailability::Unavailable(TerminalCommandUnavailableReason::PromptNotReady);
    assert!(
        bridge
            .tracked_input_written(
                &context,
                &TerminalInputEvent::Key(TerminalKeyEvent {
                    key: TerminalKey::Enter,
                    phase: KeyPhase::Press,
                    modifiers: InputModifiers::default(),
                }),
                SuggestionQueryMode::Inline,
            )
            .is_none()
    );
    assert!(cancellation.is_cancelled());
    assert!(bridge.inline_ghost().is_none());
    assert!(
        bridge
            .request_current(&context, SuggestionQueryMode::Inline)
            .is_none()
    );
    assert!(
        bridge
            .request(
                &context,
                "git che".to_owned(),
                7,
                SuggestionQueryMode::Inline,
            )
            .is_none(),
        "a submitted prompt cannot accept a replacement query"
    );

    context.prompt_epoch += 1;
    context.input_generation += 1;
    context.prompt_ready = true;
    context.prompt_line_empty = true;
    context.availability = TerminalCommandAvailability::Available;
    assert!(
        bridge
            .request_current(&context, SuggestionQueryMode::Inline)
            .is_some(),
        "a fresh empty prompt may start a new query"
    );
}

/// Menu shortcuts create cancellable Menu queries only on valid settings, press phase, and trusted empty prompts.
#[test]
fn menu_shortcut_opens_generation_scoped_query_and_failure_can_retry() {
    let context = available_context("session-a", 1, 2, 3);
    let mut bridge = enabled_bridge();
    let shortcut = TerminalKeyEvent {
        key: TerminalKey::Character(' '),
        phase: KeyPhase::Press,
        modifiers: InputModifiers {
            control: true,
            ..InputModifiers::default()
        },
    };

    let first = bridge
        .request_menu_on_key(shortcut, &context)
        .expect("default Ctrl+Space opens a menu query at an empty prompt");
    assert_eq!(first.query.mode, SuggestionQueryMode::Menu);
    assert!(bridge.menu_is_open());
    assert_eq!(
        bridge
            .menu_projection()
            .expect("open menu has a projection")
            .state,
        TerminalSuggestionQueryState::Loading
    );
    assert!(bridge.menu_candidates().is_empty());

    assert!(bridge.fail_request(first.request_generation()));
    assert_eq!(
        bridge
            .menu_projection()
            .expect("failed menu remains visible")
            .state,
        TerminalSuggestionQueryState::Failed
    );
    assert!(bridge.menu_is_open());
    assert!(!bridge.fail_request(first.request_generation().wrapping_sub(1)));

    let retry = bridge
        .request_menu(&context)
        .expect("the same trusted input can start a new menu generation");
    assert_ne!(retry.request_generation(), first.request_generation());
    assert_eq!(
        bridge
            .menu_projection()
            .expect("retry menu has a projection")
            .state,
        TerminalSuggestionQueryState::Loading
    );
}

/// Connection-level degradation must preserve real reasons, never wrapping unrecoverable probes as retryable source queries.
#[test]
fn snapshot_failure_preserves_unavailable_reason_without_stale_menu_replacement() {
    let context = available_context("session-a", 1, 2, 3);
    let binding = super::binding_for_context(&context);
    let mut bridge = enabled_bridge();
    for reason in [
        ShellEditingUnavailableReason::Unsupported,
        ShellEditingUnavailableReason::IntegrationNotObserved,
        ShellEditingUnavailableReason::KeyBindingConflict,
        ShellEditingUnavailableReason::PromptNotReady,
        ShellEditingUnavailableReason::ProbeTimedOut,
        ShellEditingUnavailableReason::SessionChanged,
    ] {
        let job = bridge
            .begin_snapshot(binding.clone(), SuggestionQueryMode::Menu)
            .unwrap();
        assert!(bridge.snapshot_failed(
            job.request_generation,
            &binding,
            Some(ShellEditingAvailability::Unavailable(reason))
        ));
        let projection = bridge
            .menu_projection()
            .expect("unavailable menu stays dismissible");
        assert_eq!(
            projection.state,
            TerminalSuggestionQueryState::Unavailable(reason)
        );
        assert!(projection.candidates.is_empty());
        let next = bridge
            .begin_snapshot(binding.clone(), SuggestionQueryMode::Menu)
            .unwrap();
        assert!(!bridge.snapshot_failed(
            job.request_generation,
            &binding,
            Some(ShellEditingAvailability::Unavailable(reason))
        ));
        assert_eq!(
            bridge.menu_projection().unwrap().state,
            TerminalSuggestionQueryState::Loading
        );
        assert!(bridge.snapshot_failed(
            next.request_generation,
            &binding,
            Some(ShellEditingAvailability::Available)
        ));
        assert_eq!(
            bridge.menu_projection().unwrap().state,
            TerminalSuggestionQueryState::Failed
        );
        assert!(bridge.dismiss_menu());
    }
}

/// A missing handshake may mean startup in progress or integration blocked by user config; active menus explain missing capability without inducing source retries.
/// Auto-probing stays quiet; reopening later can still start a new-generation request, never caching Pending permanently as unsupported.
#[test]
fn missing_handshake_is_explained_without_blocking_later_menu_requests() {
    let context = available_context("session-a", 1, 2, 3);
    let binding = super::binding_for_context(&context);
    let mut bridge = enabled_bridge();
    let inline = bridge
        .begin_snapshot(binding.clone(), SuggestionQueryMode::Inline)
        .unwrap();
    assert!(bridge.snapshot_failed(
        inline.request_generation,
        &binding,
        Some(ShellEditingAvailability::Pending)
    ));
    assert!(!bridge.menu_is_open());
    assert!(bridge.inline_ghost().is_none());

    let menu = bridge
        .begin_snapshot(binding.clone(), SuggestionQueryMode::Menu)
        .unwrap();
    assert!(bridge.snapshot_failed(
        menu.request_generation,
        &binding,
        Some(ShellEditingAvailability::Pending)
    ));
    assert_eq!(
        bridge.menu_projection().unwrap().state,
        TerminalSuggestionQueryState::Unavailable(
            ShellEditingUnavailableReason::IntegrationNotObserved
        )
    );
    assert!(bridge.dismiss_menu());
    let next = bridge
        .begin_snapshot(binding.clone(), SuggestionQueryMode::Menu)
        .unwrap();
    assert!(next.request_generation > menu.request_generation);
    assert!(!bridge.snapshot_failed(
        menu.request_generation,
        &binding,
        Some(ShellEditingAvailability::Pending)
    ));
    assert_eq!(
        bridge.menu_projection().unwrap().state,
        TerminalSuggestionQueryState::Loading
    );
}

/// Auto-hint degradation shows no error menu; the next explicit menu request can still explain the connection's actual capability.
#[test]
fn unavailable_inline_probe_stays_quiet_and_can_be_reopened_explicitly() {
    let context = available_context("session-a", 1, 2, 3);
    let binding = super::binding_for_context(&context);
    let mut bridge = enabled_bridge();
    let unavailable = Some(ShellEditingAvailability::Unavailable(
        ShellEditingUnavailableReason::ProbeTimedOut,
    ));
    let job = bridge
        .begin_snapshot(binding.clone(), SuggestionQueryMode::Inline)
        .unwrap();
    assert!(bridge.snapshot_failed(job.request_generation, &binding, unavailable));
    assert!(!bridge.menu_is_open());
    assert!(bridge.inline_ghost().is_none());
    let menu = bridge
        .begin_snapshot(binding.clone(), SuggestionQueryMode::Menu)
        .unwrap();
    assert!(bridge.snapshot_failed(menu.request_generation, &binding, unavailable));
    assert_eq!(
        bridge.menu_projection().unwrap().state,
        TerminalSuggestionQueryState::Unavailable(ShellEditingUnavailableReason::ProbeTimedOut)
    );
}

/// Overlong current input does not equal connection failure; shortened new-generation probes may enter the normal candidate flow directly.
#[test]
fn oversized_snapshot_failure_can_recover_after_shorter_input() {
    let context = available_context("session-too-long", 1, 2, 3);
    let snapshot = editing_snapshot(&context);
    let mut bridge = enabled_bridge();
    let job = bridge
        .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Menu)
        .unwrap();
    assert!(bridge.snapshot_input_too_long(job.request_generation, &snapshot.binding));
    assert_eq!(
        bridge.menu_projection().unwrap().state,
        TerminalSuggestionQueryState::InputTooLong
    );
    let next = bridge
        .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Menu)
        .unwrap();
    assert!(!bridge.snapshot_input_too_long(job.request_generation, &snapshot.binding));
    assert!(
        bridge
            .snapshot_received(next.request_generation, &context, snapshot)
            .is_some()
    );
    assert_eq!(
        bridge.menu_projection().unwrap().state,
        TerminalSuggestionQueryState::Loading
    );
}

/// Alt+/ provides an independent entry for users whose IME may occupy Ctrl+Space, without intercepting AltGr combos.
#[test]
fn alt_slash_opens_menu_but_altgr_is_not_intercepted() {
    let context = available_context("session-a", 1, 2, 3);
    let mut bridge = enabled_bridge();
    let alt_slash = TerminalKeyEvent {
        key: TerminalKey::Character('/'),
        phase: KeyPhase::Press,
        modifiers: InputModifiers {
            alt: true,
            ..InputModifiers::default()
        },
    };
    let altgr_slash = TerminalKeyEvent {
        modifiers: InputModifiers {
            control: true,
            alt: true,
            ..InputModifiers::default()
        },
        ..alt_slash
    };
    assert!(bridge.request_menu_on_key(altgr_slash, &context).is_none());
    assert!(bridge.request_menu_on_key(alt_slash, &context).is_some());
}

/// The menu only renders the controller's current Menu batch; closing cancels the request without losing input projection.
#[test]
fn menu_batch_is_projected_and_dismissal_cancels_without_losing_input() {
    let mut context = available_context("session-a", 1, 2, 3);
    let mut bridge = enabled_bridge();
    assert!(bridge.observe_context(Some(&context)));
    context.input_generation += 1;
    let input = bridge
        .tracked_input_written(
            &context,
            &TerminalInputEvent::Text("git ".to_owned()),
            SuggestionQueryMode::Inline,
        )
        .expect("tracked input establishes the command projection");
    let input_cancellation = input.request_cancellation.clone();

    let menu = bridge
        .request_menu(&context)
        .expect("menu uses the same controller input projection");
    assert!(input_cancellation.is_cancelled());
    assert!(bridge.menu_candidates().is_empty());
    let menu_cancellation = menu.request_cancellation.clone();
    assert!(bridge.apply_batch(batch(&menu.query)));
    assert_eq!(
        bridge
            .menu_projection()
            .expect("ready menu has a projection")
            .state,
        TerminalSuggestionQueryState::Ready
    );
    assert_eq!(bridge.menu_candidates().len(), 1);

    assert!(bridge.dismiss_menu());
    assert!(menu_cancellation.is_cancelled());
    assert!(!bridge.menu_is_open());
    assert!(bridge.menu_candidates().is_empty());
    let reopened = bridge
        .request_menu(&context)
        .expect("dismissal keeps the trusted input available for reopening");
    assert_eq!(reopened.query.input, "git ");
}

/// Tab menu options are enabled explicitly; everything else uses defaults; only the first press creates a query, other keys stay with the terminal.
///
/// @author kongweiguang
#[test]
fn tab_menu_trigger_respects_preference_and_key_phase() {
    let context = available_context("session-a", 1, 2, 3);
    let mut bridge = enabled_bridge();
    let tab = TerminalKeyEvent {
        key: TerminalKey::Tab,
        phase: KeyPhase::Press,
        modifiers: InputModifiers::default(),
    };
    assert!(bridge.request_menu_on_key(tab, &context).is_none());

    let settings = TerminalInlineSuggestionSettings {
        tab_opens_menu: true,
        ..TerminalInlineSuggestionSettings::default()
    };
    bridge.set_settings(Some(settings));
    assert!(bridge.request_menu_on_key(tab, &context).is_some());

    let release = TerminalKeyEvent {
        phase: KeyPhase::Release,
        ..tab
    };
    assert!(bridge.request_menu_on_key(release, &context).is_none());
}

/// Builds samples with explicit in-session readback, never treating screen text or simulated user input as trusted state.
fn editing_snapshot(context: &TerminalCommandContext) -> ShellEditingSnapshot {
    ShellEditingSnapshot {
        binding: super::binding_for_context(context),
        context: context.version(),
        revision: 7,
        input: "git che".to_owned(),
        cursor: 7,
        cwd: Some("/work/project".to_owned()),
        shell: ShellEditingShell::Bash,
        shell_version: Some("5.2".to_owned()),
        shell_prediction_visible: Some(false),
    }
}

/// Fixes the snapshot and generates legal candidates of the current generation, shared by async-order and readback tests.
fn snapshot_query(
    bridge: &mut TerminalCommandSuggestionBridge,
    context: &TerminalCommandContext,
    snapshot: &ShellEditingSnapshot,
    mode: SuggestionQueryMode,
) -> super::TerminalSuggestionJob {
    let pending = bridge
        .begin_snapshot(snapshot.binding.clone(), mode)
        .expect("enabled mode can request a snapshot");
    bridge
        .snapshot_received(pending.request_generation, context, snapshot.clone())
        .expect("matching snapshot starts a query")
}

/// Snapshot recovery does not depend on old input projection; invalid prompts and readbacks cancelled by new requests cannot start queries.
#[test]
fn shell_snapshot_recovers_unknown_line_and_rejects_stale_binding() {
    let mut context = available_context("session-snapshot", 3, 5, 7);
    context.prompt_line_empty = false;
    context.availability = TerminalCommandAvailability::Unavailable(
        TerminalCommandUnavailableReason::ExternalInputObserved,
    );
    let snapshot = editing_snapshot(&context);
    let mut bridge = enabled_bridge();
    let old = bridge
        .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Inline)
        .expect("first snapshot request");
    let current = bridge
        .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Inline)
        .expect("new snapshot request");
    assert!(old.cancellation.is_cancelled());
    assert!(
        bridge
            .snapshot_received(old.request_generation, &context, snapshot.clone())
            .is_none()
    );

    let mut stale = snapshot.clone();
    stale.context.prompt_epoch += 1;
    assert!(
        bridge
            .snapshot_received(current.request_generation, &context, stale)
            .is_none()
    );
    let retry = bridge
        .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Inline)
        .expect("retry after rejected snapshot");
    let job = bridge
        .snapshot_received(retry.request_generation, &context, snapshot)
        .expect("shell readback restores input despite old projection failure");
    assert_eq!(job.query.input, "git che");
    assert_eq!(job.query.cursor, 7);
}

/// A menu interrupted by input stays open but revokes old readback; after queue recovery a new query generation is safely created.
#[test]
fn suspended_menu_can_restart_after_input_queue_recovery() {
    let context = available_context("session-resume", 1, 2, 3);
    let snapshot = editing_snapshot(&context);
    let mut bridge = enabled_bridge();
    let old = bridge
        .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Menu)
        .expect("menu begins a snapshot request");
    bridge.suspend_for_pending_input();
    assert!(old.cancellation.is_cancelled());
    assert!(bridge.menu_is_open());
    assert!(!bridge.snapshot_is_current(old.request_generation, &snapshot.binding));
    let replacement = bridge
        .begin_snapshot(snapshot.binding.clone(), bridge.active_mode())
        .expect("menu can restart after the queue drains");
    assert!(
        bridge
            .snapshot_received(old.request_generation, &context, snapshot.clone())
            .is_none()
    );
    let job = bridge
        .snapshot_received(replacement.request_generation, &context, snapshot)
        .expect("only the replacement readback starts a query");
    assert_eq!(job.query.mode, SuggestionQueryMode::Menu);
}

/// Partial results may display first; once final results commit, late increments and other snapshot revisions must not overwrite.
#[test]
fn snapshot_progress_rejects_stale_revision_and_late_partial_result() {
    let context = available_context("session-progress", 1, 2, 3);
    let snapshot = editing_snapshot(&context);
    let mut bridge = enabled_bridge();
    let job = snapshot_query(&mut bridge, &context, &snapshot, SuggestionQueryMode::Menu);
    let mut progress = TerminalSuggestionProgress {
        batch: batch(&job.query),
        snapshot_revision: snapshot.revision + 1,
        sources: vec![SuggestionSourceStatus {
            provider: SuggestionProviderKind::Spec,
            state: SuggestionSourceState::Ready,
        }],
    };
    assert!(!bridge.apply_progress(progress.clone(), false));
    progress.snapshot_revision = snapshot.revision;
    assert!(bridge.apply_progress(progress.clone(), false));
    assert_eq!(bridge.menu_candidates().len(), 1);
    progress.sources.push(SuggestionSourceStatus {
        provider: SuggestionProviderKind::RemotePath,
        state: SuggestionSourceState::Failed,
    });
    assert!(bridge.apply_progress(progress.clone(), true));
    let projection = bridge.menu_projection().expect("menu remains open");
    assert_eq!(projection.state, TerminalSuggestionQueryState::Ready);
    assert!(projection.partial_failure);
    let mut late = progress;
    late.batch.candidates.clear();
    assert!(!bridge.apply_progress(late, false));
    assert_eq!(bridge.menu_candidates().len(), 1);
}

/// Unknown predictions are yielded to by the terminal grid separately; when Shell explicitly declares predictions exist, no ghost is shown or accepted.
#[test]
fn shell_prediction_only_hides_ghost_when_explicitly_visible() {
    for (prediction, visible) in [(None, true), (Some(false), true), (Some(true), false)] {
        let context = available_context("session-prediction", 1, 2, 3);
        let mut snapshot = editing_snapshot(&context);
        snapshot.shell_prediction_visible = prediction;
        let mut bridge = enabled_bridge();
        let job = snapshot_query(
            &mut bridge,
            &context,
            &snapshot,
            SuggestionQueryMode::Inline,
        );
        assert!(bridge.apply_progress(
            TerminalSuggestionProgress {
                batch: batch(&job.query),
                snapshot_revision: snapshot.revision,
                sources: Vec::new(),
            },
            true
        ));
        assert_eq!(bridge.inline_ghost().is_some(), visible);
        assert_eq!(
            bridge
                .accept_on_key(
                    TerminalKeyEvent {
                        key: TerminalKey::Right,
                        phase: KeyPhase::Press,
                        modifiers: InputModifiers::default(),
                    },
                    &context
                )
                .is_some(),
            visible
        );
    }
}

/// Prepares ghosts with real readback and full provider generations, avoiding test dependence on UI projection simulation.
fn prepare_snapshot_ghost(
    bridge: &mut TerminalCommandSuggestionBridge,
    context: &TerminalCommandContext,
    snapshot: &ShellEditingSnapshot,
) {
    let job = snapshot_query(bridge, context, snapshot, SuggestionQueryMode::Inline);
    assert!(bridge.apply_progress(
        TerminalSuggestionProgress {
            batch: batch(&job.query),
            snapshot_revision: snapshot.revision,
            sources: Vec::new(),
        },
        true
    ));
    assert!(bridge.inline_ghost().is_some());
}

/// The same Shell body and cursor do not re-display on new versions from invalid keys; the manual menu still reopens.
#[test]
fn dismissed_ghost_stays_closed_for_the_same_input_and_allows_explicit_menu() {
    let mut context = available_context("session-dismissed", 1, 2, 3);
    let mut snapshot = editing_snapshot(&context);
    let mut bridge = enabled_bridge();
    prepare_snapshot_ghost(&mut bridge, &context, &snapshot);
    assert!(bridge.dismiss_inline());
    assert!(!bridge.dismiss_inline());

    for _ in 0..2 {
        bridge.suspend_for_pending_input();
        context.input_generation += 1;
        snapshot.context = context.version();
        snapshot.revision += 1;
        let pending = bridge
            .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Inline)
            .expect("automatic refresh can inspect the new readback");
        assert!(
            bridge
                .snapshot_received(pending.request_generation, &context, snapshot.clone())
                .is_none()
        );
        assert!(!bridge.is_request_current(pending.request_generation));
        assert!(bridge.inline_ghost().is_none());
    }

    let pending = bridge
        .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Menu)
        .expect("explicit menu bypasses dismissal");
    assert!(bridge.is_menu_projection_current(pending.request_generation));
    assert!(bridge.dismiss_menu());
    let automatic = bridge
        .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Inline)
        .expect("refresh after closing the loading menu");
    assert!(
        bridge
            .snapshot_received(automatic.request_generation, &context, snapshot.clone())
            .is_none()
    );
    let reopened = bridge
        .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Menu)
        .expect("menu can be explicitly reopened again");
    assert!(
        bridge
            .snapshot_received(reopened.request_generation, &context, snapshot)
            .is_some()
    );
}

/// Any real input-identity change must lift the closed flag; a single Esc must not extend to other prompts or sessions.
#[test]
fn dismissed_ghost_recovers_when_actual_input_identity_changes() {
    for change in 0..5 {
        let mut context = available_context("session-before", 1, 2, 3);
        let mut snapshot = editing_snapshot(&context);
        let mut bridge = enabled_bridge();
        prepare_snapshot_ghost(&mut bridge, &context, &snapshot);
        assert!(bridge.dismiss_inline());
        bridge.suspend_for_pending_input();
        context.input_generation += 1;
        match change {
            0 => {
                snapshot.input.push('x');
                snapshot.cursor += 1;
            }
            1 => snapshot.cursor -= 1,
            2 => context.prompt_epoch += 1,
            3 => context.session_id = SessionId::parse("session-after").unwrap(),
            4 => context.session_generation += 1,
            _ => unreachable!(),
        }
        snapshot.context = context.version();
        snapshot.binding = super::binding_for_context(&context);
        snapshot.revision += 1;
        let pending = bridge
            .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Inline)
            .expect("new input identity can request a snapshot");
        assert!(
            bridge
                .snapshot_received(pending.request_generation, &context, snapshot)
                .is_some(),
            "identity change {change} must restore suggestions"
        );
    }
}

/// While suspended only menu-close permission remains; stale candidates and late results must not restore accept capability.
#[test]
fn suspended_menu_remains_dismissible_but_its_candidate_is_stale() {
    let context = available_context("session-dismiss-loading", 1, 2, 3);
    let snapshot = editing_snapshot(&context);
    let mut bridge = enabled_bridge();
    let job = snapshot_query(&mut bridge, &context, &snapshot, SuggestionQueryMode::Menu);
    assert!(bridge.apply_progress(
        TerminalSuggestionProgress {
            batch: batch(&job.query),
            snapshot_revision: snapshot.revision,
            sources: Vec::new(),
        },
        true
    ));
    let generation = job.query.request_generation;
    bridge.suspend_for_pending_input();
    assert!(bridge.is_menu_projection_current(generation));
    assert!(!bridge.is_request_current(generation));
    assert!(
        bridge
            .accept_candidate_for_generation(generation, "spec:git:checkout", false, &context)
            .is_none()
    );
    assert!(bridge.dismiss_menu());
    assert!(!bridge.is_menu_projection_current(generation));

    let automatic = bridge
        .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Inline)
        .expect("the already pending input can be read back");
    assert!(
        bridge
            .snapshot_received(automatic.request_generation, &context, snapshot.clone())
            .is_none()
    );
    let reopened = bridge
        .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Menu)
        .expect("explicit reopening is always available");
    assert!(!bridge.is_menu_projection_current(generation));
    assert!(bridge.is_menu_projection_current(reopened.request_generation));
}

/// After Esc, stale input ACKs or unchanged keys cannot reopen; fixing the real close baseline first, only actual later changes restore.
#[test]
fn interrupted_first_snapshot_can_be_dismissed_and_new_input_recovers() {
    let mut context = available_context("session-first-loading", 1, 2, 3);
    let mut snapshot = editing_snapshot(&context);
    let mut bridge = enabled_bridge();
    let pending = bridge
        .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Menu)
        .expect("initial menu opens without a previous snapshot");
    bridge.suspend_for_pending_input();
    assert!(!bridge.snapshot_is_current(pending.request_generation, &snapshot.binding));
    assert!(!bridge.is_request_current(pending.request_generation));
    assert!(bridge.is_menu_projection_current(pending.request_generation));
    assert!(bridge.dismiss_menu());
    assert!(
        bridge
            .snapshot_received(pending.request_generation, &context, snapshot.clone())
            .is_none()
    );

    bridge.suspend_for_pending_input();
    let next = bridge
        .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Inline)
        .expect("a later input requests a new snapshot");
    assert!(
        bridge
            .snapshot_received(next.request_generation, &context, snapshot.clone())
            .is_none()
    );
    bridge.suspend_for_pending_input();
    let unchanged = bridge
        .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Inline)
        .unwrap();
    assert!(
        bridge
            .snapshot_received(unchanged.request_generation, &context, snapshot.clone())
            .is_none()
    );
    context.input_generation += 1;
    snapshot.context = context.version();
    snapshot.revision += 1;
    snapshot.input.push('x');
    snapshot.cursor += 1;
    bridge.suspend_for_pending_input();
    let changed = bridge
        .begin_snapshot(snapshot.binding.clone(), SuggestionQueryMode::Inline)
        .unwrap();
    assert!(
        bridge
            .snapshot_received(changed.request_generation, &context, snapshot)
            .is_some()
    );
}

/// Creates single-shot appends from real snapshots each time, preventing readback-failure samples from reusing consumed accept state.
fn prepared_snapshot_acceptance() -> (
    TerminalCommandSuggestionBridge,
    TerminalCommandContext,
    super::TerminalSuggestionAcceptance,
    ShellEditingSnapshot,
) {
    let context = available_context("session-accept", 1, 2, 3);
    let snapshot = editing_snapshot(&context);
    let mut bridge = enabled_bridge();
    let job = snapshot_query(
        &mut bridge,
        &context,
        &snapshot,
        SuggestionQueryMode::Inline,
    );
    assert!(bridge.apply_progress(
        TerminalSuggestionProgress {
            batch: batch(&job.query),
            snapshot_revision: snapshot.revision,
            sources: Vec::new(),
        },
        true
    ));
    let acceptance = bridge
        .accept_on_key(
            TerminalKeyEvent {
                key: TerminalKey::Right,
                phase: KeyPhase::Press,
                modifiers: InputModifiers::default(),
            },
            &context,
        )
        .expect("valid ghost can be accepted");
    let request = bridge
        .acceptance_input_request(&acceptance, 0, &context)
        .expect("acceptance enters the session FIFO once");
    assert_eq!(request.event, TerminalInputEvent::Paste("ckout".to_owned()));
    (bridge, context, acceptance, snapshot)
}

/// Confirmation must simultaneously prove the same prompt, exactly one input-generation increment, and exact readback body and cursor.
#[test]
fn acceptance_requires_exact_new_readback_and_is_single_use() {
    for mismatch in 0..6 {
        let (mut bridge, mut context, acceptance, mut after) = prepared_snapshot_acceptance();
        context.input_generation += 1;
        after.context = context.version();
        after.revision += 1;
        after.input = acceptance.input_after.clone();
        after.cursor = acceptance.cursor_after;
        match mismatch {
            0 => {}
            1 => {
                context.input_generation -= 1;
                after.context = context.version();
            }
            2 => after.revision -= 1,
            3 => after.input.push('x'),
            4 => after.cursor -= 1,
            5 => {
                context.prompt_epoch += 1;
                after.context = context.version();
            }
            _ => unreachable!(),
        }
        assert_eq!(
            bridge.confirm_shell_acceptance(&acceptance, &after, &context),
            mismatch == 0
        );
        assert!(!bridge.confirm_shell_acceptance(&acceptance, &after, &context));
    }
}

/// Feedback carries only the fixed local target, real directory, and Shell of the confirmed candidate, never guessing from launch arguments.
#[test]
fn accepted_feedback_uses_original_snapshot_and_rejects_inconsistent_acceptance() {
    use kerminal_core::model::{
        commands::{CommandHistoryTarget, CommandSuggestionFeedbackAction},
        sessions::{LocalSessionTarget, SessionTarget},
    };

    let (_, _, mut acceptance, _) = prepared_snapshot_acceptance();
    let target = SessionTarget::Local(LocalSessionTarget {
        program: "bash".into(),
        args: Vec::new(),
        working_directory: None,
        environment: Default::default(),
    });
    let feedback = super::accepted_feedback_request(&acceptance, &target)
        .expect("matching session may record feedback after confirmation");
    assert_eq!(feedback.action, CommandSuggestionFeedbackAction::Accepted);
    assert_eq!(feedback.target, CommandHistoryTarget::Local);
    assert_eq!(feedback.input, "git che");
    assert_eq!(feedback.replacement_text, "checkout");
    assert_eq!(feedback.cwd.as_deref(), Some("/work/project"));
    assert_eq!(feedback.shell.as_deref(), Some("bash"));
    assert_eq!(feedback.remote_host_id, None);
    acceptance.input_before.clear();
    assert!(super::accepted_feedback_request(&acceptance, &target).is_none());
}

/// Debug logs must not accidentally leak command prefixes, pending append content, or the user's working directory.
#[test]
fn acceptance_debug_redacts_shell_input_and_paths() {
    let (_, _, acceptance, _) = prepared_snapshot_acceptance();
    let diagnostic = format!("{acceptance:?}");
    assert!(!diagnostic.contains("git che"));
    assert!(!diagnostic.contains("checkout"));
    assert!(!diagnostic.contains("/work/project"));
    assert!(diagnostic.contains("[redacted]"));
}
