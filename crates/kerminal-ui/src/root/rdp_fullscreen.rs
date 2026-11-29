//! 将 RDP 全屏限定在已确认的标签、内容实例和原生窗口内。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use gpui_kit::{Context, WeakEntity, Window, component::WindowExt as _};
use kerminal_domain::identity::TabId;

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

/// 退出等待迟到原生全屏确认的有界宽限；超时后放弃等待并停止 250ms 轮询，避免永久锁死全屏入口。
const RDP_FULLSCREEN_EXIT_GRACE: Duration = Duration::from_secs(5);

/// 区分原先已全屏和本次请求，并记住异步平台是否已经确认窗口状态。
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
    /// 禁止真实模态、设置及退出准备期间进入或停留在独占布局，普通下拉菜单不属于模态。
    fn rdp_fullscreen_modal_open(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        window.has_active_prompt()
            || window.has_active_dialog(cx)
            || window.has_active_sheet(cx)
            || self.host_shutdown_requested
            || self.preferences_modal_open
            || self.connections_modal_open
            || self.connection_prompt_modal_open
            || self.snippet_editor_modal_open
            || self.quick_open_modal_open
            || self.root_confirmation_owner.is_some()
            || self.pending_quit_intent.is_some()
            || self.quit_ready_intent.is_some()
            || self.custom_agent_manager.is_some()
            || self
                .tool_rail_customizer
                .as_ref()
                .is_some_and(|dialog| dialog.read(cx).is_open())
    }

    /// 进入和续留均核验可见标签、内容代次与真实挂载状态，不能用后台活动标签冒充画布。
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

    /// 请求来源必须仍是同一就绪实例；已经全屏的系统窗口由用户继续拥有。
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
            // 未确认的原生请求仍有迟到风险；重新进入只接管该请求，不排队第二次 toggle。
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
        // 部分平台的全屏变化不改变边界；低频核对只在状态变化时重绘，避免空闲窗口持续绘制。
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

    /// 仅实际独占时隐藏工作台；等待异步进入回执的退出状态立即恢复正常内容。
    pub(super) fn rdp_fullscreen_visible(&self) -> bool {
        self.rdp_fullscreen
            .as_ref()
            .is_some_and(|state| !state.exit_requested)
    }

    /// 平台切换异步完成前先解除独占，待确认后再还原系统窗口，避免迟到进入导致卡住。
    pub(super) fn exit_rdp_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut state) = self.rdp_fullscreen.take() else {
            return;
        };
        if let Some(view) = state.view.upgrade()
            && !view.read(cx).is_detached()
        {
            // 迟到的主窗口回执只恢复主窗口，不能改写已迁到独立窗口的全屏状态。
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

    /// 重绘与轮询都检查外部全屏退出、标签变化、断线和模态，任何失效都走同一恢复路径；
    /// 退出宽限超时后清空状态并停止 250ms 轮询，防止系统忽略全屏请求时永久锁死。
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
