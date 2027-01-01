//! In the direct sharing mode, the target’s identity is preserved, and any unexpected results are prevented from being reproduced accidentally.
//!
//! @author kongweiguang

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use futures::executor::block_on;
use kerminal_application::sessions::UiSessionBinding;
use kerminal_application::{AppError, ApplicationTaskExecutor};
use kerminal_domain::{
    commands::{
        SnippetCatalogItem, SnippetCatalogOrigin, SnippetDefaultAction, SnippetDefinition,
        SnippetRisk, SnippetScope, SnippetVariable, SnippetVariableKind,
        SnippetVariableRenderStrategy,
    },
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};

use super::snippet_definition_from_catalog;
use super::snippet_fill::{
    TerminalFillAction, TerminalFillState, record_snippet_usage_best_effort,
    render_snippet_preview_command, validate_snippet_variable_value,
};

/// The test records the behavior of Tokio runtime during the independent invocation of threads, as well as the construction and execution phases of service futures.
#[derive(Clone, Default)]
struct SnippetUsageRuntimeEvidence {
    service_builder_has_tokio_runtime: bool,
    service_has_tokio_runtime: bool,
    blocking_result: Option<u8>,
}

/// The source information cannot be disguised as a derived identity. Otherwise, when the fragment is saved or sent, the source semantics of the fragment will be incorrectly modified.
///
/// @author kongweiguang
#[test]
fn catalog_projection_preserves_derived_identity_independently_of_source_metadata() {
    for derived_from in [None, Some("builtin-original".to_owned())] {
        let item = SnippetCatalogItem {
            id: "docker-resource-usage".to_owned(),
            origin: SnippetCatalogOrigin::Builtin,
            title: "Docker 资源占用".to_owned(),
            description: "读取容器单次资源快照".to_owned(),
            template: "docker stats --no-stream".to_owned(),
            category: "container".to_owned(),
            pack: "docker".to_owned(),
            tags: Vec::new(),
            scope: SnippetScope::Any,
            platforms: vec!["linux".to_owned()],
            shells: Vec::new(),
            capabilities: Vec::new(),
            risk: SnippetRisk::Unknown,
            sensitive: false,
            duration: "short".to_owned(),
            default_action: SnippetDefaultAction::Insert,
            variables: Vec::new(),
            context_bindings: Vec::new(),
            derived_from: derived_from.clone(),
            catalog_version: Some("2".to_owned()),
            command_spec: None,
            owner: None,
            tested_version: None,
            source_name: Some("Docker documentation".to_owned()),
            source_url: Some(
                "https://docs.docker.com/reference/cli/docker/container/stats/".to_owned(),
            ),
            deprecated: false,
            favorite: false,
            use_count: 0,
            last_used_at_unix_ms: None,
            sort_order: 0,
            updated_at: String::new(),
        };
        let projected = snippet_definition_from_catalog(item);
        assert_eq!(projected.derived_from, derived_from);
    }
}

/// The “Unknown” type of receipts must be associated with the original recipient at the time of sending. Additionally, duplicate sending should be prevented until the user has confirmed the receipt.
///
/// @author kongweiguang
#[test]
fn unknown_send_result_keeps_original_target_and_blocks_replay_until_review() {
    let binding = UiSessionBinding {
        session_id: SessionId::parse("session-main").expect("valid session id"),
        owner: SessionOwner::Ui {
            tab_id: TabId::parse("tab-main").expect("valid tab id"),
            pane_id: PaneId::parse("pane-main").expect("valid pane id"),
        },
        session_generation: 8,
    };
    let mut state = TerminalFillState {
        unknown_target: Some(binding.clone()),
        ..Default::default()
    };

    assert!(state.blocks_new_send());
    assert!(state.should_show_feedback_bar());
    assert_eq!(state.unknown_target.as_ref(), Some(&binding));

    state.unknown_target = None;
    assert!(!state.blocks_new_send());
    assert!(!state.should_show_feedback_bar());
}

