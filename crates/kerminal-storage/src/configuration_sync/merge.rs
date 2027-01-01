//! Entity-level third-party mergers, cross-platform settings for field filtering, and combined host groups.
//!
//! This module consists of purely functional operations, with no I/O requirements. All merging
//! rules can be verified through deterministic unit tests. Conflicts are always resolved to produce
//! valid TOML/JSON formats; no text-based conflict markers are used to alter the configuration.
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use kerminal_application::{
    AppError, AppResult,
    configuration_sync::{SyncConflictItem, SyncEntityKind, SyncScopeSettings},
};
use serde_json::{Map, Value};
use toml_edit::DocumentMut;

use super::manifest::{
    BaseEntityRecord, ManifestEntity, ManifestTombstone, PendingConflictRecord, SyncManifest,
};

/// A standardized snapshot of a single synizable entity detected by local scanning.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LocalEntitySnapshot {
    pub entity_id: String,
    pub kind: SyncEntityKind,
    pub display_name: String,
    pub payload_bytes: Vec<u8>,
    pub content_hash: String,
    pub updated_at: String,
}

/// When multiple entities that can be automatically merged need to be modified simultaneously, it is necessary to download the relevant data from the remote server before performing semantic integration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AutoMergeCandidate {
    pub entity_id: String,
    pub kind: SyncEntityKind,
    pub remote: ManifestEntity,
}

/// Phase one: Results of the three-party comparison analysis. (No need to download unchanged remote blobs.)
#[derive(Clone, Debug, Default)]
pub(crate) struct SyncDiffPlan {
    /// If only local additions or modifications are made, simply upload and update the list accordingly.
    pub upload_local: Vec<String>,
    /// It is only deleted locally; the item is removed from the remote inventory and marked as “dead”.
    pub delete_remote: Vec<(String, SyncEntityKind, String)>,
    /// Only changes made at the remote end will be applied locally after downloading the modifications.
    pub download_remote: Vec<(String, ManifestEntity)>,
    /// Only deletion from the remote side is performed; the local files are securely removed.
    pub delete_local: Vec<(String, SyncEntityKind)>,
    /// Concurrent changes with automatic semantic merging are supported (available in Settings > HostGroups > Credentials).
    pub auto_merge: Vec<AutoMergeCandidate>,
    /// Concurrent entity conflicts that require the user to explicitly choose one of three options for resolution: Host, Snippet, Workflow, or Profile.
    pub conflicts: Vec<PendingConflictRecord>,
    /// The hash values at both ends are now consistent. All that remains is to align the baseline with the clear cell data.
    pub converged: Vec<String>,
}

/// Determine whether the entity classification falls within the synchronization range of the current device.
pub(crate) fn entity_in_scope(kind: SyncEntityKind, scope: &SyncScopeSettings) -> bool {
    match kind {
        SyncEntityKind::Host | SyncEntityKind::HostGroups | SyncEntityKind::Credential => {
            scope.hosts_and_credentials
        }
        SyncEntityKind::Snippet | SyncEntityKind::Workflow => scope.snippets_and_workflows,
        SyncEntityKind::Settings => scope.settings,
        SyncEntityKind::LocalHost | SyncEntityKind::Profile => scope.local_profiles_and_hosts,
    }
}

