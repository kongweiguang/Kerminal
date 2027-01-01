//! Unify the modal focus boundary with the surface shell: take over the focus, disable reentrancy guard, allow layer-by-layer exit of Escape, and restore the previous focus.
//!
//! Follow the Pure Render Law: `ModalBoundary` is a `RenderOnce` shell with no side effects. It
//! never calls entities within `render()`, nor modifies the focus of any elements. All state
//! transitions occur explicitly during event callbacks or command processors, and are managed by
//! `ModalBoundaryState`.
//!
//! @author kongweiguang

use std::rc::Rc;

use gpui_kit::{
    AnyElement, App, FocusHandle, IntoElement, KeyDownEvent, Pixels, RenderOnce, Role,
    SharedString, Window, base::FocusTrapElement as _, div, prelude::*, px,
};

use crate::{theme::ThemeTokens, ui_backdrop};

type ModalDismissHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// The focus of the modal layer and the reentrancy lifecycle state are held by the view entity that opens this modal.
///
/// @author kongweiguang
#[derive(Debug)]
pub(crate) struct ModalBoundaryState {
    focus_handle: FocusHandle,
    previous_focus: Option<FocusHandle>,
    open: bool,
    closing: bool,
}

impl ModalBoundaryState {
    /// Create a modal boundary state in the closed state, and assign it a unique `FocusHandle` identifier.
    ///
    /// @author kongweiguang
    pub(crate) fn new(cx: &mut App) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            previous_focus: None,
            open: false,
            closing: false,
        }
    }

    /// Borrow the focus handle of the modal container for sharing with `.focus_trap` and the initial focus.
    ///
    /// @author kongweiguang
    pub(crate) fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    /// Whether it is currently in the open state.
    ///
    /// @author kongweiguang
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    /// Reentrancy guard: Prevents repeated triggers of the close or focus reclamation process while the process is in progress.
    ///
    /// @author kongweiguang
    pub(crate) fn is_closing(&self) -> bool {
        self.closing
    }

    /// Record the focus before the event occurs, and activate the modal interface. If the modal is already open or being closed, ignore this request and return `false`.
    ///
    /// @author kongweiguang
    pub(crate) fn open(&mut self, window: &mut Window, cx: &mut App) -> bool {
        if self.open || self.closing {
            return false;
        }
        self.previous_focus = window.focused(cx);
        self.open = true;
        self.closing = false;
        self.focus_handle.focus(window, cx);
        true
    }

    /// The first step in closing for reentrancy guard and asynchronous gate scenarios: locking the reentrancy image without unmounting the interface in advance.
    ///
    /// @author kongweiguang
    pub(crate) fn try_begin_close(&mut self) -> bool {
        if !self.open || self.closing {
            return false;
        }
        self.closing = true;
        true
    }

    /// Cancel unfinished asynchronous closures (such as when a user decides to stop exiting). This allows for continued interaction or re-requesting of closure later on.
    ///
    /// @author kongweiguang
    pub(crate) fn abort_close(&mut self) {
        self.closing = false;
    }

    /// Complete the modal closure and safely return the focus; if the original focus has been unmounted, only clear the invalid focus to avoid taking away external controls.
    ///
    /// @author kongweiguang
    pub(crate) fn close(&mut self, window: &mut Window, cx: &mut App) -> bool {
        if !self.open && !self.closing {
            return false;
        }
        let had_modal_focus = self.focus_handle.contains_focused(window, cx);
        let previous = self.previous_focus.take();
        self.open = false;
        self.closing = false;

        if had_modal_focus {
            match previous {
                Some(handle) if handle.is_rendered(window) => handle.focus(window, cx),
                _ => window.blur(cx),
            }
        }
        true
    }

    /// Check whether the previous focus that will be returned still exists. This is mainly used for accessibility checks and unit test verification purposes.
    ///
    /// @author kongweiguang
    pub(crate) fn has_saved_focus(&self) -> bool {
        self.previous_focus.is_some()
    }
}

/// A stateless shell that combines unified modal masks, background blurting, rounded corners on surfaces, focus trapping, and Escape handling.
///
/// @author kongweiguang
#[derive(IntoElement)]
pub(crate) struct ModalBoundary {
    id: SharedString,
    trap_id: SharedString,
    focus_handle: FocusHandle,
    theme: ThemeTokens,
    max_width: Option<Pixels>,
    height: Option<Pixels>,
    max_height: Option<Pixels>,
    overlay_closable: bool,
    on_dismiss: Option<ModalDismissHandler>,
    child: Option<AnyElement>,
}

