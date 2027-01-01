//! End-to-end encryption ensures secure communication between various components: third-party merging, concurrent retries, conflict resolution, and password rotation mechanisms are all implemented.
//!
//! Strictly follow the process of "first uploading immutable Blobs -> then writing Manifests under
//! conditions -> finally executing atomic operations locally". During network latency, do not hold
//! the `StorageCoordinator` lock. If the writing result is unknown, proceed to the `OutcomeUnknown`
//! gate.
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use chrono::Utc;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    configuration_sync::{
        SyncConflictResolution, SyncEntityKind, SyncOutcome, SyncRunReport, SyncScopeSettings,
    },
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    configuration::ConfigurationStore,
    vault::{VaultStore, sync_bridge::SyncedVaultEntry},
};

use super::{
    backend::{PutOutcome, PutPrecondition, SyncBackend},
    crypto::{
        KdfParameters, KeyEnvelope, SyncDerivedKeys, decrypt_payload, encrypt_payload,
        open_key_envelope, rewrap_key_envelope, sha256_hex,
    },
    manifest::{
        BaseEntityRecord, LocalSyncState, ManifestEntity, ManifestTombstone, PersistedSyncConfig,
        SyncManifest, read_sync_state, write_sync_state,
    },
    merge::{
        entity_in_scope, is_timestamp_newer, merge_host_groups_three_way, merge_json_three_way,
        plan_sync_diff,
    },
    snapshot::{
        LocalApplyOutcome, LocalApplyPlan, LocalWorkspaceSnapshot, apply_local_plan,
        build_conflict_copy_entity, entity_id_to_relative_path, recover_pending_sync_apply_locked,
        render_entity_to_disk_bytes, scan_local_workspace,
    },
};

pub(crate) const KEY_ENVELOPE_OBJECT_KEY: &str = "key-envelope.json";
pub(crate) const MANIFEST_OBJECT_KEY: &str = "manifest.enc";
const MANIFEST_AAD: &[u8] = b"kerminal-sync-manifest:v1";
/// The maximum number of automatic re-pulls and merges when a 412 optimistic lock conflict occurs.
const MAX_MANIFEST_CAS_RETRIES: usize = 3;

