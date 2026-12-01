//! tmux 窄栏只在接入条件受限时显示简短、面向用户的提示。
//!
//! @author kongweiguang

use super::super::actions::resolve_tmux_create_working_directory;
use super::tmux_attach_guidance;
use super::{
    SectionPhase,
    tmux::{
        TmuxHeaderTone, TmuxPanelPresentation, default_tmux_session_name, sort_tmux_panel_sessions,
        tmux_data_entrance_applies, tmux_header_status, tmux_header_tone, tmux_pane_summary,
        tmux_panel_dialog_needs_recheck, tmux_panel_session_matches_current,
        tmux_quickref_can_direct_send, tmux_quickref_copy_text, tmux_ssh_host_display_label,
        tmux_tool_rail_feedback_visible, tmux_tool_rail_header_version,
        tmux_tool_rail_quickref_toggle, tmux_tool_rail_session_status,
    },
};
use kerminal_application::operations::TmuxCapability;
use kerminal_domain::operations::{TmuxPane, TmuxSession};

/// 用生产按钮检查全宽命中与独立子操作，避免仅测试布尔状态而漏掉实际 hitbox。
///
/// @author kongweiguang
#[gpui_kit::test]
fn quickref_toggle_accepts_the_entire_row_and_keyboard_without_swallowing_children(
    app: &mut gpui_kit::TestAppContext,
) {
    use std::{cell::RefCell, rc::Rc};

    use gpui_kit::{
        AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, KeyDownEvent,
        KeyUpEvent, Keystroke, MouseButton, Render, Window, component::button::Button, div, point,
        prelude::*, px,
    };

    struct Harness {
        expanded: bool,
        copied: usize,
        header_focus: FocusHandle,
    }

    impl Render for Harness {
        /// 保留真实速查标题按钮，子按钮作为独立区域验证事件不会误触折叠。
        ///
        /// @author kongweiguang
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = crate::theme::ThemeTokens::current(window, cx);
            let header = tmux_tool_rail_quickref_toggle(
                self.expanded,
                theme,
                cx.listener(|view, _, _, cx| {
                    view.expanded = !view.expanded;
                    cx.notify();
                }),
            )
            .track_focus(&self.header_focus)
            .debug_selector(|| "quickref-test-header".into());
            div()
                .tab_group()
                .w(px(420.))
                .flex()
                .flex_col()
                .child(header)
                .when(self.expanded, |panel| {
                    panel.child(
                        Button::new("quickref-test-copy")
                            .label("Copy")
                            .debug_selector(|| "quickref-test-copy".into())
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.copied += 1;
                                cx.notify();
                            })),
                    )
                })
        }
    }

    app.update(gpui_kit::init);
    let result: Rc<RefCell<Option<Entity<Harness>>>> = Rc::new(RefCell::new(None));
    let result_out = result.clone();
    let (_, visual) = app.add_window_view(move |window, app| {
        let view = app.new(|cx| Harness {
            expanded: false,
            copied: 0,
            header_focus: cx.focus_handle(),
        });
        *result_out.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, app)
    });
    let view = result
        .borrow_mut()
        .take()
        .expect("quickref fixture mounted");
    visual.update(|window, cx| window.draw(cx).clear(cx));

    let bounds = visual
        .debug_bounds("quickref-test-header")
        .expect("quickref header rendered");
    assert!(bounds.size.width.as_f32() >= 400.);
    for fraction in [0.03_f32, 0.5, 0.97] {
        let position =
            bounds.origin + point(bounds.size.width * fraction, bounds.size.height * 0.5);
        visual.simulate_mouse_move(position, None, Default::default());
        visual.update(|window, cx| window.draw(cx).clear(cx));
        visual.simulate_mouse_down(position, MouseButton::Left, Default::default());
        visual.update(|window, cx| window.draw(cx).clear(cx));
        visual.simulate_mouse_up(position, MouseButton::Left, Default::default());
        visual.update(|window, cx| window.draw(cx).clear(cx));
        visual.run_until_parked();
        visual.update(|_, cx| {
            let expected = fraction != 0.5;
            assert_eq!(view.read(cx).expanded, expected);
        });
    }

    let child = visual
        .debug_bounds("quickref-test-copy")
        .expect("expanded copy action rendered");
    let position = child.origin + point(child.size.width * 0.5, child.size.height * 0.5);
    visual.simulate_mouse_move(position, None, Default::default());
    visual.update(|window, cx| window.draw(cx).clear(cx));
    visual.simulate_mouse_down(position, MouseButton::Left, Default::default());
    visual.update(|window, cx| window.draw(cx).clear(cx));
    visual.simulate_mouse_up(position, MouseButton::Left, Default::default());
    visual.update(|window, cx| window.draw(cx).clear(cx));
    visual.run_until_parked();
    visual.update(|window, cx| {
        assert!(view.read(cx).expanded);
        assert_eq!(view.read(cx).copied, 1);
        window.blur(cx);
        window.focus_next(cx);
        assert!(
            view.read(cx).header_focus.is_focused(window),
            "the header must be reachable as the first keyboard tab stop"
        );
        window.draw(cx).clear(cx);
    });
    // 当前 GPUI 在同一焦点的按下和释放配对后触发按钮，不把单独的 KeyDown 当作点击。
    let keystroke = Keystroke::parse("space").unwrap();
    visual.simulate_event(KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    visual.update(|_, cx| assert!(view.read(cx).expanded));
    visual.simulate_event(KeyUpEvent { keystroke });
    visual.run_until_parked();
    visual.update(|_, cx| assert!(!view.read(cx).expanded));
}

