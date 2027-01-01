//! The real component interactions and layout of Agent Landing are related to regression; all services use isolated memory data.
//!
//! @author kongweiguang

use std::{
    cell::RefCell,
    path::Path,
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use chrono::{DateTime, Local};
use gpui_kit::{
    AppContext as _, Bounds, ElementId, Entity, Pixels, ScrollDelta, ScrollEvent, TestAppContext,
    VisualTestContext, WindowAppearance, component::Theme, point, px, size,
};
use kerminal_core::model::{
    agents::{
        AgentProvider, AgentSession, AgentSessionLaunch, AgentSessionScope, AgentTargetBinding,
        AgentTargetLiveStatus,
    },
    identity::{AgentSessionId, PaneId, SessionId, TabId},
    sessions::{
        LocalSessionTarget, SessionInfo, SessionLifecycle, SessionOwner, SessionTarget,
        TerminalSize,
    },
};
use kerminal_core::{
    ApplicationTaskExecutor,
    agents::{
        AgentHistoryMode, AgentResumeCapability, AgentResumeRecovery, AgentResumeRecoveryStatus,
        AgentSessionView,
    },
    preferences::{AppColorScheme, InterfaceLanguage, ThemeMode},
    sessions::TerminalPalette,
};
use tokio::runtime::{Builder, Runtime};

use super::{
    AgentsPanel, format_session_time, format_session_time_for_language,
    history_filter_display_text, history_metadata_text, history_row_surface, lifecycle_label,
};
use crate::features::agents::AgentTargetCandidate;
use crate::locale::UiLanguage;
use crate::theme::ThemeTokens;

use crate::features::agents::test_support::FixtureAgentService;

/// Both the current target and all filtered items are displayed with their counts after the labels. Even values of zero should also be visible.
///
/// @author kongweiguang
#[test]
fn history_filter_text_keeps_zero_count_visible() {
    assert_eq!(history_filter_display_text("当前目标", 0), "当前目标 0");
    assert_eq!(history_filter_display_text("全部", 0), "全部 0");
}

/// For current target filtering, duplicate identities are omitted. However, the full identity used
/// in tooltips or accessible names remains intact. Neither all-filtered results nor non-matching
/// rows can lose their identities.
///
/// @author kongweiguang
#[test]
fn history_metadata_keeps_full_identity_while_omitting_redundant_target() {
    let (display, full) = history_metadata_text(
        "Codex",
        "当前目标",
        "10/19 00:00",
        AgentHistoryMode::CurrentTarget,
        true,
    );
    assert_eq!(display, "Codex · 10/19 00:00");
    assert_eq!(full, "Codex · 当前目标 · 10/19 00:00");

    let (display, full) = history_metadata_text(
        "Claude",
        "整个 Kerminal",
        "10/19 00:00",
        AgentHistoryMode::All,
        false,
    );
    assert_eq!(display, full);
    assert!(display.contains("整个 Kerminal"));

    let (display, _) = history_metadata_text(
        "Codex",
        "当前 Tab",
        "10/19 00:00",
        AgentHistoryMode::CurrentTarget,
        false,
    );
    assert!(
        display.contains("当前 Tab"),
        "non-matching row must keep its scope: {display}"
    );
}

/// The selected surfaces take precedence over those that are hovered over. Neither of these surfaces can be considered as “transparent, idle surfaces”. This helps prevent the pointer from being misinterpreted as being attached to one of these surfaces.
///
/// @author kongweiguang
#[test]
fn history_row_surfaces_distinguish_selected_from_hover() {
    let theme = ThemeTokens::for_scheme(
        WindowAppearance::Dark,
        ThemeMode::Dark,
        AppColorScheme::ALL[0],
    );
    let idle = history_row_surface(theme, false, false);
    let hover = history_row_surface(theme, false, true);
    let selected = history_row_surface(theme, true, false);
    let selected_hover = history_row_surface(theme, true, true);

    assert_eq!(idle, theme.panel.alpha(0.));
    assert_eq!(hover, theme.surface_hover());
    assert_eq!(selected, theme.surface_selected());
    assert_eq!(selected_hover, selected);
    assert_ne!(selected, hover);
    assert_ne!(hover, idle);
}

/// Fix the sessions running in the background and the owners of independent terminals. Ensure that clicking “Continue” only selects the original session, without launching any external CLI.
fn running_view() -> AgentSessionView {
    let id = AgentSessionId::new();
    let session = AgentSession::new(
        id.clone(),
        AgentProvider::Codex,
        None,
        "Codex".to_owned(),
        // The persistent format is a Unix epoch second string; it uses the actual format to fix the regression of the created_at field.
        "1792368000".to_owned(),
        "workspace".to_owned(),
        "workspace/agents/session".to_owned(),
        AgentSessionLaunch {
            command_label: "Codex".to_owned(),
            shell: "codex".to_owned(),
            args: Vec::new(),
            cwd: "workspace/agents/session".to_owned(),
        },
        Some(AgentSessionScope::Global),
        None,
    )
    .expect("valid isolated Agent session");
    AgentSessionView {
        session,
        terminal: Some(SessionInfo {
            session_id: SessionId::new(),
            target: SessionTarget::Local(LocalSessionTarget {
                program: "codex".into(),
                args: Vec::new(),
                working_directory: None,
                environment: Default::default(),
            }),
            owner: SessionOwner::Agent {
                agent_session_id: id,
            },
            size: TerminalSize::default(),
            lifecycle: SessionLifecycle::Running,
            exit_status: None,
        }),
        resume_capability: AgentResumeCapability::MetadataUnavailable,
        resume_recovery: None,
    }
}

/// By reusing the complete session view, only two time fields need to be replaced. The time
/// formatting is handled by the use case, which focuses on the relationship between
/// created_at/updated_at fields. This eliminates the need to duplicate the processes related to
/// terminal management and recovery capabilities.
///
/// @author kongweiguang
fn view_with_times(created_at: &str, updated_at: &str) -> AgentSessionView {
    let mut view = running_view();
    view.session.created_at = created_at.to_owned();
    view.session.updated_at = updated_at.to_owned();
    view
}

/// Calculate the local display based on the sample time itself. Avoid using “current offset” to determine historical times, so as to prevent incorrect calculations during daylight saving time changes.
///
/// @author kongweiguang
fn local_label(seconds: i64) -> String {
    DateTime::from_timestamp(seconds, 0)
        .expect("sample instant must be representable")
        .with_timezone(&Local)
        .format("%-m/%-d %H:%M")
        .to_string()
}

/// The Unix timestamp represented by created_at should be displayed in the local time zone. Additionally, even if updated_at is valid, it cannot replace the creation time.
///
/// @author kongweiguang
#[test]
fn session_time_uses_created_epoch_seconds_and_local_timezone() {
    let created = 1_792_368_000;
    let updated = created + 86_400;
    let view = view_with_times(&created.to_string(), &updated.to_string());
    let displayed = format_session_time(&view);

    assert_eq!(displayed, local_label(created));
    assert_eq!(
        DateTime::from_timestamp(created, 0)
            .unwrap()
            .format("%-m/%-d %H:%M")
            .to_string(),
        "10/19 00:00"
    );

    // Only when the local offset at the sample time is non-zero, is it required that the display
    // text differ from the UTC text. The UTC system skips checking whether the time is in UTC;
    // however, the conversion between local and UTC times is still determined by the expected value
    // of the local_label field.
    let local_offset = DateTime::from_timestamp(created, 0)
        .unwrap()
        .with_timezone(&Local)
        .offset()
        .local_minus_utc();
    if local_offset != 0 {
        assert_ne!(displayed, "10/19 00:00");
    }
}

/// updated_at indicates the time when the business status changes. As long as created_at is valid, updated_at must also be set to the same creation time.
///
/// @author kongweiguang
#[test]
fn session_time_ignores_updated_at() {
    let created = 1_792_368_000;
    let updated = created + 86_400;
    let displayed =
        format_session_time(&view_with_times(&created.to_string(), &updated.to_string()));

    assert_eq!(displayed, local_label(created));
    assert_ne!(displayed, local_label(updated));
}

/// When the created_at field is corrupted, it cannot be rolled back to a valid updated_at value. Otherwise, the status change time of historical rows will be misrepresented as the creation time.
///
/// @author kongweiguang
#[test]
fn session_time_does_not_fallback_to_valid_updated_when_created_is_invalid() {
    let displayed = format_session_time_for_language(
        &view_with_times("not-a-number", "1792368000"),
        UiLanguage::ZhCn,
    );

    assert_eq!(displayed, "时间未知");
    assert_ne!(displayed, local_label(1_792_368_000));
}

/// Fallback values, non-numeric values, decimal values, and out-of-range values all stabilize to an unknown text description. Both Chinese and English are verified to avoid falling back to the current time.
///
/// @author kongweiguang
#[test]
fn session_time_unknown_for_empty_invalid_and_out_of_range() {
    let invalid_values = [
        "",
        "   ",
        "abc",
        "1792368000.5",
        "9223372036854775808",
        "9223372036854775807",
        "-9223372036854775808",
    ];

    for (language, expected) in [
        (UiLanguage::ZhCn, "时间未知"),
        (UiLanguage::EnUs, "Time unknown"),
    ] {
        for value in invalid_values {
            // The `updated_at` field remains valid. It confirms that the fallback method is not obtained by relying on another field.
            let displayed =
                format_session_time_for_language(&view_with_times(value, "1792368000"), language);
            assert_eq!(displayed, expected, "value {value:?} in {language:?}");
        }
    }
}

/// In this domain, there are no “0 sentries”. The value 0 still represents the time in the local
/// time zone, according to Unix epoch standards. UTC corresponds to January 1, 1970, at 00:00. The
/// local offset can change over hours or even across days, but it is still a valid time stamp, not
/// just an unknown value.
///
/// @author kongweiguang
#[test]
fn session_time_zero_uses_epoch_semantics() {
    let displayed = format_session_time(&view_with_times("0", "1792368000"));

    assert_eq!(displayed, local_label(0));
    assert_eq!(
        DateTime::from_timestamp(0, 0)
            .unwrap()
            .format("%-m/%-d %H:%M")
            .to_string(),
        "1/1 00:00"
    );
}

/// Mount the production panel and the actual Kit root. Tokio and all services only exist during this headless test.
fn fixture(
    app: &mut TestAppContext,
) -> (
    Runtime,
    Arc<FixtureAgentService>,
    Entity<AgentsPanel>,
    AgentSessionId,
    &mut VisualTestContext,
) {
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let view = running_view();
    let id = view.session.agent_session_id.clone();
    let service = Arc::new(runtime.block_on(FixtureAgentService::new(view)));
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    app.update(|app| {
        crate::init(app);
        app.set_reduce_motion(true);
    });
    let slot = Rc::new(RefCell::new(None));
    let mounted = slot.clone();
    let service_for_panel = service.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let panel = cx.new(|cx| {
            AgentsPanel::new(
                service_for_panel,
                executor,
                AgentSessionScope::Global,
                window,
                cx,
            )
        });
        *mounted.borrow_mut() = Some(panel.clone());
        gpui_kit::base::Root::new(panel, window, cx)
    });
    visual.simulate_resize(size(px(360.), px(700.)));
    let panel = slot
        .borrow_mut()
        .take()
        .expect("production Agent panel mounted");
    pump(&runtime, visual);
    visual.update(|_, app| {
        assert!(!panel.read(app).loading && panel.read(app).sessions_verified);
        assert!(!panel.read(app).launcher_catalog_loading);
    });
    (runtime, service, panel, id, visual)
}

