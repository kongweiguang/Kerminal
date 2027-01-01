//! The workspace v3 codec rejects dangerous overwrites at the application layer and preserves unknown fields.
//!
//! @author kongweiguang

use kerminal_application::workspace::{
    WorkspaceLocalMachineScope, WorkspaceMachineStatus, WorkspacePinnedContainer,
    WorkspaceSessionDocument, WorkspaceSessionInvalidReason,
};
use kerminal_domain::{
    identity::{HostId, PaneId},
    operations::{ContainerRuntime, ContainerTarget},
    workspace::TerminalLayoutNode,
};
use serde_json::{Value, json};

/// Generate the minimal document satisfying the current-version root structure so tests can focus on one boundary condition.
fn valid_document() -> Value {
    json!({
        "version": 3,
        "sidebarMachines": [],
        "terminalPanes": [],
        "terminalTabs": [],
        "futureExtension": { "opaque": [1, "kept"] }
    })
}

/// Read the current fixture containing valid tab/pane references, keeping strict-field tests free of layout errors.
///
/// @author kongweiguang
fn workspace_fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/workspace_session_v3.json"
    ))
    .expect("workspace fixture should be valid JSON")
}

/// Find rows by stable `id` so tests never mistake array indices after reordering for business identity.
fn row_by_id<'a>(rows: &'a Value, id: &str) -> &'a Value {
    rows.as_array()
        .expect("workspace collection should be an array")
        .iter()
        .find(|row| row.get("id").and_then(Value::as_str) == Some(id))
        .unwrap_or_else(|| panic!("workspace row {id} should exist"))
}

/// Build container pins bound to an SSH host, preventing tests from bypassing snapshot validation with incomplete targets.
/// @author kongweiguang
fn pinned_container(host_id: &HostId, container_id: &str, name: &str) -> WorkspacePinnedContainer {
    WorkspacePinnedContainer {
        target: ContainerTarget {
            host_id: Some(host_id.clone()),
            runtime: ContainerRuntime::Docker,
            container_id: container_id.to_owned(),
        },
        name: name.to_owned(),
        description: "image · running".to_owned(),
        group_id: Some("group-production".to_owned()),
    }
}

/// Unknown extension fields must round-trip, preventing the native UI from erasing older-version or plugin data when saving.
#[test]
fn v3_document_preserves_unknown_fields() {
    let source = valid_document();
    let decoded = WorkspaceSessionDocument::try_from_value(source.clone())
        .expect("minimal version 3 document should be accepted");

    assert_eq!(decoded.as_value(), &source);
    assert_eq!(decoded.into_value(), source);
}

/// An empty document is the legitimate v3 first-save baseline; the three unselected identities keep Missing semantics with first-write state.
#[test]
fn empty_v3_document_starts_with_no_selected_resources() {
    let document = WorkspaceSessionDocument::empty_v3();
    let snapshot = document.workspace_snapshot().unwrap();

    assert_eq!(snapshot.active_tab_id, None);
    assert_eq!(snapshot.focused_pane_id, None);
    assert_eq!(snapshot.selected_machine_id, None);
    assert!(snapshot.terminal_tabs.is_empty());
    assert!(snapshot.terminal_panes.is_empty());
    assert!(snapshot.tab_groups.is_empty());
    assert_eq!(document.as_value()["version"], 3);
}

/// Missing critical arrays or a non-object root must never degrade into an empty session that overwrites the original file.
#[test]
fn rejects_invalid_root_and_missing_required_arrays() {
    assert_eq!(
        WorkspaceSessionDocument::try_from_value(json!([])).unwrap_err(),
        WorkspaceSessionInvalidReason::InvalidRoot
    );

    let mut missing_tabs = valid_document();
    missing_tabs
        .as_object_mut()
        .expect("fixture root is an object")
        .remove("terminalTabs");
    assert_eq!(
        WorkspaceSessionDocument::try_from_value(missing_tabs).unwrap_err(),
        WorkspaceSessionInvalidReason::InvalidSchema
    );
}

