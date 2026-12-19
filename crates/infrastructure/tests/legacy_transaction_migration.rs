//! 已完成的旧版文件事务不能阻断迁移，未完成或无法核对的材料仍须保留并阻断。
//!
//! @author kongweiguang

use std::{fs, path::Path};

use kerminal_application::data_migration::{DataMigrationReadiness, DataMigrationRepository};
use kerminal_infrastructure::data_migration::FileDataMigrationRepository;

const CHANGE_ID: &str = "profiles-legacy-fixture";

/// 构造与旧 FileStore 相同的终态 journal/manifest，不复制任何真实用户配置或凭据。
fn terminal_archive(root: &Path, rolled_back: bool) -> (String, String) {
    let status = if rolled_back { "repaired" } else { "applied" };
    let phase = if rolled_back {
        "rolled_back"
    } else {
        "committed"
    };
    let file = if rolled_back {
        "rolled-back.toml"
    } else {
        "committed.toml"
    };
    let manifest = format!(
        "schema_version = 1\n[[change_sets]]\nid = \"{CHANGE_ID}\"\nstatus = \"{status}\"\nstarted_at = \"123\"\ncompleted_at = \"124\"\ntouched_files = [\"settings.toml\"]\n"
    );
    let journal = format!(
        "schema_version = 1\nid = \"{CHANGE_ID}\"\nstarted_at = \"123\"\nphase = \"{phase}\"\n[[entries]]\nrelative_path = \"settings.toml\"\noriginal_exists = false\naction = \"write\"\nstaged_path = \".storage-transactions/{CHANGE_ID}/staged/settings.toml\"\nintended_sha256 = \"sha256:{}\"\n",
        "a".repeat(64)
    );
    let directory = root.join(".storage-transactions").join(CHANGE_ID);
    fs::create_dir_all(&directory).expect("创建隔离旧事务目录");
    fs::write(directory.join(file), &journal).expect("写入旧事务终态");
    fs::write(root.join("storage-manifest.toml"), &manifest).expect("写入旧事务总清单");
    fs::write(root.join("settings.toml"), "schema_version = 1\n").expect("写入当前有效配置");
    (manifest, journal)
}

/// 通过公开入口验证旧版空暂存目录可迁移、历史存档保持原样且重复执行幂等。
/// @author kongweiguang
#[test]
fn completed_legacy_archives_migrate_without_replaying_or_deleting_them() {
    for rolled_back in [false, true] {
        let root = tempfile::tempdir().expect("创建隔离根");
        let (manifest, journal) = terminal_archive(root.path(), rolled_back);
        let staged = root
            .path()
            .join(".storage-transactions")
            .join(CHANGE_ID)
            .join("staged/profiles");
        fs::create_dir_all(&staged).expect("模拟旧版删除文件后保留的空目录");
        let repository = FileDataMigrationRepository::new(root.path());
        let inspection = repository.inspect().expect("只读预检");
        assert_eq!(inspection.readiness, DataMigrationReadiness::Legacy);
        assert!(inspection.blockers.is_empty());
        assert!(!root.path().join(".storage.lock").exists());
        assert!(!root.path().join(".kerminal-migration").exists());
        repository.migrate().expect("终态存档允许迁移");
        assert_eq!(
            fs::read_to_string(root.path().join("storage-manifest.toml")).unwrap(),
            manifest
        );
        let file = if rolled_back {
            "rolled-back.toml"
        } else {
            "committed.toml"
        };
        assert_eq!(
            fs::read_to_string(
                root.path()
                    .join(".storage-transactions")
                    .join(CHANGE_ID)
                    .join(file)
            )
            .unwrap(),
            journal
        );
        assert_eq!(
            fs::read_to_string(root.path().join("settings.toml")).unwrap(),
            "schema_version = 1\n"
        );
        assert_eq!(
            repository.inspect().unwrap().readiness,
            DataMigrationReadiness::Current
        );
        assert_eq!(repository.migrate().unwrap().changed_file_count, 0);
        assert!(staged.is_dir());
    }
}