/// The cancel tokens generated during active transmission still occupy unique request slots,
/// preventing the submission of two commands at the same time. The late receipts from the old
/// generation should not clear the pending locks of the new generation. Conventional instant writes
/// should also avoid delaying the cancellation process to prevent layout jitter.
///
/// @author kongweiguang
#[test]
fn active_send_blocks_a_second_submission_and_guards_generation_release() {
    let mut state = TerminalFillState::default();
    let first_token = state.begin(1, TerminalFillAction::Fill);
    assert!(state.blocks_new_send());
    assert!(state.is_in_flight_action(TerminalFillAction::Fill));
    assert!(!state.is_in_flight_action(TerminalFillAction::Run));
    assert!(!state.should_show_feedback_bar());

    // The cancel button is only displayed after exceeding the slow operation threshold. Calling `mark_slow` in older generations is ineffective.
    assert!(!state.mark_slow(99));
    assert!(state.mark_slow(1));
    assert!(state.should_show_feedback_bar());

    // After the Run request for the next generation is initiated, the lock of the 1st generation cannot be released until the completion of the 2nd generation.
    first_token.cancel();
    let _second_token = state.begin(2, TerminalFillAction::Run);
    assert!(!state.finish(1));
    assert!(state.blocks_new_send());
    assert!(state.is_in_flight_action(TerminalFillAction::Run));
    assert!(!state.should_show_feedback_bar());

    // The lock can only be released in the current active generation 2.
    assert!(state.finish(2));
    assert!(!state.blocks_new_send());
    assert!(!state.is_in_flight_action(TerminalFillAction::Run));
}

/// During runtime, variable validation must catch situations such as empty required fields, invalid types, non-enumerable values, and mismatches in regular expressions. This helps prevent the sending of invalid commands.
///
/// @author kongweiguang
#[test]
fn snippet_variable_validation_blocks_missing_required_and_invalid_values() {
    let port_var = SnippetVariable {
        name: "port".to_owned(),
        label: "Port".to_owned(),
        description: String::new(),
        kind: SnippetVariableKind::Port,
        required: true,
        default_value: None,
        suggestions: Vec::new(),
        validation: None,
        render_strategy: SnippetVariableRenderStrategy::ValidatedRaw,
        sensitive: false,
    };
    assert!(validate_snippet_variable_value(&port_var, "").is_some());
    assert!(validate_snippet_variable_value(&port_var, "   ").is_some());
    assert!(validate_snippet_variable_value(&port_var, "0").is_some());
    assert!(validate_snippet_variable_value(&port_var, "abc").is_some());
    assert!(validate_snippet_variable_value(&port_var, "8080").is_none());

    let enum_var = SnippetVariable {
        name: "env".to_owned(),
        label: "Environment".to_owned(),
        description: String::new(),
        kind: SnippetVariableKind::Enum,
        required: true,
        default_value: None,
        suggestions: vec!["dev".to_owned(), "prod".to_owned()],
        validation: None,
        render_strategy: SnippetVariableRenderStrategy::ShellArg,
        sensitive: false,
    };
    assert!(validate_snippet_variable_value(&enum_var, "staging").is_some());
    assert!(validate_snippet_variable_value(&enum_var, "prod").is_none());

    let regex_var = SnippetVariable {
        name: "tag".to_owned(),
        label: "Tag".to_owned(),
        description: String::new(),
        kind: SnippetVariableKind::Text,
        required: false,
        default_value: None,
        suggestions: Vec::new(),
        validation: Some("^v[0-9]+\\.[0-9]+$".to_owned()),
        render_strategy: SnippetVariableRenderStrategy::ShellArg,
        sensitive: false,
    };
    assert!(validate_snippet_variable_value(&regex_var, "").is_none());
    assert!(validate_snippet_variable_value(&regex_var, "latest").is_some());
    assert!(validate_snippet_variable_value(&regex_var, "v1.2").is_none());
}

