//! The real mouse distribution in the nested Kit menu results in a regression; it covers the structure where the left-side object menu and the background menu share the hit area.
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc};

use gpui_kit::{
    Context, FocusHandle, IntoElement, MouseButton, Render, TestAppContext, Window,
    component::menu::{ContextMenuExt as _, PopupMenuItem},
    div, point,
    prelude::*,
    px,
};

/// The menu construction records indicate that only those objects that match the criteria are allowed to be opened. The action records further confirm that keyboard and mouse inputs can indeed be executed.
struct NestedMenus {
    opened: Rc<RefCell<Vec<&'static str>>>,
    invoked: Rc<RefCell<Vec<&'static str>>>,
    focus: FocusHandle,
}

impl Render for NestedMenus {
    /// Use nested combinations of production kits to avoid manually invoking menu closures, thereby preventing issues related to the incorrect order in which mouse events are processed.
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let opened = self.opened.clone();
        let invoked = self.invoked.clone();
        div()
            .id("navigation")
            .size_full()
            .track_focus(&self.focus)
            .flex()
            .flex_col()
            .children(["group", "host", "profile", "container"].map(|target| {
                let opened = self.opened.clone();
                let invoked = self.invoked.clone();
                div()
                    .id(target)
                    .w_full()
                    .h(px(40.))
                    .flex_shrink_0()
                    .context_menu(move |menu, _, _| {
                        opened.borrow_mut().push(target);
                        let invoked = invoked.clone();
                        menu.item(PopupMenuItem::new(target).on_click(move |_, _, _| {
                            invoked.borrow_mut().push(target);
                        }))
                    })
            }))
            .context_menu(move |menu, _, _| {
                opened.borrow_mut().push("background");
                let invoked = invoked.clone();
                menu.item(PopupMenuItem::new("background").on_click(move |_, _, _| {
                    invoked.borrow_mut().push("background");
                }))
            })
    }
}

/// Only the innermost menu can be opened using the right-click button in one session. After closing it, you can still open and execute other menus or change the background image. The focus will then return to the original navigation interface.
#[gpui_kit::test]
fn nested_context_menu_opens_only_the_clicked_target(app: &mut TestAppContext) {
    app.update(crate::init);
    let opened = Rc::new(RefCell::new(Vec::new()));
    let invoked = Rc::new(RefCell::new(Vec::new()));
    let (root, visual) = app.add_window_view({
        let opened = opened.clone();
        let invoked = invoked.clone();
        move |window, cx| {
            let focus = cx.focus_handle();
            focus.focus(window, cx);
            NestedMenus {
                opened,
                invoked,
                focus,
            }
        }
    });
    visual.run_until_parked();
    visual.update(|window, cx| window.draw(cx).clear(cx));

    for (ix, target) in ["group", "host", "profile", "container", "background"]
        .into_iter()
        .enumerate()
    {
        opened.borrow_mut().clear();
        let position = point(px(10.), px(ix as f32 * 40. + 20.));
        visual.simulate_mouse_down(position, MouseButton::Right, Default::default());
        visual.simulate_mouse_up(position, MouseButton::Right, Default::default());
        visual.run_until_parked();
        visual.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            &*opened.borrow(),
            &[target],
            "one press must claim one menu"
        );

        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(root.read(cx).focus.is_focused(window));
        });
        assert_eq!(
            invoked.borrow().len(),
            ix,
            "Escape must not execute an item"
        );
        opened.borrow_mut().clear();
        visual.simulate_mouse_down(position, MouseButton::Right, Default::default());
        visual.simulate_mouse_up(position, MouseButton::Right, Default::default());
        visual.run_until_parked();
        visual.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(&*opened.borrow(), &[target]);
        if ix % 2 == 0 {
            visual.simulate_keystrokes("down enter");
        } else {
            let item = point(position.x + px(30.), position.y + px(17.));
            visual.simulate_mouse_move(item, None, Default::default());
            visual.simulate_click(item, Default::default());
        }
        visual.run_until_parked();
        visual.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(invoked.borrow().last(), Some(&target));
        assert_eq!(
            invoked.borrow().len(),
            ix + 1,
            "action must fire exactly once"
        );
    }

    // If you don’t press the Escape key first, right-clicking in different areas will only allow you to save one menu at a time.
    for y in [20., 140., 180., 60.] {
        let position = point(px(300.), px(y));
        visual.simulate_mouse_down(position, MouseButton::Right, Default::default());
        visual.simulate_mouse_up(position, MouseButton::Right, Default::default());
        visual.run_until_parked();
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            let menus = gpui_kit::base::test_support::snapshots(window);
            assert_eq!(
                menus
                    .iter()
                    .filter(|node| node.visible() && node.role() == Some(gpui_kit::Role::Menu))
                    .count(),
                1
            );
        });
    }
}

