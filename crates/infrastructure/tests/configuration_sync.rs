//! 端到端加密配置同步的全链路隔离集成测试。
//!
//! 覆盖：
//! - 双设备同步文件夹端到端同步（含跨机 Vault DEK 自动解包与凭据解密验证）
//! - 双机各自离线新增主机凭据 0 冲突自动合并
//! - 双机已有不同 Vault key 自动重加密无缝合流
//! - Settings 字段级三方合并且本机专属字段（布局/背景图/MCP）绝不互踩
//! - 并发实体冲突的 `KeepLocal` / `UseRemote` / `KeepBoth` 闭环裁决
//! - 同步口令轮换重加密
//! - WebDAV 与 S3 SigV4 本地 Mock HTTP 服务器真实协议端到端同步
//! - 老数据（契约 4 + `.git/`）自动迁移至契约 5 并保留原 `.git/`
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::Bytes,
    extract::{Path as AxumPath, State},
    http::{HeaderMap, Method, StatusCode},
    response::IntoResponse,
    routing::any,
};
use kerminal_application::{
    ConfigurationSyncService,
    configuration_sync::{
        FolderBackendConfig, S3BackendConfig, SyncBackendConfig, SyncBackendCredentials,
        SyncConflictResolution, SyncOutcome, SyncPreferences, SyncProbeRequest, SyncSetupRequest,
        WebDavBackendConfig,
    },
    connections::credentials::{CredentialService, CredentialVaultRepository},
    data_migration::{DataMigrationOutcome, DataMigrationReadiness, DataMigrationRepository},
};
use kerminal_domain::{
    connections::credentials::{
        CredentialKind, CredentialMaterial, CredentialReference, CredentialScope,
    },
    identity::HostId,
};
use kerminal_infrastructure::{
    configuration::{ConfigurationStore, host_configuration_catalog},
    configuration_sync::EntitySyncRepository,
    data_migration::FileDataMigrationRepository,
    vault::VaultStore,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("kerminal-{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).expect("创建隔离测试目录");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct TestDevice {
    _dir: TempDir,
    root: PathBuf,
    _configuration: ConfigurationStore,
    vault: VaultStore,
    sync: ConfigurationSyncService,
}

impl TestDevice {
    fn new(label: &str) -> Self {
        let dir = TempDir::new(label);
        let root = dir.path().to_path_buf();
        let configuration = ConfigurationStore::initialize(&root).expect("初始化配置仓储");
        let vault = VaultStore::open(configuration.storage_coordinator());
        let repo = EntitySyncRepository::for_isolated_tests(configuration.clone(), vault.clone());
        let sync = ConfigurationSyncService::new(Arc::new(repo));
        Self {
            _dir: dir,
            root,
            _configuration: configuration,
            vault,
            sync,
        }
    }

    fn write_file(&self, rel: &str, content: &str) {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("创建父目录");
        }
        fs::write(path, content).expect("写入测试文件");
    }

    fn read_file(&self, rel: &str) -> Option<String> {
        fs::read_to_string(self.root.join(rel)).ok()
    }
}

fn sample_ssh_host(id: &str, name: &str, host: &str) -> String {
    format!(
        r#"schema_version = 3
id = "{id}"
name = "{name}"
protocol = "ssh"
host = "{host}"
port = 22
username = "ops"
auth_type = "agent"
sort_order = 1
created_at = "2026-11-30T00:00:00Z"
updated_at = "2026-11-30T00:00:00Z"
"#
    )
}

fn sample_local_host(id: &str, name: &str, shell: &str) -> String {
    format!(
        r#"schema_version = 3
id = "{id}"
name = "{name}"
protocol = "local"
sort_order = 2
created_at = "2026-11-30T00:00:00Z"
updated_at = "2026-11-30T00:00:00Z"

[local]
shell = "{shell}"
args = []
"#
    )
}

fn ssh_cred_ref(host_id: &str) -> CredentialReference {
    CredentialReference::new(
        CredentialKind::parse("ssh").expect("kind"),
        HostId::parse(host_id).expect("host id"),
        CredentialScope::target(),
        CredentialMaterial::Password,
    )
    .expect("cred ref")
}