/// Perform a complete three-party synchronization (automatically handle 412 optimistic concurrency errors and immutable Blob garbage collection).
///
/// @author kongweiguang
pub(crate) async fn execute_synchronize(
    configuration: &ConfigurationStore,
    vault: &VaultStore,
    config: &PersistedSyncConfig,
    backend: &dyn SyncBackend,
    keys: &SyncDerivedKeys,
    cancellation: CancellationToken,
) -> AppResult<SyncRunReport> {
    let root = configuration.root();

    for attempt in 0..MAX_MANIFEST_CAS_RETRIES {
        if cancellation.is_cancelled() {
            return Ok(SyncRunReport::cancelled("已取消本次同步。"));
        }

        // 1. The short-lock scan checks the current snapshot and baseline on this machine.
        let local_snapshot = scan_local_workspace(configuration, vault, &config.preferences.scope)?;
        let mut local_state = read_sync_state(root, &config.device_id)?;
        if local_state.outcome_unknown {
            return Ok(SyncRunReport::blocked(
                "上次同步结果未知，请先执行状态核对再重试。",
            ));
        }

        // 2. Fetch the encrypted list from the remote server using the lock function.
        let (remote_manifest, remote_etag, manifest_existed) =
            fetch_remote_manifest(backend, keys, &config.device_id, cancellation.clone()).await?;
        let old_blob_hashes: BTreeSet<String> = remote_manifest
            .entities
            .values()
            .map(|e| e.blob_hash.clone())
            .collect();

        // 3. Calculate the differences between parties within the current synchronization range. This ensures that assets located outside the specified range neither get accidentally pulled into the synchronization process nor get deleted prematurely.
        let diff = plan_sync_diff(
            &local_state.base_entities,
            &local_snapshot.entities,
            &remote_manifest,
            &config.preferences.scope,
        );

        // If there are any entity conflicts that cannot be automatically resolved, no files will be corrupted. Instead, the list of conflicting entities will be stored permanently for decision-making by the user.
        if !diff.conflicts.is_empty() {
            let conflict_items = diff
                .conflicts
                .iter()
                .map(|c| c.item.clone())
                .collect::<Vec<_>>();
            local_state.pending_conflicts = diff.conflicts;
            write_sync_state(root, &local_state)?;
            return Ok(SyncRunReport {
                outcome: SyncOutcome::Conflict,
                summary: format!(
                    "检测到 {} 项并发冲突，本地文件已完整保留，请选择保留方案。",
                    conflict_items.len()
                ),
                uploaded_count: 0,
                downloaded_count: 0,
                deleted_count: 0,
                conflict_count: conflict_items.len(),
                revision: Some(remote_manifest.revision),
                conflicts: conflict_items,
            });
        }

        // 4. The "Download Outside the Lock" feature only applies to remote updates and those remote blobs that require automatic semantic merging.
        let mut downloaded_payloads: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        for (entity_id, remote_entity) in &diff.download_remote {
            let plaintext = download_and_decrypt_blob(
                backend,
                keys,
                entity_id,
                &remote_entity.blob_hash,
                cancellation.clone(),
            )
            .await?;
            downloaded_payloads.insert(entity_id.clone(), plaintext);
        }
        for candidate in &diff.auto_merge {
            let plaintext = download_and_decrypt_blob(
                backend,
                keys,
                &candidate.entity_id,
                &candidate.remote.blob_hash,
                cancellation.clone(),
            )
            .await?;
            downloaded_payloads.insert(candidate.entity_id.clone(), plaintext);
        }

        // 5. Create local application plans and new remote inventories.
        let now = Utc::now();
        let now_rfc3339 = now.to_rfc3339();
        let mut next_manifest = remote_manifest.clone();
        next_manifest.prune_expired_tombstones(now);

        let mut local_plan = LocalApplyPlan::default();
        let mut next_vault_entries = local_snapshot.vault_entries.clone();
        let mut vault_dirty = false;
        let mut blobs_to_upload: Vec<(String, String, Vec<u8>)> = Vec::new(); // (entity_id, blob_hash, encrypted_frame)
        let mut next_settings_base = local_state.settings_base.clone();
        let mut next_host_groups_base = local_state.host_groups_base.clone();

        let mut uploaded_count = 0usize;
        let mut downloaded_count = 0usize;
        let mut deleted_count = 0usize;
        let mut remote_changed = !manifest_existed && !local_snapshot.entities.is_empty();

        // 5a. Only local additions/modifications are allowed. Please prepare the files for encrypted upload.
        for entity_id in &diff.upload_local {
            let Some(loc) = local_snapshot.entities.get(entity_id) else {
                continue;
            };
            let (blob_hash, frame) = encrypt_entity_blob(keys, entity_id, &loc.payload_bytes)?;
            blobs_to_upload.push((entity_id.clone(), blob_hash.clone(), frame));
            next_manifest.tombstones.remove(entity_id);
            next_manifest.entities.insert(
                entity_id.clone(),
                ManifestEntity {
                    kind: loc.kind,
                    display_name: loc.display_name.clone(),
                    content_hash: loc.content_hash.clone(),
                    blob_hash,
                    updated_at: loc.updated_at.clone(),
                    device_id: config.device_id.clone(),
                },
            );
            if entity_id == "settings" {
                next_settings_base = local_snapshot.settings_json.clone();
            } else if entity_id == "host_groups" {
                next_host_groups_base = local_snapshot.host_groups_json.clone();
            }
            uploaded_count += 1;
            remote_changed = true;
        }

        // 5b. Only deleting from the local system -> removing from the remote system and creating a tombstone record
        for (entity_id, kind, display_name) in &diff.delete_remote {
            next_manifest.entities.remove(entity_id);
            next_manifest.tombstones.insert(
                entity_id.clone(),
                ManifestTombstone {
                    kind: *kind,
                    display_name: display_name.clone(),
                    deleted_at: now_rfc3339.clone(),
                    device_id: config.device_id.clone(),
                },
            );
            deleted_count += 1;
            remote_changed = true;
        }

        // 5c. Only adding/modifying items remotely -> Prepare the local application.
        for (entity_id, _remote_entity) in &diff.download_remote {
            let Some(payload) = downloaded_payloads.get(entity_id) else {
                continue;
            };
            stage_entity_for_local_apply(
                entity_id,
                payload,
                &local_snapshot,
                &mut local_plan,
                &mut next_vault_entries,
                &mut vault_dirty,
                &mut next_settings_base,
                &mut next_host_groups_base,
            )?;
            downloaded_count += 1;
        }

        // 5d. Only remote deletion is supported -> Data is removed locally.
        for (entity_id, _kind) in &diff.delete_local {
            if let Some(vault_id) = entity_id.strip_prefix("vault_entry:") {
                if next_vault_entries.remove(vault_id).is_some() {
                    vault_dirty = true;
                    deleted_count += 1;
                }
            } else if let Some(rel_path) = entity_id_to_relative_path(entity_id)? {
                local_plan.file_deletes.insert(rel_path);
                deleted_count += 1;
            }
        }

        // 5e. Automatic Semantic Merging (Settings / HostGroups / Credentials)
        for candidate in &diff.auto_merge {
            let Some(loc) = local_snapshot.entities.get(&candidate.entity_id) else {
                continue;
            };
            let Some(remote_payload) = downloaded_payloads.get(&candidate.entity_id) else {
                continue;
            };
            let prefer_remote = is_timestamp_newer(&candidate.remote.updated_at, &loc.updated_at);
            match candidate.kind {
                SyncEntityKind::Settings => {
                    let local_val: Value = serde_json::from_slice(&loc.payload_bytes)
                        .map_err(|_| AppError::invalid("本地设置快照损坏"))?;
                    let remote_val: Value = serde_json::from_slice(remote_payload)
                        .map_err(|_| AppError::invalid("远端设置快照损坏"))?;
                    let merged = merge_json_three_way(
                        local_state.settings_base.as_ref(),
                        &local_val,
                        &remote_val,
                        prefer_remote,
                    );
                    let merged_bytes = serde_json::to_vec(&merged)
                        .map_err(|_| AppError::infrastructure("序列化合并后设置失败"))?;
                    let merged_hash = sha256_hex(&merged_bytes);
                    if merged_hash != loc.content_hash {
                        stage_entity_for_local_apply(
                            "settings",
                            &merged_bytes,
                            &local_snapshot,
                            &mut local_plan,
                            &mut next_vault_entries,
                            &mut vault_dirty,
                            &mut next_settings_base,
                            &mut next_host_groups_base,
                        )?;
                        downloaded_count += 1;
                    }
                    if merged_hash != candidate.remote.content_hash {
                        let (blob_hash, frame) =
                            encrypt_entity_blob(keys, "settings", &merged_bytes)?;
                        blobs_to_upload.push(("settings".to_owned(), blob_hash.clone(), frame));
                        next_manifest.entities.insert(
                            "settings".to_owned(),
                            ManifestEntity {
                                kind: SyncEntityKind::Settings,
                                display_name: loc.display_name.clone(),
                                content_hash: merged_hash,
                                blob_hash,
                                updated_at: now_rfc3339.clone(),
                                device_id: config.device_id.clone(),
                            },
                        );
                        uploaded_count += 1;
                        remote_changed = true;
                    }
                    next_settings_base = Some(merged);
                }
                SyncEntityKind::HostGroups => {
                    let local_val: Value = serde_json::from_slice(&loc.payload_bytes)
                        .map_err(|_| AppError::invalid("本地主机分组快照损坏"))?;
                    let remote_val: Value = serde_json::from_slice(remote_payload)
                        .map_err(|_| AppError::invalid("远端主机分组快照损坏"))?;
                    let merged = merge_host_groups_three_way(
                        local_state.host_groups_base.as_ref(),
                        &local_val,
                        &remote_val,
                        prefer_remote,
                    );
                    let merged_bytes = serde_json::to_vec(&merged)
                        .map_err(|_| AppError::infrastructure("序列化合并后主机分组失败"))?;
                    let merged_hash = sha256_hex(&merged_bytes);
                    if merged_hash != loc.content_hash {
                        stage_entity_for_local_apply(
                            "host_groups",
                            &merged_bytes,
                            &local_snapshot,
                            &mut local_plan,
                            &mut next_vault_entries,
                            &mut vault_dirty,
                            &mut next_settings_base,
                            &mut next_host_groups_base,
                        )?;
                        downloaded_count += 1;
                    }
                    if merged_hash != candidate.remote.content_hash {
                        let (blob_hash, frame) =
                            encrypt_entity_blob(keys, "host_groups", &merged_bytes)?;
                        blobs_to_upload.push(("host_groups".to_owned(), blob_hash.clone(), frame));
                        next_manifest.entities.insert(
                            "host_groups".to_owned(),
                            ManifestEntity {
                                kind: SyncEntityKind::HostGroups,
                                display_name: loc.display_name.clone(),
                                content_hash: merged_hash,
                                blob_hash,
                                updated_at: now_rfc3339.clone(),
                                device_id: config.device_id.clone(),
                            },
                        );
                        uploaded_count += 1;
                        remote_changed = true;
                    }
                    next_host_groups_base = Some(merged);
                }
                SyncEntityKind::Credential => {
                    if prefer_remote {
                        stage_entity_for_local_apply(
                            &candidate.entity_id,
                            remote_payload,
                            &local_snapshot,
                            &mut local_plan,
                            &mut next_vault_entries,
                            &mut vault_dirty,
                            &mut next_settings_base,
                            &mut next_host_groups_base,
                        )?;
                        downloaded_count += 1;
                    } else {
                        let (blob_hash, frame) =
                            encrypt_entity_blob(keys, &candidate.entity_id, &loc.payload_bytes)?;
                        blobs_to_upload.push((
                            candidate.entity_id.clone(),
                            blob_hash.clone(),
                            frame,
                        ));
                        next_manifest.entities.insert(
                            candidate.entity_id.clone(),
                            ManifestEntity {
                                kind: SyncEntityKind::Credential,
                                display_name: loc.display_name.clone(),
                                content_hash: loc.content_hash.clone(),
                                blob_hash,
                                updated_at: loc.updated_at.clone(),
                                device_id: config.device_id.clone(),
                            },
                        );
                        uploaded_count += 1;
                        remote_changed = true;
                    }
                }
                _ => {}
            }
        }

        if vault_dirty {
            local_plan.merged_vault_entries = Some(next_vault_entries.into_values().collect());
        }

        // If there are no any remote or local changes, simply proceed with the baseline update and return to “NoChanges”.
        if !remote_changed && local_plan.is_empty() {
            update_local_base_state(
                root,
                &mut local_state,
                &next_manifest,
                remote_etag,
                &config.preferences.scope,
                next_settings_base.or(local_snapshot.settings_json),
                next_host_groups_base.or(local_snapshot.host_groups_json),
                &now_rfc3339,
            )?;
            return Ok(SyncRunReport {
                outcome: SyncOutcome::NoChanges,
                summary: "当前已是最新状态，无需同步。".to_owned(),
                uploaded_count: 0,
                downloaded_count: 0,
                deleted_count: 0,
                conflict_count: 0,
                revision: Some(next_manifest.revision),
                conflicts: Vec::new(),
            });
        }

        // 6. Before locking the resource, immutable Blobs are first uploaded. Finally, the conditions for accessing the resource are specified in the Manifest (Copy-on-Write mechanism ensures that the remote resource will never be corrupted).
        let mut committed_etag = remote_etag.clone();
        if remote_changed {
            for (_entity_id, blob_hash, frame) in &blobs_to_upload {
                let key = blob_object_key(blob_hash);
                let _ = backend
                    .put(
                        &key,
                        frame.clone(),
                        PutPrecondition::Unconditional,
                        cancellation.clone(),
                    )
                    .await?;
            }
            next_manifest.revision = remote_manifest.revision.saturating_add(1);
            next_manifest.updated_at = now_rfc3339.clone();
            next_manifest.device_id = config.device_id.clone();

            let manifest_json = serde_json::to_vec(&next_manifest)
                .map_err(|_| AppError::infrastructure("序列化同步清单失败"))?;
            let manifest_frame = encrypt_payload(keys, MANIFEST_AAD, &manifest_json)?;
            let precondition = match (manifest_existed, remote_etag.as_deref()) {
                (false, _) => PutPrecondition::IfNoneMatch,
                (true, Some(tag)) => PutPrecondition::IfMatch(tag),
                (true, None) => PutPrecondition::Unconditional,
            };

            match backend
                .put(
                    MANIFEST_OBJECT_KEY,
                    manifest_frame,
                    precondition,
                    cancellation.clone(),
                )
                .await
            {
                Ok(PutOutcome::Written { etag }) => {
                    committed_etag = etag;
                }
                Ok(PutOutcome::PreconditionFailed) => {
                    if attempt + 1 < MAX_MANIFEST_CAS_RETRIES {
                        continue;
                    }
                    return Err(AppError::conflict(
                        "另一台设备刚刚提交了更新，请稍后重新点击同步",
                    ));
                }
                Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                    local_state.outcome_unknown = true;
                    let _ = write_sync_state(root, &local_state);
                    return Ok(SyncRunReport {
                        outcome: SyncOutcome::OutcomeUnknown,
                        summary: "远端清单提交结果未知，请先执行状态核对再重试。".to_owned(),
                        uploaded_count: 0,
                        downloaded_count: 0,
                        deleted_count: 0,
                        conflict_count: 0,
                        revision: None,
                        conflicts: Vec::new(),
                    });
                }
                Err(error) => return Err(error),
            }
        }

        // 7. After the short lock verifies that the local snapshot has not drifted, the atomic application of local changes is performed, and the UI is refreshed.
        match apply_local_plan(configuration, vault, &local_plan, Some(&local_snapshot)) {
            Ok(LocalApplyOutcome::Applied) => {}
            Ok(LocalApplyOutcome::LocalDrift) => {
                if !remote_changed && attempt + 1 < MAX_MANIFEST_CAS_RETRIES {
                    continue;
                }
                return Err(AppError::conflict(
                    "同步期间本地配置文件发生修改，已保护本机改动，请重新点击同步",
                ));
            }
            Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                local_state.outcome_unknown = true;
                let _ = write_sync_state(root, &local_state);
                return Ok(SyncRunReport {
                    outcome: SyncOutcome::OutcomeUnknown,
                    summary: "本地同步应用结果未知，请先核对状态后再继续。".to_owned(),
                    uploaded_count,
                    downloaded_count,
                    deleted_count,
                    conflict_count: 0,
                    revision: Some(next_manifest.revision),
                    conflicts: Vec::new(),
                });
            }
            Err(error) => return Err(error),
        }

        // 8. Advance the base state of this machine.
        update_local_base_state(
            root,
            &mut local_state,
            &next_manifest,
            committed_etag,
            &config.preferences.scope,
            next_settings_base.or(local_snapshot.settings_json),
            next_host_groups_base.or(local_snapshot.host_groups_json),
            &now_rfc3339,
        )?;

        // 9. Old blobs that are no longer referenced will be safely deleted. Please try your best; if the deletion fails, the successfully synchronized acknowledgments will still remain intact.
        if remote_changed {
            let active_blobs: BTreeSet<&str> = next_manifest
                .entities
                .values()
                .map(|e| e.blob_hash.as_str())
                .collect();
            for stale_blob in old_blob_hashes {
                if !active_blobs.contains(stale_blob.as_str()) {
                    let _ = backend
                        .delete(&blob_object_key(&stale_blob), cancellation.clone())
                        .await;
                }
            }
        }

        let summary = format_sync_summary(uploaded_count, downloaded_count, deleted_count);
        return Ok(SyncRunReport {
            outcome: SyncOutcome::Succeeded,
            summary,
            uploaded_count,
            downloaded_count,
            deleted_count,
            conflict_count: 0,
            revision: Some(next_manifest.revision),
            conflicts: Vec::new(),
        });
    }

    Err(AppError::conflict("远端清单持续并发更新，请稍后重试"))
}

