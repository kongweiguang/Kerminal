//! MCP 设置页的生产按钮回归，覆盖停止超时后的恢复和共享状态变化。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use gpui_kit::{ClipboardItem, TestAppContext, VisualTestContext};
use kerminal_application::{
    AppError, AppResult,
    mcp_runtime::{
        Instant, McpClientConfig, McpRuntimeControl, McpRuntimeSnapshot, McpRuntimeState,
    },
    preferences::{
        SettingsRepository as _, VersionedSettings,
        settings::{McpBindMode, McpSettings},
    },
};
use kerminal_domain::preferences::ConfigRevision;
use tokio_util::sync::CancellationToken;

use super::{click, fixture_with_mcp, observed_element, pump_runtime};

struct RuntimeFixture {
    state: Mutex<RuntimeState>,
    repository: Mutex<Option<super::MemorySettingsRepository>>,
    fail_next_apply: AtomicBool,
    /// 仅让下一次手动启动在已持久化 auto_start 之后失败，复现端口冲突后仍保留偏好。
    fail_next_manual_start: AtomicBool,
    unknown_before_apply: AtomicBool,
    unknown_after_apply: AtomicBool,
}

struct RuntimeState {
    snapshot: McpRuntimeSnapshot,
    starts: usize,
    stops: usize,
    timeout_first_stop: bool,
}

impl RuntimeFixture {
    /// 用可控回执复现清理超时，不靠真实网络等待或伪造面板内部状态。
    fn new(snapshot: McpRuntimeSnapshot, timeout_first_stop: bool) -> Arc<Self> {
        Arc::new(Self {
            repository: Mutex::new(None),
            fail_next_apply: AtomicBool::new(false),
            fail_next_manual_start: AtomicBool::new(false),
            unknown_before_apply: AtomicBool::new(false),
            unknown_after_apply: AtomicBool::new(false),
            state: Mutex::new(RuntimeState {
                snapshot,
                starts: 0,
                stops: 0,
                timeout_first_stop,
            }),
        })
    }

    /// 从端口计数证明点击选择了正确操作，而不是只检查按钮文案。
    fn counts(&self) -> (usize, usize) {
        let state = self.state.lock().unwrap();
        (state.starts, state.stops)
    }

    /// 手动启停的持久化通过真实测试仓储完成，使 UI 测试验证的是磁盘确认值，
    /// 而不是 fixture 内存里的开关。
    async fn persist_auto_start(&self, auto_start: bool) -> AppResult<()> {
        let Some(repository) = self.repository.lock().unwrap().clone() else {
            return Ok(());
        };
        let VersionedSettings {
            mut settings,
            revision,
        } = repository.load_settings().await?;
        if settings.mcp.auto_start == auto_start {
            return Ok(());
        }
        settings.mcp.auto_start = auto_start;
        repository.save_settings(settings, revision).await?;
        Ok(())
    }
}

#[async_trait]
impl McpRuntimeControl for RuntimeFixture {
    /// 共享快照模拟其它调用方更新运行态，测试不得直接更改面板缓存。
    fn snapshot(&self) -> McpRuntimeSnapshot {
        self.state.lock().unwrap().snapshot.clone()
    }

    /// 每次启动读取仓储已确认端口，证明草稿先保存、监听后启动的顺序。
    async fn start(&self, _: CancellationToken) -> AppResult<McpRuntimeSnapshot> {
        let repository = self.repository.lock().unwrap().clone();
        let (port, bind_mode) = if let Some(repository) = repository {
            let mcp = repository.load_settings().await?.settings.mcp;
            (mcp.port, mcp.bind_mode)
        } else {
            (37657, McpBindMode::Loopback)
        };
        let mut state = self.state.lock().unwrap();
        state.starts += 1;
        if self.fail_next_manual_start.swap(false, Ordering::SeqCst) {
            let mut snapshot = McpRuntimeSnapshot::stopped();
            snapshot.state = McpRuntimeState::Failed;
            snapshot.failure_reason = Some("fixture port conflict".to_owned());
            state.snapshot = snapshot;
            return Err(AppError::infrastructure("fixture MCP start failed"));
        }
        state.snapshot = running();
        state.snapshot.bind_mode = bind_mode;
        state.snapshot.endpoint = Some(format!("http://127.0.0.1:{port}/mcp"));
        Ok(state.snapshot.clone())
    }

