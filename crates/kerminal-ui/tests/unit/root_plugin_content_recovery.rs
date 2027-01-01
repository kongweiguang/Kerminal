//! Failed to activate, hide, or focus the created content. It is necessary to retain the original instance along with any available recovery mechanisms.
//!
//! @author kongweiguang

// Regression utilizes the real content factory and Root assembly to avoid manual publishing, thereby preventing users from being redirected to alternative pages.
#[path = "root_plugin_tab_events.rs"]
mod tab_events;

use super::*;
use crate::features::workspace_controller::{
    WorkspaceRestoreFailure, WorkspaceRestoreItemId, WorkspaceRestoreStatus,
};
use crate::plugins::content::{
    ContentCloseFuture, ContentFactory, ContentInstance, ContentKind, ContentSavedState,
    ContentScope,
};
use gpui_kit::{AnyView, App, Context, Focusable as _, IntoElement, Render, Window, div};
use kerminal_application::plugins::{
    ContentDescriptor, ContentTypeId, PluginDescriptor, PluginId, PluginRegistryBuilder,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Default)]
struct FailureSwitches {
    activation: AtomicBool,
    visibility: AtomicBool,
    focus: AtomicBool,
    creates: AtomicUsize,
}

struct RecoveryView {
    input: Entity<gpui_kit::component::input::InputState>,
}

impl Render for RecoveryView {
    /// Properly handle the input controls to avoid only checking the existence of entities while overlooking the issue where failed views are still mounted.
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        use gpui_kit::prelude::*;
        div().size_full().child(
            gpui_kit::component::input::Input::new(&self.input)
                .id("recovery-plugin-input")
                .w_full(),
        )
    }
}

struct RecoveryFactory(Arc<FailureSwitches>);

impl ContentFactory for RecoveryFactory {
    /// By maintaining a stable identity, all three lifecycle stages can fail along the same path of production and allocation.
    fn content_id(&self) -> &str {
        "fixture.recovery-content"
    }

    /// The page and the tag share the same real input entities, but the host must separately confirm their respective recovery states.
    fn supports(&self, _: ContentKind) -> bool {
        true
    }

    /// The creation will definitely succeed. This tool is designed to reproduce all those lifecycle errors that were previously overlooked due to creation failures.
    fn create(
        &self,
        scope: &ContentScope,
        state: Option<&ContentSavedState>,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ContentInstance>> {
        self.0.creates.fetch_add(1, Ordering::SeqCst);
        let text = match (scope, state) {
            (ContentScope::Page(_), None) => "preserved-page-draft",
            (_, Some(state)) => state.value["text"]
                .as_str()
                .ok_or_else(|| AppError::invalid("fixture state missing"))?,
            _ => return Err(AppError::invalid("fixture state missing")),
        }
        .to_owned();
        Ok(Box::new(RecoveryContent {
            view: cx.new(|cx| RecoveryView {
                input: cx.new(|cx| {
                    gpui_kit::component::input::InputState::new(window, cx).default_value(text)
                }),
            }),
            switches: self.0.clone(),
        }))
    }
}

struct RecoveryContent {
    view: Entity<RecoveryView>,
    switches: Arc<FailureSwitches>,
}

impl ContentInstance for RecoveryContent {
    /// Retries should continue to use this actual input entity, rather than discarding the draft and creating something new.
    fn view(&self) -> AnyView {
        self.view.clone().into()
    }

    /// Reading the draft from the actual input. If the confirmation fails, no preset recovery values will be retained.
    fn snapshot(&self, cx: &App) -> AppResult<ContentSavedState> {
        Ok(ContentSavedState {
            version: 1,
            value: serde_json::json!({"text": self.view.read(cx).input.read(cx).value().to_string()}),
        })
    }

    /// The activation only fails once; thus, the actual retry button can be restored to use the same instance again.
    fn activate(&mut self, _: &mut Window, _: &mut App) -> AppResult<()> {
        if self.switches.activation.swap(false, Ordering::SeqCst) {
            return Err(AppError::infrastructure("fixture activation failed"));
        }
        Ok(())
    }

