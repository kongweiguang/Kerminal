//! Configuration repository and migration loop closure for the Host schema v3 serial port format.
//!
//! @author kongweiguang

use std::{fs, path::PathBuf, sync::Arc};

use kerminal_application::{
    connections::{
        HostConnectionRepository,
        management::{
            HostAuthenticationMode, HostDraft, HostManagementRepository, HostManagementService,
            HostSftpOptions, ManagedJumpHost, RdpClientMode, RdpSharedFolder,
        },
    },
    data_migration::DataMigrationRepository,
};
use kerminal_domain::{
    connections::{HostEndpoint, RemoteProtocol, SshAuthentication, SshHostKeyPolicy},
    identity::HostId,
    preferences::ConfigurationMode,
    sessions::{
        SerialDataBits, SerialFlowControl, SerialParity, SerialSessionTarget, SerialStopBits,
    },
};
use kerminal_session::connections::management::HostConfigurationRepository;
use kerminal_storage::{
    configuration::ConfigurationStore, data_migration::FileDataMigrationRepository,
};
use tempfile::tempdir;

const LEGACY_SERIAL_HOST: &str =
    include_str!("../../../tests/fixtures/configuration/host-schema-v2-serial-migration.toml");
const CURRENT_SERIAL_HOST: &str =
    include_str!("../../../tests/fixtures/configuration/host-schema-v3-serial.toml");

/// Old and new RDP configurations round-trip through real CAS, keeping legacy mode defaults and optional read-only fields compatible.
/// @author kongweiguang
#[tokio::test]
async fn host_configuration_format_rdp_options_roundtrip_and_legacy_defaults() {
    let root = tempdir().expect("isolated root");
    let store = ConfigurationStore::initialize(root.path()).expect("store");
    let repository = HostConfigurationRepository::new(store);
    let service = HostManagementService::new(Arc::new(repository.clone()));
    let id = HostId::parse("rdp-stage-one").expect("id");
    let mut draft = serial_draft(id.clone(), Vec::new());
    draft.protocol = RemoteProtocol::Rdp;
    draft.serial = None;
    draft.endpoint = HostEndpoint {
        host: "example.invalid".into(),
        port: 3389,
        username: "user".into(),
    };
    draft.rdp_display.client_mode = RdpClientMode::Embedded;
    draft.rdp_display.shared_folders = vec![RdpSharedFolder {
        name: "Downloads".into(),
        path: root.path().join("Downloads"),
        read_only: true,
    }];
    let saved = service.save_host(draft.clone(), None).await.expect("save");
    assert_eq!(saved.rdp_display, draft.rdp_display);
    let snapshot = repository.load_rdp_host(&id).await.expect("RDP snapshot");
    assert_eq!(snapshot.host_id, id);
    assert_eq!(snapshot.host_name, saved.name);
    assert_eq!(snapshot.endpoint, saved.endpoint);
    assert_eq!(snapshot.password_ref, saved.rdp_password);
    assert_eq!(snapshot.shared_folders, saved.rdp_display.shared_folders);
    let path = root.path().join("hosts/rdp-stage-one.toml");
    let source = fs::read_to_string(&path).expect("source");
    assert!(source.contains("[[rdp_options.shared_folders]]"));
    let decorated = format!(
        "# preserved top comment\ncustom_top = 'preserved'\n{}",
        source
            .replace(
                "name = \"Downloads\"",
                "name = \"Downloads\" # folder comment"
            )
            .replace("read_only = true", "read_only = true # readonly comment")
    );
    fs::write(&path, &decorated).expect("decorate");
    let current = repository
        .load_host(&id)
        .await
        .expect("read")
        .expect("host");
    service
        .save_host(draft.clone(), Some(current.revision))
        .await
        .expect("save preserving comments");
    let rewritten = fs::read_to_string(&path).expect("rewritten");
    assert!(rewritten.contains("# preserved top comment"));
    assert!(rewritten.contains("custom_top = 'preserved'"));
    assert!(rewritten.contains("# folder comment"));
    assert!(rewritten.contains("# readonly comment"));
    let mut inline_document = rewritten
        .parse::<toml_edit::DocumentMut>()
        .expect("document");
    let rdp = inline_document["rdp_options"]
        .as_table_mut()
        .expect("RDP table");
    rdp.remove("shared_folders").expect("folder tables");
    let mut inline_table = toml_edit::InlineTable::new();
    inline_table.insert("name", toml_edit::Value::from("Downloads"));
    inline_table.insert(
        "path",
        toml_edit::Value::from(
            draft.rdp_display.shared_folders[0]
                .path
                .to_str()
                .expect("UTF-8 path"),
        ),
    );
    inline_table.insert("read_only", toml_edit::Value::from(true));
    let mut array = toml_edit::Array::new();
    array.push(toml_edit::Value::InlineTable(inline_table));
    rdp.insert(
        "shared_folders",
        toml_edit::Item::Value(toml_edit::Value::Array(array)),
    );
    let inline_source = inline_document
        .to_string()
        .replace("}]", "}] # inline array comment");
    assert!(inline_source.contains("# inline array comment"));
    fs::write(&path, inline_source).expect("inline fixture");
    let current = repository
        .load_host(&id)
        .await
        .expect("inline read")
        .expect("host");
    service
        .save_host(draft.clone(), Some(current.revision))
        .await
        .expect("save inline");
    let inline_rewritten = fs::read_to_string(&path).expect("inline rewritten");
    assert!(inline_rewritten.contains("# inline array comment"));
    assert!(inline_rewritten.contains("shared_folders = ["));
    let legacy = rewritten
        .replace("client_mode = \"embedded\"\n", "")
        .replace("read_only = true # readonly comment\n", "");
    assert!(!legacy.contains("client_mode ="));
    fs::write(&path, legacy).expect("legacy fixture");
    let legacy = repository
        .load_host(&id)
        .await
        .expect("legacy read")
        .expect("host");
    assert_eq!(legacy.rdp_display.client_mode, RdpClientMode::External);
    assert!(!legacy.rdp_display.shared_folders[0].read_only);
}

