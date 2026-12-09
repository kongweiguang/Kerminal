//! 实体级三方合并、跨平台设置字段过滤与主机分组集合合并。
//!
//! 本模块保持纯函数、无 I/O，所有合并规则均可通过确定性单元测试穷举验证；
//! 冲突裁决永远产出语法合法的 TOML/JSON，绝不写入文本冲突标记破坏配置。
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

/// 本地扫描到的单个可同步实体规范化快照。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LocalEntitySnapshot {
    pub entity_id: String,
    pub kind: SyncEntityKind,
    pub display_name: String,
    pub payload_bytes: Vec<u8>,
    pub content_hash: String,
    pub updated_at: String,
}

/// 并发修改同一可自动合并实体时，需要下载远端载荷后再做语义融合的条目。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AutoMergeCandidate {
    pub entity_id: String,
    pub kind: SyncEntityKind,
    pub remote: ManifestEntity,
}

/// 第一阶段三方差异分析结果（无需先下载未变化的远端 Blob）。
#[derive(Clone, Debug, Default)]
pub(crate) struct SyncDiffPlan {
    /// 仅本地新增或修改，直接上传并更新清单。
    pub upload_local: Vec<String>,
    /// 仅本地删除，在远端清单移除并写入墓碑。
    pub delete_remote: Vec<(String, SyncEntityKind, String)>,
    /// 仅远端新增或修改，下载后应用到本地。
    pub download_remote: Vec<(String, ManifestEntity)>,
    /// 仅远端删除，本地安全移除。
    pub delete_local: Vec<(String, SyncEntityKind)>,
    /// 支持自动语义合并的并发变更（Settings / HostGroups / Credential）。
    pub auto_merge: Vec<AutoMergeCandidate>,
    /// 需要用户显式三选一裁决的并发实体冲突（Host / Snippet / Workflow / Profile）。
    pub conflicts: Vec<PendingConflictRecord>,
    /// 两端内容哈希已经一致，只需对齐基线与清单元数据。
    pub converged: Vec<String>,
}

/// 判断实体分类是否落在当前设备的同步范围开关内。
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

/// 基于 Base（上次成功同步基线）、Local（本机当前扫描）和 Remote（远端清单）
/// 在当前设备的 `SyncScopeSettings` 投影内生成确定性三方差异计划。
///
/// 范围外的实体（例如其他设备开启了 `local_profiles_and_hosts`，或本机关闭了某类开关）
/// 均完全跳过，既不会误拉取覆盖本机，也不会把未开启扫描的类别误判为删除而清空远端。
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
            // 1. 全新同步或首次对齐（无 Base 记录）
            (None, Some(loc), None) => {
                // 若远端存在较新的删除墓碑，优先尊重远端删除，避免离线老设备复活已删数据。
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

            // 2. 已有 Base，三端都存在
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

            // 3. 已有 Base，本地已删除、远端仍存在
            (Some(b), None, Some(rem)) => {
                if rem.content_hash == b.content_hash {
                    plan.delete_remote
                        .push((entity_id, b.kind, b.display_name.clone()));
                } else {
                    classify_concurrent_change(&mut plan, &entity_id, None, Some(rem), None);
                }
            }

            // 4. 已有 Base，远端已删除、本地仍存在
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

            // 5. 已有 Base，两端均已删除
            (Some(_), None, None) => {}
        }
    }
    plan
}

/// 区分可自动语义合并的实体（Settings/HostGroups/Credential）与需用户裁决的冲突实体。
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

    // Settings、HostGroups、Credential 均有确定性自动合并规则，双端并存时直接进入自动合并。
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

/// 从本地 `settings.toml` 提取可跨端同步的确定性 JSON 投影，屏蔽本机专属布局/背景/MCP 字段。
///
/// 保持 `settings.toml` 磁盘 schema 零改动，同时确保 Windows/macOS/Linux 双机不互踩本机状态。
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

/// 过滤掉机器级专属字段，不参与跨设备上传与覆盖。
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

/// 将合并后的跨端设置投影写回本地 `settings.toml`，完整保留本机专属字段与原有注释。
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

    // 保留本机专属顶层表（workbenchLayout/mcp）以及 appearance 下的本机背景字段，
    // 其他跨端键按同步快照增量写入或清除。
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

/// 仅同步 `appearance` 子表中的跨端字段（色板、语言），保留本机背景图与透明度。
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

/// 递归 JSON 字段级三方合并：不同字段并行编辑自动无冲突合并，同字段冲突按时间戳裁决。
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
                        // 远端删除了该键；若本地也改了它则按冲突倾向决定是否保留。
                        if lv != bv && !prefer_remote_on_conflict {
                            merged.insert(key, lv.clone());
                        }
                    }
                    (Some(bv), None, Some(rv)) => {
                        // 本地删除了该键；若远端修改了它则按冲突倾向决定是否恢复。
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

/// 按组 `id` 对 `hosts/groups.toml` 执行集合级三方合并，保证多设备并发建组零冲突。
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

/// 比较两个 RFC3339 时间戳，判断 `candidate` 是否严格晚于 `other`。
pub(crate) fn is_timestamp_newer(candidate: &str, other: &str) -> bool {
    match (
        DateTime::parse_from_rfc3339(candidate),
        DateTime::parse_from_rfc3339(other),
    ) {
        (Ok(a), Ok(b)) => a.with_timezone(&Utc) > b.with_timezone(&Utc),
        _ => candidate > other,
    }
}

/// 将 `serde_json::Value` 转为 `toml_edit::Item`，用于无损 patch `settings.toml`。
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