/// A deterministic third-party remediation plan is generated based on the current device's
/// `SyncScopeSettings` projection, using data from Base (last successful synchronization of the
/// baseline), Local (current scanning results on the local machine), and Remote (remote inventory
/// data).
///
/// Entities that are outside the specified range (e.g., when other devices have
/// `local_profiles_and_hosts` enabled, or when certain switches on this device are turned off) will
/// be completely ignored. This ensures that neither local devices are accidentally selected for
/// removal, nor will any categories that are not enabled be mistakenly considered as deleted and
/// thus removed from the list.
///
/// @author kongweiguang
pub(crate) fn plan_sync_diff(
    base: &BTreeMap<String, BaseEntityRecord>,
    local: &BTreeMap<String, LocalEntitySnapshot>,
    remote: &SyncManifest,
    scope: &SyncScopeSettings,
) -> SyncDiffPlan {
    let mut all_ids = BTreeSet::new();
    for (id, rec) in base {
        if entity_in_scope(rec.kind, scope) {
            all_ids.insert(id.clone());
        }
    }
    for (id, rec) in local {
        if entity_in_scope(rec.kind, scope) {
            all_ids.insert(id.clone());
        }
    }
    for (id, rec) in &remote.entities {
        if entity_in_scope(rec.kind, scope) {
            all_ids.insert(id.clone());
        }
    }

    let mut plan = SyncDiffPlan::default();
    for entity_id in all_ids {
        let base_rec = base
            .get(&entity_id)
            .filter(|rec| entity_in_scope(rec.kind, scope));
        let local_rec = local
            .get(&entity_id)
            .filter(|rec| entity_in_scope(rec.kind, scope));
        let remote_rec = remote
            .entities
            .get(&entity_id)
            .filter(|rec| entity_in_scope(rec.kind, scope));
        let remote_tombstone = remote
            .tombstones
            .get(&entity_id)
            .filter(|rec| entity_in_scope(rec.kind, scope));

        match (base_rec, local_rec, remote_rec) {
            // 1. Newly synchronized or aligned for the first time (no Base records available).
            (None, Some(loc), None) => {
                // If there are newer deletion markers on the remote side, we should prioritize respecting those deletions to prevent old devices from being brought back online and potentially restoring deleted data.
                if let Some(tombstone) = remote_tombstone
                    && is_timestamp_newer(&tombstone.deleted_at, &loc.updated_at)
                {
                    plan.delete_local.push((entity_id, loc.kind));
                } else {
                    plan.upload_local.push(entity_id);
                }
            }
            (None, None, Some(rem)) => {
                plan.download_remote.push((entity_id, rem.clone()));
            }
            (None, Some(loc), Some(rem)) => {
                if loc.content_hash == rem.content_hash {
                    plan.converged.push(entity_id);
                } else {
                    classify_concurrent_change(&mut plan, &entity_id, Some(loc), Some(rem), None);
                }
            }
            (None, None, None) => {}

            // 2. There is already a Base; all three terminals are connected.
            (Some(b), Some(loc), Some(rem)) => {
                let local_changed = loc.content_hash != b.content_hash;
                let remote_changed = rem.content_hash != b.content_hash;
                match (local_changed, remote_changed) {
                    (false, false) => plan.converged.push(entity_id),
                    (true, false) => plan.upload_local.push(entity_id),
                    (false, true) => plan.download_remote.push((entity_id, rem.clone())),
                    (true, true) => {
                        if loc.content_hash == rem.content_hash {
                            plan.converged.push(entity_id);
                        } else {
                            classify_concurrent_change(
                                &mut plan,
                                &entity_id,
                                Some(loc),
                                Some(rem),
                                None,
                            );
                        }
                    }
                }
            }

            // 3. The base already exists; it has been deleted locally, but still exists remotely.
            (Some(b), None, Some(rem)) => {
                if rem.content_hash == b.content_hash {
                    plan.delete_remote
                        .push((entity_id, b.kind, b.display_name.clone()));
                } else {
                    classify_concurrent_change(&mut plan, &entity_id, None, Some(rem), None);
                }
            }

            // 4. The base already exists. However, the remote copy has been deleted, while the local copy is still present.
            (Some(b), Some(loc), None) => {
                if loc.content_hash == b.content_hash {
                    plan.delete_local.push((entity_id, loc.kind));
                } else {
                    classify_concurrent_change(
                        &mut plan,
                        &entity_id,
                        Some(loc),
                        None,
                        remote_tombstone,
                    );
                }
            }

            // 5. Both ends have been deleted, so there is no Base available.
            (Some(_), None, None) => {}
        }
    }
    plan
}

