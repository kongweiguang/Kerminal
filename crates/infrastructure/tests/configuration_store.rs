//! Testing the isolation contract between documented configuration recovery, CAS, and default profiles.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, ffi::OsString, fs, path::PathBuf, sync::Arc};

use kerminal_application::{
    AppError, PreferencesService, PublicErrorCode,
    preferences::{
        AppColorScheme, BackgroundFit, CONFIG_GUIDE, CONFIG_GUIDE_REVISION,
        ConfigurationGuideStatus, ConfigurationRepository, ConfigurationValidationRepository,
        ConfigurationValidationScope, ConfigurationValidationService,
        ConfigurationValidationSeverity, DefaultLocalShellProvider, InterfaceLanguage,
        ProfileRepository, ProfileService, SettingsSnapshot, ThemeMode, ToolRailPanelPlacement,
        ToolRailToolId, ToolbarItemId, ToolbarZone, WorkbenchActionItemId,
    },
};
use kerminal_domain::{
    preferences::{ConfigDocumentPath, ConfigurationMode},
    sessions::LocalSessionTarget,
};
use kerminal_infrastructure::configuration::ConfigurationStore;
use sha2::Digest;

const LEGACY_SETTINGS: &str =
    include_str!("../../../tests/fixtures/configuration/settings-v0.3.45.toml");
const CONFIG_GUIDE_V2: &str =
    include_str!("../../../tests/fixtures/configuration/config-guide-v2.md");

struct TemporaryConfigRoot(PathBuf);

impl TemporaryConfigRoot {
    /// Each contract test uses a separate temporary root to avoid accessing the current user’s `~/.kerminal`.
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("kerminal-config-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("创建隔离配置目录");
        Self(root)
    }
}

