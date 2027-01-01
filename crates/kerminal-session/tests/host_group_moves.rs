//! Real file, revision, and encrypted environment contracts when remote and local hosts only move groups.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, fs, sync::Arc};

use kerminal_core::model::{
    connections::{HostEndpoint, RemoteProtocol},
    identity::HostId,
    preferences::ConfigRevision,
};
use kerminal_core::{
    connections::{
        CredentialResolver,
        credentials::{CredentialService, CredentialVaultRepository, SecretValue},
        management::{
            CredentialCleanupStatus, HostAuthenticationMode, HostCredentialChange,
            HostCredentialSlot, HostDraft, HostGroupDraft, HostManagementRepository,
            HostManagementService, LocalHostDraft, RecoverableLocalHostSaveOutcome,
        },
    },
    error::{AppError, PublicErrorCode},
};
use kerminal_session::connections::management::HostConfigurationRepository;
use kerminal_storage::{configuration::ConfigurationStore, vault::VaultStore};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

/// Assembles the isolated directory with the shared real repository; reads before and after the move go through the same application service.
///
/// @author kongweiguang
fn fixture() -> (TempDir, HostConfigurationRepository, HostManagementService) {
    let root = tempfile::tempdir().expect("创建隔离配置根");
    let store = ConfigurationStore::initialize(root.path()).expect("初始化当前配置");
    let repository = HostConfigurationRepository::new(store);
    let service = HostManagementService::new(Arc::new(repository.clone()));
    (root, repository, service)
}

/// Creates a real group and returns the latest whole-file revision for subsequent CAS operations.
///
/// @author kongweiguang
async fn create_group(
    service: &HostManagementService,
    id: &str,
    expected_revision: Option<ConfigRevision>,
) -> ConfigRevision {
    service
        .save_group(
            HostGroupDraft {
                id: Some(id.to_owned()),
                name: id.to_owned(),
                sort_order: 0,
            },
            expected_revision,
        )
        .await
        .expect("保存真实分组")
        .revision
        .expect("分组文件 revision")
}

/// Creates a complete remote host through the current production writer; the test only appends extensions and decorations to an already valid document.
///
/// @author kongweiguang
fn remote_draft(id: HostId, group_id: &str) -> HostDraft {
    HostDraft {
        id: Some(id),
        group_id: Some(group_id.to_owned()),
        name: "构建节点".to_owned(),
        note: None,
        protocol: RemoteProtocol::Ssh,
        endpoint: HostEndpoint {
            host: "example.invalid".to_owned(),
            port: 2222,
            username: "deploy".to_owned(),
        },
        authentication: None,
        authentication_mode: HostAuthenticationMode::Agent,
        rdp_password: None,
        route: Default::default(),
        serial: None,
        tags: vec!["release".to_owned()],
        sort_order: 17,
        connect_timeout_ms: 45_000,
        keepalive_interval_ms: Some(60_000),
        terminal_options: Default::default(),
        sftp_options: Default::default(),
        rdp_display: Default::default(),
    }
}

/// Asserts a move conflict never modifies the host's original bytes, and a missing target must not leave dangling references.
///
/// @author kongweiguang
fn assert_conflict(result: Result<(), AppError>, path: &std::path::Path, before: &[u8]) {
    assert_eq!(
        result.expect_err("移动必须冲突").public_code(),
        PublicErrorCode::Conflict
    );
    if path.exists() {
        assert_eq!(fs::read(path).expect("读取冲突后的原文"), before);
    }
}

