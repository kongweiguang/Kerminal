//! The independent RDP window shares the same content instance with the original workspace tab.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use crate::{
    features::rdp::{
        content::RDP_SESSION_CONTENT_ID,
        fullscreen::ToggleRdpFullscreen,
        view::{RdpSessionView, detached_window::ToggleRdpDetached},
    },
    plugins::content::{ContentInstanceIdentity, ContentScope, ContentStateChanged},
};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Context, Entity, IntoElement, Render,
    Subscription, TitlebarOptions, WeakEntity, Window, WindowBounds, WindowOptions,
    base::{StyledExt as _, TestSupportExt as _},
    component::{
        ActiveTheme as _, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px, rems, size,
};

use super::{CenterPanel, RootView};

/// Only the current window and its contents are saved; the actual connection remains with the original ContentHost.
pub(super) struct DetachedRdpState {
    pub(super) identity: ContentInstanceIdentity,
    pub(super) view: Entity<RdpSessionView>,
    pub(super) window: AnyWindowHandle,
    host_name: String,
}

/// Exit the application in a separate window, pending confirmation from the system. This prevents any potential permanent leaks due to missed polling during system transitions.
const DETACHED_FULLSCREEN_EXIT_GRACE: Duration = Duration::from_secs(5);

/// The independent window takes over the rendering and window activity of the entity. Weak references to the host prevent circular references from occurring.
struct DetachedRdpWindow {
    view: Entity<RdpSessionView>,
    identity: ContentInstanceIdentity,
    root: WeakEntity<RootView>,
    main_window: AnyWindowHandle,
    fullscreen_started: Option<Instant>,
    fullscreen_observed: bool,
    fullscreen_exit_requested: bool,
    fullscreen_exit_requested_at: Option<Instant>,
    fullscreen_toggled_os: bool,
    _activation: Subscription,
}