/// 终态收据旁的 pending/未知/暂存材料先校验复制到 `.kerminal-recovery/`，再移除活动原项；
/// 有效历史存档与 manifest 保持原字节，迁移随后正常完成。
/// @author kongweiguang
#[test]
fn pending_or_unknown_material_beside_terminal_receipt_is_quarantined_and_migrates() {
    for name in ["pending.toml", "unknown.txt", "staged"] {
        let root = tempfile::tempdir().expect("创建隔离根");
        let (manifest, journal) = terminal_archive(root.path(), false);
        let extra = root
            .path()
            .join(".storage-transactions")
            .join(CHANGE_ID)
            .join(name);
        if name == "staged" {
            fs::create_dir(&extra).unwrap();
            fs::write(extra.join("pending-data"), "preserve recovery evidence").unwrap();
        } else {
            fs::write(&extra, "preserve recovery evidence").unwrap();
        }
        let repository = FileDataMigrationRepository::new(root.path());
        let inspection = repository.inspect().unwrap();
        assert_eq!(inspection.readiness, DataMigrationReadiness::Legacy);
        assert!(inspection.blockers.is_empty(), "{name}");
        assert!(!inspection.requires_recovery(), "{name}");
        assert!(!inspection.issues.is_empty(), "{name}");

        let report = repository
            .migrate()
            .unwrap_or_else(|error| panic!("迁移不应阻断 {name}: {error}"));
        let summary = report
            .recovery_summary
            .as_ref()
            .unwrap_or_else(|| panic!("缺少隔离摘要 {name}"));
        let relative = if name == "staged" {
            format!(".storage-transactions/{CHANGE_ID}/staged")
        } else {
            format!(".storage-transactions/{CHANGE_ID}/{name}")
        };
        let item = summary
            .items
            .iter()
            .find(|item| item.original_relative_path == relative)
            .unwrap_or_else(|| panic!("缺少隔离项 {relative}: {:?}", summary.items));
        let backup = root.path().join(&item.backup_relative_path);
        if name == "staged" {
            assert_eq!(
                fs::read(backup.join("pending-data")).unwrap(),
                b"preserve recovery evidence"
            );
        } else {
            assert_eq!(fs::read(backup).unwrap(), b"preserve recovery evidence");
        }
        assert!(!extra.exists(), "{name}");
        assert_eq!(
            fs::read_to_string(root.path().join("storage-manifest.toml")).unwrap(),
            manifest,
            "{name}"
        );
        assert_eq!(
            fs::read_to_string(
                root.path()
                    .join(".storage-transactions")
                    .join(CHANGE_ID)
                    .join("committed.toml")
            )
            .unwrap(),
            journal,
            "{name}"
        );
        assert_eq!(
            repository.inspect().unwrap().readiness,
            DataMigrationReadiness::Current,
            "{name}"
        );
    }
}

/// 无法与总清单/目录身份核对的终态收据整目录隔离备份，迁移仍完成且原字节保留在恢复目录。
#[test]
fn unverified_terminal_receipts_are_quarantined_and_migration_completes() {
    for defect in [
        "phase",
        "id",
        "schema",
        "manifest",
        "paths",
        "missing_manifest",
        "corrupt",
    ] {
        let root = tempfile::tempdir().expect("创建隔离根");
        let (mut manifest, mut journal) = terminal_archive(root.path(), false);
        match defect {
            "phase" => journal = journal.replace("phase = \"committed\"", "phase = \"applying\""),
            "id" => {
                journal = journal.replace(&format!("id = \"{CHANGE_ID}\""), "id = \"another-id\"")
            }
            "schema" => journal = journal.replace("schema_version = 1", "schema_version = 99"),
            "manifest" => {
                manifest = manifest.replace("status = \"applied\"", "status = \"repaired\"")
            }
            "paths" => {
                manifest = manifest.replace(
                    "touched_files = [\"settings.toml\"]",
                    "touched_files = [\"hosts/another.toml\"]",
                )
            }
            "corrupt" => journal = "invalid [toml".to_owned(),
            "missing_manifest" => {}
            _ => unreachable!(),
        }
        let manifest_path = root.path().join("storage-manifest.toml");
        fs::write(&manifest_path, &manifest).unwrap();
        if defect == "missing_manifest" {
            fs::remove_file(&manifest_path).unwrap();
        }
        let receipt = root
            .path()
            .join(".storage-transactions")
            .join(CHANGE_ID)
            .join("committed.toml");
        fs::write(&receipt, &journal).unwrap();
        let repository = FileDataMigrationRepository::new(root.path());
        let inspection = repository.inspect().unwrap();
        assert!(inspection.blockers.is_empty(), "{defect}");
        assert!(!inspection.requires_recovery(), "{defect}");
        assert!(!inspection.issues.is_empty(), "{defect}");

        let report = repository
            .migrate()
            .unwrap_or_else(|error| panic!("迁移不应阻断 {defect}: {error}"));
        let summary = report
            .recovery_summary
            .as_ref()
            .unwrap_or_else(|| panic!("缺少隔离摘要 {defect}"));
        let relative = format!(".storage-transactions/{CHANGE_ID}");
        let item = summary
            .items
            .iter()
            .find(|item| item.original_relative_path == relative)
            .unwrap_or_else(|| panic!("缺少隔离项 {relative}: {:?}", summary.items));
        let backup = root
            .path()
            .join(&item.backup_relative_path)
            .join("committed.toml");
        assert_eq!(fs::read(backup).unwrap(), journal.as_bytes(), "{defect}");
        assert!(!receipt.exists(), "{defect}");
        if defect == "missing_manifest" {
            assert!(!manifest_path.exists(), "{defect}");
        } else {
            assert_eq!(
                fs::read_to_string(manifest_path).unwrap(),
                manifest,
                "{defect}"
            );
        }
        assert_eq!(
            repository.inspect().unwrap().readiness,
            DataMigrationReadiness::Current,
            "{defect}"
        );
    }
}
