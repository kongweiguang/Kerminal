//! Full contract regression of local hosts across shared configuration, groups, and the vault.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, fs, process::Command, sync::Arc, time::Duration};

use async_trait::async_trait;
use kerminal_application::connections::{
    CredentialResolver,
    credentials::{
        CredentialService, CredentialVaultRepository, CredentialVaultSaveMetadata,
        SaveCredentialRequest, SecretValue,
    },
    management::{
        CredentialCleanupStatus, HostGroupDraft, HostManagementRepository, HostManagementService,
        LocalHostDraft, LocalHostSaveRecoveryToken, ManagedLocalHost,
        RecoverableLocalHostSaveOutcome,
    },
};
use kerminal_domain::{
    connections::{
        CredentialRef,
        credentials::{CredentialKind, CredentialMaterial, CredentialReference, CredentialScope},
    },
    identity::HostId,
};
use kerminal_session::connections::management::HostConfigurationRepository;
use kerminal_storage::{configuration::ConfigurationStore, vault::VaultStore};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

/// Each test uses its own data root and reuses the same coordinator, avoiding user configuration or bypassing the write lock.
///
/// @author kongweiguang
fn fixture() -> (TempDir, HostManagementService, HostManagementService) {
    let root = tempfile::tempdir().expect("创建隔离数据根");
    let configuration = ConfigurationStore::initialize(root.path()).expect("初始化配置仓储");
    let vault = Arc::new(VaultStore::open(configuration.storage_coordinator()));
    let credentials = CredentialService::new(vault.clone() as Arc<dyn CredentialVaultRepository>);
    let repository: Arc<dyn HostManagementRepository> =
        Arc::new(HostConfigurationRepository::new(configuration));
    let without_resolver = HostManagementService::new(repository.clone());
    let service = HostManagementService::with_credentials(repository, credentials)
        .with_local_environment_resolver(vault as Arc<dyn CredentialResolver>);
    (root, service, without_resolver)
}

/// Builds stable IDs and visible startup fields, preventing tests from depending on the system shell or runtime directories.
///
/// @author kongweiguang
fn draft(id: &str, group_id: Option<&str>) -> LocalHostDraft {
    LocalHostDraft {
        id: Some(HostId::parse(id).expect("合法主机 ID")),
        group_id: group_id.map(str::to_owned),
        name: "Local test".to_owned(),
        shell: "shell-test".to_owned(),
        args: vec!["--login".to_owned()],
        cwd: Some("test-directory".to_owned()),
        env: BTreeMap::new(),
        sort_order: 10,
    }
}

/// Extracts confirmed save results; unknown outcomes must fail explicitly and must not be masqueraded as success by the test.
///
/// @author kongweiguang
fn saved(outcome: RecoverableLocalHostSaveOutcome) -> ManagedLocalHost {
    match outcome {
        RecoverableLocalHostSaveOutcome::Saved {
            host,
            credential_cleanup: CredentialCleanupStatus::Complete,
        } => host,
        _ => panic!("本地主机未确认保存及完成清理"),
    }
}

/// The environment is persisted only as an independent vault reference; restart-style re-reads, startup resolution, and concurrent conflicts all preserve the original value.
///
/// @author kongweiguang
#[tokio::test]
async fn local_host_environment_is_encrypted_and_saved_with_revision() {
    let (root, service, without_resolver) = fixture();
    let mut input = draft("local-encrypted", None);
    input
        .env
        .insert("PASSWORD".into(), "secret-local-value".into());
    input.env.insert("PROJECT".into(), "demo-project".into());
    let original_env = input.env.clone();
    let host = saved(
        service
            .save_local_host_recoverable(input.clone(), None, CancellationToken::new())
            .await
            .expect("保存本地主机"),
    );
    assert!(host.environment_ref.is_some());
    let raw =
        fs::read_to_string(root.path().join("hosts/local-encrypted.toml")).expect("读取主机文件");
    assert!(!raw.contains("secret-local-value"));
    assert!(!raw.contains("PASSWORD"));
    assert!(!raw.contains("demo-project"));
    assert!(raw.contains("environment_ref"));
    let vault = fs::read_to_string(root.path().join("secrets/vault.toml")).expect("读取 vault");
    assert!(!vault.contains("secret-local-value"));
    assert_eq!(
        service
            .read_local_environment(&host, &CancellationToken::new())
            .await
            .expect("解密环境"),
        original_env
    );
    let target = service
        .local_session_target(&host.id, &CancellationToken::new())
        .await
        .expect("解析本地目标")
        .expect("主机存在");
    assert_eq!(
        target
            .environment
            .get(std::ffi::OsStr::new("PASSWORD"))
            .map(|value| value.as_os_str()),
        Some(std::ffi::OsStr::new("secret-local-value"))
    );
    assert_eq!(
        without_resolver
            .list_local_hosts()
            .await
            .expect("列表无需密钥")
            .len(),
        1
    );
    assert!(
        without_resolver
            .read_local_environment(&host, &CancellationToken::new())
            .await
            .is_err()
    );
    assert!(
        service
            .load_host(&host.id)
            .await
            .expect("远程视图可读取")
            .is_none()
    );
    let unchanged_vault = fs::read(root.path().join("secrets/vault.toml")).expect("冻结密文");
    let conflict = service
        .save_local_host_recoverable(input, None, CancellationToken::new())
        .await;
    assert!(conflict.is_err(), "已有主机不得按新建覆盖");
    assert_eq!(
        fs::read(root.path().join("secrets/vault.toml")).expect("重读密文"),
        unchanged_vault
    );
}