/// Version mismatch is handled by explicit legacy/future classification, never written back as current v3.
#[test]
fn rejects_wrong_schema_version() {
    let mut wrong_version = valid_document();
    wrong_version["version"] = json!(4);

    assert_eq!(
        WorkspaceSessionDocument::try_from_value(wrong_version).unwrap_err(),
        WorkspaceSessionInvalidReason::InvalidSchema
    );
}

/// The current reader rejects missing/null fields but preserves the precise semantics of explicit empty prompts and known states.
#[test]
fn current_panes_require_prompt_and_known_status() {
    for prompt in ["missing", "null"] {
        let mut source = workspace_fixture();
        if prompt == "missing" {
            source["terminalPanes"][0]
                .as_object_mut()
                .expect("pane is an object")
                .remove("prompt");
        } else {
            source["terminalPanes"][0]["prompt"] = Value::Null;
        }
        assert_eq!(
            WorkspaceSessionDocument::try_from_value(source).unwrap_err(),
            WorkspaceSessionInvalidReason::InvalidSchema
        );
    }

    for status in ["missing", "null", "unknown"] {
        let mut source = workspace_fixture();
        match status {
            "missing" => {
                source["terminalPanes"][0]
                    .as_object_mut()
                    .expect("pane is an object")
                    .remove("status");
            }
            "null" => source["terminalPanes"][0]["status"] = Value::Null,
            _ => source["terminalPanes"][0]["status"] = json!("future-status"),
        }
        assert_eq!(
            WorkspaceSessionDocument::try_from_value(source).unwrap_err(),
            WorkspaceSessionInvalidReason::InvalidSchema
        );
    }

    let mut source = workspace_fixture();
    source["terminalPanes"][0]["prompt"] = json!("");
    source["terminalPanes"][0]["status"] = json!("warning");
    let document = WorkspaceSessionDocument::try_from_value(source)
        .expect("explicit empty prompt and known status are current data");
    let snapshot = document.workspace_snapshot().unwrap();
    assert_eq!(snapshot.terminal_panes[0].prompt, "");
    assert_eq!(
        snapshot.terminal_panes[0].status,
        WorkspaceMachineStatus::Warning
    );
}

/// localMachineScope still supports missing/null optional semantics, but unknown values must never be disguised as sidebar.
#[test]
fn local_machine_scope_keeps_optional_current_semantics() {
    for scope in ["missing", "null"] {
        let mut source = workspace_fixture();
        if scope == "missing" {
            source["terminalPanes"][0]
                .as_object_mut()
                .expect("pane is an object")
                .remove("localMachineScope");
        } else {
            source["terminalPanes"][0]["localMachineScope"] = Value::Null;
        }
        let document = WorkspaceSessionDocument::try_from_value(source)
            .expect("optional local scope can be absent");
        assert_eq!(
            document.workspace_snapshot().unwrap().terminal_panes[0].local_machine_scope,
            None
        );
    }

    let mut explicit = workspace_fixture();
    explicit["terminalPanes"][0]["localMachineScope"] = json!("workspace");
    let document = WorkspaceSessionDocument::try_from_value(explicit)
        .expect("known local scope remains valid");
    assert_eq!(
        document.workspace_snapshot().unwrap().terminal_panes[0].local_machine_scope,
        Some(WorkspaceLocalMachineScope::Workspace)
    );

    let mut unknown = workspace_fixture();
    unknown["terminalPanes"][0]["localMachineScope"] = json!("future-scope");
    assert_eq!(
        WorkspaceSessionDocument::try_from_value(unknown).unwrap_err(),
        WorkspaceSessionInvalidReason::InvalidSchema
    );
}

