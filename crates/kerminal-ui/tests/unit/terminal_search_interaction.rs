//! 终端搜索浮层的防抖、IME、关闭和挂起生命周期回归。
//!
//! @author kongweiguang

use super::{TerminalSearchEvent, TerminalSearchToolbar, next_search_match_index};
use gpui_kit as gpui;
use gpui_kit::{
    AppContext as _, Context, Entity, EntityInputHandler, IntoElement, Render, Subscription,
    TestAppContext, VisualTestContext, Window, div, prelude::*,
};
use kerminal_domain::identity::SessionId;
use kerminal_terminal::snapshot::{
    TerminalPoint, TerminalSearchMatch, TerminalSearchRequest, TerminalSearchResult,
};
use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

struct SearchInteractionHarness {
    toolbar: Entity<TerminalSearchToolbar>,
    events: Rc<RefCell<Vec<TerminalSearchEvent>>>,
    _subscription: Subscription,
}

impl Render for SearchInteractionHarness {
    /// 测试保留生产 toolbar entity 和输入焦点，只把异步服务替换成可观察的事件订阅。
    ///
    /// @author kongweiguang
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.toolbar.clone())
    }
}

/// 初始化真实 GPUI 输入控件，并记录它发给 Root 的搜索生命周期事件。
///
/// @author kongweiguang
fn fixture(cx: &mut TestAppContext) -> (Entity<SearchInteractionHarness>, &mut VisualTestContext) {
    cx.update(|app| {
        gpui::init(app);
        app.set_reduce_motion(true);
    });
    let slot = Rc::new(RefCell::new(None));
    let returned = slot.clone();
    let (_, visual) = cx.add_window_view(move |window, cx| {
        let session_id = SessionId::new();
        let toolbar = cx.new(|cx| TerminalSearchToolbar::new(Some(session_id), window, cx));
        let events = Rc::new(RefCell::new(Vec::new()));
        let recorded_events = events.clone();
        let subscription = cx.subscribe(&toolbar, move |_, _, event, _| {
            recorded_events.borrow_mut().push(event.clone());
        });
        let harness = cx.new(|_| SearchInteractionHarness {
            toolbar,
            events,
            _subscription: subscription,
        });
        *returned.borrow_mut() = Some(harness.clone());
        gpui::base::Root::new(harness, window, cx)
    });
    let harness = slot.borrow_mut().take().expect("toolbar harness mounted");
    draw(visual);
    (harness, visual)
}

/// 驱动窗口两帧以完成焦点节点和输入处理器注册，避免测试绕过真实 GPUI 输入路径。
///
/// @author kongweiguang
fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, app| window.draw(app).clear(app));
    cx.update(|window, app| window.draw(app).clear(app));
}

/// 从测试宿主取回稳定的 toolbar entity，后续替换文本仍使用生产 InputState。
///
/// @author kongweiguang
fn toolbar_entity(
    harness: &Entity<SearchInteractionHarness>,
    cx: &mut VisualTestContext,
) -> Entity<TerminalSearchToolbar> {
    cx.update(|_, app| harness.read_with(app, |harness, _| harness.toolbar.clone()))
}

/// 聚焦工具条并写入新查询；replace_all 会触发 InputEvent::Change 和生产防抖路径。
///
/// @author kongweiguang
fn replace_query(toolbar: &Entity<TerminalSearchToolbar>, query: &str, cx: &mut VisualTestContext) {
    cx.update(|window, app| {
        toolbar.update(app, |toolbar, cx| {
            toolbar.query.update(cx, |input, cx| {
                input.replace_all(query.to_owned(), window, cx);
            });
        });
    });
    cx.run_until_parked();
}

/// 读取 Root 边界收到的搜索请求，测试只断言请求意图和代次而不伪造服务结果。
///
/// @author kongweiguang
fn search_events(
    harness: &Entity<SearchInteractionHarness>,
    cx: &mut VisualTestContext,
) -> Vec<(u64, TerminalSearchRequest, bool)> {
    cx.update(|_, app| {
        harness.read_with(app, |harness, _| {
            harness
                .events
                .borrow()
                .iter()
                .filter_map(|event| match event {
                    TerminalSearchEvent::Search {
                        request_id,
                        request,
                        navigate,
                        ..
                    } => Some((*request_id, request.clone(), *navigate)),
                    _ => None,
                })
                .collect()
        })
    })
}

