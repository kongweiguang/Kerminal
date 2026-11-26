//! 验证 RDP 会话用例的配置快照、凭据与取消边界。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    future::{Future, pending},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        CredentialResolver, HostConnectionRepository, ResolvedCredential,
        management::RdpSharedFolder,
        rdp_session::{
            RdpHostSnapshot, RdpInputCommand, RdpSessionEventStream, RdpSessionFactory,
            RdpSessionHandle, RdpSessionOpenRequest, RdpSessionService, RdpSessionTarget,
        },
    },
    plugins::{PluginId, PluginRegistry, PluginRegistryBuilder},
};
use kerminal_domain::{
    connections::{CredentialRef, HostConnectionProfile, HostEndpoint, RemoteProtocol},
    identity::HostId,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroizing;

struct Hosts {
    snapshot: RdpHostSnapshot,
    calls: AtomicUsize,
    wait: bool,
    started: Notify,
}

#[async_trait]
impl HostConnectionRepository for Hosts {
    /// 避免测试误走只包含连接字段的旧 profile 路径。
    async fn load(&self, _host_id: &HostId) -> AppResult<HostConnectionProfile> {
        Err(AppError::capability_not_supported("test profile"))
    }

    /// 可暂停读取以检查取消后不会继续解密凭据或创建会话。
    async fn load_rdp_host(&self, _host_id: &HostId) -> AppResult<RdpHostSnapshot> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        if self.wait {
            pending::<()>().await;
        }
        Ok(self.snapshot.clone())
    }
}

struct Credentials {
    calls: AtomicUsize,
    wrong_type: bool,
}

#[async_trait]
impl CredentialResolver for Credentials {
    /// 记录读取次数以证明一次性密码不会触碰 Vault。
    async fn resolve(
        &self,
        _reference: &CredentialRef,
        _cancel: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.wrong_type {
            Ok(ResolvedCredential::PrivateKey(Zeroizing::new(vec![1])))
        } else {
            Ok(ResolvedCredential::Password(Zeroizing::new(
                "vault-secret".to_owned(),
            )))
        }
    }
}

#[derive(Default)]
struct Factory {
    targets: Mutex<Vec<RdpSessionTarget>>,
}

struct Handle;
struct EmptyStream;

#[async_trait]
impl RdpSessionEventStream for EmptyStream {
    /// 空流用于隔离服务用例与协议事件实现。
    async fn recv(
        &mut self,
        _cancel: CancellationToken,
    ) -> AppResult<Option<kerminal_application::connections::rdp_session::RdpSessionEvent>> {
        Ok(None)
    }
}