/// It is necessary to distinguish between entities that can be automatically merged based on semantic rules (such as Settings/HostGroups/Credential entries) and those entities that require human intervention to resolve the conflicts.
fn classify_concurrent_change(
    plan: &mut SyncDiffPlan,
    entity_id: &str,
    local: Option<&LocalEntitySnapshot>,
    remote: Option<&ManifestEntity>,
    remote_tombstone: Option<&ManifestTombstone>,
) {
    let kind = local
        .map(|item| item.kind)
        .or_else(|| remote.map(|item| item.kind))
        .unwrap_or(SyncEntityKind::Host);

    // There are definite rules for merging Settings, HostGroups, and Credentials. When these elements exist simultaneously on both sides, the system automatically merges them.
    if matches!(
        kind,
        SyncEntityKind::Settings | SyncEntityKind::HostGroups | SyncEntityKind::Credential
    ) {
        match (local, remote) {
            (Some(_), Some(rem)) => {
                plan.auto_merge.push(AutoMergeCandidate {
                    entity_id: entity_id.to_owned(),
                    kind,
                    remote: rem.clone(),
                });
                return;
            }
            (None, Some(rem)) => {
                plan.download_remote
                    .push((entity_id.to_owned(), rem.clone()));
                return;
            }
            (Some(_), None) => {
                plan.upload_local.push(entity_id.to_owned());
                return;
            }
            (None, None) => return,
        }
    }

    let display_name = local
        .map(|item| item.display_name.clone())
        .or_else(|| remote.map(|item| item.display_name.clone()))
        .or_else(|| remote_tombstone.map(|item| item.display_name.clone()))
        .unwrap_or_else(|| entity_id.to_owned());

    plan.conflicts.push(PendingConflictRecord {
        item: SyncConflictItem {
            entity_id: entity_id.to_owned(),
            kind,
            display_name,
            local_updated_at: local.map(|item| item.updated_at.clone()),
            remote_updated_at: remote
                .map(|item| item.updated_at.clone())
                .or_else(|| remote_tombstone.map(|item| item.deleted_at.clone())),
            local_deleted: local.is_none(),
            remote_deleted: remote.is_none(),
        },
        local_content_hash: local.map(|item| item.content_hash.clone()),
        remote_content_hash: remote.map(|item| item.content_hash.clone()),
        remote_blob_hash: remote.map(|item| item.blob_hash.clone()),
    });
}

/// Extract a deterministic JSON projection that can be synchronized across devices from the local `settings.toml`. Ignore local-specific layout/background/MCP fields.
///
/// Keep the `settings.toml` disk schema unchanged. Also, ensure that the Windows/MacOS/Linux devices do not conflict with each other.
///
/// @author kongweiguang
pub(crate) fn extract_syncable_settings(raw_toml: &[u8]) -> AppResult<Value> {
    let text = std::str::from_utf8(raw_toml)
        .map_err(|_| AppError::invalid("settings.toml 不是有效的 UTF-8 文本"))?;
    let toml_val: toml::Value =
        toml::from_str(text).map_err(|_| AppError::invalid("settings.toml 解析失败"))?;
    let mut json_val =
        serde_json::to_value(toml_val).map_err(|_| AppError::infrastructure("转换设置快照失败"))?;
    strip_local_only_settings_fields(&mut json_val);
    Ok(json_val)
}

/// Filter out those fields that are specific to individual machines. These fields will not be involved in cross-device uploads or overwrites.
pub(crate) fn strip_local_only_settings_fields(value: &mut Value) {
    let Some(root) = value.as_object_mut() else {
        return;
    };
    root.remove("workbenchLayout");
    root.remove("workbench_layout");
    root.remove("mcp");
    if let Some(appearance) = root.get_mut("appearance").and_then(Value::as_object_mut) {
        for key in [
            "backgroundEnabled",
            "background_enabled",
            "backgroundFit",
            "background_fit",
            "backgroundImagePath",
            "background_image_path",
            "backgroundOpacity",
            "background_opacity",
            "windowOpacity",
            "window_opacity",
            "windowBackdrop",
            "window_backdrop",
        ] {
            appearance.remove(key);
        }
        if appearance.is_empty() {
            root.remove("appearance");
        }
    }
}

/// The merged cross-terminal settings are written back to the local storage `settings.toml`. All native-specific fields and original annotations are retained intact.
///
/// @author kongweiguang
pub(crate) fn apply_syncable_settings_onto_local(
    local_raw_toml: Option<&[u8]>,
    synced_settings: &Value,
) -> AppResult<Vec<u8>> {
    let mut doc = match local_raw_toml {
        Some(bytes) => {
            let text = std::str::from_utf8(bytes)
                .map_err(|_| AppError::invalid("本地 settings.toml 不是有效的 UTF-8 文本"))?;
            text.parse::<DocumentMut>()
                .map_err(|_| AppError::invalid("本地 settings.toml 格式无效"))?
        }
        None => DocumentMut::new(),
    };

    let mut clean_synced = synced_settings.clone();
    strip_local_only_settings_fields(&mut clean_synced);
    let Some(synced_obj) = clean_synced.as_object() else {
        return Err(AppError::invalid("远端设置快照根对象无效"));
    };

    // Retain the exclusive top-level table on the local machine (workbenchLayout/mcp) as well as
    // the local background field under appearance. Other cross-terminal fields are updated or
    // cleared based on incremental snapshots.
    let local_only_top = ["workbenchLayout", "workbench_layout", "mcp"];
    let existing_keys: Vec<String> = doc
        .as_table()
        .iter()
        .map(|(key, _)| key.to_owned())
        .collect();
    for key in existing_keys {
        if local_only_top.contains(&key.as_str()) || key == "appearance" {
            continue;
        }
        if !synced_obj.contains_key(&key) {
            doc.remove(&key);
        }
    }

    for (key, value) in synced_obj {
        if local_only_top.contains(&key.as_str()) {
            continue;
        }
        if key == "appearance" {
            apply_appearance_subtable(&mut doc, value)?;
            continue;
        }
        let toml_item = json_value_to_toml_item(value)?;
        doc[key.as_str()] = toml_item;
    }

    Ok(doc.to_string().into_bytes())
}

