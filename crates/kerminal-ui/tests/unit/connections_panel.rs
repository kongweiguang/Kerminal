//! The display mode for connecting panel details and managing directories independently has returned to normal.
//!
//! @author kongweiguang

use kerminal_application::connections::host_types::{BuiltinHostOpenIntent, PluginHostOpenIntent};
use kerminal_application::connections::management::{
    HostAuthenticationMode, HostGroup, HostGroupSnapshot, HostRouteSettings, HostSftpOptions,
    HostTerminalOptions, ManagedHost, RdpDisplayOptions,
};
use kerminal_domain::{
    connections::{CredentialRef, HostEndpoint, RemoteProtocol, SshAuthentication},
    files::FileEndpoint,
    identity::HostId,
    preferences::ConfigRevision,
};

use gpui_kit::TestAppContext;

use super::super::render::{
    ConnectionsConfirmationLayer, confirmation_layer_plan, root_confirmation_layer_plan,
};
use super::{
    ConflictReloadTarget, ConnectionsEvent, ConnectionsPanel, ConnectionsPresentation,
    GroupSaveReconciliation, HostCredentialRecoveryAction, HostSaveReadback,
    HostSaveReadbackDecision, HostSnapshotReadGeneration, PendingAction, PendingHostSaveRecovery,
    SavedSelectionTarget, apply_host_snapshot_read_if_current, builtin_host_intent_matches,
    builtin_host_snapshot_matches, conflict_editor_reload_enabled,
    conflict_reload_blocks_editor_mutation, conflict_reload_response_matches,
    group_save_reconciliation_after_acknowledgement, group_save_reconciliation_after_readback,
    group_save_review_facts, host_draft_from_managed_host, host_editor_replacement_blocked,
    host_rows_contain_protocol, host_save_readback_decision, host_save_readback_matches_pending,
    host_save_readback_summary, host_sftp_capable, saved_selection_event,
    sftp_host_creation_saved_event, should_continue_local_host_action_after_discard,
    unified_editor_requires_discard, upsert_saved_host_row,
};

/// No authentication is required for gate access; no secret input is needed. Leaving the password empty still results in an interruption, to avoid mistaking NoAuth for a lack of credentials.
/// @author kongweiguang
#[test]
fn no_auth_save_gate_allows_no_secret_while_blank_password_is_blocked() {
    use kerminal_application::connections::management::HostCredentialChange;

    let host = managed_host_snapshot(HostId::new(), "no-auth", "revision");
    let mut draft = host_draft_from_managed_host(&host);
    draft.authentication_mode = HostAuthenticationMode::NoAuth;
    draft.authentication = Some(SshAuthentication::NoAuth);
    assert!(super::host_authentication_save_issue(&draft, &[]).is_none());
    draft.authentication = None;
    assert!(
        super::host_authentication_save_issue(&draft, &[]).is_none(),
        "explicit no-auth may stay in the missing-credential state"
    );

    draft.authentication_mode = HostAuthenticationMode::Password;
    draft.authentication = None;
    assert_eq!(
        super::host_authentication_save_issue(&draft, &[]),
        Some("密码认证需要输入新口令或保留已有 vault 凭据。")
    );
    draft.authentication = Some(SshAuthentication::Password {
        secret: CredentialRef::new("vault/fixture-password")
            .expect("valid fixture password reference"),
    });
    assert!(super::host_authentication_save_issue(&draft, &[]).is_none());
    assert_eq!(
        super::host_authentication_save_issue(
            &draft,
            &[HostCredentialChange::Clear {
                slot: kerminal_application::connections::management::HostCredentialSlot::TargetPassword,
            }],
        ),
        Some("密码认证需要输入新口令或保留已有 vault 凭据。")
    );
}

/// The key is not referenced in the Vault before it is written to there. Pre-checking must take into account both the materials to be written to the vault and any intentions to permanently delete those materials.
/// @author kongweiguang
#[test]
fn private_key_save_accepts_paste_and_rejects_cleared_saved_material() {
    use kerminal_application::connections::{
        credentials::SecretValue,
        management::{HostCredentialChange, HostCredentialSlot},
    };

    let empty = SshAuthentication::PrivateKey {
        path: None,
        secret: None,
        passphrase: None,
    };
    let pasted = [HostCredentialChange::Replace {
        slot: HostCredentialSlot::TargetPrivateKey,
        secret: SecretValue::new("fixture private key".to_owned()),
    }];
    assert!(super::private_key_save_has_material(Some(&empty), &pasted));
    assert!(!super::private_key_save_has_material(Some(&empty), &[]));

    let saved = SshAuthentication::PrivateKey {
        path: None,
        secret: Some(CredentialRef::new("vault/fixture-key-ref").unwrap()),
        passphrase: None,
    };
    assert!(super::private_key_save_has_material(Some(&saved), &[]));
    let cleared = [HostCredentialChange::Clear {
        slot: HostCredentialSlot::TargetPrivateKey,
    }];
    assert!(!super::private_key_save_has_material(
        Some(&saved),
        &cleared
    ));

    let file = SshAuthentication::PrivateKey {
        path: Some(std::path::PathBuf::from("fixture-key")),
        secret: None,
        passphrase: None,
    };
    assert!(super::private_key_save_has_material(Some(&file), &cleared));
    let passphrase = [HostCredentialChange::Replace {
        slot: HostCredentialSlot::TargetKeyPassphrase,
        secret: SecretValue::new("fixture passphrase".to_owned()),
    }];
    assert!(!super::private_key_save_has_material(
        Some(&empty),
        &passphrase
    ));
}

/// When disabling unified form generation, it is necessary to merge the drafts from both remote and local hosts. Additionally, any unknown results from the remote servers must not be discarded silently.
/// @author kongweiguang
#[test]
fn unified_editor_discard_gate_aggregates_both_cached_forms_and_unknown_remote_save() {
    assert!(unified_editor_requires_discard(true, false, false));
    assert!(unified_editor_requires_discard(false, true, false));
    assert!(unified_editor_requires_discard(false, false, true));
    assert!(!unified_editor_requires_discard(false, false, false));
}

/// The confirmation of local dirty navigation remains pending execution actions; when canceling a unified form without navigation actions, it is necessary to close all editing caches.
/// @author kongweiguang
#[test]
fn discard_continues_only_an_active_local_navigation_action() {
    assert!(should_continue_local_host_action_after_discard(true, true));
    assert!(!should_continue_local_host_action_after_discard(
        true, false
    ));
    assert!(!should_continue_local_host_action_after_discard(
        false, true
    ));
}