    /// 手动启动先落盘 auto_start=true 再复用资源启动；启动失败时偏好保留，
    /// 正是 UI 需要提供“关闭自动启动”的真实前提。
    async fn start_manually(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<McpRuntimeSnapshot> {
        self.persist_auto_start(true).await?;
        self.start(cancellation).await
    }

    /// 用真实测试仓储的 CAS 模拟启动前保存，失败时不得触发 start。
    async fn apply_settings(
        &self,
        settings: McpSettings,
        expected_revision: Option<ConfigRevision>,
        _: CancellationToken,
    ) -> AppResult<VersionedSettings> {
        if self.unknown_before_apply.swap(false, Ordering::SeqCst) {
            return Err(AppError::outcome_unknown("MCP fixture before save"));
        }
        if self.fail_next_apply.swap(false, Ordering::SeqCst) {
            return Err(AppError::infrastructure(
                "fixture could not save MCP settings",
            ));
        }
        let repository = self
            .repository
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| AppError::unsupported("MCP fixture repository missing"))?;
        let mut loaded = repository.load_settings().await?.settings;
        // 与生产 adapter 一致：监听草稿只改监听参数，启用意图由手动启停单独维护。
        let auto_start = loaded.mcp.auto_start;
        loaded.mcp = settings;
        loaded.mcp.auto_start = auto_start;
        let saved = repository.save_settings(loaded, expected_revision).await?;
        if self.unknown_after_apply.swap(false, Ordering::SeqCst) {
            return Err(AppError::outcome_unknown("MCP fixture after save"));
        }
        Ok(saved)
    }

    /// 首次停止保留 owner 的地址但移除可复制配置；重试必须再次到达 stop 端口。
    async fn stop_until(&self, _: Instant) -> AppResult<McpRuntimeSnapshot> {
        let mut state = self.state.lock().unwrap();
        state.stops += 1;
        if state.timeout_first_stop && state.stops == 1 {
            state.snapshot.state = McpRuntimeState::Stopping;
            state.snapshot.client_json = None;
            state.snapshot.failure_reason = Some("停止超时，请重试停止。".to_owned());
            return Err(AppError::timeout("MCP fixture stop"));
        }
        state.snapshot = McpRuntimeSnapshot::stopped();
        Ok(state.snapshot.clone())
    }

    /// 手动停止先落盘 auto_start=false 再收尾原 owner；失败态没有 endpoint
    /// 也必须允许关闭偏好，因此不再复用 endpoint 门禁。
    async fn stop_manually_until(&self, deadline: Instant) -> AppResult<McpRuntimeSnapshot> {
        self.persist_auto_start(false).await?;
        self.stop_until(deadline).await
    }

    /// fixture 不拥有系统资源；仅复用 trait 的生命周期边界。
    fn begin_shutdown(&self) {}

    /// 运行中的 listener 只公布已加入白名单的实际网卡地址。
    async fn lan_addresses(&self) -> AppResult<Vec<std::net::Ipv4Addr>> {
        if self.snapshot().state != McpRuntimeState::Running {
            return Err(AppError::conflict("fixture MCP is stopped"));
        }
        Ok(vec![std::net::Ipv4Addr::new(192, 168, 1, 20)])
    }

    /// 仅复制路径读取令牌；预览使用掩码，测试用合成令牌验证复制内容。
    async fn lan_client_config(&self, address: std::net::Ipv4Addr) -> AppResult<McpClientConfig> {
        Ok(McpClientConfig::new(format!(
            "{{\"mcpServers\":{{\"kerminal\":{{\"type\":\"http\",\"url\":\"http://{address}:37657/mcp\",\"headers\":{{\"Authorization\":\"Bearer synthetic-token\"}}}}}}}}"
        )))
    }