/// 只有已确认可用的会话数据参与入场；不可用说明和已落位数据必须立即完整显示。
///
/// 同目标刷新把旧可用快照换成 capability unavailable 时，未结束的旧入场不能把
/// “tmux 不可用”状态一起压暗。
///
/// @author kongweiguang
#[test]
fn tmux_data_entrance_only_covers_confirmed_available_sessions() {
    let available = TmuxCapability {
        target_ref: "local".to_owned(),
        available: true,
        version: Some("tmux 3.2a".to_owned()),
        reason: None,
    };
    let unavailable = TmuxCapability {
        target_ref: "local".to_owned(),
        available: false,
        version: None,
        reason: Some("tmux command was not found".to_owned()),
    };

    assert!(tmux_data_entrance_applies(Some(&available), 0.94));
    assert!(!tmux_data_entrance_applies(Some(&available), 1.0));
    assert!(!tmux_data_entrance_applies(Some(&unavailable), 0.94));
    assert!(!tmux_data_entrance_applies(None, 0.94));
}

/// 就绪状态不占正文，未绑定与目标不匹配时保留各自的可执行原因。
///
/// @author kongweiguang
#[test]
fn tmux_attach_guidance_is_conditional_and_user_facing() {
    assert_eq!(tmux_attach_guidance(true, false), None);
    assert_eq!(tmux_attach_guidance(true, true), None);
    assert_eq!(
        tmux_attach_guidance(false, false),
        Some((
            "请聚焦当前目标对应的终端，再连接会话。",
            "Focus a terminal for this target to attach.",
        ))
    );
    assert_eq!(
        tmux_attach_guidance(false, true),
        Some((
            "当前终端与列表目标不一致，请切换到对应终端。",
            "The focused terminal does not match this list; switch to the matching terminal.",
        ))
    );
}

/// 标题状态只在真实 tmux 探测成功时呈现可用色，并保留失败与取消的重试语义。
///
/// @author kongweiguang
#[test]
fn tmux_header_reflects_query_phase_and_capability() {
    let available = TmuxCapability {
        target_ref: "local".to_owned(),
        available: true,
        version: Some("tmux 3.2a".to_owned()),
        reason: None,
    };
    let unavailable = TmuxCapability {
        target_ref: "local".to_owned(),
        available: false,
        version: None,
        reason: Some("tmux command was not found".to_owned()),
    };

    assert!(!tmux_header_status(SectionPhase::Ready, Some(&available)).is_empty());
    assert_eq!(
        tmux_header_tone(SectionPhase::Ready, Some(&available)),
        TmuxHeaderTone::Ready
    );
    assert_eq!(
        tmux_header_status(SectionPhase::Ready, Some(&unavailable)),
        "tmux command was not found"
    );
    assert_eq!(
        tmux_header_tone(SectionPhase::Ready, Some(&unavailable)),
        TmuxHeaderTone::Error
    );
    assert_eq!(
        tmux_header_tone(SectionPhase::Loading, Some(&available)),
        TmuxHeaderTone::Loading
    );
    assert_eq!(
        tmux_header_tone(SectionPhase::Cancelled, None),
        TmuxHeaderTone::Neutral
    );
    assert_eq!(
        tmux_header_status(SectionPhase::Ready, None),
        "Status unknown"
    );
    assert_eq!(
        tmux_header_tone(SectionPhase::Ready, None),
        TmuxHeaderTone::Neutral
    );
    assert_eq!(
        tmux_header_status(SectionPhase::Failed, Some(&available)),
        "Read failed; retry available"
    );
    assert_eq!(
        tmux_header_tone(SectionPhase::Failed, Some(&available)),
        TmuxHeaderTone::Error
    );
}