/// Controlled native `Popup` popover: The popover does not automatically expand when the trigger is
/// pressed (compatible with dragging and cursor positioning in input fields). The popover remains
/// open when the trigger is clicked. If the popover is clicked outside the trigger or the Escape
/// key is pressed, it will collapse and return the focus to its original position. The global
/// deferred context is automatically released during unmount.
///
/// @author kongweiguang
#[gpui_kit::test]
fn controlled_popup_preserves_trigger_clicks_dismiss_and_focus_restore(app: &mut TestAppContext) {
    use super::ControlledPopup;

    struct ControlledPopupHarness {
        open: bool,
        opener_focus: FocusHandle,
        inner_focus: FocusHandle,
        dismisses: Rc<RefCell<usize>>,
    }

    impl Render for ControlledPopupHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let view = cx.entity();
            let dismisses = self.dismisses.clone();
            let inner_focus = self.inner_focus.clone();
            div().size_full().track_focus(&self.opener_focus).child(
                ControlledPopup::new(
                    "controlled-popup-test",
                    div()
                        .id("controlled-popup-trigger")
                        .debug_selector(|| "controlled-popup-trigger".into())
                        .size(px(80.)),
                )
                .size(px(80.))
                .offset(px(6.))
                .open(self.open)
                .on_dismiss(move |_, cx| {
                    *dismisses.borrow_mut() += 1;
                    view.update(cx, |this, cx| {
                        this.open = false;
                        cx.notify();
                    });
                })
                .content(move |_, _, _| {
                    div()
                        .id("controlled-popup-body")
                        .debug_selector(|| "controlled-popup-body".into())
                        .track_focus(&inner_focus)
                        .size(px(60.))
                }),
            )
        }
    }

    app.update(crate::init);
    let dismisses = Rc::new(RefCell::new(0));
    let (view, visual) = app.add_window_view({
        let dismisses = dismisses.clone();
        move |window, cx| {
            let opener_focus = cx.focus_handle();
            opener_focus.focus(window, cx);
            ControlledPopupHarness {
                open: false,
                opener_focus,
                inner_focus: cx.focus_handle(),
                dismisses,
            }
        }
    });
    visual.run_until_parked();
    visual.update(|window, cx| window.draw(cx).clear(cx));

    // Pressing the trigger directly must NOT open the popup (preserves drag/input behavior).
    let trigger_center = visual
        .debug_bounds("controlled-popup-trigger")
        .expect("trigger rendered")
        .center();
    visual.simulate_mouse_down(trigger_center, MouseButton::Left, Default::default());
    visual.simulate_mouse_up(trigger_center, MouseButton::Left, Default::default());
    visual.run_until_parked();
    visual.update(|window, cx| window.draw(cx).clear(cx));
    assert!(
        visual.debug_bounds("controlled-popup-body").is_none(),
        "mouse down on trigger must not auto-open a ControlledPopup"
    );

    // Controlled open mounts content and registers deferred context.
    view.update(visual, |this, cx| {
        this.open = true;
        cx.notify();
    });
    visual.run_until_parked();
    visual.update(|window, cx| window.draw(cx).clear(cx));
    assert!(visual.debug_bounds("controlled-popup-body").is_some());
    visual.update(|_, cx| {
        assert!(gpui_kit::base::GlobalState::is_in_deferred_context(cx));
    });

    // Clicking inside the trigger keeps the popup open (search Input caret repositioning).
    visual.simulate_mouse_down(trigger_center, MouseButton::Left, Default::default());
    visual.simulate_mouse_up(trigger_center, MouseButton::Left, Default::default());
    visual.run_until_parked();
    visual.update(|window, cx| window.draw(cx).clear(cx));
    assert!(
        visual.debug_bounds("controlled-popup-body").is_some(),
        "clicking inside trigger bounds must keep ControlledPopup open"
    );
    assert_eq!(*dismisses.borrow(), 0);

    // Clicking outside dismisses and fires on_dismiss.
    visual.simulate_mouse_down(
        point(px(300.), px(300.)),
        MouseButton::Left,
        Default::default(),
    );
    visual.simulate_mouse_up(
        point(px(300.), px(300.)),
        MouseButton::Left,
        Default::default(),
    );
    visual.run_until_parked();
    visual.update(|window, cx| window.draw(cx).clear(cx));
    assert!(visual.debug_bounds("controlled-popup-body").is_none());
    assert_eq!(*dismisses.borrow(), 1);
    visual.update(|_, cx| {
        assert!(!gpui_kit::base::GlobalState::is_in_deferred_context(cx));
    });

    // Opening again, focusing content, and pressing Escape dismisses and restores opener focus.
    visual.update(|window, cx| {
        let opener_focus = view.read(cx).opener_focus.clone();
        opener_focus.focus(window, cx);
    });
    view.update(visual, |this, cx| {
        this.open = true;
        cx.notify();
    });
    visual.run_until_parked();
    visual.update(|window, cx| window.draw(cx).clear(cx));
    visual.update(|window, cx| {
        let inner_focus = view.read(cx).inner_focus.clone();
        inner_focus.focus(window, cx);
        window.draw(cx).clear(cx);
    });
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    visual.update(|window, cx| {
        window.draw(cx).clear(cx);
        assert!(
            view.read(cx).opener_focus.is_focused(window),
            "Escape from popup content must restore previous focus"
        );
    });
    assert!(visual.debug_bounds("controlled-popup-body").is_none());
    assert_eq!(*dismisses.borrow(), 2);
}
