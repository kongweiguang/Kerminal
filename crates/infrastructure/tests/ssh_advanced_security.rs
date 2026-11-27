//! 严格主机密钥策略与显式首次信任的 loopback 验证。
//! @author kongweiguang

mod support;

use kerminal_application::{
    AppError, AppResult,
    connections::{
        ChangedHostKey, ConnectionIntent, HostKeyIdentity, HostKeyStatus, KnownHostsRepository,
        RemoteConnectionService, UnknownHostKey,
    },
};
use kerminal_domain::{
    connections::{
        CredentialRef, HostConnectionProfile, HostEndpoint, RemoteProtocol, RemoteShellDialect,
        SshAuthentication, SshHostKeyPolicy, SshJumpHost, SshRoute,
    },
    identity::HostId,
};
use kerminal_infrastructure::{connections::KnownHostsStore, storage::StorageCoordinator};
use russh::keys::{HashAlg, ssh_key::PublicKey};
use std::{
    error::Error,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use support::ssh_harness::{
    SshServerFixture, SshServerOptions, TestCredentialResolver, TestKnownHostsRepository,
    connection_service,
};
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

/// 固定使用隔离 loopback 地址和测试凭据，严格校验发生在凭据解析之前。
fn setup(server: &SshServerFixture) -> (HostConnectionProfile, Arc<TestCredentialResolver>) {
    let credentials = Arc::new(TestCredentialResolver::default());
    credentials.insert_password("test:password", "test-password");
    (
        HostConnectionProfile {
            host_id: HostId::new(),
            protocol: RemoteProtocol::Ssh,
            endpoint: HostEndpoint {
                host: server.address.ip().to_string(),
                port: server.address.port(),
                username: "kerminal".into(),
            },
            authentication: Some(SshAuthentication::Password {
                secret: CredentialRef::new("test:password").expect("reference"),
            }),
            rdp_password: None,
            route: SshRoute::default(),
            shell_dialect: RemoteShellDialect::Posix,
            connect_timeout_ms: 2_000,
            keepalive_interval_ms: None,
            forward_agent: false,
            host_key_policy: SshHostKeyPolicy::Strict,
        },
        credentials,
    )
}

/// 未知密钥先拒绝认证；用户确认后原样写入并重试，同一指纹才能连接。
#[tokio::test]
async fn unknown_key_is_typed_then_explicitly_trusted_and_retried() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("server");
    let root = tempdir().expect("root");
    let known = Arc::new(KnownHostsStore::new(
        StorageCoordinator::new(root.path()),
        true,
    ));
    let (profile, credentials) = setup(&server);
    let service = connection_service(profile.clone(), credentials.clone(), known.clone());
    let error = match service
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Tunnel,
            CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("unknown key must be rejected"),
        Err(error) => error,
    };
    let unknown = error
        .source()
        .and_then(|source| source.downcast_ref::<UnknownHostKey>())
        .expect("typed unknown key");
    assert_eq!(unknown.endpoint, profile.endpoint);
    assert_eq!(
        unknown.identity.fingerprint_sha256,
        server.fingerprint_sha256
    );
    assert!(!format!("{error:?}").contains(&unknown.identity.public_key_openssh));
    assert_eq!(credentials.resolve_count.load(Ordering::Relaxed), 0);
    assert!(!root.path().join("known_hosts").exists());
    known
        .record_unknown(&unknown.endpoint, &unknown.identity)
        .await
        .expect("explicit trust");
    let lease = service
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Tunnel,
            CancellationToken::new(),
        )
        .await
        .expect("known key connects");
    lease
        .close_until(
            tokio::time::Instant::now() + Duration::from_secs(3),
            "test complete",
        )
        .await
        .expect("close");
    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .expect("drain");
    server.shutdown().await;
}

/// 已变化的公钥拒绝连接，携带新旧摘要且不会触发自动替换或认证。
#[tokio::test]
async fn changed_key_is_rejected_and_preserves_previous() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("server");
    let (profile, credentials) = setup(&server);
    let known = Arc::new(TestKnownHostsRepository::default());
    known.trust_fingerprint(&profile.endpoint, "ecdsa-sha2-nistp256", "SHA256:old");
    let service = connection_service(profile.clone(), credentials.clone(), known.clone());
    let error = match service
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Tunnel,
            CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("changed key must be rejected"),
        Err(error) => error,
    };
    let changed = error
        .source()
        .and_then(|source| source.downcast_ref::<ChangedHostKey>())
        .expect("typed changed key");
    assert_eq!(changed.previous_fingerprint_sha256, "SHA256:old");
    assert_eq!(
        changed.identity.fingerprint_sha256,
        server.fingerprint_sha256
    );
    assert!(changed.to_string().contains("连接已拒绝"));
    assert!(matches!(
        known
            .inspect(&profile.endpoint, &changed.identity)
            .await
            .expect("inspect"),
        HostKeyStatus::Changed { .. }
    ));
    assert_eq!(credentials.resolve_count.load(Ordering::Relaxed), 0);
    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .expect("drain");
    server.shutdown().await;
}