impl ModalBoundary {
    /// Creates a modal boundary shell based on the `FocusHandle` held by the caller and the current `ThemeTokens`.
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        id: impl Into<SharedString>,
        focus_handle: &FocusHandle,
        theme: ThemeTokens,
    ) -> Self {
        let id = id.into();
        let trap_id = SharedString::from(format!("{id}-focus-trap"));
        Self {
            id,
            trap_id,
            focus_handle: focus_handle.clone(),
            theme,
            max_width: None,
            height: None,
            max_height: None,
            overlay_closable: true,
            on_dismiss: None,
            child: None,
        }
    }

    /// Explicitly overrides the focus trap element ID, compatible with existing acceptance selectors.
    ///
    /// @author kongweiguang
    pub(crate) fn trap_id(mut self, id: impl Into<SharedString>) -> Self {
        self.trap_id = id.into();
        self
    }

    /// Set the maximum width of the modal body.
    ///
    /// @author kongweiguang
    pub(crate) fn max_width(mut self, width: Pixels) -> Self {
        self.max_width = Some(width);
        self
    }

    /// Set the fixed height of the modal body (the content area will scroll automatically within it).
    ///
    /// @author kongweiguang
    pub(crate) fn height(mut self, height: Pixels) -> Self {
        self.height = Some(height);
        self
    }

    /// Set the maximum height of the modal body. This helps prevent overflow when used with narrow/wide windows.
    ///
    /// @author kongweiguang
    pub(crate) fn max_height(mut self, height: Pixels) -> Self {
        self.max_height = Some(height);
        self
    }

    /// Determines whether clicking on the blank area of the mask will trigger the closure. This setting should be set to `false` when irreversible confirmation is required or when the gate cannot be saved.
    ///
    /// @author kongweiguang
    pub(crate) fn overlay_closable(mut self, closable: bool) -> Self {
        self.overlay_closable = closable;
        self
    }

    /// Unbind the unified request callback for Escape or mask clicks; the callback should continue to comply with the dirty draft confirmation and reentrancy guard rules.
    ///
    /// @author kongweiguang
    pub(crate) fn on_dismiss(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_dismiss = Some(Rc::new(handler));
        self
    }

    /// Set the modal content tree.
    ///
    /// @author kongweiguang
    pub(crate) fn child(mut self, child: impl IntoElement) -> Self {
        self.child = Some(child.into_any_element());
        self
    }
}

impl RenderOnce for ModalBoundary {
    /// Pure declarative render modal masks, surfaces, focus traps, and Escape interceptions will never change the state of entities during the render phase.
    ///
    /// @author kongweiguang
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let theme = self.theme;
        let overlay_dismiss = if self.overlay_closable {
            self.on_dismiss.clone()
        } else {
            None
        };
        let escape_dismiss = self.on_dismiss;

        let surface_id = SharedString::from(format!("{}-surface", self.id));
        let backdrop = div()
            .id(self.id)
            .absolute()
            .inset_0()
            .size_full()
            .occlude()
            .p(theme.metrics.panel_padding)
            .flex()
            .items_center()
            .justify_center()
            .bg(theme.dialog_scrim)
            .when_some(overlay_dismiss, |this, dismiss| {
                this.on_click(move |_, window, cx| dismiss(window, cx))
            });

        let surface = div()
            .id(surface_id)
            .role(Role::Dialog)
            .w_full()
            .min_w(px(0.))
            .min_h(px(0.))
            .when_some(self.max_width, |this, width| this.max_w(width))
            .when_some(self.height, |this, height| this.h(height))
            .when_some(self.max_height, |this, height| this.max_h(height))
            .occlude()
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(theme.radius_dialog)
            .border_1()
            .border_color(theme.border)
            .bg(theme.floating_surface)
            .key_context("ModalBoundary")
            .on_click(|_, _, cx| cx.stop_propagation())
            .when_some(escape_dismiss, |this, dismiss| {
                this.on_key_down(
                    move |event: &KeyDownEvent, window: &mut Window, cx: &mut App| {
                        if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified()
                        {
                            window.prevent_default();
                            cx.stop_propagation();
                            dismiss(window, cx);
                        }
                    },
                )
            })
            .when_some(self.child, |this, child| this.child(child))
            .focus_trap(self.trap_id, &self.focus_handle);

        ui_backdrop::modal_backdrop(
            backdrop.child(ui_backdrop::floating_surface(
                surface,
                theme,
                theme.radius_dialog,
            )),
            theme,
        )
    }
}

#[cfg(test)]
#[path = "../../tests/unit/primitives_modal_boundary.rs"]
mod tests;
