//! The production button on the MCP settings page has resumed its functionality, covering the changes in recovery and sharing status after the timeout period ends.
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
    /// Only causes the next manual start to fail after the auto_start has been executed. This allows for the recurrence of port conflicts, while still maintaining previous preferences.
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
    /// Recreate the cleanup process under a timeout condition, without relying on real-time network waiting or manipulating internal panel states.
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

    /// The port count confirms that the correct action was selected, rather than simply checking the button text.
    fn counts(&self) -> (usize, usize) {
        let state = self.state.lock().unwrap();
        (state.starts, state.stops)
    }

    /// The persistence of manual start/stop operations is ensured through real-world testing in the
    /// repository. This means that UI tests will verify the actual disk values, rather than just
    /// the state stored in the fixture’s memory.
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
    /// The shared snapshot simulates updates from other callers during operation. It is not allowed to directly modify the panel cache during testing.
    fn snapshot(&self) -> McpRuntimeSnapshot {
        self.state.lock().unwrap().snapshot.clone()
    }

    /// Every time the system starts up, it first reads the confirmed port numbers in the storage. This ensures that the draft data is saved first, and then the process is initiated after the necessary checks are completed.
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

    /// Manually starting requires first persisting to disk with auto_start=true, and then reusing
    /// resources to continue the process. If the startup fails, it is preferred to retain the
    /// existing state. This is exactly why the UI needs to provide a real option to “turn off
    /// automatic startup”.
    async fn start_manually(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<McpRuntimeSnapshot> {
        self.persist_auto_start(true).await?;
        self.start(cancellation).await
    }

    /// Save the results of real-world testing before starting the CAS simulation. If there are any failures, do not trigger the start process.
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
        // Consistent with the production adapter: The listening configuration is only modified in terms of parameters. The activation and deactivation of services are managed separately.
        let auto_start = loaded.mcp.auto_start;
        loaded.mcp = settings;
        loaded.mcp.auto_start = auto_start;
        let saved = repository.save_settings(loaded, expected_revision).await?;
        if self.unknown_after_apply.swap(false, Ordering::SeqCst) {
            return Err(AppError::outcome_unknown("MCP fixture after save"));
        }
        Ok(saved)
    }

    /// For the first time, the address of the “owner” is no longer retained, but the replicable configurations are still preserved. Retries require reaching the stop port again.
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

    /// Manually stop persisting to disk, set auto_start to false, then perform cleanup. In case of
    /// failure, there is no endpoint available, but it is still necessary to allow for disabling
    /// preferences. Therefore, the endpoint will no longer be reused in the gate process.
    async fn stop_manually_until(&self, deadline: Instant) -> AppResult<McpRuntimeSnapshot> {
        self.persist_auto_start(false).await?;
        self.stop_until(deadline).await
    }

    /// Fixtures do not own any system resources; they simply reuse the lifecycle boundaries of traits.
    fn begin_shutdown(&self) {}

    /// The running listeners only announce the actual network card addresses that are included in the allowlist.
    async fn lan_addresses(&self) -> AppResult<Vec<std::net::Ipv4Addr>> {
        if self.snapshot().state != McpRuntimeState::Running {
            return Err(AppError::conflict("fixture MCP is stopped"));
        }
        Ok(vec![std::net::Ipv4Addr::new(192, 168, 1, 20)])
    }

    /// Only the path information is copied; masks are used for preview purposes, while composite tokens are utilized to verify the copied content during testing.
    async fn lan_client_config(&self, address: std::net::Ipv4Addr) -> AppResult<McpClientConfig> {
        Ok(McpClientConfig::new(format!(
            "{{\"mcpServers\":{{\"kerminal\":{{\"type\":\"http\",\"url\":\"http://{address}:37657/mcp\",\"headers\":{{\"Authorization\":\"Bearer synthetic-token\"}}}}}}}}"
        )))
    }

    /// Testing completion is not counted as part of the user’s actions, which facilitates the detection of errors during route execution.
    async fn shutdown_until(&self, _: Instant) -> AppResult<()> {
        Ok(())
    }
}

/// Legal configurations are only returned by the “Running” status. The addresses provided are test data, and no actual network services are initiated.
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

/// The underlying GPUI does not expose the aria-disabled attribute. Whether the copy operation is available can be determined by checking the actual clipboard contents after clicking.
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