/// 仅推进 GPUI 虚拟时钟并排空当前可运行任务，准确验证 debounce 边界而不等待真实时间。
///
/// @author kongweiguang
fn advance(cx: &mut VisualTestContext, duration: Duration) {
    cx.executor().advance_clock(duration);
    cx.run_until_parked();
}

/// 提供最小非空结果，用来证明 suspended 状态会拒绝已经在途的旧 request 回投。
///
/// @author kongweiguang
fn one_match_result() -> TerminalSearchResult {
    TerminalSearchResult {
        matches: Arc::from([TerminalSearchMatch {
            range: TerminalPoint { line: 1, column: 0 }..TerminalPoint { line: 1, column: 4 },
        }]),
        selected_match: Some(0),
        truncated: false,
        projection: None,
    }
}

/// 快速编辑只提交最后的预览；防抖等待和预览扫描期间 Enter 均立即产生定位请求。
///
/// @author kongweiguang
#[gpui::test]
fn rapid_edits_preview_latest_query_and_enter_flushes_pending_or_preview(cx: &mut TestAppContext) {
    let (harness, cx) = fixture(cx);
    let toolbar = toolbar_entity(&harness, cx);
    cx.update(|window, app| toolbar.update(app, |toolbar, cx| toolbar.focus(window, cx)));
    replace_query(&toolbar, "stale", cx);
    replace_query(&toolbar, "latest", cx);

    advance(cx, Duration::from_millis(199));
    assert!(search_events(&harness, cx).is_empty());
    advance(cx, Duration::from_millis(1));
    let searches = search_events(&harness, cx);
    assert_eq!(searches.len(), 1);
    assert_eq!(searches[0].1.query, "latest");
    assert!(!searches[0].2, "debounced input must preserve the viewport");
    cx.update(|_, app| {
        toolbar.read_with(app, |toolbar, _| {
            assert_eq!(toolbar.selected_match, None);
            assert_eq!(toolbar.matches.len(), 0);
        });
    });

    replace_query(&toolbar, "enter-before-debounce", cx);
    cx.simulate_keystrokes("enter");
    let searches = search_events(&harness, cx);
    assert_eq!(searches.len(), 2);
    assert_eq!(searches[1].1.query, "enter-before-debounce");
    assert!(
        searches[1].2,
        "Enter must reveal the first match immediately"
    );
    advance(cx, Duration::from_millis(200));
    assert_eq!(search_events(&harness, cx).len(), 2);

    replace_query(&toolbar, "preview-in-flight", cx);
    advance(cx, Duration::from_millis(200));
    assert_eq!(search_events(&harness, cx).len(), 3);
    assert!(!search_events(&harness, cx)[2].2);
    cx.simulate_keystrokes("enter");
    let searches = search_events(&harness, cx);
    assert_eq!(searches.len(), 4);
    assert_eq!(searches[3].1.query, "preview-in-flight");
    assert!(
        searches[3].2,
        "Enter replaces a preview still scanning in the background"
    );
}

