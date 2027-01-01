//! 插件宿主应用适配的身份、脱敏、取消与事件回归。
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    future::Future,
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor, PublicErrorCode,
    connections::{self, ConnectionIntent},
    files::{FileAccessProvider, FileBookmarkRepository, FileService},
    mcp_runtime::{McpRuntimeControl, McpRuntimeSnapshot, McpRuntimeState},
    operations::{
        PortForwardDefinition, PortForwardDefinitionRepository, PortForwardRuntime,
        PortForwardRuntimeHandle, PortForwardService,
    },
    plugin_host_api::{
        PluginEventSubscriptions, PluginHostApiService, PluginHostSummary, PluginHostsPort,
        PluginUiPort, PluginWorkspaceContextPort, PluginWorkspaceContextSummary,
        host_api_method_supported, parse_plugin_session_owner, plugin_session_owner,
        validate_external_browser_url,
    },
    plugin_ports::{
        ExternalBrowserPort, PluginHostApi, PluginHostError, PluginHostRouter,
        PluginProcessMessage, PluginProcessPort, PluginRuntime, PluginViewIdentity, PreparedPlugin,
    },
    plugin_runtime::{PluginRuntimeDescriptor, PluginRuntimeService},
    plugin_settings::{
        PluginSecretRepository, PluginSettingsRepository, PluginSettingsService,
        PluginStateRepository, StoredPluginSettings,
    },
    preferences::settings::McpBindMode,
    sessions::{
        CreateSessionRequest, PlainTextSnapshot, PlainTextSnapshotRequest, RenderSnapshot,
        RenderSnapshotRequest, ScrollRequest, SessionChange, SessionChangeKind, SessionDeadline,
        SessionFilter, SessionRuntimeMetadata, SessionService, SessionSubscription,
        ShellCommandOutcome, ShellCommandRequest, TerminalInputEvent, TerminalPalette,
        TerminalSearchRequest, TerminalSearchResult, TerminalSelection, UiCommandLineRequest,
        UiSessionBinding,
    },
};
use kerminal_domain::{
    connections::{ConnectionCapabilities, RemoteProtocol, RemoteShellDialect},
    files::{
        BookmarkTarget, DeleteTargetKind, DirectoryListing, FileBookmark, FileEndpoint, FileEntry,
        FileEntryKind, FilePreview, FileRevision, LineEnding, RemotePath, TextDocument,
        WriteTextRequest, WriteTextResult, WriteTextStrategy,
    },
    identity::{HostId, PaneId, SessionId, TabId},
    operations::ForwardEndpoint,
    plugins::{PluginId, PluginRuntimeState, PluginVersion},
    preferences::ConfigRevision,
    sessions::{SessionInfo, SessionLifecycle, SessionOwner, SessionTarget, TerminalSize},
};
use kerminal_plugin_protocol::{
    ConfigurationSchema, ManifestPolicy, ValidatedPackage, error_code, parse_manifest,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

#[derive(Default)]
struct MemoryStore {
    settings: Mutex<BTreeMap<PluginId, Value>>,
    states: Mutex<BTreeMap<PluginId, Value>>,
    secrets: Mutex<BTreeMap<(PluginId, String), String>>,
}

#[async_trait]
impl PluginSettingsRepository for MemoryStore {
    /// 配置快照按插件独立取出，便于验证 schema 与身份配对。
    async fn load(
        &self,
        plugin: &PluginId,
        _: CancellationToken,
    ) -> AppResult<StoredPluginSettings> {
        Ok(StoredPluginSettings {
            values: self.settings.lock().unwrap().get(plugin).cloned(),
            revision: None,
        })
    }
    /// 本用例只覆盖运行时读取，拒绝意外写入而非伪造提交。
    async fn save(
        &self,
        _: &PluginId,
        _: Value,
        _: Option<ConfigRevision>,
        _: CancellationToken,
    ) -> AppResult<ConfigRevision> {
        Err(AppError::unsupported("测试不支持设置写入"))
    }
    /// 本用例不触发删除设置，防止遗漏的调用被误当作成功。
    async fn delete(
        &self,
        _: &PluginId,
        _: Option<ConfigRevision>,
        _: CancellationToken,
    ) -> AppResult<Option<ConfigRevision>> {
        Err(AppError::unsupported("测试不支持设置删除"))
    }
}

#[async_trait]
impl PluginStateRepository for MemoryStore {
    /// 不存在的状态保持缺失，避免测试依赖伪造默认值。
    async fn get(&self, plugin: &PluginId, _: CancellationToken) -> AppResult<Option<Value>> {
        Ok(self.states.lock().unwrap().get(plugin).cloned())
    }
    /// 状态只按已验证插件身份写入，不接收外部路径。
    async fn set(&self, plugin: &PluginId, state: Value, _: CancellationToken) -> AppResult<()> {
        self.states.lock().unwrap().insert(plugin.clone(), state);
        Ok(())
    }
    /// 清理仅删除测试目标的命名空间。
    async fn delete_data(&self, plugin: &PluginId, _: CancellationToken) -> AppResult<()> {
        self.states.lock().unwrap().remove(plugin);
        Ok(())
    }
}

#[async_trait]
impl PluginSecretRepository for MemoryStore {
    /// 设置保存不在这些运行时用例中，不能静默模拟 Vault 写入。
    async fn create_setting(
        &self,
        _: &PluginId,
        _: &str,
        _: Zeroizing<String>,
        _: CancellationToken,
    ) -> AppResult<String> {
        Err(AppError::unsupported("测试不支持设置写入"))
    }
    /// 测试引用必须匹配插件和字段，确保脱敏检查使用真实服务的解密分支。
    async fn read_setting(
        &self,
        plugin: &PluginId,
        path: &str,
        reference: &str,
        _: CancellationToken,
    ) -> AppResult<Zeroizing<String>> {
        if reference != format!("ref:{}:{path}", plugin.as_str()) {
            return Err(AppError::invalid("引用不属于插件"));
        }
        Ok(Zeroizing::new("fixture-private-secret".into()))
    }
    /// 槽位按插件和键一起查找，模拟 Vault 的命名空间约束。
    async fn get(
        &self,
        plugin: &PluginId,
        slot: &str,
        _: CancellationToken,
    ) -> AppResult<Option<Zeroizing<String>>> {
        Ok(self
            .secrets
            .lock()
            .unwrap()
            .get(&(plugin.clone(), slot.into()))
            .cloned()
            .map(Zeroizing::new))
    }
    /// 独立保存同名槽，避免测试仅验证不同槽的隔离。
    async fn set(
        &self,
        plugin: &PluginId,
        slot: &str,
        value: Zeroizing<String>,
        _: CancellationToken,
    ) -> AppResult<()> {
        self.secrets
            .lock()
            .unwrap()
            .insert((plugin.clone(), slot.into()), value.to_string());
        Ok(())
    }
    /// 幂等删除只作用于指定插件。
    async fn delete(&self, plugin: &PluginId, slot: &str, _: CancellationToken) -> AppResult<bool> {
        Ok(self
            .secrets
            .lock()
            .unwrap()
            .remove(&(plugin.clone(), slot.into()))
            .is_some())
    }
    /// 数据清理在测试中保留其他插件的槽。
    async fn delete_all(&self, plugin: &PluginId, _: CancellationToken) -> AppResult<()> {
        self.secrets
            .lock()
            .unwrap()
            .retain(|(owner, _), _| owner != plugin);
        Ok(())
    }
}

struct Hosts;
#[async_trait]
impl PluginHostsPort for Hosts {
    /// 模拟端口只能提供类型化白名单，不暴露整个主机配置。
    async fn list(&self, _: CancellationToken) -> AppResult<Vec<PluginHostSummary>> {
        Ok(vec![PluginHostSummary {
            id: "host-1".into(),
            name: "Example".into(),
            kind: "ssh".into(),
            group_id: None,
        }])
    }
}

#[derive(Default)]
struct Ui {
    calls: Mutex<Vec<(String, Option<PluginViewIdentity>, Value)>>,
}
#[async_trait]
impl PluginUiPort for Ui {
    /// 记录可信实例与实际参数；错误注入验证动态信息不会回传插件。
    async fn invoke(
        &self,
        _: &PluginId,
        instance: Option<&PluginViewIdentity>,
        method: &str,
        params: Value,
        _: CancellationToken,
    ) -> Result<Value, PluginHostError> {
        self.calls
            .lock()
            .unwrap()
            .push((method.into(), instance.cloned(), params));
        if method == "ui.prompt" {
            return Err(PluginHostError {
                code: error_code::INTERNAL_ERROR,
                message: "private-path-and-secret".into(),
            });
        }
        Ok(json!({"accepted":true}))
    }
}

struct Process {
    states: Mutex<BTreeMap<PluginId, PluginRuntimeState>>,
    sent: Mutex<Vec<(PluginId, u64, String, Value)>>,
    changes: broadcast::Sender<PluginProcessMessage>,
    blocked_notify: Mutex<Option<PluginId>>,
    notify_attempts: Mutex<Vec<PluginId>>,
    last_wire: Mutex<Option<String>>,
}
impl Process {
    /// 模拟监督器的代次状态，与事件发送记录共用同一实例。
    fn new(ids: &[PluginId]) -> Self {
        let (changes, _) = broadcast::channel(8);
        Self {
            states: Mutex::new(
                ids.iter()
                    .cloned()
                    .map(|id| (id, PluginRuntimeState::Ready { generation: 1 }))
                    .collect(),
            ),
            sent: Mutex::new(Vec::new()),
            changes,
            blocked_notify: Mutex::new(None),
            notify_attempts: Mutex::new(Vec::new()),
            last_wire: Mutex::new(None),
        }
    }
}
#[async_trait]
impl PluginProcessPort for Process {
    /// 本测试只覆盖事件通知，不建立反向路由。
    fn register_host_router(&self, _: Weak<dyn PluginHostRouter>) -> AppResult<()> {
        Ok(())
    }
    /// 按插件读取实际模拟状态，以覆盖进程重启和插件隔离。
    fn state(&self, plugin: &PluginId) -> AppResult<PluginRuntimeState> {
        self.states
            .lock()
            .unwrap()
            .get(plugin)
            .cloned()
            .ok_or_else(|| AppError::not_found("进程不存在"))
    }
    /// 激活只返回模拟进程的就绪代次，使真实运行路由可固定视图身份。
    async fn activate(&self, plugin: &PluginId, _: Instant) -> AppResult<u64> {
        match self.state(plugin)? {
            PluginRuntimeState::Ready { generation } => Ok(generation),
            _ => Err(AppError::conflict("进程未就绪")),
        }
    }
    /// 仅模拟打开视图，其他调用显式失败，避免把意外动作误作成功。
    async fn call(
        &self,
        plugin: &PluginId,
        generation: u64,
        method: &str,
        params: Value,
        _: Instant,
        _: CancellationToken,
    ) -> AppResult<Value> {
        if self.state(plugin)? != (PluginRuntimeState::Ready { generation }) {
            return Err(AppError::conflict("代次已过期"));
        }
        if method != "view.open" {
            return Err(AppError::unsupported("测试只允许打开视图"));
        }
        *self.last_wire.lock().unwrap() = params
            .get("instance")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(json!({"data":{}}))
    }
    /// 验证通知固定在指定代次；可冻结指定接收方，检查取消是否真的停止在途广播。
    async fn notify(
        &self,
        plugin: &PluginId,
        generation: u64,
        method: &str,
        params: Value,
        _: Instant,
    ) -> AppResult<()> {
        if self.state(plugin)? != (PluginRuntimeState::Ready { generation }) {
            return Err(AppError::conflict("代次已过期"));
        }
        self.notify_attempts.lock().unwrap().push(plugin.clone());
        let blocked = self.blocked_notify.lock().unwrap().as_ref() == Some(plugin);
        if blocked {
            std::future::pending::<()>().await;
        }
        self.sent
            .lock()
            .unwrap()
            .push((plugin.clone(), generation, method.into(), params));
        Ok(())
    }
    /// 模拟进程事件流保留真实端口的订阅语义。
    fn subscribe(&self) -> broadcast::Receiver<PluginProcessMessage> {
        self.changes.subscribe()
    }
    /// 模拟进程不持有操作系统资源。
    async fn shutdown_until(&self, _: Instant) -> AppResult<()> {
        Ok(())
    }
}

/// 测试包冻结独立 schema，并通过与生产相同的清单解析器校验身份。
fn prepared(id: &str) -> Arc<PreparedPlugin> {
    let manifest = json!({
        "schema": 1, "id": id, "name": {"en":"Example"}, "description": {"en":"Example"},
        "version": "1.0.0", "api": "^1.0", "publisher": "acme",
        "runtime": {"kind":"sidecar", "main":{"windows-x86_64":"bin/app.exe","linux-x86_64":"bin/app","macos-x86_64":"bin/app"}},
        "contributes": {"settings": {"schema":"settings.schema.json"}}
    });
    let manifest = parse_manifest(
        &serde_json::to_vec(&manifest).unwrap(),
        ManifestPolicy::ThirdParty,
    )
    .unwrap();
    let schema = ConfigurationSchema::parse(
        br#"{
        "type":"object", "required":["enabled","token"],
        "properties":{"enabled":{"type":"boolean"},"token":{"type":"string","x-secret":true}}
    }"#,
    )
    .unwrap();
    Arc::new(PreparedPlugin {
        id: PluginId::parse(id).unwrap(),
        version: PluginVersion::parse("1.0.0").unwrap(),
        directory: PathBuf::from("fixture"),
        package: Arc::new(ValidatedPackage {
            manifest,
            files: BTreeMap::new(),
            views: BTreeMap::new(),
            configuration_schemas: BTreeMap::from([("settings.schema.json".into(), schema)]),
        }),
        native_views: BTreeMap::new(),
        localizations: BTreeMap::new(),
        resources: BTreeMap::new(),
    })
}

