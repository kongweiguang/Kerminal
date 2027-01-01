//! Built-in tools only borrow entities the host already owns; they create no extra business resources or subscriptions.
//!
//! @author kongweiguang

use std::time::Instant;

use gpui_kit::{AnyView, AnyWeakView, App, Window};
use kerminal_application::{AppError, AppResult, preferences::ToolRailToolId};

use super::{ToolCloseFuture, ToolContext, ToolFactory, ToolInstance, ToolPresentation, ToolScope};

pub(super) struct BuiltinToolFactory {
    pub(super) tool: ToolRailToolId,
    pub(super) scope: ToolScope,
    pub(super) presentation: ToolPresentation,
    pub(super) view: Option<AnyWeakView>,
}

impl ToolFactory for BuiltinToolFactory {
    /// Follows the stable identity from configuration, so built-in tools share the same host indexing as extension tools.
    ///
    /// @author kongweiguang
    fn tool_id(&self) -> &str {
        self.tool.as_str()
    }

    /// Display information comes from the built-in catalog and is never derived from view or tab state.
    ///
    /// @author kongweiguang
    fn presentation(&self) -> ToolPresentation {
        self.presentation.clone()
    }

    /// Instance scope is decided by the original entity owner; container navigation may differ from other tab tools.
    ///
    /// @author kongweiguang
    fn scope(&self) -> ToolScope {
        self.scope
    }

    /// The factory does not extend the original entity's lifetime; it acquires the strong reference at creation time and errors clearly when invalid or unassembled.
    ///
    /// @author kongweiguang
    fn create(
        &self,
        _context: &ToolContext,
        _window: &mut Window,
        _cx: &mut App,
    ) -> AppResult<Box<dyn ToolInstance>> {
        let view = self
            .view
            .as_ref()
            .and_then(AnyWeakView::upgrade)
            .ok_or_else(|| AppError::not_found("内置工具服务尚未装配"))?;
        Ok(Box::new(BuiltinToolInstance { view }))
    }
}

struct BuiltinToolInstance {
    view: AnyView,
}

impl ToolInstance for BuiltinToolInstance {
    /// Keeps the original entity identity, so moving hosts reuses the same draft and subscriptions.
    ///
    /// @author kongweiguang
    fn view(&self) -> AnyView {
        self.view.clone()
    }

    /// This adapter only releases view references; entities, tasks, and subscriptions are reclaimed by the original workspace close flow.
    ///
    /// @author kongweiguang
    fn begin_close(&mut self, _deadline: Instant, _cx: &mut App) -> AppResult<ToolCloseFuture> {
        Ok(Box::pin(async { Ok(()) }))
    }
}