/// The panel's Render function covers two types of external credentials: remote, grouped, and local
/// deletion. The Root prompt-only overlay only triggers local deletion and a subset of external
/// credentials that can trigger the Root modal. The order is consistent with that of the panel.
/// However, the actual workbench prompt-only DOM assertion still requires the Root harness. For
/// details, please refer to the uncovered items in the delivery instructions.
/// @author kongweiguang
#[test]
fn confirmation_layer_plan_matches_panel_and_overlay_order() {
    use ConnectionsConfirmationLayer::{
        ExternalPassword, ExternalUsername, GroupDeletion, HostDeletion, LocalHostDeletion,
    };
    assert_eq!(
        confirmation_layer_plan(true, true, true, true, true),
        vec![
            HostDeletion,
            GroupDeletion,
            LocalHostDeletion,
            ExternalPassword,
            ExternalUsername,
        ]
    );
    assert!(confirmation_layer_plan(false, false, false, false, false).is_empty());
    assert_eq!(
        confirmation_layer_plan(false, true, false, false, true),
        vec![GroupDeletion, ExternalUsername]
    );
    assert_eq!(
        root_confirmation_layer_plan(true, true, true, true, true),
        vec![
            HostDeletion,
            GroupDeletion,
            LocalHostDeletion,
            ExternalPassword,
            ExternalUsername,
        ]
    );
    assert!(root_confirmation_layer_plan(false, false, false, false, false).is_empty());
    assert_eq!(
        root_confirmation_layer_plan(true, false, false, false, false),
        vec![HostDeletion]
    );
}

/// The in-transit plugin host verification indicates the existence of old request generations. The
/// container entry must cancel the old callbacks and tokens. Only one container connection action
/// should be performed, and the container intention should be retained for binding with the Root.
/// @author kongweiguang
#[gpui_kit::test]
fn container_entry_invalidates_inflight_host_validation_and_opens_once(app: &mut TestAppContext) {
    let host = managed_host_snapshot(HostId::new(), "container-fixture", "revision");
    let host_id = host.id.clone();
    let (runtime, panel, visual) =
        super::connections_editor_dirty_tests::fixture(app, vec![host], Vec::new());
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let recorded = events.clone();
    let subscription = visual.update(|_, app| {
        app.subscribe(&panel, move |_, event: &ConnectionsEvent, _| {
            recorded.borrow_mut().push(event.clone());
        })
    });
    // Captured generations and tokens when the simulation plugin host verification process begins.
    let (generation, request) =
        visual.update(|_, app| panel.update(app, |panel, _| panel.begin_connection_request()));
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            assert!(panel.request_connect_host_for_container(
                &host_id,
                "container-intent".to_owned(),
                cx,
            ));
            assert!(request.is_cancelled(), "容器入口必须取消在途校验令牌");
            assert!(
                !panel.connection_request.is_current(generation, &request),
                "旧回调世代必须失效"
            );
            // Repeated execution of production callback gate: Only when it is still in the current state, can a connection be sent again.
            if panel.connection_request.is_current(generation, &request) {
                panel.connect_selected_with_destination_direct(
                    false,
                    false,
                    Some("container-intent".to_owned()),
                    cx,
                );
            }
            assert_eq!(
                panel.sidebar_container_intent.as_deref(),
                Some("container-intent"),
                "容器意图不能被取消或吞掉"
            );
        });
    });
    visual.run_until_parked();
    let connect_intents = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            ConnectionsEvent::ConnectRequested { intent_id, .. } => Some(intent_id.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        connect_intents,
        vec![Some("container-intent".to_owned())],
        "旧校验被取消后只能保留容器入口的一次连接"
    );
    drop(subscription);
    runtime.block_on(tokio::task::yield_now());
}

/// Construct a host snapshot with a stable ID/revision, covering both real directory replacement and new creation scenarios.
///
/// @author kongweiguang
fn managed_host_snapshot(id: HostId, name: &str, revision: &str) -> ManagedHost {
    ManagedHost {
        id,
        group_id: None,
        name: name.to_owned(),
        note: None,
        protocol: RemoteProtocol::Ssh,
        endpoint: HostEndpoint {
            host: "sftp.example.test".to_owned(),
            port: 22,
            username: "tester".to_owned(),
        },
        authentication: None,
        authentication_mode: HostAuthenticationMode::Agent,
        rdp_password: None,
        route: HostRouteSettings::default(),
        serial: None,
        tags: Vec::new(),
        sort_order: 0,
        connect_timeout_ms: 30_000,
        keepalive_interval_ms: None,
        terminal_options: HostTerminalOptions::default(),
        sftp_options: HostSftpOptions::default(),
        rdp_display: RdpDisplayOptions::default(),
        created_at: "1".to_owned(),
        updated_at: "1".to_owned(),
        revision: ConfigRevision::from_sha256(revision.to_owned()),
    }
}

/// The response from the provider must correspond to the same host and protocol. Changes in the asynchronous directory version cannot allow the use of old snapshots for continued connections.
#[test]
fn builtin_provider_intent_and_snapshot_require_original_identity() {
    let id = HostId::new();
    let host = managed_host_snapshot(id.clone(), "fixture", "revision");
    let intent = PluginHostOpenIntent::Builtin(BuiltinHostOpenIntent {
        host_id: id.clone(),
        configuration_type: "ssh".to_owned(),
    });
    assert!(builtin_host_intent_matches(
        &intent,
        &id,
        RemoteProtocol::Ssh
    ));
    assert!(!builtin_host_intent_matches(
        &intent,
        &HostId::new(),
        RemoteProtocol::Ssh
    ));
    assert!(!builtin_host_intent_matches(
        &intent,
        &id,
        RemoteProtocol::Sftp
    ));
    assert!(!builtin_host_intent_matches(
        &PluginHostOpenIntent::Rdp {
            host_id: id.clone()
        },
        &id,
        RemoteProtocol::Ssh,
    ));
    assert!(builtin_host_snapshot_matches(
        &host,
        &id,
        RemoteProtocol::Ssh,
        &host.revision
    ));
    assert!(!builtin_host_snapshot_matches(
        &host,
        &id,
        RemoteProtocol::Sftp,
        &host.revision
    ));
    assert!(!builtin_host_snapshot_matches(
        &host,
        &id,
        RemoteProtocol::Ssh,
        &ConfigRevision::from_sha256("other".into()),
    ));
}