/// Alternately activate both actuators to ensure that decisions are made based on the query response and the already generated production frames.
fn pump(runtime: &Runtime, visual: &mut VisualTestContext) {
    for _ in 0..5 {
        visual.run_until_parked();
        runtime.block_on(tokio::task::yield_now());
    }
    draw(visual);
}

/// Kit’s Root plugin resets the window size based on the selected theme font size for each frame.
/// However, any changes to the window size will only take effect in the next frame. Therefore, when
/// testing window size scaling, it’s necessary to update the theme font size simultaneously, so
/// that the actual geometric properties of the window size can be properly reflected.
///
/// @author kongweiguang
fn set_rem(visual: &mut VisualTestContext, rem: f32) {
    visual.update(|window, cx| {
        Theme::update(cx, |theme| theme.font_size = px(rem));
        window.set_rem_size(px(rem));
    });
}

/// The theme font size and interface locale are process-level global settings. By default,
/// `#[gpui_kit::test]` executes in parallel. Use cases involving rem/locale must be executed
/// serially. Otherwise, the rem2 or English text of another use case will interfere with the
/// current frame, causing the geometric assertion to fail randomly. The lock only affects these use
/// cases and does not alter the production code.
///
/// @author kongweiguang
static GLOBAL_STYLE_LOCK: Mutex<()> = Mutex::new(());

/// Obtain the global style lock; even after a panic in a certain use case, it is still possible to continue, thereby avoiding chain failures of subsequent use cases due to corruption.
///
/// @author kongweiguang
fn lock_global_style() -> MutexGuard<'static, ()> {
    GLOBAL_STYLE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Use the snapshot of the double-frame refresh control to avoid using old frame geometry to dispatch mouse events.
fn draw(visual: &mut VisualTestContext) {
    visual.run_until_parked();
    visual.update(|window, cx| window.draw(cx).clear(cx));
    visual.update(|window, cx| window.draw(cx).clear(cx));
}

/// Obtain the hit areas from the snapshot of the actual Kit Button accessibility; invisible or missing areas indicate a clear failure.
fn button_bounds(visual: &mut VisualTestContext, id: &str) -> Bounds<Pixels> {
    draw(visual);
    let id: ElementId = id.to_owned().into();
    visual.update(|window, _| {
        let snapshot = gpui_kit::base::test_support::find(window, &[], &id).unwrap_or_else(|| {
            panic!(
                "button {id:?} missing: {}",
                gpui_kit::base::test_support::registered_paths(window)
            )
        });
        assert!(snapshot.visible(), "button {id:?} must be visible");
        snapshot.bounds()
    })
}

/// Use the Independent Controls Center to distribute real mouse events. Verify that the operation buttons within the row do not trigger, allowing the session to continue.
fn click(visual: &mut VisualTestContext, id: &str) {
    let bounds = button_bounds(visual, id);
    visual.simulate_click(bounds.center(), Default::default());
    draw(visual);
}

/// All themes use the same color palette for switching between different options. The System setting follows the current system’s dark-colored styling.
fn apply_theme(
    panel: &Entity<AgentsPanel>,
    visual: &mut VisualTestContext,
    mode: ThemeMode,
    appearance: WindowAppearance,
) {
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            crate::theme::apply_theme_mode(mode, appearance, cx);
            panel.set_theme_mode(mode, cx);
        })
    });
    draw(visual);
}

/// Directly replace the previously verified historical projections in the panel, isolating layout
/// testing from asynchronous services. This prevents triggering filtering, refreshing, or sorting
/// operations. If there are no results, use the same construction to ensure that the test only
/// observes the rendered geometry, without creating any additional cards or placeholders.
///
/// @author kongweiguang
fn set_history_count(panel: &Entity<AgentsPanel>, visual: &mut VisualTestContext, count: usize) {
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            let base = running_view();
            panel.sessions = (0..count)
                .map(|index| {
                    let mut view = base.clone();
                    view.session.agent_session_id = AgentSessionId::new();
                    view.session.title = format!("Chat {index}");
                    view.terminal = None;
                    view.resume_recovery = None;
                    view
                })
                .collect();
            panel.visible_session_ids = panel
                .sessions
                .iter()
                .map(|view| view.session.agent_session_id.clone())
                .collect();
            panel.current_target_count = count;
            panel.all_count = count;
            panel.loading = false;
            panel.sessions_verified = true;
            panel.history_load_error = None;
            cx.notify();
        });
    });
    draw(visual);
}

/// Read the current visible historical identities, for use in testing purposes. Stable IDs are used to identify actual actions and buttons.
///
/// @author kongweiguang
fn visible_history_ids(
    panel: &Entity<AgentsPanel>,
    visual: &mut VisualTestContext,
) -> Vec<AgentSessionId> {
    visual.update(|_, app| panel.read(app).visible_session_ids.clone())
}

/// Read the debug bounds of the actual row; the row selector contains the session ID. It is
/// necessary to use a window query that can accept dynamic strings. The test context entry that
/// only accepts `&'static str` cannot be used.
///
/// @author kongweiguang
fn history_row_bounds(visual: &mut VisualTestContext, id: &AgentSessionId) -> Bounds<Pixels> {
    let selector = format!("rr-agent-history-row-{}", id.as_str());
    visual
        .update(|window, _| window.debug_selector_bounds(&selector))
        .unwrap_or_else(|| panic!("history row {id:?} missing"))
}

/// The list will be retained in its original position during the refresh process. The status labels must not overlap with the metadata, and they should always be located on the right side of each row.
#[gpui_kit::test]
fn running_history_layout_stays_stable_during_refresh(app: &mut TestAppContext) {
    let (runtime, service, panel, id, visual) = fixture(app);
    let primary = format!("agent-session-continue-{}", id.as_str());
    for (mode, appearance) in [
        (ThemeMode::Light, WindowAppearance::Light),
        (ThemeMode::Dark, WindowAppearance::Dark),
        (ThemeMode::System, WindowAppearance::Dark),
    ] {
        apply_theme(&panel, visual, mode, appearance);
        let row = button_bounds(visual, &primary);
        let badge = visual
            .debug_bounds("rr-agent-history-status")
            .expect("status badge rendered");
        let metadata = visual
            .debug_bounds("rr-agent-history-metadata")
            .expect("metadata rendered");
        assert!(
            badge.origin.x >= metadata.right(),
            "status overlaps metadata: {badge:?} {metadata:?}"
        );
        assert!(
            badge.right() <= row.right(),
            "status escapes row: {badge:?} {row:?}"
        );

        service.hold_history();
        click(visual, "agents-history-refresh");
        visual.update(|_, app| assert!(panel.read(app).loading));
        let during = button_bounds(visual, &primary);
        assert_eq!(during, row, "refresh must not move or resize the row");
        service.release_history();
        pump(&runtime, visual);
        visual.update(|_, app| assert!(!panel.read(app).loading));
        assert_eq!(button_bounds(visual, &primary), row);
    }
}

/// If the read operation fails, the original record will be retained, and any uncertain operations will be rejected. If the operation succeeds, the list of errors will be cleared, but other business-related information will not be affected.
///
/// @author kongweiguang
#[gpui_kit::test]
fn history_failure_preserves_records_and_retry_clears_only_the_read_error(
    app: &mut TestAppContext,
) {
    let (runtime, service, panel, id, visual) = fixture(app);
    let primary = format!("agent-session-continue-{}", id.as_str());
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.status = Some("Independent operation feedback".to_owned());
            cx.notify();
        });
    });
    let original_row = button_bounds(visual, &primary);
    service.set_history_failure(true);
    click(visual, "agents-history-refresh");
    pump(&runtime, visual);
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert!(!panel.sessions_verified);
        assert!(panel.history_load_error.is_some());
        assert!(panel.visible_session_ids.contains(&id));
        assert_eq!(
            panel.status.as_deref(),
            Some("Independent operation feedback")
        );
    });
    assert!(visual.debug_bounds("rr-agent-history-error").is_some());
    let failed_row = button_bounds(visual, &primary);
    visual.simulate_click(
        point(failed_row.left() + px(16.), failed_row.top() + px(16.)),
        Default::default(),
    );
    visual.update(|_, app| assert!(panel.read(app).selected_agent.is_none()));
    service.set_history_failure(false);
    click(visual, "agents-refresh");
    pump(&runtime, visual);
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert!(panel.sessions_verified);
        assert!(panel.history_load_error.is_none());
        assert!(panel.visible_session_ids.contains(&id));
        assert_eq!(
            panel.status.as_deref(),
            Some("Independent operation feedback")
        );
    });
    assert!(visual.debug_bounds("rr-agent-history-error").is_none());
    assert_eq!(button_bounds(visual, &primary), original_row);
}