/// Based on the user's selection of `KeepLocal` / `UseRemote` / `KeepBoth`, the conflict will be resolved for each concurrent issue, and the process will be advanced immediately.
///
/// @author kongweiguang
pub(crate) async fn execute_resolve_conflict(
    configuration: &ConfigurationStore,
    vault: &VaultStore,
    config: &PersistedSyncConfig,
    backend: &dyn SyncBackend,
    keys: &SyncDerivedKeys,
    decision: (&str, SyncConflictResolution),
    cancellation: CancellationToken,
) -> AppResult<SyncRunReport> {
    let (entity_id, resolution) = decision;
    let root = configuration.root();
    let mut local_state = read_sync_state(root, &config.device_id)?;
    let Some(pos) = local_state
        .pending_conflicts
        .iter()
        .position(|c| c.item.entity_id == entity_id)
    else {
        return Err(AppError::invalid("指定的冲突条目不存在或已处理"));
    };
    let conflict = local_state.pending_conflicts[pos].clone();
    let local_snapshot = scan_local_workspace(configuration, vault, &config.preferences.scope)?;

    let mut local_plan = LocalApplyPlan::default();
    let mut next_vault_entries = local_snapshot.vault_entries.clone();
    let mut vault_dirty = false;
    let mut dummy_settings = local_state.settings_base.clone();
    let mut dummy_groups = local_state.host_groups_base.clone();

    match resolution {
        SyncConflictResolution::KeepLocal => {
            // Align the baseline with the remote version, ensuring that subsequent synchronization operations consider the local version as a “one-way update” that overwrites the remote version.
            if let (Some(rem_hash), Some(rem_blob)) = (
                conflict.remote_content_hash.clone(),
                conflict.remote_blob_hash.clone(),
            ) {
                local_state.base_entities.insert(
                    entity_id.to_owned(),
                    BaseEntityRecord {
                        kind: conflict.item.kind,
                        display_name: conflict.item.display_name.clone(),
                        content_hash: rem_hash,
                        blob_hash: rem_blob,
                        updated_at: conflict
                            .item
                            .remote_updated_at
                            .clone()
                            .unwrap_or_else(|| Utc::now().to_rfc3339()),
                    },
                );
            } else {
                // The remote entry has been deleted. To restore the local entry as a new addition, simply remove the local base record.
                local_state.base_entities.remove(entity_id);
            }
        }
        SyncConflictResolution::UseRemote => {
            if conflict.item.remote_deleted {
                if let Some(rel_path) = entity_id_to_relative_path(entity_id)? {
                    local_plan.file_deletes.insert(rel_path);
                }
                local_state.base_entities.remove(entity_id);
            } else if let Some(blob_hash) = conflict.remote_blob_hash.as_deref() {
                let remote_bytes = download_and_decrypt_blob(
                    backend,
                    keys,
                    entity_id,
                    blob_hash,
                    cancellation.clone(),
                )
                .await?;
                stage_entity_for_local_apply(
                    entity_id,
                    &remote_bytes,
                    &local_snapshot,
                    &mut local_plan,
                    &mut next_vault_entries,
                    &mut vault_dirty,
                    &mut dummy_settings,
                    &mut dummy_groups,
                )?;
                if let Some(rem_hash) = conflict.remote_content_hash.clone() {
                    local_state.base_entities.insert(
                        entity_id.to_owned(),
                        BaseEntityRecord {
                            kind: conflict.item.kind,
                            display_name: conflict.item.display_name.clone(),
                            content_hash: rem_hash,
                            blob_hash: blob_hash.to_owned(),
                            updated_at: conflict
                                .item
                                .remote_updated_at
                                .clone()
                                .unwrap_or_else(|| Utc::now().to_rfc3339()),
                        },
                    );
                }
            }
        }
        SyncConflictResolution::KeepBoth => {
            // Keep the original local file and generate a new ID plus a separate conflict-copy file for the remote version if present.
            if let Some(blob_hash) = conflict.remote_blob_hash.as_deref() {
                let remote_bytes = download_and_decrypt_blob(
                    backend,
                    keys,
                    entity_id,
                    blob_hash,
                    cancellation.clone(),
                )
                .await?;
                let (_copy_entity_id, copy_rel_path, copy_bytes) =
                    build_conflict_copy_entity(conflict.item.kind, &remote_bytes)?;
                local_plan.file_writes.insert(copy_rel_path, copy_bytes);
                // Align the original entity's baseline with the remote hash value. This ensures that any modifications made to the original entity can be retained, and new copies will be uploaded during subsequent synchronization processes.
                if let Some(rem_hash) = conflict.remote_content_hash.clone() {
                    local_state.base_entities.insert(
                        entity_id.to_owned(),
                        BaseEntityRecord {
                            kind: conflict.item.kind,
                            display_name: conflict.item.display_name.clone(),
                            content_hash: rem_hash,
                            blob_hash: blob_hash.to_owned(),
                            updated_at: conflict
                                .item
                                .remote_updated_at
                                .clone()
                                .unwrap_or_else(|| Utc::now().to_rfc3339()),
                        },
                    );
                }
            } else {
                // The remote copy has been deleted, but the local copy can still be modified. Remove the base copy so that the local copy can be uploaded as a new entity.
                local_state.base_entities.remove(entity_id);
            }
        }
    }

    if vault_dirty {
        local_plan.merged_vault_entries = Some(next_vault_entries.into_values().collect());
    }
    if matches!(
        apply_local_plan(configuration, vault, &local_plan, Some(&local_snapshot))?,
        LocalApplyOutcome::LocalDrift
    ) {
        return Err(AppError::conflict(
            "处理冲突期间本地配置文件发生修改，请重新尝试裁决",
        ));
    }

    local_state.pending_conflicts.remove(pos);
    write_sync_state(root, &local_state)?;

    if !local_state.pending_conflicts.is_empty() {
        let remaining: Vec<_> = local_state
            .pending_conflicts
            .iter()
            .map(|c| c.item.clone())
            .collect();
        return Ok(SyncRunReport {
            outcome: SyncOutcome::Conflict,
            summary: format!("已处理该冲突，仍有 {} 项待处理。", remaining.len()),
            uploaded_count: 0,
            downloaded_count: 0,
            deleted_count: 0,
            conflict_count: remaining.len(),
            revision: local_state.last_revision,
            conflicts: remaining,
        });
    }

    // All conflicts have been resolved. Now, perform a full synchronization to bring both ends into alignment.
    execute_synchronize(configuration, vault, config, backend, keys, cancellation).await
}