/// Only the cross-terminal fields related to `appearance` sub-table (such as color palettes and languages) are synchronized. The local background images and transparency settings remain unchanged.
fn apply_appearance_subtable(doc: &mut DocumentMut, synced_appearance: &Value) -> AppResult<()> {
    let Some(synced_obj) = synced_appearance.as_object() else {
        return Ok(());
    };
    let local_only_appearance = [
        "backgroundEnabled",
        "background_enabled",
        "backgroundFit",
        "background_fit",
        "backgroundImagePath",
        "background_image_path",
        "backgroundOpacity",
        "background_opacity",
        "windowOpacity",
        "window_opacity",
        "windowBackdrop",
        "window_backdrop",
    ];
    if !doc.contains_key("appearance") {
        doc["appearance"] = toml_edit::table();
    }
    let Some(table) = doc["appearance"].as_table_mut() else {
        return Err(AppError::invalid(
            "本地 settings.toml 的 appearance 不是表结构",
        ));
    };
    let existing: Vec<String> = table.iter().map(|(k, _)| k.to_owned()).collect();
    for key in existing {
        if !local_only_appearance.contains(&key.as_str()) && !synced_obj.contains_key(&key) {
            table.remove(&key);
        }
    }
    for (key, value) in synced_obj {
        if local_only_appearance.contains(&key.as_str()) {
            continue;
        }
        table[key.as_str()] = json_value_to_toml_item(value)?;
    }
    Ok(())
}

/// Recursive JSON field-level merging: Different fields can be edited simultaneously, and conflicts will be automatically resolved based on the timestamp of the fields. Conflicts within the same field will be resolved accordingly.
///
/// @author kongweiguang
pub(crate) fn merge_json_three_way(
    base: Option<&Value>,
    local: &Value,
    remote: &Value,
    prefer_remote_on_conflict: bool,
) -> Value {
    if local == remote {
        return local.clone();
    }
    if let Some(base_val) = base {
        if local == base_val {
            return remote.clone();
        }
        if remote == base_val {
            return local.clone();
        }
    }
    match (local, remote) {
        (Value::Object(local_map), Value::Object(remote_map)) => {
            let base_map = base.and_then(Value::as_object);
            let mut keys = BTreeSet::new();
            keys.extend(local_map.keys().cloned());
            keys.extend(remote_map.keys().cloned());
            if let Some(bm) = base_map {
                keys.extend(bm.keys().cloned());
            }
            let mut merged = Map::new();
            for key in keys {
                let b = base_map.and_then(|m| m.get(&key));
                let l = local_map.get(&key);
                let r = remote_map.get(&key);
                match (b, l, r) {
                    (_, Some(lv), Some(rv)) => {
                        merged.insert(
                            key,
                            merge_json_three_way(b, lv, rv, prefer_remote_on_conflict),
                        );
                    }
                    (None, Some(lv), None) => {
                        merged.insert(key, lv.clone());
                    }
                    (None, None, Some(rv)) => {
                        merged.insert(key, rv.clone());
                    }
                    (Some(bv), Some(lv), None) => {
                        // The key has been deleted remotely. If there have been changes to it locally as well, then whether to keep it or not will depend on whether there are any conflicts.
                        if lv != bv && !prefer_remote_on_conflict {
                            merged.insert(key, lv.clone());
                        }
                    }
                    (Some(bv), None, Some(rv)) => {
                        // The key has been deleted locally. If it is modified remotely, whether to restore it or not will depend on the situation involving conflicts.
                        if rv != bv && prefer_remote_on_conflict {
                            merged.insert(key, rv.clone());
                        }
                    }
                    (_, None, None) => {}
                }
            }
            Value::Object(merged)
        }
        _ => {
            if prefer_remote_on_conflict {
                remote.clone()
            } else {
                local.clone()
            }
        }
    }
}