/// The generation of the gate that triggers the same callback as the panel callback: After saving
/// the injected row, the old receipt is discarded, and only after a new read can the directory
/// snapshot be replaced. This overwrites the newly inserted HostId and updates the existing HostId,
/// preventing the omission of list rewrites due to simply verifying that the generations are equal.
///
/// @author kongweiguang
#[test]
fn confirmed_host_save_rejects_stale_directory_read_before_fresh_read() {
    for (scenario, host_id, saved_name, saved_revision, old_name) in [
        (
            "new host",
            HostId::new(),
            "newly saved",
            "new-revision",
            None,
        ),
        (
            "updated host",
            HostId::new(),
            "updated name",
            "updated-revision",
            Some("before save"),
        ),
    ] {
        let stale_rows = old_name
            .map(|name| vec![managed_host_snapshot(host_id.clone(), name, "old-revision")])
            .unwrap_or_default();
        let mut generation = HostSnapshotReadGeneration::default();
        let old_read_generation = generation.capture();
        let mut rows = stale_rows.clone();
        let current_groups = vec![HostGroup {
            id: "current-groups".to_owned(),
            name: "Current groups".to_owned(),
            sort_order: 0,
            created_at: "1".to_owned(),
            updated_at: "1".to_owned(),
        }];
        let stale_groups = vec![HostGroup {
            id: "stale-groups".to_owned(),
            name: "Stale groups".to_owned(),
            sort_order: 0,
            created_at: "1".to_owned(),
            updated_at: "1".to_owned(),
        }];
        let mut groups = current_groups.clone();
        let current_group_revision = Some(ConfigRevision::from_sha256("current-groups".to_owned()));
        let stale_group_revision = Some(ConfigRevision::from_sha256("stale-groups".to_owned()));
        let mut group_revision = current_group_revision.clone();

        // Successfully invoke these two production helpers after completing the save operation. Then, send back the investment event and request a refresh.
        generation.invalidate_after_confirmed_save();
        let saved_host = managed_host_snapshot(host_id.clone(), saved_name, saved_revision);
        upsert_saved_host_row(&mut rows, saved_host.clone());

        assert!(
            !apply_host_snapshot_read_if_current(
                &generation,
                old_read_generation,
                &mut rows,
                &mut groups,
                &mut group_revision,
                stale_rows,
                HostGroupSnapshot {
                    groups: stale_groups,
                    revision: stale_group_revision,
                },
            ),
            "{scenario}: pre-save read must be discarded"
        );
        assert_eq!(
            rows,
            vec![saved_host.clone()],
            "{scenario}: saved row survives"
        );
        assert_eq!(
            groups, current_groups,
            "{scenario}: stale groups are discarded"
        );
        assert_eq!(group_revision, current_group_revision);

        let fresh_read_generation = generation.capture();
        let fresh_groups = vec![HostGroup {
            id: "fresh-groups".to_owned(),
            name: "Fresh groups".to_owned(),
            sort_order: 0,
            created_at: "1".to_owned(),
            updated_at: "1".to_owned(),
        }];
        let fresh_group_revision = Some(ConfigRevision::from_sha256("fresh-groups".to_owned()));
        assert!(apply_host_snapshot_read_if_current(
            &generation,
            fresh_read_generation,
            &mut rows,
            &mut groups,
            &mut group_revision,
            vec![saved_host.clone()],
            HostGroupSnapshot {
                groups: fresh_groups.clone(),
                revision: fresh_group_revision.clone(),
            },
        ));
        assert_eq!(rows, vec![saved_host], "{scenario}: fresh read is applied");
        assert_eq!(groups, fresh_groups);
        assert_eq!(group_revision, fresh_group_revision);
    }
}

/// The menu capture target only allows matching the same host and protocol as those in the current snapshot. Any changes to the protocol after reloading must be rejected.
/// @author kongweiguang
#[test]
fn connect_request_requires_current_host_protocol_match() {
    let host_id = HostId::new();
    let other_host_id = HostId::new();
    let missing_host_id = HostId::new();
    let rows = [
        (&host_id, RemoteProtocol::Ssh),
        (&other_host_id, RemoteProtocol::Telnet),
    ];

    assert!(host_rows_contain_protocol(
        rows.iter().copied(),
        &host_id,
        RemoteProtocol::Ssh
    ));
    assert!(!host_rows_contain_protocol(
        rows.iter().copied(),
        &host_id,
        RemoteProtocol::Telnet
    ));
    assert!(!host_rows_contain_protocol(
        rows.iter().copied(),
        &missing_host_id,
        RemoteProtocol::Ssh
    ));
}

/// For SFTP file selection, the action that still needs to be resumed remains unchanged. Therefore, the receipt generated during the process will not include a new ID for the same request.
/// @author kongweiguang
#[test]
fn sftp_started_event_preserves_request_id_when_pending_action_is_resumed() {
    let request_id = uuid::Uuid::new_v4().to_string();
    let action = PendingAction::Sftp {
        endpoint: FileEndpoint::remote(HostId::new(), "/")
            .expect("test remote endpoint should be valid"),
        request_id: request_id.clone(),
    };
    let resumed_action = action.clone();
    let expected = Some(ConnectionsEvent::SftpOpenStarted { request_id });

    assert_eq!(action.sftp_started_event(), expected);
    assert_eq!(resumed_action.sftp_started_event(), expected);
}

/// The external credentials used by TransferTab continue to use the same request identity. This makes it easier for Root to insert results behind the scenes, after the user has navigated to another page.
/// @author kongweiguang
#[test]
fn sftp_transfer_tab_started_event_preserves_request_id() {
    let request_id = uuid::Uuid::new_v4().to_string();
    let action = PendingAction::SftpTransferTab {
        request_id: request_id.clone(),
        endpoint: FileEndpoint::remote(HostId::new(), "/")
            .expect("test remote endpoint should be valid"),
        title: "Transfer".to_owned(),
    };

    assert_eq!(
        action.sftp_started_event(),
        Some(ConnectionsEvent::SftpTransferTabOpenStarted { request_id })
    );
}

/// The “picker” receipt binding process is still the original one. Independent SFTP operations are not affected by any historical configuration options. SSH still respects the user’s decisions to disable certain features.
/// @author kongweiguang
#[test]
fn sftp_host_creation_receipt_is_scoped_and_capability_checked() {
    let host_id = HostId::new();
    assert_eq!(
        sftp_host_creation_saved_event(None, host_id.clone(), RemoteProtocol::Sftp, true,),
        None
    );

    assert_eq!(
        sftp_host_creation_saved_event(
            Some("picker-flow".to_owned()),
            host_id.clone(),
            RemoteProtocol::Sftp,
            true,
        ),
        Some(ConnectionsEvent::SftpHostCreationSaved {
            request_id: "picker-flow".to_owned(),
            host_id: host_id.clone(),
            can_open_sftp: true,
        })
    );
    assert!(host_sftp_capable(RemoteProtocol::Sftp, false));
    assert!(!host_sftp_capable(RemoteProtocol::Ssh, false));
    assert!(!host_sftp_capable(RemoteProtocol::Rdp, true));
    assert!(host_sftp_capable(RemoteProtocol::Ssh, true));
}

/// The host is selected for normal display purposes; the complete directory is presented independently in the left-side navigation panel.
///
/// @author kongweiguang
#[test]
fn host_presentation_has_no_duplicate_directory_mode() {
    let mut presentation = ConnectionsPresentation::default();

    assert_eq!(presentation, ConnectionsPresentation::HostSelection);

    presentation.show_host_selection();
    assert_eq!(presentation, ConnectionsPresentation::HostSelection);
}