/// Local hosts participate in group transactions as hosts; templates neither migrate with group deletion nor appear in the sidebar.
///
/// @author kongweiguang
#[tokio::test]
async fn group_delete_reassigns_local_hosts_under_the_same_revision_gate() {
    let (_root, service, _) = fixture();
    let group = service
        .save_group(
            HostGroupDraft {
                id: Some("group-a".into()),
                name: "A".into(),
                sort_order: 0,
            },
            None,
        )
        .await
        .expect("创建主机分组");
    let host = saved(
        service
            .save_local_host_recoverable(
                draft("local-group", Some("group-a")),
                None,
                CancellationToken::new(),
            )
            .await
            .expect("保存分组内本地主机"),
    );
    let receipt = service
        .delete_group(
            "group-a".into(),
            None,
            group.revision.expect("分组 revision"),
        )
        .await
        .expect("迁移本地主机并删除组");
    assert_eq!(receipt.reassigned_hosts, 1);
    let updated = service
        .load_local_host(&host.id)
        .await
        .expect("读回")
        .expect("主机保留");
    assert_eq!(updated.group_id, None);
    assert_ne!(updated.revision, host.revision);
}

/// Simulates a process exiting after the Vault write; restart only deletes candidate ciphertexts not referenced by current hosts.
///
/// @author kongweiguang
#[tokio::test]
async fn interrupted_environment_save_recovers_from_persisted_journal() {
    for committed in [false, true] {
        let root = tempfile::tempdir().expect("创建隔离数据根");
        let configuration = ConfigurationStore::initialize(root.path()).expect("初始化配置");
        let vault = Arc::new(VaultStore::open(configuration.storage_coordinator()));
        let credentials =
            CredentialService::new(vault.clone() as Arc<dyn CredentialVaultRepository>);
        let repository: Arc<dyn HostManagementRepository> =
            Arc::new(HostConfigurationRepository::new(configuration));
        let host_id = HostId::parse("local-recovery").expect("主机 ID");
        let kind = CredentialKind::parse("local-host").expect("凭据类别");
        let scope = CredentialScope::parse("environment-00000000000000000000000000000001")
            .expect("环境作用域");
        let reference = CredentialReference::new(
            kind.clone(),
            host_id.clone(),
            scope.clone(),
            CredentialMaterial::Password,
        )
        .expect("创建引用")
        .reference()
        .clone();
        let token = LocalHostSaveRecoveryToken::from_parts(
            "00000000-0000-4000-8000-000000000001".into(),
            host_id.clone(),
            None,
            None,
            Some(reference.clone()),
        )
        .expect("创建恢复令牌");
        repository
            .begin_local_host_recovery(&token)
            .await
            .expect("登记恢复日志");
        credentials
            .save(SaveCredentialRequest {
                kind,
                host_id: host_id.clone(),
                scope,
                material: CredentialMaterial::Password,
                secret: SecretValue::new("{\"PASSWORD\":\"recovery-secret\"}".into()),
            })
            .await
            .expect("密封环境");
        let journal = fs::read_to_string(
            root.path()
                .join(".storage-transactions/local-host-environment.json"),
        )
        .expect("恢复日志已持久化");
        assert!(!journal.contains("recovery-secret"));
        assert!(!journal.contains("PASSWORD"));
        if committed {
            repository
                .save_local_host(
                    host_id.clone(),
                    draft("local-recovery", None),
                    Some(reference.clone()),
                    None,
                )
                .await
                .expect("模拟主机已提交");
        }
        drop(repository);
        drop(credentials);
        drop(vault);

        let reopened = ConfigurationStore::initialize(root.path()).expect("重启配置仓储");
        let vault = Arc::new(VaultStore::open(reopened.storage_coordinator()));
        let credentials =
            CredentialService::new(vault.clone() as Arc<dyn CredentialVaultRepository>);
        let repository: Arc<dyn HostManagementRepository> =
            Arc::new(HostConfigurationRepository::new(reopened));
        let service = HostManagementService::with_credentials(repository, credentials.clone())
            .with_local_environment_resolver(vault as Arc<dyn CredentialResolver>);
        assert_eq!(
            service
                .recover_pending_local_host_save()
                .await
                .expect("恢复未完成操作"),
            CredentialCleanupStatus::Complete
        );
        assert_eq!(
            service
                .recover_pending_local_host_save()
                .await
                .expect("幂等重复恢复"),
            CredentialCleanupStatus::Complete
        );
        assert_eq!(
            credentials.inspect(&reference).await.expect("检查密文"),
            if committed {
                kerminal_application::connections::credentials::CredentialPresence::Saved
            } else {
                kerminal_application::connections::credentials::CredentialPresence::Missing
            }
        );
        if committed {
            let host = service
                .load_local_host(&host_id)
                .await
                .expect("读取主机")
                .expect("主机存在");
            assert_eq!(
                service
                    .read_local_environment(&host, &CancellationToken::new())
                    .await
                    .expect("解密环境")
                    .get("PASSWORD")
                    .map(String::as_str),
                Some("recovery-secret")
            );
        }
        assert!(
            !root
                .path()
                .join(".storage-transactions/local-host-environment.json")
                .exists()
        );
    }
}