struct Fixture {
    api: PluginHostApiService,
    events: Arc<PluginEventSubscriptions>,
    store: Arc<MemoryStore>,
    process: Arc<Process>,
    ui: Arc<Ui>,
    first: PluginId,
    second: PluginId,
}
/// 同一个共享服务模拟两个已安装插件，捕获跨插件泄漏和代次混用。
fn fixture() -> Fixture {
    let first = PluginId::parse("acme.notes").unwrap();
    let second = PluginId::parse("acme.other").unwrap();
    let store = Arc::new(MemoryStore::default());
    let settings = PluginSettingsService::new(store.clone(), store.clone(), store.clone());
    let process = Arc::new(Process::new(&[first.clone(), second.clone()]));
    let events = Arc::new(PluginEventSubscriptions::new(process.clone()));
    let ui = Arc::new(Ui::default());
    let api = PluginHostApiService::new(
        vec![prepared(first.as_str()), prepared(second.as_str())],
        settings,
        Arc::new(Hosts),
        ui.clone(),
        events.clone(),
    )
    .unwrap();
    Fixture {
        api,
        events,
        store,
        process,
        ui,
        first,
        second,
    }
}
/// 所有普通请求使用新令牌，只有取消测试才共享特殊令牌。
async fn invoke(
    api: &PluginHostApiService,
    plugin: &PluginId,
    instance: Option<&PluginViewIdentity>,
    method: &str,
    params: Value,
) -> Result<Value, PluginHostError> {
    api.invoke(
        plugin,
        1,
        instance,
        method,
        params,
        CancellationToken::new(),
    )
    .await
}

#[tokio::test]
/// 设置返回通过冻结 schema 验证的脱敏快照，既不泄漏明文也不泄漏 Vault 引用。
async fn settings_read_uses_plugin_schema_and_redacts_secrets() {
    let f = fixture();
    f.store.settings.lock().unwrap().insert(
        f.first.clone(),
        json!({"enabled":true, "token":"ref:acme.notes:/token"}),
    );
    let result = invoke(&f.api, &f.first, None, "settings.get", json!({}))
        .await
        .unwrap();
    assert_eq!(result, json!({"enabled":true,"token":null}));
    assert!(!result.to_string().contains("fixture-private-secret"));
    assert!(!result.to_string().contains("ref:"));
    let empty = invoke(&f.api, &f.second, None, "settings.get", json!({}))
        .await
        .unwrap();
    assert_eq!(empty, json!({}));
}

#[tokio::test]
/// 状态和同名秘密槽均按插件隔离，超限和已取消写入不能改变仓储。
async fn state_and_secrets_are_isolated_and_bounded() {
    let f = fixture();
    invoke(
        &f.api,
        &f.first,
        None,
        "state.set",
        json!({"state":{"x":1}}),
    )
    .await
    .unwrap();
    assert_eq!(
        invoke(&f.api, &f.second, None, "state.get", json!({}))
            .await
            .unwrap(),
        json!({"state":null})
    );
    let too_large = invoke(
        &f.api,
        &f.first,
        None,
        "state.set",
        json!({"state":"界".repeat(350_000)}),
    )
    .await
    .unwrap_err();
    assert_eq!(too_large.code, error_code::INVALID_PARAMS);
    assert_eq!(
        invoke(&f.api, &f.first, None, "state.get", json!({}))
            .await
            .unwrap(),
        json!({"state":{"x":1}})
    );
    for (plugin, secret) in [(&f.first, "secret-one"), (&f.second, "secret-two")] {
        invoke(
            &f.api,
            plugin,
            None,
            "secrets.set",
            json!({"slot":"same", "value":secret}),
        )
        .await
        .unwrap();
    }
    assert_eq!(
        invoke(
            &f.api,
            &f.first,
            None,
            "secrets.get",
            json!({"slot":"same"})
        )
        .await
        .unwrap(),
        json!({"value":"secret-one"})
    );
    invoke(
        &f.api,
        &f.first,
        None,
        "secrets.delete",
        json!({"slot":"same"}),
    )
    .await
    .unwrap();
    assert_eq!(
        invoke(
            &f.api,
            &f.second,
            None,
            "secrets.get",
            json!({"slot":"same"})
        )
        .await
        .unwrap(),
        json!({"value":"secret-two"})
    );
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let error = f
        .api
        .invoke(
            &f.first,
            1,
            None,
            "state.set",
            json!({"state":"late"}),
            cancelled,
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, error_code::CANCELLED);
    assert_eq!(
        invoke(&f.api, &f.first, None, "state.get", json!({}))
            .await
            .unwrap(),
        json!({"state":{"x":1}})
    );
}

#[tokio::test]
/// 窗口操作固定调用实例，非法 HTTPS 与跨插件身份不能抵达 UI。
async fn ui_delegation_fails_closed_for_wrong_identity_and_url() {
    let f = fixture();
    let identity = PluginViewIdentity {
        plugin: f.first.clone(),
        view: "editor".into(),
        instance: "tab".into(),
        generation: 3,
    };
    assert_eq!(
        invoke(
            &f.api,
            &f.first,
            None,
            "terminal.paste",
            json!({"text":"x"})
        )
        .await
        .unwrap_err()
        .code,
        error_code::INVALID_PARAMS
    );
    assert_eq!(
        invoke(&f.api, &f.second, Some(&identity), "ui.confirm", json!({}))
            .await
            .unwrap_err()
            .code,
        error_code::STALE
    );
    for url in [
        "http://example.com",
        "https://secret:password@example.com",
        "file:///secret",
    ] {
        assert_eq!(
            invoke(
                &f.api,
                &f.first,
                None,
                "shell.openExternal",
                json!({"url":url})
            )
            .await
            .unwrap_err()
            .code,
            error_code::INVALID_PARAMS
        );
    }
    invoke(
        &f.api,
        &f.first,
        Some(&identity),
        "terminal.paste",
        json!({"instance":"spoofed", "text":"x"}),
    )
    .await
    .unwrap();
    invoke(
        &f.api,
        &f.first,
        None,
        "shell.openExternal",
        json!({"url":"https://example.com"}),
    )
    .await
    .unwrap();
    let error = invoke(&f.api, &f.first, Some(&identity), "ui.prompt", json!({}))
        .await
        .unwrap_err();
    assert_eq!(
        (error.code, error.message.as_str()),
        (error_code::INTERNAL_ERROR, "internal error")
    );
    let calls = f.ui.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].1.as_ref(), Some(&identity));
    assert_eq!(calls[0].2, json!({"text":"x"}));
}

#[tokio::test]
/// 事件只投递订阅名称和原进程代次，重启或令牌取消后不会自动继承。
async fn events_are_bound_to_generation_and_subscription_lifetime() {
    let f = fixture();
    let token = CancellationToken::new();
    f.api
        .invoke(
            &f.first,
            1,
            None,
            "events.subscribe",
            json!({"names":["host.connected"]}),
            token.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        f.events
            .publish(
                "tab.changed",
                json!({"tab":"one"}),
                Instant::now() + Duration::from_secs(1)
            )
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        f.events
            .publish(
                "host.connected",
                json!({"host":"one"}),
                Instant::now() + Duration::from_secs(1)
            )
            .await
            .unwrap(),
        1
    );
    f.process
        .states
        .lock()
        .unwrap()
        .insert(f.first.clone(), PluginRuntimeState::Ready { generation: 2 });
    assert_eq!(
        f.events
            .publish(
                "host.connected",
                json!({}),
                Instant::now() + Duration::from_secs(1)
            )
            .await
            .unwrap(),
        0
    );
    let token2 = CancellationToken::new();
    f.api
        .invoke(
            &f.first,
            2,
            None,
            "events.subscribe",
            json!({"names":["host.connected"]}),
            token2.clone(),
        )
        .await
        .unwrap();
    token2.cancel();
    assert_eq!(
        f.events
            .publish(
                "host.connected",
                json!({}),
                Instant::now() + Duration::from_secs(1)
            )
            .await
            .unwrap(),
        0
    );
    let sent = f.process.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!((sent[0].1, sent[0].2.as_str()), (1, "event"));
    assert_eq!(
        sent[0].3,
        json!({"name":"host.connected", "payload":{"host":"one"}})
    );
}