    /// 不将测试结束计入用户操作次数，便于检测错误的启动路由。
    async fn shutdown_until(&self, _: Instant) -> AppResult<()> {
        Ok(())
    }
}

/// 合法配置只由 Running 返回，地址为测试数据，不启动真正的网络服务。
fn running() -> McpRuntimeSnapshot {
    McpRuntimeSnapshot {
        state: McpRuntimeState::Running,
        bind_mode: McpBindMode::Loopback,
        endpoint: Some("http://127.0.0.1:37657/mcp".to_owned()),
        client_json: Some(
            r#"{"mcpServers":{"kerminal":{"url":"http://127.0.0.1:37657/mcp"}}}"#.to_owned(),
        ),
        endpoint_sync_pending: false,
        unavailable_reason: None,
        failure_reason: None,
    }
}

/// 底层 GPUI 尚不暴露 aria-disabled；通过真实点击的剪贴板结果证明复制动作是否可用。
fn assert_copy_state(visual: &mut VisualTestContext, enabled: bool) {
    const SENTINEL: &str = "MCP test clipboard unchanged";
    visual.update(|_, app| {
        app.write_to_clipboard(ClipboardItem::new_string(SENTINEL.to_owned()));
    });
    click(visual, "mcp-settings-copy-json");
    let copied = visual.update(|_, app| app.read_from_clipboard().and_then(|item| item.text()));
    if enabled {
        let expected: serde_json::Value =
            serde_json::from_str(running().client_json.as_deref().unwrap()).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(copied.as_deref().unwrap()).unwrap(),
            expected
        );
    } else {
        assert_eq!(copied.as_deref(), Some(SENTINEL));
    }
}

/// HTTP 回归测试先切换到「HTTP 服务」标签页，与默认「本地 stdio」入口保持独立。
///
/// @author kongweiguang
fn open_http_mcp_settings(visual: &mut VisualTestContext) {
    click(visual, "preferences-nav-mcp");
    click(visual, "mcp-access-mode-http");
}