/// The file validation entry rejects wrong enums, shapes, duplicate names, and relative paths while preserving the original configuration for recovery.
/// @author kongweiguang
#[tokio::test]
async fn host_configuration_format_rdp_invalid_fields_enter_recovery() {
    let root = tempdir().expect("isolated root");
    let store = ConfigurationStore::initialize(root.path()).expect("store");
    let repository = HostConfigurationRepository::new(store);
    let service = HostManagementService::new(Arc::new(repository));
    let id = HostId::parse("rdp-invalid").expect("id");
    let mut draft = serial_draft(id, Vec::new());
    draft.protocol = RemoteProtocol::Rdp;
    draft.serial = None;
    draft.endpoint = HostEndpoint {
        host: "example.invalid".into(),
        port: 3389,
        username: "".into(),
    };
    draft.rdp_display.client_mode = RdpClientMode::Embedded;
    draft.rdp_display.shared_folders = vec![RdpSharedFolder {
        name: "Docs".into(),
        path: root.path().join("docs"),
        read_only: false,
    }];
    service.save_host(draft, None).await.expect("save");
    let path = root.path().join("hosts/rdp-invalid.toml");
    let source = fs::read_to_string(&path).expect("source");
    for broken in [
        source.replace("client_mode = \"embedded\"", "client_mode = \"unknown\""),
        source.replace("client_mode = \"embedded\"", "client_mode = true"),
        source.replace("read_only = false", "read_only = 1"),
        source.replace("name = \"Docs\"", "name = \"../bad\""),
        source.replace(
            root.path().join("docs").to_string_lossy().as_ref(),
            "relative",
        ),
        format!(
            "{source}\n[[rdp_options.shared_folders]]\nname = 'docs'\npath = {}\n",
            toml::Value::String(root.path().to_string_lossy().into_owned())
        ),
    ] {
        assert_ne!(broken, source);
        fs::write(&path, &broken).expect("invalid fixture");
        let reloaded = ConfigurationStore::initialize(root.path()).expect("recovery store");
        assert_eq!(
            reloaded.recovery_state().mode,
            ConfigurationMode::ReadOnlyRecovery
        );
        assert_eq!(fs::read_to_string(&path).expect("preserved"), broken);
    }
}

/// All advanced fields go through real configuration CAS and the reader; re-editing keeps the original values instead of mistaking echo for actual persistence.
///
/// @author kongweiguang
#[tokio::test]
async fn host_advanced_options_round_trip_through_current_configuration() {
    let root = tempdir().expect("隔离配置根");
    let store = ConfigurationStore::initialize(root.path()).expect("初始化当前配置");
    let repository = HostConfigurationRepository::new(store);
    let service = HostManagementService::new(Arc::new(repository.clone()));
    let id = HostId::parse("host-options").expect("测试 ID 合法");
    let mut draft = serial_draft(id.clone(), Vec::new());
    draft.protocol = RemoteProtocol::Ssh;
    draft.serial = None;
    draft.endpoint = HostEndpoint {
        host: "example.invalid".to_owned(),
        port: 22,
        username: "user".to_owned(),
    };
    draft.connect_timeout_ms = 45_000;
    draft.keepalive_interval_ms = None;
    draft.terminal_options.term = Some("screen-256color".to_owned());
    draft.terminal_options.initial_working_directory = Some("/srv/work".to_owned());
    draft.note = Some("构建节点用途\n维护联系人：发布团队".to_owned());
    draft.sftp_options.local_start_directory = Some(root.path().to_path_buf());
    draft.sftp_options.remote_start_directory = Some("/srv/files".to_owned());
    draft.sftp_options.enabled = false;
    draft.sftp_options.preserve_mtime = false;
    draft.sftp_options.follow_source_symlinks = true;
    draft.sftp_options.concurrency = Some(3);
    draft.rdp_display.fullscreen = false;
    draft.rdp_display.width = Some(1440);
    draft.rdp_display.height = Some(900);
    let saved = service
        .save_host(draft.clone(), None)
        .await
        .expect("保存所有高级项");
    assert_eq!(saved.connect_timeout_ms, 45_000);
    assert_eq!(saved.keepalive_interval_ms, None);
    assert_eq!(saved.terminal_options, draft.terminal_options);
    assert_eq!(saved.sftp_options, draft.sftp_options);
    assert_eq!(saved.rdp_display, draft.rdp_display);
    assert_eq!(saved.note, draft.note);
    let path = root.path().join("hosts/host-options.toml");
    let raw = fs::read_to_string(&path).expect("读取真实 TOML");
    let parsed: toml::Value = toml::from_str(&raw).expect("有效 TOML");
    assert_eq!(
        parsed["ssh_options"]["terminal"]["connect_timeout_seconds"].as_integer(),
        Some(45)
    );
    assert_eq!(
        parsed["ssh_options"]["terminal"]["keepalive_seconds"].as_integer(),
        Some(0)
    );
    assert_eq!(
        parsed["ssh_options"]["sftp"]["concurrency"].as_integer(),
        Some(3)
    );
    assert_eq!(parsed["rdp_options"]["width"].as_integer(), Some(1440));
    assert_eq!(parsed["note"].as_str(), draft.note.as_deref());
    draft.name = "Renamed without losing options".to_owned();
    let updated = service
        .save_host(draft, Some(saved.revision.clone()))
        .await
        .expect("CAS 更新");
    let readback = repository
        .load_host(&id)
        .await
        .expect("当前 reader 可读")
        .expect("主机存在");
    assert_eq!(readback, updated);

    for broken in [
        raw.replace("concurrency = 3", "concurrency = 0"),
        raw.replace("width = 1440", "width = 1"),
        raw.replace("keepalive_seconds = 0", "keepalive_seconds = 601"),
    ] {
        fs::write(&path, &broken).expect("写隔离非法样本");
        let invalid = ConfigurationStore::initialize(root.path()).expect("恢复态可打开");
        assert_eq!(
            invalid.recovery_state().mode,
            ConfigurationMode::ReadOnlyRecovery
        );
        assert_eq!(fs::read_to_string(&path).expect("原值保留"), broken);
    }
}

