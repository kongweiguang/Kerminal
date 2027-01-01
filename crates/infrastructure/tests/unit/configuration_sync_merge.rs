//! Unit tests for three-way entity merge, settings local-field preservation, and host_groups union merge.
//!
//! @author kongweiguang

use super::*;
use serde_json::json;

#[test]
fn settings_extraction_strips_local_only_and_apply_preserves_local_fields() {
    let local_toml = br#"
# user comment
themeMode = "dark"
interfaceDensity = "compact"

[appearance]
colorScheme = "kerminal"
interfaceLanguage = "zhCn"
backgroundEnabled = true
backgroundImagePath = "C:\\Users\\alice\\wall.png"
windowOpacity = 88
windowBackdrop = "transparent"

[mcp]
autoStart = true
port = 37657

[workbenchLayout]
hostSidebarWidth = 260
"#;
    let syncable = extract_syncable_settings(local_toml).expect("extract");
    assert!(syncable.get("workbenchLayout").is_none());
    assert!(syncable.get("mcp").is_none());
    assert!(syncable["appearance"].get("backgroundImagePath").is_none());
    assert!(syncable["appearance"].get("windowBackdrop").is_none());
    assert_eq!(syncable["appearance"]["colorScheme"], "kerminal");

    let mut remote_synced = syncable.clone();
    remote_synced["themeMode"] = json!("light");
    remote_synced["appearance"]["colorScheme"] = json!("vscode");

    let applied =
        apply_syncable_settings_onto_local(Some(local_toml), &remote_synced).expect("apply");
    let applied_str = std::str::from_utf8(&applied).expect("utf8");
    assert!(applied_str.contains("# user comment"));
    assert!(applied_str.contains("themeMode = \"light\""));
    assert!(applied_str.contains("colorScheme = \"vscode\""));
    assert!(applied_str.contains("backgroundImagePath = \"C:\\\\Users\\\\alice\\\\wall.png\""));
    assert!(applied_str.contains("windowBackdrop = \"transparent\""));
    assert!(applied_str.contains("hostSidebarWidth = 260"));
    assert!(applied_str.contains("port = 37657"));
}

#[test]
fn json_three_way_merge_combines_disjoint_edits_without_conflict() {
    let base = json!({
        "themeMode": "dark",
        "terminal": { "fontSize": 13, "cursorStyle": "block" }
    });
    let local = json!({
        "themeMode": "light",
        "terminal": { "fontSize": 13, "cursorStyle": "block" }
    });
    let remote = json!({
        "themeMode": "dark",
        "terminal": { "fontSize": 15, "cursorStyle": "bar" }
    });
    let merged = merge_json_three_way(Some(&base), &local, &remote, true);
    assert_eq!(merged["themeMode"], "light");
    assert_eq!(merged["terminal"]["fontSize"], 15);
    assert_eq!(merged["terminal"]["cursorStyle"], "bar");
}

#[test]
fn host_groups_three_way_merge_unions_concurrent_new_groups() {
    let base = json!({
        "schemaVersion": 1,
        "groups": [{ "id": "g1", "name": "Prod", "order": 0 }]
    });
    let local = json!({
        "schemaVersion": 1,
        "groups": [
            { "id": "g1", "name": "Prod", "order": 0 },
            { "id": "g2", "name": "Dev-Local", "order": 1 }
        ]
    });
    let remote = json!({
        "schemaVersion": 1,
        "groups": [
            { "id": "g1", "name": "Prod", "order": 0 },
            { "id": "g3", "name": "Staging-Remote", "order": 2 }
        ]
    });
    let merged = merge_host_groups_three_way(Some(&base), &local, &remote, true);
    let ids: Vec<&str> = merged["groups"]
        .as_array()
        .expect("groups array")
        .iter()
        .filter_map(|g| g.get("id").and_then(Value::as_str))
        .collect();
    assert_eq!(ids, vec!["g1", "g2", "g3"]);
}

