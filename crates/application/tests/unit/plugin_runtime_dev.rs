//! Regression tests for dev resource generation rollover and instance close races.
//! @author kongweiguang

use std::sync::{Weak, atomic::AtomicUsize};

use crate::plugin_ports::PluginProcessMessage;
use kerminal_domain::plugins::PluginVersion;
use kerminal_plugin_protocol::{ManifestPolicy, ValidatedPackage, parse_manifest};
use tokio::sync::Notify;

use super::*;

struct TestProcess {
    states: Mutex<BTreeMap<PluginId, u64>>,
    calls: Mutex<Vec<(PluginId, u64, String, Value)>>,
    restarts: AtomicUsize,
    pause_restart: AtomicBool,
    restart_entered: Notify,
    restart_release: Notify,
    pause_close: AtomicBool,
    close_entered: Notify,
    close_release: Notify,
    events: broadcast::Sender<PluginProcessMessage>,
}

impl TestProcess {
    /// The test process keeps each plugin its own generation, exposing implementations that accidentally restart all plugins.
    fn new() -> Self {
        Self {
            states: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(Vec::new()),
            restarts: AtomicUsize::new(0),
            pause_restart: AtomicBool::new(false),
            restart_entered: Notify::new(),
            restart_release: Notify::new(),
            pause_close: AtomicBool::new(false),
            close_entered: Notify::new(),
            close_release: Notify::new(),
            events: broadcast::channel(32).0,
        }
    }
}

#[async_trait]
impl PluginProcessPort for TestProcess {
    /// Routing itself does not participate in this test group; no extra service ownership is kept.
    fn register_host_router(&self, _: Weak<dyn PluginHostRouter>) -> AppResult<()> {
        Ok(())
    }

    /// State is decided by the process simulator generation; the ready state of other plugins must never be shared.
    fn state(&self, plugin: &PluginId) -> AppResult<PluginRuntimeState> {
        Ok(PluginRuntimeState::Ready {
            generation: *self
                .states
                .lock()
                .expect("states")
                .get(plugin)
                .unwrap_or(&1),
        })
    }

    /// The first open triggers no restart and only returns the plugin current generation.
    async fn activate(&self, plugin: &PluginId, _: Instant) -> AppResult<u64> {
        Ok(*self
            .states
            .lock()
            .expect("states")
            .entry(plugin.clone())
            .or_insert(1))
    }

    /// Simulate directed stop inside a controlled barrier so the host view can close within the lost-contact window.
    async fn restart(&self, plugin: &PluginId, _: Instant) -> AppResult<u64> {
        self.restarts.fetch_add(1, Ordering::SeqCst);
        if self.pause_restart.load(Ordering::SeqCst) {
            self.restart_entered.notify_one();
            self.restart_release.notified().await;
        }
        let generation = {
            let mut states = self.states.lock().expect("states");
            let generation = states.entry(plugin.clone()).or_insert(1);
            *generation += 1;
            *generation
        };
        let _ = self.events.send(PluginProcessMessage {
            plugin: plugin.clone(),
            generation,
            method: "$/process-state".into(),
            params: json!({"state":"ready"}),
        });
        Ok(generation)
    }

    /// An empty open acknowledgement verifies recovery never depends on the plugin happening to return a data field.
    async fn call(
        &self,
        plugin: &PluginId,
        generation: u64,
        method: &str,
        params: Value,
        _: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<Value> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("已取消"));
        }
        self.calls
            .lock()
            .expect("calls")
            .push((plugin.clone(), generation, method.into(), params));
        if method == "view.close" && self.pause_close.load(Ordering::SeqCst) {
            self.close_entered.notify_one();
            self.close_release.notified().await;
        }
        Ok(json!({}))
    }

    /// Show/hide notifications never change the open call count required by the test.
    async fn notify(&self, _: &PluginId, _: u64, _: &str, _: Value, _: Instant) -> AppResult<()> {
        Ok(())
    }

    /// Use a real broadcast queue, covering coordination between ready events and explicit reopens.
    fn subscribe(&self) -> broadcast::Receiver<PluginProcessMessage> {
        self.events.subscribe()
    }

    /// This test starts no OS process; closing has no extra resources.
    async fn shutdown_until(&self, _: Instant) -> AppResult<()> {
        Ok(())
    }
}

struct TestHost;

#[async_trait]
impl PluginHostApi for TestHost {
    /// Hot reload must never call host side effects; an unexpected call fails directly.
    async fn invoke(
        &self,
        _: &PluginId,
        _: u64,
        _: Option<&PluginViewIdentity>,
        _: &str,
        _: Value,
        _: CancellationToken,
    ) -> Result<Value, PluginHostError> {
        Err(host_error(error_code::METHOD_NOT_FOUND, "unexpected"))
    }
}