/// In the `OutcomeUnknown` state, perform purely read-only remote verification and local interrupt recovery operations. Once health is confirmed, the blockade can be lifted.
///
/// @author kongweiguang
pub(crate) async fn execute_verify_unknown(
    configuration: &ConfigurationStore,
    config: &PersistedSyncConfig,
    backend: &dyn SyncBackend,
    keys: &SyncDerivedKeys,
    cancellation: CancellationToken,
) -> AppResult<()> {
    let root = configuration.root();
    let recovered = {
        let storage = configuration.storage_coordinator();
        let _guard = storage
            .lock()
            .map_err(|_| AppError::infrastructure("无法锁定配置存储以核对同步状态"))?;
        recover_pending_sync_apply_locked(root)?
    };
    if !recovered.is_empty() {
        let _ = configuration.refresh_external_changes(recovered, false);
    }
    let (remote_manifest, remote_etag, _existed) =
        fetch_remote_manifest(backend, keys, &config.device_id, cancellation).await?;
    let mut state = read_sync_state(root, &config.device_id)?;
    state.last_revision = Some(remote_manifest.revision);
    state.last_manifest_etag = remote_etag;
    state.outcome_unknown = false;
    write_sync_state(root, &state)
}

/// Verify the old synchronization password and perform atomic rewriting of `key-envelope.json` (O(1) single-condition write operation; zero risk of double writes).
///
/// Since the independent and random `payload_key` and `vault_dek` are both protected by the AEAD
/// envelope provided by `key-envelope.json`, rotating the synchronization password simply requires
/// repackaging the envelope using a new random salt and new KEK. Then, replacing `If-Match` in the
/// envelope will ensure its effectiveness.
///
/// @author kongweiguang
pub(crate) async fn execute_change_passphrase(
    configuration: &ConfigurationStore,
    config: &PersistedSyncConfig,
    backend: &dyn SyncBackend,
    current_passphrase: &str,
    new_passphrase: &str,
    kdf_params: KdfParameters,
    cancellation: CancellationToken,
) -> AppResult<SyncRunReport> {
    let Some(envelope_obj) = backend
        .get(KEY_ENVELOPE_OBJECT_KEY, cancellation.clone())
        .await?
    else {
        return Err(AppError::invalid("远端加密信封不存在，无法修改同步口令"));
    };
    let old_envelope: KeyEnvelope = serde_json::from_slice(&envelope_obj.bytes)
        .map_err(|_| AppError::invalid("远端加密信封格式损坏"))?;
    let (dek, session_keys) = open_key_envelope(current_passphrase, &old_envelope)?;
    let new_envelope = rewrap_key_envelope(new_passphrase, &dek, &session_keys, kdf_params)?;
    let envelope_bytes = serde_json::to_vec_pretty(&new_envelope)
        .map_err(|_| AppError::infrastructure("序列化新密钥信封失败"))?;

    let precondition = match envelope_obj.etag.as_deref() {
        Some(tag) => PutPrecondition::IfMatch(tag),
        None => PutPrecondition::Unconditional,
    };
    match backend
        .put(
            KEY_ENVELOPE_OBJECT_KEY,
            envelope_bytes,
            precondition,
            cancellation,
        )
        .await
    {
        Ok(PutOutcome::Written { .. }) => {
            let root = configuration.root();
            let state = read_sync_state(root, &config.device_id)?;
            Ok(SyncRunReport {
                outcome: SyncOutcome::Succeeded,
                summary: "同步口令已安全更新。".to_owned(),
                uploaded_count: 1,
                downloaded_count: 0,
                deleted_count: 0,
                conflict_count: 0,
                revision: state.last_revision,
                conflicts: Vec::new(),
            })
        }
        Ok(PutOutcome::PreconditionFailed) => {
            Err(AppError::conflict("修改口令期间远端密钥信封已变更，请重试"))
        }
        Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
            let root = configuration.root();
            let mut state = read_sync_state(root, &config.device_id)?;
            state.outcome_unknown = true;
            let _ = write_sync_state(root, &state);
            Ok(SyncRunReport {
                outcome: SyncOutcome::OutcomeUnknown,
                summary: "远端密钥信封更新结果未知，请核对同步状态并确认口令是否生效。".to_owned(),
                uploaded_count: 0,
                downloaded_count: 0,
                deleted_count: 0,
                conflict_count: 0,
                revision: state.last_revision,
                conflicts: Vec::new(),
            })
        }
        Err(error) => Err(error),
    }
}