/// 真实 InputState marked range 验证 Esc 交给输入法、Enter 只确认组合，提交后才启动预览。
///
/// @author kongweiguang
#[gpui::test]
fn ime_composition_delays_search_and_escape_does_not_dismiss(cx: &mut TestAppContext) {
    let (harness, cx) = fixture(cx);
    let toolbar = toolbar_entity(&harness, cx);
    cx.update(|window, app| toolbar.update(app, |toolbar, cx| toolbar.focus(window, cx)));
    cx.update(|window, app| {
        toolbar.update(app, |toolbar, cx| {
            toolbar.query.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "组合查询", None, window, cx);
                assert!(input.marked_text_range(window, cx).is_some());
            });
        });
    });
    cx.run_until_parked();
    advance(cx, Duration::from_millis(500));
    assert!(search_events(&harness, cx).is_empty());

    // Esc 应在组合仍有效时先交给输入法；InputState 会取消标记，但不能关闭搜索浮层。
    cx.simulate_keystrokes("escape");
    assert!(search_events(&harness, cx).is_empty());
    cx.update(|_, app| {
        harness.read_with(app, |harness, _| {
            assert!(
                !harness
                    .events
                    .borrow()
                    .iter()
                    .any(|event| matches!(event, TerminalSearchEvent::Close { .. }))
            );
        });
        toolbar.read_with(app, |toolbar, _| assert!(toolbar.is_open));
    });

    // 重新开始一次真实 marked transaction，Enter 确认候选不得触发搜索导航。
    cx.update(|window, app| {
        toolbar.update(app, |toolbar, cx| {
            toolbar.query.update(cx, |input, cx| {
                input.set_value("", window, cx);
                input.replace_and_mark_text_in_range(None, "组合查询", None, window, cx);
                assert!(input.marked_text_range(window, cx).is_some());
            });
        });
    });
    cx.run_until_parked();
    cx.simulate_event(gpui::KeyDownEvent {
        keystroke: gpui::Keystroke::parse("enter").unwrap(),
        is_held: false,
        prefer_character_input: false,
    });
    cx.run_until_parked();
    assert!(
        search_events(&harness, cx).is_empty(),
        "IME confirmation Enter must not navigate or submit a search"
    );
    cx.update(|window, app| {
        toolbar.update(app, |toolbar, cx| {
            toolbar
                .query
                .update(cx, |input, cx| input.unmark_text(window, cx));
        });
    });
    cx.run_until_parked();
    // unmark_text 移除标记后立即通知观察者，从结束组合的当拍开始计算完整 200ms 防抖间隔。
    advance(cx, Duration::from_millis(199));
    assert!(search_events(&harness, cx).is_empty());
    advance(cx, Duration::from_millis(1));
    let searches = search_events(&harness, cx);
    let state = cx.update(|_, app| toolbar.update(app, |toolbar, cx| {
        let composing = toolbar.query_is_composing(cx);
        format!("open={} suspended={} query={:?} composing={} rev={} submitted={:?} generation={} task={}",
            toolbar.is_open, toolbar.suspended, toolbar.query.read(cx).value(), composing,
            toolbar.query_revision, toolbar.submitted_query_revision,
            toolbar.debounce_generation, toolbar.debounce_task.is_some())
    }));
    assert_eq!(searches.len(), 1, "{state}");
    assert_eq!(searches[0].1.query, "组合查询");
    assert!(!searches[0].2);
    cx.update(|_, app| {
        toolbar.update(app, |toolbar, cx| {
            toolbar.query.update(cx, |_, cx| cx.notify());
        })
    });
    cx.run_until_parked();
    advance(cx, Duration::from_millis(200));
    assert_eq!(
        search_events(&harness, cx).len(),
        1,
        "post-commit repaint must not resubmit"
    );
}

/// × 关闭不受 IME 标记限制，并撤销组合期间已启动的预览任务。
///
/// @author kongweiguang
#[gpui::test]
fn explicit_close_dismisses_ime_composition_and_cancels_pending_preview(cx: &mut TestAppContext) {
    let (harness, cx) = fixture(cx);
    let toolbar = toolbar_entity(&harness, cx);
    cx.update(|window, app| toolbar.update(app, |toolbar, cx| toolbar.focus(window, cx)));
    cx.update(|window, app| {
        toolbar.update(app, |toolbar, cx| {
            toolbar.query.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "组合查询", None, window, cx);
                assert!(input.marked_text_range(window, cx).is_some());
            });
        });
    });
    cx.run_until_parked();

    cx.update(|window, app| {
        toolbar.update(app, |toolbar, cx| {
            toolbar.close(false, window, cx);
            assert!(!toolbar.is_open);
            assert!(!toolbar.query_is_composing(cx));
            assert_eq!(toolbar.query.read(cx).value(), "组合查询");
        });
    });
    cx.update(|_, app| {
        harness.read_with(app, |harness, _| {
            assert_eq!(
                harness
                    .events
                    .borrow()
                    .iter()
                    .filter(|event| matches!(event, TerminalSearchEvent::Close { .. }))
                    .count(),
                1
            );
        });
    });
    advance(cx, Duration::from_millis(500));
    assert!(search_events(&harness, cx).is_empty());
}