/// 默认打开「本地 stdio」视图，无需启动 HTTP 服务即可切换 Claude / Codex / Pi 模板并复制配置。
///
/// @author kongweiguang
#[gpui_kit::test]
fn stdio_tab_is_default_and_copies_claude_codex_pi_configs(app: &mut TestAppContext) {
    let (_runtime, panel, _, visual) = fixture_with_mcp(app, None);
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.mcp_settings.stdio_launch = Some(crate::McpStdioLaunchInfo {
                command: r"C:\Program Files\Kerminal\kerminal-mcp.exe".to_owned(),
                config_root_override: Some(r"C:\Temp\kerminal-isolated".to_owned()),
                executable_exists: true,
            });
            cx.notify();
        });
    });
    super::draw(visual);

    click(visual, "preferences-nav-mcp");
    assert_eq!(
        observed_element(visual, "mcp-stdio-command").label(),
        Some(r"C:\Program Files\Kerminal\kerminal-mcp.exe")
    );

    // 默认选中 Claude，复制结果应为包含 env.KERMINAL_CONFIG_ROOT 的合法 JSON。
    click(visual, "mcp-stdio-copy-config");
    let claude_text = visual
        .update(|_, app| app.read_from_clipboard().and_then(|item| item.text()))
        .expect("Claude stdio config copied");
    let claude_json: serde_json::Value =
        serde_json::from_str(&claude_text).expect("Claude config must be valid JSON");
    assert_eq!(
        claude_json["mcpServers"]["kerminal"]["command"],
        r"C:\Program Files\Kerminal\kerminal-mcp.exe"
    );
    assert_eq!(
        claude_json["mcpServers"]["kerminal"]["env"]["KERMINAL_CONFIG_ROOT"],
        r"C:\Temp\kerminal-isolated"
    );
    assert_eq!(
        observed_element(visual, "mcp-stdio-copy-config").label(),
        Some(crate::locale::text("已复制", "Copied").as_ref())
    );

    // 切换到 Codex，应生成合法 TOML 并正确转义 Windows 反斜杠。
    click(visual, "mcp-stdio-client-codex");
    click(visual, "mcp-stdio-copy-config");
    let codex_text = visual
        .update(|_, app| app.read_from_clipboard().and_then(|item| item.text()))
        .expect("Codex stdio config copied");
    assert!(codex_text.contains("[mcp_servers.kerminal]"));
    assert!(codex_text.contains(r#"command = "C:\\Program Files\\Kerminal\\kerminal-mcp.exe""#));
    assert!(codex_text.contains("[mcp_servers.kerminal.env]"));
    assert!(codex_text.contains(r#"KERMINAL_CONFIG_ROOT = "C:\\Temp\\kerminal-isolated""#));

    // 切换到 Pi，应生成符合 ~/.pi/agent/mcp.json 的 mcpServers JSON。
    click(visual, "mcp-stdio-client-pi");
    click(visual, "mcp-stdio-copy-config");
    let pi_text = visual
        .update(|_, app| app.read_from_clipboard().and_then(|item| item.text()))
        .expect("Pi stdio config copied");
    let pi_json: serde_json::Value =
        serde_json::from_str(&pi_text).expect("Pi config must be valid JSON");
    assert_eq!(
        pi_json["mcpServers"]["kerminal"]["command"],
        r"C:\Program Files\Kerminal\kerminal-mcp.exe"
    );

    // 复制路径按钮单独写入可执行文件绝对路径。
    click(visual, "mcp-stdio-copy-command");
    let path_text = visual
        .update(|_, app| app.read_from_clipboard().and_then(|item| item.text()))
        .expect("stdio command path copied");
    assert_eq!(path_text, r"C:\Program Files\Kerminal\kerminal-mcp.exe");

    // 当同目录缺少 kerminal-mcp 时，页面展示克制的缺失提示，不隐藏预期路径。
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            if let Some(launch) = panel.mcp_settings.stdio_launch.as_mut() {
                launch.executable_exists = false;
            }
            cx.notify();
        });
    });
    super::draw(visual);
    let _ = observed_element(visual, "mcp-stdio-executable-missing");
}

/// 真正点击两次停止再启动，确认超时不会把用户困在显示可点却无效果的按钮上。
#[gpui_kit::test]
fn retries_timed_out_stop_and_can_start_again(app: &mut TestAppContext) {
    let control = RuntimeFixture::new(running(), true);
    let (runtime, panel, _, visual) = fixture_with_mcp(app, Some(control.clone()));
    open_http_mcp_settings(visual);
    click(visual, "mcp-connection-info-toggle");
    assert_copy_state(visual, true);
    click(visual, "mcp-settings-toggle");
    assert_eq!(
        observed_element(visual, "mcp-settings-toggle").label(),
        Some(crate::locale::text("停止中…", "Stopping…").as_ref())
    );
    assert_copy_state(visual, false);
    pump_runtime(&runtime, visual);
    let toggle = observed_element(visual, "mcp-settings-toggle");
    assert_eq!(
        toggle.label(),
        Some(crate::locale::text("重试停止", "Retry stop").as_ref())
    );
    assert_copy_state(visual, false);
    assert_eq!(control.counts(), (0, 1));
    assert_eq!(
        visual.update(|_, app| panel.read(app).connectivity.mcp_status.clone()),
        Some(
            crate::locale::text(
                "停止未完成，请点击“重试停止”继续清理。",
                "Stopping did not finish. Choose Retry stop to finish cleanup.",
            )
            .to_string()
        )
    );

    click(visual, "mcp-settings-toggle");
    pump_runtime(&runtime, visual);
    assert_eq!(control.counts(), (0, 2));
    assert_eq!(control.snapshot().state, McpRuntimeState::Stopped);
    assert_copy_state(visual, false);

    click(visual, "mcp-settings-toggle");
    pump_runtime(&runtime, visual);
    assert_eq!(control.counts(), (1, 2));
    assert_eq!(control.snapshot().state, McpRuntimeState::Running);
    assert_copy_state(visual, true);
}

