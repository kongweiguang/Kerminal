//! The initial configuration of the directory and offline verification of the contract regression testing were performed for the first time (no longer managed by `.gitignore`).
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
};

use kerminal_application::preferences::ConfigurationValidationScope;
use kerminal_domain::preferences::ConfigurationMode;
use kerminal_infrastructure::configuration::ConfigurationStore;

struct TemporaryConfigRoot(PathBuf);

impl TemporaryConfigRoot {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "kerminal-config-bootstrap-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).expect("创建隔离配置目录");
        Self(root)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TemporaryConfigRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// During the initial initialization, `.gitignore` will not be created or modified. However, the offline full-checking process must be performed directly, without automatically generating any keys.
#[test]
fn fresh_initialization_does_not_manage_gitignore_and_passes_offline_validation() {
    let temp = TemporaryConfigRoot::new();
    ConfigurationStore::initialize(temp.path()).expect("首次初始化配置仓储");

    assert!(
        !temp.path().join(".gitignore").exists(),
        "彻底移除旧 Git 同步后启动不应自动写入 .gitignore"
    );
    assert!(!temp.path().join("secrets/vault-key.toml").exists());
    assert!(!temp.path().join("secrets/vault.toml").exists());

    let report = ConfigurationStore::validate_root(temp.path(), ConfigurationValidationScope::All)
        .expect("离线全范围校验应可执行");
    assert!(
        report.valid,
        "初始化目录校验应通过: {:?}",
        report.diagnostics
    );
    assert_eq!(report.error_count, 0);
}

/// When the system fails to start due to damaged configuration files, the original settings will be retained, and the system will enter a read-only recovery mode. User files will not be overwritten during this process.
#[test]
fn corrupt_settings_enters_readonly_recovery_without_overwriting_source() {
    let temp = TemporaryConfigRoot::new();
    let corrupt = "themeMode = [broken";
    fs::write(temp.path().join("settings.toml"), corrupt).expect("写入损坏设置");

    let store = ConfigurationStore::initialize(temp.path()).expect("损坏配置仍可初始化仓储");
    assert_eq!(
        store.recovery_state().mode,
        ConfigurationMode::ReadOnlyRecovery
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("settings.toml")).expect("回读损坏原文"),
        corrupt
    );
}