/// For HTTP regression testing, first switch to the "HTTP Service" tab, keeping it separate from the default "Local STDIO" entry.
///
/// @author kongweiguang
fn open_http_mcp_settings(visual: &mut VisualTestContext) {
    click(visual, "preferences-nav-mcp");
    click(visual, "mcp-access-mode-http");
}

/// The "Local STDIO" view is enabled by default. You don’t need to start the HTTP service to switch between Claude/Codex/Pi templates and copy their configurations.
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

    // By default, Claude is selected as the option. The copied result should be a valid JSON file containing env.KERMINAL_CONFIG_ROOT as part of its content.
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

    // When switching to Codex, a valid TOML file should be generated, and Windows backslashes should be handled correctly.
    click(visual, "mcp-stdio-client-codex");
    click(visual, "mcp-stdio-copy-config");
    let codex_text = visual
        .update(|_, app| app.read_from_clipboard().and_then(|item| item.text()))
        .expect("Codex stdio config copied");
    assert!(codex_text.contains("[mcp_servers.kerminal]"));
    assert!(codex_text.contains(r#"command = "C:\\Program Files\\Kerminal\\kerminal-mcp.exe""#));
    assert!(codex_text.contains("[mcp_servers.kerminal.env]"));
    assert!(codex_text.contains(r#"KERMINAL_CONFIG_ROOT = "C:\\Temp\\kerminal-isolated""#));

    // When switching to the Pi environment, a JSON file named mcpServers should be generated, and this file should conform to the format specified in the ~/.pi/agent/mcp.json configuration file.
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

    // The “Copy Path” button allows you to enter the absolute path of the executable file. This information should be written directly into the executable file.
    click(visual, "mcp-stdio-copy-command");
    let path_text = visual
        .update(|_, app| app.read_from_clipboard().and_then(|item| item.text()))
        .expect("stdio command path copied");
    assert_eq!(path_text, r"C:\Program Files\Kerminal\kerminal-mcp.exe");

    // When the kerminal-mcp file is missing from the same directory, a message indicating the absence of this file will be displayed on the page. The expected path is not hidden in this case.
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

/// It actually stops after being clicked twice and then starts again. This ensures that the user is not left waiting for a button that seems clickable but has no effect.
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

/// After the local network is initialized, it will display the listening address 0.0.0.0. Also, the network card address of the running listener should be added to the clipboard.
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

/// Other callers are disabling the action while they are starting up, to prevent duplicate submissions and ensure that the “Start” button provides proper feedback.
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

/// Retrying the asynchronous process only restores the availability of the addresses, preventing any potential automatic re-starting without notice.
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

/// Repeated selections and returning to the original values should not prevent the system from starting up. Illegal ports are only kept as drafts; they never reach the active state.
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

/// Modifications during operation do not require a restart. Only after the process stops can new ports be assigned. If saving fails, the current settings will remain intact, and retrying is possible.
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

/// Even if the unknown receipt that has not been persisted to disk remains unchanged, it will still be kept as input after a read-check. Only on the next click will it be retried.
#[gpui_kit::test]
fn reconciles_unknown_unsaved_mcp_draft_without_replaying_start(app: &mut TestAppContext) {
    verify_unknown_readback(app, false);
}

/// The unknown acknowledgments that have already persisted to disk will not automatically trigger new actions, thereby avoiding the need for double network processing.
#[gpui_kit::test]
fn reconciles_unknown_saved_mcp_draft_without_replaying_start(app: &mut TestAppContext) {
    verify_unknown_readback(app, true);
}

/// Both unknown results share the production button and read-back function. The only difference lies in whether the failure occurs before or after the CAS.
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

/// The real button must be connected to a persistent manual entry: When starting, set
/// auto_start=true; when stopping, set false. Additionally, set the draft mode to use only
/// authoritative read-back for new preferences.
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

/// When the draft is being edited, the watcher only reports changes related to auto_start. This
/// prevents false alarms regarding port/range conflicts. It’s still necessary to enter the
/// preferences in the confirmation view, so that you can properly close the application in case of
/// failures.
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

/// When the startup fails, if auto_start is still set to true, a retry mechanism is retained. This
/// allows the system to stop automatically starting up when there are no endpoints available,
/// thereby avoiding port conflicts and preventing users from being trapped in an endless cycle of
/// failed attempts.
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