/// Inline editing, deletion, and session continuation should not interfere with each other; the same operating terminal should be retained after returning.
#[gpui_kit::test]
fn row_actions_and_return_keep_the_same_running_chat(app: &mut TestAppContext) {
    let (runtime, _, panel, id, visual) = fixture(app);
    let rename = format!("agent-session-rename-{}", id.as_str());
    let cancel = format!("agent-session-cancel-{}", id.as_str());
    let primary = format!("agent-session-continue-{}", id.as_str());
    let delete = format!("agent-session-delete-{}", id.as_str());
    let terminal_id = visual.update(|_, app| {
        panel.read(app).sessions[0]
            .terminal
            .as_ref()
            .unwrap()
            .session_id
            .clone()
    });
    click(visual, &delete);
    visual.update(|_, app| {
        assert!(panel.read(app).selected_agent.is_none());
        assert!(panel.read(app).archive_confirmation_owner.is_some());
    });
    click(visual, "agent-archive-cancel");
    visual.update(|_, app| assert!(panel.read(app).archive_confirmation_owner.is_none()));
    click(visual, &rename);
    visual.update(|_, app| {
        assert!(panel.read(app).rename_target.is_some());
        assert!(panel.read(app).selected_agent.is_none());
    });
    click(visual, &cancel);
    let row = button_bounds(visual, &primary);
    visual.simulate_click(
        point(row.left() + px(16.), row.top() + px(16.)),
        Default::default(),
    );
    draw(visual);
    visual.update(|_, app| assert_eq!(panel.read(app).selected_agent.as_ref(), Some(&id)));
    assert!(
        visual
            .debug_bounds("rr-agent-terminal-status-row")
            .is_none(),
        "running header must not reserve a status row"
    );
    click(visual, "agents-back");
    pump(&runtime, visual);
    visual.update(|_, app| {
        assert!(panel.read(app).selected_agent.is_none());
        assert!(panel.read(app).visible_session_ids.contains(&id));
        assert_eq!(
            panel.read(app).sessions[0]
                .terminal
                .as_ref()
                .unwrap()
                .session_id,
            terminal_id
        );
        assert_eq!(
            panel.read(app).sessions[0]
                .terminal
                .as_ref()
                .unwrap()
                .lifecycle,
            SessionLifecycle::Running
        );
    });
    button_bounds(visual, &primary);
}

/// The button gaps on the right side of regular rows still belong to the main button area of that
/// row. They must be blocked by the slot container. Clicking on these gaps will not allow further
/// operations such as binding changes, or causing accidental confirmation of actions like renaming
/// or deletion. The text content remains unchanged after clicking on these gaps.
///
/// @author kongweiguang
#[gpui_kit::test]
fn history_action_slot_gap_does_not_continue_or_open_actions(app: &mut TestAppContext) {
    let (_runtime, service, panel, id, visual) = fixture(app);
    draw(visual);
    let slot = visual
        .debug_bounds("rr-agent-history-actions")
        .expect("history action slot");
    let rename = button_bounds(visual, &format!("agent-session-rename-{}", id.as_str()));
    let delete = button_bounds(visual, &format!("agent-session-delete-{}", id.as_str()));
    assert!(
        rename.right() <= delete.left(),
        "rename/delete must leave a real gap: {rename:?} {delete:?}"
    );
    let gap_x = px((rename.right().as_f32() + delete.left().as_f32()) / 2.0);
    // The gap is located horizontally between the two buttons. Vertically, it extends from the top, middle, to the bottom of the slot. This indicates that the entire gap is covered by the container.
    for y in [slot.top() + px(2.), slot.center().y, slot.bottom() - px(2.)] {
        visual.simulate_click(point(gap_x, y), Default::default());
        draw(visual);
        visual.update(|_, app| {
            let panel = panel.read(app);
            assert!(panel.selected_agent.is_none(), "gap click must not bind");
            assert!(panel.rename_target.is_none(), "gap click must not rename");
            assert!(
                panel.archive_confirmation_owner.is_none(),
                "gap click must not open delete confirmation"
            );
        });
    }
    assert_eq!(service.unsupported_operation_count("create"), 0);
    assert_eq!(service.unsupported_operation_count("resume"), 0);

    // The main text will still follow the original path, indicating that the slot container only blocks the gap without affecting the main buttons on that row.
    let primary = format!("agent-session-continue-{}", id.as_str());
    let row = button_bounds(visual, &primary);
    visual.simulate_click(
        point(row.left() + px(16.), row.top() + px(16.)),
        Default::default(),
    );
    draw(visual);
    visual.update(|_, app| assert_eq!(panel.read(app).selected_agent.as_ref(), Some(&id)));
}

/// Candidates for creating an equivalent behavior to the actual tab switching mechanism are identified. This approach allows us to distinguish between cases where only candidates are updated, and those where implicit rewind history is used.
///
/// @author kongweiguang
fn switched_target_candidate() -> AgentTargetCandidate {
    AgentTargetCandidate {
        binding: AgentTargetBinding {
            binding_id: Some("fixture-target-switch".to_owned()),
            generation: 7,
            pane_id: Some(PaneId::new()),
            tab_id: Some(TabId::new()),
            terminal_session_id: Some(SessionId::new()),
            target_ref: Some("local:fixture".to_owned()),
            target_kind: Some("local".to_owned()),
            cwd: Some("workspace".to_owned()),
            shell: Some("bash".to_owned()),
            live_status: AgentTargetLiveStatus::Ready,
            last_seen_at: None,
        },
        label: "Fixture target".to_owned(),
    }
}

/// The launcher menu icon shares the same alignment with the trigger icon. This has been verified in both light and dark themes, as well as when using the system’s default theme.
#[gpui_kit::test]
fn launcher_menu_content_aligns_with_picker(app: &mut TestAppContext) {
    let (_, _, panel, _, visual) = fixture(app);
    for (mode, appearance) in [
        (ThemeMode::Light, WindowAppearance::Light),
        (ThemeMode::Dark, WindowAppearance::Dark),
        (ThemeMode::System, WindowAppearance::Dark),
    ] {
        apply_theme(&panel, visual, mode, appearance);
        let icon = visual
            .debug_bounds("rr-agent-launcher-icon")
            .expect("picker icon rendered");
        click(visual, "agents-launcher-selector");
        let option = visual
            .debug_bounds("rr-agent-launcher-option")
            .expect("menu option rendered");
        assert!(
            (option.left() - icon.left()).abs() <= px(8.),
            "menu option is not aligned: {option:?} {icon:?}"
        );
        visual.simulate_keystrokes("escape");
        draw(visual);
    }
}

/// The narrow toolbar retains separate areas for activation and filtering; all three themes check the actual buttons rather than internal layout constants.
///
/// @author kongweiguang
#[gpui_kit::test]
fn launcher_and_history_controls_fit_narrow_tool_panels(app: &mut TestAppContext) {
    let (_, _, panel, _, visual) = fixture(app);
    for (mode, appearance) in [
        (ThemeMode::Light, WindowAppearance::Light),
        (ThemeMode::Dark, WindowAppearance::Dark),
        (ThemeMode::System, WindowAppearance::Dark),
    ] {
        apply_theme(&panel, visual, mode, appearance);
        for width in [240., 320., 360.] {
            visual.simulate_resize(size(px(width), px(700.)));
            draw(visual);
            let picker = visual
                .debug_bounds("rr-agent-picker")
                .expect("launcher selector rendered");
            let start = button_bounds(visual, "agents-launcher-start");
            let refresh = button_bounds(visual, "agents-history-refresh");
            let current = button_bounds(visual, "agents-history-current");
            let all = button_bounds(visual, "agents-history-all");
            assert!(
                picker.right() <= start.left() + px(0.5) && start.right() <= px(width) + px(0.5),
                "launcher controls overlap or escape {width}: {picker:?} {start:?}"
            );
            assert!(
                refresh.right() <= current.left() + px(0.5)
                    && current.right() <= all.left() + px(0.5)
                    && all.right() <= px(width) + px(0.5),
                "history controls overlap or escape {width}: {refresh:?} {current:?} {all:?}"
            );
            visual.update(|window, _| {
                let id: ElementId = "agents-launcher-start".into();
                let start = gpui_kit::base::test_support::find(window, &[], &id)
                    .expect("launcher start accessible node");
                assert!(matches!(start.label(), Some("启动 Agent" | "Start Agent")));
            });
        }
    }
}

/// The split pane switching only updates the preferred candidates: no rereading of history, no resetting of filters, and no renaming of drafts. However, any actual changes to the scope will still be refreshed.
///
/// @author kongweiguang
#[gpui_kit::test]
fn candidate_change_updates_target_without_reloading_history(app: &mut TestAppContext) {
    let (runtime, service, panel, id, visual) = fixture(app);

    click(visual, "agents-history-all");
    pump(&runtime, visual);
    let loads_after_filter = service.history_loads();
    visual.update(|_, app| {
        assert_eq!(panel.read(app).history_mode, AgentHistoryMode::All);
        assert!(loads_after_filter >= 2, "filter switch must reload history");
    });

    let rename = format!("agent-session-rename-{}", id.as_str());
    click(visual, &rename);
    let rename_before = visual.update(|_, app| panel.read(app).rename_target.clone());
    assert!(rename_before.is_some(), "rename editor must be open");

    let candidate = switched_target_candidate();
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.set_target_candidate(Some(candidate), cx);
            panel.set_target_summary(Some("Another terminal".to_owned()), cx);
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert_eq!(
            service.history_loads(),
            loads_after_filter,
            "candidate changes must not reload history"
        );
        assert!(!panel.loading);
        assert!(panel.sessions_verified);
        assert_eq!(panel.history_mode, AgentHistoryMode::All);
        assert_eq!(panel.rename_target, rename_before);
    });

    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.set_scope(
                AgentSessionScope::Tab {
                    tab_id: TabId::new(),
                },
                cx,
            );
        });
    });
    pump(&runtime, visual);
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert_eq!(
            service.history_loads(),
            loads_after_filter + 1,
            "real filter scope changes must still reload history"
        );
        assert_eq!(panel.history_mode, AgentHistoryMode::CurrentTarget);
    });
}