/// New SSH options go through real save, profile decoding, and legacy field defaults; invalid input preserves the original bytes and enters recovery.
///
/// @author kongweiguang
#[tokio::test]
async fn ssh_terminal_security_options_roundtrip_and_legacy_defaults() {
    let root = tempdir().expect("隔离配置根");
    let store = ConfigurationStore::initialize(root.path()).expect("初始化配置");
    let repository = HostConfigurationRepository::new(store);
    let service = HostManagementService::new(Arc::new(repository.clone()));
    let id = HostId::parse("ssh-options-contract").expect("合法主机 ID");
    let mut draft = serial_draft(id.clone(), Vec::new());
    draft.protocol = RemoteProtocol::Ssh;
    draft.serial = None;
    draft.endpoint = HostEndpoint {
        host: "example.invalid".into(),
        port: 22,
        username: "user".into(),
    };
    draft.terminal_options.forward_agent = true;
    draft.terminal_options.host_key_policy = SshHostKeyPolicy::Strict;
    let saved = service
        .save_host(draft.clone(), None)
        .await
        .expect("保存新选项");
    let profile = repository.load(&id).await.expect("读取连接 profile");
    assert!(profile.forward_agent);
    assert_eq!(profile.host_key_policy, SshHostKeyPolicy::Strict);
    let path = root.path().join("hosts/ssh-options-contract.toml");
    let raw = fs::read_to_string(&path).expect("读取 TOML");
    let parsed: toml::Value = toml::from_str(&raw).expect("TOML 合法");
    assert_eq!(
        parsed["ssh_options"]["terminal"]["forward_agent"].as_bool(),
        Some(true)
    );
    assert_eq!(
        parsed["ssh_options"]["terminal"]["host_key_policy"].as_str(),
        Some("strict")
    );
    draft.name = "保留选项".into();
    let updated = service
        .save_host(draft.clone(), Some(saved.revision))
        .await
        .expect("CAS 编辑");
    assert!(updated.terminal_options.forward_agent);
    assert_eq!(
        updated.terminal_options.host_key_policy,
        SshHostKeyPolicy::Strict
    );

    let legacy = raw
        .replace("forward_agent = true\n", "")
        .replace("host_key_policy = \"strict\"\n", "");
    assert_ne!(legacy, raw);
    fs::write(&path, &legacy).expect("写入旧配置");
    let reopened = ConfigurationStore::initialize(root.path()).expect("读取旧配置");
    assert_eq!(reopened.recovery_state().mode, ConfigurationMode::ReadWrite);
    let old_repository = HostConfigurationRepository::new(reopened);
    let old_profile = old_repository.load(&id).await.expect("旧配置 profile");
    assert!(!old_profile.forward_agent);
    assert_eq!(old_profile.host_key_policy, SshHostKeyPolicy::AutoTrust);
    assert_eq!(fs::read_to_string(&path).expect("未改写旧配置"), legacy);
    let old_host = old_repository
        .load_host(&id)
        .await
        .expect("读取旧主机")
        .expect("主机存在");
    draft.terminal_options.forward_agent = false;
    draft.terminal_options.host_key_policy = SshHostKeyPolicy::AutoTrust;
    HostManagementService::new(Arc::new(old_repository))
        .save_host(draft, Some(old_host.revision))
        .await
        .expect("显式保存缺省策略");
    let defaults: toml::Value =
        toml::from_str(&fs::read_to_string(&path).expect("读取缺省 TOML")).expect("TOML 合法");
    assert_eq!(
        defaults["ssh_options"]["terminal"]["forward_agent"].as_bool(),
        Some(false)
    );
    assert_eq!(
        defaults["ssh_options"]["terminal"]["host_key_policy"].as_str(),
        Some("autoTrust")
    );

    for broken in [
        raw.replace("forward_agent = true", "forward_agent = 1"),
        raw.replace(
            "host_key_policy = \"strict\"",
            "host_key_policy = \"unknown\"",
        ),
        raw.replace("host_key_policy = \"strict\"", "host_key_policy = true"),
    ] {
        assert_ne!(broken, raw);
        fs::write(&path, &broken).expect("写入非法样本");
        let invalid = ConfigurationStore::initialize(root.path()).expect("恢复态可打开");
        assert_eq!(
            invalid.recovery_state().mode,
            ConfigurationMode::ReadOnlyRecovery
        );
        assert_eq!(fs::read_to_string(&path).expect("原文保留"), broken);
    }
}

/// Verifies that a current TOML missing the newly added SFTP fields reads with safe defaults, and the test host contains no credential material.
///
/// @author kongweiguang
#[tokio::test]
async fn omitted_sftp_options_read_as_current_defaults() {
    let root = tempdir().expect("隔离配置根");
    let store = ConfigurationStore::initialize(root.path()).expect("初始化当前配置");
    let repository = HostConfigurationRepository::new(store);
    let service = HostManagementService::new(Arc::new(repository.clone()));
    let host_id = HostId::parse("sftp-defaults").expect("合成主机 ID 合法");
    let mut draft = serial_draft(host_id.clone(), Vec::new());
    draft.name = "Synthetic SSH host".to_owned();
    draft.protocol = RemoteProtocol::Ssh;
    draft.serial = None;
    draft.endpoint = HostEndpoint {
        host: "example.invalid".to_owned(),
        port: 22,
        username: "user".to_owned(),
    };
    draft.sftp_options = HostSftpOptions {
        local_start_directory: Some(root.path().join("initial-local")),
        remote_start_directory: Some("/srv/initial-remote".to_owned()),
        preserve_mtime: false,
        follow_source_symlinks: true,
        concurrency: Some(3),
        ..HostSftpOptions::default()
    };
    service
        .save_host(draft, None)
        .await
        .expect("写入无凭据的合成主机");

    let path = root.path().join("hosts/sftp-defaults.toml");
    let source = fs::read_to_string(&path).expect("读取刚写出的 host 文档");
    let mut parsed: toml::Value = toml::from_str(&source).expect("writer 输出有效 TOML");
    let sftp = parsed
        .get_mut("ssh_options")
        .and_then(toml::Value::as_table_mut)
        .and_then(|ssh| ssh.get_mut("sftp"))
        .and_then(toml::Value::as_table_mut)
        .expect("当前 host 包含 SFTP 表");
    for field in [
        "local_start_directory",
        "remote_start_directory",
        "preserve_mtime",
        "follow_source_symlinks",
        "concurrency",
    ] {
        assert!(
            sftp.remove(field).is_some(),
            "writer fixture must contain {field} before omission"
        );
    }
    let source_without_options = toml::to_string(&parsed).expect("移除可选项后仍是 TOML");
    assert!(source_without_options.contains("auth_type = \"agent\""));
    assert!(!source_without_options.contains("password ="));
    assert!(!source_without_options.contains("secret_ref"));
    assert!(!source_without_options.contains("inline_private_key"));
    fs::write(&path, source_without_options).expect("写入字段省略的隔离 fixture");

    let reloaded = ConfigurationStore::initialize(root.path()).expect("当前格式可正常加载");
    assert_eq!(reloaded.recovery_state().mode, ConfigurationMode::ReadWrite);
    let reloaded_repository = HostConfigurationRepository::new(reloaded);
    let host = reloaded_repository
        .load_host(&host_id)
        .await
        .expect("当前 reader 可读取")
        .expect("合成主机存在");
    assert_eq!(host.sftp_options, HostSftpOptions::default());
    assert_eq!(host.authentication_mode, HostAuthenticationMode::Agent);
    assert_eq!(host.note, None);
}

