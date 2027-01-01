//! Enables RDP to operate in full screen mode only within the confirmed tags, content instances, and native windows.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use gpui_kit::{Context, WeakEntity, Window, component::WindowExt as _};
use kerminal_core::model::identity::TabId;

use crate::{
    features::rdp::{
        content::RDP_SESSION_CONTENT_ID, fullscreen::ToggleRdpFullscreen, view::RdpSessionView,
    },
    plugins::content::{ContentInstanceIdentity, ContentScope},
};

use super::{CenterPanel, RootView};

#[cfg(test)]
#[path = "../../tests/unit/rdp_fullscreen.rs"]
mod tests;

/// Exit the waiting process for delayed full-screen confirmation within a bounded time limit. If the timeout occurs, abandon the waiting process and stop the 250ms polling to prevent permanent locking of the full-screen entry.
const RDP_FULLSCREEN_EXIT_GRACE: Duration = Duration::from_secs(5);

/// It is necessary to distinguish between cases where the window was fully displayed initially, and those where such display occurs during this request. Additionally, it’s important to keep track of whether the asynchronous platform has already confirmed the window’s state.
pub(super) struct RdpFullscreenState {
    tab_id: TabId,
    identity: ContentInstanceIdentity,
    view: WeakEntity<RdpSessionView>,
    toggled_os_fullscreen: bool,
    observed_os_fullscreen: bool,
    exit_requested: bool,
    exit_requested_at: Option<Instant>,
    started: Instant,
    generation: u64,
}

impl RootView {
    /// It is prohibited to enter or stay in the exclusive layout during the real mode, setting, and exit preparation periods. Regular drop-down menus do not belong to the modal state.
    fn rdp_fullscreen_modal_open(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        window.has_active_prompt()
            || window.has_active_dialog(cx)
            || window.has_active_sheet(cx)
            || self.host_shutdown_requested
            || self.preferences_tab_is_selected()
            || self.connections_modal_is_active()
            || self.connection_prompt_modal_open
            || self.snippet_editor_modal_open
            || self.quick_open_modal_open
            || self.root_confirmation_owner.is_some()
            || self.pending_quit_intent.is_some()
            || self.quit_ready_intent.is_some()
            || self.custom_agent_manager.is_some()
    }

    /// Both entry and retention processes must verify the visible tags, content generation, and actual mount status. It is not allowed to use backend activity tags to replace the canvas.
    fn rdp_fullscreen_target_is_current(
        &self,
        state: &RdpFullscreenState,
        cx: &Context<Self>,
    ) -> bool {
        let scope = ContentScope::Tab(state.tab_id.clone());
        let Some(view) = state.view.upgrade() else {
            return false;
        };
        self.center_panel == CenterPanel::Contributed
            && self.visible_workspace_tab_id().as_ref() == Some(&state.tab_id)
            && self.active_content_scope.as_ref() == Some(&scope)
            && self.content_host.matches_identity(&state.identity)
            && self.content_host.content_id(&scope) == Some(RDP_SESSION_CONTENT_ID)
            && self.plugin_content_is_ready(&scope)
            && self
                .content_host
                .view_for_mount(&scope, self.content_window_active)
                .is_some_and(|current| current.entity_id() == view.entity_id())
            && !view.read(cx).is_detached()
            && view.read(cx).fullscreen_available()
    }

