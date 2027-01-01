//! The real keystrokes during the repetition of the handle and the empty space under the Tab sequence in the Kit focus trap.
//!
//! @author kongweiguang

use gpui_kit::{
    AppContext as _, Context, FocusHandle, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, Styled as _, TestAppContext, VisualTestContext, Window,
    base::{FocusTrapElement as _, Root, active_focus_trap},
    div, px,
};

#[derive(Clone, Copy)]
enum FocusFixtureKind {
    ForwardDuplicate,
    BackwardDuplicate,
    NoTabStopsInside,
}

struct FocusFixture {
    kind: FocusFixtureKind,
    trap: FocusHandle,
    repeated: FocusHandle,
    other: FocusHandle,
}

impl Render for FocusFixture {
    /// Repeatedly render the same focus handle, preserving the original TabStopMap identity and order, to simulate the boundaries of combined controls.
    ///
    /// @author kongweiguang
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let first = div()
            .id("focus-repeat-first")
            .size(px(20.))
            .track_focus(&self.repeated);
        let second = div()
            .id("focus-repeat-second")
            .size(px(20.))
            .track_focus(&self.repeated);
        let other = div()
            .id("focus-other")
            .size(px(20.))
            .track_focus(&self.other);
        let trap = div()
            .size(px(20.))
            .focus_trap("focus-empty-trap", &self.trap);
        let content = div().size_full().flex();
        match self.kind {
            // The tab order is A/trap/B/A. However, the actual traversal sequence is B -> A -> A.
            FocusFixtureKind::ForwardDuplicate => {
                content.child(first).child(trap).child(other).child(second)
            }
            // The sequence of keys used for Shift+Tab is B/trap/A/A. In reality, the traversal order is B -> A -> A.
            FocusFixtureKind::BackwardDuplicate => {
                content.child(other).child(trap).child(first).child(second)
            }
            FocusFixtureKind::NoTabStopsInside => content.child(first).child(trap).child(other),
        }
    }
}

/// The independent window only initializes the actual Kit Root and the focus handle, without relying on the number of controls on the setup page or asynchronous states.
///
/// @author kongweiguang
fn fixture(
    app: &mut TestAppContext,
    kind: FocusFixtureKind,
) -> (
    FocusHandle,
    FocusHandle,
    FocusHandle,
    &mut VisualTestContext,
) {
    app.update(crate::init);
    let trap = app.update(|cx| cx.focus_handle());
    let repeated = app.update(|cx| cx.focus_handle().tab_stop(true));
    let other = app.update(|cx| cx.focus_handle().tab_stop(true));
    let fixture_trap = trap.clone();
    let fixture_repeated = repeated.clone();
    let fixture_other = other.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let view = cx.new(|_| FocusFixture {
            kind,
            trap: fixture_trap,
            repeated: fixture_repeated,
            other: fixture_other,
        });
        Root::new(view, window, cx)
    });
    visual.update(|window, cx| {
        window.draw(cx).clear(cx);
        trap.focus(window, cx);
        assert_eq!(active_focus_trap(window, cx), Some(trap.clone()));
    });
    (trap, repeated, other, visual)
}

/// First, verify that the GPUI actually avoids passing through any loops at the entrance points. Then, use the actual Root button to check whether the focus is properly restored.
///
/// @author kongweiguang
fn assert_duplicate_cycle_recovers(app: &mut TestAppContext, kind: FocusFixtureKind, key: &str) {
    let (trap, repeated, other, visual) = fixture(app, kind);
    visual.update(|window, cx| {
        let step = |window: &mut Window, cx: &mut gpui_kit::App| match kind {
            FocusFixtureKind::ForwardDuplicate => window.focus_next(cx),
            FocusFixtureKind::BackwardDuplicate => window.focus_prev(cx),
            FocusFixtureKind::NoTabStopsInside => unreachable!(),
        };
        step(window, cx);
        assert!(other.is_focused(window), "首次移动应到达外部其他句柄");
        step(window, cx);
        assert!(repeated.is_focused(window), "第二次移动应到达重复句柄");
        step(window, cx);
        assert!(repeated.is_focused(window), "重复句柄应形成不经过入口的环");
        trap.focus(window, cx);
        assert_eq!(active_focus_trap(window, cx), Some(trap.clone()));
    });
    visual.simulate_keystrokes(key);
    assert!(visual.update(|window, _| trap.is_focused(window)));
}

/// When traversing the shared handle in a forward direction, it must be terminated, and the focus of the trap entry should be retained.
///
/// @author kongweiguang
#[gpui_kit::test]
fn focus_trap_forward_duplicate_handle_recovers(app: &mut TestAppContext) {
    assert_duplicate_cycle_recovers(app, FocusFixtureKind::ForwardDuplicate, "tab");
}

/// The reverse traversal must also identify duplicate handle cycles that do not contain the initial external focus point.
///
/// @author kongweiguang
#[gpui_kit::test]
fn focus_trap_backward_duplicate_handle_recovers(app: &mut TestAppContext) {
    assert_duplicate_cycle_recovers(app, FocusFixtureKind::BackwardDuplicate, "shift-tab");
}

/// When there is no internal TabStop position, bidirectional movement should restore the focus to the appropriate control, rather than causing the focus to fall on background controls.
///
/// @author kongweiguang
#[gpui_kit::test]
fn focus_trap_without_tab_stops_restores_entry(app: &mut TestAppContext) {
    let (trap, _, _, visual) = fixture(app, FocusFixtureKind::NoTabStopsInside);
    for key in ["tab", "shift-tab"] {
        visual.simulate_keystrokes(key);
        assert!(
            visual.update(|window, _| trap.is_focused(window)),
            "{key} must preserve the trap entry focus"
        );
    }
}