/// When a session is already running, the "entry" still creates a new session. The old session is not selected, nor is it restored or re-bound.
///
/// @author kongweiguang
#[gpui_kit::test]
fn entry_always_creates_a_new_chat(app: &mut TestAppContext) {
    let (runtime, service, panel, id, visual) = fixture(app);

    click(visual, "agents-launcher-start");
    pump(&runtime, visual);
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert!(panel.selected_agent.is_none());
        assert_eq!(service.unsupported_operation_count("create"), 1);
        assert_eq!(service.unsupported_operation_count("resume"), 0);
        assert_eq!(
            service.unsupported_operation_count("bind_preferred_target"),
            0
        );
    });

    // Historical sessions can still be explicitly continued within the same running session, without requiring a second creation.
    click(visual, &format!("agent-session-continue-{}", id.as_str()));
    draw(visual);
    visual.update(|_, app| {
        assert_eq!(panel.read(app).selected_agent.as_ref(), Some(&id));
        assert_eq!(service.unsupported_operation_count("create"), 1);
    });
}

/// The number of historical items and the filtering options cannot be changed; three items are fixed, and the fourth item remains within the internal scrolling range.
///
/// @author kongweiguang
#[gpui_kit::test]
fn landing_entry_stays_fixed_across_history_counts_and_three_rows_scroll(app: &mut TestAppContext) {
    let _style_guard = lock_global_style();
    let (_runtime, _service, panel, _id, visual) = fixture(app);
    for (rem, height) in [(16., 700.), (32., 1400.)] {
        set_rem(visual, rem);
        visual.simulate_resize(size(px(360.), px(height)));
        draw(visual);
        assert_history_anchor_and_three_row_viewport(&panel, visual, rem);
    }
}

/// It is specified that the entry/caption/viewport anchors under the rem value remain constant,
/// regardless of the number of items. Additionally, three anchors must be fully displayed, while
/// the fourth anchor should be located outside the internal scrolling range. The rem value will
/// affect the height of p_2/gap_1/button. Therefore, it’s necessary to adjust these values
/// separately, rather than using the default rem16 value for rem2.
///
/// @author kongweiguang
fn assert_history_anchor_and_three_row_viewport(
    panel: &Entity<AgentsPanel>,
    visual: &mut VisualTestContext,
    rem: f32,
) {
    let mut baseline: Option<(f32, f32, f32, f32)> = None;
    let mut list_width: Option<f32> = None;
    // Just comparing the width of the outer list isn’t sufficient to determine whether there’s any
    // backflow from step 3 to step 4. The actual x/width values of titles, operation slots, and
    // metadata must be consistent across all slots. Otherwise, gaps or changes in state could cause
    // the content to be pushed horizontally.
    let mut row_geometry: Option<[f32; 10]> = None;
    for count in [0, 1, 2, 3, 6, 8] {
        set_history_count(panel, visual, count);
        let entry = button_bounds(visual, "agents-launcher-start");
        let picker = visual
            .debug_bounds("rr-agent-picker")
            .expect("launcher picker");
        let heading = visual
            .debug_bounds("rr-agent-history-heading")
            .expect("history heading");
        let body = visual
            .debug_bounds("rr-agent-history-body")
            .expect("history body");
        let current = (
            entry.top().as_f32(),
            picker.top().as_f32(),
            heading.top().as_f32(),
            body.top().as_f32(),
        );
        if let Some(base) = baseline {
            assert!(
                (base.0 - current.0).abs() <= 0.5
                    && (base.1 - current.1).abs() <= 0.5
                    && (base.2 - current.2).abs() <= 0.5
                    && (base.3 - current.3).abs() <= 0.5,
                "history count {count} moved the landing anchor: {base:?} vs {current:?}"
            );
        } else {
            baseline = Some(current);
        }

        let ids = visible_history_ids(panel, visual);
        assert_eq!(ids.len(), count);
        if count == 0 {
            assert!(
                visual.debug_bounds("rr-agent-history-list").is_none(),
                "zero history must not render a fake list"
            );
            assert!(
                visual.debug_bounds("rr-agent-empty-state").is_some(),
                "zero history keeps the reserved viewport empty state"
            );
            continue;
        }
        let list = visual
            .debug_bounds("rr-agent-history-list")
            .expect("history list");
        // All elements share the same window width. The scrollbar gutter is always present. When the number of elements increases from 3 to 4, the horizontal spacing between elements remains unchanged.
        if let Some(base) = list_width {
            assert!(
                (base - list.size.width.as_f32()).abs() <= 0.5,
                "history count {count} changed the list width: {base} vs {}",
                list.size.width.as_f32()
            );
        } else {
            list_width = Some(list.size.width.as_f32());
        }
        if count >= 1 {
            let row = history_row_bounds(visual, &ids[0]);
            // The two-row list must be displayed significantly below the original three-column card layout. At the same time, the clickable height of the actual buttons/input fields should be maintained as before.
            assert!(
                row.size.height >= px(rem * 4.0) && row.size.height <= px(rem * 4.5),
                "history row is not compact at rem {rem}: {row:?}"
            );
            let title = visual
                .debug_bounds("rr-agent-history-title")
                .expect("history title");
            assert!(
                title.left() - row.left() <= px(rem * 0.5 + 1.0),
                "title must start at the row padding, not after a duplicate icon: {title:?} {row:?}"
            );
            let status = visual
                .debug_bounds("rr-agent-history-status")
                .expect("history status");
            // The status is displayed only in text format, with the line height being preserved. If there are any margins or strokes around the badge, this will exceed the allowed limit.
            assert!(
                status.size.height <= px(rem * 0.95 + 1.0),
                "status must be text-only at rem {rem}: {status:?}"
            );
            // The gutter on the right side must cover the entire width of the Kit scroll bar. When the thumb is used, the status text should not be covered by it.
            assert!(
                row.right() - status.right() >= px(15.5),
                "scrollbar gutter missing at rem {rem}: {status:?} {row:?}"
            );
            let rename =
                button_bounds(visual, &format!("agent-session-rename-{}", ids[0].as_str()));
            let delete =
                button_bounds(visual, &format!("agent-session-delete-{}", ids[0].as_str()));
            let metadata = visual
                .debug_bounds("rr-agent-history-metadata")
                .expect("history metadata");
            // The status can be omitted, but the metadata must not be reduced to zero width. The complete identity is still stored in the tooltip.
            assert!(
                metadata.size.width > px(0.5),
                "metadata budget collapsed at rem {rem}: {metadata:?} {status:?}"
            );
            assert!(
                metadata.right() <= status.left() + px(0.5),
                "metadata overlaps status at rem {rem}: {metadata:?} {status:?}"
            );
            let geometry = [
                title.left().as_f32(),
                title.size.width.as_f32(),
                rename.left().as_f32(),
                rename.size.width.as_f32(),
                delete.left().as_f32(),
                delete.size.width.as_f32(),
                metadata.left().as_f32(),
                metadata.size.width.as_f32(),
                status.left().as_f32(),
                status.size.width.as_f32(),
            ];
            if let Some(base) = row_geometry {
                for (index, (expected, actual)) in base.iter().zip(geometry.iter()).enumerate() {
                    assert!(
                        (expected - actual).abs() <= 0.5,
                        "history count {count} reflowed row slot {index} at rem {rem}: \
                         {expected} vs {actual}"
                    );
                }
            } else {
                row_geometry = Some(geometry);
            }
        }
        if count >= 3 {
            for id in ids.iter().take(3) {
                let row = history_row_bounds(visual, id);
                assert!(
                    row.top() >= list.top() - px(0.5) && row.bottom() <= list.bottom() + px(0.5),
                    "first three rows must be complete at {count}: {row:?} {list:?}"
                );
            }
            if count > 3 {
                let fourth_selector = format!("rr-agent-history-row-{}", ids[3].as_str());
                let fourth =
                    visual.update(|window, _| window.debug_selector_bounds(&fourth_selector));
                assert!(
                    fourth.is_none_or(|row| row.top() >= list.bottom() - px(1.5)),
                    "fourth row must stay below the fixed viewport: {fourth:?} {list:?}"
                );
            }
        }
    }

    // When scrolling from the last operation slot to the first one: The slot container only blocks
    // mouse clicks, but the scroll wheel must continue to pass through to the list. If
    // block_mouse_except_scroll blocks the scroll wheel incorrectly, the scroll will stop at the
    // top, and the last row will become inaccessible.
    set_history_count(panel, visual, 8);
    let entry_before = button_bounds(visual, "agents-launcher-start");
    let heading_before = visual
        .debug_bounds("rr-agent-history-heading")
        .expect("history heading before scroll");
    let list = visual
        .debug_bounds("rr-agent-history-list")
        .expect("history list before scroll");
    // The slot containers are selectors that repeat for each row. The debug_bounds function can
    // only access the last row (outside the viewport). Therefore, we use the real rename/delete
    // buttons of the first visible row to locate the gap between them. This gap is blocked by
    // block_mouse_except_scroll, but it still allows the wheel to pass through to the list.
    let first = visible_history_ids(panel, visual)
        .first()
        .expect("visible history id before scroll")
        .clone();
    let rename = button_bounds(visual, &format!("agent-session-rename-{}", first.as_str()));
    let delete = button_bounds(visual, &format!("agent-session-delete-{}", first.as_str()));
    let gap = point(
        px((rename.right().as_f32() + delete.left().as_f32()) / 2.0),
        rename.center().y,
    );
    visual.simulate_event(ScrollEvent {
        position: gap,
        delta: ScrollDelta::Pixels(point(px(0.), px(-10_000.))),
        ..Default::default()
    });
    draw(visual);
    let ids = visible_history_ids(panel, visual);
    let last = history_row_bounds(visual, ids.last().expect("last history id"));
    assert!(
        last.top() >= list.top() - px(0.5) && last.bottom() <= list.bottom() + px(1.5),
        "last history row must be fully reachable: {last:?} {list:?}"
    );
    assert_eq!(
        button_bounds(visual, "agents-launcher-start").top(),
        entry_before.top(),
        "scrolling history must not move the entry"
    );
    assert_eq!(
        visual
            .debug_bounds("rr-agent-history-heading")
            .expect("history heading after scroll")
            .top(),
        heading_before.top(),
        "scrolling history must not move the heading"
    );
}

