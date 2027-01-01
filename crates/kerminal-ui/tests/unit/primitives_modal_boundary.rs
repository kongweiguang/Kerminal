//! Verified the focus takeover of `ModalBoundaryState`, disabled reentrancy guard, resumed from suspension, and returned the previous focus.
//!
//! @author kongweiguang

use gpui_kit::TestAppContext;

use super::ModalBoundaryState;

/// Verify that in the real window, `ModalBoundaryState::open` takes over the focus, the reentrancy guard is disabled, and `close` returns the previous focus.
#[gpui_kit::test]
fn modal_boundary_captures_restores_focus_and_guards_reentrancy(cx: &mut TestAppContext) {
    cx.update(crate::init);
    let trigger = cx.update(|cx| cx.focus_handle());
    let (view, visual) = cx.add_window_view(|_, cx| {
        struct Host {
            modal: ModalBoundaryState,
            trigger: gpui_kit::FocusHandle,
        }
        impl gpui_kit::Render for Host {
            fn render(
                &mut self,
                _: &mut gpui_kit::Window,
                _: &mut gpui_kit::Context<Self>,
            ) -> impl gpui_kit::IntoElement {
                use gpui_kit::prelude::*;
                gpui_kit::div()
                    .size_full()
                    .child(gpui_kit::div().id("trigger").track_focus(&self.trigger))
                    .when(self.modal.is_open(), |this| {
                        this.child(
                            gpui_kit::div()
                                .id("modal")
                                .track_focus(self.modal.focus_handle()),
                        )
                    })
            }
        }
        Host {
            modal: ModalBoundaryState::new(cx),
            trigger: trigger.clone(),
        }
    });

    visual.update(|window, cx| {
        view.update(cx, |host, _| {
            assert!(!host.modal.is_open());
            assert!(!host.modal.is_closing());
            assert!(!host.modal.try_begin_close());
        });

        window.focus(&trigger, cx);
        window.draw(cx).clear(cx);
        assert!(trigger.is_focused(window));

        view.update(cx, |host, cx| {
            assert!(host.modal.open(window, cx));
            assert!(host.modal.has_saved_focus());
            assert!(!host.modal.open(window, cx));
        });
        window.draw(cx).clear(cx);
        assert!(view.read(cx).modal.focus_handle().is_focused(window));

        // During the asynchronous shutdown process, the reentrancy guard is locked. Canceling this operation will restore interaction. Ultimately, the system should return to its previous focus after shutdown.
        view.update(cx, |host, cx| {
            assert!(host.modal.try_begin_close());
            assert!(host.modal.is_closing());
            assert!(!host.modal.try_begin_close());
            assert!(!host.modal.open(window, cx));

            host.modal.abort_close();
            assert!(!host.modal.is_closing());
            assert!(host.modal.is_open());

            assert!(host.modal.try_begin_close());
            assert!(host.modal.close(window, cx));
            assert!(!host.modal.is_open());
            assert!(!host.modal.is_closing());
            assert!(!host.modal.close(window, cx));
        });
        window.draw(cx).clear(cx);
        assert!(trigger.is_focused(window));
    });
}
