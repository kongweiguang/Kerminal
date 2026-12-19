//! 识别旧 FileStore 的终态存档；只核对历史收据，不执行、删除或重放其中的路径。
//!
//! @author kongweiguang

use std::collections::HashSet;

use super::*;

const TRANSACTION_ROOT: &str = ".storage-transactions";

/// 未知、活动或混合恢复材料转隔离计划；旧版删除 staged 文件后留下的空目录不代表未完成事务。
/// @author kongweiguang
pub(super) fn inspect_archives(
    root: &Path,
    manifest: Option<&OldStorageManifest>,
    plans: &mut Vec<QuarantineItemPlan>,
) -> AppResult<()> {
    let transactions = root.join(TRANSACTION_ROOT);
    let entries = match fs::read_dir(&transactions) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(io_error("读取旧事务目录失败")(source)),
    };
    let mut entries = entries
        .collect::<Result<Vec<_>, _>>()
        .map_err(io_error("读取旧事务目录失败"))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name_text = name.to_string_lossy().into_owned();
        if matches!(
            name_text.as_str(),
            "profile-default.json" | "host-group.json"
        ) || is_always_preserved_runtime_entry(&name_text)
        {
            continue;
        }
        let relative_root = format!("{TRANSACTION_ROOT}/{name_text}");
        let metadata = entry.file_type().map_err(io_error("读取旧事务目录失败"))?;
        if !metadata.is_dir() || metadata.is_symlink() {
            plans.push(legacy_plan(
                &relative_root,
                "corrupt_legacy_transaction",
                Some("旧事务条目不是普通目录".to_owned()),
            ));
            continue;
        }
        let mut children = fs::read_dir(entry.path())
            .map_err(io_error("读取旧事务存档失败"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(io_error("读取旧事务存档失败"))?;
        children.sort_by_key(|child| child.file_name());
        let receipts: Vec<_> = children
            .iter()
            .filter(|child| {
                matches!(
                    child.file_name().to_str(),
                    Some("committed.toml" | "rolled-back.toml")
                )
            })
            .collect();
        let [receipt] = receipts.as_slice() else {
            plans.push(legacy_plan(
                &relative_root,
                "pending_legacy_transaction",
                Some("旧事务存档缺少唯一终态收据".to_owned()),
            ));
            continue;
        };
        let receipt_name = receipt.file_name();
        let (phase, status) = match receipt_name.to_str() {
            Some("committed.toml") => ("committed", "applied"),
            Some("rolled-back.toml") => ("rolled_back", "repaired"),
            _ => unreachable!("receipt filter only accepts known names"),
        };
        let relative = Path::new(TRANSACTION_ROOT).join(&name).join(&receipt_name);
        let journal = read_optional_regular_file(root, &relative, MAX_DOCUMENT_BYTES)
            .ok()
            .flatten()
            .and_then(|bytes| {
                std::str::from_utf8(&bytes)
                    .ok()
                    .and_then(|source| toml::from_str::<TerminalJournal>(source).ok())
            });
        let valid = journal
            .as_ref()
            .is_some_and(|journal| valid_archive(journal, name.to_str(), phase, status, manifest));
        if !valid {
            plans.push(legacy_plan(
                &relative_root,
                "corrupt_legacy_transaction",
                Some("旧事务终态收据与总清单不匹配".to_owned()),
            ));
            continue;
        }
        for child in &children {
            if child.path() == receipt.path() {
                continue;
            }
            let child_name = child.file_name();
            let child_text = child_name.to_string_lossy();
            let child_relative = format!("{relative_root}/{child_text}");
            if child_text == "staged" {
                let child_meta = fs::symlink_metadata(child.path())
                    .map_err(io_error("读取旧事务暂存目录失败"))?;
                if child_meta.file_type().is_symlink() || !child_meta.is_dir() {
                    plans.push(legacy_plan(
                        &child_relative,
                        "pending_legacy_transaction",
                        Some("旧事务暂存路径不是普通目录".to_owned()),
                    ));
                } else if !empty_directory_tree(&child.path())? {
                    plans.push(legacy_plan(
                        &child_relative,
                        "pending_legacy_transaction",
                        Some("旧事务暂存目录仍含未清理材料".to_owned()),
                    ));
                }
            } else {
                plans.push(legacy_plan(
                    &child_relative,
                    "pending_legacy_transaction",
                    Some("旧事务存档目录含未知材料".to_owned()),
                ));
            }
        }
    }
    Ok(())
}