#[tokio::test]
/// 视图订阅固定路由器提供的原代次，旧请求不能覆盖或取消新进程的订阅。
async fn view_subscription_uses_trusted_generation_after_process_restart() {
    let f = fixture();
    let identity = PluginViewIdentity {
        plugin: f.first.clone(),
        view: "editor".into(),
        instance: "tab".into(),
        generation: 3,
    };
    f.api
        .invoke(
            &f.first,
            1,
            Some(&identity),
            "events.subscribe",
            json!({"names":["host.connected"]}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        f.events
            .publish(
                "host.connected",
                json!({}),
                Instant::now() + Duration::from_secs(1)
            )
            .await
            .unwrap(),
        1
    );
    f.process
        .states
        .lock()
        .unwrap()
        .insert(f.first.clone(), PluginRuntimeState::Ready { generation: 2 });
    f.api
        .invoke(
            &f.first,
            2,
            Some(&identity),
            "events.subscribe",
            json!({"names":["host.connected"]}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    for names in [json!(["tab.changed"]), json!([])] {
        let error = f
            .api
            .invoke(
                &f.first,
                1,
                Some(&identity),
                "events.subscribe",
                json!({"names":names}),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::STALE);
    }
    assert_eq!(
        f.events
            .publish(
                "host.connected",
                json!({}),
                Instant::now() + Duration::from_secs(1)
            )
            .await
            .unwrap(),
        1
    );
    let sent = f.process.sent.lock().unwrap();
    assert_eq!(
        sent.iter().map(|event| event.1).collect::<Vec<_>>(),
        vec![1, 2]
    );
}
/// 构造包含原生视图的运行服务，验证无权限声明时已知宿主方法仍经主路由直达后端。
fn native_runtime(f: &Fixture, declarative: bool) -> Arc<PluginRuntimeService> {
    let mut prepared_plugin = (*prepared(f.first.as_str())).clone();
    let manifest = &mut Arc::make_mut(&mut prepared_plugin.package).manifest;
    if declarative {
        manifest.runtime = kerminal_plugin_protocol::PluginRuntime::None {
            extensions: BTreeMap::new(),
        };
    }
    manifest.views.insert(
        "editor".into(),
        kerminal_plugin_protocol::ViewDefinition::Native {
            file: "views/editor.json".into(),
            extensions: BTreeMap::new(),
        },
    );
    prepared_plugin
        .native_views
        .insert("editor".into(), Arc::new(json!({})));
    let prepared_plugin = Arc::new(prepared_plugin);
    let settings = PluginSettingsService::new(f.store.clone(), f.store.clone(), f.store.clone());
    let api = Arc::new(
        PluginHostApiService::new(
            vec![prepared_plugin.clone()],
            settings,
            Arc::new(Hosts),
            f.ui.clone(),
            f.events.clone(),
        )
        .unwrap(),
    );
    PluginRuntimeService::new(
        vec![PluginRuntimeDescriptor {
            prepared: prepared_plugin,
        }],
        f.process.clone(),
        api,
        ApplicationTaskExecutor::new(tokio::runtime::Handle::current()),
    )
    .unwrap()
}

#[tokio::test]
/// 插件启用后不再检查权限声明：所有已实现宿主方法都进入业务分支，未知方法仍无路由。
async fn known_host_methods_reach_backends_without_permission_declarations() {
    let f = fixture();
    let runtime = native_runtime(&f, false);
    let identity = PluginViewIdentity {
        plugin: f.first.clone(),
        view: "editor".into(),
        instance: "no-permissions".into(),
        generation: 1,
    };
    runtime
        .open(
            identity.clone(),
            json!({}),
            None,
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let wire = f.process.last_wire.lock().unwrap().clone().unwrap();
    for (method, mut params) in [
        ("ui.notify", json!({"message":"hello"})),
        ("ui.confirm", json!({})),
        ("ui.pickFile", json!({})),
        ("clipboard.read", json!({})),
        ("clipboard.write", json!({"text":"copied"})),
        ("secrets.get", json!({"slot":"token"})),
        ("secrets.set", json!({"slot":"token","value":"secret"})),
        ("secrets.delete", json!({"slot":"token"})),
        ("hosts.list", json!({})),
        ("settings.get", json!({})),
        ("state.get", json!({})),
        ("state.set", json!({"state":{"enabled":true}})),
        ("log", json!({"level":"info","message":"hello"})),
        (
            "shell.openExternal",
            json!({"url":"https://example.com/path"}),
        ),
        ("terminal.paste", json!({"text":"ls"})),
    ] {
        params
            .as_object_mut()
            .unwrap()
            .insert("instance".into(), json!(wire));
        runtime
            .route(&f.first, 1, method, params, CancellationToken::new())
            .await
            .unwrap_or_else(|error| panic!("{method} should reach its backend: {error:?}"));
    }
    let unknown = runtime
        .route(
            &f.first,
            1,
            "unknown.method",
            json!({"instance":wire}),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(unknown.code, error_code::METHOD_NOT_FOUND);
}

#[tokio::test]
/// 主机返回值限定为目录摘要，未知插件和未知方法不能绕过主路由。
async fn host_projection_and_invalid_calls_are_explicit() {
    let f = fixture();
    let hosts = invoke(&f.api, &f.first, None, "hosts.list", json!({}))
        .await
        .unwrap();
    assert_eq!(
        hosts,
        json!({"hosts":[{"id":"host-1","name":"Example","kind":"ssh","group_id":null}]})
    );
    assert_eq!(
        invoke(
            &f.api,
            &PluginId::parse("acme.unknown").unwrap(),
            None,
            "state.get",
            json!({})
        )
        .await
        .unwrap_err()
        .code,
        error_code::STALE
    );
    assert_eq!(
        invoke(&f.api, &f.first, None, "unknown", json!({}))
            .await
            .unwrap_err()
            .code,
        error_code::METHOD_NOT_FOUND
    );
    assert_eq!(
        invoke(&f.api, &f.first, None, "secrets.get", json!({"slot":""}))
            .await
            .unwrap_err()
            .code,
        error_code::INVALID_PARAMS
    );
}

struct CredentialHosts;

#[async_trait]
impl connections::management::HostManagementRepository for CredentialHosts {
    /// 本测试严格只读，不允许误把目录查询升级为写入。
    async fn ensure_host_writable(&self) -> AppResult<()> {
        Err(AppError::unsupported("只读仓储"))
    }
    /// 真实主机对象包含凭据引用和其他敏感字段，用于检验白名单投影。
    async fn list_hosts(&self) -> AppResult<Arc<[connections::management::ManagedHost]>> {
        use connections::management::{HostAuthenticationMode, HostRouteSettings, ManagedHost};
        use kerminal_domain::connections::{
            CredentialRef, HostEndpoint, RemoteProtocol, SshAuthentication,
        };
        Ok(Arc::from([ManagedHost {
            id: kerminal_domain::identity::HostId::parse("remote").unwrap(),
            group_id: None,
            name: "remote".into(),
            note: Some("sensitive-note".into()),
            protocol: RemoteProtocol::Ssh,
            endpoint: HostEndpoint {
                host: "sensitive-host".into(),
                port: 22,
                username: "sensitive-user".into(),
            },
            authentication: Some(SshAuthentication::Password {
                secret: CredentialRef::new("sensitive-reference").unwrap(),
            }),
            authentication_mode: HostAuthenticationMode::Password,
            rdp_password: None,
            route: HostRouteSettings::default(),
            serial: None,
            tags: vec![],
            sort_order: 0,
            connect_timeout_ms: 1000,
            keepalive_interval_ms: None,
            terminal_options: Default::default(),
            sftp_options: Default::default(),
            rdp_display: Default::default(),
            created_at: "1".into(),
            updated_at: "1".into(),
            revision: ConfigRevision::from_sha256("r1".into()),
        }]))
    }
    /// 本地环境引用、参数和目录不得跟随主机列表对外输出。
    async fn list_local_hosts(
        &self,
    ) -> AppResult<Arc<[connections::management::ManagedLocalHost]>> {
        Ok(Arc::from([connections::management::ManagedLocalHost {
            id: kerminal_domain::identity::HostId::parse("local").unwrap(),
            group_id: None,
            name: "local".into(),
            shell: "sensitive-shell".into(),
            args: vec!["sensitive-arg".into()],
            cwd: Some("sensitive-cwd".into()),
            environment_ref: Some(
                kerminal_domain::connections::CredentialRef::new("sensitive-env-reference")
                    .unwrap(),
            ),
            sort_order: 0,
            created_at: "1".into(),
            updated_at: "1".into(),
            revision: ConfigRevision::from_sha256("r2".into()),
            migration_origin: None,
        }]))
    }
    /// 插件配置是任意数据，不能因为字段未被宿主认识就直接序列化。
    async fn list_plugin_hosts(&self) -> AppResult<Arc<[connections::host_types::PluginHost]>> {
        Ok(Arc::from([connections::host_types::PluginHost {
            id: kerminal_domain::identity::HostId::parse("custom").unwrap(),
            provider_id: "example".into(),
            type_id: "example.custom".into(),
            name: "custom".into(),
            group_id: None,
            sort_order: 0,
            configuration_version: 1,
            configuration: Some(toml::from_str("private = 'sensitive-plugin-value'").unwrap()),
            runtime_available: true,
            revision: ConfigRevision::from_sha256("r3".into()),
        }]))
    }
    /// 其他仓储方法不应在只读列表路径上调用。
    async fn load_host(
        &self,
        _: &kerminal_domain::identity::HostId,
    ) -> AppResult<Option<connections::management::ManagedHost>> {
        Err(AppError::unsupported("只读仓储"))
    }
    /// 测试仓储拒绝保存，避免误认一个模拟写入成功。
    async fn save_host(
        &self,
        _: kerminal_domain::identity::HostId,
        _: connections::management::HostDraft,
        _: Option<ConfigRevision>,
    ) -> AppResult<connections::management::ManagedHost> {
        Err(AppError::unsupported("只读仓储"))
    }
    /// 测试仓储拒绝删除，保持列表夹具不可变。
    async fn delete_host(
        &self,
        _: &kerminal_domain::identity::HostId,
        _: &ConfigRevision,
    ) -> AppResult<connections::management::ManagedHost> {
        Err(AppError::unsupported("只读仓储"))
    }
    /// 主机投影不需要读取分组内容。
    async fn load_groups(&self) -> AppResult<connections::management::HostGroupSnapshot> {
        Err(AppError::unsupported("只读仓储"))
    }
    /// 分组写入不属于此测试。
    async fn save_group(
        &self,
        _: connections::management::HostGroupDraft,
        _: Option<ConfigRevision>,
    ) -> AppResult<connections::management::HostGroupSnapshot> {
        Err(AppError::unsupported("只读仓储"))
    }
    /// 分组删除不属于此测试。
    async fn delete_group_and_reassign(
        &self,
        _: String,
        _: Option<String>,
        _: ConfigRevision,
        _: Vec<connections::management::HostDocumentRevision>,
    ) -> AppResult<connections::management::HostGroupDeletionReceipt> {
        Err(AppError::unsupported("只读仓储"))
    }
}

#[tokio::test]
/// 真实管理服务将远程、本地和插件主机全部投影为白名单，任何配置正文都不能进入插件响应。
async fn actual_host_management_projection_excludes_credentials_and_configuration() {
    let f = fixture();
    let hosts = Arc::new(connections::management::HostManagementService::new(
        Arc::new(CredentialHosts),
    ));
    let settings = PluginSettingsService::new(f.store.clone(), f.store.clone(), f.store.clone());
    let api = PluginHostApiService::new(
        vec![prepared(f.first.as_str())],
        settings,
        hosts,
        f.ui.clone(),
        f.events.clone(),
    )
    .unwrap();
    let result = invoke(&api, &f.first, None, "hosts.list", json!({}))
        .await
        .unwrap();
    assert_eq!(result["hosts"].as_array().unwrap().len(), 3);
    assert!(!result.to_string().contains("sensitive-"));
    assert_eq!(result["hosts"][0]["kind"], "ssh");
    assert_eq!(result["hosts"][1]["kind"], "local");
    assert_eq!(result["hosts"][2]["kind"], "example.custom");
}

/// 只推进到真实 await 的 Pending，不靠睡眠推测是否已经进入阻塞投递。
async fn event_delivery_is_pending<T>(future: std::pin::Pin<&mut impl Future<Output = T>>) -> bool {
    let mut future = future;
    std::future::poll_fn(|cx| std::task::Poll::Ready(future.as_mut().poll(cx).is_pending())).await
}

#[tokio::test]
/// 首个进程通知卡住后取消，必须立即结束广播且不能启动第二个进程的通知。
async fn cancelling_blocked_process_event_stops_later_subscribers() {
    let f = fixture();
    *f.process.blocked_notify.lock().unwrap() = Some(f.first.clone());
    for plugin in [&f.first, &f.second] {
        f.events
            .subscribe(
                plugin,
                1,
                vec!["tab.changed".into()],
                CancellationToken::new(),
            )
            .unwrap();
    }
    let cancellation = CancellationToken::new();
    let mut publish = Box::pin(f.events.publish_cancellable(
        "tab.changed",
        json!({"tab":"cancelled"}),
        Instant::now() + Duration::from_secs(5),
        cancellation.clone(),
    ));
    assert!(event_delivery_is_pending(publish.as_mut()).await);
    assert_eq!(
        *f.process.notify_attempts.lock().unwrap(),
        vec![f.first.clone()]
    );
    cancellation.cancel();
    let result = tokio::time::timeout(Duration::from_millis(250), publish)
        .await
        .expect("取消不等待原五秒截止时间");
    assert_eq!(
        result.unwrap_err().public_code(),
        kerminal_application::PublicErrorCode::Cancelled
    );
    assert_eq!(
        *f.process.notify_attempts.lock().unwrap(),
        vec![f.first.clone()]
    );
    assert!(f.process.sent.lock().unwrap().is_empty());
}

/// 构造 Oneshot 插件测试包，验证生命周期代次为 0 与永久订阅拒绝策略。
///
/// @author kongweiguang
fn prepared_oneshot(id: &str) -> Arc<PreparedPlugin> {
    let manifest = json!({
        "schema": 1, "id": id, "name": {"en":"Oneshot"}, "description": {"en":"Oneshot"},
        "version": "1.0.0", "api": "^1.0", "publisher": "acme",
        "runtime": {
            "kind": "oneshot",
            "main": {
                "windows-x86_64": "bin/oneshot.exe",
                "linux-x86_64": "bin/oneshot",
                "macos-x86_64": "bin/oneshot"
            },
            "timeout_ms": 5000
        },
        "contributes": {}
    });
    let manifest = parse_manifest(
        &serde_json::to_vec(&manifest).unwrap(),
        ManifestPolicy::ThirdParty,
    )
    .unwrap();
    Arc::new(PreparedPlugin {
        id: PluginId::parse(id).unwrap(),
        version: PluginVersion::parse("1.0.0").unwrap(),
        directory: PathBuf::from("fixture"),
        package: Arc::new(ValidatedPackage {
            manifest,
            files: BTreeMap::new(),
            views: BTreeMap::new(),
            configuration_schemas: BTreeMap::new(),
        }),
        native_views: BTreeMap::new(),
        localizations: BTreeMap::new(),
        resources: BTreeMap::new(),
    })
}

struct StubWorkspaceContextPort {
    summary: PluginWorkspaceContextSummary,
}

#[async_trait]
impl PluginWorkspaceContextPort for StubWorkspaceContextPort {
    /// 返回只读工作区上下文，若令牌已取消立即返回 Cancelled。
    ///
    /// @author kongweiguang
    async fn snapshot(
        &self,
        _plugin: &PluginId,
        _instance: Option<&PluginViewIdentity>,
        cancellation: CancellationToken,
    ) -> AppResult<PluginWorkspaceContextSummary> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("上下文读取已取消"));
        }
        Ok(self.summary.clone())
    }
}

#[derive(Default)]
struct RecordingExternalBrowser {
    opened: Mutex<Vec<String>>,
}

#[async_trait]
impl ExternalBrowserPort for RecordingExternalBrowser {
    /// 记录经过策略放行后送入系统浏览器的 URL。
    ///
    /// @author kongweiguang
    async fn open_external(&self, url: &str, cancellation: CancellationToken) -> AppResult<()> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("外部链接打开已取消"));
        }
        self.opened.lock().unwrap().push(url.to_owned());
        Ok(())
    }
}

