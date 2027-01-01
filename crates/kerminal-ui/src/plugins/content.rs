//! The content factory and instance ownership shared between the central page and the workspace tab.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc, time::Instant};

use gpui_kit::{AnyView, App, Window};
use kerminal_application::{AppError, AppResult};
use kerminal_domain::identity::TabId;
use serde_json::Value;

/// Pages and persistent tags have different identities and lifecycle characteristics; therefore, they cannot be represented using the same empty tag ID.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ContentScope {
    Page(String),
    Tab(TabId),
}

/// The same scope can be closed and reopened later; generation ensures that notifications from old instances do not affect new instances.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContentInstanceIdentity {
    scope: ContentScope,
    generation: u64,
}

impl ContentInstanceIdentity {
    /// The caller can only read the scope to which the identity belongs. The generation is assigned and verified by the host.
    pub fn scope(&self) -> &ContentScope {
        &self.scope
    }
}

/// Durable content distributes this action when its state changes; the host will first verify the instance generation.
#[derive(Clone, Debug, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.content.stateChanged", no_json, no_register)]
pub struct ContentStateChanged {
    pub identity: ContentInstanceIdentity,
}

/// The factory must explicitly declare the allowed host types to prevent the page from being treated as a recoverable workspace tag.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContentKind {
    Page,
    Tab,
}

/// Providers must be able to view the current version of the state. Unknown versions will be rejected by the provider, and the original version will be retained for future restoration purposes.
#[derive(Clone, Debug, PartialEq)]
pub struct ContentSavedState {
    pub version: u32,
    pub value: Value,
}

/// The shutdown operation is initiated by the shared executor. The instance remains under the control of the UI host until a successful confirmation is received.
pub type ContentCloseFuture = Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'static>>;

/// The content is implemented using actual views and resources; plugin services are captured by the framework, and the Root interface is not exposed to plugins.
pub trait ContentFactory: Send + Sync + 'static {
    /// Return a stable contribution identity across restarts. The host uses this identity to match the registration information and save the status.
    fn content_id(&self) -> &str;

    /// Clearly define the capabilities of both pages and tags, to avoid mistakenly treating other types of contributions as tags during recovery processes.
    fn supports(&self, kind: ContentKind) -> bool;

    /// By default, only the first version is accepted. Only when the provider explicitly supports other versions can recovery be attempted.
    fn supports_state_version(&self, version: u32) -> bool {
        version == 1
    }

    /// Create or restore an instance; if the creation fails, the factory should retain or reclaim the requested resources on its own.
    fn create(
        &self,
        scope: &ContentScope,
        state: Option<&ContentSavedState>,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ContentInstance>>;

    /// Editable content can overwrite this entry and save the identity, so that the host can be
    /// notified via ContentStateChanged to save it. The old entry should be retained for content
    /// that does not undergo persistent state changes.
    fn create_with_identity(
        &self,
        identity: &ContentInstanceIdentity,
        state: Option<&ContentSavedState>,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ContentInstance>> {
        self.create(identity.scope(), state, window, cx)
    }
}

/// Each tag represents a separate entity. Pages can be reused based on their stable identities, but the states of tags cannot be shared among pages.
pub trait ContentInstance {
    /// Returns the type erase handle of the same GPUI entity, ensuring that repainting does not re-create the view or lose focus.
    fn view(&self) -> AnyView;

    /// Only those plugin states that can be persisted are extracted; asynchronous I/O and disk writing operations are handled by the application layer.
    fn snapshot(&self, cx: &App) -> AppResult<ContentSavedState>;

    /// The activation of the callback occurs after the navigation is submitted. This helps prevent any side effects that might occur during the rendering process due to the plugin being activated at that time.
    fn activate(&mut self, _window: &mut Window, _cx: &mut App) -> AppResult<()> {
        Ok(())
    }

    /// It can simultaneously transmit both the visibility of the panel and the activation status of the window. This feature allows plugins to pause unnecessary refreshes during periods when the panel is hidden or not in use.
    fn visibility_changed(
        &mut self,
        _visible: bool,
        _window_active: bool,
        _cx: &mut App,
    ) -> AppResult<()> {
        Ok(())
    }

    /// It is only called when there is an explicit focus navigation. Regular repaints should not interrupt the control that the user is currently working on.
    fn focus(&mut self, _window: &mut Window, _cx: &mut App) -> AppResult<()> {
        Ok(())
    }

    /// Create a shutdown task using the absolute deadline provided by the caller. If the creation fails, the instance will still remain under the control of the resource owner.
    fn begin_close(&mut self, deadline: Instant, cx: &mut App) -> AppResult<ContentCloseFuture>;
}

/// Generation-level operations can prevent expiration of receipts, and remove instances that have been retried or recreated.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContentCloseToken {
    scope: ContentScope,
    generation: u64,
    deadline: Instant,
}