/// Credential bodies are forbidden in the workspace, while encrypted vault reference fields may still be saved.
#[test]
fn rejects_credential_material_but_allows_vault_references() {
    let mut with_secret = valid_document();
    with_secret["terminalPanes"] = json!([{
        "id": "p1",
        "title": "local",
        "machineId": "local",
        "mode": "local",
        "prompt": "PS>",
        "status": "offline",
        "password": "secret"
    }]);
    assert_eq!(
        WorkspaceSessionDocument::try_from_value(with_secret).unwrap_err(),
        WorkspaceSessionInvalidReason::CredentialMaterial
    );

    let mut with_reference = valid_document();
    with_reference["terminalPanes"] = json!([{
        "id": "p1",
        "title": "local",
        "machineId": "local",
        "mode": "local",
        "prompt": "PS>",
        "status": "offline",
        "secret_ref": "vault://host/p1"
    }]);
    assert!(WorkspaceSessionDocument::try_from_value(with_reference).is_ok());
}

/// Prove v3 unknown fields follow tab/pane IDs across array reordering and layout updates instead of moving with old indices.
#[test]
fn typed_v3_snapshot_updates_layout_without_erasing_extensions() {
    let source: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/workspace_session_v3.json"
    ))
    .unwrap();
    let mut document = WorkspaceSessionDocument::try_from_value(source.clone()).unwrap();
    let mut snapshot = document.workspace_snapshot().unwrap();
    assert_eq!(snapshot.terminal_tabs.len(), 3);
    assert_eq!(snapshot.terminal_panes.len(), 2);
    assert_eq!(
        snapshot.active_tab_id.as_ref().unwrap().as_str(),
        "tab-terminal"
    );

    if let kerminal_application::workspace::WorkspaceSessionTab::Terminal { layout, .. } =
        &mut snapshot.terminal_tabs[0]
    {
        *layout = serde_json::from_value(json!({
            "type": "split", "id": "split-a", "direction": "horizontal",
            "children": [{"type": "pane", "paneId": "pane-a"}, {"type": "pane", "paneId": "pane-b"}],
            "sizes": {"pane-a": 0.7, "pane-b": 0.3}
        }))
        .unwrap();
    }
    snapshot.terminal_tabs.rotate_left(1);
    snapshot.terminal_panes.swap(0, 1);
    snapshot.tab_groups.values_mut().next().unwrap().collapsed = true;
    document.update_known_fields(&snapshot).unwrap();
    let updated = document.into_value();

    assert_eq!(updated["futureRoot"]["keep"], json!(true));
    assert_eq!(updated["shellLayout"]["leftPanelWidth"], json!(280));
    let transfer_tab = row_by_id(&updated["terminalTabs"], "tab-transfer");
    let terminal_tab = row_by_id(&updated["terminalTabs"], "tab-terminal");
    let file_tab = row_by_id(&updated["terminalTabs"], "tab-file");
    assert_eq!(transfer_tab["kind"], json!("sftpTransfer"));
    assert_eq!(
        transfer_tab["initialLeftPath"],
        json!("C:/Users/example/Downloads")
    );
    assert_eq!(terminal_tab["futureTab"], json!(["kept"]));
    assert_eq!(terminal_tab["layout"]["futureSplit"], json!("kept"));
    assert_eq!(
        terminal_tab["layout"]["children"][0]["futureLeaf"],
        json!("kept")
    );
    assert_eq!(transfer_tab["futureTransfer"], json!(1));
    assert_eq!(file_tab["futureFile"], json!(2));
    let pane_a = row_by_id(&updated["terminalPanes"], "pane-a");
    assert_eq!(pane_a["futurePane"]["value"], json!(true));
    assert_eq!(pane_a["lines"], json!(["volatile"]));
    assert_eq!(pane_a["target"]["futureTarget"], json!("kept"));
    assert_eq!(
        row_by_id(&updated["terminalPanes"], "pane-b")["futurePane"],
        Value::Null
    );
    assert_eq!(
        updated["terminalTabGroups"]["group-a"]["futureGroup"],
        json!(7)
    );
    assert_eq!(
        updated["terminalTabGroups"]["group-a"]["collapsed"],
        json!(true)
    );
    assert_eq!(terminal_tab["layout"]["sizes"]["pane-a"], json!(0.7));
}

