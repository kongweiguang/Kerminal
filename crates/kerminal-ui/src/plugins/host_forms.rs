//! Registration and instance boundary for plugin host forms; the host retains draft and write lifecycles.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc};

use gpui_kit::{AnyView, App, SharedString, Window};
use kerminal_application::{
    AppError, AppResult,
    connections::host_types::{HostConfigurationCatalog, PluginHost, PluginHostDraft},
};
use tokio_util::sync::CancellationToken;

/// Saved projections and new-build default groups are provided by the host; the factory needs no access to the workspace or Root.
pub struct HostFormSeed {
    pub original: Option<PluginHost>,
    pub default_group: Option<String>,
}

/// Test futures run on the shared executor; the cancellation token must be passed into the actual background work.
pub type HostFormTestFuture = Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'static>>;

/// Test constructors receive a supervised cancellation token inside the shared executor, covering host shutdown and user cancellation.
pub type HostFormTest = Box<dyn FnOnce(CancellationToken) -> HostFormTestFuture + Send + 'static>;

/// Before saving, prepare Vault candidates inside the shared executor, returning a draft containing only persistable references.
pub type HostFormPrepareFuture =
    Pin<Box<dyn Future<Output = AppResult<PluginHostDraft>> + Send + 'static>>;
pub type HostFormPrepare =
    Box<dyn FnOnce(PluginHostDraft, CancellationToken) -> HostFormPrepareFuture + Send + 'static>;

/// The factory captures plugin services and can only create window-thread instances for registered providers and types.
pub trait HostFormFactory: Send + Sync + 'static {
    /// Provider identity stays consistent with the frozen configuration directory.
    fn provider_id(&self) -> &str;

    /// Type identity is never derived from localized names or display ordering.
    fn type_id(&self) -> &str;

    /// The protocol column uses the factory-provided name instead of adding plugin branches in central dispatch.
    fn display_name(&self) -> SharedString;

    /// Each editing task creates an independent entity; services are explicitly captured by the factory.
    fn create(
        &self,
        seed: &HostFormSeed,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn HostFormInstance>>;
}

/// Instances own the view and transient input; the host handles save, read-back, cancellation and close gating.
pub trait HostFormInstance {
    /// Returns the same entity handle every time; repaints must not rebuild controls or lose focus.
    fn view(&self) -> AnyView;

    /// Drafts contain only persistable non-secret data; credentials are managed separately by existing services.
    fn snapshot(&self, cx: &App) -> AppResult<PluginHostDraft>;

    /// Default drafts need no extra preparation; secret input is captured by concrete forms and converted into references in the executor.
    fn begin_prepare(&mut self, _cx: &App) -> AppResult<HostFormPrepare> {
        Ok(Box::new(|draft, _| Box::pin(async move { Ok(draft) })))
    }

    /// Contains all not-yet-committed input; when switching protocols the instance is still held by the host.
    fn is_dirty(&self, cx: &App) -> bool;

    /// Freezes input during save and test, preventing receipts from overwriting edits made after the async operation started.
    fn set_enabled(&mut self, enabled: bool, window: &mut Window, cx: &mut App);

    /// The test button is hidden by default, avoiding fake success when no real probe capability exists.
    fn supports_test(&self) -> bool {
        false
    }

    /// Plugins may read transient input and construct test tasks, but must not perform I/O on the window thread.
    fn begin_test(&mut self, _cx: &mut App) -> AppResult<HostFormTest> {
        Err(AppError::unsupported("主机表单测试不可用"))
    }

    /// Only invoked on explicit switching or focus restoration; normal repaints never steal focus.
    fn focus(&mut self, _window: &mut Window, _cx: &mut App) {}

    /// Native acceptance writes into real input controls by field path; production forms refuse by default, avoiding bypassing user input.
    #[cfg(feature = "right-rail-acceptance")]
    fn acceptance_set_field(
        &mut self,
        _path: &str,
        _value: &str,
        _window: &mut Window,
        _cx: &mut App,
    ) -> AppResult<()> {
        Err(AppError::unsupported("主机表单不支持验收写入"))
    }

    /// Native acceptance reads controls and drafts; returns only mounted fields, never fabricating unprovided values.
    #[cfg(feature = "right-rail-acceptance")]
    fn acceptance_snapshot(&self, _cx: &App) -> AppResult<serde_json::Value> {
        Err(AppError::unsupported("主机表单不支持验收读取"))
    }
}

/// The registry only stores factories; form entities are independently held by each window and editing task.
#[derive(Default)]
pub struct HostFormFactories {
    factories: BTreeMap<String, Arc<dyn HostFormFactory>>,
}

impl HostFormFactories {
    /// Verify frozen identity first and reject duplicate types, preventing another plugin from taking over existing configuration.
    pub fn new(
        catalog: &HostConfigurationCatalog,
        factories: impl IntoIterator<Item = Arc<dyn HostFormFactory>>,
    ) -> AppResult<Self> {
        let mut registered = BTreeMap::new();
        for factory in factories {
            let provider_id = factory.provider_id();
            let type_id = factory.type_id();
            if provider_id == "kerminal" || catalog.get(provider_id, type_id).is_none() {
                return Err(AppError::invalid("主机表单与配置目录不匹配"));
            }
            if registered.contains_key(type_id) {
                return Err(AppError::conflict("主机表单重复注册"));
            }
            registered.insert(type_id.to_owned(), factory);
        }
        Ok(Self {
            factories: registered,
        })
    }

    /// Preserves frozen type ordering so the protocol column stays stable across language switches and refreshes.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn HostFormFactory>> {
        self.factories.values()
    }

    /// Editing also verifies provider identity; forms of missing plugins must not be taken over by other forms.
    pub fn get(&self, provider_id: &str, type_id: &str) -> Option<Arc<dyn HostFormFactory>> {
        self.factories
            .get(type_id)
            .filter(|factory| factory.provider_id() == provider_id)
            .cloned()
    }

    /// On creation, types are already unique from registration, so the factory can be located directly by protocol column selection.
    pub fn by_type(&self, type_id: &str) -> Option<Arc<dyn HostFormFactory>> {
        self.factories.get(type_id).cloned()
    }
}
