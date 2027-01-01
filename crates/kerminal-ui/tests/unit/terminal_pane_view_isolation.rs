//! Independent `TerminalPaneView` repaint radius isolation regression testing.
//!
//! Verify that the 500ms cursor blinking and visual alert only notify the target pane entity,
//! without triggering a full tree redraw of `RootView`. Also, verify that duplicate phases or
//! unmounted sessions are handled in a way that avoids redundant notifications.
//!
//! @author kongweiguang

use std::{cell::Cell, rc::Rc};

use gpui_kit::{AppContext as _, TestAppContext};
use kerminal_core::model::identity::{PaneId, SessionId};

use super::external_auth::tests::host_file_workspace_fixture;
use crate::{features::terminal_tools::TerminalToolsView, terminal_canvas::TerminalPaneView};

/// The flickering phase switching and visual notification mechanisms only increment the observation count for the target `TerminalPaneView`; the observation count for `RootView` remains unchanged, with no re-rendering occurring.
///
/// @author kongweiguang
#[gpui_kit::test]
fn blink_and_visual_bell_notify_only_terminal_pane_view(app: &mut TestAppContext) {
    let (_runtime, root, visual) = host_file_workspace_fixture(app, |services| services);
    let session_id = SessionId::new();
    let unmounted_session_id = SessionId::new();
    let pane_id = PaneId::new();
    let pane_notifications = Rc::new(Cell::new(0usize));
    let root_notifications = Rc::new(Cell::new(0usize));

    let pane_view = visual.update(|window, app| {
        let tools = app.new(|cx| TerminalToolsView::new(Some(session_id.clone()), window, cx));
        let root_weak = root.downgrade();
        let focus_handle = root.read(app).focus_handle.clone();
        let metrics = root.read(app).terminal_metrics.clone();
        let pane_session = session_id.clone();
        let pane_view = app.new(|_cx| {
            TerminalPaneView::new(
                pane_id,
                pane_session,
                root_weak,
                tools,
                focus_handle,
                metrics,
            )
        });
        root.update(app, |root, _cx| {
            root.agent_terminal_session_id = Some(session_id.clone());
            root.terminal_pane_views
                .insert(session_id.clone(), pane_view.clone());
        });
        pane_view
    });

    let _pane_observer = visual.update(|_, app| {
        let pane_notifications = pane_notifications.clone();
        app.observe(&pane_view, move |_, _| {
            pane_notifications.set(pane_notifications.get() + 1);
        })
    });
    let _root_observer = visual.update(|_, app| {
        let root_notifications = root_notifications.clone();
        app.observe(&root, move |_, _| {
            root_notifications.set(root_notifications.get() + 1);
        })
    });
    visual.run_until_parked();
    pane_notifications.set(0);
    root_notifications.set(0);

    // 1. Flickering phase change: Only the target pane receives notifications once; the Root receives no notifications at all.
    let blink_covered = root.update(visual, |root, cx| {
        root.notify_terminal_pane_views_blink(false, cx)
    });
    visual.run_until_parked();
    assert!(blink_covered);
    assert_eq!(pane_notifications.get(), 1);
    assert_eq!(root_notifications.get(), 0);

    // 2. Repeating the same flashing phase: returns true in case of a short circuit, with zero redundancy notifications.
    let duplicate_blink_covered = root.update(visual, |root, cx| {
        root.notify_terminal_pane_views_blink(false, cx)
    });
    visual.run_until_parked();
    assert!(duplicate_blink_covered);
    assert_eq!(pane_notifications.get(), 1);
    assert_eq!(root_notifications.get(), 0);

    // 3. Flickering phase restoration: Only the target pane receives notifications once more; no notifications are sent to the Root node.
    let restore_blink_covered = root.update(visual, |root, cx| {
        root.notify_terminal_pane_views_blink(true, cx)
    });
    visual.run_until_parked();
    assert!(restore_blink_covered);
    assert_eq!(pane_notifications.get(), 2);
    assert_eq!(root_notifications.get(), 0);

    // 4. Visual notification activation: Only the target pane receives notifications once; the Root does not receive any notifications.
    let bell_on = root.update(visual, |root, cx| {
        root.notify_terminal_pane_view_visual_bell(&session_id, true, cx)
    });
    visual.run_until_parked();
    assert!(bell_on);
    assert_eq!(pane_notifications.get(), 3);
    assert_eq!(root_notifications.get(), 0);

    // 5. Repeated activation of the same visual notification: Short-circuit operation, with no redundant notifications required.
    let duplicate_bell = root.update(visual, |root, cx| {
        root.notify_terminal_pane_view_visual_bell(&session_id, true, cx)
    });
    visual.run_until_parked();
    assert!(duplicate_bell);
    assert_eq!(pane_notifications.get(), 3);
    assert_eq!(root_notifications.get(), 0);

    // 6. Visual notification has ended: Only the target panel will receive one more notification; the Root panel will receive no notifications at all.
    let bell_off = root.update(visual, |root, cx| {
        root.notify_terminal_pane_view_visual_bell(&session_id, false, cx)
    });
    visual.run_until_parked();
    assert!(bell_off);
    assert_eq!(pane_notifications.get(), 4);
    assert_eq!(root_notifications.get(), 0);

    // 7. If the session is not mounted, a false return value will be given, and no notification will be generated.
    let unmounted_bell = root.update(visual, |root, cx| {
        root.notify_terminal_pane_view_visual_bell(&unmounted_session_id, true, cx)
    });
    visual.run_until_parked();
    assert!(!unmounted_bell);
    assert_eq!(pane_notifications.get(), 4);
    assert_eq!(root_notifications.get(), 0);
}
