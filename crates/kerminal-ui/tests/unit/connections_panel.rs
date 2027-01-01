//! 连接面板详情与独立管理目录的展示模式回归。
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

/// 无认证保存门禁允许无秘密输入；普通密码留空仍被拦截，避免把 NoAuth 当成缺凭据。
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

/// 粘贴密钥在 Vault 写入前没有引用；预校验必须同时考虑待写入材料与明确清除意图。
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

/// 关闭统一表单必须汇总远程与本地主机缓存草稿，远程未知结果也不能静默丢弃。
/// @author kongweiguang
#[test]
fn unified_editor_discard_gate_aggregates_both_cached_forms_and_unknown_remote_save() {
    assert!(unified_editor_requires_discard(true, false, false));
    assert!(unified_editor_requires_discard(false, true, false));
    assert!(unified_editor_requires_discard(false, false, true));
    assert!(!unified_editor_requires_discard(false, false, false));
}

/// 本地脏导航的确认继续待执行动作；统一表单取消没有导航动作时必须关闭全部编辑缓存。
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

/// 面板 Render 覆盖远端、分组、本地删除与两类外部凭据；Root prompt-only
/// overlay 只取能触发 Root 模态的本地删除和外部凭据子集，顺序与面板一致。
/// 真实 workbench prompt-only DOM 断言仍需 Root harness，见交付说明中的未覆盖项。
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

/// 在途插件主机校验持有旧请求世代；容器入口必须取消旧回调和令牌，
/// 只发出容器连接动作一次，并保留侧栏容器意图供 Root 绑定结果。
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
    // 模拟插件主机校验已经开始时捕获的世代与令牌。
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
            // 重复执行生产回调门禁：只有仍 current 时才允许再发一次连接。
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

/// 构造有稳定 ID/revision 的主机快照，覆盖真实目录替换与新建两种回执形态。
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

/// 提供方返回必须对应同一主机和协议，异步目录版本变化不能借旧快照继续连接。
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

/// 驱动与面板回调相同的代次门禁：保存注入行后旧回执被丢弃，新读取才可替换目录快照。
/// 覆盖插入新 HostId 与更新既有 HostId，避免只验证代次相等比较而遗漏列表回写。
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

        // finish_save 的成功路径调用这两个生产 helper，再发回投事件并请求刷新。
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

/// 菜单捕获目标只允许匹配当前快照中的同一主机与协议，重载后的协议变化必须拒绝。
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

/// SFTP 文件选择等待恢复的仍是原待处理动作，因此开始回执不会为同一请求生成新 ID。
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

/// TransferTab 的外部凭据重试沿用同一请求身份，便于 Root 在用户切页后仅后台插入结果。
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

/// picker 回执绑定原流程；独立 SFTP 不受历史可选开关影响，SSH 仍尊重用户禁用意图。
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

/// 主机选择对应普通展示态；完整目录由左侧导航独立承载。
///
/// @author kongweiguang
#[test]
fn host_presentation_has_no_duplicate_directory_mode() {
    let mut presentation = ConnectionsPresentation::default();

    assert_eq!(presentation, ConnectionsPresentation::HostSelection);

    presentation.show_host_selection();
    assert_eq!(presentation, ConnectionsPresentation::HostSelection);
}

/// 分组编辑不因主机选择而关闭，结束时统一回到普通展示态，由 Root generation 恢复原工作区。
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

/// 保存失败或旧组回执不得关闭当前草稿；只有同一重命名的成功回执结束编辑。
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

/// 普通或早期刷新的成功回执不能确认未知保存；显式核对失败仍保持门禁。
/// 用户确认只解除门禁，不证明上一次事务成功。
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

/// 核对只显示与草稿有关的当前事实，长列表有界且不会将同名项判定为上次成功。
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

/// 新建缺失或编辑 baseline revision 未变只允许保留草稿重试；候选和第三方版本分开处理。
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

/// 即使私钥/密码引用变成新值，UI 也不能证明密文对应本次明文输入，必须让用户采用读回。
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