/// Group editing does not stop due to host selection. When it ends, everything returns to the normal display state, and the original workspace is restored by Root generation.
///
/// @author kongweiguang
#[test]
fn group_rename_uses_full_width_mode_and_returns_to_selection() {
    let mut presentation = ConnectionsPresentation::default();

    presentation.show_group_editor();
    assert!(presentation.shows_group_editor());
    presentation.show_host_selection();
    assert!(presentation.shows_group_editor());
    presentation.finish_group_editor();
    assert_eq!(presentation, ConnectionsPresentation::HostSelection);

    presentation.show_group_editor();
    presentation.show_host_selection();
    assert!(presentation.shows_group_editor());
    presentation.finish_group_editor();
    assert_eq!(presentation, ConnectionsPresentation::HostSelection);
}

/// Save failed or old group notifications cannot be closed while the draft status remains active. Editing can only be completed once successful notifications after renaming have been processed.
///
/// @author kongweiguang
#[test]
fn group_editor_failure_and_stale_receipt_preserve_current_draft() {
    assert!(!ConnectionsPanel::should_finish_group_editor(
        false,
        true,
        Some("servers"),
        Some("servers"),
        "Servers",
        "Servers"
    ));
    assert!(!ConnectionsPanel::should_finish_group_editor(
        true,
        true,
        Some("old-group"),
        Some("new-group"),
        "Old",
        "New"
    ));
    assert!(!ConnectionsPanel::should_finish_group_editor(
        true,
        false,
        Some("servers"),
        Some("servers"),
        "Servers",
        "Servers"
    ));
    assert!(ConnectionsPanel::should_finish_group_editor(
        true,
        true,
        None,
        None,
        "New group",
        "New group"
    ));
    assert!(!ConnectionsPanel::should_finish_group_editor(
        true,
        true,
        None,
        None,
        "Old draft",
        "Newer draft"
    ));
}

/// The successful receipts from ordinary or early refresh operations cannot confirm unknown saves;
/// explicit verification failures still result in the gate remaining closed. Users can only be
/// relieved of the gate restriction, but this does not prove that the previous transaction was
/// successful.
/// @author kongweiguang
#[test]
fn ordinary_or_early_reload_does_not_advance_unknown_group_save() {
    assert_eq!(
        group_save_reconciliation_after_readback(
            Some(GroupSaveReconciliation::NeedsReadback),
            false,
            false,
        ),
        Some(GroupSaveReconciliation::NeedsReadback)
    );
    assert_eq!(
        group_save_reconciliation_after_readback(
            Some(GroupSaveReconciliation::NeedsReadback),
            true,
            false,
        ),
        Some(GroupSaveReconciliation::NeedsReadback)
    );
    assert_eq!(
        group_save_reconciliation_after_readback(
            Some(GroupSaveReconciliation::NeedsReadback),
            false,
            true,
        ),
        Some(GroupSaveReconciliation::NeedsReadback)
    );
    assert_eq!(
        group_save_reconciliation_after_readback(
            Some(GroupSaveReconciliation::NeedsReadback),
            true,
            true,
        ),
        Some(GroupSaveReconciliation::AwaitingUserDecision)
    );
    assert_eq!(
        group_save_reconciliation_after_acknowledgement(
            Some(GroupSaveReconciliation::AwaitingUserDecision),
            false,
        ),
        Some(GroupSaveReconciliation::AwaitingUserDecision)
    );
    assert_eq!(
        group_save_reconciliation_after_acknowledgement(
            Some(GroupSaveReconciliation::AwaitingUserDecision),
            true,
        ),
        None
    );
}

/// The verification only displays the facts related to the draft. Long lists are limited in length, and items with the same name will not be considered as successful from previous attempts.
/// @author kongweiguang
#[test]
fn group_save_review_facts_are_relevant_and_bounded() {
    let groups = (0..5)
        .map(|index| HostGroup {
            id: format!("id-{index}"),
            name: if index < 4 { "Servers" } else { "Other" }.to_owned(),
            sort_order: index,
            created_at: "1".to_owned(),
            updated_at: "1".to_owned(),
        })
        .collect::<Vec<_>>();

    let renamed = group_save_review_facts(&groups, Some("id-1"), "Servers");
    assert!(renamed.contains("id-1 · Servers"));
    assert!(!renamed.contains("id-2 · Servers"));

    let missing = group_save_review_facts(&groups, Some("removed"), "Servers");
    assert!(missing.contains("removed"));
    assert!(missing.contains("was not found") || missing.contains("未找到"));

    let created = group_save_review_facts(&groups, None, "servers");
    assert!(created.contains("id-0 · Servers"));
    assert!(created.contains("id-2 · Servers"));
    assert!(created.contains("1 more"));
    assert!(
        created.contains("not proof of prior save success")
            || created.contains("不代表上次保存成功")
    );

    let not_found = group_save_review_facts(&groups, None, "New group");
    assert!(not_found.contains("New group"));
    assert!(not_found.contains("No group named") || not_found.contains("未找到"));
}

/// If the new baseline version is missing, or if the edited version remains unchanged, only the draft version can be retained. Candidate and third-party versions will be processed separately.
/// @author kongweiguang
#[test]
fn unknown_host_save_readback_requires_explicit_evidence_before_retry_or_adoption() {
    let host_id = HostId::new();
    let baseline = managed_host_snapshot(host_id.clone(), "before", "baseline");
    let mut candidate = host_draft_from_managed_host(&baseline);
    candidate.name = "requested".to_owned();
    let edit_recovery = PendingHostSaveRecovery {
        host_id: host_id.clone(),
        candidate: candidate.clone(),
        baseline_revision: Some(baseline.revision.clone()),
        credential_changes: Vec::new(),
        credential_cleanup: None,
    };

    assert_eq!(
        host_save_readback_decision(&edit_recovery, Some(&baseline)),
        HostSaveReadbackDecision::ConfirmedUnsubmitted
    );

    let committed = managed_host_snapshot(host_id.clone(), "requested", "committed");
    assert_eq!(
        host_save_readback_decision(&edit_recovery, Some(&committed)),
        HostSaveReadbackDecision::ConfirmedCommitted
    );

    let third_party = managed_host_snapshot(host_id.clone(), "external", "external-revision");
    assert_eq!(
        host_save_readback_decision(&edit_recovery, Some(&third_party)),
        HostSaveReadbackDecision::RequiresAdoption
    );

    let new_id = HostId::new();
    let mut new_candidate = host_draft_from_managed_host(&managed_host_snapshot(
        new_id.clone(),
        "new host",
        "unused-baseline",
    ));
    new_candidate.id = Some(new_id.clone());
    let new_recovery = PendingHostSaveRecovery {
        host_id: new_id,
        candidate: new_candidate,
        baseline_revision: None,
        credential_changes: Vec::new(),
        credential_cleanup: None,
    };
    assert_eq!(
        host_save_readback_decision(&new_recovery, None),
        HostSaveReadbackDecision::ConfirmedUnsubmitted
    );
}