impl RdpSessionHandle for Handle {
    /// 测试只需要一个可识别的会话身份。
    fn session_id(&self) -> Uuid {
        Uuid::nil()
    }
    /// 输入行为由实际工厂负责，此处不依赖输入路径。
    fn try_send_input(&self, _command: RdpInputCommand) -> AppResult<()> {
        Ok(())
    }
    /// 返回独立观察者以满足端口约束。
    fn subscribe(&self) -> Box<dyn RdpSessionEventStream> {
        Box::new(EmptyStream)
    }
    /// 测试句柄不持有外部资源，关闭可立即完成。
    fn close_until(
        &self,
        _deadline: Instant,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

#[async_trait]
impl RdpSessionFactory for Factory {
    /// 保存实际目标，验证服务传递的是同一快照和短期密码。
    async fn open(
        &self,
        target: RdpSessionTarget,
        _cancel: CancellationToken,
    ) -> AppResult<Arc<dyn RdpSessionHandle>> {
        self.targets.lock().expect("factory mutex").push(target);
        Ok(Arc::new(Handle))
    }
}

/// 使用独立主机身份和本机绝对路径，避免测试依赖用户配置。
fn fixture(protocol: RemoteProtocol) -> (Arc<Hosts>, Arc<Credentials>, Arc<Factory>) {
    let host_id = HostId::new();
    let hosts = Arc::new(Hosts {
        snapshot: RdpHostSnapshot {
            host_id,
            host_name: "test host".to_owned(),
            protocol,
            endpoint: HostEndpoint {
                host: "example.test".to_owned(),
                port: 3389,
                username: "user".to_owned(),
            },
            password_ref: Some(
                CredentialRef::new("credential:test:rdp").expect("credential reference"),
            ),
            shared_folders: vec![RdpSharedFolder {
                name: "docs".to_owned(),
                path: std::env::current_dir().expect("current dir"),
                read_only: true,
            }],
        },
        calls: AtomicUsize::new(0),
        wait: false,
        started: Notify::new(),
    });
    (
        hosts,
        Arc::new(Credentials {
            calls: AtomicUsize::new(0),
            wrong_type: false,
        }),
        Arc::new(Factory::default()),
    )
}

/// 用边界外尺寸验证对齐与夹紧由服务而非工厂负责。
fn request(host_id: HostId) -> RdpSessionOpenRequest {
    RdpSessionOpenRequest {
        host_id,
        override_password: None,
        initial_width: 641,
        initial_height: 10,
        scale_percent: 501,
    }
}

/// 禁用插件和非 RDP 协议都必须在访问密码及工厂前拒绝。
#[tokio::test]
async fn rdp_session_plugin_gate_and_protocol_gate_precede_side_effects() {
    let (hosts, credentials, factory) = fixture(RemoteProtocol::Rdp);
    let mut builder = PluginRegistryBuilder::new();
    builder.register_builtins().expect("builtin declarations");
    let states = BTreeMap::from([(PluginId::new("kerminal.rdp").expect("plugin id"), false)]);
    let disabled = builder
        .freeze_with_builtin_states(&states)
        .expect("disabled registry");
    assert!(disabled.plugin("kerminal.rdp").is_some());
    let service = RdpSessionService::new(hosts.clone(), credentials.clone(), factory.clone())
        .with_plugins(Arc::new(disabled));
    assert!(
        service
            .open(
                request(hosts.snapshot.host_id.clone()),
                CancellationToken::new()
            )
            .await
            .is_err()
    );
    assert_eq!(hosts.calls.load(Ordering::SeqCst), 0);
    let (hosts, credentials2, factory2) = fixture(RemoteProtocol::Ssh);
    let service = RdpSessionService::new(hosts.clone(), credentials2.clone(), factory2.clone());
    assert!(
        service
            .open(
                request(hosts.snapshot.host_id.clone()),
                CancellationToken::new()
            )
            .await
            .is_err()
    );
    assert_eq!(credentials.calls.load(Ordering::SeqCst), 0);
    assert_eq!(credentials2.calls.load(Ordering::SeqCst), 0);
    assert!(factory.targets.lock().expect("mutex").is_empty());
    assert!(factory2.targets.lock().expect("mutex").is_empty());
}

/// Vault 与覆盖密码两条路径都验证目标、范围及日志脱敏。
#[tokio::test]
async fn rdp_session_password_precedence_and_dimensions() {
    let (hosts, credentials, factory) = fixture(RemoteProtocol::Rdp);
    let service = RdpSessionService::new(hosts.clone(), credentials.clone(), factory.clone())
        .with_plugins(Arc::new(
            PluginRegistry::builtin().expect("enabled builtins"),
        ));
    let first = request(hosts.snapshot.host_id.clone());
    service
        .open(first, CancellationToken::new())
        .await
        .expect("vault open");
    let mut second = request(hosts.snapshot.host_id.clone());
    second.override_password = Some(Zeroizing::new("override-secret".to_owned()));
    second.initial_width = u16::MAX;
    second.initial_height = u16::MAX;
    second.scale_percent = 0;
    assert!(!format!("{second:?}").contains("override-secret"));
    service
        .open(second, CancellationToken::new())
        .await
        .expect("override open");
    assert_eq!(credentials.calls.load(Ordering::SeqCst), 1);
    let targets = factory.targets.lock().expect("mutex");
    assert_eq!(
        targets[0].password.as_deref().map(String::as_str),
        Some("vault-secret")
    );
    assert_eq!(
        (
            targets[0].initial_width,
            targets[0].initial_height,
            targets[0].scale_percent
        ),
        (640, 480, 500)
    );
    assert_eq!(targets[0].shared_folders, hosts.snapshot.shared_folders);
    assert_eq!(targets[0].host_name, "test host");
    assert_eq!(
        targets[1].password.as_deref().map(String::as_str),
        Some("override-secret")
    );
    assert_eq!(
        (
            targets[1].initial_width,
            targets[1].initial_height,
            targets[1].scale_percent
        ),
        (8192, 8192, 100)
    );
    assert!(!format!("{:?}", targets[1]).contains("override-secret"));
}

/// 错误凭据类型与非法共享目录均不能启动网络资源。
#[tokio::test]
async fn rdp_session_invalid_folder_and_credential_are_rejected() {
    let (mut hosts, _, factory) = fixture(RemoteProtocol::Rdp);
    Arc::get_mut(&mut hosts)
        .expect("unique")
        .snapshot
        .shared_folders[0]
        .name = "../escape".to_owned();
    let credentials = Arc::new(Credentials {
        calls: AtomicUsize::new(0),
        wrong_type: true,
    });
    let service = RdpSessionService::new(hosts.clone(), credentials.clone(), factory.clone());
    assert!(
        service
            .open(
                request(hosts.snapshot.host_id.clone()),
                CancellationToken::new()
            )
            .await
            .is_err()
    );
    assert_eq!(credentials.calls.load(Ordering::SeqCst), 0);
    let (hosts2, _, _) = fixture(RemoteProtocol::Rdp);
    let service = RdpSessionService::new(hosts2.clone(), credentials.clone(), factory.clone());
    assert!(
        service
            .open(
                request(hosts2.snapshot.host_id.clone()),
                CancellationToken::new()
            )
            .await
            .is_err()
    );
    assert_eq!(credentials.calls.load(Ordering::SeqCst), 1);
    assert!(factory.targets.lock().expect("mutex").is_empty());
}

/// 工厂负责握手阶段的取消；测试观察同一个令牌，避免应用层丢弃取消信号。
struct WaitingFactory {
    started: Notify,
}

#[async_trait]
impl RdpSessionFactory for WaitingFactory {
    /// 在收到取消前不返回句柄，模拟仍在建立的协议资源。
    async fn open(
        &self,
        _target: RdpSessionTarget,
        cancel: CancellationToken,
    ) -> AppResult<Arc<dyn RdpSessionHandle>> {
        self.started.notify_one();
        cancel.cancelled().await;
        Err(AppError::cancelled("测试工厂已取消"))
    }
}

/// 即使取消发生在工厂开始之后，也必须传递给原连接尝试。
#[tokio::test]
async fn rdp_session_cancellation_reaches_the_factory() {
    let (hosts, credentials, _) = fixture(RemoteProtocol::Rdp);
    let factory = Arc::new(WaitingFactory {
        started: Notify::new(),
    });
    let service = Arc::new(RdpSessionService::new(
        hosts.clone(),
        credentials,
        factory.clone(),
    ));
    let cancel = CancellationToken::new();
    let running = tokio::spawn({
        let cancel = cancel.clone();
        let host_id = hosts.snapshot.host_id.clone();
        async move { service.open(request(host_id), cancel).await }
    });
    factory.started.notified().await;
    cancel.cancel();
    assert!(matches!(
        running.await.expect("task completed"),
        Err(AppError::Cancelled { .. })
    ));
}

/// 在仓储等待中取消也必须结束调用，不允许迟到结果继续进入工厂。
#[tokio::test]
async fn rdp_session_cancellation_before_and_during_host_load() {
    let (mut hosts, credentials, factory) = fixture(RemoteProtocol::Rdp);
    Arc::get_mut(&mut hosts).expect("unique").wait = true;
    let service = Arc::new(RdpSessionService::new(
        hosts.clone(),
        credentials.clone(),
        factory.clone(),
    ));
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(
        service
            .open(request(hosts.snapshot.host_id.clone()), cancelled)
            .await
            .is_err()
    );
    assert_eq!(hosts.calls.load(Ordering::SeqCst), 0);
    let cancel = CancellationToken::new();
    let running = tokio::spawn({
        let service = service.clone();
        let cancel = cancel.clone();
        let host_id = hosts.snapshot.host_id.clone();
        async move { service.open(request(host_id), cancel).await }
    });
    hosts.started.notified().await;
    cancel.cancel();
    assert!(running.await.expect("task completed").is_err());
    assert_eq!(credentials.calls.load(Ordering::SeqCst), 0);
    assert!(factory.targets.lock().expect("mutex").is_empty());
}