struct StaticMcpRuntime {
    endpoint: Option<String>,
}

#[async_trait]
impl McpRuntimeControl for StaticMcpRuntime {
    /// 只返回静态 endpoint 快照，用于验证宿主 MCP 监听端口拦截。
    ///
    /// @author kongweiguang
    fn snapshot(&self) -> McpRuntimeSnapshot {
        McpRuntimeSnapshot {
            state: McpRuntimeState::Running,
            bind_mode: McpBindMode::Loopback,
            endpoint: self.endpoint.clone(),
            client_json: None,
            endpoint_sync_pending: false,
            unavailable_reason: None,
            failure_reason: None,
        }
    }
    /// 测试桩不启动监听。
    async fn start(&self, _: CancellationToken) -> AppResult<McpRuntimeSnapshot> {
        Ok(self.snapshot())
    }
    /// 测试桩不停止监听。
    async fn stop_until(
        &self,
        _: kerminal_application::mcp_runtime::Instant,
    ) -> AppResult<McpRuntimeSnapshot> {
        Ok(self.snapshot())
    }
    /// 测试桩不手动启动监听。
    async fn start_manually(&self, _: CancellationToken) -> AppResult<McpRuntimeSnapshot> {
        Ok(self.snapshot())
    }
    /// 测试桩不手动停止监听。
    async fn stop_manually_until(
        &self,
        _: kerminal_application::mcp_runtime::Instant,
    ) -> AppResult<McpRuntimeSnapshot> {
        Ok(self.snapshot())
    }
    /// 测试桩无收尾状态。
    fn begin_shutdown(&self) {}
    /// 测试桩立即完成退出。
    async fn shutdown_until(&self, _: kerminal_application::mcp_runtime::Instant) -> AppResult<()> {
        Ok(())
    }
}

#[derive(Default)]
struct MemoryPluginSessions {
    sessions: Mutex<BTreeMap<SessionId, SessionInfo>>,
    writes: Mutex<Vec<(SessionId, Vec<u8>)>>,
    resizes: Mutex<Vec<(SessionId, TerminalSize)>>,
    closed: Mutex<Vec<SessionId>>,
    watches: Mutex<BTreeMap<SessionId, watch::Sender<SessionChange>>>,
}

impl MemoryPluginSessions {
    /// 预先登记一个非插件所属会话，用于校验跨 owner 隔离和级联清理边界。
    ///
    /// @author kongweiguang
    fn insert_existing(&self, info: SessionInfo) {
        self.sessions
            .lock()
            .unwrap()
            .insert(info.session_id.clone(), info);
    }

    /// 推送会话生命周期变更，驱动 `session.lifecycle` 转发任务。
    ///
    /// @author kongweiguang
    fn emit_lifecycle(&self, session_id: &SessionId, lifecycle: SessionLifecycle, revision: u64) {
        if let Some(info) = self.sessions.lock().unwrap().get_mut(session_id) {
            info.lifecycle = lifecycle;
        }
        if let Some(sender) = self.watches.lock().unwrap().get(session_id) {
            let _ = sender.send(SessionChange {
                revision,
                kind: SessionChangeKind::Lifecycle,
            });
        }
    }
}

#[async_trait]
impl SessionService for MemoryPluginSessions {
    /// 与 `create_cancellable` 共用内存会话登记逻辑。
    ///
    /// @author kongweiguang
    async fn create(&self, request: CreateSessionRequest) -> AppResult<SessionInfo> {
        self.create_cancellable(request, CancellationToken::new())
            .await
    }

    /// 登记内存会话并保留 `SessionChange` 监视发送端。
    ///
    /// @author kongweiguang
    async fn create_cancellable(
        &self,
        request: CreateSessionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("终端创建已取消"));
        }
        let session_id = SessionId::new();
        let info = SessionInfo {
            session_id: session_id.clone(),
            target: request.target,
            owner: request.owner,
            size: request.size,
            lifecycle: SessionLifecycle::Running,
            exit_status: None,
        };
        let (tx, _) = watch::channel(SessionChange {
            revision: 1,
            kind: SessionChangeKind::Lifecycle,
        });
        self.sessions
            .lock()
            .unwrap()
            .insert(session_id.clone(), info.clone());
        self.watches.lock().unwrap().insert(session_id, tx);
        Ok(info)
    }

    /// 按筛选器过滤内存会话，复现真实服务列表语义。
    ///
    /// @author kongweiguang
    async fn list(&self, filter: SessionFilter) -> AppResult<Vec<SessionInfo>> {
        let sessions = self.sessions.lock().unwrap();
        Ok(sessions
            .values()
            .filter(|info| {
                filter
                    .owner
                    .as_ref()
                    .is_none_or(|owner| &info.owner == owner)
            })
            .cloned()
            .collect())
    }

    /// 测试桩不查询进程元数据。
    async fn runtime_metadata(&self, _: SessionId) -> AppResult<SessionRuntimeMetadata> {
        Err(AppError::unsupported("测试会话服务不支持 runtime_metadata"))
    }

    /// 记录写入字节以供断言。
    ///
    /// @author kongweiguang
    async fn write(&self, session_id: SessionId, bytes: Vec<u8>) -> AppResult<()> {
        self.writes.lock().unwrap().push((session_id, bytes));
        Ok(())
    }

    /// 测试桩不发送原始输入事件。
    async fn write_input(&self, _: SessionId, _: TerminalInputEvent) -> AppResult<()> {
        Err(AppError::unsupported("测试会话服务不支持 write_input"))
    }

    /// 测试桩不执行 UI 命令行提交。
    async fn submit_ui_command_line(
        &self,
        _: UiCommandLineRequest,
    ) -> AppResult<kerminal_application::sessions::TerminalCommandContext> {
        Err(AppError::unsupported(
            "测试会话服务不支持 submit_ui_command_line",
        ))
    }

    /// 记录终端窗口尺寸调整。
    ///
    /// @author kongweiguang
    async fn resize(&self, session_id: SessionId, size: TerminalSize) -> AppResult<()> {
        self.resizes
            .lock()
            .unwrap()
            .push((session_id.clone(), size));
        if let Some(info) = self.sessions.lock().unwrap().get_mut(&session_id) {
            info.size = size;
        }
        Ok(())
    }

    /// 测试桩不生成 GPU 渲染快照。
    async fn render_snapshot(
        &self,
        _: SessionId,
        _: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        Err(AppError::unsupported("测试会话服务不支持 render_snapshot"))
    }

    /// 测试桩不修改调色板。
    async fn set_palette(&self, _: SessionId, _: TerminalPalette) -> AppResult<()> {
        Ok(())
    }

    /// 测试桩不调整回滚上限。
    async fn set_scrollback_limit(&self, _: SessionId, lines: usize) -> AppResult<usize> {
        Ok(lines)
    }

    /// 返回固定纯文本快照供 `terminal.snapshot` 校验。
    ///
    /// @author kongweiguang
    async fn plaintext_snapshot(
        &self,
        session_id: SessionId,
        _request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot> {
        Ok(PlainTextSnapshot {
            session_id,
            text: "ready\n".to_owned(),
            first_line: 0,
            line_count: 1,
            total_scrollback_lines: 0,
            truncated: false,
        })
    }

    /// 测试桩不滚动视口。
    async fn scroll(&self, _: SessionId, _: ScrollRequest) -> AppResult<()> {
        Ok(())
    }

    /// 测试桩不滚动 UI 绑定视口。
    async fn scroll_ui(&self, _: UiSessionBinding, _: ScrollRequest) -> AppResult<()> {
        Ok(())
    }

    /// 测试桩不修改选区。
    async fn set_selection(&self, _: SessionId, _: Option<TerminalSelection>) -> AppResult<()> {
        Ok(())
    }

    /// 测试桩无选区文本。
    async fn selected_text(&self, _: SessionId) -> AppResult<Option<String>> {
        Ok(None)
    }

    /// 测试桩不支持全文检索。
    async fn search(
        &self,
        _: SessionId,
        _: TerminalSearchRequest,
    ) -> AppResult<TerminalSearchResult> {
        Err(AppError::unsupported("测试会话服务不支持 search"))
    }

    /// 测试桩不支持重连。
    async fn reconnect_cancellable(
        &self,
        _: SessionId,
        _: CancellationToken,
    ) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("测试会话服务不支持重连"))
    }

    /// 立即标记关闭并记录已关闭 ID。
    ///
    /// @author kongweiguang
    async fn close(&self, session_id: SessionId) -> AppResult<()> {
        self.close_until(
            session_id,
            tokio::time::Instant::now() + Duration::from_secs(1),
        )
        .await
    }

    /// 标记关闭、通知监视器并记录关闭 ID。
    ///
    /// @author kongweiguang
    async fn close_until(
        &self,
        session_id: SessionId,
        _deadline: SessionDeadline,
    ) -> AppResult<()> {
        self.closed.lock().unwrap().push(session_id.clone());
        if let Some(info) = self.sessions.lock().unwrap().get_mut(&session_id) {
            info.lifecycle = SessionLifecycle::Closed;
        }
        if let Some(sender) = self.watches.lock().unwrap().get(&session_id) {
            let _ = sender.send(SessionChange {
                revision: 99,
                kind: SessionChangeKind::Closed,
            });
        }
        Ok(())
    }

    /// 关闭内存登记的全部会话。
    ///
    /// @author kongweiguang
    async fn close_all(&self) -> AppResult<()> {
        let ids: Vec<_> = self.sessions.lock().unwrap().keys().cloned().collect();
        for id in ids {
            let _ = self.close(id).await;
        }
        Ok(())
    }

    /// 返回绑定到同一 `SessionId` 的 `SessionSubscription`。
    ///
    /// @author kongweiguang
    async fn subscribe(&self, session_id: SessionId) -> AppResult<SessionSubscription> {
        let watches = self.watches.lock().unwrap();
        let sender = watches
            .get(&session_id)
            .ok_or_else(|| AppError::not_found("会话不存在"))?;
        Ok(SessionSubscription::from_receiver(sender.subscribe()))
    }

    /// 测试桩不执行托管 shell 命令。
    async fn execute_shell_command(
        &self,
        _: ShellCommandRequest,
        _: CancellationToken,
    ) -> AppResult<ShellCommandOutcome> {
        Err(AppError::unsupported(
            "测试会话服务不支持 execute_shell_command",
        ))
    }
}

