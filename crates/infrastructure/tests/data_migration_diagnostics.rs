//! 迁移规划错误必须可诊断，同时不能把用户配置或绝对路径写入日志。
//!
//! @author kongweiguang

use std::{
    fs,
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
};

use kerminal_application::data_migration::{
    DataMigrationBlocker, DataMigrationReadiness, DataMigrationRepository,
};
use kerminal_infrastructure::data_migration::FileDataMigrationRepository;

#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl Write for LogCapture {
    /// subscriber 会复制 writer；共享缓冲区使隔离线程内的事件可在预检后核验。
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    /// 内存缓冲无需额外刷新，避免测试依赖文件或全局日志配置。
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 构造受管文件错误时保留原样本，使日志测试不能依靠业务文件为空而通过。
fn write_invalid_fixture(root: &Path, relative: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "schema_version = [VERY_SECRET_CONFIG_TOKEN\n").unwrap();
}

/// 三类规划失败都保留既有 blocker，并只记录公开码与受控阶段，不泄露正文和绝对路径。
/// @author kongweiguang
#[test]
fn data_migration_planner_warnings_are_sanitized_and_keep_blockers() {
    for (stage, relative, blocker) in [
        (
            "profile_hosts",
            "profiles/example.toml",
            DataMigrationBlocker::ConfigurationNotMigratable,
        ),
        (
            "configuration",
            "settings.toml",
            DataMigrationBlocker::ConfigurationNotMigratable,
        ),
        (
            "agent_workspace",
            "agents/sessions/session-1/session.toml",
            DataMigrationBlocker::AgentWorkspaceNotMigratable,
        ),
    ] {
        let root = tempfile::Builder::new()
            .prefix("sensitive-path-")
            .tempdir()
            .unwrap();
        fs::write(
            root.path().join(".kerminal-format.toml"),
            b"data_format = 4\nmigration_contract = 3\n",
        )
        .unwrap();
        write_invalid_fixture(root.path(), relative);
        let capture = LogCapture::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer({
                let capture = capture.clone();
                move || capture.clone()
            })
            .finish();
        let inspection = tracing::subscriber::with_default(subscriber, || {
            FileDataMigrationRepository::new(root.path())
                .inspect()
                .unwrap()
        });
        assert_eq!(inspection.readiness, DataMigrationReadiness::Blocked);
        assert_eq!(inspection.blockers, vec![blocker]);
        let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains(stage), "missing stage in {log}");
        assert!(log.contains("error_code"), "missing public code in {log}");
        assert!(!log.contains("VERY_SECRET_CONFIG_TOKEN"));
        assert!(!log.contains(&root.path().to_string_lossy().to_string()));
        assert!(!root.path().join(".storage.lock").exists());
    }
}
