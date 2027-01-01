//! The tag events must originate from the actual root navigation layer, and must be delivered via the official application event system.
//! @author kongweiguang

use super::*;
use crate::features::workspace_tabs::WorkspaceTabEvent;
use async_trait::async_trait;
use kerminal_application::{
    plugin_host_api::PluginEventSubscriptions,
    plugin_ports::{PluginHostRouter, PluginProcessMessage, PluginProcessPort},
};
use kerminal_domain::plugins::{PluginId as RuntimePluginId, PluginRuntimeState};
use serde_json::{Value, json};
use std::{sync::Weak, time::Instant};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct EventProcess {
    sent: Mutex<Vec<Value>>,
}

#[async_trait]
impl PluginProcessPort for EventProcess {
    /// This regression does not involve reverse process calls. It prevents unexpected assembly from misjudging missing bridges as successful ones.
    fn register_host_router(&self, _: Weak<dyn PluginHostRouter>) -> AppResult<()> {
        Err(AppError::unsupported("测试不建立进程路由"))
    }

    /// Subscriptions and official releases of shared fixed generations are still subject to the generation check by the application service.
    fn state(&self, _: &RuntimePluginId) -> AppResult<PluginRuntimeState> {
        Ok(PluginRuntimeState::Ready { generation: 1 })
    }

    /// The native memory contents do not trigger any external processes. Any accidental activation will inevitably lead to test failures.
    async fn activate(&self, _: &RuntimePluginId, _: Instant) -> AppResult<u64> {
        Err(AppError::unsupported("测试不启动进程"))
    }

    /// The navigation only requires one-way events; rejecting RPC prevents tests from bypassing the release path.
    async fn call(
        &self,
        _: &RuntimePluginId,
        _: u64,
        _: &str,
        _: Value,
        _: Instant,
        _: CancellationToken,
    ) -> AppResult<Value> {
        Err(AppError::unsupported("测试不调用进程"))
    }

    /// Only records notifications related to actual deliveries by the event service. The test system does not call any publishing or queue-related interfaces.
    async fn notify(
        &self,
        _: &RuntimePluginId,
        generation: u64,
        method: &str,
        params: Value,
        _: Instant,
    ) -> AppResult<()> {
        assert_eq!(generation, 1);
        assert_eq!(method, "event");
        self.sent.lock().unwrap().push(params);
        Ok(())
    }

    /// The test does not simulate process return; formal event publishing should not rely on this channel.
    fn subscribe(&self) -> broadcast::Receiver<PluginProcessMessage> {
        broadcast::channel(1).1
    }

    /// The substitute does not hold any system resources, and closing it will not cause any running processes to be corrupted.
    async fn shutdown_until(&self, _: Instant) -> AppResult<()> {
        Ok(())
    }
}

/// When the gate is actually opened, activated, and refreshed repeatedly, three sequential notifications must be delivered. The test window first acquires the simulated focus, without bypassing the production navigation gate.
#[gpui_kit::test]
fn root_navigation_publishes_ordered_tab_changes(app: &mut TestAppContext) {
    let provider = PluginId::new("fixture.recovery-provider").unwrap();
    let mut registry = PluginRegistryBuilder::new();
    registry.register_provider(PluginDescriptor::new(provider.clone(), "Fixture", true));
    registry.register_content_type(ContentDescriptor::new(
        ContentTypeId::new("fixture.recovery-content").unwrap(),
        provider.clone(),
        "Event fixture",
    ));
    let registry = Arc::new(registry.freeze().unwrap());
    let factory = Arc::new(RecoveryFactory(Arc::new(FailureSwitches::default())));
    let process = Arc::new(EventProcess::default());
    let events = Arc::new(PluginEventSubscriptions::new(process.clone()));
    events
        .subscribe(
            &RuntimePluginId::parse(provider.as_str()).unwrap(),
            1,
            vec!["tab.changed".into()],
            CancellationToken::new(),
        )
        .unwrap();
    let (runtime, root, _, _, visual) = fixture_with_configuration_and_services(
        app,
        Arc::new(EmptyConfiguration),
        move |services| {
            services
                .with_plugins(registry)
                .with_content_factories(vec![factory])
        },
    );
    settle(&runtime, visual);
    visual.update(|window, app| {
        window.activate_window();
        window.focus(&root.read(app).focus_handle.clone(), app);
    });
    settle(&runtime, visual);
    visual.update(|_, app| {
        root.update(app, |root, _| {
            root.workspace_controller = Some(WorkspaceController::from_missing().unwrap());
            root.workspace_load_pending = false;
            root.services.plugin_events = Some(events);
        });
    });
    let mut tabs = Vec::new();
    for title in ["First", "Second"] {
        tabs.push(visual.update(|window, app| {
            root.update(app, |root, cx| {
                let id = root
                    .open_plugin_tab(
                        &crate::plugins::actions::OpenContentTab {
                            content_id: "fixture.recovery-content".into(),
                            title: title.into(),
                            state_version: 1,
                            state: json!({"text": title}),
                        },
                        window,
                        cx,
                    )
                    .unwrap();
                root.refresh_workspace_views(cx);
                id
            })
        }));
        settle(&runtime, visual);
    }
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            assert!(root.handle_workspace_tab_event(
                &WorkspaceTabEvent::Activate(tabs[0].clone()),
                window,
                cx,
            ));
            root.activate_current_workspace_surface_after_close(window, cx);
            root.refresh_workspace_views(cx);
        });
    });
    settle(&runtime, visual);
    assert_eq!(
        *process.sent.lock().unwrap(),
        vec![
            json!({"name": "tab.changed", "payload": {"tab": tabs[0].as_str()}}),
            json!({"name": "tab.changed", "payload": {"tab": tabs[1].as_str()}}),
            json!({"name": "tab.changed", "payload": {"tab": tabs[0].as_str()}}),
        ]
    );
}