/// Filtering operations such as 6->1->0, read errors, and row renaming all remain in the fixed history viewport. The location of the entry remains unchanged.
///
/// @author kongweiguang
#[gpui_kit::test]
fn history_filter_error_and_rename_keep_entry_fixed(app: &mut TestAppContext) {
    let _style_guard = lock_global_style();
    let (_runtime, _service, panel, _id, visual) = fixture(app);
    for (rem, height) in [(16., 700.), (32., 1400.)] {
        set_rem(visual, rem);
        visual.simulate_resize(size(px(360.), px(height)));
        draw(visual);
        assert_filter_error_and_rename_keep_entry_fixed(&panel, visual);
    }
}

/// Specifying “rem” for filtering, reading errors, and renaming lines does not involve any changes
/// to the entry itself. The buttons for normal/renaming operations, along with input fields,
/// metadata, and status text, must all be located within the same fixed line height. It’s important
/// to ensure that the child content doesn’t overflow beyond the boundaries of the row.
///
/// @author kongweiguang
fn assert_filter_error_and_rename_keep_entry_fixed(
    panel: &Entity<AgentsPanel>,
    visual: &mut VisualTestContext,
) {
    set_history_count(panel, visual, 6);
    let entry = button_bounds(visual, "agents-launcher-start");
    let heading = visual
        .debug_bounds("rr-agent-history-heading")
        .expect("history heading");
    for count in [1, 0] {
        set_history_count(panel, visual, count);
        assert_eq!(
            button_bounds(visual, "agents-launcher-start").top(),
            entry.top(),
            "filter to {count} moved the entry"
        );
        assert_eq!(
            visual
                .debug_bounds("rr-agent-history-heading")
                .expect("history heading")
                .top(),
            heading.top(),
            "filter to {count} moved the heading"
        );
    }

    set_history_count(panel, visual, 1);
    let id = visible_history_ids(panel, visual)[0].clone();
    let normal_row = history_row_bounds(visual, &id);
    for button in [
        format!("agent-session-rename-{}", id.as_str()),
        format!("agent-session-delete-{}", id.as_str()),
    ] {
        let bounds = button_bounds(visual, &button);
        assert!(
            bounds.top() >= normal_row.top() && bounds.bottom() <= normal_row.bottom(),
            "normal row action clipped: {button} {bounds:?} {normal_row:?}"
        );
    }
    for selector in ["rr-agent-history-metadata", "rr-agent-history-status"] {
        let bounds = visual.debug_bounds(selector).expect(selector);
        assert!(
            bounds.top() >= normal_row.top() && bounds.bottom() <= normal_row.bottom(),
            "normal row content clipped: {selector} {bounds:?} {normal_row:?}"
        );
    }

    click(visual, &format!("agent-session-rename-{}", id.as_str()));
    let rename_row = history_row_bounds(visual, &id);
    assert_eq!(
        rename_row.size.height, normal_row.size.height,
        "rename row must keep the normal row height"
    );
    for button in [
        format!("agent-session-save-{}", id.as_str()),
        format!("agent-session-cancel-{}", id.as_str()),
    ] {
        let bounds = button_bounds(visual, &button);
        assert!(
            bounds.top() >= rename_row.top() && bounds.bottom() <= rename_row.bottom(),
            "rename action clipped: {button} {bounds:?} {rename_row:?}"
        );
    }
    let input = visual
        .debug_bounds("rr-agent-rename-input")
        .expect("rename input");
    assert!(
        input.top() >= rename_row.top() && input.bottom() <= rename_row.bottom(),
        "rename input clipped: {input:?} {rename_row:?}"
    );
    for selector in ["rr-agent-history-metadata", "rr-agent-history-status"] {
        let bounds = visual.debug_bounds(selector).expect(selector);
        assert!(
            bounds.top() >= rename_row.top() && bounds.bottom() <= rename_row.bottom(),
            "rename row content clipped: {selector} {bounds:?} {rename_row:?}"
        );
    }
    click(visual, &format!("agent-session-cancel-{}", id.as_str()));

    let entry_before_error = button_bounds(visual, "agents-launcher-start");
    let heading_before_error = visual
        .debug_bounds("rr-agent-history-heading")
        .expect("history heading before error");
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.loading = false;
            panel.sessions_verified = false;
            panel.history_load_error = Some("isolated history read failed".to_owned());
            cx.notify();
        });
    });
    draw(visual);
    assert!(
        visual.debug_bounds("rr-agent-history-error").is_some(),
        "history read error must stay inside the reserved viewport"
    );
    button_bounds(visual, "agents-refresh");
    assert_eq!(
        button_bounds(visual, "agents-launcher-start").top(),
        entry_before_error.top(),
        "history read error moved the entry"
    );
    assert_eq!(
        visual
            .debug_bounds("rr-agent-history-heading")
            .expect("history heading during error")
            .top(),
        heading_before_error.top(),
        "history read error moved the heading"
    );

    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.sessions_verified = true;
            panel.history_load_error = None;
            cx.notify();
        });
    });
    draw(visual);
    assert_eq!(
        button_bounds(visual, "agents-launcher-start").top(),
        entry_before_error.top(),
        "retry clearing the error moved the entry"
    );
}

/// The entrance and the history section are vertically centered within the available height. The
/// three fixed history windows maintain the position of the entrance, while the extremely short
/// window still remains within the outer scroll area. The narrow sidebar does not overflow
/// horizontally.
///
/// @author kongweiguang
#[gpui_kit::test]
fn landing_group_is_centered_and_scrolls_when_tall(app: &mut TestAppContext) {
    let (_runtime, _service, _panel, _id, visual) = fixture(app);

    visual.simulate_resize(size(px(320.), px(900.)));
    draw(visual);
    let column = visual
        .debug_bounds("rr-agent-landing-column")
        .expect("landing column");
    let content = visual
        .debug_bounds("rr-agent-landing-scroll-content")
        .expect("scroll content");
    let top_gap = (column.top() - content.top()).as_f32();
    let bottom_gap = (content.bottom() - column.bottom()).as_f32();
    assert!(
        (top_gap - bottom_gap).abs() <= 1.,
        "landing group must be vertically centered: {top_gap} vs {bottom_gap}"
    );
    assert!(top_gap > 0., "centered group must not stick to the top");
    button_bounds(visual, "agents-launcher-start");

    visual.simulate_resize(size(px(240.), px(160.)));
    draw(visual);
    let scroll = visual
        .debug_bounds("rr-agent-landing-scroll")
        .expect("landing scroll viewport");
    let content = visual
        .debug_bounds("rr-agent-landing-scroll-content")
        .expect("scroll content");
    assert!(
        content.size.height > scroll.size.height,
        "tall content must exceed the scroll viewport: {content:?} {scroll:?}"
    );
    let column = visual
        .debug_bounds("rr-agent-landing-column")
        .expect("landing column");
    assert!(
        column.top() >= content.top() - px(0.5),
        "centered content must not clip the column top: {column:?} {content:?}"
    );
    assert!(
        column.left() >= px(0.) && column.right() <= px(240.) + px(0.5),
        "narrow column escaped the rail: {column:?}"
    );
    visual.simulate_event(ScrollEvent {
        position: scroll.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-10_000.))),
        ..Default::default()
    });
    draw(visual);
    let scrolled = visual
        .debug_bounds("rr-agent-landing-column")
        .expect("landing column after scroll");
    assert!(
        scrolled.top() < column.top(),
        "wheel must move the tall landing content: {column:?} {scrolled:?}"
    );
    assert!(
        scrolled.bottom() <= scroll.bottom() + px(0.5),
        "scroll range must reach the column bottom: {scrolled:?} {scroll:?}"
    );
}

