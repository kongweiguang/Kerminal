//! Tested the frozen command-specs/v1 resources, as well as all static recommended behaviors.
//!
//! @author kongweiguang

use kerminal_application::commands::CommandSuggestionProvider;
use kerminal_domain::commands::{
    CommandHistoryTarget, CommandSuggestionRequest, SuggestionPresentation, SuggestionProviderKind,
    SuggestionQueryMode,
};
use kerminal_infrastructure::commands::StaticSpecSuggestionProvider;
use tokio_util::sync::CancellationToken;

/// Ensured that all frozen resources can be properly parsed by the program, preventing issues where certain TOML entries are not recognized during binary compilation.
#[test]
fn embeds_all_frozen_v1_specs() {
    let provider = StaticSpecSuggestionProvider::new().expect("frozen specs should parse");

    assert_eq!(provider.command_count(), 49);
    assert_eq!(
        provider.supported_providers(),
        vec![SuggestionProviderKind::Spec]
    );
}

/// It can be verified that the static enumeration only fills in the parameters specified in the declaration. Resource names should not be recommended as additional free parameters.
#[tokio::test]
async fn enum_values_are_limited_to_their_declared_position() {
    let provider = StaticSpecSuggestionProvider::new().expect("frozen specs should parse");
    let request = suggestion_request("kubectl delete p", "bash", SuggestionQueryMode::Menu);
    let candidates = provider
        .suggest(request, CancellationToken::new())
        .await
        .expect("enum query should succeed");
    assert!(
        candidates
            .iter()
            .any(|candidate| candidate.display_text == "pods")
    );
    let pods = candidates
        .iter()
        .find(|candidate| candidate.display_text == "pods")
        .expect("resource enum value should be present in its menu");
    assert_eq!(
        pods.sensitivity,
        kerminal_domain::commands::CommandSuggestionSensitivity::Dangerous
    );
    assert_eq!(
        pods.allowed_presentations,
        vec![SuggestionPresentation::Menu]
    );

    let request = suggestion_request("kubectl delete p", "bash", SuggestionQueryMode::Inline);
    let candidates = provider
        .suggest(request, CancellationToken::new())
        .await
        .expect("inline query should succeed");
    assert!(
        candidates
            .iter()
            .all(|candidate| candidate.display_text != "pods")
    );

    let request = suggestion_request("kubectl delete pods ", "bash", SuggestionQueryMode::Menu);
    let candidates = provider
        .suggest(request, CancellationToken::new())
        .await
        .expect("following argument query should succeed");
    assert!(candidates.iter().all(|candidate| {
        !["configmaps", "deployments", "pods", "services"]
            .contains(&candidate.display_text.as_str())
    }));
}

/// Prevent line breaks or special characters from masking another command as the current command. This provides a static completion context for commands.
#[tokio::test]
async fn control_characters_suppress_static_suggestions() {
    let provider = StaticSpecSuggestionProvider::new().expect("frozen specs should parse");
    let request = suggestion_request("kubectl\nget", "bash", SuggestionQueryMode::Menu);
    let candidates = provider
        .suggest(request, CancellationToken::new())
        .await
        .expect("invalid syntax is an empty query, not a provider failure");
    assert!(candidates.is_empty());
}

/// It has been verified that dangerous subcommands only appear in the active menu. Additionally, the replacement range for multi-byte prefixes is calculated based on Unicode scalars.
#[tokio::test]
async fn dangerous_subcommands_are_menu_only_and_ranges_use_scalars() {
    let provider = StaticSpecSuggestionProvider::new().expect("frozen specs should parse");
    let mut request = suggestion_request("kubectl del", "bash", SuggestionQueryMode::Menu);

    let menu = provider
        .suggest(request.clone(), CancellationToken::new())
        .await
        .expect("menu query should succeed");
    let delete = menu
        .iter()
        .find(|candidate| candidate.display_text == "delete")
        .expect("kubectl delete should be present in the frozen spec");
    assert_eq!(
        delete.sensitivity,
        kerminal_domain::commands::CommandSuggestionSensitivity::Dangerous
    );
    assert_eq!(delete.allowed_presentations, [SuggestionPresentation::Menu]);
    assert_eq!(delete.replacement_range.start, 8);
    assert_eq!(delete.replacement_range.end, 11);

    request.mode = SuggestionQueryMode::Inline;
    let inline = provider
        .suggest(request, CancellationToken::new())
        .await
        .expect("inline query should succeed");
    assert!(
        inline
            .iter()
            .all(|candidate| candidate.display_text != "delete")
    );
}

/// Create static recommendation requests that do not rely on user data or the current terminal state.
fn suggestion_request(
    input: &str,
    shell: &str,
    mode: SuggestionQueryMode,
) -> CommandSuggestionRequest {
    CommandSuggestionRequest {
        input: input.to_owned(),
        cursor: input.chars().count(),
        target: CommandHistoryTarget::Ssh,
        session_id: Some("session-test".to_owned()),
        pane_id: Some("pane-test".to_owned()),
        profile_id: None,
        remote_host_id: Some("host-test".to_owned()),
        cwd: None,
        shell: Some(shell.to_owned()),
        providers: Some(vec![SuggestionProviderKind::Spec]),
        limit: Some(50),
        mode,
        generation: Some(1),
        context_key: Some("spec-test".to_owned()),
    }
}