/// 关闭保留 pane 查询与选项并取消 timer；挂起可重复调用，迟到结果不能恢复高亮。
///
/// @author kongweiguang
#[gpui::test]
fn close_reopen_and_suspend_keep_state_and_reject_late_results(cx: &mut TestAppContext) {
    let (harness, cx) = fixture(cx);
    let toolbar = toolbar_entity(&harness, cx);
    cx.update(|window, app| toolbar.update(app, |toolbar, cx| toolbar.focus(window, cx)));
    replace_query(&toolbar, "retained query", cx);
    cx.update(|_, app| {
        toolbar.update(app, |toolbar, _| {
            toolbar.case_sensitive = true;
            toolbar.regex = true;
        });
    });
    cx.simulate_keystrokes("escape");
    cx.update(|_, app| {
        toolbar.read_with(app, |toolbar, _| {
            assert!(!toolbar.is_open);
            assert_eq!(toolbar.query.read(app).value(), "retained query");
            assert!(toolbar.case_sensitive && toolbar.regex);
        });
    });
    advance(cx, Duration::from_millis(200));
    assert!(search_events(&harness, cx).is_empty());

    cx.update(|window, app| toolbar.update(app, |toolbar, cx| toolbar.focus(window, cx)));
    advance(cx, Duration::from_millis(200));
    let searches = search_events(&harness, cx);
    assert_eq!(searches.len(), 1);
    assert_eq!(searches[0].1.query, "retained query");
    let old_request_id = searches[0].0;
    let session_id = cx
        .update(|_, app| toolbar.read_with(app, |toolbar, _| toolbar.session_id.clone().unwrap()));

    cx.update(|_, app| {
        toolbar.update(app, |toolbar, cx| {
            assert!(toolbar.suspend_pending(cx));
            assert!(!toolbar.suspend_pending(cx));
            toolbar.set_result(
                &session_id,
                old_request_id,
                one_match_result(),
                Some(false),
                cx,
            );
            assert!(toolbar.matches.is_empty());
            assert_eq!(toolbar.query.read(cx).value(), "retained query");
            assert!(toolbar.case_sensitive && toolbar.regex);
            assert!(toolbar.is_open);
            assert!(toolbar.suspended);
        });
    });

    cx.update(|_, app| {
        toolbar.update(app, |toolbar, cx| {
            assert!(toolbar.resume_pending(cx));
            assert!(!toolbar.resume_pending(cx));
        });
    });
    advance(cx, Duration::from_millis(200));
    let searches = search_events(&harness, cx);
    assert_eq!(searches.len(), 2);
    assert_eq!(searches[1].1.query, "retained query");
    assert!(!searches[1].2);
}

/// 非法正则服务错误保留查询供修改重试，导航索引在两端环绕且不依赖方向重排结果。
///
/// @author kongweiguang
#[gpui::test]
fn failed_query_feedback_preserves_query_and_navigation_wraps(cx: &mut TestAppContext) {
    let (harness, cx) = fixture(cx);
    let toolbar = toolbar_entity(&harness, cx);
    cx.update(|window, app| toolbar.update(app, |toolbar, cx| toolbar.focus(window, cx)));
    replace_query(&toolbar, "[invalid", cx);
    let (session_id, request_id) = cx.update(|_, app| {
        toolbar.read_with(app, |toolbar, _| {
            (toolbar.session_id.clone().unwrap(), toolbar.request_id)
        })
    });
    cx.update(|_, app| {
        toolbar.update(app, |toolbar, cx| {
            toolbar.set_error(&session_id, request_id, "正则表达式无效", cx);
            assert_eq!(toolbar.error.as_deref(), Some("正则表达式无效"));
            assert_eq!(toolbar.query.read(cx).value(), "[invalid");
        });
    });
    assert_eq!(next_search_match_index(Some(0), 3, true), Some(2));
    assert_eq!(next_search_match_index(Some(2), 3, false), Some(0));
    assert!(search_events(&harness, cx).is_empty());
}