#[test]
fn plan_diff_routes_credentials_to_auto_merge_and_hosts_to_conflict() {
    let mut base = BTreeMap::new();
    base.insert(
        "host:prod".to_owned(),
        BaseEntityRecord {
            kind: SyncEntityKind::Host,
            display_name: "prod".to_owned(),
            content_hash: "h0".to_owned(),
            blob_hash: "b0".to_owned(),
            updated_at: "2026-11-30T00:00:00Z".to_owned(),
        },
    );
    base.insert(
        "vault_entry:cred1".to_owned(),
        BaseEntityRecord {
            kind: SyncEntityKind::Credential,
            display_name: "cred1".to_owned(),
            content_hash: "c0".to_owned(),
            blob_hash: "cb0".to_owned(),
            updated_at: "2026-11-30T00:00:00Z".to_owned(),
        },
    );

    let mut local = BTreeMap::new();
    local.insert(
        "host:prod".to_owned(),
        LocalEntitySnapshot {
            entity_id: "host:prod".to_owned(),
            kind: SyncEntityKind::Host,
            display_name: "prod".to_owned(),
            payload_bytes: b"local".to_vec(),
            content_hash: "h-local".to_owned(),
            updated_at: "2026-11-30T01:00:00Z".to_owned(),
        },
    );
    local.insert(
        "vault_entry:cred1".to_owned(),
        LocalEntitySnapshot {
            entity_id: "vault_entry:cred1".to_owned(),
            kind: SyncEntityKind::Credential,
            display_name: "cred1".to_owned(),
            payload_bytes: b"cl".to_vec(),
            content_hash: "c-local".to_owned(),
            updated_at: "2026-11-30T01:00:00Z".to_owned(),
        },
    );

    let mut remote = SyncManifest::empty("dev-2");
    remote.entities.insert(
        "host:prod".to_owned(),
        ManifestEntity {
            kind: SyncEntityKind::Host,
            display_name: "prod".to_owned(),
            content_hash: "h-remote".to_owned(),
            blob_hash: "b-remote".to_owned(),
            updated_at: "2026-11-30T02:00:00Z".to_owned(),
            device_id: "dev-2".to_owned(),
        },
    );
    remote.entities.insert(
        "vault_entry:cred1".to_owned(),
        ManifestEntity {
            kind: SyncEntityKind::Credential,
            display_name: "cred1".to_owned(),
            content_hash: "c-remote".to_owned(),
            blob_hash: "cb-remote".to_owned(),
            updated_at: "2026-11-30T02:00:00Z".to_owned(),
            device_id: "dev-2".to_owned(),
        },
    );

    let diff = plan_sync_diff(&base, &local, &remote, &SyncScopeSettings::default());
    assert_eq!(diff.conflicts.len(), 1);
    assert_eq!(diff.conflicts[0].item.entity_id, "host:prod");
    assert_eq!(diff.auto_merge.len(), 1);
    assert_eq!(diff.auto_merge[0].entity_id, "vault_entry:cred1");
}

#[test]
fn plan_diff_respects_scope_and_never_deletes_out_of_scope_remote_entities() {
    let mut base = BTreeMap::new();
    base.insert(
        "snippet:s1".to_owned(),
        BaseEntityRecord {
            kind: SyncEntityKind::Snippet,
            display_name: "s1".to_owned(),
            content_hash: "s-hash".to_owned(),
            blob_hash: "s-blob".to_owned(),
            updated_at: "2026-11-30T00:00:00Z".to_owned(),
        },
    );

    let local = BTreeMap::new();
    let mut remote = SyncManifest::empty("dev-2");
    remote.entities.insert(
        "snippet:s1".to_owned(),
        ManifestEntity {
            kind: SyncEntityKind::Snippet,
            display_name: "s1".to_owned(),
            content_hash: "s-hash".to_owned(),
            blob_hash: "s-blob".to_owned(),
            updated_at: "2026-11-30T00:00:00Z".to_owned(),
            device_id: "dev-2".to_owned(),
        },
    );
    remote.entities.insert(
        "local_host:win-ps".to_owned(),
        ManifestEntity {
            kind: SyncEntityKind::LocalHost,
            display_name: "PowerShell".to_owned(),
            content_hash: "lh-hash".to_owned(),
            blob_hash: "lh-blob".to_owned(),
            updated_at: "2026-11-30T00:00:00Z".to_owned(),
            device_id: "dev-2".to_owned(),
        },
    );

    // With snippet sync and local-host sync disabled locally: remote snippets must not be deleted, and remote local hosts must not be downloaded by mistake.
    let scope = SyncScopeSettings {
        hosts_and_credentials: true,
        snippets_and_workflows: false,
        settings: true,
        local_profiles_and_hosts: false,
    };
    let diff = plan_sync_diff(&base, &local, &remote, &scope);
    assert!(diff.delete_remote.is_empty(), "关闭范围不得删除远端资产");
    assert!(diff.download_remote.is_empty(), "范围外远端资产不得拉取");
    assert!(diff.conflicts.is_empty());
}