/// 局域网启动后展示 0.0.0.0 监听地址，并把运行中 listener 的网卡地址填入复制列表。
#[gpui_kit::test]
fn lan_start_shows_listen_address_and_live_interfaces(app: &mut TestAppContext) {
    let control = RuntimeFixture::new(McpRuntimeSnapshot::stopped(), false);
    let (runtime, panel, repository, visual) = fixture_with_mcp(app, Some(control.clone()));
    *control.repository.lock().unwrap() = Some(repository.clone());
    open_http_mcp_settings(visual);
    click(visual, "mcp-bind-lan");
    click(visual, "mcp-settings-toggle");
    pump_runtime(&runtime, visual);
    pump_runtime(&runtime, visual);
    assert_eq!(control.snapshot().state, McpRuntimeState::Running);
    assert_eq!(
        visual.update(|_, app| panel.read(app).mcp_settings.addresses.clone()),
        vec![std::net::Ipv4Addr::new(192, 168, 1, 20)]
    );
    click(visual, "mcp-connection-info-toggle");
    assert_eq!(
        observed_element(visual, "mcp-listen-address").label(),
        Some("http://0.0.0.0:37657/mcp")
    );
    assert_eq!(
        observed_element(visual, "mcp-lan-address-192.168.1.20").label(),
        Some("192.168.1.20")
    );
    assert_eq!(
        observed_element(visual, "mcp-connect-address").label(),
        Some("http://192.168.1.20:37657/mcp")
    );
    assert_eq!(
        observed_element(visual, "mcp-settings-copy-json").label(),
        Some(crate::locale::text("复制局域网配置", "Copy LAN config").as_ref())
    );
    click(visual, "mcp-config-local");
    assert_eq!(
        observed_element(visual, "mcp-connect-address").label(),
        Some("http://127.0.0.1:37657/mcp")
    );
    assert_eq!(
        observed_element(visual, "mcp-settings-copy-json").label(),
        Some(crate::locale::text("复制 JSON", "Copy JSON").as_ref())
    );

    click(visual, "mcp-lan-address-192.168.1.20");
    visual.update(|_, app| {
        app.write_to_clipboard(ClipboardItem::new_string("MCP LAN sentinel".to_owned()));
    });
    click(visual, "mcp-settings-copy-json");
    pump_runtime(&runtime, visual);
    let copied = visual
        .update(|_, app| app.read_from_clipboard().and_then(|item| item.text()))
        .expect("LAN client configuration was not copied");
    let json: serde_json::Value = serde_json::from_str(&copied).expect("valid LAN JSON");
    assert_eq!(
        json["mcpServers"]["kerminal"]["url"],
        "http://192.168.1.20:37657/mcp"
    );
    assert_eq!(
        json["mcpServers"]["kerminal"]["headers"]["Authorization"],
        "Bearer synthetic-token"
    );
    assert_eq!(
        observed_element(visual, "mcp-settings-copy-json").label(),
        Some(crate::locale::text("已复制", "Copied").as_ref())
    );
}

/// 其它调用方正在启动时禁用动作，避免重复提交和“启动”按钮无反馈。
#[gpui_kit::test]
fn shared_start_in_progress_disables_toggle(app: &mut TestAppContext) {
    let mut snapshot = McpRuntimeSnapshot::stopped();
    snapshot.state = McpRuntimeState::Starting;
    let control = RuntimeFixture::new(snapshot, false);
    let (runtime, _panel, _, visual) = fixture_with_mcp(app, Some(control.clone()));
    open_http_mcp_settings(visual);
    let toggle = observed_element(visual, "mcp-settings-toggle");
    assert_eq!(
        toggle.label(),
        Some(crate::locale::text("启动中…", "Starting…").as_ref())
    );
    click(visual, "mcp-settings-toggle");
    pump_runtime(&runtime, visual);
    assert_eq!(control.counts(), (0, 0));
}