/// 忙态、无结果和命中计数交替时复用同一状态槽，导航按钮不得在指针下方横向跳动。
/// 同时覆盖单行和窄面板换行布局，确保查询状态不改变控件几何。
///
/// @author kongweiguang
#[gpui::test]
fn search_status_changes_do_not_move_navigation_buttons(cx: &mut TestAppContext) {
    let (harness, cx) = fixture(cx);
    let toolbar = toolbar_entity(&harness, cx);
    replace_query(&toolbar, "needle", cx);

    for width in [440., 320.] {
        cx.update(|_, app| {
            toolbar.update(app, |toolbar, cx| {
                toolbar.set_overlay_metrics(gpui::px(width), 0, cx);
                toolbar.busy = true;
                toolbar.matches = Arc::from([]);
                toolbar.selected_match = None;
                cx.notify();
            });
        });
        draw(cx);
        let busy = cx
            .debug_bounds("terminal-search-next")
            .expect("next button");
        let count = cx
            .debug_bounds("terminal-search-count")
            .expect("status slot");

        cx.update(|_, app| {
            toolbar.update(app, |toolbar, cx| {
                toolbar.busy = false;
                toolbar.submitted_query_revision = Some(toolbar.query_revision);
                cx.notify();
            });
        });
        draw(cx);
        assert_eq!(cx.debug_bounds("terminal-search-next"), Some(busy));
        assert_eq!(cx.debug_bounds("terminal-search-count"), Some(count));

        cx.update(|_, app| {
            toolbar.update(app, |toolbar, cx| {
                let result = one_match_result();
                toolbar.matches = result.matches;
                toolbar.selected_match = result.selected_match;
                cx.notify();
            });
        });
        draw(cx);
        assert_eq!(cx.debug_bounds("terminal-search-next"), Some(busy));
        assert_eq!(cx.debug_bounds("terminal-search-count"), Some(count));
    }
}

/// 置底只是当前命中的避让回退，下次显式导航重新使用顶部边距并能无焦点变化地恢复锚点。
///
/// @author kongweiguang
#[gpui::test]
fn bottom_overlay_retries_top_margin_for_next_navigation(cx: &mut TestAppContext) {
    let (harness, cx) = fixture(cx);
    let toolbar = toolbar_entity(&harness, cx);
    cx.update(|window, app| toolbar.update(app, |toolbar, cx| toolbar.focus(window, cx)));
    replace_query(&toolbar, "match", cx);
    cx.update(|window, app| {
        toolbar.update(app, |toolbar, cx| {
            toolbar.set_overlay_metrics(gpui::px(440.), 3, cx);
            toolbar.submit(false, true, cx);
            let session = toolbar.session_id.clone().unwrap();
            toolbar.set_result(
                &session,
                toolbar.request_id,
                one_match_result(),
                Some(false),
                cx,
            );
            assert_eq!(
                toolbar.overlay_placement,
                super::SearchOverlayPlacement::BottomRight
            );
            toolbar.move_match(false, cx);
            toolbar.set_result(
                &session,
                toolbar.request_id,
                one_match_result(),
                Some(true),
                cx,
            );
            assert_eq!(
                toolbar.overlay_placement,
                super::SearchOverlayPlacement::TopRight
            );
            assert!(toolbar.query_focus_handle(cx).is_focused(window));
        });
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        harness.read_with(app, |harness, _| {
            assert!(harness.events.borrow().iter().any(|event| matches!(
                event,
                TerminalSearchEvent::SelectMatch {
                    safe_top_rows: 3,
                    ..
                }
            )));
        });
    });
}

/// 在真实窗口按键分发栈内按 Enter 不应因重入 window_handle.update 失败而被静默吞掉。
///
/// @author kongweiguang
#[gpui::test]
fn press_enter_submits_and_navigates_without_window_handle_reentrancy_failure(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = fixture(cx);
    let toolbar = toolbar_entity(&harness, cx);
    cx.update(|window, app| toolbar.update(app, |toolbar, cx| toolbar.focus(window, cx)));
    draw(cx);
    cx.simulate_input("match");
    draw(cx);
    cx.simulate_keystrokes("enter");
    draw(cx);

    let submissions = search_events(&harness, cx);
    assert!(
        submissions
            .iter()
            .any(|(_, request, navigate)| request.query == "match" && *navigate),
        "pressing Enter in focused search input must emit a navigating Search event, got {submissions:?}"
    );
}