/// Legacy SFTP transfer tabs missing a local start directory still decode as empty; recovery logic keeps using the workspace default directory.
///
/// @author kongweiguang
#[test]
fn legacy_sftp_transfer_without_initial_left_path_uses_existing_default() {
    let mut source = workspace_fixture();
    source["terminalTabs"]
        .as_array_mut()
        .expect("tab rows should be an array")
        .iter_mut()
        .find(|row| row.get("id").and_then(Value::as_str) == Some("tab-transfer"))
        .and_then(Value::as_object_mut)
        .expect("transfer row should exist")
        .remove("initialLeftPath");

    let snapshot = WorkspaceSessionDocument::try_from_value(source)
        .expect("old workspace snapshot remains compatible")
        .workspace_snapshot()
        .expect("old transfer descriptor should decode");
    let transfer = snapshot
        .terminal_tabs
        .iter()
        .find_map(|tab| match tab {
            kerminal_application::workspace::WorkspaceSessionTab::SftpTransfer {
                id,
                initial_left_path,
                ..
            } if id.as_str() == "tab-transfer" => Some(initial_left_path),
            _ => None,
        })
        .expect("transfer tab should be present");

    assert!(transfer.is_none());
}

/// After deleting a tab/pane, old raw rows must never resurrect, and new panes must never inherit others' unknown fields by array position.
#[test]
fn removed_workspace_identity_does_not_resurrect_or_transfer_extensions() {
    let mut source: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/workspace_session_v3.json"
    ))
    .unwrap();
    source["terminalPanes"][1]["futurePane"] = json!({"owner": "pane-b"});
    let mut document = WorkspaceSessionDocument::try_from_value(source).unwrap();
    let mut snapshot = document.workspace_snapshot().unwrap();

    snapshot
        .terminal_tabs
        .retain(|tab| tab.id().as_str() != "tab-transfer");
    let terminal = snapshot
        .terminal_tabs
        .iter_mut()
        .find_map(|tab| match tab {
            kerminal_application::workspace::WorkspaceSessionTab::Terminal { layout, .. } => {
                Some(layout)
            }
            _ => None,
        })
        .expect("terminal tab should remain");
    *terminal = serde_json::from_value::<TerminalLayoutNode>(json!({
        "type": "split",
        "id": "split-new",
        "direction": "horizontal",
        "children": [
            {"type": "pane", "paneId": "pane-a"},
            {"type": "pane", "paneId": "pane-c"}
        ],
        "sizes": {"pane-a": 0.5, "pane-c": 0.5}
    }))
    .unwrap();

    let pane_b_index = snapshot
        .terminal_panes
        .iter()
        .position(|pane| pane.id.as_str() == "pane-b")
        .expect("pane-b should exist before replacement");
    let mut pane_c = snapshot.terminal_panes.remove(pane_b_index);
    pane_c.id = PaneId::parse("pane-c").expect("test pane id is valid");
    snapshot.terminal_panes.push(pane_c);

    document.update_known_fields(&snapshot).unwrap();
    let updated = document.into_value();
    let tabs = updated["terminalTabs"].as_array().unwrap();
    let panes = updated["terminalPanes"].as_array().unwrap();

    assert!(!tabs.iter().any(|tab| tab["id"] == "tab-transfer"));
    assert!(!panes.iter().any(|pane| pane["id"] == "pane-b"));
    assert_eq!(
        row_by_id(&updated["terminalPanes"], "pane-a")["futurePane"]["value"],
        json!(true)
    );
    assert_eq!(
        row_by_id(&updated["terminalPanes"], "pane-c")["futurePane"],
        Value::Null
    );
    assert!(tabs.iter().all(|tab| tab.get("futureTransfer").is_none()));
}