/// 重试按需启动的同步只恢复地址可用性，避免悄悄开启下次自动启动。
#[gpui_kit::test]
fn retries_endpoint_sync_before_enabling_copy(app: &mut TestAppContext) {
    let mut snapshot = running();
    snapshot.state = McpRuntimeState::Synchronizing;
    snapshot.client_json = None;
    snapshot.endpoint_sync_pending = true;
    let control = RuntimeFixture::new(snapshot, false);
    let (runtime, _panel, repository, visual) = fixture_with_mcp(app, Some(control.clone()));
    *control.repository.lock().unwrap() = Some(repository.clone());
    open_http_mcp_settings(visual);
    click(visual, "mcp-connection-info-toggle");
    assert_eq!(
        observed_element(visual, "mcp-settings-toggle").label(),
        Some(crate::locale::text("重试同步", "Retry sync").as_ref())
    );
    assert_copy_state(visual, false);
    click(visual, "mcp-settings-toggle");
    pump_runtime(&runtime, visual);
    assert_eq!(control.counts(), (1, 0));
    assert!(!repository.snapshot().0.mcp.auto_start);
    assert!(!control.snapshot().endpoint_sync_pending);
    assert_copy_state(visual, true);
}

/// 重复选择与改回原值不应阻止启动；非法端口只保留草稿，不到达运行态端口。
#[gpui_kit::test]
fn listener_draft_tracks_real_changes_and_validates_before_start(app: &mut TestAppContext) {
    let control = RuntimeFixture::new(McpRuntimeSnapshot::stopped(), false);
    let (runtime, panel, _, visual) = fixture_with_mcp(app, Some(control.clone()));
    open_http_mcp_settings(visual);
    click(visual, "mcp-bind-loopback");
    assert!(!visual.update(|_, app| panel.read(app).mcp_settings.edited));
    click(visual, "mcp-bind-lan");
    assert!(visual.update(|_, app| panel.read(app).mcp_settings.edited));
    click(visual, "mcp-bind-loopback");
    assert!(!visual.update(|_, app| panel.read(app).mcp_settings.edited));

    let original = visual.update(|_, app| {
        panel
            .read(app)
            .mcp_settings
            .port
            .read(app)
            .value()
            .to_string()
    });
    for invalid in ["0", "65536", "abc", "+37657"] {
        click(visual, "mcp-settings-port");
        visual.simulate_keystrokes("secondary-a backspace");
        visual.simulate_input(invalid);
        super::draw(visual);
        assert!(visual.update(|_, app| panel.read(app).mcp_settings.valid_port(app).is_none()));
        click(visual, "mcp-settings-toggle");
        pump_runtime(&runtime, visual);
        assert_eq!(control.counts(), (0, 0));
    }
    click(visual, "mcp-settings-port");
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input(&original);
    super::draw(visual);
    assert!(!visual.update(|_, app| panel.read(app).mcp_settings.edited));
    click(visual, "mcp-settings-toggle");
    pump_runtime(&runtime, visual);
    assert_eq!(control.counts(), (1, 0));
    click(visual, "mcp-settings-port");
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input("invalid");
    super::draw(visual);
    click(visual, "mcp-settings-toggle");
    pump_runtime(&runtime, visual);
    assert_eq!(control.counts(), (1, 1));
}