/// The process-level locale is shared with the use cases that run concurrently within the same test
/// binary. These use cases read the current language during rendering and assertion phases, while
/// this use case requires switching between Chinese and English. The parent use case is only
/// responsible for starting the process, waiting for a specified time, and then reclaiming the
/// child process. It does not read or write the locale itself. The child process uses `--exact` to
/// execute the original use case, avoiding false positives when filtering is empty.
///
/// @author kongweiguang
#[test]
fn history_title_keeps_readable_width_in_narrow_rem_scaled_rows_isolated() {
    let test_name = exact_test_name("history_title_keeps_readable_width_in_narrow_rem_scaled_rows");
    // The data is stored in the temporary directory created for this purpose, rather than being
    // sent through a pipeline. Even if the child process cannot reclaim the resources, the reading
    // is still limited to bounded file reading. There is no need to use a separate thread for
    // reading, and it won’t be blocked due to buffer overflows in the pipeline. By using a
    // dedicated directory, it is also possible to avoid issues related to old logs remaining after
    // reusing PID values.
    let output_dir = child_output_dir();
    let stdout_path = output_dir.join("stdout.log");
    let stderr_path = output_dir.join("stderr.log");
    let stdout_file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stdout_path)
    {
        Ok(file) => file,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&output_dir);
            panic!("创建子进程 stdout 临时文件失败: {error}");
        }
    };
    let stderr_file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stderr_path)
    {
        Ok(file) => file,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&output_dir);
            panic!("创建子进程 stderr 临时文件失败: {error}");
        }
    };
    let mut child = match Command::new(std::env::current_exe().expect("当前测试程序"))
        .args(["--exact", test_name.as_str(), "--nocapture"])
        .env(LOCALE_LAYOUT_CHILD_ENV, "1")
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&output_dir);
            panic!("启动隔离语言布局子进程失败: {error}");
        }
    };
    let pid = child.id();
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                fail_isolated_child(&mut child, pid, "超时", None, &output_dir);
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                fail_isolated_child(&mut child, pid, "等待失败", Some(&error), &output_dir);
            }
        }
    };
    let stdout = read_child_file(&stdout_path);
    let stderr = read_child_file(&stderr_path);
    let _ = std::fs::remove_dir_all(&output_dir);
    assert!(
        status.success(),
        "隔离语言布局子进程失败: {status:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains(test_name.as_str()) && stdout.contains("1 passed"),
        "隔离子进程必须实际执行 1 个用例，不能因过滤为空假绿:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains(LOCALE_LAYOUT_CHILD_MARKER),
        "隔离子进程未完成双语布局断言:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

/// Sub-process sentinel: The real bilingual layout is only executed when the parent use case
/// injects through `Command.env`; in normal parallel execution, it directly returns to avoid
/// contaminating other use cases within the same binary with process-level locale settings.
///
/// @author kongweiguang
const LOCALE_LAYOUT_CHILD_ENV: &str = "KERMINAL_AGENT_LOCALE_LAYOUT_CHILD";

/// Sub-process completion marker: The parent use case uses it to ensure that the use case where `--exact` was triggered actually completed, rather than just exiting with a code of 0.
///
/// @author kongweiguang
const LOCALE_LAYOUT_CHILD_MARKER: &str = "KERMINAL_AGENT_LOCALE_LAYOUT_CHILD_OK";

/// The use case names in libtest do not contain the "crate" prefix. Therefore, the first part of
/// the "crate" name is removed from `module_path!()` to avoid silent mismatch issues with `--exact`
/// after module relocation.
///
/// @author kongweiguang
fn exact_test_name(test: &str) -> String {
    let module = module_path!();
    let (_, module) = module
        .split_once("::")
        .unwrap_or_else(|| panic!("测试模块路径缺少 crate 前缀: {module}"));
    format!("{module}::{test}")
}

/// Each time it runs, a temporary directory called `create_dir` is created. If the path already
/// exists, the operation fails, so PID reuse or pre-setting of logs with the same name will not be
/// interrupted. The directory name is generated by combining the PID, timestamp, and retry number,
/// to avoid collisions with existing directories at the same time.
///
/// @author kongweiguang
fn child_output_dir() -> std::path::PathBuf {
    let base = std::env::temp_dir();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    for attempt in 0..100 {
        let path = base.join(format!(
            "kerminal-agent-layout-{}-{stamp}-{attempt}",
            std::process::id()
        ));
        match std::fs::create_dir(&path) {
            Ok(()) => return path,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("创建子进程输出目录失败: {path:?}: {error}"),
        }
    }
    panic!("无法创建唯一的子进程输出目录: {base:?}");
}

/// Read the output file of the child process; if the reading fails, the original failure reason will not be overwritten, and the diagnostic information will be retained in a placeholder format.
///
/// @author kongweiguang
fn read_child_file(path: &Path) -> String {
    match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) => format!("<读取失败: {error}>"),
    }
}