/// 恢复确认页只展示同 ID 最新读回中的普通连接字段，不把 vault 引用送进 UI 摘要。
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

/// 只有同 HostId 的最新显式读回回执可改变恢复状态，入口覆盖必须继续被 unknown 门禁拦截。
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

/// 冲突重读只在存在稳定目标且无保存、探测或其它事务时开放。
/// @author kongweiguang
#[test]
fn conflicted_editor_reload_gate_requires_current_conflict_target_and_idle_state() {
    assert!(conflict_editor_reload_enabled(true, true, false));
    assert!(!conflict_editor_reload_enabled(false, true, false));
    assert!(!conflict_editor_reload_enabled(true, false, false));
    assert!(!conflict_editor_reload_enabled(true, true, true));
}

/// 确认或读取阶段禁止其它动作，以免有效的冲突回执覆盖后来输入。
/// @author kongweiguang
#[test]
fn conflicted_editor_reload_blocks_mutations_until_cancelled_or_finished() {
    assert!(!conflict_reload_blocks_editor_mutation(false, false));
    assert!(conflict_reload_blocks_editor_mutation(true, false));
    assert!(conflict_reload_blocks_editor_mutation(false, true));
    assert!(conflict_reload_blocks_editor_mutation(true, true));
}

/// 远程冲突读取只接受仍绑定原 HostId 的同代回执。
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

/// 保存确认事件携带精确远端或本地稳定 ID，Root 据此选择对应导航行。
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

/// 组装带合法 revision 的远端主机，供删除确认状态回归复用。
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

/// 删除确认渲染直接使用 pending 目标行；selected_host 漂移后 Root active 与面板层
/// 必须仍然一致，不能出现 active=true 但确认层为空。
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

/// 读回后的新快照不再包含删除目标时，必须清 pending 与确认层，并允许退出；
/// 提交在途时保留 pending 但给出可见提示，由回执收尾。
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

            // 模拟一次成功 reload 已经应用的新 rows/groups：两个目标都不在其中。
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

/// Escape 取消删除确认必须给出明确状态；提交在途时保留确认并说明不能取消。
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

/// 分组删除确认默认勾选同时删除组内全部主机（含远端与本地/插件主机），且支持切换为仅删分组。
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

            // 已有删除确认打开时，再次发起另一删除请求必须被门禁拦截，不得叠开第二个弹层。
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

/// 面板正在刷新或缓存尚未包含刚创建的分组时，右键删除必须等待最新快照再打开确认卡，
/// 不能用旧缓存误报“分组已不存在”。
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
            // 模拟创建分组后 ConnectionsPanel 尚未拿到最新快照的瞬间窗口。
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

/// 当较早的一轮目录刷新尚在途时触发分组删除，待删查询必须等到新排队的刷新真正落定，
/// 不能被旧快照提前消费而误报“分组已不存在”；且在核对/删除期间拦截分组编辑与重复删除。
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
                // 第一次刷新模拟在分组创建之前发出且较晚返回。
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
    // 驱动到首次 reload(call=0) 挂起在 first_load_gate 上，此时 panel.loading 仍为 true。
    for _ in 0..4 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    visual.update(|window, app| {
        panel.update(app, |panel, cx| {
            assert!(panel.loading, "initial stale reload must be in flight");
            panel.request_delete_group("race-group", cx);
            assert!(panel.has_active_or_pending_deletion());
            // 核对中发起创建分组或另一删除请求必须被门禁拒绝。
            assert!(
                !panel.begin_create_group(window, cx),
                "group creation must be blocked while a delete lookup is pending"
            );
            panel.request_delete_host(&HostId::new(), cx);
            assert!(panel.pending_host_deletion.is_none());
        });
    });
    // 放行旧快照(call=0)，它必须触发排队中的新快照(call=1)，最终成功打开确认卡。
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

        // 顺带验证本地删除提交在途时经统一 cancel_root_confirmation 给出明确状态提示且不取消。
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