    /// The simulation cannot start sampling. It is not allowed for the host to consider the unconfirmed display as a successful recovery.
    fn visibility_changed(&mut self, visible: bool, _: bool, _: &mut App) -> AppResult<()> {
        if visible && self.switches.visibility.swap(false, Ordering::SeqCst) {
            return Err(AppError::infrastructure("fixture visibility failed"));
        }
        Ok(())
    }

    /// Focus failure is different from creation failure; even after retrying successfully, it’s still necessary to ensure that the input can be properly processed.
    fn focus(&mut self, window: &mut Window, cx: &mut App) -> AppResult<()> {
        if self.switches.focus.swap(false, Ordering::SeqCst) {
            return Err(AppError::infrastructure("fixture focus failed"));
        }
        window.focus(&self.view.read(cx).input.read(cx).focus_handle(cx), cx);
        Ok(())
    }

    /// The memory view has no external resources, but the owner is still released through the formal asynchronous closure of the contract.
    fn begin_close(&mut self, _: std::time::Instant, _: &mut App) -> AppResult<ContentCloseFuture> {
        Ok(Box::pin(async { Ok(()) }))
    }
}

/// After retrying with the actual button, the number of times the tag, entity, draft, and factory versions have been created should remain unchanged.
fn exercise_failure(app: &mut TestAppContext, switches: Arc<FailureSwitches>) {
    let provider = PluginId::new("fixture.recovery-provider").unwrap();
    let mut registry = PluginRegistryBuilder::new();
    registry.register_provider(PluginDescriptor::new(provider.clone(), "Fixture", true));
    registry.register_content_type(ContentDescriptor::new(
        ContentTypeId::new("fixture.recovery-content").unwrap(),
        provider,
        "Recovery fixture",
    ));
    let registry = Arc::new(registry.freeze().unwrap());
    let factory = Arc::new(RecoveryFactory(switches.clone()));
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
    visual.run_until_parked();
    let (tab_id, entity_id) = visual.update(|window, app| {
        window.draw(app).clear(app);
        root.update(app, |root, cx| {
            root.workspace_controller = Some(WorkspaceController::from_missing().unwrap());
            root.workspace_load_pending = false;
            let tab_id = root
                .open_plugin_tab(
                    &crate::plugins::actions::OpenContentTab {
                        content_id: "fixture.recovery-content".into(),
                        title: "Recovery fixture".into(),
                        state_version: 1,
                        state: serde_json::json!({"text": "preserved-draft"}),
                    },
                    window,
                    cx,
                )
                .unwrap();
            let scope = ContentScope::Tab(tab_id.clone());
            assert_eq!(
                root.workspace_controller
                    .as_ref()
                    .unwrap()
                    .restore_status(&WorkspaceRestoreItemId::Tab(tab_id.clone())),
                Some(WorkspaceRestoreStatus::Failed(
                    WorkspaceRestoreFailure::ResourceFailure
                ))
            );
            assert!(root.content_failures.contains_key(&scope));
            (tab_id, root.content_host.view(&scope).unwrap().entity_id())
        })
    });
    settle(&runtime, visual);
    visual.update(|window, app| {
        window.draw(app).clear(app);
        let input: gpui_kit::ElementId = "recovery-plugin-input".into();
        assert!(
            gpui_kit::base::test_support::snapshots(window)
                .iter()
                .all(|node| !node.visible() || !node.path().contains(&input)),
            "生命周期失败的视图不能挂载成正常正文"
        );
    });
    click_root_button(visual, "retry-plugin-content");
    settle(&runtime, visual);
    root.read_with(visual, |root, app| {
        let scope = ContentScope::Tab(tab_id.clone());
        assert!(!root.content_failures.contains_key(&scope));
        assert_eq!(
            root.content_host.view(&scope).unwrap().entity_id(),
            entity_id
        );
        assert_eq!(
            root.content_host.snapshot(&scope, app).unwrap().value["text"],
            "preserved-draft"
        );
        assert_eq!(switches.creates.load(Ordering::SeqCst), 1);
    });
    click_root_button(visual, "recovery-plugin-input");
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input("edited-after-retry");
    visual.run_until_parked();
    root.read_with(visual, |root, app| {
        assert_eq!(
            root.content_host
                .snapshot(&ContentScope::Tab(tab_id), app)
                .unwrap()
                .value["text"],
            "edited-after-retry"
        );
    });
}

/// When attempting to activate the created instance, the original view still remains visible, preventing the recovery entrance from being hidden.
#[gpui_kit::test]
fn activation_failure_keeps_a_working_retry(app: &mut TestAppContext) {
    let switches = Arc::new(FailureSwitches::default());
    switches.activation.store(true, Ordering::SeqCst);
    exercise_failure(app, switches);
}

/// After a callback is rejected, the system cannot be forced to mark the state as “Ready” or automatically repaint the failed attempts as successful.
#[gpui_kit::test]
fn visibility_failure_keeps_a_working_retry(app: &mut TestAppContext) {
    let switches = Arc::new(FailureSwitches::default());
    switches.visibility.store(true, Ordering::SeqCst);
    exercise_failure(app, switches);
}

/// If the focus transfer fails, the instance will still be retained, and users can retry the process using the same tag.
#[gpui_kit::test]
fn focus_failure_keeps_a_working_retry(app: &mut TestAppContext) {
    let switches = Arc::new(FailureSwitches::default());
    switches.focus.store(true, Ordering::SeqCst);
    exercise_failure(app, switches);
}

/// The page lacks any labels, making it impossible to restore the receipt. Both initial focus failures and subsequent activation attempts also fail, requiring a retry mechanism for the same instance.
fn exercise_page_failure(app: &mut TestAppContext, fail_initial_focus: bool) {
    let switches = Arc::new(FailureSwitches::default());
    switches.focus.store(fail_initial_focus, Ordering::SeqCst);
    let provider = PluginId::new("fixture.recovery-provider").unwrap();
    let mut registry = PluginRegistryBuilder::new();
    registry.register_provider(PluginDescriptor::new(provider.clone(), "Fixture", true));
    registry.register_content_type(ContentDescriptor::new(
        ContentTypeId::new("fixture.recovery-content").unwrap(),
        provider,
        "Recovery fixture",
    ));
    let registry = Arc::new(registry.freeze().unwrap());
    let factory = Arc::new(RecoveryFactory(switches.clone()));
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
    visual.run_until_parked();
    let scope = ContentScope::Page("fixture.recovery-content".into());
    let view = visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.workspace_controller = Some(WorkspaceController::from_missing().unwrap());
            root.workspace_load_pending = false;
            let opened = root.open_plugin_page("fixture.recovery-content", window, cx);
            assert_eq!(opened.is_err(), fail_initial_focus);
            root.content_host
                .view(&scope)
                .unwrap()
                .downcast::<RecoveryView>()
                .ok()
                .unwrap()
        })
    });
    settle(&runtime, visual);
    if !fail_initial_focus {
        click_root_button(visual, "recovery-plugin-input");
        visual.simulate_keystrokes("secondary-a backspace");
        visual.simulate_input("user-page-draft");
        visual.run_until_parked();
        switches.activation.store(true, Ordering::SeqCst);
        visual.update(|window, app| {
            root.update(app, |root, cx| {
                assert!(
                    root.open_plugin_page("fixture.recovery-content", window, cx)
                        .is_err()
                );
            });
        });
        settle(&runtime, visual);
    }
    visual.update(|window, app| {
        window.draw(app).clear(app);
        let input: gpui_kit::ElementId = "recovery-plugin-input".into();
        assert!(
            gpui_kit::base::test_support::snapshots(window)
                .iter()
                .all(|node| !node.visible() || !node.path().contains(&input)),
            "页面生命周期失败后不能继续挂载正文而遮住重试入口"
        );
    });
    click_root_button(visual, "retry-plugin-content");
    settle(&runtime, visual);
    root.read_with(visual, |root, app| {
        assert!(!root.content_failures.contains_key(&scope));
        assert!(root.plugin_content_is_ready(&scope));
        assert_eq!(
            root.content_host.view(&scope).unwrap().entity_id(),
            view.entity_id()
        );
        assert_eq!(switches.creates.load(Ordering::SeqCst), 1);
        assert_eq!(
            view.read(app).input.read(app).value().as_str(),
            if fail_initial_focus {
                "preserved-page-draft"
            } else {
                "user-page-draft"
            }
        );
    });
    click_root_button(visual, "recovery-plugin-input");
    visual.simulate_keystrokes("secondary-a backspace");
    visual.simulate_input("page-edited-after-retry");
    visual.run_until_parked();
    visual.update(|_, app| {
        assert_eq!(
            view.read(app).input.read(app).value().as_str(),
            "page-edited-after-retry"
        );
    });
}