/// 旧版逐个删除暂存文件但保留父目录；只接受无链接、无文件的有限目录树，避免忽略恢复材料。
/// @author kongweiguang
fn empty_directory_tree(root: &Path) -> AppResult<bool> {
    let mut pending = vec![root.to_path_buf()];
    let mut count = 0usize;
    while let Some(directory) = pending.pop() {
        count += 1;
        if count > 4096 {
            return Ok(false);
        }
        let metadata =
            fs::symlink_metadata(&directory).map_err(io_error("读取旧事务暂存目录失败"))?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Ok(false);
        }
        for child in fs::read_dir(&directory).map_err(io_error("读取旧事务暂存目录失败"))?
        {
            pending.push(child.map_err(io_error("读取旧事务暂存目录失败"))?.path());
        }
    }
    Ok(true)
}

/// 历史目标可能已被后续事务修改，因此核对收据身份与清单，不拿旧 after 摘要要求当前文件回退。
fn valid_archive(
    journal: &TerminalJournal,
    directory_id: Option<&str>,
    phase: &str,
    status: &str,
    manifest: Option<&OldStorageManifest>,
) -> bool {
    let Some(manifest) = manifest.filter(|manifest| {
        manifest.schema_version == 1
            && manifest.active_change_set_id.is_none()
            && manifest.repair_state.is_none()
    }) else {
        return false;
    };
    let changes: Vec<_> = manifest
        .change_sets
        .iter()
        .filter(|change| change.id == journal.id)
        .collect();
    let [change] = changes.as_slice() else {
        return false;
    };
    if journal.schema_version != 1
        || directory_id != Some(journal.id.as_str())
        || journal.phase != phase
        || journal.started_at.trim().is_empty()
        || change.started_at != journal.started_at
        || change.status != status
        || !change
            .completed_at
            .as_ref()
            .is_some_and(|value| !value.trim().is_empty())
        || journal.entries.is_empty()
    {
        return false;
    }
    let mut targets = HashSet::new();
    for entry in &journal.entries {
        if !valid_entry(entry, &journal.id, phase == "committed")
            || !targets.insert(entry.relative_path.as_str())
        {
            return false;
        }
    }
    let declared: HashSet<_> = change.touched_files.iter().map(String::as_str).collect();
    declared.len() == change.touched_files.len() && declared == targets
}

/// 只接受旧 FileStore 的已知记录结构和路径关系；校验不访问收据内的备份或 staged 路径。
fn valid_entry(entry: &TerminalEntry, id: &str, committed: bool) -> bool {
    let path = &entry.relative_path;
    if path.is_empty()
        || path.contains(['\\', ':'])
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return false;
    }
    if entry.original_exists {
        if entry.backup_path.as_deref() != Some(format!("backups/{id}/{path}").as_str())
            || (committed && entry.original_sha256.is_none())
        {
            return false;
        }
    } else if entry.backup_path.is_some() || entry.original_sha256.is_some() {
        return false;
    }
    if entry
        .original_sha256
        .as_ref()
        .is_some_and(|digest| !valid_digest(digest))
    {
        return false;
    }
    match entry.action.as_str() {
        "write" => {
            entry.staged_path.as_deref()
                == Some(format!("{TRANSACTION_ROOT}/{id}/staged/{path}").as_str())
                && entry
                    .intended_sha256
                    .as_ref()
                    .is_some_and(|digest| valid_digest(digest))
        }
        "delete" => entry.staged_path.is_none() && entry.intended_sha256.is_none(),
        _ => false,
    }
}

/// 固定旧版 sha256 前缀与摘要长度，避免任意缺失内容被伪装成完整的已提交收据。
fn valid_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|digest| {
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalJournal {
    schema_version: u32,
    id: String,
    started_at: String,
    phase: String,
    #[serde(rename = "last_error")]
    _last_error: Option<String>,
    entries: Vec<TerminalEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalEntry {
    relative_path: String,
    original_exists: bool,
    backup_path: Option<String>,
    original_sha256: Option<String>,
    action: String,
    staged_path: Option<String>,
    intended_sha256: Option<String>,
}