/// Closing and releasing instances are two separate steps. This ensures that the workspace candidates will not be recreated if the submission fails.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContentPhase {
    Open,
    Closing,
    CloseFailed,
    Closed,
}

struct HostedContent {
    content_id: String,
    identity: ContentInstanceIdentity,
    instance: Box<dyn ContentInstance>,
    phase: ContentPhase,
    closing_generation: Option<u64>,
    visibility: Option<(bool, bool)>,
}

/// Factories and instances can only be accessed within the thread of the respective window. The task of closing resources can be entrusted to a shared executor.
#[derive(Default)]
pub struct ContentHost {
    factories: BTreeMap<String, Arc<dyn ContentFactory>>,
    instances: BTreeMap<ContentScope, HostedContent>,
    next_generation: u64,
    next_instance_generation: u64,
}

impl ContentHost {
    /// Register a unique content identifier. Duplicate registrations must be reported as errors, and existing plugins should not be silently overwritten.
    pub fn register(&mut self, factory: Arc<dyn ContentFactory>) -> AppResult<()> {
        let content_id = factory.content_id();
        if content_id.trim().is_empty() || content_id.chars().any(char::is_control) {
            return Err(AppError::invalid("内容贡献身份无效"));
        }
        if self.factories.contains_key(content_id) {
            return Err(AppError::conflict("内容贡献身份重复"));
        }
        self.factories.insert(content_id.to_owned(), factory);
        Ok(())
    }