/// Unknown targets are handed to the UI only as unusable raw references, never falling back to the pane mode or machine ID.
#[test]
fn unknown_target_is_preserved_as_unavailable_instead_of_falling_back() {
    let mut source = valid_document();
    source["terminalPanes"] = json!([{
        "id": "pane-a", "title": "Terminal", "machineId": "machine-a", "mode": "ssh",
        "target": {"kind": "futureProtocol", "opaque": 3}, "prompt": "PS>", "status": "offline"
    }]);
    source["terminalTabs"] = json!([{
        "id": "tab-a", "title": "Terminal", "machineId": "machine-a",
        "layout": {"type": "pane", "paneId": "pane-a"}
    }]);
    let mut document = WorkspaceSessionDocument::try_from_value(source).unwrap();
    let snapshot = document.workspace_snapshot().unwrap();
    assert!(matches!(
        snapshot.terminal_panes[0].target,
        Some(kerminal_application::workspace::WorkspaceTargetRef::Unavailable { .. })
    ));
    document.update_known_fields(&snapshot).unwrap();
    assert_eq!(
        document.as_value()["terminalPanes"][0]["target"]["kind"],
        json!("futureProtocol")
    );
}

/// Pinned containers stay immediately after their parent SSH host in order; unknown sidebar data is preserved, and remove/re-add updates legacy marks.
/// @author kongweiguang
#[test]
fn pinned_container_rows_round_trip_in_parent_order_and_track_removal() {
    let host_id = HostId::new();
    let first = pinned_container(&host_id, "container-first", "first");
    let second = pinned_container(&host_id, "container-second", "second");
    let mut source = valid_document();
    source["sidebarMachines"] = json!([
        {
            "id": host_id.as_str(),
            "kind": "ssh",
            "futureHostField": {"opaque": true}
        },
        {"id": "future-row", "kind": "futureMachine", "future": [1, 2]}
    ]);
    let mut document = WorkspaceSessionDocument::try_from_value(source).unwrap();
    let mut snapshot = document.workspace_snapshot().unwrap();
    snapshot.pinned_containers = vec![first.clone(), second.clone()];

    document.update_known_fields(&snapshot).unwrap();
    let encoded = document.as_value();
    let rows = encoded["sidebarMachines"].as_array().unwrap();
    assert_eq!(rows[0]["id"], host_id.as_str());
    assert_eq!(rows[1]["id"], first.stable_id());
    assert_eq!(rows[2]["id"], second.stable_id());
    assert_eq!(rows[3]["id"], "future-row");
    assert_eq!(rows[0]["futureHostField"]["opaque"], true);

    snapshot.pinned_containers.clear();
    document.update_known_fields(&snapshot).unwrap();
    assert_eq!(
        document.as_value()["removedSidebarMachineIds"],
        json!([first.stable_id(), second.stable_id()])
    );

    snapshot.pinned_containers = vec![first.clone(), second.clone()];
    document.update_known_fields(&snapshot).unwrap();
    assert_eq!(document.as_value()["removedSidebarMachineIds"], json!([]));
}

/// A corrupted known dockerContainer row must refuse loading; it must never be silently kept as a future field.
/// @author kongweiguang
#[test]
fn malformed_known_pinned_container_is_rejected() {
    let mut source = valid_document();
    source["sidebarMachines"] = json!([{
        "id": "docker:host-1:container-1",
        "kind": "dockerContainer",
        "parentMachineId": "host-1",
        "name": "container",
        "target": {"kind": "futureContainerTarget"}
    }]);

    assert_eq!(
        WorkspaceSessionDocument::try_from_value(source).unwrap_err(),
        WorkspaceSessionInvalidReason::InvalidSchema
    );
}

