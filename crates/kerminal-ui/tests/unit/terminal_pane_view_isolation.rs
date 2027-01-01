//! 独立 `TerminalPaneView` 重绘半径隔离回归测试。
//!
//! 验证 500ms 光标闪烁与视觉响铃仅通知目标窗格实体，不触发 `RootView` 整树重绘；
//! 同时验证重复相位或未挂载会话短路且不产生冗余通知。
//!
//! @author kongweiguang

use std::{cell::Cell, rc::Rc};

use gpui_kit::{AppContext as _, TestAppContext};
use kerminal_domain::identity::{PaneId, SessionId};

use super::external_auth::tests::host_file_workspace_fixture;
use crate::{features::terminal_tools::TerminalToolsView, terminal_canvas::TerminalPaneView};

/// 闪烁相位切换与视觉响铃只递增目标 `TerminalPaneView` 的观察计数，`RootView` 保持零重绘。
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

    // 1. 闪烁相位变更：仅目标 pane 收到 1 次通知，Root 零通知。
    let blink_covered = root.update(visual, |root, cx| {
        root.notify_terminal_pane_views_blink(false, cx)
    });
    visual.run_until_parked();
    assert!(blink_covered);
    assert_eq!(pane_notifications.get(), 1);
    assert_eq!(root_notifications.get(), 0);

    // 2. 重复相同闪烁相位：短路返回 true，零冗余通知。
    let duplicate_blink_covered = root.update(visual, |root, cx| {
        root.notify_terminal_pane_views_blink(false, cx)
    });
    visual.run_until_parked();
    assert!(duplicate_blink_covered);
    assert_eq!(pane_notifications.get(), 1);
    assert_eq!(root_notifications.get(), 0);

    // 3. 闪烁相位恢复：仅目标 pane 再收 1 次通知，Root 零通知。
    let restore_blink_covered = root.update(visual, |root, cx| {
        root.notify_terminal_pane_views_blink(true, cx)
    });
    visual.run_until_parked();
    assert!(restore_blink_covered);
    assert_eq!(pane_notifications.get(), 2);
    assert_eq!(root_notifications.get(), 0);

    // 4. 视觉响铃激活：仅目标 pane 收到 1 次通知，Root 零通知。
    let bell_on = root.update(visual, |root, cx| {
        root.notify_terminal_pane_view_visual_bell(&session_id, true, cx)
    });
    visual.run_until_parked();
    assert!(bell_on);
    assert_eq!(pane_notifications.get(), 3);
    assert_eq!(root_notifications.get(), 0);

    // 5. 重复激活同一视觉响铃：短路，零冗余通知。
    let duplicate_bell = root.update(visual, |root, cx| {
        root.notify_terminal_pane_view_visual_bell(&session_id, true, cx)
    });
    visual.run_until_parked();
    assert!(duplicate_bell);
    assert_eq!(pane_notifications.get(), 3);
    assert_eq!(root_notifications.get(), 0);

    // 6. 视觉响铃结束：仅目标 pane 再收 1 次通知，Root 零通知。
    let bell_off = root.update(visual, |root, cx| {
        root.notify_terminal_pane_view_visual_bell(&session_id, false, cx)
    });
    visual.run_until_parked();
    assert!(bell_off);
    assert_eq!(pane_notifications.get(), 4);
    assert_eq!(root_notifications.get(), 0);

    // 7. 未挂载会话的响铃返回 false，不产生通知。
    let unmounted_bell = root.update(visual, |root, cx| {
        root.notify_terminal_pane_view_visual_bell(&unmounted_session_id, true, cx)
    });
    visual.run_until_parked();
    assert!(!unmounted_bell);
    assert_eq!(pane_notifications.get(), 4);
    assert_eq!(root_notifications.get(), 0);
}
