//! The failure to create the tool during the recovery process can only be attempted by a new user. Regular drawing processes do not require the creation of resources again.
//!
//! @author kongweiguang

use super::*;
use crate::plugins::tools::{
    ToolCloseFuture, ToolContext, ToolFactory, ToolInstance, ToolPresentation, ToolScope,
};
use gpui_kit::{AnyView, App, Context, IntoElement, ParentElement as _, Render, Window, div};
use kerminal_application::plugins::{
    PluginDescriptor, PluginId, PluginRegistryBuilder, ToolDescriptor, ToolId,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct FixtureFactory {
    fail: Arc<AtomicBool>,
    creates: Arc<AtomicUsize>,
}

impl ToolFactory for FixtureFactory {
    /// Fix the tool identity so that the layout reverts to the same factory as when it was explicitly opened.
    fn tool_id(&self) -> &str {
        "fixture.retry-tool"
    }

    /// Use the actual icon and name of the kit. It will be displayed in the same section as regular plugin tools.
    fn presentation(&self) -> ToolPresentation {
        ToolPresentation::new(
            "Retry fixture",
            "Retry fixture",
            gpui_kit::assets::IconName::FileText,
        )
    }

    /// The window’s scope excludes changes caused by active terminals, ensuring that regular repaints occur without the need for creating new instances.
    fn scope(&self) -> ToolScope {
        ToolScope::Window
    }

    /// The count reflects the actual number of calls made to create resources. It also indicates that some plugin resources cannot be initialized for the time being.
    fn create(
        &self,
        _: &ToolContext,
        _: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ToolInstance>> {
        self.creates.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err(AppError::infrastructure("fixture tool unavailable"));
        }
        Ok(Box::new(FixtureInstance(cx.new(|_| FixtureView))))
    }
}

struct FixtureView;

impl Render for FixtureView {
    /// After successful retrying, the actual content will be provided. This prevents the situation where only a successfully registered instance without any views is reported.
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().child("tool restored")
    }
}

struct FixtureInstance(Entity<FixtureView>);

impl ToolInstance for FixtureInstance {
    /// The window scope always uses the same entity throughout.
    fn view(&self) -> AnyView {
        self.0.clone().into()
    }

    /// The memory instance still returns the actual closure receipt for the host to release.
    fn begin_close(&mut self, _: std::time::Instant, _: &mut App) -> AppResult<ToolCloseFuture> {
        Ok(Box::pin(async { Ok(()) }))
    }
}

/// After the first frame recovery fails, if the drawing is repeated without calling the factory again, the user needs to reopen it to retry and successfully mount it.
#[gpui_kit::test]
fn redraw_does_not_retry_failed_tool_creation(app: &mut TestAppContext) {
    let provider = PluginId::new("fixture.retry-provider").unwrap();
    let mut registry = PluginRegistryBuilder::new();
    registry.register_provider(PluginDescriptor::new(provider.clone(), "Fixture", true));
    registry.register_tool(ToolDescriptor::new(
        ToolId::new("fixture.retry-tool").unwrap(),
        provider,
        "Retry fixture",
        None,
    ));
    let fail = Arc::new(AtomicBool::new(true));
    let creates = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(FixtureFactory {
        fail: fail.clone(),
        creates: creates.clone(),
    });
    let registry = Arc::new(registry.freeze().unwrap());
    let (runtime, root, _, _, visual) = fixture_with_configuration_and_services(
        app,
        Arc::new(EmptyConfiguration),
        move |services| {
            services
                .with_plugins(registry)
                .with_tool_factories(vec![factory])
        },
    );
    settle(&runtime, visual);
    visual.update(|window, app| {
        window.activate_window();
        window.focus(&root.read(app).focus_handle.clone(), app);
    });
    visual.run_until_parked();
    let tool =
        kerminal_application::preferences::ToolRailToolId::from_id("fixture.retry-tool").unwrap();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            // The simulation restores the opened slots, but no instances are created yet. The process does not bypass the usual creation process for these slots.
            let settings = root.current_tool_rail_settings();
            root.tool_rail_state.toggle(&settings, tool);
            cx.notify();
        });
        window.draw(app).clear(app);
    });
    settle(&runtime, visual);
    for _ in 0..5 {
        visual.update(|window, app| window.draw(app).clear(app));
        visual.run_until_parked();
    }
    assert_eq!(
        creates.load(Ordering::SeqCst),
        1,
        "重绘不能自动重试失败工厂"
    );
    fail.store(false, Ordering::SeqCst);
    click_root_button(visual, "retry-plugin-tool-fixture.retry-tool");
    settle(&runtime, visual);
    assert_eq!(creates.load(Ordering::SeqCst), 2);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            assert!(
                root.plugin_tools
                    .view_for_mount(
                        tool,
                        &root.plugin_tool_context(cx),
                        window.is_window_active()
                    )
                    .is_some()
            );
        });
    });
}