/// A small real protocol snapshot avoids the filesystem, letting the test constrain only lifecycle and resource generation rollover.
fn prepared(id: &str, declarative: bool) -> Arc<PreparedPlugin> {
    let manifest = parse_manifest(&serde_json::to_vec(&json!({
        "schema":1,"id":id,"version":"1.0.0","api":"^1.0","publisher":"acme",
        "name":{"en":"Notes"},"description":{"en":"Notes"},
        "runtime":if declarative { json!({"kind":"none"}) } else { json!({"kind":"sidecar","main":{"windows-x86_64":"bin/app.exe","linux-x86_64":"bin/app","macos-x86_64":"bin/app"}}) },
        "views":{"editor":{"kind":"native","file":"editor.json"}}
    })).expect("json"), ManifestPolicy::ThirdParty).expect("manifest");
    Arc::new(PreparedPlugin {
        id: PluginId::parse(id).expect("id"),
        version: PluginVersion::parse("1.0.0").expect("version"),
        directory: std::env::temp_dir().join(id),
        package: Arc::new(ValidatedPackage {
            manifest,
            files: BTreeMap::new(),
            views: BTreeMap::new(),
            configuration_schemas: BTreeMap::new(),
        }),
        native_views: BTreeMap::from([(
            "editor".into(),
            Arc::new(json!({"data":{"text":"initial"}})),
        )]),
        localizations: BTreeMap::new(),
        resources: BTreeMap::new(),
    })
}

/// With two plugins alive, verify reloading one never changes the other plugin instance and wire.
fn fixture(
    declarative: bool,
) -> (
    Arc<PluginRuntimeService>,
    Arc<TestProcess>,
    Arc<PreparedPlugin>,
    Arc<PreparedPlugin>,
) {
    let one = prepared("acme.notes", declarative);
    let two = prepared("acme.other", declarative);
    let process = Arc::new(TestProcess::new());
    let runtime = PluginRuntimeService::new(
        vec![
            PluginRuntimeDescriptor::from_prepared(one.clone()),
            PluginRuntimeDescriptor::from_prepared(two.clone()),
        ],
        process.clone(),
        Arc::new(TestHost),
        ApplicationTaskExecutor::new(tokio::runtime::Handle::current()),
    )
    .expect("runtime");
    (runtime, process, one, two)
}

/// The same public instance always reuses its business identity; the process wire must be reassigned by the service on reload.
fn identity(prepared: &PreparedPlugin) -> PluginViewIdentity {
    PluginViewIdentity {
        plugin: prepared.id.clone(),
        view: "editor".into(),
        instance: "one".into(),
        generation: 1,
    }
}

/// A single absolute deadline covers queueing, restart, and view opening without accumulating budget step by step.
fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(3)
}

/// Explicit dev reload waits for the empty open ACK; saved state and other plugins stay valid.
#[tokio::test]
async fn reload_reopens_only_target_with_saved_state_and_acknowledges_empty_reply() {
    let (runtime, process, one, two) = fixture(false);
    let state = PluginViewSavedState {
        state_version: 1,
        state: json!({"draft":"saved"}),
    };
    for plugin in [&one, &two] {
        runtime
            .open(
                identity(plugin),
                json!({"scope":"tab"}),
                Some(state.clone()),
                deadline(),
                CancellationToken::new(),
            )
            .await
            .expect("open");
    }
    let old = process.calls.lock().expect("calls").clone();
    let mut changed = one.as_ref().clone();
    changed.native_views.insert(
        "editor".into(),
        Arc::new(json!({"data":{"text":"updated"}})),
    );
    let mut events = runtime.subscribe();
    assert_eq!(
        runtime
            .dev_reload(Arc::new(changed), deadline(), CancellationToken::new())
            .await
            .expect("reload"),
        2
    );
    let calls = process.calls.lock().expect("calls").clone();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2].0, one.id);
    assert_ne!(calls[2].3["instance"], old[0].3["instance"]);
    assert_eq!(calls[2].3["state"], state.state);
    assert_eq!(
        runtime.cached_state(&identity(&two)).expect("other"),
        Some(state)
    );
    assert_eq!(
        runtime
            .prepared_plugin(&one.id)
            .expect("resource")
            .native_views["editor"]["data"]["text"],
        "updated"
    );
    let mut acknowledged = false;
    while let Ok(event) = events.try_recv() {
        if matches!(event, PluginRuntimeEvent::ViewReopened { identity: ref id, process_generation: 2 } if id == &identity(&one))
        {
            acknowledged = true;
        }
    }
    assert!(acknowledged);
}