impl DetachedRdpWindow {
    /// The changes to window activation only affect the input and clipboard functions of the current window. They do not depend on the current tab of the main window.
    fn new(
        view: Entity<RdpSessionView>,
        identity: ContentInstanceIdentity,
        root: WeakEntity<RootView>,
        main_window: AnyWindowHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            this.view.update(cx, |view, cx| {
                if let Err(error) = view.visibility_changed(true, window.is_window_active(), cx) {
                    tracing::warn!(message = %error.public_message(), "RDP window activation failed");
                }
            });
        });
        let close_root = root.clone();
        let close_identity = identity.clone();
        let detached_window = window.window_handle();
        window.on_window_should_close(cx, move |_, app| {
            let root = close_root.clone();
            let identity = close_identity.clone();
            // The platform shutdown callback must be returned first, before migrating and terminating the window. This prevents reentrancy of the native shutdown event.
            app.spawn(async move |app| {
                app.background_executor()
                    .timer(Duration::from_millis(1))
                    .await;
                app.update(|app| {
                    schedule_reattach(root, main_window, detached_window, identity, app);
                });
            })
            .detach();
            false
        });
        Self {
            view,
            identity,
            root,
            main_window,
            fullscreen_started: None,
            fullscreen_observed: false,
            fullscreen_exit_requested: false,
            fullscreen_exit_requested_at: None,
            fullscreen_toggled_os: false,
            _activation: activation,
        }
    }

    /// Exiting the waiting state for late arrivals; windows in full screen mode cannot be exited via RDP.
    fn exit_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.view
            .update(cx, |view, cx| view.set_fullscreen(false, cx));
        if self.fullscreen_toggled_os && window.is_fullscreen() {
            window.toggle_fullscreen();
            self.fullscreen_started = None;
            self.fullscreen_exit_requested = false;
            self.fullscreen_exit_requested_at = None;
        } else if self.fullscreen_toggled_os && !self.fullscreen_observed {
            self.fullscreen_exit_requested = true;
            self.fullscreen_exit_requested_at
                .get_or_insert_with(Instant::now);
        } else {
            self.fullscreen_started = None;
            self.fullscreen_exit_requested = false;
            self.fullscreen_exit_requested_at = None;
        }
    }

    /// The full-screen operation on the platform may be completed asynchronously. Polling is retained to handle late receipts and system or connection status changes. Polling will automatically stop after the grace period expires.
    ///
    /// @author kongweiguang
    fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.fullscreen_started.is_some() {
            if !self.fullscreen_exit_requested {
                self.exit_fullscreen(window, cx);
            }
            return;
        }
        if !self.view.read(cx).is_connected() {
            return;
        }
        self.fullscreen_started = Some(Instant::now());
        self.fullscreen_observed = window.is_fullscreen();
        self.fullscreen_exit_requested = false;
        self.fullscreen_exit_requested_at = None;
        self.fullscreen_toggled_os = !window.is_fullscreen();
        if self.fullscreen_toggled_os {
            window.toggle_fullscreen();
        }
        self.view
            .update(cx, |view, cx| view.set_fullscreen(true, cx));
        let handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let keep = handle
                    .update(cx, |_, window, app| {
                        this.update(app, |this, cx| {
                            let Some(started) = this.fullscreen_started else {
                                return false;
                            };
                            if window.is_fullscreen() {
                                this.fullscreen_observed = true;
                                if this.fullscreen_exit_requested {
                                    this.exit_fullscreen(window, cx);
                                    return false;
                                }
                            } else if this.fullscreen_observed {
                                this.fullscreen_started = None;
                                this.fullscreen_exit_requested = false;
                                this.fullscreen_exit_requested_at = None;
                                this.view
                                    .update(cx, |view, cx| view.set_fullscreen(false, cx));
                                return false;
                            } else if this.fullscreen_exit_requested
                                && this.fullscreen_exit_requested_at.is_some_and(|requested| {
                                    requested.elapsed() >= DETACHED_FULLSCREEN_EXIT_GRACE
                                })
                            {
                                this.fullscreen_started = None;
                                this.fullscreen_exit_requested = false;
                                this.fullscreen_exit_requested_at = None;
                                return false;
                            }
                            if !this.fullscreen_exit_requested
                                && (!this.view.read(cx).fullscreen_available()
                                    || (!this.fullscreen_observed
                                        && started.elapsed() >= Duration::from_secs(3)))
                            {
                                this.exit_fullscreen(window, cx);
                            }
                            this.fullscreen_started.is_some()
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
    }
}

impl Render for DetachedRdpWindow {
    /// The window root only forwards actions related to the original identity. The screen and session status still originate from the same entity.
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .on_action(cx.listener(|this, action: &ToggleRdpDetached, window, cx| {
                if action.identity == this.identity {
                    schedule_reattach(
                        this.root.clone(),
                        this.main_window,
                        window.window_handle(),
                        action.identity.clone(),
                        cx,
                    );
                }
            }))
            .on_action(
                cx.listener(|this, action: &ToggleRdpFullscreen, window, cx| {
                    if action.identity == this.identity {
                        this.toggle_fullscreen(window, cx);
                    }
                }),
            )
            .on_action(cx.listener(|this, action: &ContentStateChanged, _, cx| {
                if action.identity == this.identity {
                    let root = this.root.clone();
                    let action = action.clone();
                    cx.defer(move |app| {
                        let _ = root.update(app, |root, cx| {
                            root.plugin_content_state_changed(&action, cx)
                        });
                    });
                }
            }))
            .child(self.view.clone())
    }
}

/// It is necessary to update the main window after the current independent window event ends, to prevent reentrancy of the borrowed windows and views.
fn schedule_reattach(
    root: WeakEntity<RootView>,
    main_window: AnyWindowHandle,
    detached_window: AnyWindowHandle,
    identity: ContentInstanceIdentity,
    app: &mut App,
) {
    app.defer(move |app| {
        let result = main_window.update(app, |_, window, app| {
            root.update(app, |root, cx| root.reattach_rdp(&identity, window, cx))
        });
        if !matches!(result, Ok(Ok(()))) {
            let _ = detached_window.update(app, |_, window, _| window.remove_window());
        }
    });
}

impl RootView {
    /// Only those RDP tags that are currently visible, connected, and match the generation can be removed.
    pub(super) fn toggle_rdp_detached(
        &mut self,
        action: &ToggleRdpDetached,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ContentScope::Tab(tab_id) = action.identity.scope() else {
            return;
        };
        if self.rdp_detached.contains_key(tab_id) {
            self.reattach_rdp(&action.identity, window, cx);
            return;
        }
        if self.rdp_detaching.contains_key(tab_id) {
            return;
        }
        let scope = ContentScope::Tab(tab_id.clone());
        if self.host_shutdown_requested
            || self.center_panel != CenterPanel::Contributed
            || self.visible_workspace_tab_id().as_ref() != Some(tab_id)
            || !self.content_host.matches_identity(&action.identity)
            || self.content_host.content_id(&scope) != Some(RDP_SESSION_CONTENT_ID)
            || !self.plugin_content_is_ready(&scope)
        {
            return;
        }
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
        if self.rdp_fullscreen_visible() {
            self.exit_rdp_fullscreen(window, cx);
        }
        if let Err(error) = view.update(cx, |view, cx| view.prepare_window_transfer(window, cx)) {
            self.status = Some(error.public_message().to_owned().into());
            cx.notify();
            return;
        }
        self.plugin_content_state_changed(
            &ContentStateChanged {
                identity: action.identity.clone(),
            },
            cx,
        );
        let snapshot = view.read(cx).snapshot();
        let width = if snapshot.resolution.0 == 0 {
            1280
        } else {
            snapshot.resolution.0.clamp(640, 1600)
        };
        let height = if snapshot.resolution.1 == 0 {
            800
        } else {
            snapshot.resolution.1.clamp(480, 1000)
        };
        let bounds =
            WindowBounds::centered(None, size(px(f32::from(width)), px(f32::from(height))), cx);
        let options = WindowOptions {
            window_bounds: Some(bounds),
            titlebar: Some(TitlebarOptions {
                title: Some(format!("{} — Kerminal RDP", snapshot.host_name).into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let weak_root = cx.entity().downgrade();
        let identity = action.identity.clone();
        let action_identity = action.identity.clone();
        let tab_id = tab_id.clone();
        self.rdp_detaching
            .insert(tab_id.clone(), action_identity.clone());
        cx.notify();
        let host_name = snapshot.host_name;
        let detached_view = view.clone();
        let main_window = window.window_handle();
        let open_task = gpui_kit::open_window(options, cx, move |new_window, app| {
            detached_view.update(app, |view, cx| {
                view.rebind_window(new_window, true, cx);
                if let Err(error) = view.visibility_changed(true, new_window.is_window_active(), cx) {
                    tracing::warn!(message = %error.public_message(), "RDP window visibility failed");
                }
            });
            let focus = detached_view.read(app).focus_handle().clone();
            new_window.focus(&focus, app);
            app.new(|cx| {
                DetachedRdpWindow::new(
                    detached_view,
                    identity,
                    weak_root,
                    main_window,
                    new_window,
                    cx,
                )
            })
        });
        cx.spawn(async move |weak_self, cx| {
            let result = open_task.await;
            match result {
                Ok((handle, _)) => {
                    let should_close = weak_self
                        .update(cx, |root, cx| {
                            let still_pending =
                                root.take_matching_rdp_detaching(&tab_id, &action_identity);
                            if !still_pending
                                || root.host_shutdown_requested
                                || !root.content_host.matches_identity(&action_identity)
                                || root.rdp_detached.contains_key(&tab_id)
                            {
                                return true;
                            }
                            root.rdp_detached.insert(
                                tab_id.clone(),
                                DetachedRdpState {
                                    identity: action_identity.clone(),
                                    view: view.clone(),
                                    window: handle,
                                    host_name,
                                },
                            );
                            cx.notify();
                            false
                        })
                        .unwrap_or(true);
                    if should_close {
                        let _ = handle.update(cx, |_, new_window, _| new_window.remove_window());
                    }
                }
                Err(error) => {
                    let restore_visibility = weak_self
                        .update(cx, |root, cx| {
                            if !root.take_matching_rdp_detaching(&tab_id, &action_identity) {
                                return None;
                            }
                            root.status = Some(crate::locale::text(
                                "无法打开 RDP 独立窗口。",
                                "Could not open the RDP window.",
                            ));
                            tracing::warn!(%error, "could not open RDP window");
                            cx.notify();
                            if root.host_shutdown_requested
                                || !root.content_host.matches_identity(&action_identity)
                            {
                                return None;
                            }
                            Some(
                                root.center_panel == CenterPanel::Contributed
                                    && root.visible_workspace_tab_id().as_ref() == Some(&tab_id),
                            )
                        })
                        .ok()
                        .flatten();
                    if let Some(visible) = restore_visibility {
                        let _ = main_window.update(cx, |_, window, app| {
                            view.update(app, |view, cx| {
                                view.rebind_window(window, false, cx);
                                let _ =
                                    view.visibility_changed(visible, window.is_window_active(), cx);
                            });
                        });
                    }
                }
            }
        })
        .detach();
    }

    /// It will only be removed when the record to be removed is of the same generation as the content generated in this asynchronous process. This prevents expired tasks from wiping out new generations of data.
    ///
    /// @author kongweiguang
    pub(super) fn take_matching_rdp_detaching(
        &mut self,
        tab_id: &kerminal_core::model::identity::TabId,
        identity: &ContentInstanceIdentity,
    ) -> bool {
        if self.rdp_detaching.get(tab_id) == Some(identity) {
            self.rdp_detaching.remove(tab_id);
            true
        } else {
            false
        }
    }

    /// First, release the Atlas window that is currently independent. Then, move the same entity back to the main window, and close the independent window.
    fn reattach_rdp(
        &mut self,
        identity: &ContentInstanceIdentity,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ContentScope::Tab(tab_id) = identity.scope() else {
            return;
        };
        let Some(state) = self.rdp_detached.get(tab_id) else {
            return;
        };
        if state.identity != *identity
            || !self.content_host.matches_identity(identity)
            || self.host_shutdown_requested
        {
            return;
        }
        let detached = state.window;
        let view = state.view.clone();
        let result = detached.update(cx, |_, old_window, app| {
            view.update(app, |view, cx| view.prepare_window_transfer(old_window, cx))
        });
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                self.status = Some(error.public_message().to_owned().into());
                cx.notify();
                return;
            }
            Err(error) => {
                self.status = Some(crate::locale::text(
                    "无法访问 RDP 独立窗口。",
                    "Could not access the RDP window.",
                ));
                tracing::warn!(%error, "could not reattach RDP window");
                cx.notify();
                return;
            }
        }
        view.update(cx, |view, cx| {
            view.set_fullscreen(false, cx);
            view.rebind_window(window, false, cx);
            let visible = self.center_panel == CenterPanel::Contributed
                && self.visible_workspace_tab_id().as_ref() == Some(tab_id);
            let _ = view.visibility_changed(visible, window.is_window_active(), cx);
        });
        self.rdp_detached.remove(tab_id);
        let _ = detached.update(cx, |_, old_window, _| old_window.remove_window());
        self.plugin_content_state_changed(
            &ContentStateChanged {
                identity: identity.clone(),
            },
            cx,
        );
        let event = super::WorkspaceTabEvent::Activate(tab_id.clone());
        if self.handle_workspace_tab_event(&event, window, cx) {
            self.activate_workspace_tab(tab_id, window, cx);
            view.update(cx, |view, cx| {
                if let Err(error) = view.visibility_changed(true, window.is_window_active(), cx) {
                    tracing::warn!(message = %error.public_message(), "RDP window visibility failed");
                }
            });
        }
        window.activate_window();
        cx.notify();
    }

    /// The placeholder only includes the current host and two specific actions. The structure of tags remains stable, as does the identity of entities.
    pub(super) fn render_detached_rdp_placeholder(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.center_panel != CenterPanel::Contributed {
            return None;
        }
        let ContentScope::Tab(tab_id) = self.active_content_scope.as_ref()? else {
            return None;
        };
        let Some(state) = self.rdp_detached.get(tab_id) else {
            if !self.rdp_detaching.contains_key(tab_id) {
                return None;
            }
            return Some(
                div()
                    .id("rdp-detaching-placeholder")
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_4()
                    .child(
                        div()
                            .w(rems(22.))
                            .max_w_full()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p_5()
                            .rounded_lg()
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().popover)
                            .text_color(cx.theme().muted_foreground)
                            .text_sm()
                            .child(crate::locale::text(
                                "正在独立窗口中打开…",
                                "Opening in a standalone window…",
                            )),
                    )
                    .into_any_element(),
            );
        };
        let name = state.host_name.clone();
        let focus_window = state.window;
        let identity = state.identity.clone();
        Some(
            div()
                .id("rdp-detached-placeholder")
                .test_support()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .p_4()
                .child(
                    div()
                        .w(rems(22.))
                        .max_w_full()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .p_5()
                        .rounded_lg()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().popover)
                        .text_color(cx.theme().foreground)
                        .child(div().font_semibold().truncate().child(name))
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(crate::locale::text(
                                    "已在独立窗口中打开",
                                    "Open in a standalone window",
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .child(
                                    Button::new("rdp-focus-detached")
                                        .small()
                                        .primary()
                                        .label(crate::locale::text("聚焦窗口", "Focus window"))
                                        .on_click(move |_, _, app| {
                                            let _ = focus_window.update(app, |_, window, _| {
                                                window.activate_window()
                                            });
                                        }),
                                )
                                .child(
                                    Button::new("rdp-placeholder-reattach")
                                        .small()
                                        .outline()
                                        .label(crate::locale::text(
                                            "嵌回标签页",
                                            "Re-attach to tab",
                                        ))
                                        .on_click(cx.listener(move |root, _, window, cx| {
                                            root.reattach_rdp(&identity, window, cx)
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}