    /// Create a unique instance within the scope by using the registered factories. Unknown contents will be returned as unavailable. The caller retains the original state.
    pub fn open(
        &mut self,
        scope: ContentScope,
        content_id: &str,
        state: Option<&ContentSavedState>,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<()> {
        if self.instances.contains_key(&scope) {
            return Err(AppError::conflict("内容实例已存在"));
        }
        let kind = match &scope {
            ContentScope::Page(page_id) if page_id == content_id && state.is_none() => {
                ContentKind::Page
            }
            ContentScope::Page(_) => return Err(AppError::invalid("中央页面身份或状态无效")),
            ContentScope::Tab(_) => ContentKind::Tab,
        };
        let factory = self
            .factories
            .get(content_id)
            .ok_or_else(|| AppError::not_found("内容贡献不可用"))?;
        if !factory.supports(kind) {
            return Err(AppError::unsupported("内容贡献不支持此作用域"));
        }
        if state.is_some_and(|saved| !factory.supports_state_version(saved.version)) {
            return Err(AppError::unsupported("内容状态版本不受支持"));
        }
        let generation = self
            .next_instance_generation
            .checked_add(1)
            .ok_or_else(|| AppError::conflict("内容实例代次已耗尽"))?;
        // Failure to create also consumes generation resources, preventing late notifications from being processed during subsequent creations.
        self.next_instance_generation = generation;
        let identity = ContentInstanceIdentity {
            scope: scope.clone(),
            generation,
        };
        let instance = factory.create_with_identity(&identity, state, window, cx)?;
        self.instances.insert(
            scope,
            HostedContent {
                content_id: content_id.to_owned(),
                identity,
                instance,
                phase: ContentPhase::Open,
                closing_generation: None,
                visibility: None,
            },
        );
        Ok(())
    }

    /// Reuse the already created entities. The failed views remain visible and can be retried by the host.
    pub fn view(&self, scope: &ContentScope) -> Option<AnyView> {
        self.instances
            .get(scope)
            .filter(|entry| entry.phase != ContentPhase::Closed)
            .map(|entry| entry.instance.view())
    }

    /// Retaining the entity does not mean it can be displayed; the text can only be mounted after
    /// the corresponding window has successfully notified the success. The original view remains
    /// available for snapshots, closure, and restoration purposes. In case of failure, the resource
    /// owner is not discarded.
    pub fn view_for_mount(&self, scope: &ContentScope, window_active: bool) -> Option<AnyView> {
        self.instances
            .get(scope)
            .filter(|entry| {
                entry.phase != ContentPhase::Closed
                    && entry.visibility == Some((true, window_active))
            })
            .map(|entry| entry.instance.view())
    }

    /// Verify the provider based on the instance identity, to prevent incorrect registration of items with the same TabId from overwriting existing views.
    pub fn content_id(&self, scope: &ContentScope) -> Option<&str> {
        self.instances
            .get(scope)
            .map(|entry| entry.content_id.as_str())
    }

    /// Returns the generation of registered content within the current scope, allowing the caller to compare the ownership of asynchronous windows by generation.
    ///
    /// @author kongweiguang
    pub fn identity(&self, scope: &ContentScope) -> Option<&ContentInstanceIdentity> {
        self.instances.get(scope).map(|entry| &entry.identity)
    }

    /// Only notifications that can still be edited are accepted. Actions that have been disabled or recreated cannot update the associated tags.
    pub fn matches_identity(&self, identity: &ContentInstanceIdentity) -> bool {
        self.instances.get(identity.scope()).is_some_and(|entry| {
            entry.identity == *identity
                && matches!(entry.phase, ContentPhase::Open | ContentPhase::CloseFailed)
        })
    }

    /// Return the snapshot of the instance for desktop users to close one by one; including instances that have failed or are waiting to be submitted.
    pub fn scopes(&self) -> Vec<ContentScope> {
        self.instances.keys().cloned().collect()
    }

    /// The closed phase is explicitly indicated, allowing callers to distinguish between resources that are currently being processed, those that can be retried, and those that need to wait for submission before being available again.
    pub fn phase(&self, scope: &ContentScope) -> Option<ContentPhase> {
        self.instances.get(scope).map(|entry| entry.phase)
    }

    /// Submit the clear navigation to existing instances, avoiding unnecessary reinitializations during the render callback process.
    pub fn activate(
        &mut self,
        scope: &ContentScope,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<()> {
        let entry = self
            .instances
            .get_mut(scope)
            .ok_or_else(|| AppError::not_found("内容实例不存在"))?;
        if matches!(entry.phase, ContentPhase::Closing | ContentPhase::Closed) {
            return Err(AppError::conflict("内容实例正在关闭或已关闭"));
        }
        entry.instance.activate(window, cx)
    }

    /// The visibility and window’s active state are determined by the outer layer. The “closed” state indicates that the owner is only waiting for a response from the recipient; it cannot be re-activated by window events.
    pub fn visibility_changed(
        &mut self,
        scope: &ContentScope,
        visible: bool,
        window_active: bool,
        cx: &mut App,
    ) -> AppResult<()> {
        let entry = self
            .instances
            .get_mut(scope)
            .ok_or_else(|| AppError::not_found("内容实例不存在"))?;
        if matches!(entry.phase, ContentPhase::Closing | ContentPhase::Closed) {
            return Ok(());
        }
        if entry.visibility == Some((visible, window_active)) {
            return Ok(());
        }
        entry
            .instance
            .visibility_changed(visible, window_active, cx)?;
        entry.visibility = Some((visible, window_active));
        Ok(())
    }

    /// Only requests directed to the specified instance are processed; no switching to other instances occurs in case of any missing requests.
    pub fn focus(
        &mut self,
        scope: &ContentScope,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<()> {
        let entry = self
            .instances
            .get_mut(scope)
            .ok_or_else(|| AppError::not_found("内容实例不存在"))?;
        if matches!(entry.phase, ContentPhase::Closing | ContentPhase::Closed) {
            return Err(AppError::conflict("内容实例正在关闭或已关闭"));
        }
        entry.instance.focus(window, cx)
    }

    /// The page does not support persistence of tags; only the Tab can be used to transmit plugin status information to the CAS process.
    pub fn snapshot(&self, scope: &ContentScope, cx: &App) -> AppResult<ContentSavedState> {
        if !matches!(scope, ContentScope::Tab(_)) {
            return Err(AppError::invalid("中央页面不属于持久标签"));
        }
        let entry = self
            .instances
            .get(scope)
            .ok_or_else(|| AppError::not_found("内容实例不存在"))?;
        if matches!(entry.phase, ContentPhase::Closing | ContentPhase::Closed) {
            return Err(AppError::conflict("内容实例正在关闭或已关闭"));
        }
        let state = entry.instance.snapshot(cx)?;
        let factory = self
            .factories
            .get(&entry.content_id)
            .ok_or_else(|| AppError::not_found("内容贡献不可用"))?;
        if !factory.supports_state_version(state.version) {
            return Err(AppError::unsupported("内容状态版本不受支持"));
        }
        Ok(state)
    }

    /// First, keep the instance running, then initiate the asynchronous shutdown process. The same instance cannot be shut down again before the previous acknowledgment was received.
    pub fn begin_close(
        &mut self,
        scope: &ContentScope,
        deadline: Instant,
        cx: &mut App,
    ) -> AppResult<(ContentCloseToken, ContentCloseFuture)> {
        let entry = self
            .instances
            .get_mut(scope)
            .ok_or_else(|| AppError::not_found("内容实例不存在"))?;
        if matches!(entry.phase, ContentPhase::Closing | ContentPhase::Closed) {
            return Err(AppError::conflict("内容实例正在关闭或已关闭"));
        }
        if deadline <= Instant::now() {
            return Err(AppError::Timeout {
                operation: "关闭内容实例",
            });
        }
        let generation = self
            .next_generation
            .checked_add(1)
            .ok_or_else(|| AppError::conflict("内容关闭代次已耗尽"))?;
        let future = match entry.instance.begin_close(deadline, cx) {
            Ok(future) => future,
            Err(error) => {
                entry.phase = ContentPhase::CloseFailed;
                return Err(error);
            }
        };
        self.next_generation = generation;
        entry.phase = ContentPhase::Closing;
        entry.closing_generation = Some(generation);
        Ok((
            ContentCloseToken {
                scope: scope.clone(),
                generation,
                deadline,
            },
            future,
        ))
    }

    /// Only those success receipts related to the current operation will be sent to the “Closed” stage. In case of failure, the resources will continue to be managed by the resource owner.
    pub fn complete_close(
        &mut self,
        token: ContentCloseToken,
        result: AppResult<()>,
    ) -> AppResult<()> {
        let entry = self
            .instances
            .get_mut(&token.scope)
            .ok_or_else(|| AppError::not_found("内容实例不存在"))?;
        if entry.phase != ContentPhase::Closing
            || entry.closing_generation != Some(token.generation)
        {
            return Err(AppError::conflict("内容关闭回执已过期"));
        }
        entry.closing_generation = None;
        if result.is_ok() && Instant::now() > token.deadline {
            entry.phase = ContentPhase::CloseFailed;
            return Err(AppError::Timeout {
                operation: "关闭内容实例",
            });
        }
        match result {
            Ok(()) => {
                entry.phase = ContentPhase::Closed;
                Ok(())
            }
            Err(error) => {
                entry.phase = ContentPhase::CloseFailed;
                Err(error)
            }
        }
    }

    /// Only the closed instances will be removed after confirmation in the workspace, to prevent the automatic restoration of old resources in case of failed candidate submissions.
    pub fn finalize_close(&mut self, scope: &ContentScope) -> AppResult<()> {
        match self.phase(scope) {
            Some(ContentPhase::Closed) => {
                self.instances.remove(scope);
                Ok(())
            }
            Some(_) => Err(AppError::conflict("内容实例尚未完成关闭")),
            None => Err(AppError::not_found("内容实例不存在")),
        }
    }
}