/// 运行中修改不重启；停止后启动才保存新端口，保存失败保留输入且可直接重试。
#[gpui_kit::test]
fn toggle_saves_latest_draft_only_before_start_and_retries_failed_save(app: &mut TestAppContext) {
    let control = RuntimeFixture::new(running(), false);
    let (runtime, panel, repository, visual) = fixture_with_mcp(app, Some(control.clone()));
    *control.repository.lock().unwrap() = Some(repository.clone());
    open_http_mcp_settings(visual);
    click(visual, "mcp-settings-port");
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input("37659");
    super::draw(visual);
    assert_eq!(repository.snapshot().0.mcp.port, 37657);
    let _ = observed_element(visual, "mcp-settings-restart-hint");
    click(visual, "mcp-settings-toggle");
    pump_runtime(&runtime, visual);
    assert_eq!(control.counts(), (0, 1));
    assert_eq!(repository.snapshot().0.mcp.port, 37657);

    control.fail_next_apply.store(true, Ordering::SeqCst);
    click(visual, "mcp-settings-toggle");
    pump_runtime(&runtime, visual);
    assert_eq!(control.counts(), (0, 1));
    assert!(visual.update(|_, app| panel.read(app).mcp_settings.edited));
    assert_eq!(repository.snapshot().0.mcp.port, 37657);

    click(visual, "mcp-settings-toggle");
    pump_runtime(&runtime, visual);
    pump_runtime(&runtime, visual);
    assert_eq!(control.counts(), (1, 1));
    assert_eq!(repository.snapshot().0.mcp.port, 37659);
    assert_eq!(
        control.snapshot().endpoint.as_deref(),
        Some("http://127.0.0.1:37659/mcp")
    );
    assert!(!visual.update(|_, app| panel.read(app).mcp_settings.edited));
}

/// 未落盘的未知回执即便 revision 未变化，也能只读核对后保留输入，下一次点击才重试。
#[gpui_kit::test]
fn reconciles_unknown_unsaved_mcp_draft_without_replaying_start(app: &mut TestAppContext) {
    verify_unknown_readback(app, false);
}

/// 已落盘的未知回执确认新值后不自行启动，避免核对动作变成第二次网络副作用。
#[gpui_kit::test]
fn reconciles_unknown_saved_mcp_draft_without_replaying_start(app: &mut TestAppContext) {
    verify_unknown_readback(app, true);
}

/// 两种未知结果共用生产按钮和仓储回读，区别仅是故障发生在 CAS 前还是 CAS 后。
fn verify_unknown_readback(app: &mut TestAppContext, saved: bool) {
    let control = RuntimeFixture::new(McpRuntimeSnapshot::stopped(), false);
    let (runtime, panel, repository, visual) = fixture_with_mcp(app, Some(control.clone()));
    *control.repository.lock().unwrap() = Some(repository.clone());
    if saved {
        control.unknown_after_apply.store(true, Ordering::SeqCst);
    } else {
        control.unknown_before_apply.store(true, Ordering::SeqCst);
    }
    open_http_mcp_settings(visual);
    click(visual, "mcp-settings-port");
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input("37661");
    click(visual, "mcp-settings-toggle");
    for _ in 0..3 {
        pump_runtime(&runtime, visual);
    }
    assert_eq!(control.counts(), (0, 0));
    assert_eq!(
        repository.snapshot().0.mcp.port,
        if saved { 37661 } else { 37657 }
    );
    assert!(!visual.update(|_, app| panel.read(app).mcp_settings.outcome_unknown));
    assert_eq!(
        visual.update(|_, app| panel.read(app).mcp_settings.edited),
        !saved
    );
    assert_eq!(
        visual.update(|_, app| panel.read(app).mcp_settings.valid_port(app)),
        Some(37661)
    );
    click(visual, "mcp-settings-toggle");
    for _ in 0..3 {
        pump_runtime(&runtime, visual);
    }
    assert_eq!(control.counts(), (1, 0));
    assert_eq!(repository.snapshot().0.mcp.port, 37661);
}