/// Even if the reference to the private key/password changes to a new value, the UI cannot ensure that the ciphertext corresponds exactly to the original plaintext input. Users are therefore required to perform a rechecking process.
/// @author kongweiguang
#[test]
fn unknown_host_save_with_replaced_credential_requires_adoption() {
    let host_id = HostId::new();
    let old_reference = CredentialRef::new("vault/old-reference").unwrap();
    let new_reference = CredentialRef::new("vault/new-reference").unwrap();
    let mut baseline = managed_host_snapshot(host_id.clone(), "before", "baseline");
    baseline.authentication_mode = HostAuthenticationMode::Password;
    baseline.authentication = Some(SshAuthentication::Password {
        secret: old_reference,
    });
    let mut candidate = host_draft_from_managed_host(&baseline);
    candidate.name = "requested".to_owned();
    let recovery = PendingHostSaveRecovery {
        host_id: host_id.clone(),
        candidate,
        baseline_revision: Some(baseline.revision),
        credential_changes: vec![(
            kerminal_application::connections::management::HostCredentialSlot::TargetPassword,
            HostCredentialRecoveryAction::Replace,
        )],
        credential_cleanup: None,
    };
    let mut readback = managed_host_snapshot(host_id, "requested", "committed");
    readback.authentication_mode = HostAuthenticationMode::Password;
    readback.authentication = Some(SshAuthentication::Password {
        secret: new_reference,
    });

    assert_eq!(
        host_save_readback_decision(&recovery, Some(&readback)),
        HostSaveReadbackDecision::RequiresAdoption
    );
}

/// The recovery confirmation page only displays information related to the most recent regular connections with the same ID. Information regarding the vault is not included in the UI summary.
/// @author kongweiguang
#[test]
fn unknown_host_save_readback_summary_is_generation_scoped_and_non_secret() {
    let host_id = HostId::new();
    let mut host = managed_host_snapshot(host_id.clone(), "readback host", "revision");
    host.note = Some("current note".to_owned());
    host.authentication_mode = HostAuthenticationMode::Password;
    host.authentication = Some(SshAuthentication::Password {
        secret: CredentialRef::new("vault/private-ref").unwrap(),
    });
    let readback = HostSaveReadback {
        generation: 9,
        host_id: host_id.clone(),
        host: Some(host),
        decision: HostSaveReadbackDecision::RequiresAdoption,
    };

    let summary = host_save_readback_summary(&readback, 9, &host_id).unwrap();
    assert!(summary.exists);
    assert_eq!(summary.host_id, host_id.to_string());
    assert_eq!(summary.name.as_deref(), Some("readback host"));
    assert_eq!(summary.protocol, Some(RemoteProtocol::Ssh));
    assert_eq!(summary.host.as_deref(), Some("sftp.example.test"));
    assert_eq!(summary.port, Some(22));
    assert_eq!(summary.username.as_deref(), Some("tester"));
    assert_eq!(summary.note.as_deref(), Some("current note"));
    assert!(!format!("{summary:?}").contains("vault/private-ref"));
    assert!(host_save_readback_summary(&readback, 8, &host_id).is_none());
    assert!(host_save_readback_summary(&readback, 9, &HostId::new()).is_none());

    let missing = HostSaveReadback {
        generation: 10,
        host_id: host_id.clone(),
        host: None,
        decision: HostSaveReadbackDecision::RequiresAdoption,
    };
    let missing_summary = host_save_readback_summary(&missing, 10, &host_id).unwrap();
    assert!(!missing_summary.exists);
    assert!(missing_summary.name.is_none());
}

/// Only the most recent explicit read-back of the receipt related to HostId can change the recovery status. The entry override must continue to be intercepted by the unknown gate.
/// @author kongweiguang
#[test]
fn unknown_host_save_blocks_replacement_and_rejects_late_readback() {
    let host_id = HostId::new();
    let recovery = PendingHostSaveRecovery {
        host_id: host_id.clone(),
        candidate: host_draft_from_managed_host(&managed_host_snapshot(
            host_id.clone(),
            "candidate",
            "baseline",
        )),
        baseline_revision: None,
        credential_changes: Vec::new(),
        credential_cleanup: None,
    };

    assert!(host_editor_replacement_blocked(false, true, true));
    assert!(host_editor_replacement_blocked(true, false, false));
    assert!(!host_editor_replacement_blocked(false, false, false));
    assert!(host_save_readback_matches_pending(
        8,
        8,
        true,
        Some(&recovery),
        &host_id,
    ));
    assert!(!host_save_readback_matches_pending(
        7,
        8,
        true,
        Some(&recovery),
        &host_id,
    ));
    assert!(!host_save_readback_matches_pending(
        8,
        8,
        false,
        Some(&recovery),
        &host_id,
    ));
    assert!(!host_save_readback_matches_pending(
        8,
        8,
        true,
        Some(&recovery),
        &HostId::new(),
    ));
}

/// Conflict rereading is only available when there are stable targets available, and there are no savepoints, detection operations, or other transactions occurring at the same time.
/// @author kongweiguang
#[test]
fn conflicted_editor_reload_gate_requires_current_conflict_target_and_idle_state() {
    assert!(conflict_editor_reload_enabled(true, true, false));
    assert!(!conflict_editor_reload_enabled(false, true, false));
    assert!(!conflict_editor_reload_enabled(true, false, false));
    assert!(!conflict_editor_reload_enabled(true, true, true));
}

/// The confirmation or reading phase prohibits any other actions, to prevent effective conflict reports from overwriting the data that has been entered later.
/// @author kongweiguang
#[test]
fn conflicted_editor_reload_blocks_mutations_until_cancelled_or_finished() {
    assert!(!conflict_reload_blocks_editor_mutation(false, false));
    assert!(conflict_reload_blocks_editor_mutation(true, false));
    assert!(conflict_reload_blocks_editor_mutation(false, true));
    assert!(conflict_reload_blocks_editor_mutation(true, true));
}

/// Remote conflict reading only accepts return receipts that are still bound to the original HostId.
/// @author kongweiguang
#[test]
fn conflicted_editor_reload_rejects_late_or_retargeted_remote_readback() {
    let host_id = HostId::new();
    let target = ConflictReloadTarget::Remote(host_id.clone());
    assert!(conflict_reload_response_matches(
        4,
        4,
        Some(&target),
        &ConflictReloadTarget::Remote(host_id.clone()),
    ));
    assert!(!conflict_reload_response_matches(
        3,
        4,
        Some(&target),
        &ConflictReloadTarget::Remote(host_id.clone()),
    ));
    assert!(!conflict_reload_response_matches(
        4,
        4,
        Some(&target),
        &ConflictReloadTarget::Remote(HostId::new()),
    ));
    assert!(!conflict_reload_response_matches(
        4,
        4,
        None,
        &ConflictReloadTarget::Remote(host_id),
    ));
}