struct StubCommandInput;
#[async_trait]
impl connections::RemoteCommandInput for StubCommandInput {
    /// 丢弃测试 stdin。
    async fn write_stdin(&self, _: Vec<u8>) -> AppResult<()> {
        Ok(())
    }
    /// 幂等关闭测试 stdin。
    async fn close_stdin(&self) -> AppResult<()> {
        Ok(())
    }
}

struct StubCommandStream {
    events: std::collections::VecDeque<connections::CommandEvent>,
    closed: Arc<AtomicBool>,
    stall: bool,
}

#[async_trait]
impl connections::RemoteCommandStream for StubCommandStream {
    /// 依次吐出测试命令事件；`stall` 模式持续 pending 以检验取消和超时回收。
    ///
    /// @author kongweiguang
    async fn next_event(&mut self) -> AppResult<Option<connections::CommandEvent>> {
        if let Some(event) = self.events.pop_front() {
            return Ok(Some(event));
        }
        if self.stall {
            std::future::pending::<()>().await;
        }
        Ok(None)
    }

    /// 返回测试 stdin 句柄。
    fn input_handle(&self) -> connections::CommandInputHandle {
        connections::CommandInputHandle::new(Arc::new(StubCommandInput))
    }

    /// 记录独立 exec channel 已被显式关闭。
    ///
    /// @author kongweiguang
    async fn close_until(&mut self, _: tokio::time::Instant) -> AppResult<()> {
        self.closed.store(true, Ordering::Release);
        Ok(())
    }
}

struct StubRemoteHandle {
    host_id: HostId,
    stall_exec: bool,
    executed_scripts: Arc<Mutex<Vec<String>>>,
    stream_closed: Arc<AtomicBool>,
    lease_closed: Arc<AtomicBool>,
}

#[async_trait]
impl connections::RemoteConnectionHandle for StubRemoteHandle {
    fn host_id(&self) -> &HostId {
        &self.host_id
    }
    fn capabilities(&self) -> ConnectionCapabilities {
        ConnectionCapabilities::for_protocol(RemoteProtocol::Ssh)
    }
    fn shell_dialect(&self) -> RemoteShellDialect {
        RemoteShellDialect::Posix
    }
    async fn open_terminal(
        &self,
        _: connections::TerminalOpenRequest,
        _: CancellationToken,
    ) -> AppResult<kerminal_application::sessions::SessionTransport> {
        Err(AppError::unsupported("ssh.exec 测试不打开交互终端"))
    }
    async fn exec_stream(
        &self,
        request: connections::ExecRequest,
        _: CancellationToken,
    ) -> AppResult<connections::CommandStreamHandle> {
        self.executed_scripts
            .lock()
            .unwrap()
            .push(format!("exec:{} {:?}", request.program, request.args));
        Ok(connections::CommandStreamHandle::new(Box::new(
            StubCommandStream {
                events: std::collections::VecDeque::from([
                    connections::CommandEvent::Stdout(b"program-ok\n".to_vec()),
                    connections::CommandEvent::Exited {
                        code: Some(0),
                        signal: None,
                    },
                ]),
                closed: self.stream_closed.clone(),
                stall: self.stall_exec,
            },
        )))
    }
    async fn exec_shell(
        &self,
        request: connections::ShellScriptRequest,
        _: CancellationToken,
    ) -> AppResult<connections::CommandStreamHandle> {
        self.executed_scripts.lock().unwrap().push(request.script);
        let events = if self.stall_exec {
            std::collections::VecDeque::new()
        } else {
            std::collections::VecDeque::from([
                connections::CommandEvent::Stdout(b"hello-stdout\n".to_vec()),
                connections::CommandEvent::Stderr(b"warn-stderr\n".to_vec()),
                connections::CommandEvent::Exited {
                    code: Some(0),
                    signal: None,
                },
            ])
        };
        Ok(connections::CommandStreamHandle::new(Box::new(
            StubCommandStream {
                events,
                closed: self.stream_closed.clone(),
                stall: self.stall_exec,
            },
        )))
    }
    async fn open_sftp(
        &self,
        _: connections::OpenSftpRequest,
        _: CancellationToken,
    ) -> AppResult<connections::SftpChannelHandle> {
        Err(AppError::unsupported("ssh.exec 测试不打开 SFTP 通道"))
    }
    async fn open_tunnel(
        &self,
        _: connections::TunnelRequest,
        _: CancellationToken,
    ) -> AppResult<connections::TunnelChannelHandle> {
        Err(AppError::unsupported("ssh.exec 测试不打开隧道"))
    }
    async fn request_remote_forward(
        &self,
        _: connections::RemoteForwardRequest,
        _: CancellationToken,
    ) -> AppResult<connections::RemoteForwardHandle> {
        Err(AppError::unsupported("ssh.exec 测试不请求远端转发"))
    }
    async fn close_until(&self, _: tokio::time::Instant, _: &str) -> AppResult<()> {
        self.lease_closed.store(true, Ordering::Release);
        Ok(())
    }
}

struct StubRemoteConnections {
    stall_exec: bool,
    executed_scripts: Arc<Mutex<Vec<String>>>,
    stream_closed: Arc<AtomicBool>,
    lease_closed: Arc<AtomicBool>,
}

#[async_trait]
impl connections::RemoteConnectionService for StubRemoteConnections {
    /// 只签发具备 `ConnectionIntent::Exec` 的独立测试租约。
    ///
    /// @author kongweiguang
    async fn connect(
        &self,
        host_id: HostId,
        intent: ConnectionIntent,
        cancel: CancellationToken,
    ) -> AppResult<connections::RemoteConnectionLease> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("SSH 连接已取消"));
        }
        if intent != ConnectionIntent::Exec {
            return Err(AppError::unsupported("测试只支持 Exec 意图"));
        }
        Ok(connections::RemoteConnectionLease::new(Arc::new(
            StubRemoteHandle {
                host_id,
                stall_exec: self.stall_exec,
                executed_scripts: self.executed_scripts.clone(),
                stream_closed: self.stream_closed.clone(),
                lease_closed: self.lease_closed.clone(),
            },
        )))
    }
}

struct StubRemoteFiles {
    content: Mutex<String>,
    version: Mutex<u64>,
}

impl StubRemoteFiles {
    /// 构造默认初始文本与版本的内存 SFTP 桩。
    ///
    /// @author kongweiguang
    fn new(initial: &str) -> Self {
        Self {
            content: Mutex::new(initial.to_owned()),
            version: Mutex::new(1),
        }
    }
}

#[async_trait]
impl FileAccessProvider for StubRemoteFiles {
    fn supports(&self, endpoint: &FileEndpoint) -> bool {
        matches!(endpoint, FileEndpoint::Remote { .. })
    }
    async fn list_directory(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
    ) -> AppResult<DirectoryListing> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("SFTP 列表已取消"));
        }
        let FileEndpoint::Remote { host_id, path } = endpoint.clone() else {
            return Err(AppError::unsupported("仅支持远端 SFTP"));
        };
        let entry_path = RemotePath::parse(&format!(
            "{}/notes.txt",
            path.as_str().trim_end_matches('/')
        ))
        .map_err(|_| AppError::invalid("无效远端路径"))?;
        Ok(DirectoryListing {
            directory: endpoint,
            entries: vec![FileEntry {
                endpoint: FileEndpoint::Remote {
                    host_id,
                    path: entry_path,
                },
                name: "notes.txt".into(),
                kind: FileEntryKind::File,
                size: Some(12),
                modified: Some("1700000000".into()),
                permissions: Some(0o644),
                is_hidden: false,
                raw: None,
            }],
        })
    }
    async fn preview_file(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: usize,
    ) -> AppResult<FilePreview> {
        Err(AppError::unsupported("测试不使用 preview_file"))
    }
    async fn read_text_file(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        max_bytes: usize,
    ) -> AppResult<TextDocument> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("SFTP 读取已取消"));
        }
        let content = self.content.lock().unwrap().clone();
        let truncated = content.len() > max_bytes;
        let visible = if truncated {
            content.chars().take(max_bytes).collect()
        } else {
            content.clone()
        };
        let version = *self.version.lock().unwrap();
        Ok(TextDocument {
            endpoint,
            content: visible,
            line_ending: LineEnding::Lf,
            revision: FileRevision {
                size: content.len() as u64,
                modified: Some(format!("v{version}")),
                permissions: Some(0o644),
                content_digest: Some(format!("{version:064x}")),
            },
            readonly: false,
            truncated,
        })
    }
    async fn write_text_file(
        &self,
        cancellation: CancellationToken,
        request: WriteTextRequest,
    ) -> AppResult<WriteTextResult> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("SFTP 写入已取消"));
        }
        let mut content = self.content.lock().unwrap();
        let mut version = self.version.lock().unwrap();
        let current_rev = FileRevision {
            size: content.len() as u64,
            modified: Some(format!("v{}", *version)),
            permissions: Some(0o644),
            content_digest: Some(format!("{:064x}", *version)),
        };
        if let WriteTextStrategy::CompareRevision(expected) = &request.strategy
            && expected != &current_rev
        {
            return Err(AppError::conflict("远端文件修订冲突"));
        }
        *content = request.content;
        *version += 1;
        Ok(WriteTextResult {
            bytes_written: content.len() as u64,
            revision: FileRevision {
                size: content.len() as u64,
                modified: Some(format!("v{}", *version)),
                permissions: Some(0o644),
                content_digest: Some(format!("{:064x}", *version)),
            },
        })
    }
    async fn create_directory(&self, _: CancellationToken, _: FileEndpoint) -> AppResult<()> {
        Err(AppError::unsupported("测试不使用 create_directory"))
    }
    async fn rename(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: FileEndpoint,
    ) -> AppResult<()> {
        Err(AppError::unsupported("测试不使用 rename"))
    }
    async fn chmod(&self, _: CancellationToken, _: FileEndpoint, _: u32) -> AppResult<()> {
        Err(AppError::unsupported("测试不使用 chmod"))
    }
    async fn delete(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: DeleteTargetKind,
    ) -> AppResult<()> {
        Err(AppError::unsupported("测试不使用 delete"))
    }
}