/// 真实按钮必须接到持久化手动入口：启动先写 auto_start=true，停止先写 false，
/// 且设置草稿只通过权威回读采用新偏好。
#[gpui_kit::test]
fn manual_toggle_persists_auto_start_through_real_buttons(app: &mut TestAppContext) {
    let control = RuntimeFixture::new(McpRuntimeSnapshot::stopped(), false);
    let (runtime, panel, repository, visual) = fixture_with_mcp(app, Some(control.clone()));
    *control.repository.lock().unwrap() = Some(repository.clone());
    open_http_mcp_settings(visual);
    click(visual, "mcp-settings-toggle");
    for _ in 0..3 {
        pump_runtime(&runtime, visual);
    }
    assert_eq!(control.counts(), (1, 0));
    assert_eq!(control.snapshot().state, McpRuntimeState::Running);
    assert!(repository.snapshot().0.mcp.auto_start);
    assert!(visual.update(|_, app| {
        panel
            .read(app)
            .settings
            .as_ref()
            .is_some_and(|draft| draft.value().mcp.auto_start)
    }));

    click(visual, "mcp-settings-toggle");
    for _ in 0..3 {
        pump_runtime(&runtime, visual);
    }
    assert_eq!(control.counts(), (1, 1));
    assert_eq!(control.snapshot().state, McpRuntimeState::Stopped);
    assert!(!repository.snapshot().0.mcp.auto_start);
    assert!(visual.update(|_, app| {
        panel
            .read(app)
            .settings
            .as_ref()
            .is_some_and(|draft| !draft.value().mcp.auto_start)
    }));
}

/// 监听草稿正在编辑时，watcher 只带回 auto_start 变化也不能误报端口/范围冲突；
/// 偏好仍需进入确认视图，供失败后的关闭入口使用。
#[gpui_kit::test]
fn auto_start_only_readback_keeps_listener_draft_without_conflict(app: &mut TestAppContext) {
    let control = RuntimeFixture::new(McpRuntimeSnapshot::stopped(), false);
    let (_runtime, panel, _repository, visual) = fixture_with_mcp(app, Some(control));
    open_http_mcp_settings(visual);
    click(visual, "mcp-settings-port");
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input("37659");
    super::draw(visual);
    assert!(visual.update(|_, app| panel.read(app).mcp_settings.edited));

    let changed = visual.update(|_, app| {
        let mut settings = panel
            .read(app)
            .settings
            .as_ref()
            .expect("settings loaded")
            .value()
            .mcp
            .clone();
        settings.auto_start = true;
        settings
    });
    visual.update(|window, app| {
        panel.update(app, |panel, cx| {
            panel.mcp_settings.sync(&changed, window, cx);
            cx.notify();
        });
    });
    assert!(visual.update(|_, app| panel.read(app).mcp_settings.edited));
    assert!(!visual.update(|_, app| panel.read(app).mcp_settings.conflict));
    assert!(visual.update(|_, app| panel.read(app).mcp_settings.confirmed_auto_start));
}

/// 启动失败后 auto_start 仍为 true 时保留重试入口，并允许在无 endpoint 的
/// Failed 状态关闭自动启动，避免端口冲突把用户困在反复失败的按钮上。
#[gpui_kit::test]
fn failed_manual_start_can_turn_off_auto_start_without_endpoint(app: &mut TestAppContext) {
    let control = RuntimeFixture::new(McpRuntimeSnapshot::stopped(), false);
    let (runtime, _panel, repository, visual) = fixture_with_mcp(app, Some(control.clone()));
    *control.repository.lock().unwrap() = Some(repository.clone());
    control.fail_next_manual_start.store(true, Ordering::SeqCst);
    open_http_mcp_settings(visual);
    click(visual, "mcp-settings-toggle");
    for _ in 0..3 {
        pump_runtime(&runtime, visual);
    }
    assert_eq!(control.counts(), (1, 0));
    assert_eq!(control.snapshot().state, McpRuntimeState::Failed);
    assert!(control.snapshot().endpoint.is_none());
    assert!(repository.snapshot().0.mcp.auto_start);
    assert_eq!(
        observed_element(visual, "mcp-settings-toggle").label(),
        Some(crate::locale::text("启动", "Start").as_ref())
    );
    let disable = observed_element(visual, "mcp-auto-start-disable");
    assert_eq!(
        disable.label(),
        Some(crate::locale::text("关闭自动启动", "Turn off auto start").as_ref())
    );

    click(visual, "mcp-auto-start-disable");
    for _ in 0..3 {
        pump_runtime(&runtime, visual);
    }
    assert_eq!(control.counts(), (1, 1));
    assert_eq!(control.snapshot().state, McpRuntimeState::Stopped);
    assert!(!repository.snapshot().0.mcp.auto_start);
}