/// Plugin-managed host target round-trip serialization writes only `kind` and `hostId`; environment variables or runtime arguments are forbidden from persistence.
/// @author kongweiguang
#[test]
fn plugin_host_target_round_trips_with_host_id_only_and_never_persists_secrets() {
    let mut source = valid_document();
    source["terminalPanes"] = json!([{
        "id": "pane-plugin",
        "title": "Plugin Host",
        "machineId": "plugin-host-1",
        "mode": "ssh",
        "target": {
            "kind": "pluginHost",
            "hostId": "plugin-host-1"
        },
        "prompt": "",
        "status": "offline"
    }]);
    source["terminalTabs"] = json!([{
        "id": "tab-plugin",
        "title": "Plugin Host",
        "machineId": "plugin-host-1",
        "layout": { "type": "pane", "paneId": "pane-plugin" }
    }]);

    let mut document = WorkspaceSessionDocument::try_from_value(source).unwrap();
    let snapshot = document.workspace_snapshot().unwrap();
    assert_eq!(
        snapshot.terminal_panes[0].target,
        Some(
            kerminal_application::workspace::WorkspaceTargetRef::PluginHost {
                host_id: HostId::parse("plugin-host-1").unwrap(),
            }
        )
    );

    document.update_known_fields(&snapshot).unwrap();
    let encoded_pane = &document.as_value()["terminalPanes"][0];
    assert_eq!(
        encoded_pane["target"],
        json!({
            "kind": "pluginHost",
            "hostId": "plugin-host-1"
        })
    );
    assert!(encoded_pane.get("env").is_none());
    assert!(encoded_pane.get("shell").is_none());
    assert!(encoded_pane.get("args").is_none());
    assert!(encoded_pane.get("remoteCommand").is_none());
}

/// Plugin-managed hosts carrying extra fields like `env`/`shell`/`args`/`secret` or snapshots smuggling runtime arguments must be strictly rejected.
/// @author kongweiguang
#[test]
fn plugin_host_target_rejects_extra_secret_or_runtime_fields() {
    for extra_field in [
        ("env", json!({"API_KEY": "secret"})),
        ("shell", json!("/bin/sh")),
        ("secret", json!("raw")),
    ] {
        let mut source = valid_document();
        let mut target = json!({
            "kind": "pluginHost",
            "hostId": "plugin-host-1"
        });
        target
            .as_object_mut()
            .unwrap()
            .insert(extra_field.0.to_owned(), extra_field.1);
        source["terminalPanes"] = json!([{
            "id": "pane-plugin",
            "title": "Plugin Host",
            "machineId": "plugin-host-1",
            "mode": "local",
            "target": target,
            "prompt": "",
            "status": "offline"
        }]);
        source["terminalTabs"] = json!([{
            "id": "tab-plugin",
            "title": "Plugin Host",
            "machineId": "plugin-host-1",
            "layout": { "type": "pane", "paneId": "pane-plugin" }
        }]);
        assert_eq!(
            WorkspaceSessionDocument::try_from_value(source).unwrap_err(),
            WorkspaceSessionInvalidReason::InvalidSchema
        );
    }

    let mut document = WorkspaceSessionDocument::try_from_value(json!({
        "version": 3,
        "sidebarMachines": [],
        "terminalPanes": [{
            "id": "pane-plugin",
            "title": "Plugin Host",
            "machineId": "plugin-host-1",
            "mode": "local",
            "target": { "kind": "pluginHost", "hostId": "plugin-host-1" },
            "prompt": "",
            "status": "offline"
        }],
        "terminalTabs": [{
            "id": "tab-plugin",
            "title": "Plugin Host",
            "machineId": "plugin-host-1",
            "layout": { "type": "pane", "paneId": "pane-plugin" }
        }]
    }))
    .unwrap();
    let mut snapshot = document.workspace_snapshot().unwrap();
    snapshot.terminal_panes[0].env = Some(std::collections::BTreeMap::from([(
        "SECRET_TOKEN".to_owned(),
        "plaintext".to_owned(),
    )]));
    assert_eq!(
        document.update_known_fields(&snapshot).unwrap_err(),
        WorkspaceSessionInvalidReason::InvalidSchema
    );
}