/// 焦点位于搜索栏选项按钮时，capture_key_down 不应吞掉 Enter 导致按钮无法键盘激活。
///
/// @author kongweiguang
#[gpui::test]
fn enter_on_focused_toolbar_button_toggles_option_instead_of_being_swallowed(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = fixture(cx);
    let toolbar = toolbar_entity(&harness, cx);
    cx.update(|window, app| toolbar.update(app, |toolbar, cx| toolbar.focus(window, cx)));
    draw(cx);
    // 从输入框推进焦点到第一个按钮（区分大小写 Aa）。
    cx.update(|window, app| window.focus_next(app));
    draw(cx);
    let query_still_focused = cx.update(|window, app| {
        toolbar.read_with(app, |toolbar, cx| {
            toolbar.query_focus_handle(cx).is_focused(window)
        })
    });
    assert!(
        !query_still_focused,
        "focus_next should move focus to toolbar button"
    );

    let before = cx.update(|_, app| toolbar.read_with(app, |toolbar, _| toolbar.case_sensitive));
    let enter = gpui::Keystroke::parse("enter").unwrap();
    cx.simulate_event(gpui::KeyDownEvent {
        keystroke: enter.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    cx.simulate_event(gpui::KeyUpEvent { keystroke: enter });
    draw(cx);
    let after = cx.update(|_, app| toolbar.read_with(app, |toolbar, _| toolbar.case_sensitive));
    assert_ne!(
        before, after,
        "pressing Enter on focused Aa button must toggle case_sensitive"
    );
}

/// 点击 Input 内边距区域必须把焦点转交底层文本状态，避免亮绿框却没有光标、无法输入。
///
/// @author kongweiguang
#[gpui::test]
fn clicking_search_input_padding_focuses_text_state(cx: &mut TestAppContext) {
    let (harness, cx) = fixture(cx);
    let toolbar = toolbar_entity(&harness, cx);
    cx.update(|window, app| toolbar.update(app, |toolbar, cx| toolbar.focus(window, cx)));
    draw(cx);
    let input_bounds = cx
        .debug_bounds("terminal-search-query-input")
        .expect("search input bounds");
    // 先把焦点清离搜索框。
    cx.update(|window, app| window.blur(app));
    draw(cx);

    // 点击输入框最左侧 2px 内边距（处于 BaseInput 边框内、TextElement 文本区外）。
    let padding_click = gpui::point(
        input_bounds.origin.x + gpui::px(2.),
        input_bounds.origin.y + input_bounds.size.height / 2.0,
    );
    cx.simulate_mouse_down(
        padding_click,
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    cx.simulate_mouse_up(
        padding_click,
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    draw(cx);

    let focused = cx.update(|window, app| {
        toolbar.read_with(app, |toolbar, cx| {
            toolbar.query_focus_handle(cx).is_focused(window)
        })
    });
    assert!(
        focused,
        "clicking inside Input padding must focus InputState instead of stranding focus on frame"
    );
}

/// 鼠标点击 Aa/.* 按钮或计数空白区不得把焦点抢离查询输入框，且 F3/Shift+F3/Alt+C/Alt+R 快捷键保持流畅可用。
///
/// @author kongweiguang
#[gpui::test]
fn mouse_option_clicks_count_click_and_keyboard_shortcuts_preserve_input_focus(
    cx: &mut TestAppContext,
) {
    let (harness, cx) = fixture(cx);
    let toolbar = toolbar_entity(&harness, cx);
    cx.update(|window, app| toolbar.update(app, |toolbar, cx| toolbar.focus(window, cx)));
    draw(cx);
    cx.simulate_input("match");
    draw(cx);

    // 1. 鼠标点击 Aa 按钮：切换区分大小写，同时焦点仍留在查询输入框内。
    let case_bounds = cx
        .debug_bounds("terminal-search-case")
        .expect("case toggle button bounds");
    let case_center = gpui::point(
        case_bounds.origin.x + case_bounds.size.width / 2.0,
        case_bounds.origin.y + case_bounds.size.height / 2.0,
    );
    cx.simulate_mouse_down(
        case_center,
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    cx.simulate_mouse_up(
        case_center,
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    draw(cx);
    let (case_sensitive, query_focused) = cx.update(|window, app| {
        toolbar.read_with(app, |toolbar, cx| {
            (
                toolbar.case_sensitive,
                toolbar.query_focus_handle(cx).is_focused(window),
            )
        })
    });
    assert!(case_sensitive, "clicking Aa must toggle case_sensitive");
    assert!(
        query_focused,
        "clicking Aa with mouse must keep focus in the search query input"
    );

    // 2. 点击计数槽空白区不会把焦点留在不可输入的 card 容器上，而是回到查询输入框。
    cx.update(|window, app| window.blur(app));
    draw(cx);
    let count_bounds = cx
        .debug_bounds("terminal-search-count")
        .expect("count slot bounds");
    let count_center = gpui::point(
        count_bounds.origin.x + count_bounds.size.width / 2.0,
        count_bounds.origin.y + count_bounds.size.height / 2.0,
    );
    cx.simulate_mouse_down(
        count_center,
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    cx.simulate_mouse_up(
        count_center,
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    draw(cx);
    let focused_after_count_click = cx.update(|window, app| {
        toolbar.read_with(app, |toolbar, cx| {
            toolbar.query_focus_handle(cx).is_focused(window)
        })
    });
    assert!(
        focused_after_count_click,
        "clicking count slot on search card must focus query input instead of dead card focus"
    );

    // 3. 平台选项快捷键（Windows/Linux: Alt+C / Alt+R；macOS: Cmd+Alt+C / Cmd+Alt+R）与 F3/Shift+F3。
    let (case_keystroke, regex_keystroke) = if cfg!(target_os = "macos") {
        ("cmd-alt-c", "cmd-alt-r")
    } else {
        ("alt-c", "alt-r")
    };
    cx.simulate_event(gpui::KeyDownEvent {
        keystroke: gpui::Keystroke::parse(case_keystroke).unwrap(),
        is_held: false,
        prefer_character_input: false,
    });
    cx.simulate_event(gpui::KeyDownEvent {
        keystroke: gpui::Keystroke::parse(regex_keystroke).unwrap(),
        is_held: false,
        prefer_character_input: false,
    });
    draw(cx);
    let (case_after_alt, regex_after_alt) = cx.update(|_, app| {
        toolbar.read_with(app, |toolbar, _| (toolbar.case_sensitive, toolbar.regex))
    });
    assert!(
        !case_after_alt,
        "case shortcut must toggle case_sensitive back off"
    );
    assert!(regex_after_alt, "regex shortcut must toggle regex on");

    cx.simulate_event(gpui::KeyDownEvent {
        keystroke: gpui::Keystroke::parse("shift-f3").unwrap(),
        is_held: false,
        prefer_character_input: false,
    });
    draw(cx);
    let submissions = search_events(&harness, cx);
    assert!(
        submissions
            .iter()
            .any(|(_, req, navigate)| req.query == "match" && req.backwards && *navigate),
        "Shift+F3 must emit backwards navigating Search event, got {submissions:?}"
    );

    // 4. 清空查询后置底状态回到 TopRight 默认锚点。
    cx.update(|_, app| {
        toolbar.update(app, |toolbar, cx| {
            toolbar.overlay_placement = super::SearchOverlayPlacement::BottomRight;
            cx.notify();
        });
    });
    replace_query(&toolbar, "", cx);
    let placement =
        cx.update(|_, app| toolbar.read_with(app, |toolbar, _| toolbar.overlay_placement));
    assert_eq!(
        placement,
        super::SearchOverlayPlacement::TopRight,
        "clearing query must reset BottomRight fallback back to TopRight"
    );
}

/// 焦点不在搜索栏时点击 Aa 应收回查询输入框焦点，避免用户接着敲 Enter 或字母误输入到终端；
/// 点击内联清空按钮应清空查询、重置置底并保活输入框焦点；unmark_text 移除预编辑标记时须立刻通知观察者。
///
/// @author kongweiguang
#[gpui::test]
fn unfocused_option_click_inline_clear_and_unmark_notify_close_the_loop(cx: &mut TestAppContext) {
    let (harness, cx) = fixture(cx);
    let toolbar = toolbar_entity(&harness, cx);
    cx.update(|window, app| toolbar.update(app, |toolbar, cx| toolbar.focus(window, cx)));
    draw(cx);
    cx.simulate_input("match");
    draw(cx);

    // 1. 先失焦搜索栏（模拟用户点回终端），再鼠标点击 Aa：应切换选项且把焦点收回到查询输入框。
    cx.update(|window, app| window.blur(app));
    draw(cx);
    let case_bounds = cx
        .debug_bounds("terminal-search-case")
        .expect("case toggle button bounds");
    let case_center = gpui::point(
        case_bounds.origin.x + case_bounds.size.width / 2.0,
        case_bounds.origin.y + case_bounds.size.height / 2.0,
    );
    cx.simulate_mouse_down(
        case_center,
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    cx.simulate_mouse_up(
        case_center,
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    draw(cx);
    let (case_sensitive, query_focused) = cx.update(|window, app| {
        toolbar.read_with(app, |toolbar, cx| {
            (
                toolbar.case_sensitive,
                toolbar.query_focus_handle(cx).is_focused(window),
            )
        })
    });
    assert!(
        case_sensitive,
        "clicking Aa while unfocused must toggle case_sensitive"
    );
    assert!(
        query_focused,
        "clicking Aa while unfocused must reclaim focus into query input"
    );

    // 2. 点击输入框右侧内联清空按钮：清空查询、重置 BottomRight 并保持输入框焦点。
    cx.update(|_, app| {
        toolbar.update(app, |toolbar, cx| {
            toolbar.overlay_placement = super::SearchOverlayPlacement::BottomRight;
            cx.notify();
        });
    });
    draw(cx);
    let input_bounds = cx
        .debug_bounds("terminal-search-query-input")
        .expect("search input bounds");
    let clear_point = gpui::point(
        input_bounds.origin.x + input_bounds.size.width - gpui::px(18.),
        input_bounds.origin.y + input_bounds.size.height / 2.0,
    );
    cx.simulate_mouse_down(
        clear_point,
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    cx.simulate_mouse_up(
        clear_point,
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    draw(cx);
    let (value_after_clear, placement_after_clear, focused_after_clear) =
        cx.update(|window, app| {
            toolbar.read_with(app, |toolbar, cx| {
                (
                    toolbar.query.read(cx).value().to_string(),
                    toolbar.overlay_placement,
                    toolbar.query_focus_handle(cx).is_focused(window),
                )
            })
        });
    assert!(
        value_after_clear.is_empty(),
        "clicking inline clear button must empty query, got {value_after_clear:?}"
    );
    assert_eq!(
        placement_after_clear,
        super::SearchOverlayPlacement::TopRight,
        "inline clear must reset BottomRight placement back to TopRight"
    );
    assert!(
        focused_after_clear,
        "inline clear must keep focus in query input"
    );

    // 3. unmark_text 清除预编辑标记后须立刻通知观察者，不残留陈旧 observed_composition。
    cx.update(|window, app| {
        toolbar.update(app, |toolbar, cx| {
            toolbar.query.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "nihao", None, window, cx);
            });
        });
    });
    cx.run_until_parked();
    let composing_before = cx.update(|_, app| {
        toolbar.read_with(app, |toolbar, cx| {
            (
                toolbar.observed_composition,
                toolbar.query.read(cx).is_composing(),
            )
        })
    });
    assert_eq!(composing_before, (true, true));

    cx.update(|window, app| {
        toolbar.update(app, |toolbar, cx| {
            toolbar.query.update(cx, |input, cx| {
                input.unmark_text(window, cx);
            });
        });
    });
    cx.run_until_parked();
    let composing_after = cx.update(|_, app| {
        toolbar.read_with(app, |toolbar, cx| {
            (
                toolbar.observed_composition,
                toolbar.query.read(cx).is_composing(),
            )
        })
    });
    assert_eq!(
        composing_after,
        (false, false),
        "unmark_text must notify observers so toolbar immediately leaves composing state"
    );
}