/// If the timeout occurs or `try_wait` fails, only the child processes initiated by this process
/// will be reclaimed. First, `kill` is performed, and then within a fixed grace period, `try_wait`
/// is carried out. A failure of `kill` may indicate that the process has terminated, or it could be
/// due to reasons such as lack of permissions. However, this does not necessarily mean that the
/// process has indeed terminated. Here, the unbounded `wait` approach is not used. If the window
/// ends without confirmation, the pid, error, and unrecovered items will be explicitly reported,
/// and the output will be retained.
///
/// @author kongweiguang
fn fail_isolated_child(
    child: &mut Child,
    pid: u32,
    reason: &str,
    cause: Option<&std::io::Error>,
    output_dir: &Path,
) -> ! {
    let kill_error = child.kill().err();
    let grace_deadline = Instant::now() + Duration::from_secs(5);
    let mut reaped = None;
    let mut wait_error = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                reaped = Some(status);
                break;
            }
            Ok(None) if Instant::now() < grace_deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => break,
            Err(error) => {
                wait_error = Some(error);
                break;
            }
        }
    }
    let stdout = read_child_file(&output_dir.join("stdout.log"));
    let stderr = read_child_file(&output_dir.join("stderr.log"));
    let _ = std::fs::remove_dir_all(output_dir);
    let reclamation = match reaped {
        Some(status) => format!("已回收: {status:?}"),
        None => "未确认回收".to_owned(),
    };
    panic!(
        "隔离语言布局子进程{reason} (pid={pid}): cause={cause:?} kill={kill_error:?} \
         wait={wait_error:?} {reclamation}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

/// In the narrow column/rem2, the title is placed alongside the regular operations. The title
/// remains readable and does not overlap with the operations. The rename input and save/cancel
/// functions share the same line and the same right-side slot. The line height remains unchanged.
/// The dual-language layout is used for process-level locales, so it is only executed in isolated
/// processes initiated by parent use cases.
///
/// @author kongweiguang
#[gpui_kit::test]
fn history_title_keeps_readable_width_in_narrow_rem_scaled_rows(app: &mut TestAppContext) {
    // The process-level locale is shared with the use cases that run concurrently within the same
    // binary. During normal concurrent execution, the system directly returns results. Only the
    // isolated processes initiated by the parent use case will execute the actual bilingual layout.
    if std::env::var_os(LOCALE_LAYOUT_CHILD_ENV).is_none() {
        return;
    }
    let _style_guard = lock_global_style();
    let (_runtime, _service, panel, id, visual) = fixture(app);
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.sessions[0].session.title =
                "A long running agent session title that must remain readable".to_owned();
            cx.notify();
        });
    });
    // The landing content column itself has a maximum width of 320px. If the window width is
    // increased further under rem2, it will still remain within this limit. In a 240px window, the
    // available space under rem2 becomes only 120 logical pixels, which is less than the approved
    // minimum width of 240px for narrow columns. Therefore, readability cannot be guaranteed. The
    // width of the column is determined based on the actual content. Titles and other elements are
    // allocated 144px (or 72 logical pixels) of space as a fair allocation.
    for (width, rem, min_title) in [
        (320., 16., 160.),
        (240., 16., 100.),
        (480., 32., 140.),
        (640., 32., 140.),
    ] {
        set_rem(visual, rem);
        visual.simulate_resize(size(px(width), px(700.)));
        draw(visual);
        let title = visual
            .debug_bounds("rr-agent-history-title")
            .expect("history title row");
        assert!(
            title.size.width.as_f32() >= min_title,
            "title too narrow at {width}/{rem}: {title:?}"
        );
        // After the row height is set, it’s necessary to ensure that the sub-content remains within the same row. In rem2, both p_2/gap_1 and the icon button will be enlarged in size.
        let row = history_row_bounds(visual, &id);
        assert!(
            title.top() >= row.top() && title.bottom() <= row.bottom(),
            "title clipped at {width}/{rem}: {title:?} {row:?}"
        );
        let rename_bounds = button_bounds(visual, &format!("agent-session-rename-{}", id.as_str()));
        let delete_bounds = button_bounds(visual, &format!("agent-session-delete-{}", id.as_str()));
        assert!(
            title.right() <= rename_bounds.left() - px(1.),
            "title overlaps the action slot at {width}/{rem}: {title:?} {rename_bounds:?}"
        );
        for button in [
            format!("agent-session-rename-{}", id.as_str()),
            format!("agent-session-delete-{}", id.as_str()),
        ] {
            let bounds = button_bounds(visual, &button);
            assert!(
                bounds.left() >= px(0.) && bounds.right() <= px(width) + px(0.5),
                "action overflow at {width}/{rem}: {button} {bounds:?}"
            );
            assert!(
                bounds.top() >= row.top() && bounds.bottom() <= row.bottom(),
                "action clipped at {width}/{rem}: {button} {bounds:?} {row:?}"
            );
        }
        for selector in ["rr-agent-history-metadata", "rr-agent-history-status"] {
            let bounds = visual.debug_bounds(selector).expect(selector);
            assert!(
                bounds.top() >= row.top() && bounds.bottom() <= row.bottom(),
                "row content clipped at {width}/{rem}: {selector} {bounds:?} {row:?}"
            );
        }
        let metadata = visual
            .debug_bounds("rr-agent-history-metadata")
            .expect("history metadata");
        let status = visual
            .debug_bounds("rr-agent-history-status")
            .expect("history status");
        // The two sections on the second line must not overlap with each other. The status information should not be pushed to the next line or covered by other text elements.
        assert!(
            metadata.right() <= status.left() + px(0.5),
            "metadata overlaps status at {width}/{rem}: {metadata:?} {status:?}"
        );
        // Both the first line of the title and the two operations must be located entirely above the second line. They cannot overlap with other elements in the same line.
        let first_row_bottom = title
            .bottom()
            .max(rename_bounds.bottom())
            .max(delete_bounds.bottom());
        assert!(
            first_row_bottom <= metadata.top() + px(0.5),
            "first row overlaps the identity row at {width}/{rem}: {first_row_bottom} vs {metadata:?}"
        );
        assert!(
            status.size.height <= px(rem * 0.95 + 1.0),
            "status must stay text-only at {width}/{rem}: {status:?}"
        );
        assert!(
            row.right() - status.right() >= px(15.5),
            "scrollbar gutter missing at {width}/{rem}: {status:?} {row:?}"
        );
    }

    // By default, a fixture is considered to be in the “Running” state. The lifecycle_label field
    // will prioritize returning “Running” as the status value, thereby hiding the long-form
    // description of MetadataUnavailable. Here, we explicitly clear the terminal status, while
    // still keeping MetadataUnavailable as the status value. Additionally, no recovery action is
    // taken, allowing the status to reflect the actual long-form description. This approach also
    // preserves the option to rename the entry.
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.sessions[0].terminal = None;
            cx.notify();
        });
    });
    let original_language = crate::locale::current_language();
    // Both Chinese and English versions have been verified. The English phrase “Check recovery
    // metadata” is longer, which makes it easier for the metadata to be displayed within the narrow
    // column boundaries or beyond the edges of the window. 240px represents the starting point of
    // the narrow column at the default font size; rem2 uses a 480px window, corresponding to the
    // upper limit of the current content column at 320px.
    for (language, locale) in [
        (InterfaceLanguage::ZhCn, "zh-CN"),
        (InterfaceLanguage::EnUs, "en-US"),
    ] {
        crate::locale::apply_interface_language(language, "");
        for (width, rem) in [(240., 16.), (480., 32.)] {
            set_rem(visual, rem);
            visual.simulate_resize(size(px(width), px(700.)));
            draw(visual);
            let expected_status =
                crate::locale::text("恢复信息待检查", "Check recovery metadata").to_string();
            visual.update(|_, app| {
                assert_eq!(
                    lifecycle_label(&panel.read(app).sessions[0]),
                    expected_status,
                    "fixture must render the long lifecycle status at {width}/{rem} {locale}"
                );
            });
            let normal_row = history_row_bounds(visual, &id);
            let normal_rename =
                button_bounds(visual, &format!("agent-session-rename-{}", id.as_str()));
            let normal_delete =
                button_bounds(visual, &format!("agent-session-delete-{}", id.as_str()));
            let normal_metadata = visual
                .debug_bounds("rr-agent-history-metadata")
                .expect("normal metadata");
            let normal_status = visual
                .debug_bounds("rr-agent-history-status")
                .expect("normal status");
            // In the narrow column mode, the length of the status bar must be limited: Metadata should retain a non-zero budget, and the status should not extend beyond the border of the column.
            assert!(
                normal_metadata.size.width > px(0.5),
                "normal metadata collapsed at {width}/{rem} {locale}: {normal_metadata:?} {normal_status:?}"
            );
            assert!(
                normal_metadata.right() <= normal_status.left() + px(0.5),
                "normal metadata overlaps status at {width}/{rem} {locale}: {normal_metadata:?} {normal_status:?}"
            );
            assert!(
                normal_status.top() >= normal_row.top()
                    && normal_status.bottom() <= normal_row.bottom(),
                "normal status clipped at {width}/{rem} {locale}: {normal_status:?} {normal_row:?}"
            );
            assert!(
                normal_row.right() - normal_status.right() >= px(15.5),
                "normal status crosses the scrollbar gutter at {width}/{rem} {locale}: {normal_status:?} {normal_row:?}"
            );
            click(visual, &format!("agent-session-rename-{}", id.as_str()));
            draw(visual);
            let rename_row = history_row_bounds(visual, &id);
            assert_eq!(
                rename_row.size.height, normal_row.size.height,
                "rename row must keep the normal row height at {width}/{rem} {locale}: {rename_row:?} {normal_row:?}"
            );
            let rename_metadata = visual
                .debug_bounds("rr-agent-history-metadata")
                .expect("rename metadata");
            let rename_status = visual
                .debug_bounds("rr-agent-history-status")
                .expect("rename status");
            // The second line in the “rename” state still retains its original status. The long status also cannot cause the metadata to become too narrow or exceed the boundaries defined by the gutter.
            assert!(
                rename_metadata.size.width > px(0.5),
                "rename metadata collapsed at {width}/{rem} {locale}: {rename_metadata:?} {rename_status:?}"
            );
            assert!(
                rename_metadata.right() <= rename_status.left() + px(0.5),
                "rename metadata overlaps status at {width}/{rem} {locale}: {rename_metadata:?} {rename_status:?}"
            );
            assert!(
                rename_status.top() >= rename_row.top()
                    && rename_status.bottom() <= rename_row.bottom(),
                "rename status clipped at {width}/{rem} {locale}: {rename_status:?} {rename_row:?}"
            );
            assert!(
                rename_row.right() - rename_status.right() >= px(15.5),
                "rename status crosses the scrollbar gutter at {width}/{rem} {locale}: {rename_status:?} {rename_row:?}"
            );
            let input = visual
                .debug_bounds("rr-agent-rename-input")
                .expect("rename input");
            assert!(
                input.size.width.as_f32() >= 60.,
                "rename input too narrow at {width}/{rem} {locale}: {input:?}"
            );
            assert!(
                input.top() >= rename_row.top() && input.bottom() <= rename_row.bottom(),
                "rename input clipped at {width}/{rem} {locale}: {input:?} {rename_row:?}"
            );
            let save = button_bounds(visual, &format!("agent-session-save-{}", id.as_str()));
            let cancel = button_bounds(visual, &format!("agent-session-cancel-{}", id.as_str()));
            // In the rename state, the input fields on the first line and the save/cancel option
            // must also be located entirely above the second line. The content of the first line
            // should not be pushed into the identity row due to long status or narrow columns.
            let rename_first_row_bottom = input.bottom().max(save.bottom()).max(cancel.bottom());
            assert!(
                rename_first_row_bottom <= rename_metadata.top() + px(0.5),
                "rename first row overlaps the identity row at {width}/{rem} {locale}: \
                 {rename_first_row_bottom} vs {rename_metadata:?}"
            );
            assert!(
                input.right() <= save.left() - px(1.),
                "rename input overlaps save action at {width}/{rem} {locale}: {input:?} {save:?}"
            );
            // In the normal state, renaming/deleting operations must be performed in the same right-side slot as saving/canceling operations. Switching between these states does not cause any horizontal movement.
            assert!(
                (save.left() - normal_rename.left()).abs() <= px(0.5)
                    && (save.size.width - normal_rename.size.width).abs() <= px(0.5),
                "save must reuse the rename slot at {width}/{rem} {locale}: {save:?} {normal_rename:?}"
            );
            assert!(
                (cancel.left() - normal_delete.left()).abs() <= px(0.5)
                    && (cancel.size.width - normal_delete.size.width).abs() <= px(0.5),
                "cancel must reuse the delete slot at {width}/{rem} {locale}: {cancel:?} {normal_delete:?}"
            );
            for button in [
                format!("agent-session-save-{}", id.as_str()),
                format!("agent-session-cancel-{}", id.as_str()),
            ] {
                let bounds = button_bounds(visual, &button);
                assert!(
                    bounds.top() >= rename_row.top() && bounds.bottom() <= rename_row.bottom(),
                    "rename action clipped at {width}/{rem} {locale}: {button} {bounds:?} {rename_row:?}"
                );
            }
            for selector in ["rr-agent-history-metadata", "rr-agent-history-status"] {
                let bounds = visual.debug_bounds(selector).expect(selector);
                assert!(
                    bounds.top() >= rename_row.top() && bounds.bottom() <= rename_row.bottom(),
                    "rename row content clipped at {width}/{rem} {locale}: {selector} {bounds:?} {rename_row:?}"
                );
            }
            click(visual, &format!("agent-session-cancel-{}", id.as_str()));
            draw(visual);
        }
    }
    let restore_pref = match original_language {
        crate::locale::UiLanguage::ZhCn => InterfaceLanguage::ZhCn,
        crate::locale::UiLanguage::EnUs => InterfaceLanguage::EnUs,
    };
    crate::locale::apply_interface_language(restore_pref, "");
    // The completion marker is only output after all assertions are passed. The parent use case thus distinguishes between "actual execution" and "filtered to empty".
    println!("{}", LOCALE_LAYOUT_CHILD_MARKER);
}

/// When there is recoverable history, the "enter" operation still only creates a new session. No completed records are restored, and no temporary selections are made.
///
/// @author kongweiguang
#[gpui_kit::test]
fn entry_with_resumable_history_creates_directly(app: &mut TestAppContext) {
    let (runtime, service, panel, _id, visual) = fixture(app);
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.sessions[0].terminal.as_mut().unwrap().lifecycle = SessionLifecycle::Exited;
            panel.sessions[0].resume_capability = AgentResumeCapability::Supported;
            cx.notify();
        });
    });
    click(visual, "agents-launcher-start");
    pump(&runtime, visual);
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert_eq!(service.unsupported_operation_count("create"), 1);
        assert_eq!(service.unsupported_operation_count("resume"), 0);
        assert!(panel.selected_agent.is_none());
    });
}

/// Only when the transaction is in the Pending/Unknown state, entering the system will still create
/// a new session. Unresolved transactions are retained in the history for verification purposes,
/// and do not automatically recover, replay, or be bound to any other sessions.
///
/// @author kongweiguang
#[gpui_kit::test]
fn entry_with_pending_recovery_still_creates_without_replay(app: &mut TestAppContext) {
    let (runtime, service, panel, _id, visual) = fixture(app);
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.sessions[0].terminal.as_mut().unwrap().lifecycle = SessionLifecycle::Exited;
            cx.notify();
        });
    });
    for status in [
        AgentResumeRecoveryStatus::Pending,
        AgentResumeRecoveryStatus::Unknown,
    ] {
        visual.update(|_, app| {
            panel.update(app, |panel, cx| {
                panel.sessions[0].resume_recovery = Some(AgentResumeRecovery {
                    terminal_session_id: SessionId::new(),
                    status,
                });
                cx.notify();
            });
        });
        let creates_before = service.unsupported_operation_count("create");
        click(visual, "agents-launcher-start");
        pump(&runtime, visual);
        visual.update(|_, app| {
            let panel = panel.read(app);
            assert!(panel.selected_agent.is_none());
            assert_eq!(
                service.unsupported_operation_count("create"),
                creates_before + 1
            );
            assert_eq!(service.unsupported_operation_count("resume"), 0);
            assert_eq!(
                service.unsupported_operation_count("bind_preferred_target"),
                0
            );
            assert!(
                panel.sessions[0].resume_recovery.is_some(),
                "the pending recovery must remain available for history reconciliation"
            );
        });
    }
}