    /// The source of the request must still be the same ready instance. The system window that was in full screen mode will remain owned by the user.
    pub(super) fn toggle_rdp_fullscreen(
        &mut self,
        action: &ToggleRdpFullscreen,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = self.rdp_fullscreen.as_ref() {
            if state.identity != action.identity {
                if state.exit_requested {
                    self.status = Some(crate::locale::text(
                        "上次系统全屏切换仍在处理，请稍后重试。",
                        "The previous system fullscreen change is still pending. Try again shortly.",
                    ));
                    cx.notify();
                }
                return;
            }
            if !state.exit_requested {
                self.exit_rdp_fullscreen(window, cx);
                return;
            }
            // Unconfirmed native requests still carry the risk of being delayed. Re-entering the system will only handle that specific request, without any need for a second round of queuing process.
            if !self.rdp_fullscreen_target_is_current(state, cx)
                || self.rdp_fullscreen_modal_open(window, cx)
            {
                return;
            }
            let Some(view) = state.view.upgrade() else {
                return;
            };
            if !view.read(cx).is_connected() {
                return;
            }
            let Some(state) = self.rdp_fullscreen.as_mut() else {
                return;
            };
            state.exit_requested = false;
            state.exit_requested_at = None;
            state.started = Instant::now();
            state.observed_os_fullscreen = window.is_fullscreen();
            view.update(cx, |view, cx| view.set_fullscreen(true, cx));
            let focus = view.read(cx).focus_handle().clone();
            window.focus(&focus, cx);
            cx.notify();
            return;
        }
        if self.rdp_fullscreen_modal_open(window, cx)
            || !self.content_host.matches_identity(&action.identity)
        {
            return;
        }
        let ContentScope::Tab(tab_id) = action.identity.scope() else {
            return;
        };
        let scope = ContentScope::Tab(tab_id.clone());
        let Some(view) = self
            .content_host
            .view(&scope)
            .and_then(|view| view.downcast::<RdpSessionView>().ok())
        else {
            return;
        };
        if !view.read(cx).is_connected() {
            return;
        }
        self.rdp_fullscreen_generation = self.rdp_fullscreen_generation.wrapping_add(1);
        let os_fullscreen = window.is_fullscreen();
        let state = RdpFullscreenState {
            tab_id: tab_id.clone(),
            identity: action.identity.clone(),
            view: view.downgrade(),
            toggled_os_fullscreen: !os_fullscreen,
            observed_os_fullscreen: os_fullscreen,
            exit_requested: false,
            exit_requested_at: None,
            started: Instant::now(),
            generation: self.rdp_fullscreen_generation,
        };
        if !self.rdp_fullscreen_target_is_current(&state, cx) {
            return;
        }
        if !os_fullscreen {
            window.toggle_fullscreen();
        }
        view.update(cx, |view, cx| view.set_fullscreen(true, cx));
        let focus = view.read(cx).focus_handle().clone();
        window.focus(&focus, cx);
        let generation = state.generation;
        let window_handle = window.window_handle();
        self.rdp_fullscreen = Some(state);
        // On some platforms, changes to the full screen layout do not affect the boundaries of the window. Frequent checks are only performed when the state changes, thereby avoiding unnecessary rendering for idle windows.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let keep = window_handle
                    .update(cx, |_, window, app| {
                        this.update(app, |root, cx| {
                            if !root
                                .rdp_fullscreen
                                .as_ref()
                                .is_some_and(|state| state.generation == generation)
                            {
                                return false;
                            }
                            root.reconcile_rdp_fullscreen(window, cx);
                            root.rdp_fullscreen
                                .as_ref()
                                .is_some_and(|state| state.generation == generation)
                        })
                        .unwrap_or(false)
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// The dashboard will be hidden only during actual exclusivity period. Once the asynchronous confirmation process is completed and the system returns to a normal state, the dashboard will reappear.
    pub(super) fn rdp_fullscreen_visible(&self) -> bool {
        self.rdp_fullscreen
            .as_ref()
            .is_some_and(|state| !state.exit_requested)
    }

    /// The platform switch will be completed asynchronously. Please release the exclusive access rights before that process is finished. Once confirmation is received, the system window can be restored to its normal state. This helps prevent any delays or freezes that might occur due to late entry.
    pub(super) fn exit_rdp_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut state) = self.rdp_fullscreen.take() else {
            return;
        };
        if let Some(view) = state.view.upgrade()
            && !view.read(cx).is_detached()
        {
            // The delayed acknowledgment message only affects the main window; it cannot be used to change the full-screen state of windows that have been moved to separate locations.
            view.update(cx, |view, cx| view.set_fullscreen(false, cx));
        }
        if self.rdp_fullscreen_target_is_current(&state, cx)
            && !self.rdp_fullscreen_modal_open(window, cx)
            && let Some(view) = state.view.upgrade()
        {
            let focus = view.read(cx).focus_handle().clone();
            window.focus(&focus, cx);
        }
        if state.toggled_os_fullscreen && !state.observed_os_fullscreen && !window.is_fullscreen() {
            state.exit_requested = true;
            state.exit_requested_at.get_or_insert_with(Instant::now);
            self.rdp_fullscreen = Some(state);
            cx.notify();
            return;
        }
        if state.toggled_os_fullscreen && window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        cx.notify();
    }

    /// Both repainting and polling check for external full-screen exits, tag changes,
    /// disconnections, and modal states. If any of these conditions fail, the same recovery path is
    /// followed. After the timeout period for exiting the window expires, the state is cleared and
    /// the 250ms polling is stopped to prevent the system from permanently locking up when handling
    /// full-screen requests.
    ///
    /// @author kongweiguang
    pub(super) fn reconcile_rdp_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.rdp_fullscreen.as_mut() else {
            return;
        };
        let os_fullscreen = window.is_fullscreen();
        if os_fullscreen {
            state.observed_os_fullscreen = true;
        }
        let pending_expired =
            !state.observed_os_fullscreen && state.started.elapsed() >= Duration::from_secs(3);
        if state.exit_requested && !os_fullscreen {
            let exit_grace_expired = state
                .exit_requested_at
                .is_some_and(|requested| requested.elapsed() >= RDP_FULLSCREEN_EXIT_GRACE);
            if exit_grace_expired {
                self.rdp_fullscreen = None;
                cx.notify();
            }
            return;
        }
        let exit = state.exit_requested
            || state.observed_os_fullscreen && !os_fullscreen
            || pending_expired;
        if exit {
            if pending_expired && !state.exit_requested {
                self.status = Some(crate::locale::text(
                    "系统尚未进入全屏，已恢复工作台。",
                    "The system did not enter fullscreen; the workspace was restored.",
                ));
            }
            self.exit_rdp_fullscreen(window, cx);
            return;
        }
        let current = self
            .rdp_fullscreen
            .as_ref()
            .is_some_and(|state| self.rdp_fullscreen_target_is_current(state, cx));
        if !current || self.rdp_fullscreen_modal_open(window, cx) {
            self.exit_rdp_fullscreen(window, cx);
        }
    }
}