/// Executing group-level merges for `hosts/groups.toml` using `id` to ensure no conflicts occur when multiple devices attempt to create groups simultaneously.
///
/// @author kongweiguang
pub(crate) fn merge_host_groups_three_way(
    base: Option<&Value>,
    local: &Value,
    remote: &Value,
    prefer_remote_on_conflict: bool,
) -> Value {
    let base_groups = index_groups_by_id(base);
    let local_groups = index_groups_by_id(Some(local));
    let remote_groups = index_groups_by_id(Some(remote));

    let mut all_ids = BTreeSet::new();
    all_ids.extend(base_groups.keys().cloned());
    all_ids.extend(local_groups.keys().cloned());
    all_ids.extend(remote_groups.keys().cloned());

    let mut merged_list = Vec::new();
    for id in all_ids {
        let b = base_groups.get(&id);
        let l = local_groups.get(&id);
        let r = remote_groups.get(&id);
        match (b, l, r) {
            (_, Some(lv), Some(rv)) => {
                merged_list.push(merge_json_three_way(b, lv, rv, prefer_remote_on_conflict));
            }
            (None, Some(lv), None) => merged_list.push(lv.clone()),
            (None, None, Some(rv)) => merged_list.push(rv.clone()),
            (Some(bv), Some(lv), None) => {
                if lv != bv && !prefer_remote_on_conflict {
                    merged_list.push(lv.clone());
                }
            }
            (Some(bv), None, Some(rv)) => {
                if rv != bv && prefer_remote_on_conflict {
                    merged_list.push(rv.clone());
                }
            }
            (_, None, None) => {}
        }
    }
    merged_list.sort_by(|a, b| {
        let ord_a = a.get("order").and_then(Value::as_i64).unwrap_or(i64::MAX);
        let ord_b = b.get("order").and_then(Value::as_i64).unwrap_or(i64::MAX);
        let id_a = a.get("id").and_then(Value::as_str).unwrap_or("");
        let id_b = b.get("id").and_then(Value::as_str).unwrap_or("");
        ord_a.cmp(&ord_b).then_with(|| id_a.cmp(id_b))
    });

    let mut root = merge_json_three_way(base, local, remote, prefer_remote_on_conflict);
    if let Some(obj) = root.as_object_mut() {
        obj.insert("groups".to_owned(), Value::Array(merged_list));
    }
    root
}

/// Compare two RFC3339 timestamps, and determine whether `candidate` is strictly later than `other`.
pub(crate) fn is_timestamp_newer(candidate: &str, other: &str) -> bool {
    match (
        DateTime::parse_from_rfc3339(candidate),
        DateTime::parse_from_rfc3339(other),
    ) {
        (Ok(a), Ok(b)) => a.with_timezone(&Utc) > b.with_timezone(&Utc),
        _ => candidate > other,
    }
}

/// Convert `serde_json::Value` to `toml_edit::Item`, for use in lossless patch of `settings.toml`.
fn json_value_to_toml_item(value: &Value) -> AppResult<toml_edit::Item> {
    let toml_val: toml::Value = serde_json::from_value(value.clone())
        .map_err(|_| AppError::invalid("设置字段类型不兼容 TOML"))?;
    let wrapper = toml::toml! { value = toml_val };
    let serialized =
        toml::to_string(&wrapper).map_err(|_| AppError::infrastructure("序列化设置字段失败"))?;
    let parsed = serialized
        .parse::<DocumentMut>()
        .map_err(|_| AppError::infrastructure("构造 TOML 设置项失败"))?;
    parsed
        .get("value")
        .cloned()
        .ok_or_else(|| AppError::infrastructure("缺少序列化后的设置项"))
}

fn index_groups_by_id(doc: Option<&Value>) -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    let Some(groups) = doc
        .and_then(|value| value.get("groups"))
        .and_then(Value::as_array)
    else {
        return map;
    };
    for group in groups {
        if let Some(id) = group.get("id").and_then(Value::as_str) {
            map.insert(id.to_owned(), group.clone());
        }
    }
    map
}

#[cfg(test)]
#[path = "../../tests/unit/configuration_sync_merge.rs"]
mod tests;