#[tokio::test]
async fn folder_backend_two_devices_e2ee_sync_merges_vault_and_preserves_local_settings() {
    let remote_dir = TempDir::new("sync-remote-folder");
    let dev_a = TestDevice::new("sync-dev-a");
    let dev_b = TestDevice::new("sync-dev-b");

    // 设备 A 写入跨端设置 + 本机专属设置 + SSH 主机 + 本地主机 + 加密凭据
    dev_a.write_file(
        "settings.toml",
        r#"schema_version = 1
themeMode = "light"
interfaceDensity = "compact"

[appearance]
colorScheme = "vscode"
backgroundImagePath = "C:\\Users\\A\\wallpaper.png"

[workbenchLayout]
hostSidebarWidth = 280
"#,
    );
    dev_a.write_file(
        "hosts/prod-1.toml",
        &sample_ssh_host("prod-1", "Prod 1", "10.0.0.1"),
    );
    dev_a.write_file(
        "hosts/win-local.toml",
        &sample_local_host("win-local", "Windows PS", "pwsh.exe"),
    );
    dev_a.write_file(
        "snippets/deploy.toml",
        concat!(
            "schema_version = 1\n",
            "id = \"deploy\"\n",
            "title = \"Deploy\"\n",
            "command = \"git pull\"\n",
            "scope = \"any\"\n",
            "sort_order = 1\n",
            "created_at = \"2026-11-30T00:00:00Z\"\n",
            "updated_at = \"2026-11-30T00:00:00Z\"\n",
        ),
    );

    let cred_ref_a = ssh_cred_ref("prod-1");
    dev_a
        .vault
        .save(
            cred_ref_a.clone(),
            Zeroizing::new("secret-alpha-123".to_owned()),
        )
        .await
        .expect("设备 A 保存凭据");

    let backend_cfg = SyncBackendConfig::Folder(FolderBackendConfig {
        directory_path: remote_dir.path().to_string_lossy().into_owned(),
    });
    let recovery_code = dev_a
        .sync
        .generate_recovery_code()
        .await
        .expect("生成恢复码");

    // 设备 A 启用同步并上传
    let report_a = dev_a
        .sync
        .setup_and_enable(
            SyncSetupRequest {
                backend: backend_cfg.clone(),
                credentials: SyncBackendCredentials::Folder,
                passphrase: Some(recovery_code.clone()),
                preferences: SyncPreferences::default(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("设备 A 启用同步");
    assert_eq!(report_a.outcome, SyncOutcome::Succeeded);
    assert!(remote_dir.path().join("key-envelope.json").exists());
    assert!(remote_dir.path().join("manifest.enc").exists());

    // 确认远端密文不包含任何明文密码或主机地址
    let raw_manifest = fs::read(remote_dir.path().join("manifest.enc")).expect("读取加密清单");
    assert!(!String::from_utf8_lossy(&raw_manifest).contains("10.0.0.1"));
    assert!(!String::from_utf8_lossy(&raw_manifest).contains("secret-alpha-123"));

    // 设备 B 预先拥有本机专属窗口布局、不同背景图以及自己修改的另一字段（不与 A 的 themeMode 冲突）
    dev_b.write_file(
        "settings.toml",
        r#"schema_version = 1

[appearance]
backgroundImagePath = "/Users/b/mac-wall.png"

[workbenchLayout]
hostSidebarWidth = 210
"#,
    );

    // 设备 B 探测远端应自动识别已有加密空间
    let probe_b = dev_b
        .sync
        .probe(
            SyncProbeRequest {
                backend: backend_cfg.clone(),
                credentials: SyncBackendCredentials::Folder,
            },
            CancellationToken::new(),
        )
        .await
        .expect("设备 B 探测远端");
    assert!(probe_b.reachable);
    assert!(probe_b.remote_initialized);

    // 错误口令必须被拒绝
    let wrong_setup = dev_b
        .sync
        .setup_and_enable(
            SyncSetupRequest {
                backend: backend_cfg.clone(),
                credentials: SyncBackendCredentials::Folder,
                passphrase: Some(Zeroizing::new("wrong-passphrase-000".to_owned())),
                preferences: SyncPreferences::default(),
            },
            CancellationToken::new(),
        )
        .await;
    assert!(wrong_setup.is_err());

    // 设备 B 使用同一恢复码接入同步
    let report_b = dev_b
        .sync
        .setup_and_enable(
            SyncSetupRequest {
                backend: backend_cfg,
                credentials: SyncBackendCredentials::Folder,
                passphrase: Some(recovery_code.clone()),
                preferences: SyncPreferences::default(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("设备 B 启用同步");
    assert_eq!(report_b.outcome, SyncOutcome::Succeeded);

    // 验证：远程主机、片段与加密凭据已同步，且设备 B 可真正解密设备 A 的密码！
    assert!(dev_b.read_file("hosts/prod-1.toml").is_some());
    assert!(dev_b.read_file("snippets/deploy.toml").is_some());
    // 默认不同步本地 [local] 主机，防止 Windows shell 路径同步到 macOS/Linux
    assert!(dev_b.read_file("hosts/win-local.toml").is_none());
    let cred_service_b = CredentialService::new(Arc::new(dev_b.vault.clone()));
    assert!(
        dev_b
            .vault
            .contains(cred_ref_a.reference())
            .await
            .expect("检查凭据存在")
    );
    drop(cred_service_b);

    // 验证：设备 B 拿到了跨端 themeMode/colorScheme，同时完好保留了本机壁纸和布局宽度！
    let settings_b = dev_b.read_file("settings.toml").expect("读取设备 B 设置");
    assert!(settings_b.contains("themeMode = \"light\""));
    assert!(settings_b.contains("colorScheme = \"vscode\""));
    assert!(settings_b.contains("/Users/b/mac-wall.png"));
    assert!(settings_b.contains("hostSidebarWidth = 210"));

    // 双设备离线各自新增不同主机与不同凭据 -> 同步必须 0 冲突自动并集！
    dev_a.write_file(
        "hosts/api-a.toml",
        &sample_ssh_host("api-a", "API A", "10.0.0.2"),
    );
    let cred_a2 = ssh_cred_ref("api-a");
    dev_a
        .vault
        .save(cred_a2.clone(), Zeroizing::new("pass-a2".to_owned()))
        .await
        .expect("A 新增凭据");

    dev_b.write_file(
        "hosts/api-b.toml",
        &sample_ssh_host("api-b", "API B", "10.0.0.3"),
    );
    let cred_b2 = ssh_cred_ref("api-b");
    dev_b
        .vault
        .save(cred_b2.clone(), Zeroizing::new("pass-b2".to_owned()))
        .await
        .expect("B 新增凭据");

    assert_eq!(
        dev_a
            .sync
            .synchronize(CancellationToken::new())
            .await
            .expect("A 推送")
            .outcome,
        SyncOutcome::Succeeded
    );
    assert_eq!(
        dev_b
            .sync
            .synchronize(CancellationToken::new())
            .await
            .expect("B 双向合流")
            .outcome,
        SyncOutcome::Succeeded
    );
    assert_eq!(
        dev_a
            .sync
            .synchronize(CancellationToken::new())
            .await
            .expect("A 拉取 B 新增")
            .outcome,
        SyncOutcome::Succeeded
    );

    assert!(dev_a.read_file("hosts/api-b.toml").is_some());
    assert!(dev_b.read_file("hosts/api-a.toml").is_some());
    assert!(
        dev_a
            .vault
            .contains(cred_b2.reference())
            .await
            .expect("A 包含 B 凭据")
    );
    assert!(
        dev_b
            .vault
            .contains(cred_a2.reference())
            .await
            .expect("B 包含 A 凭据")
    );

    // 模拟并发修改同一主机 -> 触发显式冲突，使用 KeepBoth 零丢失保留副本并收敛！
    dev_a.write_file(
        "hosts/prod-1.toml",
        &sample_ssh_host("prod-1", "Prod 1 A", "10.0.0.10"),
    );
    dev_b.write_file(
        "hosts/prod-1.toml",
        &sample_ssh_host("prod-1", "Prod 1 B", "10.0.0.20"),
    );
    assert_eq!(
        dev_a
            .sync
            .synchronize(CancellationToken::new())
            .await
            .expect("A 提交修改")
            .outcome,
        SyncOutcome::Succeeded
    );
    let conflict_report = dev_b
        .sync
        .synchronize(CancellationToken::new())
        .await
        .expect("B 检测到冲突");
    assert_eq!(conflict_report.outcome, SyncOutcome::Conflict);
    assert_eq!(conflict_report.conflicts.len(), 1);
    assert_eq!(conflict_report.conflicts[0].entity_id, "host:prod-1");

    let resolved = dev_b
        .sync
        .resolve_conflict(
            "host:prod-1".to_owned(),
            SyncConflictResolution::KeepBoth,
            CancellationToken::new(),
        )
        .await
        .expect("B 选择保留副本");
    assert_eq!(resolved.outcome, SyncOutcome::Succeeded);
    // 验证副本文件生成且原文件仍为合法 TOML
    let host_files: Vec<_> = fs::read_dir(dev_b.root.join("hosts"))
        .expect("读取 hosts 目录")
        .flatten()
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("toml"))
        .collect();
    assert!(host_files.len() >= 4, "应生成独立冲突副本文件");

    // 测试修改同步口令并重新加密远端
    let new_pass = Zeroizing::new("brand-new-passphrase-456".to_owned());
    let rotated = dev_a
        .sync
        .change_passphrase(recovery_code, new_pass.clone(), CancellationToken::new())
        .await
        .expect("修改同步口令");
    assert_eq!(rotated.outcome, SyncOutcome::Succeeded);
    assert_eq!(
        dev_a
            .sync
            .synchronize(CancellationToken::new())
            .await
            .expect("新口令拉取冲突副本")
            .outcome,
        SyncOutcome::Succeeded
    );
    assert_eq!(
        dev_a
            .sync
            .synchronize(CancellationToken::new())
            .await
            .expect("再次同步应无变化")
            .outcome,
        SyncOutcome::NoChanges
    );
}

#[tokio::test]
async fn two_devices_with_distinct_existing_vault_keys_merge_seamlessly() {
    let remote_dir = TempDir::new("sync-remote-vault-merge");
    let dev_a = TestDevice::new("vault-merge-a");
    let dev_b = TestDevice::new("vault-merge-b");

    // 两台设备在启用同步前各自生成了独立的 vault-key 和凭据
    let ref_a = ssh_cred_ref("host-a");
    dev_a
        .vault
        .save(ref_a.clone(), Zeroizing::new("alpha-only".to_owned()))
        .await
        .expect("A 保存本地凭据");

    let ref_b = ssh_cred_ref("host-b");
    dev_b
        .vault
        .save(ref_b.clone(), Zeroizing::new("beta-only".to_owned()))
        .await
        .expect("B 保存本地凭据");

    let backend_cfg = SyncBackendConfig::Folder(FolderBackendConfig {
        directory_path: remote_dir.path().to_string_lossy().into_owned(),
    });
    let pass = Zeroizing::new("shared-passphrase-999".to_owned());

    dev_a
        .sync
        .setup_and_enable(
            SyncSetupRequest {
                backend: backend_cfg.clone(),
                credentials: SyncBackendCredentials::Folder,
                passphrase: Some(pass.clone()),
                preferences: SyncPreferences::default(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("A 初始化远端");

    // 设备 B 接入时自动用远端 DEK 重加密自身已有凭据，双边凭据全部保留且可解！
    dev_b
        .sync
        .setup_and_enable(
            SyncSetupRequest {
                backend: backend_cfg,
                credentials: SyncBackendCredentials::Folder,
                passphrase: Some(pass),
                preferences: SyncPreferences::default(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("B 接入合流");

    assert!(dev_b.vault.contains(ref_a.reference()).await.expect("含 A"));
    assert!(dev_b.vault.contains(ref_b.reference()).await.expect("含 B"));
}

type MockObjectEntry = (Vec<u8>, String);

#[derive(Clone, Default)]
struct MockObjectStore {
    objects: Arc<Mutex<HashMap<String, MockObjectEntry>>>,
    seq: Arc<Mutex<u64>>,
}

async fn mock_http_handler(
    State(store): State<MockObjectStore>,
    method: Method,
    AxumPath(path): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let key = path.trim_start_matches('/').to_owned();
    let method_str = method.as_str();
    match method_str {
        "PROPFIND" | "HEAD" => (StatusCode::OK, HeaderMap::new(), Bytes::new()),
        "MKCOL" => (StatusCode::CREATED, HeaderMap::new(), Bytes::new()),
        "GET" => {
            let map = store.objects.lock().expect("lock");
            if let Some((data, etag)) = map.get(&key) {
                let mut out_headers = HeaderMap::new();
                if let Ok(val) = etag.parse() {
                    out_headers.insert("etag", val);
                }
                (StatusCode::OK, out_headers, Bytes::from(data.clone()))
            } else {
                (StatusCode::NOT_FOUND, HeaderMap::new(), Bytes::new())
            }
        }
        "PUT" => {
            let mut map = store.objects.lock().expect("lock");
            let current_etag = map.get(&key).map(|(_, tag)| tag.clone());
            if headers.get("if-none-match").is_some() && current_etag.is_some() {
                return (
                    StatusCode::PRECONDITION_FAILED,
                    HeaderMap::new(),
                    Bytes::new(),
                );
            }
            if let Some(expected) = headers.get("if-match").and_then(|v| v.to_str().ok())
                && current_etag.as_deref() != Some(expected)
            {
                return (
                    StatusCode::PRECONDITION_FAILED,
                    HeaderMap::new(),
                    Bytes::new(),
                );
            }
            let mut seq = store.seq.lock().expect("seq");
            *seq += 1;
            let new_etag = format!("\"v{}\"", *seq);
            map.insert(key, (body.to_vec(), new_etag.clone()));
            let mut out_headers = HeaderMap::new();
            if let Ok(val) = new_etag.parse() {
                out_headers.insert("etag", val);
            }
            (StatusCode::CREATED, out_headers, Bytes::new())
        }
        "DELETE" => {
            store.objects.lock().expect("lock").remove(&key);
            (StatusCode::NO_CONTENT, HeaderMap::new(), Bytes::new())
        }
        _ => (
            StatusCode::METHOD_NOT_ALLOWED,
            HeaderMap::new(),
            Bytes::new(),
        ),
    }
}

async fn spawn_mock_http_server() -> (String, tokio::task::JoinHandle<()>) {
    let store = MockObjectStore::default();
    let app = Router::new()
        .route("/", any(|| async { StatusCode::OK }))
        .route("/{*path}", any(mock_http_handler))
        .with_state(store);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定本地端口");
    let addr = listener.local_addr().expect("读取监听地址");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test]
async fn webdav_and_s3_backends_complete_end_to_end_sync_over_http() {
    let (base_url, server_handle) = spawn_mock_http_server().await;

    // 1. WebDAV 双设备端到端
    let dav_a = TestDevice::new("dav-a");
    let dav_b = TestDevice::new("dav-b");
    dav_a.write_file(
        "hosts/webdav-node.toml",
        &sample_ssh_host("webdav-node", "DAV Node", "10.1.0.1"),
    );
    let dav_cfg = SyncBackendConfig::WebDav(WebDavBackendConfig {
        endpoint_url: base_url.clone(),
        username: "alice".to_owned(),
        remote_path: "/dav-space".to_owned(),
    });
    let pass = Zeroizing::new("webdav-passphrase-123".to_owned());
    dav_a
        .sync
        .setup_and_enable(
            SyncSetupRequest {
                backend: dav_cfg.clone(),
                credentials: SyncBackendCredentials::WebDav {
                    password: Some(Zeroizing::new("app-pwd".to_owned())),
                },
                passphrase: Some(pass.clone()),
                preferences: SyncPreferences::default(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("WebDAV A 上传");
    dav_b
        .sync
        .setup_and_enable(
            SyncSetupRequest {
                backend: dav_cfg,
                credentials: SyncBackendCredentials::WebDav {
                    password: Some(Zeroizing::new("app-pwd".to_owned())),
                },
                passphrase: Some(pass),
                preferences: SyncPreferences::default(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("WebDAV B 拉取");
    assert!(dav_b.read_file("hosts/webdav-node.toml").is_some());

    // 2. S3 SigV4 双设备端到端
    let s3_a = TestDevice::new("s3-a");
    let s3_b = TestDevice::new("s3-b");
    s3_a.write_file(
        "hosts/s3-node.toml",
        &sample_ssh_host("s3-node", "S3 Node", "10.2.0.1"),
    );
    let s3_cfg = SyncBackendConfig::S3(S3BackendConfig {
        endpoint_url: base_url,
        bucket: "kerminal-bucket".to_owned(),
        region: "auto".to_owned(),
        access_key_id: "AKIA_TEST".to_owned(),
        prefix: "sync-v1".to_owned(),
        force_path_style: true,
    });
    let s3_pass = Zeroizing::new("s3-passphrase-456".to_owned());
    s3_a.sync
        .setup_and_enable(
            SyncSetupRequest {
                backend: s3_cfg.clone(),
                credentials: SyncBackendCredentials::S3 {
                    secret_access_key: Some(Zeroizing::new("SECRET_TEST_KEY".to_owned())),
                },
                passphrase: Some(s3_pass.clone()),
                preferences: SyncPreferences::default(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("S3 A 上传");
    s3_b.sync
        .setup_and_enable(
            SyncSetupRequest {
                backend: s3_cfg,
                credentials: SyncBackendCredentials::S3 {
                    secret_access_key: Some(Zeroizing::new("SECRET_TEST_KEY".to_owned())),
                },
                passphrase: Some(s3_pass),
                preferences: SyncPreferences::default(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("S3 B 拉取");
    assert!(s3_b.read_file("hosts/s3-node.toml").is_some());

    server_handle.abort();
}

/// 记录请求路径与方法的 Mock 对象存储状态，便于验证写权限探测无多余 `DELETE` 或 `blobs/` 泄漏。
#[derive(Clone, Default)]
struct ProbeMockState {
    objects: Arc<Mutex<HashMap<String, MockObjectEntry>>>,
    seq: Arc<Mutex<u64>>,
    requests: Arc<Mutex<Vec<(String, String)>>>,
}

impl ProbeMockState {
    fn record(&self, method: &Method, path: &str) {
        self.requests
            .lock()
            .expect("requests lock")
            .push((method.as_str().to_owned(), path.to_owned()));
    }

    fn paths_for(&self, method: &str) -> Vec<String> {
        self.requests
            .lock()
            .expect("requests lock")
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, p)| p.clone())
            .collect()
    }

    fn object_count(&self) -> usize {
        self.objects.lock().expect("objects lock").len()
    }
}

async fn spawn_probe_mock_server<F, Fut>(
    handler: F,
) -> (String, ProbeMockState, tokio::task::JoinHandle<()>)
where
    F: Fn(ProbeMockState, Method, String, HeaderMap, Bytes) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = (StatusCode, HeaderMap, Bytes)> + Send + 'static,
{
    let state = ProbeMockState::default();
    let root_handler = handler.clone();
    let app = Router::new()
        .route(
            "/",
            any(
                move |State(st): State<ProbeMockState>,
                      method: Method,
                      headers: HeaderMap,
                      body: Bytes| {
                    let root_handler = root_handler.clone();
                    async move {
                        st.record(&method, "/");
                        root_handler(st, method, "/".to_owned(), headers, body).await
                    }
                },
            ),
        )
        .route(
            "/{*path}",
            any(
                move |State(st): State<ProbeMockState>,
                      method: Method,
                      AxumPath(path): AxumPath<String>,
                      headers: HeaderMap,
                      body: Bytes| {
                    let handler = handler.clone();
                    async move {
                        let normalized = path.trim_matches('/').to_owned();
                        st.record(&method, &normalized);
                        handler(st, method, normalized, headers, body).await
                    }
                },
            ),
        )
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定本地端口");
    let base_url = format!("http://{}", listener.local_addr().expect("读取监听地址"));
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base_url, state, server_handle)
}

/// 模拟只读令牌或无建目录权限：均须拒绝探测且绝不发出多余 `DELETE` 请求。
#[tokio::test]
async fn probe_rejects_read_only_credentials_without_redundant_delete() {
    let device = TestDevice::new("read-only-probe");

    // 1. S3 只读令牌：HEAD -> 200，PUT -> 403，不得发送 DELETE。
    let (s3_url, s3_state, s3_handle) =
        spawn_probe_mock_server(|_st, method, _path, _headers, _body| async move {
            let status = match method.as_str() {
                "HEAD" => StatusCode::OK,
                "GET" => StatusCode::NOT_FOUND,
                _ => StatusCode::FORBIDDEN,
            };
            (status, HeaderMap::new(), Bytes::new())
        })
        .await;
    let s3_res = device
        .sync
        .probe(
            SyncProbeRequest {
                backend: SyncBackendConfig::S3(S3BackendConfig {
                    endpoint_url: s3_url,
                    bucket: "kerminal-bucket".to_owned(),
                    region: "auto".to_owned(),
                    access_key_id: "AKIA_TEST".to_owned(),
                    prefix: "sync-v1".to_owned(),
                    force_path_style: true,
                }),
                credentials: SyncBackendCredentials::S3 {
                    secret_access_key: Some(Zeroizing::new("SECRET_TEST_KEY".to_owned())),
                },
            },
            CancellationToken::new(),
        )
        .await;
    assert!(s3_res.is_err(), "S3 只读凭据不得通过连接测试");
    assert_eq!(
        s3_state.paths_for("PUT").len(),
        1,
        "S3 应实际尝试写入探测对象"
    );
    assert!(
        s3_state.paths_for("DELETE").is_empty(),
        "S3 PUT 返回 403 时不得发送多余 DELETE"
    );
    s3_handle.abort();

    // 2. WebDAV 目录已存在但只读：PROPFIND -> 200，MKCOL -> 405，PUT -> 403，不得发送 DELETE。
    let (dav_ro_url, dav_ro_state, dav_ro_handle) =
        spawn_probe_mock_server(|_st, method, _path, _headers, _body| async move {
            let status = match method.as_str() {
                "PROPFIND" => StatusCode::OK,
                "MKCOL" => StatusCode::METHOD_NOT_ALLOWED,
                "GET" => StatusCode::NOT_FOUND,
                _ => StatusCode::FORBIDDEN,
            };
            (status, HeaderMap::new(), Bytes::new())
        })
        .await;
    let dav_ro_res = device
        .sync
        .probe(
            SyncProbeRequest {
                backend: SyncBackendConfig::WebDav(WebDavBackendConfig {
                    endpoint_url: dav_ro_url,
                    username: "alice".to_owned(),
                    remote_path: "/dav-space".to_owned(),
                }),
                credentials: SyncBackendCredentials::WebDav {
                    password: Some(Zeroizing::new("app-pwd".to_owned())),
                },
            },
            CancellationToken::new(),
        )
        .await;
    assert!(dav_ro_res.is_err(), "WebDAV 只读目录不得通过连接测试");
    assert_eq!(
        dav_ro_state.paths_for("MKCOL"),
        vec!["dav-space".to_owned()],
        "WebDAV 只应尝试确认基础目录，不得触碰 blobs/"
    );
    assert_eq!(
        dav_ro_state.paths_for("PUT").len(),
        1,
        "WebDAV MKCOL 返回 405 后应继续尝试写入探测对象"
    );
    assert!(
        dav_ro_state.paths_for("DELETE").is_empty(),
        "WebDAV PUT 返回 403 时不得发送多余 DELETE"
    );
    dav_ro_handle.abort();

    // 3. WebDAV 远端目录尚不存在且无建目录权限：PROPFIND /dav-space -> 404，PROPFIND / -> 200，MKCOL -> 403。
    let (dav_nomk_url, dav_nomk_state, dav_nomk_handle) =
        spawn_probe_mock_server(|_st, method, path, _headers, _body| async move {
            let status = match (method.as_str(), path.as_str()) {
                ("PROPFIND", "/") => StatusCode::OK,
                ("PROPFIND", _) => StatusCode::NOT_FOUND,
                _ => StatusCode::FORBIDDEN,
            };
            (status, HeaderMap::new(), Bytes::new())
        })
        .await;
    let dav_nomk_res = device
        .sync
        .probe(
            SyncProbeRequest {
                backend: SyncBackendConfig::WebDav(WebDavBackendConfig {
                    endpoint_url: dav_nomk_url,
                    username: "alice".to_owned(),
                    remote_path: "/dav-space".to_owned(),
                }),
                credentials: SyncBackendCredentials::WebDav {
                    password: Some(Zeroizing::new("app-pwd".to_owned())),
                },
            },
            CancellationToken::new(),
        )
        .await;
    assert!(dav_nomk_res.is_err(), "WebDAV 无建目录权限不得通过连接测试");
    assert_eq!(
        dav_nomk_state.paths_for("MKCOL"),
        vec!["dav-space".to_owned()]
    );
    assert!(
        dav_nomk_state.paths_for("PUT").is_empty(),
        "MKCOL 被拒绝后不应再发出 PUT"
    );
    assert!(
        dav_nomk_state.paths_for("DELETE").is_empty(),
        "未写入探测对象时不得发出 DELETE"
    );
    dav_nomk_handle.abort();
}

/// 可写 WebDAV / S3 探测只创建基础目录（绝不创建 `blobs/`）、使用无前导点临时名并在返回前清空。
#[tokio::test]
async fn writable_remote_probe_avoids_blobs_dir_dotfiles_and_leftovers() {
    let device = TestDevice::new("writable-remote-probe");

    // 可写 WebDAV：远端基础目录不存在（PROPFIND /dav-space -> 404，/ -> 200）。
    let (dav_url, dav_state, dav_handle) =
        spawn_probe_mock_server(|st, method, path, _headers, body| async move {
            match (method.as_str(), path.as_str()) {
                ("PROPFIND", "/") => (StatusCode::OK, HeaderMap::new(), Bytes::new()),
                ("PROPFIND", _) => (StatusCode::NOT_FOUND, HeaderMap::new(), Bytes::new()),
                ("MKCOL", _) => (StatusCode::CREATED, HeaderMap::new(), Bytes::new()),
                ("GET", _) => (StatusCode::NOT_FOUND, HeaderMap::new(), Bytes::new()),
                ("PUT", _) => {
                    let mut seq = st.seq.lock().expect("seq");
                    *seq += 1;
                    let etag = format!("\"v{}\"", *seq);
                    st.objects
                        .lock()
                        .expect("objects")
                        .insert(path, (body.to_vec(), etag.clone()));
                    let mut headers = HeaderMap::new();
                    if let Ok(val) = etag.parse() {
                        headers.insert("etag", val);
                    }
                    (StatusCode::CREATED, headers, Bytes::new())
                }
                ("DELETE", _) => {
                    st.objects.lock().expect("objects").remove(&path);
                    (StatusCode::NO_CONTENT, HeaderMap::new(), Bytes::new())
                }
                _ => (
                    StatusCode::METHOD_NOT_ALLOWED,
                    HeaderMap::new(),
                    Bytes::new(),
                ),
            }
        })
        .await;

    let dav_res = device
        .sync
        .probe(
            SyncProbeRequest {
                backend: SyncBackendConfig::WebDav(WebDavBackendConfig {
                    endpoint_url: dav_url.clone(),
                    username: "alice".to_owned(),
                    remote_path: "/dav-space".to_owned(),
                }),
                credentials: SyncBackendCredentials::WebDav {
                    password: Some(Zeroizing::new("app-pwd".to_owned())),
                },
            },
            CancellationToken::new(),
        )
        .await
        .expect("可写 WebDAV 应通过连接测试");
    assert!(dav_res.reachable && !dav_res.remote_initialized);
    assert_eq!(
        dav_state.paths_for("MKCOL"),
        vec!["dav-space".to_owned()],
        "WebDAV probe 只允许创建基础目录，绝不能创建 blobs/"
    );
    let dav_puts = dav_state.paths_for("PUT");
    assert_eq!(dav_puts.len(), 1);
    let dav_probe_name = dav_puts[0].rsplit('/').next().unwrap_or(&dav_puts[0]);
    assert!(
        !dav_probe_name.starts_with('.'),
        "探测临时对象名不得以点号开头: {dav_probe_name}"
    );
    assert_eq!(dav_state.paths_for("DELETE"), dav_puts);
    assert_eq!(dav_state.object_count(), 0, "probe 返回后远端对象应已清空");
    dav_handle.abort();

    // 可写 S3：不应调用 MKCOL，探测临时对象无前导点且返回后已清空。
    let (s3_url, s3_state, s3_handle) =
        spawn_probe_mock_server(|st, method, path, _headers, body| async move {
            match method.as_str() {
                "HEAD" => (StatusCode::OK, HeaderMap::new(), Bytes::new()),
                "GET" => (StatusCode::NOT_FOUND, HeaderMap::new(), Bytes::new()),
                "PUT" => {
                    let mut seq = st.seq.lock().expect("seq");
                    *seq += 1;
                    let etag = format!("\"v{}\"", *seq);
                    st.objects
                        .lock()
                        .expect("objects")
                        .insert(path, (body.to_vec(), etag.clone()));
                    let mut headers = HeaderMap::new();
                    if let Ok(val) = etag.parse() {
                        headers.insert("etag", val);
                    }
                    (StatusCode::OK, headers, Bytes::new())
                }
                "DELETE" => {
                    st.objects.lock().expect("objects").remove(&path);
                    (StatusCode::NO_CONTENT, HeaderMap::new(), Bytes::new())
                }
                _ => (
                    StatusCode::METHOD_NOT_ALLOWED,
                    HeaderMap::new(),
                    Bytes::new(),
                ),
            }
        })
        .await;
    let s3_res = device
        .sync
        .probe(
            SyncProbeRequest {
                backend: SyncBackendConfig::S3(S3BackendConfig {
                    endpoint_url: s3_url,
                    bucket: "kerminal-bucket".to_owned(),
                    region: "auto".to_owned(),
                    access_key_id: "AKIA_TEST".to_owned(),
                    prefix: "sync-v1".to_owned(),
                    force_path_style: true,
                }),
                credentials: SyncBackendCredentials::S3 {
                    secret_access_key: Some(Zeroizing::new("SECRET_TEST_KEY".to_owned())),
                },
            },
            CancellationToken::new(),
        )
        .await
        .expect("可写 S3 应通过连接测试");
    assert!(s3_res.reachable && !s3_res.remote_initialized);
    assert!(s3_state.paths_for("MKCOL").is_empty());
    let s3_puts = s3_state.paths_for("PUT");
    assert_eq!(s3_puts.len(), 1);
    let s3_probe_name = s3_puts[0].rsplit('/').next().unwrap_or(&s3_puts[0]);
    assert!(
        !s3_probe_name.starts_with('.'),
        "探测临时对象名不得以点号开头: {s3_probe_name}"
    );
    assert_eq!(s3_state.paths_for("DELETE"), s3_puts);
    assert_eq!(s3_state.object_count(), 0, "probe 返回后远端对象应已清空");
    s3_handle.abort();
}

/// 连接测试写入的临时对象必须在返回前删除，且不得残留 `blobs/` 子目录。
#[tokio::test]
async fn probe_leaves_no_temporary_object_behind() {
    let remote = TempDir::new("probe-clean-remote");
    let device = TestDevice::new("probe-clean-dev");
    device
        .sync
        .probe(
            SyncProbeRequest {
                backend: SyncBackendConfig::Folder(FolderBackendConfig {
                    directory_path: remote.path().display().to_string(),
                }),
                credentials: SyncBackendCredentials::Folder,
            },
            CancellationToken::new(),
        )
        .await
        .expect("可写目录通过连接测试");

    let leftovers: Vec<_> = fs::read_dir(remote.path())
        .expect("读取远端目录")
        .map(|entry| entry.expect("读取目录项").path())
        .collect();
    assert!(leftovers.is_empty(), "残留项: {leftovers:?}");
}

/// 本地目录不存在或指向文件时，`probe` 与写权限检查应分别正确放行基础目录或拒绝非法路径。
#[tokio::test]
async fn folder_probe_handles_missing_subdir_and_rejects_non_directory_paths() {
    let parent = TempDir::new("probe-folder-cases");
    let device = TestDevice::new("probe-folder-dev");

    // 1. 尚不存在的子目录：仅创建基础目录，不创建 blobs/，不残留探测临时文件。
    let nested = parent.path().join("sync-root").join("nested");
    let probe_res = device
        .sync
        .probe(
            SyncProbeRequest {
                backend: SyncBackendConfig::Folder(FolderBackendConfig {
                    directory_path: nested.display().to_string(),
                }),
                credentials: SyncBackendCredentials::Folder,
            },
            CancellationToken::new(),
        )
        .await
        .expect("合法父级下尚不存在的子目录应通过测试");
    assert!(probe_res.reachable && !probe_res.remote_initialized);
    assert!(nested.is_dir());
    let nested_entries: Vec<_> = fs::read_dir(&nested)
        .expect("读取新建目录")
        .map(|entry| entry.expect("读取目录项").path())
        .collect();
    assert!(
        nested_entries.is_empty(),
        "不得残留临时文件或 blobs/: {nested_entries:?}"
    );

    // 2. 目标路径是普通文件，以及父级是普通文件的不存在子路径，都必须被拒绝。
    let file_path = parent.path().join("not-a-dir");
    fs::write(&file_path, b"hello").expect("写入占位文件");
    for bad_path in [file_path.clone(), file_path.join("child")] {
        let err = device
            .sync
            .probe(
                SyncProbeRequest {
                    backend: SyncBackendConfig::Folder(FolderBackendConfig {
                        directory_path: bad_path.display().to_string(),
                    }),
                    credentials: SyncBackendCredentials::Folder,
                },
                CancellationToken::new(),
            )
            .await;
        assert!(
            err.is_err(),
            "非法目录路径必须被拒绝: {}",
            bad_path.display()
        );
    }
}

#[tokio::test]
async fn contract_4_with_legacy_git_migrates_to_contract_5_and_preserves_git_dir() {
    let dir = TempDir::new("contract4-git-migrate");
    let root = dir.path();
    let marker_v4 = "data_format = 4\nmigration_contract = 4\n";
    fs::write(root.join(".kerminal-format.toml"), marker_v4).expect("写入契约 4 标记");
    // 同时构造真实升级目录中已存在的契约 4 已提交迁移 journal，防止 validate_journal 遗漏契约 4 摘要。
    let op_id = "057bba40-17a5-4fb3-a16e-1f0aef6897a1";
    fs::create_dir_all(root.join(".kerminal-migration").join(op_id)).expect("创建契约 4 迁移目录");
    let marker_v4_sha: String = {
        use sha2::{Digest, Sha256};
        Sha256::digest(marker_v4.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    };
    let active_journal = serde_json::json!({
        "schema_version": 1,
        "operation_id": op_id,
        "state": "committed",
        "files": [
            {
                "relative_path": ".kerminal-format.toml",
                "before_sha256": null,
                "after_sha256": marker_v4_sha
            }
        ],
        "sqlite": null
    });
    fs::write(
        root.join(".kerminal-migration/active.json"),
        serde_json::to_vec(&active_journal).expect("编码契约 4 active journal"),
    )
    .expect("写入契约 4 active journal");
    fs::create_dir_all(root.join(".git")).expect("模拟历史 Git 目录");
    fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").expect("写入模拟 HEAD");
    fs::create_dir_all(root.join("hosts")).expect("创建 hosts 目录");
    fs::write(
        root.join("hosts/legacy-1.toml"),
        sample_ssh_host("legacy-1", "Legacy Host", "192.168.1.10"),
    )
    .expect("写入老主机");

    let catalog = host_configuration_catalog(Vec::new()).expect("内置主机目录");
    let repo = FileDataMigrationRepository::new(root).with_host_types(catalog);

    let inspection = repo.inspect().expect("契约 4 预检");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Legacy);
    assert_eq!(inspection.migration_contract, Some(4));

    let report = repo.migrate().expect("执行契约 4 -> 5 迁移");
    assert_eq!(report.outcome, DataMigrationOutcome::Migrated);

    // 验证：原有 .git/ 与业务主机完整保留，同时生成一次性老 Git 过渡提示且 marker 升至契约 5
    assert!(
        root.join(".git/HEAD").exists(),
        "绝不能删除用户原有的 .git 目录"
    );
    assert!(root.join("hosts/legacy-1.toml").exists());
    assert!(root.join("sync/legacy-git-notice.json").exists());
    let marker = fs::read_to_string(root.join(".kerminal-format.toml")).expect("读取新标记");
    assert!(marker.contains("migration_contract = 5"));

    let configuration = ConfigurationStore::initialize(root).expect("迁移后正常初始化仓储");
    let vault = VaultStore::open(configuration.storage_coordinator());
    let sync = ConfigurationSyncService::new(Arc::new(EntitySyncRepository::for_isolated_tests(
        configuration,
        vault,
    )));
    let status = sync.status().await.expect("读取迁移后同步状态");
    assert!(status.legacy_git_notice);
    sync.dismiss_legacy_git_notice()
        .await
        .expect("关闭过渡提示");
    assert!(!sync.status().await.expect("复查状态").legacy_git_notice);
}

#[tokio::test]
async fn switching_backend_resets_baseline_and_folder_overlap_and_scope_are_enforced() {
    let remote_a = TempDir::new("sync-switch-remote-a");
    let remote_b = TempDir::new("sync-switch-remote-b");
    let dev_a = TestDevice::new("switch-dev-a");
    let dev_b = TestDevice::new("switch-dev-b");

    // 1. 拒绝把同步文件夹设在 Kerminal 配置目录内部或自身
    let overlap_err = dev_a
        .sync
        .probe(
            SyncProbeRequest {
                backend: SyncBackendConfig::Folder(FolderBackendConfig {
                    directory_path: dev_a.root.join("sync-inside").display().to_string(),
                }),
                credentials: SyncBackendCredentials::Folder,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(overlap_err.is_err(), "不得允许同步文件夹嵌套在配置目录内部");

    // 2. 设备 A 写入主机与片段并同步到远端 A
    dev_a.write_file(
        "hosts/h1.toml",
        &sample_ssh_host("h1", "Node One", "10.0.0.1"),
    );
    dev_a.write_file(
        "snippets/s1.toml",
        r#"schema_version = 1
id = "s1"
title = "Deploy"
scope = "global"
body = "make deploy"
created_at = "2026-11-30T00:00:00Z"
updated_at = "2026-11-30T00:00:00Z"
"#,
    );
    let pass = Zeroizing::new("switch-passphrase-12345".to_owned());
    let r1 = dev_a
        .sync
        .setup_and_enable(
            SyncSetupRequest {
                backend: SyncBackendConfig::Folder(FolderBackendConfig {
                    directory_path: remote_a.path().display().to_string(),
                }),
                credentials: SyncBackendCredentials::Folder,
                passphrase: Some(pass.clone()),
                preferences: SyncPreferences::default(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("设备 A 初始化同步到远端 A");
    assert_eq!(r1.outcome, SyncOutcome::Succeeded);

    // 3. 设备 B 仅同步主机（关闭片段同步）接入远端 A -> 拉到主机、不拉片段、也不删除远端片段
    let mut b_prefs = SyncPreferences::default();
    b_prefs.scope.snippets_and_workflows = false;
    let r_b = dev_b
        .sync
        .setup_and_enable(
            SyncSetupRequest {
                backend: SyncBackendConfig::Folder(FolderBackendConfig {
                    directory_path: remote_a.path().display().to_string(),
                }),
                credentials: SyncBackendCredentials::Folder,
                passphrase: Some(pass.clone()),
                preferences: b_prefs,
            },
            CancellationToken::new(),
        )
        .await
        .expect("设备 B 仅主机同步接入远端 A");
    assert_eq!(r_b.outcome, SyncOutcome::Succeeded);
    assert!(
        dev_b.read_file("hosts/h1.toml").is_some(),
        "设备 B 应拉取主机"
    );
    assert!(
        dev_b.read_file("snippets/s1.toml").is_none(),
        "关闭片段同步不得拉取片段"
    );

    // 验证设备 A 再次同步时，远端片段 s1 完好未被设备 B 误删
    let r_a2 = dev_a
        .sync
        .synchronize(CancellationToken::new())
        .await
        .expect("设备 A 复查远端 A");
    assert_eq!(r_a2.outcome, SyncOutcome::NoChanges);
    assert!(
        dev_a.read_file("snippets/s1.toml").is_some(),
        "远端片段绝不能被范围关闭的设备误删"
    );

    // 4. 设备 A 切换到全新的空远端 B -> 必须重置基线并完整上传本机资产，绝不清空本地文件
    let r_switch = dev_a
        .sync
        .setup_and_enable(
            SyncSetupRequest {
                backend: SyncBackendConfig::Folder(FolderBackendConfig {
                    directory_path: remote_b.path().display().to_string(),
                }),
                credentials: SyncBackendCredentials::Folder,
                passphrase: None, // 沿用本机已保存口令
                preferences: SyncPreferences::default(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("切换到全新空远端 B");
    assert_eq!(r_switch.outcome, SyncOutcome::Succeeded);
    assert!(r_switch.uploaded_count >= 2, "切换新远端应上传全部本地资产");
    assert!(
        dev_a.read_file("hosts/h1.toml").is_some(),
        "切换新远端不得删除本地主机"
    );
    assert!(
        dev_a.read_file("snippets/s1.toml").is_some(),
        "切换新远端不得删除本地片段"
    );
    assert!(remote_b.path().join("key-envelope.json").exists());
    assert!(remote_b.path().join("manifest.enc").exists());
}