/// 严格策略覆盖每个跳点；目标即使已信任也不能跳过未知跳板的检查。
#[tokio::test]
async fn strict_policy_rejects_unknown_jump_before_contacting_target() {
    let jump = SshServerFixture::spawn(SshServerOptions {
        allow_direct_tcpip: true,
        ..Default::default()
    })
    .await
    .expect("jump");
    let target = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("target");
    let (mut profile, credentials) = setup(&target);
    let jump_endpoint = HostEndpoint {
        host: jump.address.ip().to_string(),
        port: jump.address.port(),
        username: "kerminal".into(),
    };
    profile.route.jump_hosts.push(SshJumpHost {
        endpoint: jump_endpoint.clone(),
        authentication: profile.authentication.clone().expect("fixture auth"),
    });
    let known = Arc::new(TestKnownHostsRepository::default());
    known.trust_fingerprint(
        &profile.endpoint,
        "ecdsa-sha2-nistp256",
        &target.fingerprint_sha256,
    );
    let service = connection_service(profile.clone(), credentials.clone(), known);
    let error = match service
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Tunnel,
            CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("unknown jump must be rejected"),
        Err(error) => error,
    };
    let unknown = error
        .source()
        .and_then(|source| source.downcast_ref::<UnknownHostKey>())
        .expect("unknown jump");
    assert_eq!(unknown.endpoint, jump_endpoint);
    assert_eq!(credentials.resolve_count.load(Ordering::Relaxed), 0);
    assert_eq!(target.accepted_connections.load(Ordering::Relaxed), 0);
    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .expect("drain");
    jump.shutdown().await;
    target.shutdown().await;
}

/// 已信任跳板不会放宽目标校验；目标未知时仍要返回目标自己的指纹。
#[tokio::test]
async fn strict_policy_rejects_unknown_target_after_known_jump() {
    let jump = SshServerFixture::spawn(SshServerOptions {
        allow_direct_tcpip: true,
        ..Default::default()
    })
    .await
    .expect("jump");
    let target = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("target");
    let (mut profile, credentials) = setup(&target);
    let jump_endpoint = HostEndpoint {
        host: jump.address.ip().to_string(),
        port: jump.address.port(),
        username: "kerminal".into(),
    };
    profile.route.jump_hosts.push(SshJumpHost {
        endpoint: jump_endpoint.clone(),
        authentication: profile.authentication.clone().expect("fixture auth"),
    });
    let known = Arc::new(TestKnownHostsRepository::default());
    known.trust_fingerprint(
        &jump_endpoint,
        "ecdsa-sha2-nistp256",
        &jump.fingerprint_sha256,
    );
    let service = connection_service(profile.clone(), credentials.clone(), known);
    let error = match service
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Tunnel,
            CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("unknown target must be rejected"),
        Err(error) => error,
    };
    let unknown = error
        .source()
        .and_then(|source| source.downcast_ref::<UnknownHostKey>())
        .expect("unknown target");
    assert_eq!(unknown.endpoint, profile.endpoint);
    assert_eq!(
        unknown.identity.fingerprint_sha256,
        target.fingerprint_sha256
    );
    assert_eq!(credentials.resolve_count.load(Ordering::Relaxed), 1);
    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .expect("drain");
    jump.shutdown().await;
    target.shutdown().await;
}

struct BrokenKnownHosts;
#[async_trait::async_trait]
impl KnownHostsRepository for BrokenKnownHosts {
    /// 模拟存储读取错误，验证严格模式不会降级为信任。
    async fn inspect(&self, _: &HostEndpoint, _: &HostKeyIdentity) -> AppResult<HostKeyStatus> {
        Err(AppError::infrastructure("fixture read failed"))
    }
    /// 任何严格失败都不得写入。
    async fn record(&self, _: &HostEndpoint, _: &HostKeyIdentity) -> AppResult<()> {
        panic!("strict failure must not write")
    }
}

/// known_hosts 读取失败必须 fail closed，不能到达凭据解析。
#[tokio::test]
async fn strict_read_failure_fails_closed() {
    let server = SshServerFixture::spawn(SshServerOptions::default())
        .await
        .expect("server");
    let (profile, credentials) = setup(&server);
    let service = connection_service(
        profile.clone(),
        credentials.clone(),
        Arc::new(BrokenKnownHosts),
    );
    let error = match service
        .connect(
            profile.host_id.clone(),
            ConnectionIntent::Tunnel,
            CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("read failure must be rejected"),
        Err(error) => error,
    };
    assert!(error.public_message().contains("严格校验"));
    assert_eq!(credentials.resolve_count.load(Ordering::Relaxed), 0);
    service
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(3))
        .await
        .expect("drain");
    server.shutdown().await;
}

