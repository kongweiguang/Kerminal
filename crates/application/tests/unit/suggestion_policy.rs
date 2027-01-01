//! Application command suggestion settings policy regression coverage.
//!
//! @author kongweiguang

use super::*;

/// Build an explicit SSH target so the test never misattributes remote sources to active session inference.
fn ssh_request(providers: Option<Vec<SuggestionProviderKind>>) -> CommandSuggestionRequest {
    CommandSuggestionRequest {
        input: "git che".to_owned(),
        cursor: 7,
        target: CommandHistoryTarget::Ssh,
        session_id: Some("session-test".to_owned()),
        pane_id: None,
        profile_id: None,
        remote_host_id: Some("host-test".to_owned()),
        cwd: Some("/workspace".to_owned()),
        shell: Some("bash".to_owned()),
        providers,
        limit: Some(8),
        mode: kerminal_domain::commands::SuggestionQueryMode::Menu,
        generation: Some(1),
        context_key: Some("context-test".to_owned()),
    }
}

/// Generic suggestions are filtered by the persisted source switches; explicitly requested History and Snippet sources stay unchanged.
#[test]
fn generic_suggestions_apply_persisted_remote_provider_settings() {
    let mut settings = TerminalInlineSuggestionSettings::default();
    settings.providers.remote_path = false;
    let mut request = ssh_request(Some(vec![
        SuggestionProviderKind::History,
        SuggestionProviderKind::Snippet,
        SuggestionProviderKind::RemotePath,
        SuggestionProviderKind::RemoteCommand,
        SuggestionProviderKind::Git,
    ]));
    let supported = vec![
        SuggestionProviderKind::History,
        SuggestionProviderKind::Snippet,
        SuggestionProviderKind::RemotePath,
        SuggestionProviderKind::RemoteCommand,
        SuggestionProviderKind::Git,
    ];

    assert!(request_has_remote_provider(&request, &supported));
    restrict_remote_providers_to_persisted_settings(&mut request, supported, Some(&settings), true);

    assert_eq!(
        request.providers,
        Some(vec![
            SuggestionProviderKind::History,
            SuggestionProviderKind::Snippet,
            SuggestionProviderKind::RemoteCommand,
            SuggestionProviderKind::Git,
        ])
    );
}

/// The read-only recovery hard gate needs no access to corrupted settings and still removes all remote sources from generic requests.
#[test]
fn generic_suggestions_drop_remote_providers_during_read_only_recovery() {
    let mut request = ssh_request(None);
    let supported = vec![
        SuggestionProviderKind::History,
        SuggestionProviderKind::Snippet,
        SuggestionProviderKind::RemotePath,
        SuggestionProviderKind::RemoteCommand,
        SuggestionProviderKind::Git,
    ];

    restrict_remote_providers_to_persisted_settings(&mut request, supported, None, false);

    assert_eq!(
        request.providers,
        Some(vec![
            SuggestionProviderKind::History,
            SuggestionProviderKind::Snippet
        ])
    );
}