struct EmptyBookmarks;
#[async_trait]
impl FileBookmarkRepository for EmptyBookmarks {
    async fn list(&self, _: CancellationToken, _: BookmarkTarget) -> AppResult<Vec<FileBookmark>> {
        Ok(Vec::new())
    }
    async fn set(
        &self,
        _: CancellationToken,
        _: FileBookmark,
        _: bool,
    ) -> AppResult<Vec<FileBookmark>> {
        Ok(Vec::new())
    }
}

struct StubForwardHandle {
    bind: ForwardEndpoint,
    closed: Arc<AtomicBool>,
    tx: watch::Sender<Option<PublicErrorCode>>,
}

#[async_trait]
impl PortForwardRuntimeHandle for StubForwardHandle {
    fn actual_bind(&self) -> ForwardEndpoint {
        self.bind.clone()
    }
    fn subscribe_failure(&self) -> watch::Receiver<Option<PublicErrorCode>> {
        self.tx.subscribe()
    }
    async fn close_until(&self, _: tokio::time::Instant) -> AppResult<()> {
        self.closed.store(true, Ordering::Release);
        Ok(())
    }
}

struct StubForwardRuntime {
    closed: Arc<AtomicBool>,
}

#[async_trait]
impl PortForwardRuntime for StubForwardRuntime {
    /// 启动确定性绑定端口的转发句柄，并在 stop 时设置 `closed` 标记。
    ///
    /// @author kongweiguang
    async fn start(
        &self,
        _id: String,
        config: kerminal_domain::operations::PortForwardConfig,
        cancel: CancellationToken,
    ) -> AppResult<Arc<dyn PortForwardRuntimeHandle>> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("端口转发已取消"));
        }
        let (tx, _) = watch::channel(None);
        Ok(Arc::new(StubForwardHandle {
            bind: config.bind,
            closed: self.closed.clone(),
            tx,
        }))
    }
}

#[tokio::test]
/// `workspace.context` 仅暴露受控工作区只读标识与目录摘要，且响应取消信号。
///
/// @author kongweiguang
async fn workspace_context_returns_readonly_summary_and_honors_cancellation() {
    let f = fixture();
    let api = f
        .api
        .with_workspace_context(Arc::new(StubWorkspaceContextPort {
            summary: PluginWorkspaceContextSummary {
                active_tab_id: Some("tab-1".into()),
                active_tab_title: Some("prod-web".into()),
                bound_target_id: Some("host-1".into()),
                active_host_id: Some("host-1".into()),
                selected_directory: Some("/var/log".into()),
                summary: Some("Connected host-1".into()),
            },
        }));

    assert!(host_api_method_supported("workspace.context"));
    let result = invoke(&api, &f.first, None, "workspace.context", json!({}))
        .await
        .unwrap();
    assert_eq!(result["activeTabId"], "tab-1");
    assert_eq!(result["boundTargetId"], "host-1");
    assert_eq!(result["selectedDirectory"], "/var/log");
    assert!(!result.to_string().contains("secret"));

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let error = api
        .invoke(&f.first, 1, None, "workspace.context", json!({}), cancelled)
        .await
        .unwrap_err();
    assert_eq!(error.code, error_code::CANCELLED);
}

#[tokio::test]
/// `terminal.*` 创建 `SessionOwner::Service` 会话并隔离他方插件访问；崩溃或停止时自动级联回收且发送 `session.lifecycle`。
///
/// @author kongweiguang
async fn terminal_lifecycle_service_owner_isolation_and_cascade_cleanup() {
    let f = fixture();
    let sessions = Arc::new(MemoryPluginSessions::default());
    let ui_session_id = SessionId::new();
    sessions.insert_existing(SessionInfo {
        session_id: ui_session_id.clone(),
        target: SessionTarget::Local(kerminal_domain::sessions::LocalSessionTarget {
            program: "bash".into(),
            args: Vec::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        }),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
        size: TerminalSize::new(80, 24, 0, 0).unwrap(),
        lifecycle: SessionLifecycle::Running,
        exit_status: None,
    });

    let api = f
        .api
        .with_sessions(sessions.clone())
        .with_process_port(f.process.clone());

    invoke(
        &api,
        &f.first,
        None,
        "events.subscribe",
        json!({ "names": ["session.lifecycle"] }),
    )
    .await
    .unwrap();

    let created = invoke(
        &api,
        &f.first,
        None,
        "terminal.create",
        json!({ "target": "local", "shell": "/bin/sh", "cols": 100, "rows": 30 }),
    )
    .await
    .unwrap();
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(created["owner"], format!("plugin:{}:1", f.first.as_str()));
    assert_eq!(created["cols"], 100);
    assert_eq!(created["rows"], 30);

    let parsed_id = SessionId::parse(&session_id).unwrap();
    let stored = sessions
        .sessions
        .lock()
        .unwrap()
        .get(&parsed_id)
        .cloned()
        .unwrap();
    assert_eq!(stored.owner, plugin_session_owner(&f.first, 1));

    // 另一插件不得写入、读取、缩放或关闭归属第一插件的后台会话
    for (method, params) in [
        (
            "terminal.write",
            json!({ "sessionId": session_id, "data": "ls\n" }),
        ),
        ("terminal.snapshot", json!({ "sessionId": session_id })),
        (
            "terminal.resize",
            json!({ "sessionId": session_id, "cols": 90, "rows": 25 }),
        ),
        ("terminal.close", json!({ "sessionId": session_id })),
    ] {
        let error = invoke(&api, &f.second, None, method, params)
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::PERMISSION_DENIED);
    }

    let wrote = invoke(
        &api,
        &f.first,
        None,
        "terminal.write",
        json!({ "sessionId": session_id, "data": "echo ok\n" }),
    )
    .await
    .unwrap();
    assert_eq!(wrote["acknowledgedBytes"], 8);

    let snapshot = invoke(
        &api,
        &f.first,
        None,
        "terminal.snapshot",
        json!({ "sessionId": session_id }),
    )
    .await
    .unwrap();
    assert_eq!(snapshot["text"], "ready\n");

    invoke(
        &api,
        &f.first,
        None,
        "terminal.resize",
        json!({ "sessionId": session_id, "cols": 120, "rows": 40 }),
    )
    .await
    .unwrap();

    // 触发插件崩溃/停止事件，验证仅级联关闭归属该插件的会话，不误伤 UI 会话
    let closed_count = api
        .handle_process_state_event(
            &f.first,
            "crashed",
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(closed_count, 1);
    let closed_ids = sessions.closed.lock().unwrap().clone();
    assert!(closed_ids.contains(&parsed_id));
    assert!(!closed_ids.contains(&ui_session_id));

    // 让生命周期 watcher 消费闭合事件并验证插件收到了脱敏后的 session.lifecycle 通知
    sessions.emit_lifecycle(&parsed_id, SessionLifecycle::Exited, 5);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let sent = f.process.sent.lock().unwrap();
    assert!(sent.iter().any(|(plugin, _, method, payload)| {
        plugin == &f.first
            && method == "event"
            && payload["name"] == "session.lifecycle"
            && payload["payload"]["sessionId"] == session_id
            && payload["payload"]["ownerKind"] == "service"
    }));
}