/// 固定栏的展开集合按 session ID 独立保存，快捷命令折叠不会改写会话详情状态。
///
/// @author kongweiguang
#[test]
fn tmux_panel_presentation_keeps_independent_expand_states() {
    let mut presentation = TmuxPanelPresentation::default();
    assert!(presentation.expanded_session_ids.is_empty());
    assert!(!presentation.quickref_open);

    assert!(presentation.toggle_session_details("$1"));
    assert!(presentation.toggle_session_details("$2"));
    presentation.toggle_quickref();
    assert!(presentation.quickref_open);
    assert_eq!(presentation.expanded_session_ids.len(), 2);

    assert!(!presentation.toggle_session_details("$1"));
    presentation.toggle_quickref();
    assert!(!presentation.quickref_open);
    assert!(presentation.expanded_session_ids.contains("$2"));
}

/// 列表优先展示本 pane 当前会话，其次已连接会话，再按活动时间排序且不跨 target_ref 匹配。
///
/// @author kongweiguang
#[test]
fn tmux_tool_rail_sessions_follow_current_attach_and_activity_priority() {
    let sessions = vec![
        tmux_session("recent", "recent", false, Some(500), "local"),
        tmux_session("attached", "attached", true, Some(5), "local"),
        tmux_session("current", "current", false, Some(1), "local"),
        tmux_session("current", "other target", false, Some(100), "ssh:other"),
    ];

    let sorted = sort_tmux_panel_sessions(sessions, Some("current"), None, "local");

    assert_eq!(
        sorted
            .iter()
            .map(|session| session.name.as_str())
            .collect::<Vec<_>>(),
        ["current", "attached", "recent", "other target"]
    );
}

/// 名称匹配仅兼容同一 host target 下当前绑定的 session，其他 target 同名项不能抢占当前标记。
///
/// @author kongweiguang
#[test]
fn tmux_panel_current_name_match_keeps_target_scope() {
    let local = tmux_session("$2", "shared-name", false, Some(1), "local");
    let remote = tmux_session("$3", "shared-name", true, Some(500), "ssh:other");

    assert!(tmux_panel_session_matches_current(
        &local,
        None,
        Some("shared-name"),
        "local",
    ));
    assert!(!tmux_panel_session_matches_current(
        &remote,
        None,
        Some("shared-name"),
        "local",
    ));

    let sorted = sort_tmux_panel_sessions(vec![remote, local], None, Some("shared-name"), "local");
    assert_eq!(sorted[0].target_ref, "local");
}

/// 会话标签比颜色更直接地传达当前 pane、其它客户端和未连接状态。
///
/// @author kongweiguang
#[test]
fn tmux_tool_rail_session_status_names_connection_scope() {
    assert_eq!(
        tmux_tool_rail_session_status(true, true),
        ("当前终端", "Current terminal")
    );
    assert_eq!(
        tmux_tool_rail_session_status(false, true),
        ("已连接", "Attached")
    );
    assert_eq!(
        tmux_tool_rail_session_status(false, false),
        ("未连接", "Detached")
    );
}