/// Keeps the Vault in a controlled wait before commit, verifying recovery never preemptively cleans up in-flight candidates.
///
/// @author kongweiguang
struct PausedVault {
    inner: Arc<VaultStore>,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl CredentialVaultRepository for PausedVault {
    /// Pauses the real seal operation until the test releases that call.
    ///
    /// @author kongweiguang
    async fn save(
        &self,
        reference: CredentialReference,
        secret: Zeroizing<String>,
    ) -> kerminal_application::AppResult<CredentialVaultSaveMetadata> {
        self.entered.notify_one();
        self.release.notified().await;
        self.inner.save(reference, secret).await
    }

    /// State queries use the actual Vault, avoiding test doubles that would change storage semantics.
    ///
    /// @author kongweiguang
    async fn contains(&self, reference: &CredentialRef) -> kerminal_application::AppResult<bool> {
        self.inner.contains(reference).await
    }

    /// Cleanup also goes through the real Vault, so prematurely deleted candidates can be detected.
    ///
    /// @author kongweiguang
    async fn remove(&self, reference: &CredentialRef) -> kerminal_application::AppResult<bool> {
        self.inner.remove(reference).await
    }
}

/// First recovery and in-flight saves of the same service are mutually exclusive; recovery must not delete unfinished environment ciphertexts.
///
/// @author kongweiguang
#[tokio::test]
async fn recovery_waits_for_inflight_local_host_save() {
    let root = tempfile::tempdir().expect("创建隔离数据根");
    let configuration = ConfigurationStore::initialize(root.path()).expect("初始化配置");
    let vault = Arc::new(VaultStore::open(configuration.storage_coordinator()));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let paused = Arc::new(PausedVault {
        inner: vault.clone(),
        entered: entered.clone(),
        release: release.clone(),
    });
    let credentials = CredentialService::new(paused as Arc<dyn CredentialVaultRepository>);
    let repository: Arc<dyn HostManagementRepository> =
        Arc::new(HostConfigurationRepository::new(configuration));
    let other_service =
        HostManagementService::with_credentials(repository.clone(), credentials.clone());
    let service = HostManagementService::with_credentials(repository, credentials)
        .with_local_environment_resolver(vault as Arc<dyn CredentialResolver>);
    let mut input = draft("local-concurrent", None);
    input
        .env
        .insert("PASSWORD".into(), "concurrent-secret".into());
    let saving_service = service.clone();
    let saving = tokio::spawn(async move {
        saving_service
            .save_local_host_recoverable(input, None, CancellationToken::new())
            .await
    });
    entered.notified().await;
    let error = other_service
        .recover_pending_local_host_save()
        .await
        .expect_err("独立服务不能抢先恢复在途保存");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );
    let probe = Command::new(std::env::current_exe().expect("当前测试程序"))
        .args([
            "--exact",
            "local_host_recovery::cross_process_recovery_probe",
            "--nocapture",
        ])
        .env("KERMINAL_TEST_LOCAL_HOST_RECOVERY_ROOT", root.path())
        .status()
        .expect("启动隔离子进程");
    assert!(probe.success(), "其他进程不得抢先恢复在途保存");
    assert!(root.path().join("recovery-probe-complete").is_file());
    let recovering_service = service.clone();
    let mut recovering =
        tokio::spawn(async move { recovering_service.recover_pending_local_host_save().await });
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut recovering)
            .await
            .is_err(),
        "恢复必须等待当前保存结束"
    );
    release.notify_one();
    let host = saved(saving.await.expect("保存任务").expect("保存本地主机"));
    assert_eq!(
        recovering.await.expect("恢复任务").expect("恢复结果"),
        CredentialCleanupStatus::Complete
    );
    assert_eq!(
        service
            .read_local_environment(&host, &CancellationToken::new())
            .await
            .expect("环境仍可解密")
            .get("PASSWORD")
            .map(String::as_str),
        Some("concurrent-secret")
    );
}

#[path = "support/local_host_recovery_integration.rs"]
mod local_host_recovery;