/// 构造公开测试公钥以验证并发信任，不产生或读取任何私钥。
fn identity(text: &str) -> HostKeyIdentity {
    let key = PublicKey::from_openssh(text).expect("fixture public key");
    HostKeyIdentity {
        algorithm: key.algorithm().to_string(),
        fingerprint_sha256: key.fingerprint(HashAlg::Sha256).to_string(),
        public_key_openssh: text.into(),
    }
}

/// 严格校验不能把已撤销公钥当成 Known 或允许首次信任；普通自动信任分类保持兼容。
#[tokio::test]
async fn revoked_key_is_rejected_only_by_strict_policy() {
    let root = tempdir().expect("root");
    let store = KnownHostsStore::new(StorageCoordinator::new(root.path()), true);
    let endpoint = HostEndpoint {
        host: "example.test".into(),
        port: 22,
        username: "test".into(),
    };
    let key = identity(
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ",
    );
    std::fs::write(
        root.path().join("known_hosts"),
        format!(
            "@revoked example.test {}\nexample.test {}\n",
            key.public_key_openssh, key.public_key_openssh
        ),
    )
    .expect("fixture");
    assert_eq!(
        store
            .inspect(&endpoint, &key)
            .await
            .expect("ordinary classification"),
        HostKeyStatus::Known
    );
    assert!(store.inspect_strict(&endpoint, &key).await.is_err());
    assert!(store.record_unknown(&endpoint, &key).await.is_err());
    let commented = identity(&format!("{} fixture-comment", key.public_key_openssh));
    assert!(store.record_unknown(&endpoint, &commented).await.is_err());
}

/// 两个不同公钥同时确认时只能提交一个；迟到确认不能替换先前记录。
#[tokio::test]
async fn concurrent_first_trust_cannot_replace_a_different_key() {
    let root = tempdir().expect("root");
    let store = KnownHostsStore::new(StorageCoordinator::new(root.path()), true);
    let independent_store = KnownHostsStore::new(StorageCoordinator::new(root.path()), true);
    let endpoint = HostEndpoint {
        host: "example.test".into(),
        port: 22,
        username: "test".into(),
    };
    let first = identity(
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ",
    );
    let second = identity(
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G1sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X",
    );
    let (one, two) = tokio::join!(
        store.record_unknown(&endpoint, &first),
        independent_store.record_unknown(&endpoint, &second)
    );
    assert_ne!(one.is_ok(), two.is_ok());
    let (known, changed) = if one.is_ok() {
        (&first, &second)
    } else {
        (&second, &first)
    };
    assert_eq!(
        store.inspect(&endpoint, known).await.expect("known"),
        HostKeyStatus::Known
    );
    assert!(matches!(
        store.inspect(&endpoint, changed).await.expect("changed"),
        HostKeyStatus::Changed { .. }
    ));
    assert!(store.record_unknown(&endpoint, changed).await.is_err());
}

/// 不同协调器必须竞争同一个 .storage.lock，信任写入在持锁方释放前不能开始。
#[tokio::test]
async fn first_trust_waits_for_shared_storage_file_lock() {
    let root = tempdir().expect("root");
    let coordinator = StorageCoordinator::new(root.path());
    let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let holder = std::thread::spawn(move || {
        let guard = coordinator.lock().expect("shared storage lock");
        locked_tx.send(()).expect("notify lock held");
        release_rx.recv().expect("release signal");
        drop(guard);
    });
    locked_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("lock acquired");
    assert!(root.path().join(".storage.lock").exists());
    let store = Arc::new(KnownHostsStore::new(
        StorageCoordinator::new(root.path()),
        true,
    ));
    let endpoint = HostEndpoint {
        host: "lock.test".into(),
        port: 22,
        username: "test".into(),
    };
    let key = identity(
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ",
    );
    let writer_store = store.clone();
    let writer_endpoint = endpoint.clone();
    let writer_key = key.clone();
    let mut writer = tokio::spawn(async move {
        writer_store
            .record_unknown(&writer_endpoint, &writer_key)
            .await
    });
    let blocked = tokio::time::timeout(Duration::from_millis(100), &mut writer)
        .await
        .is_err();
    let unchanged_while_locked = !root.path().join("known_hosts").exists();
    release_tx.send(()).expect("release lock");
    holder.join().expect("holder joined");
    writer
        .await
        .expect("writer joined")
        .expect("trust committed");
    assert!(blocked, "write must wait for an independent coordinator");
    assert!(
        unchanged_while_locked,
        "known_hosts cannot change before lock release"
    );
    assert_eq!(
        store.inspect(&endpoint, &key).await.expect("read back"),
        HostKeyStatus::Known
    );
}