/// 加载期间只使用刷新图标，取消或实际错误仍需可见，避免正文抖动或隐藏恢复信息。
///
/// @author kongweiguang
#[test]
fn tmux_tool_rail_feedback_visibility_omits_loading_but_keeps_errors() {
    assert!(!tmux_tool_rail_feedback_visible(
        SectionPhase::NotLoaded,
        false
    ));
    assert!(!tmux_tool_rail_feedback_visible(
        SectionPhase::Loading,
        false
    ));
    assert!(tmux_tool_rail_feedback_visible(
        SectionPhase::Cancelled,
        false
    ));
    assert!(!tmux_tool_rail_feedback_visible(SectionPhase::Ready, false));
    assert!(!tmux_tool_rail_feedback_visible(
        SectionPhase::Failed,
        false
    ));
    assert!(tmux_tool_rail_feedback_visible(SectionPhase::Ready, true));
    assert!(tmux_tool_rail_feedback_visible(SectionPhase::Failed, true));
}

/// 复制快捷键写入人类可读的按键串，发送时才使用 Ctrl-B 控制字节。
///
/// @author kongweiguang
#[test]
fn tmux_tool_rail_shortcut_copy_uses_display_text() {
    let detach = crate::features::operations::quickref::shortcuts()
        .iter()
        .copied()
        .find(|item| item.display == "Ctrl-b d" && item.payload == "\u{2}d")
        .expect("the exit action has a fixed Ctrl-B+d entry");

    assert_eq!(tmux_quickref_copy_text(detach), "Ctrl-b d");
    assert_eq!(detach.payload, "\u{2}d");
}

/// 创建名称沿用 main 的目录名、目标名回退、tmux 字符规整和首个空闲数字后缀。
///
/// @author kongweiguang
#[test]
fn tmux_default_session_name_matches_main_and_avoids_collisions() {
    let timestamp = "20261027-120304";
    let first = default_tmux_session_name(Some("/srv/my api"), "production", timestamp, &[]);
    assert_eq!(first, "my-api-20261027-120304");

    let existing = vec![first.clone(), format!("{first}-2")];
    assert_eq!(
        default_tmux_session_name(None, "124.70.71.166 (root)", timestamp, &existing),
        "124_70_71_166-root-20261027-120304"
    );
    assert_eq!(
        default_tmux_session_name(Some("/srv/my api"), "production", timestamp, &existing,),
        format!("{first}-3")
    );
    assert_eq!(
        default_tmux_session_name(Some("/"), "", timestamp, &[]),
        "kerminal-20261027-120304"
    );
}

/// 工作目录提交只接受弹框打开时冻结的值；空白输入不会读取后来 pane 的 cwd。
///
/// @author kongweiguang
#[test]
fn tmux_create_working_directory_uses_frozen_snapshot_even_when_empty() {
    assert_eq!(
        resolve_tmux_create_working_directory("", Some("/opened/with")),
        Some("/opened/with".to_owned())
    );
    assert_eq!(resolve_tmux_create_working_directory("  \t", None), None);
    assert_eq!(
        resolve_tmux_create_working_directory(" /custom/path ", Some("/opened/with")),
        Some("/custom/path".to_owned())
    );
}

/// 右栏页头版本号紧凑去掉重复的 `tmux ` 前缀；不可用或空白版本不占标题行空间。
///
/// @author kongweiguang
#[test]
fn tmux_tool_rail_header_version_compacts_available_version() {
    let available = TmuxCapability {
        target_ref: "local".to_owned(),
        available: true,
        version: Some("tmux 3.2a".to_owned()),
        reason: None,
    };
    let bare_version = TmuxCapability {
        target_ref: "local".to_owned(),
        available: true,
        version: Some("3.4".to_owned()),
        reason: None,
    };
    let unavailable = TmuxCapability {
        target_ref: "local".to_owned(),
        available: false,
        version: Some("tmux 3.2a".to_owned()),
        reason: Some("tmux command was not found".to_owned()),
    };
    let blank_version = TmuxCapability {
        target_ref: "local".to_owned(),
        available: true,
        version: Some("   ".to_owned()),
        reason: None,
    };

    assert_eq!(
        tmux_tool_rail_header_version(Some(&available)).as_deref(),
        Some("3.2a")
    );
    assert_eq!(
        tmux_tool_rail_header_version(Some(&bare_version)).as_deref(),
        Some("3.4")
    );
    assert_eq!(tmux_tool_rail_header_version(Some(&unavailable)), None);
    assert_eq!(tmux_tool_rail_header_version(Some(&blank_version)), None);
    assert_eq!(tmux_tool_rail_header_version(None), None);
}