/// An SFTP-only legacy configuration remains usable even when written as enabled=false; explicit saves normalize the configuration fields.
/// @author kongweiguang
#[tokio::test]
async fn sftp_only_legacy_disabled_flag_is_normalized_on_read_and_explicit_save() {
    let root = tempdir().expect("隔离配置根");
    let store = ConfigurationStore::initialize(root.path()).expect("初始化当前配置");
    let repository = HostConfigurationRepository::new(store);
    let service = HostManagementService::new(Arc::new(repository.clone()));
    let host_id = HostId::parse("sftp-legacy-disabled").expect("合成主机 ID 合法");
    let mut draft = serial_draft(host_id.clone(), Vec::new());
    draft.name = "SFTP only host".to_owned();
    draft.protocol = RemoteProtocol::Sftp;
    draft.serial = None;
    draft.endpoint = HostEndpoint {
        host: "sftp.example.invalid".to_owned(),
        port: 22,
        username: "user".to_owned(),
    };
    let created = service
        .save_host(draft.clone(), None)
        .await
        .expect("save SFTP-only host");
    assert!(created.sftp_options.enabled);
    drop(service);
    drop(repository);

    let path = root.path().join("hosts/sftp-legacy-disabled.toml");
    let source = fs::read_to_string(&path).expect("read saved host");
    let mut document: toml::Value = toml::from_str(&source).expect("parse saved host");
    document["ssh_options"]["sftp"]["enabled"] = toml::Value::Boolean(false);
    let legacy_source = toml::to_string(&document).expect("serialize legacy host");
    fs::write(&path, &legacy_source).expect("write legacy configuration flag");

    let reopened = ConfigurationStore::initialize(root.path()).expect("legacy config is readable");
    let repository = HostConfigurationRepository::new(reopened);
    let service = HostManagementService::new(Arc::new(repository.clone()));
    let loaded = repository
        .load_host(&host_id)
        .await
        .expect("load legacy SFTP-only host")
        .expect("host exists");
    assert!(HostSftpOptions::enabled_for(
        loaded.protocol,
        loaded.sftp_options.enabled
    ));
    let on_disk = fs::read_to_string(&path).expect("read source without automatic rewrite");
    assert_eq!(
        toml::from_str::<toml::Value>(&on_disk).expect("valid legacy TOML")["ssh_options"]["sftp"]
            ["enabled"]
            .as_bool(),
        Some(false)
    );

    draft.id = Some(host_id);
    draft.sftp_options.enabled = false;
    let updated = service
        .save_host(draft, Some(loaded.revision))
        .await
        .expect("explicit save normalizes SFTP-only capability");
    assert!(updated.sftp_options.enabled);
    let saved = fs::read_to_string(path).expect("read normalized host");
    assert_eq!(
        toml::from_str::<toml::Value>(&saved).expect("valid normalized TOML")["ssh_options"]["sftp"]["enabled"]
            .as_bool(),
        Some(true)
    );
}

/// Verifies the optional note keeps multiple lines through create, edit, and read-back, and that invalid configuration is rejected while preserving the source file.
///
/// @author kongweiguang
#[tokio::test]
async fn host_note_round_trips_and_invalid_notes_enter_read_only_recovery() {
    let root = tempdir().expect("隔离配置根");
    let store = ConfigurationStore::initialize(root.path()).expect("初始化当前配置");
    let repository = HostConfigurationRepository::new(store);
    let service = HostManagementService::new(Arc::new(repository.clone()));
    let host_id = HostId::parse("host-note").expect("合成主机 ID 合法");
    let mut draft = serial_draft(host_id.clone(), Vec::new());
    draft.protocol = RemoteProtocol::Ssh;
    draft.serial = None;
    draft.endpoint = HostEndpoint {
        host: "example.invalid".to_owned(),
        port: 22,
        username: "user".to_owned(),
    };
    let expected_note = "构建节点\n维护联系人：运维\t值班";
    draft.note = Some(expected_note.to_owned());

    let saved = service
        .save_host(draft.clone(), None)
        .await
        .expect("创建含多行备注的主机");
    assert_eq!(saved.note.as_deref(), Some(expected_note));
    let path = root.path().join("hosts/host-note.toml");
    let raw = fs::read_to_string(&path).expect("读取真实 host TOML");
    let parsed: toml::Value = toml::from_str(&raw).expect("writer 输出有效 TOML");
    assert_eq!(parsed["note"].as_str(), Some(expected_note));
    assert_eq!(
        repository
            .load_host(&host_id)
            .await
            .expect("当前 reader 可读取")
            .expect("主机存在")
            .note
            .as_deref(),
        Some(expected_note)
    );

    let mut blank_note = draft;
    blank_note.name = "renamed host".to_owned();
    blank_note.note = Some(" \n\t ".to_owned());
    let updated = service
        .save_host(blank_note, Some(saved.revision.clone()))
        .await
        .expect("编辑时空白备注归一化");
    assert_eq!(updated.note, None);
    let blank_raw = fs::read_to_string(&path).expect("读取更新后 TOML");
    let blank_parsed: toml::Value = toml::from_str(&blank_raw).expect("更新文档仍是有效 TOML");
    assert!(blank_parsed.get("note").is_none());

    for invalid_note in [
        "中".repeat(kerminal_application::connections::management::HOST_NOTE_MAX_CHARS + 1),
        "非法\0控制字符".to_owned(),
    ] {
        let mut document: toml::Value = toml::from_str(&blank_raw).expect("解析有效 host 源文");
        document
            .as_table_mut()
            .expect("host 文档为根表")
            .insert("note".to_owned(), toml::Value::String(invalid_note));
        let invalid_source = toml::to_string(&document).expect("编码非法备注样本");
        fs::write(&path, &invalid_source).expect("写入隔离非法备注");
        let invalid = ConfigurationStore::initialize(root.path()).expect("恢复态可打开");
        assert_eq!(
            invalid.recovery_state().mode,
            ConfigurationMode::ReadOnlyRecovery
        );
        assert_eq!(
            fs::read_to_string(&path).expect("validator 保留原文"),
            invalid_source
        );
    }
}

