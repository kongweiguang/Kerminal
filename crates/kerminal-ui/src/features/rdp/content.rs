//! State boundaries and window entity ownership of the built-in remote desktop tab.
//!
//! @author kongweiguang

use std::{sync::Arc, time::Instant};

use gpui_kit::{AnyView, App, AppContext as _, Entity, Window};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor,
    connections::{
        management::HostManagementService,
        rdp_session::{RdpSessionService, RdpSystemClipboardPort},
    },
};
use kerminal_domain::identity::HostId;
use serde::{Deserialize, Serialize};

use crate::plugins::content::{
    ContentCloseFuture, ContentFactory, ContentInstance, ContentInstanceIdentity, ContentKind,
    ContentSavedState, ContentScope,
};

use super::view::RdpSessionView;

#[cfg(test)]
#[path = "../../../tests/unit/rdp_content.rs"]
mod tests;

/// Contribution identity is shared with workspace snapshots and must not change with display copy.
pub const RDP_SESSION_CONTENT_ID: &str = "rdpSession";

/// Only display preferences and host identity are stored; connection requests and all secrets are transient state.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RdpScaleMode {
    #[default]
    Fit,
    Native,
}

/// Restore data contains no passwords, frame caches, or auto-connect intent.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RdpSavedState {
    pub host_id: HostId,
    #[serde(default)]
    pub scale_mode: RdpScaleMode,
    #[serde(default)]
    pub capture_keyboard: bool,
    #[serde(default)]
    pub toolbar_hidden: bool,
    #[serde(default, skip_serializing)]
    pub auto_connect: bool,
}

/// The factory only holds application ports; connection and focus are managed in per-window independent entities.
pub struct RdpContentFactory {
    sessions: Arc<RdpSessionService>,
    hosts: Option<HostManagementService>,
    executor: ApplicationTaskExecutor,
    system_clipboard: Option<Arc<dyn RdpSystemClipboardPort>>,
}

impl RdpContentFactory {
    /// Uses the shared executor and services provided by the composition root, so the UI never creates its own runtime.
    pub fn new(
        sessions: Arc<RdpSessionService>,
        hosts: Option<HostManagementService>,
        executor: ApplicationTaskExecutor,
    ) -> Self {
        Self {
            sessions,
            hosts,
            executor,
            system_clipboard: None,
        }
    }

    /// Optional ports keep test hosts without a native clipboard while sharing platform capabilities at assembly time.
    pub fn with_rdp_clipboard(
        mut self,
        clipboard: Option<Arc<dyn RdpSystemClipboardPort>>,
    ) -> Self {
        self.system_clipboard = clipboard;
        self
    }

    /// Host identity is only used to notify state changes; direct factory calls need no forged identity.
    fn mount(
        &self,
        scope: &ContentScope,
        state: Option<&ContentSavedState>,
        identity: Option<ContentInstanceIdentity>,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ContentInstance>> {
        if !matches!(scope, ContentScope::Tab(_)) {
            return Err(AppError::invalid("RDP 会话需要工作区标签"));
        }
        let state = state.ok_or_else(|| AppError::invalid("RDP 会话缺少主机身份"))?;
        if state.version != 1 {
            return Err(AppError::unsupported("RDP 会话状态版本不受支持"));
        }
        let saved: RdpSavedState = serde_json::from_value(state.value.clone())
            .map_err(|_| AppError::invalid("RDP 会话状态无效"))?;
        let view = cx.new(|cx| {
            let mut view = RdpSessionView::new(
                saved,
                identity,
                self.sessions.clone(),
                self.hosts.clone(),
                self.executor.clone(),
                window,
                cx,
            );
            view.system_clipboard = self.system_clipboard.clone();
            view
        });
        Ok(Box::new(RdpContentInstance { view }))
    }
}

impl ContentFactory for RdpContentFactory {
    /// The workspace matches factories by stable contribution identity.
    fn content_id(&self) -> &str {
        RDP_SESSION_CONTENT_ID
    }

    /// Remote desktop owns its tab lifecycle and is never opened as a shareable central page.
    fn supports(&self, kind: ContentKind) -> bool {
        kind == ContentKind::Tab
    }

    /// Building the view only interprets non-secret state; restore never proactively opens network connections.
    fn create(
        &self,
        scope: &ContentScope,
        state: Option<&ContentSavedState>,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ContentInstance>> {
        self.mount(scope, state, None, window, cx)
    }

    /// Real tabs keep the host generation, so late preference notifications cannot write into a rebuilt tab.
    fn create_with_identity(
        &self,
        identity: &ContentInstanceIdentity,
        state: Option<&ContentSavedState>,
        window: &mut Window,
        cx: &mut App,
    ) -> AppResult<Box<dyn ContentInstance>> {
        self.mount(identity.scope(), state, Some(identity.clone()), window, cx)
    }
}

/// The content host keeps the same entity until the close result is confirmed.
pub struct RdpContentInstance {
    view: Entity<RdpSessionView>,
}

impl ContentInstance for RdpContentInstance {
    /// A stable entity keeps the frame cache and focus across repaints.
    fn view(&self) -> AnyView {
        self.view.clone().into()
    }

    /// Serialization only uses fields allowed for persistence; transient connection flags never enter the workspace.
    fn snapshot(&self, cx: &App) -> AppResult<ContentSavedState> {
        let value = serde_json::to_value(self.view.read(cx).saved_state())
            .map_err(|_| AppError::invalid("RDP 会话状态无法保存"))?;
        Ok(ContentSavedState { version: 1, value })
    }

    /// Only the transient intent carried by a newly created tab triggers connection; restored tabs stay Idle.
    fn activate(&mut self, _window: &mut Window, cx: &mut App) -> AppResult<()> {
        self.view.update(cx, |view, cx| view.activate(cx));
        Ok(())
    }

    /// Detached windows report their own activity state; switching main-window tabs must not pause a still-visible desktop.
    fn visibility_changed(&mut self, visible: bool, active: bool, cx: &mut App) -> AppResult<()> {
        self.view.update(cx, |view, cx| {
            if view.is_detached() {
                Ok(())
            } else {
                view.visibility_changed(visible, active, cx)
            }
        })
    }

    /// While a detached window owns focus, main-tab navigation must not mis-bind focus to another window.
    fn focus(&mut self, window: &mut Window, cx: &mut App) -> AppResult<()> {
        if !self.view.read(cx).is_detached() {
            let focus = self.view.read(cx).focus_handle().clone();
            window.focus(&focus, cx);
        }
        Ok(())
    }

    /// Host shutdown reclaims the detached window and its textures first; all session closes still share the original deadline.
    fn begin_close(&mut self, deadline: Instant, cx: &mut App) -> AppResult<ContentCloseFuture> {
        self.view.update(cx, |view, cx| {
            view.close_detached_window(cx)?;
            view.begin_close(deadline, cx)
        })
    }
}