/// 固定栏弹窗在正常就绪无错误时不干扰底部动作；非就绪、有反馈或门禁受阻时显式提供重新核对。
///
/// @author kongweiguang
#[test]
fn tmux_panel_dialog_needs_recheck_exposes_escape_hatch_when_blocked() {
    assert!(!tmux_panel_dialog_needs_recheck(
        SectionPhase::Ready,
        false,
        true,
        false
    ));
    assert!(tmux_panel_dialog_needs_recheck(
        SectionPhase::Failed,
        false,
        false,
        false
    ));
    assert!(tmux_panel_dialog_needs_recheck(
        SectionPhase::Cancelled,
        false,
        false,
        false
    ));
    assert!(tmux_panel_dialog_needs_recheck(
        SectionPhase::Loading,
        false,
        false,
        false
    ));
    assert!(tmux_panel_dialog_needs_recheck(
        SectionPhase::Ready,
        true,
        true,
        false
    ));
    assert!(tmux_panel_dialog_needs_recheck(
        SectionPhase::Ready,
        false,
        false,
        false
    ));
    assert!(!tmux_panel_dialog_needs_recheck(
        SectionPhase::Ready,
        false,
        false,
        true
    ));
}

/// 模板命令仍可复制可读命令文本，但禁止一键直接回车执行。
///
/// @author kongweiguang
#[test]
fn tmux_quickref_template_commands_disallow_direct_send() {
    let create_work = super::super::quickref::commands()
        .iter()
        .copied()
        .find(|item| item.display == "tmux new -s work")
        .expect("template command exists");
    let list_sessions = super::super::quickref::commands()
        .iter()
        .copied()
        .find(|item| item.display == "tmux ls")
        .expect("list command exists");

    assert!(!tmux_quickref_can_direct_send(create_work));
    assert_eq!(tmux_quickref_copy_text(create_work), "tmux new -s work");
    assert!(tmux_quickref_can_direct_send(list_sessions));
    assert_eq!(tmux_quickref_copy_text(list_sessions), "tmux ls");
}

/// 分屏摘要按命令与差异化标题组织，空白字段回退稳定 pane ID。
///
/// @author kongweiguang
#[test]
fn tmux_pane_summary_prefers_command_and_distinct_title() {
    let mut pane = TmuxPane {
        id: "%1".to_owned(),
        index: 0,
        session_id: "$1".to_owned(),
        window_id: "@1".to_owned(),
        title: "bash".to_owned(),
        current_command: "bash".to_owned(),
        current_path: None,
        width: 120,
        height: 40,
        active: true,
        dead: false,
        target_ref: "local".to_owned(),
    };
    assert_eq!(tmux_pane_summary(&pane), "#0 bash");

    pane.title = "api-server".to_owned();
    assert_eq!(tmux_pane_summary(&pane), "#0 bash (api-server)");

    pane.current_command.clear();
    pane.title.clear();
    assert_eq!(tmux_pane_summary(&pane), "#0 %1");
}

/// 固定栏标题使用 Main 的目标别名，不把 SSH 传输类型拼进主机名称。
///
/// @author kongweiguang
#[test]
fn tmux_tool_rail_header_uses_host_alias_without_ssh_prefix() {
    assert_eq!(
        tmux_ssh_host_display_label(Some("Right rail fixture"), "host-id"),
        "Right rail fixture"
    );
    assert_eq!(tmux_ssh_host_display_label(None, "host-id"), "host-id");
    assert_eq!(
        tmux_ssh_host_display_label(Some("  "), "host-id"),
        "host-id"
    );
}

/// 构造只包含 renderer 排序和状态所需字段的 session 快照。
///
/// @author kongweiguang
fn tmux_session(
    id: &str,
    name: &str,
    attached: bool,
    activity_at: Option<u64>,
    target_ref: &str,
) -> TmuxSession {
    TmuxSession {
        id: id.to_owned(),
        name: name.to_owned(),
        attached,
        clients: if attached { 1 } else { 0 },
        windows: 1,
        current_path: None,
        created_at: None,
        activity_at,
        target_ref: target_ref.to_owned(),
    }
}