/// Lets the test draft use the device path as the domain endpoint projection, while persisting configuration only through the serial value object.
///
/// @author kongweiguang
fn serial_draft(id: HostId, tags: Vec<String>) -> HostDraft {
    HostDraft {
        id: Some(id),
        group_id: None,
        name: "Synthetic serial console".to_owned(),
        note: None,
        protocol: RemoteProtocol::Serial,
        endpoint: HostEndpoint {
            host: "COM8".to_owned(),
            port: 0,
            username: String::new(),
        },
        authentication: None,
        authentication_mode: HostAuthenticationMode::Agent,
        rdp_password: None,
        route: Default::default(),
        serial: Some(SerialSessionTarget {
            device: PathBuf::from("COM8"),
            baud_rate: 57_600,
            data_bits: SerialDataBits::Seven,
            stop_bits: SerialStopBits::Two,
            parity: SerialParity::Even,
            flow_control: SerialFlowControl::Software,
        }),
        tags,
        sort_order: 3,
        connect_timeout_ms: 30_000,
        keepalive_interval_ms: Some(60_000),
        terminal_options: Default::default(),
        sftp_options: Default::default(),
        rdp_display: Default::default(),
    }
}

/// The real host use case rejects the serial reserved tag, and verifies plain labels and typed tables can both be written and read back.
///
/// @author kongweiguang
#[tokio::test]
async fn current_writer_and_reader_keep_serial_data_in_the_typed_table() {
    let root = tempdir().expect("创建隔离配置根");
    let store = ConfigurationStore::initialize(root.path()).expect("初始化隔离配置根");
    let repository = HostConfigurationRepository::new(store.clone());
    let service = HostManagementService::new(Arc::new(repository.clone()));
    let host_id = HostId::parse("serial-writer").expect("合成主机 ID 合法");

    let mut mismatched_endpoint = serial_draft(host_id.clone(), Vec::new());
    mismatched_endpoint.endpoint.host = "COM99".to_owned();
    assert!(
        service.save_host(mismatched_endpoint, None).await.is_err(),
        "串口 endpoint 只能投影 serial.device"
    );

    assert!(
        service
            .save_host(
                serial_draft(host_id.clone(), vec!["serial-baud:9600".to_owned()]),
                None,
            )
            .await
            .is_err()
    );
    let host_path = root.path().join("hosts/serial-writer.toml");
    assert!(!host_path.exists(), "无效 tag 不得留下部分 host 文件");

    let saved = service
        .save_host(
            serial_draft(
                host_id.clone(),
                vec![
                    "lab".to_owned(),
                    "favorite".to_owned(),
                    "FAVORITE".to_owned(),
                ],
            ),
            None,
        )
        .await
        .expect("保存当前 schema-v3 串口主机");
    assert_eq!(saved.protocol, RemoteProtocol::Serial);
    assert_eq!(saved.endpoint.host, "COM8");
    assert_eq!(saved.endpoint.port, 0);
    assert!(saved.endpoint.username.is_empty());
    assert_eq!(
        saved.serial.as_ref().map(|serial| serial.baud_rate),
        Some(57_600)
    );

    let source = fs::read_to_string(&host_path).expect("读取刚写出的 host 文件");
    let parsed: toml::Value = toml::from_str(&source).expect("writer 输出有效 TOML");
    assert_eq!(
        parsed
            .get("schema_version")
            .and_then(toml::Value::as_integer),
        Some(3)
    );
    assert!(parsed.get("host").is_none());
    assert!(parsed.get("port").is_none());
    assert!(parsed.get("username").is_none());
    assert_eq!(
        parsed
            .get("tags")
            .and_then(toml::Value::as_array)
            .expect("普通用户标签存在")
            .iter()
            .filter_map(toml::Value::as_str)
            .collect::<Vec<_>>(),
        ["lab", "favorite", "FAVORITE"]
    );
    let readback = repository
        .load_host(&host_id)
        .await
        .expect("通过当前 reader 读取")
        .expect("host 文件存在");
    assert_eq!(readback.serial, saved.serial);
    assert_eq!(readback.tags, ["lab", "favorite", "FAVORITE"]);
}

/// The current reader accepts the dedicated serial table and projects the device value onto the existing domain endpoint.
///
/// @author kongweiguang
#[tokio::test]
async fn current_serial_fixture_reads_without_endpoint_duplication() {
    let root = tempdir().expect("创建隔离配置根");
    fs::create_dir_all(root.path().join("hosts")).expect("创建 hosts 目录");
    let path = root.path().join("hosts/serial-current.toml");
    fs::write(&path, CURRENT_SERIAL_HOST).expect("写入当前 schema-v3 fixture");
    let store = ConfigurationStore::initialize(root.path()).expect("初始化当前配置");
    assert_eq!(store.recovery_state().mode, ConfigurationMode::ReadWrite);

    let repository = HostConfigurationRepository::new(store);
    let host = repository
        .load_host(&HostId::parse("serial-current").expect("主机 ID 合法"))
        .await
        .expect("当前 serial fixture 可读取")
        .expect("host 存在");

    assert_eq!(host.endpoint.host, "COM7");
    assert_eq!(host.endpoint.port, 0);
    assert!(host.endpoint.username.is_empty());
    assert_eq!(
        host.serial.as_ref().map(|serial| serial.device.clone()),
        Some(PathBuf::from("COM7"))
    );
    assert_eq!(host.tags, ["lab"]);
}