/// The real-time preview shows that the non-sensitive values are expanded, the mask is not empty for sensitive values, which are `••••••`, and the placeholders for variables that were not filled in remain unchanged.
///
/// @author kongweiguang
#[test]
fn snippet_preview_renders_values_masks_secrets_and_keeps_missing_placeholders() {
    let definition = SnippetDefinition {
        id: "preview-test".to_owned(),
        title: "Login".to_owned(),
        command: "curl -H 'Authorization: {{token}}' https://{{host}}:{{port}}".to_owned(),
        description: None,
        tags: Vec::new(),
        sort_order: 0,
        scope: SnippetScope::Any,
        category: None,
        risk: SnippetRisk::Inspect,
        default_action: SnippetDefaultAction::Insert,
        variables: vec![
            SnippetVariable {
                name: "token".to_owned(),
                label: "Token".to_owned(),
                description: String::new(),
                kind: SnippetVariableKind::Secret,
                required: true,
                default_value: None,
                suggestions: Vec::new(),
                validation: None,
                render_strategy: SnippetVariableRenderStrategy::ShellArg,
                sensitive: true,
            },
            SnippetVariable {
                name: "host".to_owned(),
                label: "Host".to_owned(),
                description: String::new(),
                kind: SnippetVariableKind::Host,
                required: true,
                default_value: None,
                suggestions: Vec::new(),
                validation: None,
                render_strategy: SnippetVariableRenderStrategy::ShellArg,
                sensitive: false,
            },
            SnippetVariable {
                name: "port".to_owned(),
                label: "Port".to_owned(),
                description: String::new(),
                kind: SnippetVariableKind::Port,
                required: false,
                default_value: None,
                suggestions: Vec::new(),
                validation: None,
                render_strategy: SnippetVariableRenderStrategy::ValidatedRaw,
                sensitive: false,
            },
        ],
        context_bindings: Vec::new(),
        derived_from: None,
    };
    let values = BTreeMap::from([
        ("token".to_owned(), "super-secret-value".to_owned()),
        ("host".to_owned(), "api.example.com".to_owned()),
        ("port".to_owned(), String::new()),
    ]);
    let preview = render_snippet_preview_command(&definition, &values);
    assert_eq!(
        preview,
        "curl -H 'Authorization: ••••••' https://api.example.com:{{port}}"
    );
    assert!(!preview.contains("super-secret-value"));
}

/// Any thread that calls Tokyo and waits for the helper function will be handled by the application’s runtime, which will construct and execute the corresponding service future. If the write operation fails, it does not affect the ability of the caller to complete the process.
///
/// @author kongweiguang
#[test]
fn snippet_usage_follow_up_uses_application_runtime_and_ignores_failure() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("snippet follow-up runtime should start");
    runtime.block_on(tokio::task::yield_now());
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let evidence = Arc::new(Mutex::new(SnippetUsageRuntimeEvidence::default()));
    assert!(tokio::runtime::Handle::try_current().is_err());

    let builder_evidence = evidence.clone();
    block_on(record_snippet_usage_best_effort(executor, move || {
        let builder_has_tokio_runtime = tokio::runtime::Handle::try_current().is_ok();
        builder_evidence
            .lock()
            .expect("test evidence lock remains available")
            .service_builder_has_tokio_runtime = builder_has_tokio_runtime;

        let service_evidence = builder_evidence;
        async move {
            let runtime_available = tokio::runtime::Handle::try_current().is_ok();
            let blocking_result = if runtime_available {
                tokio::task::spawn_blocking(|| 23_u8).await.ok()
            } else {
                None
            };
            let mut evidence = service_evidence
                .lock()
                .expect("test evidence lock remains available");
            evidence.service_has_tokio_runtime = runtime_available;
            evidence.blocking_result = blocking_result;
            Err(AppError::infrastructure(
                "simulated preference write failure",
            ))
        }
    }));

    let evidence = evidence
        .lock()
        .expect("test evidence lock remains available")
        .clone();
    assert!(evidence.service_builder_has_tokio_runtime);
    assert!(evidence.service_has_tokio_runtime);
    assert_eq!(evidence.blocking_result, Some(23));
}