#[tokio::test]
/// `PluginRuntime::Oneshot` 插件请求永久订阅 `events.subscribe` 时必须立即返回不支持错误，且调用代次固定为 0。
///
/// @author kongweiguang
async fn oneshot_plugin_rejects_persistent_event_subscription() {
    let f = fixture();
    let oneshot_id = PluginId::parse("acme.oneshot").unwrap();
    let settings = PluginSettingsService::new(f.store.clone(), f.store.clone(), f.store.clone());
    let process = Arc::new(Process::new(std::slice::from_ref(&oneshot_id)));
    let events = Arc::new(PluginEventSubscriptions::new(process.clone()));
    let api = PluginHostApiService::new(
        vec![prepared_oneshot(oneshot_id.as_str())],
        settings,
        Arc::new(Hosts),
        f.ui.clone(),
        events,
    )
    .unwrap()
    .with_process_port(process);

    let err = api
        .invoke(
            &oneshot_id,
            0,
            None,
            "events.subscribe",
            json!({ "names": ["session.lifecycle"] }),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, error_code::METHOD_NOT_FOUND);

    // Oneshot 短生命周期进程禁止创建跨调用持久 PTY 与端口转发，无工作台上下文时亦返回 METHOD_NOT_FOUND。
    for (method, params) in [
        ("terminal.create", json!({})),
        ("port_forward.start", json!({})),
        ("port_forward.stop", json!({ "forwardId": "pf-1" })),
        ("workspace.context", json!({})),
    ] {
        let err = api
            .invoke(
                &oneshot_id,
                0,
                None,
                method,
                params,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            error_code::METHOD_NOT_FOUND,
            "{method} 应拒绝 Oneshot 或无工作台上下文调用"
        );
    }

    let stale_err = api
        .invoke(
            &oneshot_id,
            1,
            None,
            "hosts.list",
            json!({}),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(stale_err.code, error_code::STALE);
}

#[tokio::test]
/// `ssh.exec` 正常执行、取消与超时均在截止时间内回收独立 stream 与 SSH lease，不泄露凭据。
///
/// @author kongweiguang
async fn ssh_exec_covers_success_cancellation_timeout_and_cleanup() {
    let f = fixture();
    let executed = Arc::new(Mutex::new(Vec::new()));
    let stream_closed = Arc::new(AtomicBool::new(false));
    let lease_closed = Arc::new(AtomicBool::new(false));
    let api = f
        .api
        .with_remote_connections(Arc::new(StubRemoteConnections {
            stall_exec: false,
            executed_scripts: executed.clone(),
            stream_closed: stream_closed.clone(),
            lease_closed: lease_closed.clone(),
        }));

    let result = invoke(
        &api,
        &f.first,
        None,
        "ssh.exec",
        json!({ "hostId": "prod-1", "command": "uname -a", "cwd": "/opt/app" }),
    )
    .await
    .unwrap();
    assert_eq!(result["exitCode"], 0);
    assert_eq!(result["success"], true);
    assert_eq!(result["stdout"], "hello-stdout\n");
    assert_eq!(result["stderr"], "warn-stderr\n");
    assert!(stream_closed.load(Ordering::Acquire));
    assert!(lease_closed.load(Ordering::Acquire));
    assert_eq!(
        executed.lock().unwrap().as_slice(),
        &["cd -- '/opt/app' && uname -a\n"]
    );

    let stall_stream_closed = Arc::new(AtomicBool::new(false));
    let stall_lease_closed = Arc::new(AtomicBool::new(false));
    let f2 = fixture();
    let stall_api = f2
        .api
        .with_remote_connections(Arc::new(StubRemoteConnections {
            stall_exec: true,
            executed_scripts: Arc::new(Mutex::new(Vec::new())),
            stream_closed: stall_stream_closed.clone(),
            lease_closed: stall_lease_closed.clone(),
        }));

    let timeout_err = invoke(
        &stall_api,
        &f2.first,
        None,
        "ssh.exec",
        json!({ "hostId": "prod-1", "command": "sleep 10", "timeoutMs": 120 }),
    )
    .await
    .unwrap_err();
    assert_eq!(timeout_err.code, error_code::TIMEOUT);
    assert!(stall_stream_closed.load(Ordering::Acquire));
    assert!(stall_lease_closed.load(Ordering::Acquire));

    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancel_err = stall_api
        .invoke(
            &f2.first,
            1,
            None,
            "ssh.exec",
            json!({ "hostId": "prod-1", "command": "echo nope" }),
            cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(cancel_err.code, error_code::CANCELLED);
}

#[tokio::test]
/// `sftp.*` 与 `port_forward.*` 复用应用服务端口并保留乐观并发冲突与资源停止回收契约。
///
/// @author kongweiguang
async fn sftp_and_port_forward_delegate_to_application_services() {
    let f = fixture();
    let files = FileService::new(
        vec![Arc::new(StubRemoteFiles::new("initial text\n"))],
        Arc::new(EmptyBookmarks),
    )
    .unwrap();
    let forward_closed = Arc::new(AtomicBool::new(false));
    let port_forwards = PortForwardService::new(Arc::new(StubForwardRuntime {
        closed: forward_closed.clone(),
    }));
    let api = f.api.with_files(files).with_port_forwards(port_forwards);

    let listed = invoke(
        &api,
        &f.first,
        None,
        "sftp.list",
        json!({ "hostId": "prod-1", "path": "/etc" }),
    )
    .await
    .unwrap();
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["entries"][0]["name"], "notes.txt");

    let doc = invoke(
        &api,
        &f.first,
        None,
        "sftp.read",
        json!({ "hostId": "prod-1", "path": "/etc/notes.txt" }),
    )
    .await
    .unwrap();
    assert_eq!(doc["content"], "initial text\n");
    let rev = doc["revision"].clone();

    let wrote = invoke(
        &api,
        &f.first,
        None,
        "sftp.write",
        json!({
            "hostId": "prod-1",
            "path": "/etc/notes.txt",
            "content": "updated\n",
            "expectedRevision": rev
        }),
    )
    .await
    .unwrap();
    assert_eq!(wrote["bytesWritten"], 8);

    // 使用过期修订写入必须触发冲突拒绝
    let stale_err = invoke(
        &api,
        &f.first,
        None,
        "sftp.write",
        json!({
            "hostId": "prod-1",
            "path": "/etc/notes.txt",
            "content": "stale\n",
            "expectedRevision": rev
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(stale_err.code, error_code::STALE);

    let started = invoke(
        &api,
        &f.first,
        None,
        "port_forward.start",
        json!({
            "hostId": "prod-1",
            "kind": "local",
            "sourcePort": 18080,
            "targetHost": "127.0.0.1",
            "targetPort": 80,
            "name": "web-tunnel"
        }),
    )
    .await
    .unwrap();
    let forward_id = started["id"].as_str().unwrap().to_owned();
    assert_eq!(started["state"], "active");

    let list = invoke(&api, &f.first, None, "port_forward.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["items"].as_array().unwrap().len(), 1);

    let stopped = invoke(
        &api,
        &f.first,
        None,
        "port_forward.stop",
        json!({ "forwardId": forward_id }),
    )
    .await
    .unwrap();
    assert_eq!(stopped["closed"], true);
    assert!(forward_closed.load(Ordering::Acquire));
}

#[tokio::test]
/// `shell.openExternal` 安全策略仅放行 `https://` 与本地/RFC1918 `http://`，并拒绝云元数据、通配地址、宿主 MCP 端口、userinfo 与危险协议。
///
/// @author kongweiguang
async fn shell_open_external_enforces_url_security_policy() {
    let f = fixture();
    let browser = Arc::new(RecordingExternalBrowser::default());
    let api = f
        .api
        .with_external_browser(browser.clone())
        .with_mcp_runtime(Arc::new(StaticMcpRuntime {
            endpoint: Some("http://127.0.0.1:43123/mcp".into()),
        }));

    for allowed in [
        "https://docs.example.com/guide",
        "http://127.0.0.1:8080/health",
        "http://localhost:3000/dashboard",
        "http://[::1]:9000/status",
        "http://10.20.30.40:8080/",
        "http://172.16.5.10/",
        "http://192.168.1.50:8443/",
    ] {
        let reply = invoke(
            &api,
            &f.first,
            None,
            "shell.openExternal",
            json!({ "url": allowed }),
        )
        .await
        .unwrap();
        assert_eq!(reply, json!({}));
    }
    assert_eq!(browser.opened.lock().unwrap().len(), 7);

    for blocked in [
        "http://169.254.169.254/latest/meta-data",
        "https://169.254.1.2/status",
        "http://0.0.0.0:8080/",
        "https://0.0.0.0/",
        "http://[::]:8080/",
        "http://127.0.0.1:43123/mcp",
        "http://localhost:43123/mcp",
        "http://example.com/public",
        "https://user:pass@example.com/",
        "https://@example.com/",
        "https://example.com/bad\nline",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "cmd:calc.exe",
    ] {
        assert!(
            validate_external_browser_url(blocked, Some(43123)).is_err(),
            "expected blocked URL: {blocked}"
        );
        let err = invoke(
            &api,
            &f.first,
            None,
            "shell.openExternal",
            json!({ "url": blocked }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.code,
            error_code::INVALID_PARAMS,
            "blocked URL: {blocked}"
        );
    }
}

#[tokio::test]
/// `port_forward.*` 严格隔离插件与 UI 转发所有权：禁止跨插件/跨 UI 停用，崩溃清理与宿主退出仅级联回收各自名下转发。
///
/// @author kongweiguang
async fn port_forward_ownership_prevents_cross_plugin_stop_and_cascades_cleanup() {
    let f = fixture();
    let shared_closed = Arc::new(AtomicBool::new(false));
    let port_forwards = PortForwardService::new(Arc::new(StubForwardRuntime {
        closed: shared_closed,
    }));

    // 模拟 UI 直接启动的一条端口转发，插件无权停用且插件级联回收不得误停它
    let ui_forward = port_forwards
        .start(
            kerminal_domain::operations::PortForwardConfig {
                host_id: HostId::parse("prod-1").unwrap(),
                name: "ui-tunnel".into(),
                kind: kerminal_domain::operations::ForwardKind::Local,
                bind: ForwardEndpoint::new("127.0.0.1", 18100).unwrap(),
                destination: Some(ForwardEndpoint::new("127.0.0.1", 80).unwrap()),
                proxy_protocol: None,
                remote_access_scope: None,
                proxy_apply_scope: kerminal_domain::operations::ProxyApplyScope::None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

    let api = f.api.with_port_forwards(port_forwards.clone());
    let first_started = invoke(
        &api,
        &f.first,
        None,
        "port_forward.start",
        json!({
            "hostId": "prod-1",
            "kind": "local",
            "sourcePort": 18101,
            "targetHost": "127.0.0.1",
            "targetPort": 8080,
            "name": "first-tunnel"
        }),
    )
    .await
    .unwrap();
    let first_id = first_started["id"].as_str().unwrap().to_owned();

    let second_started = invoke(
        &api,
        &f.second,
        None,
        "port_forward.start",
        json!({
            "hostId": "prod-1",
            "kind": "local",
            "sourcePort": 18102,
            "targetHost": "127.0.0.1",
            "targetPort": 8081,
            "name": "second-tunnel"
        }),
    )
    .await
    .unwrap();
    let second_id = second_started["id"].as_str().unwrap().to_owned();

    // 跨插件或对 UI 转发调用 port_forward.stop 一律返回 PERMISSION_DENIED
    let cross_plugin_err = invoke(
        &api,
        &f.second,
        None,
        "port_forward.stop",
        json!({ "forwardId": first_id }),
    )
    .await
    .unwrap_err();
    assert_eq!(cross_plugin_err.code, error_code::PERMISSION_DENIED);

    let cross_ui_err = invoke(
        &api,
        &f.first,
        None,
        "port_forward.stop",
        json!({ "forwardId": ui_forward.forward.id }),
    )
    .await
    .unwrap_err();
    assert_eq!(cross_ui_err.code, error_code::PERMISSION_DENIED);
    assert_eq!(port_forwards.list().await.len(), 3);

    // 仅清理 first 插件名下转发，second 与 UI 转发必须继续保持活跃
    let cleaned_first = api
        .handle_process_state_event(
            &f.first,
            "crashed",
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(cleaned_first, 1);
    let remaining_ids: Vec<_> = port_forwards
        .list()
        .await
        .into_iter()
        .map(|item| item.forward.id)
        .collect();
    assert!(!remaining_ids.contains(&first_id));
    assert!(remaining_ids.contains(&second_id));
    assert!(remaining_ids.contains(&ui_forward.forward.id));

    // 全部插件级联清理仅关闭 second，仍不得误停 UI 转发
    let cleaned_all = api
        .cleanup_all_plugin_sessions_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(cleaned_all, 1);
    let final_ids: Vec<_> = port_forwards
        .list()
        .await
        .into_iter()
        .map(|item| item.forward.id)
        .collect();
    assert_eq!(final_ids, vec![ui_forward.forward.id.clone()]);

    port_forwards.stop(&ui_forward.forward.id).await.unwrap();
}

struct StalledActivateProcess {
    entered: Arc<tokio::sync::Notify>,
    events: broadcast::Sender<PluginProcessMessage>,
}

#[async_trait]
impl PluginProcessPort for StalledActivateProcess {
    fn register_host_router(&self, _: Weak<dyn PluginHostRouter>) -> AppResult<()> {
        Ok(())
    }
    fn state(&self, _: &PluginId) -> AppResult<PluginRuntimeState> {
        Ok(PluginRuntimeState::Starting)
    }
    async fn activate(&self, _: &PluginId, _: Instant) -> AppResult<u64> {
        self.entered.notify_waiters();
        std::future::pending::<AppResult<u64>>().await
    }
    async fn call(
        &self,
        _: &PluginId,
        _: u64,
        _: &str,
        _: Value,
        _: Instant,
        _: CancellationToken,
    ) -> AppResult<Value> {
        Err(AppError::unsupported("握手未完成不应进入 call"))
    }
    async fn notify(&self, _: &PluginId, _: u64, _: &str, _: Value, _: Instant) -> AppResult<()> {
        Ok(())
    }
    fn subscribe(&self) -> broadcast::Receiver<PluginProcessMessage> {
        self.events.subscribe()
    }
    async fn shutdown_until(&self, _: Instant) -> AppResult<()> {
        Ok(())
    }
}

#[tokio::test]
/// `PluginRuntimeService::call_plugin` 在 Sidecar 激活握手阻塞期间也必须立即响应 `cancellation`。
///
/// @author kongweiguang
async fn call_plugin_cancels_immediately_during_sidecar_handshake() {
    let f = fixture();
    let entered = Arc::new(tokio::sync::Notify::new());
    let (events, _) = broadcast::channel(8);
    let process = Arc::new(StalledActivateProcess {
        entered: entered.clone(),
        events,
    });
    let executor = ApplicationTaskExecutor::new(tokio::runtime::Handle::current());
    let runtime = PluginRuntimeService::new(
        vec![PluginRuntimeDescriptor::from_prepared(prepared(
            f.first.as_str(),
        ))],
        process,
        Arc::new(f.api),
        executor,
    )
    .unwrap();

    let cancel = CancellationToken::new();
    let call_cancel = cancel.clone();
    let plugin = f.first.clone();
    let task = tokio::spawn(async move {
        runtime
            .call_plugin(
                plugin,
                "host.test".into(),
                json!({}),
                Instant::now() + Duration::from_secs(10),
                call_cancel,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("应已进入 Sidecar activate 握手");
    cancel.cancel();

    let error = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("取消后必须立即退出握手等待")
        .expect("join")
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
}

struct MemoryForwardDefinitions {
    items: Mutex<Vec<PortForwardDefinition>>,
}

#[async_trait]
impl PortForwardDefinitionRepository for MemoryForwardDefinitions {
    /// 返回测试预置的持久化端口转发定义清单。
    ///
    /// @author kongweiguang
    async fn list(&self) -> AppResult<Vec<PortForwardDefinition>> {
        Ok(self.items.lock().unwrap().clone())
    }
    /// 本测试仅预置定义并验证运行期归属切换，拒绝意外写入。
    ///
    /// @author kongweiguang
    async fn create(&self, _: PortForwardDefinition) -> AppResult<()> {
        Err(AppError::unsupported("测试不支持新增定义"))
    }
    /// 本测试不修改定义，拒绝意外更新。
    ///
    /// @author kongweiguang
    async fn update(&self, _: PortForwardDefinition, _: PortForwardDefinition) -> AppResult<()> {
        Err(AppError::unsupported("测试不支持更新定义"))
    }
    /// 本测试不删除定义，拒绝意外删除。
    ///
    /// @author kongweiguang
    async fn delete(&self, _: PortForwardDefinition) -> AppResult<bool> {
        Err(AppError::unsupported("测试不支持删除定义"))
    }
}

#[tokio::test]
/// 插件启动 `def-1` -> UI 停止 `def-1` -> UI 重启 `def-1` 后，`def-1` 归属为 `User`：
/// 插件无权 `port_forward.stop` 且插件崩溃/停服级联清理绝不得误杀 UI 的 `def-1`。
///
/// @author kongweiguang
async fn port_forward_definition_restarted_by_ui_cannot_be_stopped_or_killed_by_plugin() {
    let f = fixture();
    let definition = PortForwardDefinition {
        id: "def-1".into(),
        config: kerminal_domain::operations::PortForwardConfig {
            host_id: HostId::parse("prod-1").unwrap(),
            name: "shared-def".into(),
            kind: kerminal_domain::operations::ForwardKind::Local,
            bind: ForwardEndpoint::new("127.0.0.1", 18200).unwrap(),
            destination: Some(ForwardEndpoint::new("127.0.0.1", 8080).unwrap()),
            proxy_protocol: None,
            remote_access_scope: None,
            proxy_apply_scope: kerminal_domain::operations::ProxyApplyScope::None,
        },
    };
    let port_forwards = PortForwardService::new(Arc::new(StubForwardRuntime {
        closed: Arc::new(AtomicBool::new(false)),
    }))
    .with_definition_repository(Arc::new(MemoryForwardDefinitions {
        items: Mutex::new(vec![definition]),
    }));
    let api = f
        .api
        .with_port_forwards(port_forwards.clone())
        .with_process_port(f.process.clone());

    // 1. 插件先按 definitionId 启动 def-1
    let started = invoke(
        &api,
        &f.first,
        None,
        "port_forward.start",
        json!({ "definitionId": "def-1" }),
    )
    .await
    .unwrap();
    assert_eq!(started["id"], "def-1");

    // 2. UI 停止 def-1 并重新以 User 身份启动 def-1
    port_forwards.stop("def-1").await.unwrap();
    assert!(port_forwards.get("def-1").await.is_none());
    let restarted = port_forwards
        .start_definition("def-1", CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(restarted.forward.id, "def-1");

    // 3. 插件不得再越权停用已被 UI 接管的 def-1
    let stop_err = invoke(
        &api,
        &f.first,
        None,
        "port_forward.stop",
        json!({ "forwardId": "def-1" }),
    )
    .await
    .unwrap_err();
    assert_eq!(stop_err.code, error_code::PERMISSION_DENIED);
    assert!(port_forwards.get("def-1").await.is_some());

    // 4. 插件崩溃清理与全插件停服清理均不得误杀 UI 重启后的 def-1
    let crashed_cleaned = api
        .handle_process_state_event_for_generation(
            &f.first,
            "crashed",
            Some(1),
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(crashed_cleaned, 0);
    assert!(port_forwards.get("def-1").await.is_some());

    let shutdown_cleaned = api
        .cleanup_all_plugin_sessions_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(shutdown_cleaned, 0);
    assert!(port_forwards.get("def-1").await.is_some());

    port_forwards.stop("def-1").await.unwrap();
}

#[tokio::test]
/// 代次 1 崩溃后的延迟清理（`max_generation = Some(1)`）仅回收代次 1 的会话与转发，
/// 绝不误杀快重启后代次 2 新创建的后台终端与端口转发。
///
/// @author kongweiguang
async fn delayed_generation_one_cleanup_does_not_kill_generation_two_sessions_or_forwards() {
    assert_eq!(
        parse_plugin_session_owner("plugin:acme.notes:2"),
        Some(("acme.notes", Some(2)))
    );
    assert_eq!(
        parse_plugin_session_owner("plugin:acme.notes"),
        Some(("acme.notes", None))
    );
    assert_eq!(parse_plugin_session_owner("plugin:"), None);
    assert_eq!(parse_plugin_session_owner("plugin:acme.notes:bad"), None);
    assert_eq!(parse_plugin_session_owner("other:acme.notes:1"), None);

    let f = fixture();
    let sessions = Arc::new(MemoryPluginSessions::default());
    let port_forwards = PortForwardService::new(Arc::new(StubForwardRuntime {
        closed: Arc::new(AtomicBool::new(false)),
    }));
    let api = f
        .api
        .with_sessions(sessions.clone())
        .with_port_forwards(port_forwards.clone())
        .with_process_port(f.process.clone());

    // 代次 1 创建会话 s1 与端口转发 f1
    let s1 = api
        .invoke(
            &f.first,
            1,
            None,
            "terminal.create",
            json!({ "target": "local", "shell": "/bin/sh" }),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let s1_id = SessionId::parse(s1["sessionId"].as_str().unwrap()).unwrap();
    let f1 = api
        .invoke(
            &f.first,
            1,
            None,
            "port_forward.start",
            json!({
                "hostId": "prod-1",
                "kind": "local",
                "sourcePort": 18211,
                "targetHost": "127.0.0.1",
                "targetPort": 8080,
                "name": "gen1-tunnel"
            }),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let f1_id = f1["id"].as_str().unwrap().to_owned();

    // 模拟插件快速重启到代次 2，并创建新会话 s2 与新转发 f2
    f.process
        .states
        .lock()
        .unwrap()
        .insert(f.first.clone(), PluginRuntimeState::Ready { generation: 2 });
    let s2 = api
        .invoke(
            &f.first,
            2,
            None,
            "terminal.create",
            json!({ "target": "local", "shell": "/bin/sh" }),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let s2_id = SessionId::parse(s2["sessionId"].as_str().unwrap()).unwrap();
    let f2 = api
        .invoke(
            &f.first,
            2,
            None,
            "port_forward.start",
            json!({
                "hostId": "prod-1",
                "kind": "local",
                "sourcePort": 18212,
                "targetHost": "127.0.0.1",
                "targetPort": 8081,
                "name": "gen2-tunnel"
            }),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let f2_id = f2["id"].as_str().unwrap().to_owned();

    // 代次 2 不能操作代次 1 遗留会话
    let cross_gen_err = api
        .invoke(
            &f.first,
            2,
            None,
            "terminal.write",
            json!({ "sessionId": s1_id.to_string(), "data": "ls\n" }),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(cross_gen_err.code, error_code::STALE);

    // 迟到的代次 1 崩溃清理必须仅回收 s1 与 f1，保留代次 2 的 s2 与 f2
    let cleaned = api
        .handle_process_state_event_for_generation(
            &f.first,
            "crashed",
            Some(1),
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(cleaned, 2);

    let closed_sessions = sessions.closed.lock().unwrap().clone();
    assert!(closed_sessions.contains(&s1_id));
    assert!(!closed_sessions.contains(&s2_id));
    assert!(port_forwards.get(&f1_id).await.is_none());
    assert!(port_forwards.get(&f2_id).await.is_some());

    // 清理剩余代次 2 资源
    let final_cleaned = api
        .cleanup_all_plugin_sessions_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(final_cleaned, 2);
}

#[tokio::test]
/// `PluginRuntimeService::open` 在 Sidecar 激活握手阻塞期间同样立即响应 `cancellation` 并清理未完成实例占位。
///
/// @author kongweiguang
async fn open_view_cancels_immediately_during_sidecar_handshake() {
    let f = fixture();
    let mut prepared_plugin = (*prepared(f.first.as_str())).clone();
    Arc::make_mut(&mut prepared_plugin.package)
        .manifest
        .views
        .insert(
            "editor".into(),
            kerminal_plugin_protocol::ViewDefinition::Native {
                file: "views/editor.json".into(),
                extensions: BTreeMap::new(),
            },
        );
    prepared_plugin
        .native_views
        .insert("editor".into(), Arc::new(json!({})));
    let prepared_plugin = Arc::new(prepared_plugin);

    let entered = Arc::new(tokio::sync::Notify::new());
    let (events, _) = broadcast::channel(8);
    let process = Arc::new(StalledActivateProcess {
        entered: entered.clone(),
        events,
    });
    let executor = ApplicationTaskExecutor::new(tokio::runtime::Handle::current());
    let runtime = PluginRuntimeService::new(
        vec![PluginRuntimeDescriptor::from_prepared(prepared_plugin)],
        process,
        Arc::new(f.api),
        executor,
    )
    .unwrap();

    let identity = PluginViewIdentity {
        plugin: f.first.clone(),
        view: "editor".into(),
        instance: "cancel-during-handshake".into(),
        generation: 1,
    };
    let cancel = CancellationToken::new();
    let open_cancel = cancel.clone();
    let open_identity = identity.clone();
    let open_runtime = runtime.clone();
    let task = tokio::spawn(async move {
        open_runtime
            .open(
                open_identity,
                json!({}),
                None,
                Instant::now() + Duration::from_secs(10),
                open_cancel,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("应已进入 Sidecar activate 握手");
    cancel.cancel();

    let error = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("取消后必须立即退出 view.open 握手等待")
        .expect("join")
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    assert_eq!(runtime.cached_data(&identity).unwrap(), None);
}