/// Invalid declarations fail before revoking instances or stopping processes; currently usable resources stay fully intact.
#[tokio::test]
async fn manifest_change_is_rejected_before_restart_or_resource_replacement() {
    let (runtime, process, original, _) = fixture(false);
    let mut changed = original.as_ref().clone();
    Arc::make_mut(&mut changed.package).manifest.publisher = "other".into();
    assert!(
        runtime
            .dev_reload(Arc::new(changed), deadline(), CancellationToken::new())
            .await
            .is_err()
    );
    assert_eq!(process.restarts.load(Ordering::SeqCst), 0);
    assert!(Arc::ptr_eq(
        &runtime.prepared_plugin(&original.id).expect("original"),
        &original
    ));
}

/// A close during the restart window first deletes the lost-contact binding; once the new process is ready, a closed view is never recreated.
#[tokio::test]
async fn close_during_restart_does_not_resurrect_the_instance() {
    let (runtime, process, original, _) = fixture(false);
    let target = identity(&original);
    runtime
        .open(
            target.clone(),
            json!({}),
            None,
            deadline(),
            CancellationToken::new(),
        )
        .await
        .expect("open");
    process.pause_restart.store(true, Ordering::SeqCst);
    let reload = {
        let runtime = runtime.clone();
        let original = original.clone();
        tokio::spawn(async move {
            runtime
                .dev_reload(original, deadline(), CancellationToken::new())
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(2), process.restart_entered.notified())
        .await
        .expect("restart entered");
    runtime
        .close(&target, deadline())
        .await
        .expect("close disconnected");
    process.restart_release.notify_one();
    reload.await.expect("task").expect("reload");
    assert_eq!(process.calls.lock().expect("calls").len(), 1);
    assert!(runtime.cached_state(&target).is_err());
}

/// An instance whose close has started but whose acknowledgement has not arrived is not a reopen target, even if the process rolls generation at that moment.
#[tokio::test]
async fn reload_does_not_reopen_a_view_whose_close_is_already_waiting() {
    let (runtime, process, original, _) = fixture(false);
    let target = identity(&original);
    runtime
        .open(
            target.clone(),
            json!({}),
            None,
            deadline(),
            CancellationToken::new(),
        )
        .await
        .expect("open");
    process.pause_close.store(true, Ordering::SeqCst);
    let close = {
        let runtime = runtime.clone();
        let target = target.clone();
        tokio::spawn(async move { runtime.close(&target, deadline()).await })
    };
    tokio::time::timeout(Duration::from_secs(2), process.close_entered.notified())
        .await
        .expect("close entered");
    let reload = {
        let runtime = runtime.clone();
        tokio::spawn(async move {
            runtime
                .dev_reload(original, deadline(), CancellationToken::new())
                .await
        })
    };
    process.close_release.notify_one();
    close.await.expect("task").expect("close");
    reload.await.expect("task").expect("reload");
    assert_eq!(
        process
            .calls
            .lock()
            .expect("calls")
            .iter()
            .filter(|(_, _, method, _)| method == "view.open")
            .count(),
        1
    );
    assert!(runtime.cached_state(&target).is_err());
}

/// Cancellation before start must not trigger any replacement or process restart.
#[tokio::test]
async fn cancelled_reload_preserves_previous_resources() {
    let (runtime, process, original, _) = fixture(false);
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    assert!(matches!(
        runtime.dev_reload(original, deadline(), cancellation).await,
        Err(AppError::Cancelled { .. })
    ));
    assert_eq!(process.restarts.load(Ordering::SeqCst), 0);
}

/// Pure-declaration plugins also replace already-open view data; empty processes must never be started just to implement hot reload.
#[tokio::test]
async fn declarative_reload_updates_data_without_starting_a_process() {
    let (runtime, process, original, _) = fixture(true);
    runtime
        .open(
            identity(&original),
            json!({}),
            None,
            deadline(),
            CancellationToken::new(),
        )
        .await
        .expect("open");
    let mut changed = original.as_ref().clone();
    changed
        .native_views
        .insert("editor".into(), Arc::new(json!({"data":{"text":"new"}})));
    assert_eq!(
        runtime
            .dev_reload(Arc::new(changed), deadline(), CancellationToken::new())
            .await
            .expect("reload"),
        0
    );
    assert_eq!(
        runtime
            .cached_data(&identity(&original))
            .expect("data")
            .expect("exists")["text"],
        "new"
    );
    assert_eq!(process.restarts.load(Ordering::SeqCst), 0);
}