/// The saved events include precise remote or local IDs, allowing the Root to select the appropriate navigation options.
/// @author kongweiguang
#[test]
fn saved_selection_event_preserves_host_and_profile_identity() {
    let host_id = HostId::new();
    assert_eq!(
        saved_selection_event(SavedSelectionTarget::Host(host_id.clone())),
        ConnectionsEvent::HostSaved { host_id },
    );
    assert_eq!(
        saved_selection_event(SavedSelectionTarget::LocalProfile("profile-1".to_owned())),
        ConnectionsEvent::LocalProfileSaved {
            profile_id: "profile-1".to_owned(),
        },
    );
}

/// Assemble the remote host with valid revisions, so that the confirmation status of deletion can be reused after regression.
///
/// @author kongweiguang
fn deletion_test_host(name: &str) -> ManagedHost {
    ManagedHost {
        id: HostId::new(),
        group_id: None,
        name: name.to_owned(),
        note: None,
        protocol: RemoteProtocol::Ssh,
        endpoint: HostEndpoint {
            host: "fixture.example.test".into(),
            port: 22,
            username: "tester".into(),
        },
        authentication: None,
        authentication_mode: HostAuthenticationMode::Agent,
        rdp_password: None,
        route: HostRouteSettings::default(),
        serial: None,
        tags: Vec::new(),
        sort_order: 0,
        connect_timeout_ms: 12_000,
        keepalive_interval_ms: None,
        terminal_options: HostTerminalOptions::default(),
        sftp_options: HostSftpOptions::default(),
        rdp_display: RdpDisplayOptions::default(),
        created_at: "1".into(),
        updated_at: "1".into(),
        revision: ConfigRevision::from_sha256(format!("{name}-revision")),
    }
}

/// For the delete confirmation render, directly use the pending target row. After the selected_host
/// changes, the Root active status must remain consistent with that of the panel layer. It is not
/// allowed for the active=true status to exist while the confirmation layer is empty.
///
/// @author kongweiguang
#[gpui_kit::test]
fn host_deletion_confirmation_uses_pending_row_after_selection_drift(app: &mut TestAppContext) {
    let deleting = deletion_test_host("delete-target");
    let other = deletion_test_host("other-host");
    let (_runtime, panel, visual) = super::connections_editor_dirty_tests::fixture(
        app,
        vec![deleting.clone(), other.clone()],
        Vec::new(),
    );
    visual.update(|window, app| {
        panel.update(app, |panel, cx| {
            panel.selected_host = Some(other.id.clone());
            panel.pending_host_deletion = Some(super::PendingHostDeletion {
                host_id: deleting.id.clone(),
                revision: deleting.revision.clone(),
                error: None,
            });
            assert!(panel.host_deletion_confirmation_visible());
            assert!(panel.root_confirmation_active());
            cx.notify();
        });
        window.draw(app).clear(app);
        let id: gpui_kit::ElementId = "connections-delete-host-confirmation".into();
        assert!(
            gpui_kit::base::test_support::snapshots(window)
                .into_iter()
                .any(|node| node.visible() && node.path().contains(&id)),
            "pending row must render even when selection drifted"
        );
    });
}

/// The new snapshot after reading back no longer includes the pending and confirmed layers that
/// must be cleaned up before exiting. When submitting, the pending state is retained, but a visible
/// prompt is displayed, and the process is finalized by the receipt.
///
/// @author kongweiguang
#[gpui_kit::test]
fn deletion_confirmation_reconciles_targets_removed_by_reload(app: &mut TestAppContext) {
    let deleting = deletion_test_host("delete-target");
    let group = HostGroup {
        id: "fixture-group".into(),
        name: "测试分组".into(),
        sort_order: 0,
        created_at: "1".into(),
        updated_at: "1".into(),
    };
    let (_runtime, panel, visual) =
        super::connections_editor_dirty_tests::fixture(app, vec![deleting.clone()], vec![group]);
    visual.update(|window, app| {
        panel.update(app, |panel, cx| {
            panel.selected_host = Some(deleting.id.clone());
            panel.pending_host_deletion = Some(super::PendingHostDeletion {
                host_id: deleting.id.clone(),
                revision: deleting.revision.clone(),
                error: None,
            });
            panel.pending_group_deletion = Some(super::PendingGroupDeletion {
                group_id: "fixture-group".into(),
                revision: ConfigRevision::from_sha256("fixture-groups".into()),
                delete_hosts: true,
                error: None,
            });
            assert!(panel.root_confirmation_active());

            // Simulated a successful reload process, but both the expected new rows/groups and targets were not present in the results.
            panel.rows.clear();
            panel.groups.clear();
            let status = panel.reconcile_pending_deletions_after_reload(cx);
            assert!(panel.pending_host_deletion.is_none());
            assert!(panel.pending_group_deletion.is_none());
            assert!(!panel.root_confirmation_active());
            assert!(!panel.has_pending_deletion_confirmation());
            assert!(
                status
                    .as_ref()
                    .is_some_and(|status| status.contains("已取消删除确认")
                        || status.contains("was cancelled")),
                "removed targets must surface an explicit cancellation"
            );
            panel.status = status;
            cx.notify();
        });
        assert!(
            panel.read(app).quit_block_reason(app).is_none(),
            "removed deletion targets must not block quit"
        );
        window.draw(app).clear(app);
        for selector in [
            "connections-delete-host-confirmation",
            "rr-connections-delete-host-card",
        ] {
            let id: gpui_kit::ElementId = selector.into();
            assert!(
                !gpui_kit::base::test_support::snapshots(window)
                    .into_iter()
                    .any(|node| node.visible() && node.path().contains(&id)),
                "removed target must not leave an invisible confirmation layer: {selector}"
            );
        }
    });

    let other = deletion_test_host("other-host");
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.pending_host_deletion = Some(super::PendingHostDeletion {
                host_id: other.id.clone(),
                revision: other.revision.clone(),
                error: None,
            });
            panel.configuration_mutation_busy = true;
            panel.rows.clear();
            let status = panel.reconcile_pending_deletions_after_reload(cx);
            assert!(
                panel.pending_host_deletion.is_some(),
                "in-flight submit must retain its pending snapshot"
            );
            assert!(
                status
                    .as_ref()
                    .is_some_and(|status| status.contains("仍在核对")
                        || status.contains("still being confirmed")),
                "retained pending must explain why it stays"
            );
            panel.configuration_mutation_busy = false;
        });
    });
}

/// Cancel: It is necessary to provide a clear status when canceling the deletion. When submitting, keep the confirmation and indicate that it cannot be canceled.
///
/// @author kongweiguang
#[gpui_kit::test]
fn escape_deletion_confirmation_reports_cancellation_or_in_flight_reason(app: &mut TestAppContext) {
    let host = deletion_test_host("delete-target");
    let (_runtime, panel, visual) =
        super::connections_editor_dirty_tests::fixture(app, vec![host.clone()], Vec::new());
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.pending_host_deletion = Some(super::PendingHostDeletion {
                host_id: host.id.clone(),
                revision: host.revision.clone(),
                error: None,
            });
            panel.cancel_pending_deletion_confirmation(cx);
            assert!(panel.pending_host_deletion.is_none());
            assert!(
                panel
                    .status
                    .as_ref()
                    .is_some_and(|status| status.contains("已取消")
                        || status.contains("cancelled")),
                "escape must report the cancellation"
            );

            panel.pending_host_deletion = Some(super::PendingHostDeletion {
                host_id: host.id.clone(),
                revision: host.revision.clone(),
                error: None,
            });
            panel.configuration_mutation_busy = true;
            panel.cancel_pending_deletion_confirmation(cx);
            assert!(
                panel.pending_host_deletion.is_some(),
                "in-flight deletion confirmation must be retained"
            );
            assert!(
                panel
                    .status
                    .as_ref()
                    .is_some_and(|status| status.contains("不能取消")
                        || status.contains("cannot be cancelled")),
                "in-flight escape must explain why it cannot cancel"
            );
            panel.configuration_mutation_busy = false;
        });
    });
}