/// A non-empty directory containing schema-v2 hosts without a current marker must enter the protected recovery state without overwriting the original bytes.
///
/// @author kongweiguang
#[tokio::test]
async fn legacy_serial_migration_applies_and_current_reader_reads_back() {
    let root = tempdir().expect("创建隔离配置根");
    fs::create_dir_all(root.path().join("hosts")).expect("创建 hosts 目录");
    let path = root.path().join("hosts/serial-legacy.toml");
    fs::write(&path, LEGACY_SERIAL_HOST).expect("写入冻结的 schema-v2 迁移 fixture");

    let repo = FileDataMigrationRepository::new(root.path().to_path_buf());
    let inspection = repo.inspect().expect("预检旧格式目录");
    assert!(inspection.requires_recovery());
    assert!(repo.migrate().is_err(), "非空旧目录不得自动改写");
    assert_eq!(
        fs::read_to_string(&path).expect("读取未改动原文"),
        LEGACY_SERIAL_HOST
    );
}

/// schema-v2 input is rejected read-only during normal startup; the original bytes are left for the explicit migration entry to handle.
///
/// @author kongweiguang
#[tokio::test]
async fn current_reader_rejects_legacy_serial_without_rewriting_it() {
    let root = tempdir().expect("创建隔离配置根");
    fs::create_dir_all(root.path().join("hosts")).expect("创建 hosts 目录");
    let path = root.path().join("hosts/serial-legacy.toml");
    fs::write(&path, LEGACY_SERIAL_HOST).expect("写入旧格式输入");
    let original = fs::read(&path).expect("读取旧格式原字节");

    let store = ConfigurationStore::initialize(root.path()).expect("损坏配置以恢复态打开");

    assert_eq!(
        store.recovery_state().mode,
        ConfigurationMode::ReadOnlyRecovery
    );
    assert_eq!(fs::read(&path).expect("再次读取 host 原字节"), original);
    let repository = HostConfigurationRepository::new(store);
    assert!(
        repository.list_hosts().await.is_err(),
        "当前 host reader 必须拒绝 schema-v2 和旧串口 tags"
    );
    assert_eq!(fs::read(&path).expect("拒绝后 host 仍保持原字节"), original);
}

/// The current schema rejects short aliases and missing serial fields; both the validator and reader preserve the original document.
///
/// @author kongweiguang
#[tokio::test]
async fn current_reader_rejects_serial_aliases_and_missing_fields() {
    let cases = [
        (
            "alias",
            CURRENT_SERIAL_HOST.replace("parity = \"none\"", "parity = \"N\""),
        ),
        (
            "missing",
            CURRENT_SERIAL_HOST.replace("flow_control = \"none\"", ""),
        ),
        (
            "reserved_tag",
            CURRENT_SERIAL_HOST.replace("tags = [\"lab\"]", "tags = [\"serial-parity:E\"]"),
        ),
        (
            "duplicate_endpoint",
            CURRENT_SERIAL_HOST.replace(
                "protocol = \"serial\"",
                "protocol = \"serial\"\nhost = \"COM7\"",
            ),
        ),
    ];

    for (name, source) in cases {
        let root = tempdir().expect("创建隔离配置根");
        fs::create_dir_all(root.path().join("hosts")).expect("创建 hosts 目录");
        let path = root.path().join("hosts/serial-current.toml");
        fs::write(&path, &source).expect("写入非法当前格式 host");

        let store = ConfigurationStore::initialize(root.path()).expect("损坏配置以恢复态打开");
        assert_eq!(
            store.recovery_state().mode,
            ConfigurationMode::ReadOnlyRecovery,
            "{name} current serial must block configuration writes"
        );
        let repository = HostConfigurationRepository::new(store);
        assert!(
            repository
                .load_host(&HostId::parse("serial-current").expect("主机 ID 合法"))
                .await
                .is_err(),
            "{name} current serial must fail closed"
        );
        assert_eq!(fs::read(&path).expect("读取原始文档"), source.as_bytes());
    }
}

/// A current non-serial host must not carry a serial table; the network endpoint neither overrides nor ignores this conflicting field.
///
/// @author kongweiguang
#[tokio::test]
async fn current_nonserial_host_rejects_serial_table() {
    let root = tempdir().expect("创建隔离配置根");
    fs::create_dir_all(root.path().join("hosts")).expect("创建 hosts 目录");
    let path = root.path().join("hosts/ssh-invalid.toml");
    let source = concat!(
        "schema_version = 3\nprotocol = \"ssh\"\nid = \"ssh-invalid\"\n",
        "name = \"Invalid SSH\"\nhost = \"example.test\"\nport = 22\n",
        "username = \"user\"\nauth_type = \"agent\"\ntags = []\n",
        "sort_order = 0\ncreated_at = \"1\"\nupdated_at = \"1\"\n",
        "[serial]\ndevice = \"COM7\"\nbaud_rate = 9600\n",
        "data_bits = 8\nstop_bits = 1\nparity = \"none\"\nflow_control = \"none\"\n",
    );
    fs::write(&path, source).expect("写入非法非串口格式 host");

    let store = ConfigurationStore::initialize(root.path()).expect("损坏配置以恢复态打开");
    assert_eq!(
        store.recovery_state().mode,
        ConfigurationMode::ReadOnlyRecovery
    );
    let repository = HostConfigurationRepository::new(store);
    assert!(
        repository
            .load_host(&HostId::parse("ssh-invalid").expect("主机 ID 合法"))
            .await
            .is_err()
    );
    assert_eq!(fs::read(&path).expect("读取原始文档"), source.as_bytes());
}