/// If the focus on the first page fails, it is necessary to retain the text content of the page. However, the text should not cover up the recoverable interface that can be accessed directly.
#[gpui_kit::test]
fn page_focus_failure_keeps_a_working_retry(app: &mut TestAppContext) {
    exercise_page_failure(app, true);
}

/// Attempt to activate the opened page failed. The old display settings cannot be used anymore. Please try again. The user’s input remains as a draft.
#[gpui_kit::test]
fn page_activation_failure_keeps_a_working_retry(app: &mut TestAppContext) {
    exercise_page_failure(app, false);
}

/// After the content is disabled, only new instances or restored instances will be rejected, and the materials in the workspace labels will not be deleted. The core terminal content remains available with `kerminal`.
///
/// @author kongweiguang
#[gpui_kit::test]
fn disabled_content_refuses_open_without_consuming_workspace_materials(app: &mut TestAppContext) {
    let mut builder = PluginRegistryBuilder::new();
    let kerminal = PluginId::new("kerminal").expect("核心提供方 ID 应合法");
    let disabled_provider = PluginId::new("test.disabled").expect("停用提供方 ID 应合法");
    builder.register_provider(PluginDescriptor::builtin(
        kerminal.clone(),
        "Kerminal",
        false,
    ));
    builder.register_provider(PluginDescriptor::new(
        disabled_provider.clone(),
        "Disabled",
        false,
    ));
    builder.register_content_type(ContentDescriptor::new(
        ContentTypeId::new("terminal").expect("内容类型 ID 应合法"),
        kerminal,
        "Terminal",
    ));
    builder.register_content_type(ContentDescriptor::new(
        ContentTypeId::new("sftpTransfer").expect("内容类型 ID 应合法"),
        disabled_provider,
        "SFTP transfer",
    ));
    let registry = Arc::new(builder.freeze().expect("测试目录应可冻结"));
    let (runtime, root, _, _, visual) = fixture_with_configuration_and_services(
        app,
        Arc::new(EmptyConfiguration),
        move |services| services.with_plugins(registry),
    );
    settle(&runtime, visual);
    visual.update(|window, app| {
        window.activate_window();
        window.focus(&root.read(app).focus_handle.clone(), app);
    });
    visual.run_until_parked();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.workspace_controller = Some(WorkspaceController::from_missing().unwrap());
            root.workspace_load_pending = false;
            let before = root
                .workspace_controller
                .as_ref()
                .expect("工作区已就绪")
                .snapshot()
                .terminal_tabs
                .len();
            let opened = root.open_plugin_tab(
                &crate::plugins::actions::OpenContentTab {
                    content_id: "sftpTransfer".into(),
                    title: "SFTP transfer".into(),
                    state_version: 1,
                    state: serde_json::json!({"material": "kept"}),
                },
                window,
                cx,
            );
            assert!(opened.is_err(), "禁用内容不能打开新标签");
            let after = root
                .workspace_controller
                .as_ref()
                .expect("工作区仍保留")
                .snapshot()
                .terminal_tabs
                .len();
            assert_eq!(before, after, "拒绝打开不得删除或改写工作区材料");
            let terminal = root.open_plugin_page("terminal", window, cx);
            assert!(
                terminal.is_ok(),
                "核心终端内容仍可打开: {:?}",
                terminal
                    .err()
                    .map(|error| error.public_message().to_owned())
            );
        });
    });
}