/// When confirming group deletion, all hosts within the group are automatically deleted (including those located remotely and local/plugin hosts). However, it is also possible to choose to delete only the groups themselves.
///
/// @author kongweiguang
#[gpui_kit::test]
fn group_deletion_confirmation_defaults_to_cascade_and_counts_all_member_types(
    app: &mut TestAppContext,
) {
    let mut remote = deletion_test_host("remote-in-group");
    remote.group_id = Some("ops".into());
    let group = HostGroup {
        id: "ops".into(),
        name: "运维组".into(),
        sort_order: 0,
        created_at: "1".into(),
        updated_at: "1".into(),
    };
    let (_runtime, panel, visual) =
        super::connections_editor_dirty_tests::fixture(app, vec![remote], vec![group]);
    visual.update(|window, app| {
        panel.update(app, |panel, cx| {
            panel.group_revision = Some(ConfigRevision::from_sha256("ops-rev".into()));
            panel.extra_group_memberships = vec!["ops".into()];
            assert_eq!(panel.affected_hosts_in_group("ops"), 2);

            panel.request_delete_group("ops", cx);
            let pending = panel
                .pending_group_deletion
                .as_ref()
                .expect("group deletion should be pending");
            assert!(
                pending.delete_hosts,
                "group deletion must default to deleting hosts inside the group"
            );
        });
        window.draw(app).clear(app);
        let checkbox_id: gpui_kit::ElementId = "connections-delete-group-include-hosts".into();
        assert!(
            gpui_kit::base::test_support::snapshots(window)
                .into_iter()
                .any(|node| node.visible() && node.path().contains(&checkbox_id)),
            "non-empty group deletion confirmation must render the cascade checkbox"
        );

        panel.update(app, |panel, cx| {
            panel.set_group_deletion_include_hosts(false, cx);
            assert!(
                !panel
                    .pending_group_deletion
                    .as_ref()
                    .expect("pending remains")
                    .delete_hosts
            );

            // When a deletion request has already been confirmed and is being initiated again, the second deletion request must be intercepted by the gate. No additional popovers should be displayed.
            panel.request_delete_host(&panel.rows[0].id.clone(), cx);
            assert!(
                panel.pending_host_deletion.is_none(),
                "must not stack a host deletion confirmation on top of group deletion"
            );
            assert!(
                panel.pending_group_deletion.is_some(),
                "existing group deletion confirmation must remain intact"
            );
        });
    });
}

/// When the panel is refreshing or caching data that does not include the newly created group,
/// right-click to delete it. You must wait for the latest snapshot before opening the confirmation
/// card. Do not use the old cache, as it may lead to an error message stating "Group no longer
/// exists".
///
/// @author kongweiguang
#[gpui_kit::test]
fn group_deletion_waits_for_fresh_reload_when_cache_is_stale(app: &mut TestAppContext) {
    use std::sync::Arc;

    use async_trait::async_trait;
    use kerminal_application::{
        AppError, AppResult, ApplicationTaskExecutor,
        connections::management::{
            HostDocumentRevision, HostDraft, HostGroupDeletionReceipt, HostGroupDraft,
            HostManagementRepository, HostManagementService,
        },
    };
    use kerminal_domain::preferences::{ConfigurationMode, ConfigurationRecoveryState};

    struct VersionedGroupRepo {
        hosts: Vec<ManagedHost>,
        groups: Vec<HostGroup>,
        revision: ConfigRevision,
    }

    #[async_trait]
    impl HostManagementRepository for VersionedGroupRepo {
        async fn ensure_host_writable(&self) -> AppResult<()> {
            Ok(())
        }
        async fn list_hosts(&self) -> AppResult<std::sync::Arc<[ManagedHost]>> {
            Ok(std::sync::Arc::from(self.hosts.clone()))
        }
        async fn load_host(&self, host_id: &HostId) -> AppResult<Option<ManagedHost>> {
            Ok(self.hosts.iter().find(|host| &host.id == host_id).cloned())
        }
        async fn save_host(
            &self,
            _: HostId,
            _: HostDraft,
            _: Option<ConfigRevision>,
        ) -> AppResult<ManagedHost> {
            Err(AppError::unsupported("not used"))
        }
        async fn delete_host(&self, _: &HostId, _: &ConfigRevision) -> AppResult<ManagedHost> {
            Err(AppError::unsupported("not used"))
        }
        async fn load_groups(&self) -> AppResult<HostGroupSnapshot> {
            Ok(HostGroupSnapshot {
                groups: self.groups.clone(),
                revision: Some(self.revision.clone()),
            })
        }
        async fn save_group(
            &self,
            _: HostGroupDraft,
            _: Option<ConfigRevision>,
        ) -> AppResult<HostGroupSnapshot> {
            Err(AppError::unsupported("not used"))
        }
        async fn delete_group_and_reassign(
            &self,
            _: String,
            _: Option<String>,
            _: ConfigRevision,
            _: Vec<HostDocumentRevision>,
        ) -> AppResult<HostGroupDeletionReceipt> {
            Err(AppError::unsupported("not used"))
        }
    }

    app.update(gpui_kit::init);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let mut remote = deletion_test_host("fresh-member");
    remote.group_id = Some("fresh-group".into());
    let group = HostGroup {
        id: "fresh-group".into(),
        name: "新建分组".into(),
        sort_order: 0,
        created_at: "1".into(),
        updated_at: "1".into(),
    };
    let service = HostManagementService::new(Arc::new(VersionedGroupRepo {
        hosts: vec![remote],
        groups: vec![group],
        revision: ConfigRevision::from_sha256("fresh-rev".into()),
    }));
    let (panel, visual) = app.add_window_view(|window, cx| {
        ConnectionsPanel::new(
            service,
            None,
            executor,
            ConfigurationRecoveryState {
                mode: ConfigurationMode::ReadWrite,
                issues: Vec::new(),
            },
            window,
            cx,
        )
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            // After simulating the creation of a group, the ConnectionsPanel still does not have access to the latest snapshot of that moment.
            panel.groups.clear();
            panel.group_revision = None;
            panel.request_delete_group("fresh-group", cx);
            assert!(
                panel.pending_group_deletion.is_none(),
                "confirmation waits for the fresh reload to finish"
            );
        });
    });
    for _ in 0..8 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|_, app| {
        let panel = panel.read(app);
        let pending = panel
            .pending_group_deletion
            .as_ref()
            .expect("fresh reload must open the deferred group deletion confirmation");
        assert_eq!(pending.group_id, "fresh-group");
        assert!(pending.delete_hosts);
        assert_eq!(panel.affected_hosts_in_group("fresh-group"), 1);
    });
}