/// Read and decrypt `manifest.enc` from the remote side. Return an empty list if the remote side is not initialized yet.
pub(crate) async fn fetch_remote_manifest(
    backend: &dyn SyncBackend,
    keys: &SyncDerivedKeys,
    device_id: &str,
    cancellation: CancellationToken,
) -> AppResult<(SyncManifest, Option<String>, bool)> {
    let Some(obj) = backend.get(MANIFEST_OBJECT_KEY, cancellation).await? else {
        return Ok((SyncManifest::empty(device_id), None, false));
    };
    let plaintext = decrypt_payload(keys, MANIFEST_AAD, &obj.bytes)?;
    let manifest: SyncManifest = serde_json::from_slice(&plaintext)
        .map_err(|_| AppError::invalid("远端同步清单 JSON 格式无效"))?;
    Ok((manifest, obj.etag, true))
}

fn encrypt_entity_blob(
    keys: &SyncDerivedKeys,
    entity_id: &str,
    plaintext: &[u8],
) -> AppResult<(String, Vec<u8>)> {
    let aad = format!("kerminal-sync-blob:v1:{entity_id}");
    let frame = encrypt_payload(keys, aad.as_bytes(), plaintext)?;
    let blob_hash = sha256_hex(&frame);
    Ok((blob_hash, frame))
}