/// When a launcher/scope has both “Running” and “Pending” statuses at the same time, “Enter” will
/// only create the task, without resuming or replaying it. Additionally, new tasks will not be
/// created due to unresolved transactions blocking the task execution.
///
/// @author kongweiguang
#[gpui_kit::test]
fn entry_with_running_and_pending_only_creates(app: &mut TestAppContext) {
    let (runtime, service, panel, _id, visual) = fixture(app);
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            let mut pending = panel.sessions[0].clone();
            pending.session.agent_session_id = AgentSessionId::new();
            pending.session.title = "Pending".to_owned();
            pending.terminal = None;
            pending.resume_recovery = Some(AgentResumeRecovery {
                terminal_session_id: SessionId::new(),
                status: AgentResumeRecoveryStatus::Pending,
            });
            panel.sessions.push(pending);
            cx.notify();
        });
    });

    click(visual, "agents-launcher-start");
    pump(&runtime, visual);
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert!(panel.selected_agent.is_none());
        assert_eq!(service.unsupported_operation_count("create"), 1);
        assert_eq!(service.unsupported_operation_count("resume"), 0);
        assert_eq!(
            service.unsupported_operation_count("bind_preferred_target"),
            0
        );
    });
}

/// The selected session is applied when the baseline remains unchanged, provided that the lifecycle selection is successful (e.g., historical recoveries are successful).
///
/// @author kongweiguang
#[gpui_kit::test]
fn lifecycle_success_selection_applies_selected_agent(app: &mut TestAppContext) {
    let (_, _service, panel, id, visual) = fixture(app);
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            let view = panel.sessions[0].clone();
            panel.apply_lifecycle_success_selection(&id, &None, &view, true);
            cx.notify();
        });
    });
    draw(visual);
    visual.update(|_, app| assert_eq!(panel.read(app).selected_agent.as_ref(), Some(&id)));
}

/// The re-mount of the keep-alive tag only refreshes the topic, color palette, candidates, and summary projections. It does not reread the history, nor reset the filters, rename the drafts, or change the current session selection.
///
/// @author kongweiguang
#[gpui_kit::test]
fn kept_alive_tab_remount_updates_only_projection(app: &mut TestAppContext) {
    let (runtime, service, panel, id, visual) = fixture(app);

    click(visual, "agents-history-all");
    pump(&runtime, visual);
    let rename = format!("agent-session-rename-{}", id.as_str());
    click(visual, &rename);

    // Selecting a session will switch to the terminal view. Therefore, you need to open the renamed draft first and then restore the selection before you can observe both types of non-default states simultaneously.
    visual.update(|_, app| {
        panel.update(app, |panel, cx| panel.select_agent(id.clone(), cx));
    });
    draw(visual);

    let (loads_before, rename_before) = visual.update(|_, app| {
        let panel = panel.read(app);
        assert_eq!(panel.history_mode, AgentHistoryMode::All);
        assert_eq!(panel.selected_agent_session_id(), Some(id.clone()));
        let rename_before = panel.rename_target.clone();
        assert!(rename_before.is_some(), "rename editor must be open");
        (service.history_loads(), rename_before)
    });

    let candidate = switched_target_candidate();
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.set_theme_mode(ThemeMode::Dark, cx);
            panel.set_terminal_palette(TerminalPalette::default(), cx);
            panel.set_target_candidate(Some(candidate.clone()), cx);
            panel.set_target_summary(Some("Another terminal".to_owned()), cx);
        });
    });
    pump(&runtime, visual);

    visual.update(|_, app| {
        let panel = panel.read(app);
        assert_eq!(
            service.history_loads(),
            loads_before,
            "re-mounting a retained tab must not reload history"
        );
        assert_eq!(panel.history_mode, AgentHistoryMode::All);
        assert_eq!(panel.rename_target, rename_before);
        assert_eq!(panel.selected_agent_session_id(), Some(id.clone()));
        assert_eq!(panel.theme_mode, ThemeMode::Dark);
        assert_eq!(panel.terminal_palette, Some(TerminalPalette::default()));
        assert_eq!(panel.candidate.as_ref(), Some(&candidate));
        assert_eq!(panel.target_summary.as_deref(), Some("Another terminal"));
    });
}

/// When renaming a historical session, if there is no modification, the escape key should cancel the draft, without interfering with the session or retaining the list projection.
///
/// @author kongweiguang
#[gpui_kit::test]
fn rename_escape_cancels_inline_edit_without_leaving_landing(app: &mut TestAppContext) {
    let (_runtime, _service, panel, id, visual) = fixture(app);
    let rename = format!("agent-session-rename-{}", id.as_str());
    click(visual, &rename);
    visual.update(|_, app| {
        assert!(panel.read(app).rename_target.is_some());
    });

    visual.simulate_keystrokes("escape");
    draw(visual);
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert!(
            panel.rename_target.is_none(),
            "unmodified Escape must cancel inline rename"
        );
        assert!(panel.selected_agent.is_none());
    });
}

/// When an error message appears on the entry page, do not push the center of the entry baseline; clear the old status of the entry page when transitioning to the running session.
///
/// @author kongweiguang
#[gpui_kit::test]
fn landing_status_overlay_does_not_shift_centered_entry_anchor(app: &mut TestAppContext) {
    let (_runtime, _service, panel, id, visual) = fixture(app);
    visual.simulate_resize(size(px(360.), px(700.)));
    draw(visual);
    let entry_before = button_bounds(visual, "agents-launcher-start");
    let heading_before = visual
        .debug_bounds("rr-agent-history-heading")
        .expect("history heading");

    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.status = Some("Transient error feedback on landing".to_owned());
            cx.notify();
        });
    });
    draw(visual);

    let entry_after = button_bounds(visual, "agents-launcher-start");
    let heading_after = visual
        .debug_bounds("rr-agent-history-heading")
        .expect("history heading after status");
    assert!(
        (entry_after.top() - entry_before.top()).abs() <= px(0.5),
        "landing status bar shifted entry: {entry_before:?} vs {entry_after:?}"
    );
    assert!(
        (heading_after.top() - heading_before.top()).abs() <= px(0.5),
        "landing status bar shifted heading: {heading_before:?} vs {heading_after:?}"
    );

    visual.update(|_, app| {
        panel.update(app, |panel, cx| panel.select_agent(id.clone(), cx));
    });
    draw(visual);
    visual.update(|_, app| {
        assert!(
            panel.read(app).status.is_none(),
            "entering a session must clear stale landing status"
        );
    });
}

/// For sessions that have been exited but still support continuation, a "Continue" button is directly provided in the top bar during operation. Terminal failures are only indicated by the status bar at the top bar, without duplicate rendering.
///
/// @author kongweiguang
#[gpui_kit::test]
fn running_header_shows_resume_and_single_terminal_error(app: &mut TestAppContext) {
    let (_runtime, _service, panel, id, visual) = fixture(app);
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.sessions[0].terminal.as_mut().unwrap().lifecycle = SessionLifecycle::Exited;
            panel.sessions[0].resume_capability = AgentResumeCapability::Supported;
            panel.select_agent(id.clone(), cx);
            panel.report_terminal_failure(&id, "runtime read failed".to_owned(), cx);
        });
    });
    draw(visual);

    button_bounds(visual, "agents-header-resume");
    assert!(
        visual
            .debug_bounds("rr-agent-terminal-status-row")
            .is_some(),
        "running header status row must show terminal failure"
    );
    visual.update(|window, _| {
        let duplicate_id: ElementId = "agents-terminal-feedback".into();
        assert!(
            gpui_kit::base::test_support::find(window, &[], &duplicate_id).is_none(),
            "terminal failure must not be rendered twice in running header"
        );
    });
}

/// The “Rebind Now” button appears only when there are active candidates that differ from the currently bound candidate. It hides when the targets are the same, to avoid causing confusion.
///
/// @author kongweiguang
#[gpui_kit::test]
fn running_header_rebind_only_appears_for_different_live_candidate(app: &mut TestAppContext) {
    let (_runtime, _service, panel, id, visual) = fixture(app);
    visual.update(|_, app| {
        panel.update(app, |panel, cx| panel.select_agent(id.clone(), cx));
    });
    draw(visual);
    visual.update(|window, _| {
        let rebind_id: ElementId = "agents-header-rebind".into();
        assert!(gpui_kit::base::test_support::find(window, &[], &rebind_id).is_none());
    });

    let candidate = switched_target_candidate();
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.set_target_candidate(Some(candidate.clone()), cx);
        });
    });
    draw(visual);
    button_bounds(visual, "agents-header-rebind");

    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.sessions[0].session.target = Some(candidate.binding.clone());
            cx.notify();
        });
    });
    draw(visual);
    visual.update(|window, _| {
        let rebind_id: ElementId = "agents-header-rebind".into();
        assert!(
            gpui_kit::base::test_support::find(window, &[], &rebind_id).is_none(),
            "rebind button must hide when already bound to the same live candidate"
        );
    });
}

/// The recently sent history is folded by default when previewing, and it supports being expanded or cleared to avoid occupying too much space in the right rail.
///
/// @author kongweiguang
#[gpui_kit::test]
fn send_history_is_collapsed_by_default_and_clearable(app: &mut TestAppContext) {
    let (_runtime, _service, panel, id, visual) = fixture(app);
    visual.update(|_, app| {
        panel.update(app, |panel, cx| {
            panel.set_pending_send_state(
                None,
                None,
                vec![crate::features::agents::AgentSendHistoryMetadata {
                    agent_session_id: id.clone(),
                    byte_length: 12,
                    created_at: "12:00:00".to_owned(),
                    outcome: crate::features::agents::AgentSendOutcome::Sent,
                    request_id: "req-1".to_owned(),
                    source_label: "Local terminal".to_owned(),
                }],
                cx,
            );
        });
    });
    draw(visual);

    visual.update(|_, app| {
        assert!(!panel.read(app).send_history_expanded);
    });
    click(visual, "agents-send-history-toggle");
    visual.update(|_, app| {
        assert!(panel.read(app).send_history_expanded);
    });
    click(visual, "agents-send-history-clear");
    visual.update(|_, app| {
        let panel = panel.read(app);
        assert!(panel.visible_send_history().is_empty());
        assert!(!panel.send_history_expanded);
    });
}
