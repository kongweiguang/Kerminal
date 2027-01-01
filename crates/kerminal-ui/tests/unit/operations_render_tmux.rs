//! The tmux narrow-bar only displays concise, user-friendly prompts when access conditions are limited.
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

/// Use the production button to check for full-width hits and individual sub-operations. This helps ensure that not only boolean states are tested, but also actual hitboxes are considered in the analysis.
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
        /// The “Real Quick Reference” button remains intact. The sub-buttons are displayed in separate areas, ensuring that events cannot be accidentally dismissed due to misconfiguration.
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
    // Currently, the GPUI triggers the button after the press and release of the same focus are detected. Individual KeyDown events are not considered as actual clicks.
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

/// Only the session data that has been confirmed to be available will be included in the process; any unavailable or already occupied data must be displayed completely immediately.
///
/// When refreshing the same target and replacing the old available snapshot with a "capability
/// unavailable" status, the unfinished old sessions should not also be marked as "tmux
/// unavailable".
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

/// The "Ready" status does not occupy any additional space in the text. If there is no binding between the status and the target, then both states can remain intact. The reasons for each state are also retained.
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

/// The title status only displays the available color when the tmux detection is successful. It retains the semantics of retry for failed and canceled operations.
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

/// The expanded collections of fixed columns are saved independently by session ID. Folding quick commands does not alter the session details.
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

/// The list prioritizes displaying the current session of this pane. After that, it shows the connected sessions. Finally, the results are sorted based on the duration of the session, and matches are not allowed across different target_refs.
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

/// Name matching is only applicable to sessions currently bound to the same host target. Items with the same name on other targets cannot overwrite those currently marked as such.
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

/// Session tags convey information about the current pane, other clients, and disconnected states more directly than colors.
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

/// During the loading process, only the refresh icon is used. Cancel or actual errors still need to be visible, to avoid the text from jittering or hidden recovery information being lost.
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

/// The copy shortcut key is represented as a human-readable button sequence. The Ctrl-B key combination is used to send the data.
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

/// The name is derived from the "main" directory name, target name, fallback, tmux, and the first available numerical suffix.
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

/// When submitting changes to the working directory, only values obtained when a dialog box is open will be accepted. Blank inputs will not be considered for processing by the system.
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

/// The version number in the right rail should be compacted, and any duplicate `tmux ` prefixes should be removed. Version numbers that are not available or empty do not occupy space on the title line.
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

/// The fixed-bar pop-up does not interfere with the bottom-level actions when everything is normal and there are no errors. However, it provides an explicit opportunity for rechecking when the system is not functioning properly, there are feedbacks, or the gate is blocked.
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

/// Template commands can still be copied as readable command texts, but clicking to execute them directly is not allowed.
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

/// The split pane summary is organized by commands and differentiated titles. Blank fields correspond to the stable pane ID.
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

/// For the fixed column titles, use the “Main” alias. Do not include the SSH transmission type as part of the host name.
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

/// Construct a session snapshot that only includes the fields required for renderer sorting and state management.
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