/// A remote move only changes group_id, updated_at, and revision; comments, extensions, and connection configuration are preserved verbatim.
///
/// @author kongweiguang
#[tokio::test]
async fn remote_move_preserves_complete_document_except_group_and_timestamp() {
    let (root, repository, service) = fixture();
    let groups = create_group(&service, "source", None).await;
    create_group(&service, "target", Some(groups)).await;
    let host_id = HostId::parse("remote-move").expect("主机 ID");
    let path = root.path().join("hosts/remote-move.toml");
    service
        .save_host(remote_draft(host_id.clone(), "source"), None)
        .await
        .expect("保存完整远端主机");
    let source = fs::read_to_string(&path)
        .expect("读取生产主机")
        .replace("group_id = \"source\"", "group_id = \"source\" # 分组注释")
        + "\ncustom_extension = { enabled = true, values = [\"a\", \"b\"] }\n\n[third_party]\nowner = \"plugin\"\n";
    let source = source
        .lines()
        .map(|line| {
            if line.starts_with("updated_at = ") {
                format!("{line} # 时间注释")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(&path, &source).expect("附加扩展与注释");
    let before = repository
        .load_host(&host_id)
        .await
        .expect("读取远端主机")
        .expect("远端主机存在");
    service
        .move_host_to_group(
            host_id.clone(),
            Some("target".to_owned()),
            before.revision.clone(),
        )
        .await
        .expect("移动远端主机");
    let after = repository
        .load_host(&host_id)
        .await
        .expect("移动后读回")
        .expect("远端主机仍存在");
    let mut expected = before.clone();
    expected.group_id = Some("target".to_owned());
    expected.updated_at = after.updated_at.clone();
    expected.revision = after.revision.clone();
    assert_eq!(after, expected);
    assert_ne!(after.revision, before.revision);

    let moved = fs::read_to_string(&path).expect("读取移动后的原文");
    assert!(moved.contains("group_id = \"target\" # 分组注释"));
    assert!(moved.contains("# 时间注释"));
    let expected_moved = source.replace("group_id = \"source\"", "group_id = \"target\"");
    let expected_source = expected_moved
        .lines()
        .filter(|line| !line.starts_with("updated_at = "))
        .collect::<Vec<_>>();
    let actual_source = moved
        .lines()
        .filter(|line| !line.starts_with("updated_at = "))
        .collect::<Vec<_>>();
    assert_eq!(actual_source, expected_source);
}

/// Repeated moves of a local host with an encrypted environment neither read the environment nor rotate references; vault and host stay unchanged apart from the two scalars.
///
/// @author kongweiguang
#[tokio::test]
async fn local_move_preserves_encrypted_environment_across_group_and_ungrouped() {
    let root = tempfile::tempdir().expect("创建隔离配置根");
    let configuration = ConfigurationStore::initialize(root.path()).expect("初始化配置");
    let vault = Arc::new(VaultStore::open(configuration.storage_coordinator()));
    let credentials = CredentialService::new(vault.clone() as Arc<dyn CredentialVaultRepository>);
    let repository: Arc<dyn HostManagementRepository> =
        Arc::new(HostConfigurationRepository::new(configuration));
    let service = HostManagementService::with_credentials(repository, credentials)
        .with_local_environment_resolver(vault as Arc<dyn CredentialResolver>);
    let groups = create_group(&service, "local-source", None).await;
    create_group(&service, "local-target", Some(groups)).await;
    let id = HostId::parse("local-move").expect("本地主机 ID");
    let mut environment = BTreeMap::new();
    environment.insert("PASSWORD".to_owned(), "never-write-this-secret".to_owned());
    environment.insert("PROJECT".to_owned(), "unchanged-project".to_owned());
    let outcome = service
        .save_local_host_recoverable(
            LocalHostDraft {
                id: Some(id.clone()),
                group_id: Some("local-source".to_owned()),
                name: "本地构建".to_owned(),
                shell: "shell-test".to_owned(),
                args: vec!["--login".to_owned()],
                cwd: Some("test-directory".to_owned()),
                env: environment.clone(),
                sort_order: 12,
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect("保存本地主机");
    let before = match outcome {
        RecoverableLocalHostSaveOutcome::Saved {
            host,
            credential_cleanup: CredentialCleanupStatus::Complete,
        } => host,
        _ => panic!("本地主机未确认保存"),
    };
    let path = root.path().join("hosts/local-move.toml");
    let vault_before = fs::read(root.path().join("secrets/vault.toml")).expect("冻结 vault");

    service
        .move_host_to_group(
            id.clone(),
            Some("local-target".to_owned()),
            before.revision.clone(),
        )
        .await
        .expect("移动到另一分组");
    let grouped = service
        .load_local_host(&id)
        .await
        .expect("读回已分组本地主机")
        .expect("本地主机存在");
    assert_eq!(grouped.group_id.as_deref(), Some("local-target"));
    assert_eq!(grouped.environment_ref, before.environment_ref);
    assert_eq!(
        service
            .read_local_environment(&grouped, &CancellationToken::new())
            .await
            .expect("移动后环境仍可解密"),
        environment
    );

    service
        .move_host_to_group(id.clone(), None, grouped.revision.clone())
        .await
        .expect("移动到未分组");
    let ungrouped = service
        .load_local_host(&id)
        .await
        .expect("读回未分组本地主机")
        .expect("本地主机仍存在");
    assert_eq!(ungrouped.group_id, None);
    assert_eq!(ungrouped.environment_ref, before.environment_ref);
    assert_eq!(
        service
            .read_local_environment(&ungrouped, &CancellationToken::new())
            .await
            .expect("未分组环境仍可解密"),
        environment
    );
    assert_eq!(
        fs::read(root.path().join("secrets/vault.toml")).expect("重读 vault"),
        vault_before
    );
    let raw = fs::read_to_string(path).expect("读取本地主机原文");
    assert!(!raw.contains("never-write-this-secret"));
    assert!(!raw.contains("PASSWORD"));
    assert!(!raw.contains("unchanged-project"));
}

/// Stale revisions, missing hosts, and target-group deletion discovered inside the write lock all return conflicts without producing configuration writes.
///
/// @author kongweiguang
#[tokio::test]
async fn stale_missing_and_deleted_destination_never_write_host_documents() {
    let (root, repository, service) = fixture();
    let groups = create_group(&service, "source", None).await;
    create_group(&service, "target", Some(groups)).await;
    let id = HostId::parse("conflict-move").expect("主机 ID");
    let path = root.path().join("hosts/conflict-move.toml");
    service
        .save_host(remote_draft(id.clone(), "source"), None)
        .await
        .expect("保存冲突测试主机");
    let host = repository
        .load_host(&id)
        .await
        .expect("读取主机")
        .expect("主机存在");
    let original = fs::read(&path).expect("冻结原文字节");
    let stale = ConfigRevision::from_sha256("stale-revision".to_owned());
    assert_conflict(
        service
            .move_host_to_group(id.clone(), Some("target".to_owned()), stale)
            .await,
        &path,
        &original,
    );

    let missing_id = HostId::parse("missing-move").expect("缺失主机 ID");
    let missing_path = root.path().join("hosts/missing-move.toml");
    assert_conflict(
        service
            .move_host_to_group(missing_id, Some("target".to_owned()), host.revision.clone())
            .await,
        &missing_path,
        &original,
    );
    assert!(!missing_path.exists());

    let groups_path = root.path().join("hosts/groups.toml");
    let groups_source = fs::read_to_string(&groups_path).expect("读取分组原文");
    let target_start = groups_source
        .find("[[groups]]\nid = \"target\"")
        .expect("目标组条目存在");
    fs::write(&groups_path, &groups_source[..target_start]).expect("模拟目标组被删除");
    assert_conflict(
        service
            .move_host_to_group(id, Some("target".to_owned()), host.revision)
            .await,
        &path,
        &original,
    );
}

/// Cascading group deletion must remove the group's remote and local hosts and clean up their exclusive vault credentials, while fully preserving other hosts and their credentials.
///
/// @author kongweiguang
#[tokio::test]
async fn delete_group_and_hosts_removes_members_and_cleans_unreferenced_vault_credentials() {
    let root = tempfile::tempdir().expect("创建隔离配置根");
    let configuration = ConfigurationStore::initialize(root.path()).expect("初始化配置");
    let vault = Arc::new(VaultStore::open(configuration.storage_coordinator()));
    let credentials = CredentialService::new(vault.clone() as Arc<dyn CredentialVaultRepository>);
    let repository: Arc<dyn HostManagementRepository> =
        Arc::new(HostConfigurationRepository::new(configuration));
    let service = HostManagementService::with_credentials(repository, credentials)
        .with_local_environment_resolver(vault.clone() as Arc<dyn CredentialResolver>);

    let rev = create_group(&service, "disposable", None).await;
    let rev = create_group(&service, "keep", Some(rev)).await;

    let mut doomed_remote = remote_draft(
        HostId::parse("doomed-remote").expect("主机 ID"),
        "disposable",
    );
    doomed_remote.authentication_mode = HostAuthenticationMode::Password;
    let saved_doomed_remote = service
        .save_host_with_credentials(
            doomed_remote,
            None,
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::TargetPassword,
                secret: SecretValue::new("doomed-secret-password".to_owned()),
            }],
            CancellationToken::new(),
        )
        .await
        .expect("保存待删除远端主机");
    let doomed_remote_ref = match &saved_doomed_remote.host.authentication {
        Some(kerminal_core::model::connections::SshAuthentication::Password { secret }) => {
            secret.clone()
        }
        other => panic!("应保存密码引用: {other:?}"),
    };

    let mut doomed_env = BTreeMap::new();
    doomed_env.insert("API_TOKEN".to_owned(), "doomed-local-token".to_owned());
    let doomed_local_id = HostId::parse("doomed-local").expect("本地主机 ID");
    let doomed_local_outcome = service
        .save_local_host_recoverable(
            LocalHostDraft {
                id: Some(doomed_local_id.clone()),
                group_id: Some("disposable".to_owned()),
                name: "待删除本地主机".to_owned(),
                shell: "shell-test".to_owned(),
                args: Vec::new(),
                cwd: None,
                env: doomed_env,
                sort_order: 0,
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect("保存待删除本地主机");
    let doomed_local_ref = match doomed_local_outcome {
        RecoverableLocalHostSaveOutcome::Saved { host, .. } => {
            host.environment_ref.expect("本地环境引用")
        }
        _ => panic!("本地主机应确认保存"),
    };

    let mut kept_remote = remote_draft(HostId::parse("kept-remote").expect("主机 ID"), "keep");
    kept_remote.authentication_mode = HostAuthenticationMode::Password;
    let saved_kept_remote = service
        .save_host_with_credentials(
            kept_remote,
            None,
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::TargetPassword,
                secret: SecretValue::new("kept-secret-password".to_owned()),
            }],
            CancellationToken::new(),
        )
        .await
        .expect("保存保留远端主机");
    let kept_remote_ref = match &saved_kept_remote.host.authentication {
        Some(kerminal_core::model::connections::SshAuthentication::Password { secret }) => {
            secret.clone()
        }
        other => panic!("应保存保留主机密码引用: {other:?}"),
    };

    let receipt = service
        .delete_group_and_hosts("disposable".to_owned(), rev)
        .await
        .expect("级联删除分组应成功");

    assert_eq!(receipt.deleted_hosts, 2);
    assert_eq!(
        receipt.credential_cleanup,
        CredentialCleanupStatus::Complete
    );
    assert_eq!(receipt.groups.groups.len(), 1);
    assert_eq!(receipt.groups.groups[0].id, "keep");
    assert!(!root.path().join("hosts/doomed-remote.toml").exists());
    assert!(!root.path().join("hosts/doomed-local.toml").exists());
    assert!(root.path().join("hosts/kept-remote.toml").exists());

    let catalog = service.list_catalog().await.expect("读回剩余目录");
    assert_eq!(catalog.hosts.len(), 1);
    assert_eq!(catalog.hosts[0].id.as_str(), "kept-remote");
    assert!(catalog.local_hosts.is_empty());

    assert!(
        vault
            .resolve(&doomed_remote_ref, &CancellationToken::new())
            .await
            .is_err(),
        "已删除远端主机的独占凭据应从 vault 清理"
    );
    assert!(
        vault
            .resolve(&doomed_local_ref, &CancellationToken::new())
            .await
            .is_err(),
        "已删除本地主机的独占环境凭据应从 vault 清理"
    );
    assert!(
        vault
            .resolve(&kept_remote_ref, &CancellationToken::new())
            .await
            .is_ok(),
        "保留主机的凭据必须保持可用"
    );
}