/// Explicit no-auth hosts and no-auth jump hosts round-trip through real file IO, writing only auth_type = "none" without producing credential references.
/// @author kongweiguang
#[tokio::test]
async fn no_auth_host_and_jump_round_trip_without_credential_references() {
    let root = tempdir().expect("isolated root");
    let store = ConfigurationStore::initialize(root.path()).expect("store");
    let repository = HostConfigurationRepository::new(store);
    let service = HostManagementService::new(Arc::new(repository.clone()));
    let host_id = HostId::parse("no-auth-host").expect("valid id");
    let mut draft = serial_draft(host_id.clone(), Vec::new());
    draft.protocol = RemoteProtocol::Ssh;
    draft.serial = None;
    draft.name = "No auth host".to_owned();
    draft.endpoint = HostEndpoint {
        host: "files.example.invalid".to_owned(),
        port: 22,
        username: "anonymous".to_owned(),
    };
    draft.authentication = Some(SshAuthentication::NoAuth);
    draft.authentication_mode = HostAuthenticationMode::NoAuth;
    draft.route.jump_hosts = vec![ManagedJumpHost {
        name: "no-auth-jump".to_owned(),
        endpoint: HostEndpoint {
            host: "jump.example.invalid".to_owned(),
            port: 22,
            username: "bootstrap".to_owned(),
        },
        authentication: Some(SshAuthentication::NoAuth),
        authentication_mode: HostAuthenticationMode::NoAuth,
    }];

    let saved = service
        .save_host(draft, None)
        .await
        .expect("save no-auth host");
    assert_eq!(saved.authentication_mode, HostAuthenticationMode::NoAuth);
    assert_eq!(saved.authentication, Some(SshAuthentication::NoAuth));
    assert_eq!(
        saved.route.jump_hosts[0].authentication,
        Some(SshAuthentication::NoAuth)
    );
    let path = root.path().join("hosts/no-auth-host.toml");
    let source = fs::read_to_string(&path).expect("read saved host");
    assert_eq!(
        source.matches("auth_type = \"none\"").count(),
        2,
        "{source}"
    );
    for forbidden in ["credential_ref", "secret_ref", "key_passphrase_ref"] {
        assert!(
            !source.contains(forbidden),
            "no-auth host must not write {forbidden}"
        );
    }
    let reloaded = repository
        .load_host(&host_id)
        .await
        .expect("reload no-auth host")
        .expect("host exists");
    assert_eq!(reloaded.authentication_mode, HostAuthenticationMode::NoAuth);
    assert_eq!(reloaded.authentication, Some(SshAuthentication::NoAuth));
    assert_eq!(reloaded.route.jump_hosts.len(), 1);
    assert_eq!(
        reloaded.route.jump_hosts[0].authentication,
        Some(SshAuthentication::NoAuth)
    );
}

/// No-auth mixed with references, used for non-SSH/SFTP protocols, or carrying an unknown auth_type must not enter normal reading.
/// @author kongweiguang
#[tokio::test]
async fn invalid_no_auth_and_auth_type_values_are_rejected_without_rewrite() {
    let cases = [
        (
            "ssh",
            22,
            "auth_type = \"none\"\nsecret_ref = \"credential:kerminal:ssh:invalid-none:target:password:v1\"\n",
        ),
        (
            "ssh",
            22,
            "auth_type = \"none\"\ncredential_ref = \"/tmp/key\"\n",
        ),
        (
            "ssh",
            22,
            "auth_type = \"none\"\nkey_passphrase_ref = \"credential:kerminal:ssh:invalid-none:target:key-passphrase:v1\"\n",
        ),
        ("rdp", 3389, "auth_type = \"none\"\n"),
        ("telnet", 23, "auth_type = \"none\"\n"),
        ("ssh", 22, "auth_type = \"bogus\"\n"),
    ];
    for (protocol, port, auth_fields) in cases {
        let root = tempdir().expect("isolated root");
        fs::create_dir_all(root.path().join("hosts")).expect("hosts dir");
        let path = root.path().join("hosts/invalid-none.toml");
        let source = format!(
            "schema_version = 3\nprotocol = \"{protocol}\"\nid = \"invalid-none\"\nname = \"Invalid\"\nhost = \"example.invalid\"\nport = {port}\nusername = \"user\"\n{auth_fields}sort_order = 0\ncreated_at = \"1\"\nupdated_at = \"1\"\n"
        );
        fs::write(&path, &source).expect("write invalid host");
        let store = ConfigurationStore::initialize(root.path()).expect("initialize recovery store");
        assert_eq!(
            store.recovery_state().mode,
            ConfigurationMode::ReadOnlyRecovery,
            "{protocol} case must be rejected"
        );
        let repository = HostConfigurationRepository::new(store);
        assert!(
            repository
                .load_host(&HostId::parse("invalid-none").expect("id"))
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&path).expect("read unchanged"), source);
    }
}

/// Declared private key paths of hosts and jump hosts must be non-blank and free of control characters, otherwise startup validation enters recovery without rewriting.
/// @author kongweiguang
#[tokio::test]
async fn invalid_private_key_paths_are_rejected_without_rewrite() {
    let host_cases = [
        (
            "auth_type = \"key\"\ncredential_ref = \"   \"\n",
            "host blank path",
        ),
        (
            "auth_type = \"key\"\ncredential_ref = \"/tmp/\\u0001key\"\n",
            "host control character path",
        ),
    ];
    for (auth_fields, reason) in host_cases {
        let root = tempdir().expect("isolated root");
        fs::create_dir_all(root.path().join("hosts")).expect("hosts dir");
        let path = root.path().join("hosts/invalid-key-path.toml");
        let source = format!(
            "schema_version = 3\nprotocol = \"ssh\"\nid = \"invalid-key-path\"\nname = \"Invalid Key Path\"\nhost = \"example.invalid\"\nport = 22\nusername = \"user\"\n{auth_fields}sort_order = 0\ncreated_at = \"1\"\nupdated_at = \"1\"\n"
        );
        fs::write(&path, &source).expect("write invalid host");
        let store = ConfigurationStore::initialize(root.path()).expect("initialize recovery store");
        assert_eq!(
            store.recovery_state().mode,
            ConfigurationMode::ReadOnlyRecovery,
            "{reason}"
        );
        let repository = HostConfigurationRepository::new(store);
        assert!(
            repository
                .load_host(&HostId::parse("invalid-key-path").expect("id"))
                .await
                .is_err(),
            "{reason}"
        );
        assert_eq!(fs::read_to_string(&path).expect("read unchanged"), source);
    }

    let jump_cases = [
        (
            "auth_type = \"key\"\ncredential_ref = \"   \"\n",
            "jump blank path",
        ),
        (
            "auth_type = \"key\"\ncredential_ref = \"/tmp/\\u0001key\"\n",
            "jump control character path",
        ),
    ];
    for (jump_auth, reason) in jump_cases {
        let root = tempdir().expect("isolated root");
        fs::create_dir_all(root.path().join("hosts")).expect("hosts dir");
        let path = root.path().join("hosts/invalid-jump-key-path.toml");
        let source = format!(
            "schema_version = 3\nprotocol = \"ssh\"\nid = \"invalid-jump-key-path\"\nname = \"Invalid Jump\"\nhost = \"target.invalid\"\nport = 22\nusername = \"user\"\nauth_type = \"agent\"\nsort_order = 0\ncreated_at = \"1\"\nupdated_at = \"1\"\n[ssh_options]\n[[ssh_options.jump_hosts]]\nname = \"relay\"\nhost = \"jump.invalid\"\nport = 22\nusername = \"bounce\"\n{jump_auth}"
        );
        fs::write(&path, &source).expect("write invalid jump host");
        let store = ConfigurationStore::initialize(root.path()).expect("initialize recovery store");
        assert_eq!(
            store.recovery_state().mode,
            ConfigurationMode::ReadOnlyRecovery,
            "{reason}"
        );
        let repository = HostConfigurationRepository::new(store);
        assert!(
            repository
                .load_host(&HostId::parse("invalid-jump-key-path").expect("id"))
                .await
                .is_err(),
            "{reason}"
        );
        assert_eq!(fs::read_to_string(&path).expect("read unchanged"), source);
    }
}