async fn download_and_decrypt_blob(
    backend: &dyn SyncBackend,
    keys: &SyncDerivedKeys,
    entity_id: &str,
    blob_hash: &str,
    cancellation: CancellationToken,
) -> AppResult<Vec<u8>> {
    let key = blob_object_key(blob_hash);
    let Some(obj) = backend.get(&key, cancellation).await? else {
        return Err(AppError::invalid("远端缺少清单引用的同步数据块"));
    };
    if sha256_hex(&obj.bytes) != blob_hash {
        return Err(AppError::invalid("远端同步数据块摘要校验失败"));
    }
    let aad = format!("kerminal-sync-blob:v1:{entity_id}");
    decrypt_payload(keys, aad.as_bytes(), &obj.bytes)
}

#[allow(clippy::too_many_arguments)]
fn stage_entity_for_local_apply(
    entity_id: &str,
    payload: &[u8],
    local_snapshot: &LocalWorkspaceSnapshot,
    local_plan: &mut LocalApplyPlan,
    next_vault_entries: &mut BTreeMap<String, SyncedVaultEntry>,
    vault_dirty: &mut bool,
    next_settings_base: &mut Option<Value>,
    next_host_groups_base: &mut Option<Value>,
) -> AppResult<()> {
    if entity_id.starts_with("vault_entry:") {
        let entry: SyncedVaultEntry = serde_json::from_slice(payload)
            .map_err(|_| AppError::invalid("远端 Vault 凭据条目格式无效"))?;
        next_vault_entries.insert(entry.id.clone(), entry);
        *vault_dirty = true;
        return Ok(());
    }
    if entity_id == "settings" {
        let json_val: Value = serde_json::from_slice(payload)
            .map_err(|_| AppError::invalid("远端设置载荷格式无效"))?;
        *next_settings_base = Some(json_val);
    } else if entity_id == "host_groups" {
        let json_val: Value = serde_json::from_slice(payload)
            .map_err(|_| AppError::invalid("远端主机分组载荷格式无效"))?;
        *next_host_groups_base = Some(json_val);
    }
    if let Some(rel_path) = entity_id_to_relative_path(entity_id)? {
        let rendered = render_entity_to_disk_bytes(
            entity_id,
            payload,
            local_snapshot.raw_settings_toml.as_deref(),
        )?;
        local_plan.file_writes.insert(rel_path, rendered);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn update_local_base_state(
    root: &std::path::Path,
    state: &mut LocalSyncState,
    manifest: &SyncManifest,
    etag: Option<String>,
    scope: &SyncScopeSettings,
    settings_base: Option<Value>,
    host_groups_base: Option<Value>,
    synced_at: &str,
) -> AppResult<()> {
    state.last_sync_at = Some(synced_at.to_owned());
    state.last_revision = Some(manifest.revision);
    state.last_manifest_etag = etag;
    state.outcome_unknown = false;
    state.pending_conflicts.clear();
    state.settings_base = settings_base;
    state.host_groups_base = host_groups_base;
    state.base_entities = manifest
        .entities
        .iter()
        .filter(|(_, entity)| entity_in_scope(entity.kind, scope))
        .map(|(id, entity)| {
            (
                id.clone(),
                BaseEntityRecord {
                    kind: entity.kind,
                    display_name: entity.display_name.clone(),
                    content_hash: entity.content_hash.clone(),
                    blob_hash: entity.blob_hash.clone(),
                    updated_at: entity.updated_at.clone(),
                },
            )
        })
        .collect();
    write_sync_state(root, state)
}

fn blob_object_key(blob_hash: &str) -> String {
    format!("blobs/{blob_hash}.enc")
}

fn format_sync_summary(uploaded: usize, downloaded: usize, deleted: usize) -> String {
    let mut parts = Vec::new();
    if uploaded > 0 {
        parts.push(format!("上传 {uploaded} 项"));
    }
    if downloaded > 0 {
        parts.push(format!("拉取 {downloaded} 项"));
    }
    if deleted > 0 {
        parts.push(format!("移除 {deleted} 项"));
    }
    if parts.is_empty() {
        "同步完成。".to_owned()
    } else {
        format!("同步完成：{}。", parts.join("，"))
    }
}