/// Group deletion is triggered when the earlier round of directory refreshes is still in progress.
/// Queries that need to delete groups must wait for the new queued refreshes to complete before the
/// deletion can be performed. This prevents false reports indicating that the group no longer
/// exists due to premature consumption by the old snapshot. Additionally, group editing and
/// duplicate deletions are prevented during the verification/deletion process.
///
/// @author kongweiguang
#[gpui_kit::test]
fn pending_delete_lookup_waits_for_queued_reload_and_guards_mutations(app: &mut TestAppContext) {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use async_trait::async_trait;
    use kerminal_application::{
        AppError, AppResult, ApplicationTaskExecutor,
        connections::management::{
            HostDocumentRevision, HostDraft, HostGroupDeletionReceipt, HostGroupDraft,
            HostManagementRepository, HostManagementService,
        },
    };
    use kerminal_domain::preferences::{ConfigurationMode, ConfigurationRecoveryState};

    struct StaleThenFreshGroupRepo {
        calls: AtomicUsize,
        first_load_gate: Arc<tokio::sync::Notify>,
        fresh_group: HostGroup,
        revision: ConfigRevision,
    }

    #[async_trait]
    impl HostManagementRepository for StaleThenFreshGroupRepo {
        async fn ensure_host_writable(&self) -> AppResult<()> {
            Ok(())
        }
        async fn list_hosts(&self) -> AppResult<std::sync::Arc<[ManagedHost]>> {
            Ok(std::sync::Arc::from([]))
        }
        async fn load_host(&self, _: &HostId) -> AppResult<Option<ManagedHost>> {
            Ok(None)
        }
        async fn save_host(
            &self,
            _: HostId,
            _: HostDraft,
            _: Option<ConfigRevision>,
        ) -> AppResult<ManagedHost> {
            Err(AppError::unsupported("not used"))
        }
        async fn delete_host(&self, _: &HostId, _: &ConfigRevision) -> AppResult<ManagedHost> {
            Err(AppError::unsupported("not used"))
        }
        async fn load_groups(&self) -> AppResult<HostGroupSnapshot> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                // The first refresh request is sent before the group is created, and the response is received later on.
                self.first_load_gate.notified().await;
                Ok(HostGroupSnapshot {
                    groups: Vec::new(),
                    revision: Some(ConfigRevision::from_sha256("rev-old".into())),
                })
            } else {
                Ok(HostGroupSnapshot {
                    groups: vec![self.fresh_group.clone()],
                    revision: Some(self.revision.clone()),
                })
            }
        }
        async fn save_group(
            &self,
            _: HostGroupDraft,
            _: Option<ConfigRevision>,
        ) -> AppResult<HostGroupSnapshot> {
            Err(AppError::unsupported("not used"))
        }
        async fn delete_group_and_reassign(
            &self,
            _: String,
            _: Option<String>,
            _: ConfigRevision,
            _: Vec<HostDocumentRevision>,
        ) -> AppResult<HostGroupDeletionReceipt> {
            Err(AppError::unsupported("not used"))
        }
    }

    app.update(gpui_kit::init);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let gate = Arc::new(tokio::sync::Notify::new());
    let fresh_group = HostGroup {
        id: "race-group".into(),
        name: "竞态分组".into(),
        sort_order: 0,
        created_at: "1".into(),
        updated_at: "1".into(),
    };
    let hosts = HostManagementService::new(Arc::new(StaleThenFreshGroupRepo {
        calls: AtomicUsize::new(0),
        first_load_gate: gate.clone(),
        fresh_group,
        revision: ConfigRevision::from_sha256("rev-new".into()),
    }));
    let (panel, visual) = app.add_window_view(|window, cx| {
        ConnectionsPanel::new(
            hosts,
            None,
            executor,
            ConfigurationRecoveryState {
                mode: ConfigurationMode::ReadWrite,
                issues: Vec::new(),
            },
            window,
            cx,
        )
    });
    // The driver becomes suspended at first_load_gate after the first reload (call=0). At this time, panel.loading remains true.
    for _ in 0..4 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|window, app| {
        panel.update(app, |panel, cx| {
            assert!(panel.loading, "initial stale reload must be in flight");
            panel.request_delete_group("race-group", cx);
            assert!(panel.has_active_or_pending_deletion());
            // The creation of a group or another deletion request must be rejected by the gate.
            assert!(
                !panel.begin_create_group(window, cx),
                "group creation must be blocked while a delete lookup is pending"
            );
            panel.request_delete_host(&HostId::new(), cx);
            assert!(panel.pending_host_deletion.is_none());
        });
    });
    // Release the old snapshot (call=0). It must trigger the new snapshot in the queue (call=1), and finally, the confirmation card can be successfully opened.
    gate.notify_one();
    for _ in 0..16 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|window, app| {
        let panel_ref = panel.read(app);
        let pending = panel_ref
            .pending_group_deletion
            .as_ref()
            .expect("queued fresh reload must resolve deferred group deletion");
        assert_eq!(pending.group_id, "race-group");
        assert_eq!(
            pending.revision,
            ConfigRevision::from_sha256("rev-new".into())
        );

        // By the way, when local deletion and submission are in progress, a clear status message is provided through the unified cancel_root_confirmation process, and the operation is not canceled.
        panel.update(app, |panel, cx| {
            panel.pending_group_deletion = None;
            panel.local_hosts.pending_delete =
                Some(kerminal_application::preferences::VersionedProfile {
                    profile: kerminal_domain::preferences::TerminalProfile {
                        id: "local-busy".into(),
                        name: "本地忙碌".into(),
                        shell: "pwsh".into(),
                        args: Vec::new(),
                        cwd: None,
                        env: std::collections::BTreeMap::new(),
                        is_default: false,
                        sidebar_group_id: None,
                        sort_order: 0,
                        created_at: "1".into(),
                        updated_at: "1".into(),
                    },
                    revision: ConfigRevision::from_sha256("rev-local".into()),
                });
            panel.local_hosts.saving = true;
            panel.status = None;
            panel.cancel_root_confirmation(window, cx);
            assert!(
                panel.local_hosts.pending_delete.is_some(),
                "saving local host deletion must not be cancelled"
            );
            assert!(
                panel.status.as_ref().is_some_and(|status| {
                    status.contains("不能取消") || status.contains("cannot be cancelled")
                }),
                "cancel_root_confirmation must report why saving local deletion stayed open"
            );
            panel.local_hosts.saving = false;
        });
    });
}