/// Private key authentication without a configured path or credential material can still be read, edited, and saved normally; it must not be misjudged as corrupted configuration.
#[tokio::test]
async fn key_host_without_private_key_material_remains_editable() {
    let root = tempdir().expect("isolated root");
    let store = ConfigurationStore::initialize(root.path()).expect("store");
    let repository = HostConfigurationRepository::new(store);
    let service = HostManagementService::new(Arc::new(repository.clone()));
    let id = HostId::parse("empty-key-material").expect("valid id");
    let mut draft = serial_draft(id.clone(), Vec::new());
    draft.protocol = RemoteProtocol::Ssh;
    draft.serial = None;
    draft.name = "Empty Key Material".to_owned();
    draft.endpoint = HostEndpoint {
        host: "key.example.invalid".to_owned(),
        port: 22,
        username: "user".to_owned(),
    };
    draft.authentication = Some(SshAuthentication::PrivateKey {
        path: None,
        secret: None,
        passphrase: None,
    });
    draft.authentication_mode = HostAuthenticationMode::PrivateKey;
    let saved = service
        .save_host(draft.clone(), None)
        .await
        .expect("save empty key material host");
    assert_eq!(
        saved.authentication_mode,
        HostAuthenticationMode::PrivateKey
    );
    assert_eq!(
        saved.authentication,
        Some(SshAuthentication::PrivateKey {
            path: None,
            secret: None,
            passphrase: None,
        })
    );
    let path = root.path().join("hosts/empty-key-material.toml");
    let source = fs::read_to_string(&path).expect("read saved host");
    assert!(source.contains("auth_type = \"key\""));
    for absent in ["credential_ref", "secret_ref", "key_passphrase_ref"] {
        assert!(!source.contains(absent), "{absent} must stay absent");
    }
    let loaded = repository
        .load_host(&id)
        .await
        .expect("reload empty key host")
        .expect("host exists");
    assert_eq!(
        loaded.authentication,
        Some(SshAuthentication::PrivateKey {
            path: None,
            secret: None,
            passphrase: None,
        })
    );
    draft.name = "Edited Empty Key Material".to_owned();
    let edited = service
        .save_host(draft, Some(loaded.revision))
        .await
        .expect("edit empty key material host");
    assert_eq!(edited.name, "Edited Empty Key Material");
    assert_eq!(
        edited.authentication,
        Some(SshAuthentication::PrivateKey {
            path: None,
            secret: None,
            passphrase: None,
        })
    );
}

/// Jump host authentication field combinations share the target rules: illegal combinations are rejected during startup validation and never enter normal decoding.
/// @author kongweiguang
#[tokio::test]
async fn invalid_jump_authentication_fields_are_rejected_without_rewrite() {
    let cases = [
        (
            "auth_type = \"none\"\nsecret_ref = \"credential:kerminal:jump-host:invalid-jump:jump-0:password:v1\"\n",
            "no-auth jump must reject secret_ref",
        ),
        (
            "auth_type = \"agent\"\ncredential_ref = \"/tmp/key\"\n",
            "agent jump must reject private key path",
        ),
        (
            "auth_type = \"password\"\ncredential_ref = \"/tmp/key\"\n",
            "password jump must reject private key path",
        ),
        (
            "auth_type = \"password\"\nkey_passphrase_ref = \"credential:kerminal:jump-host:invalid-jump:jump-0:key-passphrase:v1\"\n",
            "password jump must reject passphrase ref",
        ),
        (
            "auth_type = \"bogus\"\n",
            "jump authentication token must be allowlisted",
        ),
    ];
    for (jump_auth, reason) in cases {
        let root = tempdir().expect("isolated root");
        fs::create_dir_all(root.path().join("hosts")).expect("hosts dir");
        let path = root.path().join("hosts/invalid-jump.toml");
        let source = format!(
            "schema_version = 3\nprotocol = \"ssh\"\nid = \"invalid-jump\"\nname = \"Invalid Jump\"\nhost = \"target.invalid\"\nport = 22\nusername = \"user\"\nauth_type = \"agent\"\nsort_order = 0\ncreated_at = \"1\"\nupdated_at = \"1\"\n[ssh_options]\n[[ssh_options.jump_hosts]]\nname = \"relay\"\nhost = \"jump.invalid\"\nport = 22\nusername = \"bounce\"\n{jump_auth}"
        );
        fs::write(&path, &source).expect("write invalid jump host");
        let store = ConfigurationStore::initialize(root.path()).expect("initialize recovery store");
        assert_eq!(
            store.recovery_state().mode,
            ConfigurationMode::ReadOnlyRecovery,
            "{reason}"
        );
        let repository = HostConfigurationRepository::new(store);
        assert!(
            repository
                .load_host(&HostId::parse("invalid-jump").expect("id"))
                .await
                .is_err(),
            "{reason}"
        );
        assert_eq!(fs::read_to_string(&path).expect("read unchanged"), source);
    }
}