impl Drop for TemporaryConfigRoot {
    /// After the test ends, the system will clean up its temporary directories. This does not rely on real user data from external repositories.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Extract a TOML-fenced example from the application sharing guidelines, to avoid the need to test and maintain a second set of rules.
fn guide_toml_example(name: &str) -> String {
    let marker = format!("<!-- example:{name} -->");
    let mut lines = CONFIG_GUIDE
        .split_once(&marker)
        .unwrap_or_else(|| panic!("配置指南缺少 {name} 示例"))
        .1
        .lines();
    let fence = lines
        .find(|line| !line.trim().is_empty())
        .expect("示例标记后存在 TOML code fence");
    assert_eq!(fence.trim(), "```toml");
    let mut contents = Vec::new();
    for line in lines {
        if line.trim() == "```" {
            return contents.join("\n") + "\n";
        }
        contents.push(line);
    }
    panic!("配置指南中的 {name} 示例未闭合");
}

#[tokio::test]
/// When starting up for the first time, the default files will not be used for seeding. Notes, unknown fields, and original byte revisions will be retained during saving and reading processes.
async fn first_run_preserves_raw_configuration_without_seeding() {
    let temp = TemporaryConfigRoot::new();
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    assert_eq!(store.recovery_state().mode, ConfigurationMode::ReadWrite);
    assert!(!temp.0.join("settings.toml").exists());
    let guide = fs::read_to_string(temp.0.join("kerminal-config.md")).unwrap();
    assert!(guide.starts_with(&format!(
        "<!-- kerminal-generated-config-guide revision={CONFIG_GUIDE_REVISION} sha256="
    )));
    assert!(guide.ends_with(CONFIG_GUIDE));
    assert_eq!(
        store.configuration_guide_status(),
        ConfigurationGuideStatus::Created
    );

    let source = "schema_version = 1\n# caller-owned note\nunknown_extension = \"kept\"\n";
    store
        .write(ConfigDocumentPath::Settings, source.to_owned(), None)
        .await
        .expect("首次创建设置文件");
    let read = store
        .read(ConfigDocumentPath::Settings)
        .await
        .expect("读取设置")
        .expect("设置存在");

    assert_eq!(read.source, source);
    assert_eq!(
        fs::read(temp.0.join("settings.toml")).unwrap(),
        source.as_bytes()
    );
}

#[test]
/// For regular launches, the original guidelines are retained. Historical text is only recognized and updated through explicit migration processes.
///
/// @author kongweiguang
fn configuration_guide_runtime_preserves_old_custom_and_future_content() {
    let old = TemporaryConfigRoot::new();
    fs::write(old.0.join("kerminal-config.md"), CONFIG_GUIDE_V2).expect("写入上一版无标记生成指南");
    let old_store = ConfigurationStore::initialize(&old.0).expect("初始化旧指南配置根");
    assert_eq!(
        old_store.configuration_guide_status(),
        ConfigurationGuideStatus::UserModified
    );
    assert_eq!(
        fs::read(old.0.join("kerminal-config.md")).expect("读取保留的旧指南"),
        CONFIG_GUIDE_V2.as_bytes()
    );

    let custom = TemporaryConfigRoot::new();
    let custom_contents = "# User-owned Kerminal notes\nkeep this file\n";
    fs::write(custom.0.join("kerminal-config.md"), custom_contents).expect("写入用户自定义指南");
    let custom_store = ConfigurationStore::initialize(&custom.0).expect("保留用户指南");
    assert_eq!(
        custom_store.configuration_guide_status(),
        ConfigurationGuideStatus::UserModified
    );
    assert_eq!(
        fs::read_to_string(custom.0.join("kerminal-config.md")).unwrap(),
        custom_contents
    );

    let future = TemporaryConfigRoot::new();
    let future_body = "# Guide from a future application\n";
    let digest = sha2::Sha256::digest(future_body.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let future_contents = format!(
        "<!-- kerminal-generated-config-guide revision={} sha256={digest} -->\n{future_body}",
        CONFIG_GUIDE_REVISION + 1
    );
    fs::write(future.0.join("kerminal-config.md"), &future_contents).expect("写入未来版本指南");
    let future_store = ConfigurationStore::initialize(&future.0).expect("保护未来指南");
    assert_eq!(
        future_store.configuration_guide_status(),
        ConfigurationGuideStatus::FutureRevision {
            revision: CONFIG_GUIDE_REVISION + 1
        }
    );
    assert_eq!(
        fs::read_to_string(future.0.join("kerminal-config.md")).unwrap(),
        future_contents
    );
}

#[tokio::test]
/// Direct and typed writes to configure files due to corrupted configurations are rejected, as the original file bytes remain unchanged. Stable error codes are used to confirm such cases.
///
/// @author kongweiguang
async fn corrupt_configuration_enters_read_only_recovery() {
    let temp = TemporaryConfigRoot::new();
    let original = "schema_version = 99\nprivate_extension = \"untouched\"\n";
    fs::write(temp.0.join("settings.toml"), original).expect("写入合成的未来 schema fixture");
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");

    let recovery = store.recovery_state();
    assert_eq!(recovery.mode, ConfigurationMode::ReadOnlyRecovery);
    assert_eq!(recovery.issues[0].relative_path, "settings.toml");
    assert!(matches!(
        store
            .write(
                ConfigDocumentPath::Settings,
                "schema_version = 1\n".to_owned(),
                None,
            )
            .await,
        Err(error) if error.public_code() == PublicErrorCode::ConfigurationCorrupt
    ));
    let service = PreferencesService::new(Arc::new(store.clone()));
    assert!(matches!(
        service.load_settings().await,
        Err(error) if error.public_code() == PublicErrorCode::ConfigurationCorrupt
    ));
    assert!(matches!(
        service
            .save_settings(SettingsSnapshot::default(), None)
            .await,
        Err(error) if error.public_code() == PublicErrorCode::ConfigurationCorrupt
    ));
    assert_eq!(
        fs::read(temp.0.join("settings.toml")).unwrap(),
        original.as_bytes()
    );
}

#[tokio::test]
/// When the CAS revision expires, attempts to overwrite changes made by external editors are rejected.
async fn stale_configuration_revision_cannot_overwrite_external_edit() {
    let temp = TemporaryConfigRoot::new();
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let original = "schema_version = 1\nmarker = \"original\"\n";
    store
        .write(ConfigDocumentPath::Settings, original.to_owned(), None)
        .await
        .expect("创建设置");
    let opened = store
        .read(ConfigDocumentPath::Settings)
        .await
        .expect("读取设置")
        .expect("设置存在");
    let external = "schema_version = 1\nmarker = \"external\"\n";
    fs::write(temp.0.join("settings.toml"), external).expect("模拟外部编辑器保存");

    let error = store
        .write(
            ConfigDocumentPath::Settings,
            "schema_version = 1\nmarker = \"stale\"\n".to_owned(),
            Some(opened.revision),
        )
        .await
        .expect_err("过期 revision 必须冲突");
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(
        fs::read_to_string(temp.0.join("settings.toml")).unwrap(),
        external
    );
}

#[tokio::test]
/// The default profile is parsed by the application use cases. The working directory, parameters, and environment settings are retained from the file configuration.
async fn profile_service_resolves_configured_default_target() {
    let temp = TemporaryConfigRoot::new();
    let profiles = temp.0.join("profiles");
    fs::create_dir_all(&profiles).expect("创建 profiles fixture 目录");
    fs::write(
        profiles.join("default.toml"),
        concat!(
            "schema_version = 1\n",
            "id = \"default\"\n",
            "name = \"Configured shell\"\n",
            "shell = \"fixture-shell\"\n",
            "args = [\"--login\"]\n",
            "cwd = \"C:/fixture\"\n",
            "env = { FIXTURE_MODE = \"preserved\" }\n",
            "is_default = true\n",
            "sort_order = 10\n",
            "created_at = \"1\"\n",
            "updated_at = \"1\"\n",
            "unknown_extension = \"preserved on disk\"\n",
        ),
    )
    .expect("写入合成 profile fixture");
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let repository: Arc<dyn ProfileRepository> = Arc::new(store);
    let shell = Arc::new(FixtureShellProvider);
    let service = ProfileService::new(repository, shell);

    let target = service
        .default_local_session_target()
        .await
        .expect("解析配置默认 shell");
    assert_eq!(target.program, OsString::from("fixture-shell"));
    assert_eq!(target.args, vec![OsString::from("--login")]);
    assert_eq!(target.working_directory, Some(PathBuf::from("C:/fixture")));
    assert_eq!(
        target.environment,
        BTreeMap::from([(OsString::from("FIXTURE_MODE"), OsString::from("preserved"))])
    );
}

#[tokio::test]
/// Newly created local hosts pre-allocate a stable ID, and even an unmodified default Shell must persist; a None revision must never overwrite the same-name ID.
/// @author kongweiguang
async fn local_host_preassigned_id_creates_and_survives_reopen_without_clobbering() {
    let temp = TemporaryConfigRoot::new();
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let service = ProfileService::new(Arc::new(store), Arc::new(FixtureShellProvider));
    let default_target = service
        .default_local_session_target()
        .await
        .expect("解析本地默认目标");
    let draft = kerminal_application::preferences::ProfileDraft {
        id: Some("local-host-stable-id".to_owned()),
        name: "本地主机".to_owned(),
        shell: default_target.program.to_string_lossy().into_owned(),
        args: Vec::new(),
        cwd: None,
        env: BTreeMap::new(),
        sidebar_group_id: None,
        sort_order: 0,
    };
    let saved = service
        .save_profile(draft.clone(), None)
        .await
        .expect("默认参数的新建本地主机仍应写入");
    assert_eq!(saved.profile.id, "local-host-stable-id");
    drop(service);

    let reopened = ConfigurationStore::initialize(&temp.0).expect("重新打开隔离配置仓储");
    let service = ProfileService::new(Arc::new(reopened), Arc::new(FixtureShellProvider));
    let restored = service
        .get_profile("local-host-stable-id")
        .await
        .expect("重启后读回本地主机")
        .expect("持久本地主机存在");
    assert_eq!(restored.revision, saved.revision);
    assert_eq!(restored.profile.name, "本地主机");
    assert_eq!(restored.profile.shell, "fallback-shell");
    let failure = service
        .save_profile(draft, None)
        .await
        .expect_err("无 revision 的重复创建不得覆盖原主机");
    assert_eq!(failure.public_code(), PublicErrorCode::Conflict);
    let unchanged = service
        .get_profile("local-host-stable-id")
        .await
        .expect("冲突后读回原主机")
        .expect("原主机仍存在");
    assert_eq!(unchanged.revision, saved.revision);
}

#[test]
/// When legal v1/v2 configurations are distributed across all file directories, they remain writable. This ensures that scanning does not restrict the use of supported formats.
fn startup_accepts_supported_documents_across_configuration_tree() {
    let temp = TemporaryConfigRoot::new();
    for directory in ["profiles", "hosts", "snippets", "workflows"] {
        fs::create_dir_all(temp.0.join(directory)).expect("创建合成配置目录");
    }
    fs::write(temp.0.join("settings.toml"), "schema_version = 1\n").expect("写入 settings fixture");
    fs::write(
        temp.0.join("hosts/groups.toml"),
        "schema_version = 1\ngroups = []\n",
    )
    .expect("写入 group fixture");
    fs::write(
        temp.0.join("hosts/host-a.toml"),
        concat!(
            "schema_version = 3\n",
            "protocol = \"ssh\"\n",
            "id = \"host-a\"\n",
            "name = \"Host A\"\n",
            "host = \"host-a.internal\"\n",
            "port = 22\n",
            "username = \"deploy\"\n",
            "auth_type = \"agent\"\n",
            "production = true\n",
            "sort_order = 1\n",
            "created_at = \"1\"\n",
            "updated_at = \"1\"\n",
        ),
    )
    .expect("写入兼容 host fixture");
    fs::write(
        temp.0.join("snippets/inspect.toml"),
        concat!(
            "schema_version = 1\n",
            "id = \"inspect\"\n",
            "title = \"Inspect\"\n",
            "command = \"pwd\"\n",
            "scope = \"any\"\n",
            "sort_order = 1\n",
            "created_at = \"1\"\n",
            "updated_at = \"1\"\n",
        ),
    )
    .expect("写入 snippet fixture");
    fs::write(
        temp.0.join("workflows/deploy.toml"),
        concat!(
            "schema_version = 1\n",
            "id = \"deploy\"\n",
            "title = \"Deploy\"\n",
            "scope = \"ssh\"\n",
            "sort_order = 1\n",
            "created_at = \"1\"\n",
            "updated_at = \"1\"\n",
        ),
    )
    .expect("写入 workflow fixture");

    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    assert_eq!(store.recovery_state().mode, ConfigurationMode::ReadWrite);
    assert!(store.recovery_state().issues.is_empty());
}

#[tokio::test]
/// When the multi-directory schema is damaged, a stable error code is generated to prevent any writes from being performed. Additionally, each byte of the damaged source file is checked to ensure that it remains unchanged.
///
/// @author kongweiguang
async fn startup_locates_invalid_configuration_documents_outside_settings_and_profiles() {
    let temp = TemporaryConfigRoot::new();
    for directory in ["hosts", "snippets", "workflows"] {
        fs::create_dir_all(temp.0.join(directory)).expect("创建合成配置目录");
    }
    fs::write(
        temp.0.join("hosts/groups.toml"),
        "schema_version = 1\ngroups = \"invalid\"\n",
    )
    .expect("写入损坏 groups fixture");
    fs::write(
        temp.0.join("hosts/legacy.toml"),
        "schema_version = 1\nid = \"legacy\"\n",
    )
    .expect("写入旧 host schema fixture");
    fs::write(
        temp.0.join("snippets/unsafe.toml"),
        concat!(
            "schema_version = 1\n",
            "id = \"unsafe\"\n",
            "title = \"Unsafe\"\n",
            "command = \"echo test\"\n",
            "scope = \"any\"\n",
            "sort_order = 1\n",
            "created_at = \"1\"\n",
            "updated_at = \"1\"\n",
            "[[variables]]\n",
            "name = \"token\"\n",
            "label = \"Token\"\n",
            "description = \"Sensitive value\"\n",
            "kind = \"secret\"\n",
            "required = true\n",
            "default_value = \"synthetic-only\"\n",
            "render_strategy = \"shellArg\"\n",
        ),
    )
    .expect("写入损坏 snippet fixture");
    fs::write(
        temp.0.join("workflows/unknown-scope.toml"),
        concat!(
            "schema_version = 1\n",
            "id = \"unknown-scope\"\n",
            "title = \"Unknown\"\n",
            "scope = \"everywhere\"\n",
            "sort_order = 1\n",
            "created_at = \"1\"\n",
            "updated_at = \"1\"\n",
        ),
    )
    .expect("写入损坏 workflow fixture");

    let original_documents = [
        PathBuf::from("hosts/groups.toml"),
        PathBuf::from("hosts/legacy.toml"),
        PathBuf::from("snippets/unsafe.toml"),
        PathBuf::from("workflows/unknown-scope.toml"),
    ]
    .into_iter()
    .map(|relative_path| {
        let contents = fs::read(temp.0.join(&relative_path)).expect("读取损坏源文件原始字节");
        (relative_path, contents)
    })
    .collect::<Vec<_>>();

    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let recovery = store.recovery_state();
    assert_eq!(recovery.mode, ConfigurationMode::ReadOnlyRecovery);
    assert!(matches!(
        store
            .write(
                ConfigDocumentPath::Settings,
                "schema_version = 1\n".to_owned(),
                None,
            )
            .await,
        Err(error) if error.public_code() == PublicErrorCode::ConfigurationCorrupt
    ));
    assert!(!temp.0.join("settings.toml").exists());
    for (relative_path, original_contents) in &original_documents {
        assert_eq!(
            fs::read(temp.0.join(relative_path)).expect("读取恢复态源文件"),
            *original_contents,
            "只读恢复不得改写 {}",
            relative_path.display()
        );
    }
    let paths = recovery
        .issues
        .iter()
        .map(|issue| issue.relative_path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        vec![
            "hosts/groups.toml",
            "hosts/legacy.toml",
            "snippets/unsafe.toml",
            "workflows/unknown-scope.toml",
        ]
    );
    assert!(paths.iter().all(|path| !PathBuf::from(path).is_absolute()));
    assert!(
        paths
            .iter()
            .all(|path| !path.contains("kerminal-config-test-"))
    );
}

#[tokio::test]
/// By default, the read-only verification report fields are identical to those in the MCP contract, and no configuration files will be modified.
async fn configuration_validator_returns_read_only_report_with_stable_wire_shape() {
    let temp = TemporaryConfigRoot::new();
    fs::write(
        temp.0.join(".gitignore"),
        "secrets/vault-key.toml\nsecrets/vault-key.toml.bak.*\n",
    )
    .expect("写入隔离密钥忽略规则");
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let repository: Arc<dyn ConfigurationValidationRepository> = Arc::new(store.clone());
    let service = ConfigurationValidationService::new(repository);

    let before = fs::read(temp.0.join(".gitignore")).unwrap();
    let report = service
        .validate(ConfigurationValidationScope::All)
        .await
        .expect("执行只读配置校验");
    let encoded = serde_json::to_value(&report).expect("序列化 validator 结果");

    assert!(report.valid);
    assert_eq!(report.error_count, 0);
    assert_eq!(report.warning_count, 0);
    assert!(report.diagnostics.is_empty());
    assert_eq!(encoded["scope"], "all");
    assert_eq!(encoded["errorCount"], 0);
    assert_eq!(encoded["warningCount"], 0);
    assert!(encoded["diagnostics"].is_array());
    assert_eq!(fs::read(temp.0.join(".gitignore")).unwrap(), before);
}

/// The offline entry point allows checking for configurations that yet do not exist. It does not create directories, store locks, or generate any guidelines.
///
/// @author kongweiguang
#[test]
fn standalone_configuration_validator_does_not_initialize_missing_root() {
    let temp = TemporaryConfigRoot::new();
    let root = temp.0.join("not-initialized");

    let report = ConfigurationStore::validate_root(&root, ConfigurationValidationScope::All)
        .expect("缺省配置根可只读校验");

    assert!(report.valid);
    assert!(!root.exists());
}

/// The independent entry mechanism uses a real schema validator, while still retaining the original TOML format. Any invalid TOML entries are not removed or locked away.
///
/// @author kongweiguang
#[test]
fn standalone_configuration_validator_reports_schema_errors_without_writes() {
    let temp = TemporaryConfigRoot::new();
    let root = temp.0.join("offline-validation");
    fs::create_dir_all(&root).expect("创建隔离校验根");
    let source = b"schema_version = 99\n";
    fs::write(root.join("settings.toml"), source).expect("写入未来 schema 设置");

    let report = ConfigurationStore::validate_root(&root, ConfigurationValidationScope::Settings)
        .expect("schema 问题作为诊断返回");

    assert!(!report.valid);
    assert_eq!(report.error_count, 1);
    assert_eq!(fs::read(root.join("settings.toml")).unwrap(), source);
    assert!(!root.join(".storage.lock").exists());
    assert!(!root.join("kerminal-config.md").exists());
}

/// During offline verification, if there are journals that need to be restored, the process fails. However, the system does not attempt to restore or modify those journals.
///
/// @author kongweiguang
#[test]
fn standalone_configuration_validator_rejects_pending_transaction_without_recovery() {
    let temp = TemporaryConfigRoot::new();
    let root = temp.0.join("pending-transaction");
    let transaction_directory = root.join(".storage-transactions");
    fs::create_dir_all(&transaction_directory).expect("创建隔离事务目录");
    let journal = transaction_directory.join("profile-default.json");
    let source = br#"{"schema_version":1}"#;
    fs::write(&journal, source).expect("写入模拟待恢复 journal");

    let result = ConfigurationStore::validate_root(&root, ConfigurationValidationScope::All);

    assert!(result.is_err());
    assert_eq!(fs::read(&journal).unwrap(), source);
    assert!(!root.join(".storage.lock").exists());
    assert!(!root.join("kerminal-config.md").exists());
}

#[tokio::test]
/// The examples in the guide are directly verified by real read-only validators, ensuring that there is no drift in the field contracts between local and remote hosts.
///
/// @author kongweiguang
async fn configuration_guide_examples_pass_the_configuration_validator() {
    let temp = TemporaryConfigRoot::new();
    for directory in ["profiles", "hosts", "snippets", "workflows"] {
        fs::create_dir_all(temp.0.join(directory)).expect("创建示例目录");
    }
    fs::write(
        temp.0.join(".gitignore"),
        "secrets/vault-key.toml\nsecrets/vault-key.toml.bak.*\n",
    )
    .expect("加入本地密钥忽略规则");
    fs::write(temp.0.join("settings.toml"), guide_toml_example("settings")).expect("写入设置示例");
    fs::write(
        temp.0.join("profiles/work.toml"),
        guide_toml_example("profile"),
    )
    .expect("写入 profile 示例");
    fs::write(
        temp.0.join("hosts/groups.toml"),
        guide_toml_example("groups"),
    )
    .expect("写入分组示例");
    let host = guide_toml_example("host");
    let reference = host
        .lines()
        .find_map(|line| line.strip_prefix("secret_ref = \""))
        .and_then(|line| line.strip_suffix('\"'))
        .expect("Host 示例含凭据引用");
    let segments = reference.split(':').collect::<Vec<_>>();
    assert_eq!(
        segments,
        [
            "credential",
            "kerminal",
            "ssh",
            "build-host",
            "target",
            "password",
            "v1"
        ]
    );
    fs::write(temp.0.join("hosts/build-host.toml"), host).expect("写入主机示例");
    fs::write(
        temp.0.join("hosts/anonymous-sftp.toml"),
        guide_toml_example("no-auth-host"),
    )
    .expect("写入无认证主机示例");
    fs::write(
        temp.0.join("hosts/local-work.toml"),
        guide_toml_example("local-host"),
    )
    .expect("写入本地主机示例");
    fs::write(
        temp.0.join("snippets/inspect-host.toml"),
        guide_toml_example("snippet"),
    )
    .expect("写入片段示例");
    fs::write(
        temp.0.join("workflows/inspect-release.toml"),
        guide_toml_example("workflow"),
    )
    .expect("写入工作流示例");

    let store = ConfigurationStore::initialize(&temp.0).expect("初始化示例配置仓储");
    let repository: Arc<dyn ConfigurationValidationRepository> = Arc::new(store);
    let report = ConfigurationValidationService::new(repository)
        .validate(ConfigurationValidationScope::All)
        .await
        .expect("校验指南中的全部示例");
    assert!(report.valid, "guide examples should validate: {report:?}");
    assert_eq!(report.error_count, 0);
    assert_eq!(report.warning_count, 0);
}

/// The example in the guide is based on real-world storage settings, to prevent any drift in the document structure caused by changes in the layout and MCP listening fields.
///
/// @author kongweiguang
#[tokio::test]
async fn settings_guide_example_decodes_appearance_and_workbench_layout_fields() {
    let mut example =
        toml::from_str::<toml::Value>(&guide_toml_example("settings")).expect("指南设置示例可解析");
    let root = example.as_table().expect("设置示例根为 TOML table");
    let workbench_layout = root
        .get("workbenchLayout")
        .and_then(toml::Value::as_table)
        .expect("工作台布局位于 workbenchLayout 表");
    assert_eq!(
        workbench_layout["hostSidebarCollapsed"].as_bool(),
        Some(false)
    );
    assert_eq!(workbench_layout["hostSidebarWidth"].as_integer(), Some(220));
    assert!(
        workbench_layout["dockPanelWidths"]
            .as_table()
            .expect("工具宽度是稀疏表")
            .is_empty()
    );
    assert_eq!(workbench_layout["topPanelHeight"].as_integer(), Some(240));
    assert_eq!(
        workbench_layout["bottomPanelHeight"].as_integer(),
        Some(240)
    );
    let tool_rail = root
        .get("toolRail")
        .and_then(toml::Value::as_table)
        .expect("工具栏配置位于 toolRail 表");
    assert!(!tool_rail.contains_key("bottom"));
    let tool_rail_zones = tool_rail
        .get("zones")
        .and_then(toml::Value::as_table)
        .expect("工具栏分区位于 toolRail.zones 表");
    assert_eq!(
        tool_rail_zones["toggleHostSidebar"].as_str(),
        Some("topLeft")
    );
    assert_eq!(tool_rail_zones["sftpWorkbench"].as_str(), Some("topRight"));
    assert_eq!(tool_rail_zones["commandPalette"].as_str(), Some("topRight"));
    assert_eq!(tool_rail_zones["settings"].as_str(), Some("leftBottom"));
    assert_eq!(
        tool_rail_zones["createHost"].as_str(),
        Some("leftBottomRight")
    );
    assert_eq!(tool_rail_zones["logs"].as_str(), Some("rightBottom"));
    let appearance = root
        .get("appearance")
        .and_then(toml::Value::as_table)
        .expect("外观字段位于 appearance 表");
    for key in [
        "colorScheme",
        "interfaceLanguage",
        "backgroundEnabled",
        "backgroundFit",
        "backgroundImagePath",
        "backgroundOpacity",
        "windowOpacity",
        "windowBackdrop",
    ] {
        assert!(appearance.contains_key(key), "appearance 缺少 {key}");
        assert!(!root.contains_key(key), "{key} 不应位于根表");
    }
    assert!(root.contains_key("keybindings"), "keybindings 必须保持顶层");
    assert!(root.contains_key("themeMode"));
    assert!(root.contains_key("interfaceDensity"));
    let mcp = root
        .get("mcp")
        .and_then(toml::Value::as_table)
        .expect("MCP 监听字段位于 mcp 表");
    assert_eq!(mcp["bindMode"].as_str(), Some("loopback"));
    assert_eq!(mcp["port"].as_integer(), Some(37657));
    assert!(!mcp.contains_key("tokenRef"));

    let appearance = example
        .as_table_mut()
        .and_then(|root| root.get_mut("appearance"))
        .and_then(toml::Value::as_table_mut)
        .expect("appearance 表可修改");
    appearance.insert(
        "colorScheme".to_owned(),
        toml::Value::String("jetbrains".to_owned()),
    );
    appearance.insert(
        "interfaceLanguage".to_owned(),
        toml::Value::String("zhCn".to_owned()),
    );
    appearance.insert("backgroundEnabled".to_owned(), toml::Value::Boolean(true));
    appearance.insert(
        "backgroundFit".to_owned(),
        toml::Value::String("contain".to_owned()),
    );
    appearance.insert(
        "backgroundImagePath".to_owned(),
        toml::Value::String("C:/Users/tester/Pictures/terminal.png".to_owned()),
    );
    appearance.insert("backgroundOpacity".to_owned(), toml::Value::Integer(67));
    appearance.insert("windowOpacity".to_owned(), toml::Value::Integer(82));
    appearance.insert(
        "windowBackdrop".to_owned(),
        toml::Value::String("transparent".to_owned()),
    );

    let temp = TemporaryConfigRoot::new();
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    store
        .write(
            ConfigDocumentPath::Settings,
            toml::to_string(&example).expect("编码设置示例"),
            None,
        )
        .await
        .expect("真实仓储保存设置示例");
    let loaded = PreferencesService::new(Arc::new(store))
        .load_settings()
        .await
        .expect("typed settings port 读取设置示例");

    assert_eq!(loaded.settings.app_color_scheme, AppColorScheme::JetBrains);
    assert_eq!(loaded.settings.interface_language, InterfaceLanguage::ZhCn);
    assert!(loaded.settings.background_enabled);
    assert_eq!(loaded.settings.background_fit, BackgroundFit::Contain);
    assert_eq!(
        loaded.settings.background_image_path,
        "C:/Users/tester/Pictures/terminal.png"
    );
    assert_eq!(loaded.settings.background_opacity, 67);
    assert_eq!(loaded.settings.window_opacity, 82);
    assert_eq!(
        loaded.settings.window_backdrop,
        kerminal_application::preferences::WindowBackdrop::Transparent
    );
    assert_eq!(
        loaded.settings.mcp.bind_mode,
        kerminal_application::preferences::settings::McpBindMode::Loopback
    );
    assert_eq!(loaded.settings.mcp.port, 37657);
    assert_eq!(loaded.settings.mcp.token_ref, None);
    assert!(!loaded.settings.workbench_layout.host_sidebar_collapsed);
    assert_eq!(loaded.settings.workbench_layout.host_sidebar_width, 220);
    assert!(
        loaded
            .settings
            .workbench_layout
            .dock_panel_widths
            .is_empty()
    );
    assert_eq!(loaded.settings.workbench_layout.top_panel_height, 240);
    assert_eq!(loaded.settings.workbench_layout.bottom_panel_height, 240);
}

/// The custom directory address must be set using the “typed” method, with updates only applied to that specific key. No additional fields from the user’s configuration should be overwritten.
///
/// The determination of the directory source relies on this top-level field being read back from
/// the real storage system. If only the memory-based DTOs are verified, then any changes in the
/// document structure will only become apparent after a restart. Therefore, it’s necessary to check
/// both the guidelines-defined structures, the camelCase keys used in the disk files, as well as
/// any unknown fields that remain intact.
///
/// @author kongweiguang
#[tokio::test]
async fn plugin_catalog_url_roundtrips_through_typed_settings_without_losing_unknown_fields() {
    let example =
        toml::from_str::<toml::Value>(&guide_toml_example("settings")).expect("指南设置示例可解析");
    assert_eq!(
        example["pluginCatalogUrl"].as_str(),
        Some(""),
        "指南必须把目录地址放在顶层，空值表示官方目录"
    );

    let temp = TemporaryConfigRoot::new();
    let original = concat!(
        "schema_version = 1\n",
        "pluginCatalogUrl = \"http://127.0.0.1:8080/catalog.json\" # LAN mirror\n",
        "unknown_extension = \"preserve\"\n",
    );
    fs::write(temp.0.join("settings.toml"), original).expect("写入自定义目录设置");
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let service = PreferencesService::new(Arc::new(store.clone()));

    let loaded = service.load_settings().await.expect("读取自定义目录设置");
    assert_eq!(
        loaded.settings.plugin_catalog_url,
        "http://127.0.0.1:8080/catalog.json"
    );

    let mut changed = loaded.settings.clone();
    changed.plugin_catalog_url = "https://plugins.example.com/catalog.json".to_owned();
    service
        .save_settings(changed, loaded.revision)
        .await
        .expect("按当前 revision 保存目录地址");

    let reloaded = service
        .load_settings()
        .await
        .expect("保存后重新读取目录地址");
    assert_eq!(
        reloaded.settings.plugin_catalog_url,
        "https://plugins.example.com/catalog.json"
    );
    let source = fs::read_to_string(temp.0.join("settings.toml")).expect("读取保存后的设置");
    assert!(source.contains("unknown_extension = \"preserve\""));
    let parsed = toml::from_str::<toml::Value>(&source).expect("保存结果保持有效 TOML");
    assert_eq!(
        parsed["pluginCatalogUrl"].as_str(),
        Some("https://plugins.example.com/catalog.json")
    );
}

/// Top-level `autoCheckUpdates` defaults to enabled when missing, and after modification is persisted via a preserving patch without losing comments or unknown extension keys.
///
/// @author kongweiguang
#[tokio::test]
async fn auto_check_updates_defaults_to_true_and_roundtrips_without_losing_unknown_fields() {
    let example =
        toml::from_str::<toml::Value>(&guide_toml_example("settings")).expect("指南设置示例可解析");
    assert_eq!(
        example["autoCheckUpdates"].as_bool(),
        Some(true),
        "指南示例必须声明顶层 autoCheckUpdates 默认开启"
    );

    let temp = TemporaryConfigRoot::new();
    let original = concat!(
        "schema_version = 1\n",
        "# keep comment\n",
        "unknown_extension = \"preserve\"\n",
    );
    fs::write(temp.0.join("settings.toml"), original).expect("写入无 autoCheckUpdates 的旧设置");
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let service = PreferencesService::new(Arc::new(store));

    let loaded = service.load_settings().await.expect("读取缺省设置");
    assert!(
        loaded.settings.auto_check_updates,
        "缺失 autoCheckUpdates 的旧配置应默认开启后台自动检查"
    );

    let mut changed = loaded.settings.clone();
    changed.auto_check_updates = false;
    service
        .save_settings(changed, loaded.revision)
        .await
        .expect("按当前 revision 保存关闭自动检查");

    let reloaded = service
        .load_settings()
        .await
        .expect("保存后重新读取自动检查配置");
    assert!(!reloaded.settings.auto_check_updates);
    let source = fs::read_to_string(temp.0.join("settings.toml")).expect("读取保存后的设置文本");
    assert!(source.contains("# keep comment"));
    assert!(source.contains("unknown_extension = \"preserve\""));
    let parsed = toml::from_str::<toml::Value>(&source).expect("保存结果保持有效 TOML");
    assert_eq!(parsed["autoCheckUpdates"].as_bool(), Some(false));
}

/// The old configuration continues to use the default values of visible terminals. After switching to the backend mode, it’s necessary for the actual configuration files to remain available for later retrieval by the MCP.
///
/// @author kongweiguang
#[tokio::test]
async fn agent_commands_in_terminal_defaults_to_visible_and_persists_background() {
    let temp = TemporaryConfigRoot::new();
    let path = temp.0.join("settings.toml");
    fs::write(&path, "schema_version = 1\n[terminal]\n").expect("写入旧设置");
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let service = PreferencesService::new(Arc::new(store));

    let loaded = service.load_settings().await.expect("读取旧设置");
    let mut changed = loaded.settings;
    assert!(changed.terminal.agent_commands_in_terminal);
    changed.terminal.agent_commands_in_terminal = false;
    service
        .save_settings(changed, loaded.revision)
        .await
        .expect("按当前 revision 保存后台模式");

    let source = fs::read_to_string(&path).expect("读取保存后的设置");
    let parsed = toml::from_str::<toml::Value>(&source).expect("确认写入合法 TOML");
    assert_eq!(
        parsed["terminal"]["agentCommandsInTerminal"].as_bool(),
        Some(false)
    );
    let reloaded = service.load_settings().await.expect("重新读取终端设置");
    assert!(!reloaded.settings.terminal.agent_commands_in_terminal);
}

#[tokio::test]
/// The validator returns the future schema as invalid for diagnostic purposes, while keeping the original configuration unchanged.
///
/// @author kongweiguang
async fn configuration_validator_rejects_future_schema_without_rewriting_it() {
    let temp = TemporaryConfigRoot::new();
    let original = "schema_version = 99\nfuture_extension = \"preserve\"\n";
    fs::write(temp.0.join("settings.toml"), original).expect("写入未来 schema fixture");
    fs::write(
        temp.0.join(".gitignore"),
        "secrets/vault-key.toml\nsecrets/vault-key.toml.bak.*\n",
    )
    .expect("加入本地密钥忽略规则");
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化未来 schema 仓储");
    let repository: Arc<dyn ConfigurationValidationRepository> = Arc::new(store);
    let report = ConfigurationValidationService::new(repository)
        .validate(ConfigurationValidationScope::Settings)
        .await
        .expect("未来 schema 是 validator 诊断而非 transport error");

    assert!(!report.valid);
    assert_eq!(report.error_count, 1);
    assert_eq!(report.warning_count, 0);
    assert_eq!(
        report.diagnostics[0].severity,
        ConfigurationValidationSeverity::Error
    );
    assert_eq!(report.diagnostics[0].path, "settings.toml");
    assert_eq!(
        fs::read_to_string(temp.0.join("settings.toml")).unwrap(),
        original
    );
}

/// Unregistered legal tool IDs retain all layout preferences, preventing user configurations from being lost after plugins are restored.
///
/// @author kongweiguang
#[tokio::test]
async fn configuration_validator_accepts_unregistered_workbench_tool_id_without_rewriting_it() {
    let temp = TemporaryConfigRoot::new();
    let original = concat!(
        "schema_version = 1\n",
        "[workbenchLayout]\n",
        "dockPanelWidths = { \"vendor.weather/panel\" = 320 } # preserve\n",
        "[toolRail]\n",
        "order = [\"sftp\", \"vendor.weather/panel\"]\n",
        "hidden = [\"vendor.weather/panel\"]\n",
        "bottom = [\"vendor.weather/panel\"]\n",
        "panelPlacements = { \"vendor.weather/panel\" = \"left\" }\n",
    );
    fs::write(temp.0.join("settings.toml"), original).expect("写入含未注册 ToolId 的设置");
    fs::write(
        temp.0.join(".gitignore"),
        "secrets/vault-key.toml\nsecrets/vault-key.toml.bak.*\n",
    )
    .expect("加入隔离密钥忽略规则");
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    assert_eq!(store.recovery_state().mode, ConfigurationMode::ReadWrite);
    let repository: Arc<dyn ConfigurationValidationRepository> = Arc::new(store.clone());
    let report = ConfigurationValidationService::new(repository)
        .validate(ConfigurationValidationScope::Settings)
        .await
        .expect("校验含未注册 ToolId 的设置");

    assert!(report.valid, "合法 ToolId 应通过校验: {report:?}");
    assert_eq!(report.error_count, 0);
    assert_eq!(report.warning_count, 0);
    let settings = PreferencesService::new(Arc::new(store))
        .load_settings()
        .await
        .expect("读取含未注册 ToolId 的设置")
        .settings;
    let tool = ToolRailToolId::from_id("vendor.weather/panel").expect("插件 ToolId 合法");
    let item = ToolbarItemId::Tool(tool);
    assert_eq!(
        settings.workbench_layout.dock_panel_widths.get(&tool),
        Some(&320)
    );
    assert!(settings.tool_rail.order.contains(&item));
    assert!(settings.tool_rail.is_hidden(item));
    assert_eq!(
        settings.tool_rail.effective_zone(item),
        ToolbarZone::RightBottom
    );
    assert!(settings.tool_rail.bottom.is_empty());
    assert_eq!(
        settings.tool_rail.panel_placements.get(&tool),
        Some(&ToolRailPanelPlacement::Left)
    );
    assert_eq!(
        fs::read(temp.0.join("settings.toml")).expect("读取保留的原件"),
        original.as_bytes()
    );
}

/// Legacy `bottom` plus new six-zone/five-direction/top panel heights round-trip through the real config repository; `bottom` is cleared after save and illegal partitions are corrected.
///
/// @author kongweiguang
#[tokio::test]
async fn unified_toolbar_zones_and_top_panel_roundtrip_through_configuration_store() {
    let temp = TemporaryConfigRoot::new();
    let original = concat!(
        "schema_version = 1\n",
        "[workbenchLayout]\n",
        "bottomPanelHeight = 280\n",
        "[toolRail]\n",
        "order = [\"sftp\", \"ports\", \"toggleHostSidebar\"]\n",
        "hidden = [\"sftp\", \"ports\"]\n",
        "bottom = [\"ports\"]\n",
        "[toolRail.zones]\n",
        "toggleHostSidebar = \"leftBottomRight\"\n",
        "commandPalette = \"topLeft\"\n",
        "sftp = \"leftBottomRight\"\n",
        "[toolRail.panelPlacements]\n",
        "sftp = \"top\"\n",
        "context = \"center\"\n",
    );
    fs::write(temp.0.join("settings.toml"), original).expect("写入遗留与六区混合设置");
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let service = PreferencesService::new(Arc::new(store.clone()));

    let loaded = service.load_settings().await.expect("加载设置");
    assert_eq!(loaded.settings.workbench_layout.top_panel_height, 240);
    assert_eq!(loaded.settings.workbench_layout.bottom_panel_height, 280);
    assert!(loaded.settings.tool_rail.bottom.is_empty());
    assert_eq!(
        loaded
            .settings
            .tool_rail
            .effective_zone(ToolbarItemId::Tool(ToolRailToolId::Ports)),
        ToolbarZone::RightBottom
    );
    assert_eq!(
        loaded
            .settings
            .tool_rail
            .effective_zone(ToolbarItemId::Action(
                WorkbenchActionItemId::ToggleHostSidebar
            )),
        ToolbarZone::TopLeft
    );
    assert_eq!(
        loaded
            .settings
            .tool_rail
            .effective_zone(ToolbarItemId::Action(WorkbenchActionItemId::CommandPalette)),
        ToolbarZone::TopLeft
    );
    assert_eq!(
        loaded
            .settings
            .tool_rail
            .effective_zone(ToolbarItemId::Action(WorkbenchActionItemId::SftpWorkbench)),
        ToolbarZone::TopRight
    );
    assert_eq!(
        loaded
            .settings
            .tool_rail
            .effective_zone(ToolbarItemId::Action(WorkbenchActionItemId::CreateHost)),
        ToolbarZone::LeftBottomRight
    );
    assert_eq!(
        loaded
            .settings
            .tool_rail
            .effective_zone(ToolbarItemId::Tool(ToolRailToolId::Sftp)),
        ToolbarZone::LeftBottomRight
    );
    assert_eq!(
        loaded
            .settings
            .tool_rail
            .effective_panel_placement(ToolRailToolId::Sftp),
        ToolRailPanelPlacement::Top
    );
    assert_eq!(
        loaded
            .settings
            .tool_rail
            .effective_panel_placement(ToolRailToolId::Context),
        ToolRailPanelPlacement::Center
    );

    let mut changed = loaded.settings.clone();
    changed.workbench_layout.top_panel_height = 320;
    changed.tool_rail.hidden = ToolbarItemId::default_toolbar_order();
    service
        .save_settings(changed.clone(), loaded.revision)
        .await
        .expect("保存归一化后的统一工具栏设置");

    let raw = fs::read_to_string(temp.0.join("settings.toml")).expect("读取保存后的设置");
    let parsed: toml::Value = toml::from_str(&raw).expect("保存结果必须是有效 TOML");
    assert_eq!(
        parsed["workbenchLayout"]["topPanelHeight"].as_integer(),
        Some(320)
    );
    let saved_tool_rail = parsed["toolRail"].as_table().expect("toolRail 表存在");
    assert!(
        !saved_tool_rail.contains_key("bottom"),
        "保存后不应再重复写出遗留 bottom 字段: {raw}"
    );
    assert_eq!(
        saved_tool_rail["zones"]["ports"].as_str(),
        Some("rightBottom")
    );
    assert_eq!(
        saved_tool_rail["zones"]["toggleHostSidebar"].as_str(),
        Some("topLeft")
    );
    assert_eq!(
        saved_tool_rail["zones"]["sftpWorkbench"].as_str(),
        Some("topRight")
    );
    assert_eq!(
        saved_tool_rail["zones"]["createHost"].as_str(),
        Some("leftBottomRight")
    );
    assert_eq!(
        saved_tool_rail["zones"]["sftp"].as_str(),
        Some("leftBottomRight")
    );
    assert_eq!(
        saved_tool_rail["panelPlacements"]["sftp"].as_str(),
        Some("top")
    );
    assert_eq!(
        saved_tool_rail["panelPlacements"]["context"].as_str(),
        Some("center")
    );

    let reloaded = service.load_settings().await.expect("重新读取保存结果");
    assert_eq!(reloaded.settings.workbench_layout.top_panel_height, 320);
    assert_eq!(reloaded.settings.tool_rail, changed.tool_rail);
}

/// Illegal tool IDs cannot be mixed into any layout field. If the verification fails, the user’s original file will be retained for further processing.
///
/// @author kongweiguang
#[tokio::test]
async fn configuration_validator_rejects_invalid_workbench_tool_id_without_rewriting_it() {
    for (field, original) in [
        (
            "dockPanelWidths",
            "schema_version = 1\n[workbenchLayout]\ndockPanelWidths = { \"vendor.weather/panel/extra\" = 320 } # preserve\n",
        ),
        (
            "order",
            "schema_version = 1\n[toolRail]\norder = [\"vendor.weather//panel\"] # preserve\n",
        ),
        (
            "hidden",
            "schema_version = 1\n[toolRail]\nhidden = [\"/panel\"] # preserve\n",
        ),
        (
            "bottom",
            "schema_version = 1\n[toolRail]\nbottom = [\"vendor/\"] # preserve\n",
        ),
        (
            "zones",
            "schema_version = 1\n[toolRail]\nzones = { \"vendor/invalid\" = \"topLeft\" } # preserve\n",
        ),
        (
            "panelPlacements",
            "schema_version = 1\n[toolRail]\npanelPlacements = { \"vendor/invalid\" = \"left\" } # preserve\n",
        ),
    ] {
        toml::from_str::<toml::Value>(original).expect("非法 ID 样本仍须是有效 TOML");
        let temp = TemporaryConfigRoot::new();
        fs::write(temp.0.join("settings.toml"), original).expect("写入含非法 ToolId 的设置");
        let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
        assert_eq!(
            store.recovery_state().mode,
            ConfigurationMode::ReadOnlyRecovery
        );
        let repository: Arc<dyn ConfigurationValidationRepository> = Arc::new(store);
        let report = ConfigurationValidationService::new(repository)
            .validate(ConfigurationValidationScope::Settings)
            .await
            .expect("非法 ToolId 应作为 validator 诊断返回");

        assert!(!report.valid, "{field}: {report:?}");
        assert_eq!(report.error_count, 1, "{field}: {report:?}");
        assert_eq!(report.warning_count, 0, "{field}: {report:?}");
        assert_eq!(
            report.diagnostics[0].severity,
            ConfigurationValidationSeverity::Error
        );
        assert_eq!(report.diagnostics[0].path, "settings.toml");
        assert_eq!(
            fs::read(temp.0.join("settings.toml")).expect("读取仍受保护的原件"),
            original.as_bytes(),
            "{field} 的配置原文发生变化"
        );
    }
}

/// The unknown application palette must rely on existing read-only restoration and validation mechanisms. The original user files should not be overwritten due to the fallback mechanism.
///
/// @author kongweiguang
#[tokio::test]
async fn unknown_app_color_scheme_is_reported_without_rewriting_configuration() {
    let temp = TemporaryConfigRoot::new();
    let original = "schema_version = 1\n[appearance]\ncolorScheme = \"future\" # preserve\n";
    fs::write(temp.0.join("settings.toml"), original).expect("写入未知配色设置");
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置根");
    assert_eq!(
        store.recovery_state().mode,
        ConfigurationMode::ReadOnlyRecovery
    );
    let report = ConfigurationValidationService::new(Arc::new(store.clone()))
        .validate(ConfigurationValidationScope::Settings)
        .await
        .expect("返回未知配色诊断");
    assert!(!report.valid);
    assert!(
        report
            .diagnostics
            .iter()
            .any(|item| item.path == "settings.toml")
    );
    assert!(
        PreferencesService::new(Arc::new(store))
            .load_settings()
            .await
            .is_err()
    );
    assert_eq!(
        fs::read(temp.0.join("settings.toml")).unwrap(),
        original.as_bytes()
    );
}

#[tokio::test]
/// Even if the group does exist, the current profile still does not allow grouping. The verification only returns a diagnostic report regarding the masking process, while the original file remains intact.
///
/// @author kongweiguang
async fn configuration_validator_rejects_profile_group_without_writing() {
    let temp = TemporaryConfigRoot::new();
    let profiles = temp.0.join("profiles");
    let hosts = temp.0.join("hosts");
    fs::create_dir_all(&profiles).expect("创建 profiles fixture");
    fs::create_dir_all(&hosts).expect("创建 hosts fixture");
    fs::write(
        temp.0.join(".gitignore"),
        "secrets/vault-key.toml\nsecrets/vault-key.toml.bak.*\n",
    )
    .expect("写入隔离密钥忽略规则");
    fs::write(
        hosts.join("groups.toml"),
        "schema_version = 1\ngroups = [{ id = \"existing-group\", name = \"Existing\", sort_order = 0, created_at = \"1\", updated_at = \"1\" }]\n",
    )
    .expect("写入合成分组列表");
    let profile = concat!(
        "schema_version = 1\n",
        "id = \"launch\"\n",
        "name = \"Launch\"\n",
        "shell = \"fixture-shell\"\n",
        "is_default = true\n",
        "sidebar_group_id = \"existing-group\"\n",
        "sort_order = 10\n",
        "created_at = \"1\"\n",
        "updated_at = \"1\"\n",
    );
    fs::write(profiles.join("launch.toml"), profile).expect("写入合成 profile");
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let repository: Arc<dyn ConfigurationValidationRepository> = Arc::new(store);
    let service = ConfigurationValidationService::new(repository);

    let report = service
        .validate(ConfigurationValidationScope::Profiles)
        .await
        .expect("返回配置诊断报告");
    let after = fs::read(profiles.join("launch.toml")).unwrap();

    assert!(!report.valid);
    assert_eq!(report.error_count, 1);
    assert_eq!(report.warning_count, 0);
    assert_eq!(
        report.diagnostics[0].severity,
        ConfigurationValidationSeverity::Error
    );
    assert_eq!(report.diagnostics[0].path, "profiles/launch.toml");
    assert_eq!(report.diagnostics[0].key, None);
    assert_eq!(report.diagnostics[0].message, "Profile 不支持主机分组");
    assert!(!report.diagnostics[0].message.contains("existing-group"));
    assert_eq!(after, profile.as_bytes());
}

/// Read the v0.3.45 version of the shared file using the current SFTP key, while retaining any unknown TOML metadata and shortcut lines.
///
/// @author kongweiguang
#[tokio::test]
async fn typed_settings_roundtrip_preserves_supported_fields_and_unknown_fields() {
    let temp = TemporaryConfigRoot::new();
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let current_settings =
        LEGACY_SETTINGS.replace("timeoutSeconds = 240", "idleTimeoutSeconds = 240");
    store
        .write(ConfigDocumentPath::Settings, current_settings, None)
        .await
        .expect("当前字段形状的 settings fixture 写入");
    let service = PreferencesService::new(Arc::new(store.clone()));

    let loaded = service
        .load_settings()
        .await
        .expect("旧设置经 typed port 读取");
    assert_eq!(
        loaded.settings.workbench_layout,
        kerminal_application::preferences::WorkbenchLayoutSettings::default()
    );
    assert_eq!(loaded.settings.interface_language, InterfaceLanguage::ZhCn);
    assert!(loaded.settings.background_enabled);
    assert_eq!(
        loaded.settings.background_image_path,
        "C:/Users/tester/Pictures/terminal.png"
    );
    assert_eq!(loaded.settings.window_opacity, 82);
    assert_eq!(loaded.settings.terminal.font_size, 16);
    assert_eq!(loaded.settings.terminal.scrollback, 12_000);
    assert!(loaded.settings.desktop_notifications.enabled);
    assert_eq!(loaded.settings.sftp.global_transfers, 6);
    assert_eq!(loaded.settings.sftp.idle_timeout_seconds, 240);
    assert!(
        loaded
            .settings
            .keybindings
            .iter()
            .any(|binding| binding.action == "terminal.newTab")
    );
    assert!(
        loaded
            .settings
            .keybindings
            .iter()
            .all(|binding| binding.action != "application.quit")
    );
    assert!(
        loaded
            .settings
            .keybindings
            .iter()
            .all(|binding| binding.action != "terminal.paste")
    );

    let mut changed = loaded.settings.clone();
    changed.theme_mode = ThemeMode::Light;
    changed.window_opacity = 91;
    changed.terminal.font_size = 18;
    changed.sftp.global_transfers = 8;
    changed.workbench_layout.host_sidebar_collapsed = true;
    changed.workbench_layout.host_sidebar_width = 304;
    changed
        .workbench_layout
        .dock_panel_widths
        .insert(ToolRailToolId::Sftp, 372);
    changed
        .workbench_layout
        .dock_panel_widths
        .insert(ToolRailToolId::Logs, 296);
    changed.workbench_layout.top_panel_height = 296;
    changed.workbench_layout.bottom_panel_height = 312;
    changed
        .keybindings
        .iter_mut()
        .find(|binding| binding.action == "terminal.newTab")
        .expect("旧版 terminal.newTab action 保留")
        .binding = "Ctrl+Alt+T".to_owned();
    service
        .save_settings(changed.clone(), loaded.revision)
        .await
        .expect("typed settings 使用原 revision 保存");
    assert_eq!(
        service
            .load_settings()
            .await
            .expect("保存后重新读取")
            .settings,
        changed
    );

    let source = store
        .read(ConfigDocumentPath::Settings)
        .await
        .expect("读取原始配置")
        .expect("settings 文件存在")
        .source;
    assert!(source.contains("[appearance]\n"));
    assert!(source.contains("windowOpacity = 91 # retain this user-owned inline comment"));
    assert!(source.contains("rendererType = \"gpu\""));
    assert!(source.contains("idleTimeoutSeconds = 240"));
    assert!(!source.contains("timeoutSeconds = 240"));
    assert!(source.contains("binding = \"Ctrl+Alt+T\""));
    let parsed = toml::from_str::<toml::Value>(&source).expect("保存结果保持有效 TOML");
    let layout = parsed
        .get("workbenchLayout")
        .and_then(toml::Value::as_table)
        .expect("布局偏好以当前 settings 表保存");
    assert_eq!(layout["hostSidebarCollapsed"].as_bool(), Some(true));
    assert_eq!(layout["hostSidebarWidth"].as_integer(), Some(304));
    assert_eq!(layout["topPanelHeight"].as_integer(), Some(296));
    assert_eq!(layout["bottomPanelHeight"].as_integer(), Some(312));
    let dock_widths = layout["dockPanelWidths"]
        .as_table()
        .expect("按 ToolId 保存宽度");
    assert_eq!(dock_widths["sftp"].as_integer(), Some(372));
    assert_eq!(dock_widths["logs"].as_integer(), Some(296));
    let vendor_metadata = parsed
        .get("keybindings")
        .and_then(toml::Value::as_array)
        .and_then(|rows| {
            rows.iter().find(|row| {
                row.get("action").and_then(toml::Value::as_str) == Some("terminal.newTab")
            })
        })
        .and_then(|row| row.get("vendorMetadata"))
        .and_then(toml::Value::as_str);
    assert_eq!(vendor_metadata, Some("keep-me"));
}

/// Each application palette operates independently, while retaining the original color palettes, original annotations, and extended fields from previous versions.
///
/// @author kongweiguang
#[tokio::test]
async fn app_color_schemes_roundtrip_without_changing_terminal_or_unknown_fields() {
    let temp = TemporaryConfigRoot::new();
    let original = concat!(
        "schema_version = 1\n",
        "[appearance]\n",
        "interfaceLanguage = \"system\" # user note\n",
        "vendorAppearance = \"keep\"\n",
        "[terminal]\n",
        "colorScheme = \"tokyoNight\"\n",
        "lightColorScheme = \"github\"\n",
        "darkColorScheme = \"solarized\"\n",
    );
    fs::write(temp.0.join("settings.toml"), original).expect("写入不含应用配色的旧设置");
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置根");
    let service = PreferencesService::new(Arc::new(store.clone()));
    let mut current = service.load_settings().await.expect("加载旧设置");
    assert_eq!(current.settings.app_color_scheme, AppColorScheme::Kerminal);
    assert_eq!(
        fs::read(temp.0.join("settings.toml")).unwrap(),
        original.as_bytes()
    );
    let terminal = current.settings.terminal.clone();

    for scheme in AppColorScheme::ALL {
        current.settings.app_color_scheme = scheme;
        let saved = service
            .save_settings(current.settings, current.revision)
            .await
            .expect("按已读 revision 保存应用色板");
        assert_eq!(saved.settings.app_color_scheme, scheme);
        let reloaded = service.load_settings().await.expect("保存后重新读取");
        assert_eq!(reloaded.settings.app_color_scheme, scheme);
        assert_eq!(reloaded.settings.terminal, terminal);
        let raw = fs::read_to_string(temp.0.join("settings.toml")).expect("读取保存后的设置");
        assert!(raw.contains("interfaceLanguage = \"system\" # user note"));
        assert!(raw.contains("vendorAppearance = \"keep\""));
        let parsed: toml::Value = toml::from_str(&raw).expect("保存结果是合法 TOML");
        assert_eq!(
            parsed["appearance"]["colorScheme"].as_str(),
            Some(scheme.as_str())
        );
        assert_eq!(
            parsed["terminal"]["colorScheme"].as_str(),
            Some("tokyoNight")
        );
        assert_eq!(
            parsed["terminal"]["lightColorScheme"].as_str(),
            Some("github")
        );
        assert_eq!(
            parsed["terminal"]["darkColorScheme"].as_str(),
            Some("solarized")
        );
        current = reloaded;
    }

    let reopened = ConfigurationStore::initialize(&temp.0).expect("重新打开隔离配置根");
    let restored = PreferencesService::new(Arc::new(reopened))
        .load_settings()
        .await
        .expect("重新打开后读取偏好");
    assert_eq!(
        restored.settings.app_color_scheme,
        current.settings.app_color_scheme
    );
    assert_eq!(restored.settings.terminal, terminal);
}

/// The old SFTP names are simply treated as unknown fields during runtime. They no longer affect the typed values, or are removed by the saver itself.
///
/// @author kongweiguang
#[tokio::test]
async fn runtime_settings_do_not_interpret_or_strip_retired_sftp_alias() {
    let temp = TemporaryConfigRoot::new();
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let old_alias = "schema_version = 1\n[sftp]\ntimeoutSeconds = 240 # pre-migration note\n";
    store
        .write(ConfigDocumentPath::Settings, old_alias.to_owned(), None)
        .await
        .expect("旧名称作为未知扩展可被原文仓储保存");
    let service = PreferencesService::new(Arc::new(store.clone()));

    let loaded = service.load_settings().await.expect("读取当前设置 DTO");
    assert_eq!(loaded.settings.sftp.idle_timeout_seconds, 180);
    service
        .save_settings(loaded.settings, loaded.revision)
        .await
        .expect("按当前字段保存设置");
    let source = store
        .read(ConfigDocumentPath::Settings)
        .await
        .expect("读回原文")
        .expect("settings 文件存在")
        .source;

    assert!(source.contains("timeoutSeconds = 240 # pre-migration note"));
    assert!(source.contains("idleTimeoutSeconds = 180"));
}

/// The inline keybinding functionality also updates the bindings using the actual codec, while retaining any additional metadata.
#[tokio::test]
async fn typed_settings_patch_preserves_unknown_inline_keybinding_fields() {
    let temp = TemporaryConfigRoot::new();
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let source = r#"
schema_version = 1
themeMode = "dark"
interfaceDensity = "compact"
keybindings = [{ action = "terminal.newTab", label = "新建终端", description = "", binding = "Ctrl+Shift+T", windowsBinding = "Ctrl+Shift+T", macBinding = "Cmd+Shift+T", scope = "workspace", editable = true, vendorMetadata = "keep-me" }]
"#;
    store
        .write(ConfigDocumentPath::Settings, source.to_owned(), None)
        .await
        .expect("inline-array settings 写入");
    let service = PreferencesService::new(Arc::new(store.clone()));
    let loaded = service
        .load_settings()
        .await
        .expect("inline-array settings 读取");
    let mut changed = loaded.settings;
    changed.keybindings[0].binding = "Ctrl+Alt+T".to_owned();
    service
        .save_settings(changed, loaded.revision)
        .await
        .expect("inline-array settings 保存");

    let saved = store
        .read(ConfigDocumentPath::Settings)
        .await
        .expect("读取保存后的配置")
        .expect("settings 文件存在");
    let parsed =
        toml::from_str::<toml::Value>(&saved.source).expect("inline-array 保存结果保持有效 TOML");
    let row = parsed
        .get("keybindings")
        .and_then(toml::Value::as_array)
        .and_then(|rows| rows.first())
        .expect("keybinding row 保持存在");
    assert_eq!(
        row.get("binding").and_then(toml::Value::as_str),
        Some("Ctrl+Alt+T")
    );
    assert_eq!(
        row.get("vendorMetadata").and_then(toml::Value::as_str),
        Some("keep-me")
    );
    assert!(row.get("linuxBinding").is_none());
}

/// The optional shortcut keys allow distinguishing between cases where old configurations are missing and those where users have explicitly cleared them. This is achieved through the use of actual settings and codec values.
///
/// @author kongweiguang
#[tokio::test]
async fn optional_keybinding_fields_roundtrip_explicit_empty_values() {
    let temp = TemporaryConfigRoot::new();
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let source = r#"
schema_version = 1
themeMode = "dark"
interfaceDensity = "compact"
keybindings = [{ action = "terminal.paste", label = "粘贴", description = "", binding = "", windowsBinding = "Ctrl+V", macBinding = "Cmd+V", scope = "terminal", editable = true }]
"#;
    store
        .write(ConfigDocumentPath::Settings, source.to_owned(), None)
        .await
        .expect("旧版 paste 行写入");
    let service = PreferencesService::new(Arc::new(store.clone()));
    let loaded = service.load_settings().await.expect("旧设置可读取");
    assert_eq!(loaded.settings.keybindings[0].linux_binding, None);

    let mut changed = loaded.settings.clone();
    changed.keybindings[0].linux_binding = Some(String::new());
    service
        .save_settings(changed, loaded.revision)
        .await
        .expect("显式空平台绑定保存");

    let saved = store
        .read(ConfigDocumentPath::Settings)
        .await
        .expect("读取保存后的设置")
        .expect("settings 文件仍在");
    let parsed = toml::from_str::<toml::Value>(&saved.source).expect("保存内容是有效 TOML");
    let row = parsed
        .get("keybindings")
        .and_then(toml::Value::as_array)
        .and_then(|rows| rows.first())
        .expect("paste 行保留");
    assert_eq!(
        row.get("linuxBinding").and_then(toml::Value::as_str),
        Some("")
    );
    let reloaded = service.load_settings().await.expect("保存后可回读");
    assert_eq!(
        reloaded.settings.keybindings[0].linux_binding.as_deref(),
        Some("")
    );
}

/// Set the typed port to use the original revision of the disk. Old snapshots cannot overwrite external writes.
#[tokio::test]
async fn typed_settings_save_rejects_stale_revision_without_overwrite() {
    let temp = TemporaryConfigRoot::new();
    let store = ConfigurationStore::initialize(&temp.0).expect("初始化隔离配置仓储");
    let service = PreferencesService::new(Arc::new(store.clone()));
    let initial = service.load_settings().await.expect("初次读取默认设置");
    let mut first = initial.settings.clone();
    first.theme_mode = ThemeMode::Dark;
    let saved = service
        .save_settings(first, initial.revision)
        .await
        .expect("首次 typed 保存");
    let external_source =
        "schema_version = 1\nthemeMode = \"light\"\ninterfaceDensity = \"compact\"\n";
    store
        .write(
            ConfigDocumentPath::Settings,
            external_source.to_owned(),
            saved.revision.clone(),
        )
        .await
        .expect("模拟外部编辑器按当前 revision 保存");

    assert!(
        service
            .save_settings(SettingsSnapshot::default(), saved.revision)
            .await
            .is_err()
    );
    let source = fs::read_to_string(temp.0.join("settings.toml")).expect("外部原文仍存在");
    assert_eq!(source, external_source);
}

struct FixtureShellProvider;

impl DefaultLocalShellProvider for FixtureShellProvider {
    /// Provides a fixed fixture that does not touch the operating system shell, allowing for verification of explicit profile priorities.
    fn resolve_default(&self) -> Result<LocalSessionTarget, AppError> {
        Ok(LocalSessionTarget {
            program: OsString::from("fallback-shell"),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        })
    }
}
