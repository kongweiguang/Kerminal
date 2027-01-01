//! The read-back operation for unknown saved data must be able to complete even when the external provider has been changed.
//!
//! @author kongweiguang

use super::*;
use gpui_kit::{AnyView, AppContext as _, IntoElement, Render, SharedString, TestAppContext, div};
use kerminal_application::AppResult;

use crate::features::connections::panel::connections_editor_dirty_tests::{fixture, update_panel};

struct FormView;

impl Render for FormView {
    /// Regression only requires the actual retention of entities, without relying on specific form controls provided by plugins.
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

struct OriginalFactory;

impl HostFormFactory for OriginalFactory {
    /// The fixed origin provider will continue to use the original storage status. When new storage statuses are adopted, it will not be used to explain other types of situations.
    fn provider_id(&self) -> &str {
        "original.provider"
    }

    /// The original form type differs significantly from the updated records in the external database.
    fn type_id(&self) -> &str {
        "original.type"
    }

    /// It indicates that the text content is not used in determining the host identity.
    fn display_name(&self) -> SharedString {
        "Original".into()
    }

    /// This type of error should not be handed over to the original factory. The recovery mechanism described in the call has become ineffective.
    fn create(
        &self,
        _: &HostFormSeed,
        _: &mut Window,
        _: &mut App,
    ) -> AppResult<Box<dyn HostFormInstance>> {
        panic!("外部新类型不能由旧工厂创建")
    }
}

struct OriginalInstance(AnyView);

impl HostFormInstance for OriginalInstance {
    /// The same instance will remain in its original state until the user explicitly chooses a different storage configuration.
    fn view(&self) -> AnyView {
        self.0.clone()
    }

    /// Use read-back response to save the old candidate again.
    fn snapshot(&self, _: &App) -> AppResult<PluginHostDraft> {
        panic!("采用读回不能重建保存请求")
    }

    /// The original candidate is still a dirty draft, and it cannot be resolved by clearing the dirty state to eliminate the deadlock.
    fn is_dirty(&self, _: &App) -> bool {
        true
    }

    /// This path directly terminates the old instance, without the need to modify the state of the input controls.
    fn set_enabled(&mut self, _: bool, _: &mut Window, _: &mut App) {}
}

/// Explicitly using a different type, provider, or reading back that is no longer available will result in the gate being set to an unknown value, and the configuration will not be rewritten.
#[gpui_kit::test]
fn adopting_changed_plugin_readback_releases_unknown_save_guard(app: &mut TestAppContext) {
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    for (provider, type_id, available) in [
        ("new.provider", "original.type", true),
        ("original.provider", "new.type", true),
        ("original.provider", "original.type", false),
    ] {
        update_panel(&panel, visual, |panel, window, cx| {
            let host_id = HostId::new();
            let host = PluginHost {
                id: host_id.clone(),
                provider_id: provider.into(),
                type_id: type_id.into(),
                name: "Stored host".into(),
                group_id: None,
                sort_order: 0,
                configuration_version: 1,
                configuration: available
                    .then(|| toml::from_str("text = 'fixture'").expect("合法测试配置")),
                runtime_available: available,
                revision: ConfigRevision::from_sha256("stored-revision".into()),
            };
            let view = cx.new(|_| FormView);
            panel.plugin_forms.active = Some("original.type".into());
            panel.plugin_forms.forms.insert(
                "original.type".into(),
                HostedForm {
                    factory: Arc::new(OriginalFactory),
                    instance: Box::new(OriginalInstance(view.into())),
                    original: None,
                    host_id,
                    generation: 1,
                    phase: Phase::Unknown,
                    cancellation: None,
                    pending_save: None,
                    readback: Some(Some(host)),
                },
            );
            assert!(panel.plugin_forms.write_blocked());
            panel.use_plugin_readback(window, cx);
            assert!(
                !panel.plugin_forms.write_blocked(),
                "采用存储状态后应解除门禁"
            );
            assert!(
                !panel.plugin_forms.is_open(),
                "旧表单应关闭，交由目录提供新类型入口"
            );
            assert!(!panel.editor_open());
            assert!(panel.status.is_some());
        });
    }
}
