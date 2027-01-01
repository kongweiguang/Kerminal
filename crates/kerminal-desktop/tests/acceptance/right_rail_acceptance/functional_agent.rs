//! Verify the isolated Custom CLI create, continue, rename, output, and archive loop in the Agent right rail.
//!
//! @author kongweiguang

use std::{
    collections::BTreeSet,
    error::Error,
    ffi::OsString,
    fmt::{self, Display, Formatter},
    fs,
    io::{self},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use gpui_kit::{
    AnyWindowHandle, AsyncApp, Bounds, Entity, InputEvent, Pixels, ScrollDelta, ScrollEvent,
    TouchPhase, point, px,
};
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    agents::AgentSessionView,
    preferences::ThemeMode,
    sessions::{
        CreateSessionRequest, RenderSnapshotRequest, SessionDeadline, SessionFilter,
        SessionRuntimeMetadata, TerminalInputEvent,
    },
};
use kerminal_domain::{
    agents::{AgentSessionStatus, AgentTargetBinding},
    identity::{AgentSessionId, HostId, PaneId, SessionId, TabId},
    sessions::{LocalSessionTarget, SessionLifecycle, SessionOwner, SessionTarget, TerminalSize},
};
use kerminal_terminal::snapshot::RenderSnapshot;
use kerminal_ui::{AppServices, RootView};

use super::{
    ToolRailToolId, frame_signature, frame_signature_visible,
    functional::{FunctionalRecord, checkpoint, checkpoint_visible, poll_root},
};

/// Continuity acceptance targets: SSH fixture or this round's fresh local template terminal. Both use the same production Root, AgentsPanel,
/// and session lifecycle, differing only in target binding validation; local mode reads no manifest, vault, key, or remote services.
///
/// @author kongweiguang
#[derive(Clone, Copy)]
enum ContinuityTarget<'a> {
    Fixture(&'a HostId),
    Local,
}

impl<'a> ContinuityTarget<'a> {
    /// Only for error messages to distinguish target source; does not affect production action selection.
    ///
    /// @author kongweiguang
    fn label(self) -> &'static str {
        match self {
            Self::Fixture(_) => "fixture SSH",
            Self::Local => "local",
        }
    }
}

/// Real local session identity created by this round's flow. session ID proves registry identity, and process_id proves the same PTY
/// process was not impersonated by a same-named session rebuilt after closing; when both are missing, identity continuity cannot be claimed.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
struct ContinuitySessionIdentity {
    session_id: SessionId,
    process_id: Option<u32>,
    lifecycle: SessionLifecycle,
}

/// Session identities actually created or discovered by this round's continuity flow. Both abnormal and successful cleanup reclaim only by these IDs,
/// not batch-closing by Tab owner, avoiding harming fixtures or existing user sessions; after A2 succeeds, clear pending reclaim IDs
/// while keeping pre-close identity evidence for later B to verify "not reusing A2".
///
/// @author kongweiguang
#[derive(Default)]
struct ContinuityResources {
    launcher_key: Option<String>,
    agent_session_id: Option<AgentSessionId>,
    agent_terminal_session_id: Option<SessionId>,
    a1_session_id: Option<SessionId>,
    a1_pane_id: Option<PaneId>,
    a2_session_id: Option<SessionId>,
    a2_closed_identity: Option<ContinuitySessionIdentity>,
    b_session_id: Option<SessionId>,
    /// Additional Agent sessions created by the entry's explicit new or "no Running" direct-new; archived and closed by exact identity
    /// like the main Agent, avoiding leaving a second running CLI after acceptance.
    extra_agent_sessions: Vec<(AgentSessionId, SessionId)>,
    /// Stage where the production create request was sent but the unique session identity is not yet read back. Reclaim cannot scan by Tab/owner here,
    /// and failure reports must state that this window relies only on composition root shutdown and private Job fallback.
    pending_creation: Option<&'static str>,
}

impl ContinuityResources {
    /// The cleanup set for ordinary local PTYs excludes Agent PTYs, which the Agent reclaim flow handles separately by launcher/terminal
    /// identity, avoiding the same PTY being closed twice by two paths.
    ///
    /// @author kongweiguang
    fn local_terminal_session_ids(&self) -> Vec<SessionId> {
        self.collect_session_ids([&self.a1_session_id, &self.a2_session_id, &self.b_session_id])
    }

    /// The success path must prove both the Agent PTY and the flow-created local PTY converged; missing IDs are not guessed,
    /// and already-reclaimed A2 keeps only identity evidence and no longer enters the reclaim set, so this returns only resources with pending identities.
    ///
    /// @author kongweiguang
    fn all_terminal_session_ids(&self) -> Vec<SessionId> {
        let mut ids = self
            .collect_session_ids([
                &self.agent_terminal_session_id,
                &self.a1_session_id,
                &self.a2_session_id,
                &self.b_session_id,
            ])
            .into_iter()
            .collect::<BTreeSet<_>>();
        ids.extend(
            self.extra_agent_sessions
                .iter()
                .map(|(_, terminal_session_id)| terminal_session_id.clone()),
        );
        ids.into_iter().collect()
    }

    /// Session IDs may be recorded repeatedly in abnormal phases; deduplicate before passing to close_until to keep cleanup order stable.
    ///
    /// @author kongweiguang
    fn collect_session_ids<const N: usize>(&self, ids: [&Option<SessionId>; N]) -> Vec<SessionId> {
        ids.into_iter()
            .flatten()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

/// Configure a networkless PowerShell marker CLI in the isolated output/config and complete lifecycle read-back through production AgentPanel.
///
/// @author kongweiguang
pub(super) async fn run(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &super::RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
) -> Result<(), Box<dyn Error>> {
    let fixture_tab_id = window.update(cx, |_, _, app| {
        root.read(app)
            .right_rail_acceptance_fixture_tab_id(&capture.fixture_host_id)
    })??;
    let result = run_agent_acceptance_flow(cx, root, window, capture, records).await;
    let restored = window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.restore_right_rail_acceptance_fixture_tab(&fixture_tab_id, window, root_cx)
        })
    })?;
    if !restored {
        let failure = result
            .as_ref()
            .err()
            .map(|error| format!("; Agent flow also failed: {error}"))
            .unwrap_or_default();
        return Err(io::Error::other(format!(
            "Could not restore the exact original fixture TabId {fixture_tab_id}{failure}"
        ))
        .into());
    }
    result
}

/// Runs the production Agent lifecycle while the outer driver retains responsibility for exact-tab restoration.
///
/// @author kongweiguang
async fn run_agent_acceptance_flow(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &super::RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
) -> Result<(), Box<dyn Error>> {
    let host_id = &capture.fixture_host_id;
    activate_agent_panel(cx, root, window, host_id).await?;

    let setup = window.update(cx, |_, _, app| {
        root.update(app, |root, root_cx| {
            root.configure_right_rail_acceptance_agent(host_id, root_cx)
        })
    })??;
    poll_root(
        cx,
        root,
        window,
        "Agent launcher CAS、validator 和 catalog 读回",
        |root, _, cx| {
            root.right_rail_acceptance_agent_launcher_ready(host_id, setup.launcher_id(), cx)
                .map(|ready| ready.then_some(()))
        },
    )
    .await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-custom-launcher-ready",
        "isolated_typed_preferences_cas_settings_validator_and_catalog_readback_confirmed",
    )
    .await?;

    let started = window.update(cx, |_, _, app| {
        root.update(app, |root, root_cx| {
            root.start_right_rail_acceptance_agent(host_id, setup.launcher_id(), root_cx)
        })
    })??;
    if !started {
        return Err(io::Error::other("Agent production create action did not start").into());
    }
    let custom_key = format!("custom:{}", setup.launcher_id());
    let created = wait_for_agent_view(
        cx,
        root,
        window,
        ContinuityTarget::Fixture(host_id),
        None,
        |view| {
            view.session
                .launcher_key
                .as_ref()
                .is_some_and(|key| key.as_str() == custom_key)
        },
        "new Custom Agent projection",
    )
    .await?;
    let agent_session_id = created.session.agent_session_id.clone();
    let created_terminal = wait_for_agent_view(
        cx,
        root,
        window,
        ContinuityTarget::Fixture(host_id),
        Some(&agent_session_id),
        |view| {
            view.terminal
                .as_ref()
                .is_some_and(|terminal| terminal.lifecycle == SessionLifecycle::Running)
        },
        "running Custom Agent PTY",
    )
    .await?;
    let terminal_session_id = created_terminal
        .terminal
        .as_ref()
        .map(|terminal| terminal.session_id.clone())
        .ok_or_else(|| io::Error::other("created Agent has no real terminal session"))?;
    let target_generation = created_terminal
        .session
        .target
        .as_ref()
        .map(|target| target.generation)
        .ok_or_else(|| io::Error::other("created Agent has no persisted target binding"))?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-created-running",
        "production_create_returned_custom_launcher_and_running_agent_owned_pty",
    )
    .await?;

    let continued = window.update(cx, |_, _, app| {
        root.update(app, |root, root_cx| {
            root.continue_right_rail_acceptance_agent(host_id, &agent_session_id, root_cx)
        })
    })??;
    if !continued {
        return Err(io::Error::other(
            "Agent production continue action did not accept the running session",
        )
        .into());
    }
    let continued_view = wait_for_agent_view(
        cx,
        root,
        window,
        ContinuityTarget::Fixture(host_id),
        Some(&agent_session_id),
        |view| {
            view.session
                .target
                .as_ref()
                .is_some_and(|target| target.generation > target_generation)
                && view.terminal.as_ref().is_some_and(|terminal| {
                    terminal.session_id == terminal_session_id
                        && terminal.lifecycle == SessionLifecycle::Running
                })
        },
        "explicit continue target-binding readback",
    )
    .await?;
    let continued_generation = continued_view
        .session
        .target
        .as_ref()
        .map(|target| target.generation)
        .ok_or_else(|| io::Error::other("continued Agent lost its target binding"))?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continued",
        "explicit_continue_advanced_target_generation_without_replacing_the_running_pty",
    )
    .await?;

    let renamed_title = format!("Acceptance {}", &setup.output_marker()[9..]);
    let rename_started = window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.rename_right_rail_acceptance_agent(
                host_id,
                &agent_session_id,
                renamed_title.clone(),
                window,
                root_cx,
            )
        })
    })??;
    if !rename_started {
        return Err(io::Error::other("Agent production rename action did not start").into());
    }
    wait_for_agent_view(
        cx,
        root,
        window,
        ContinuityTarget::Fixture(host_id),
        Some(&agent_session_id),
        |view| {
            view.session.title == renamed_title
                && view
                    .session
                    .target
                    .as_ref()
                    .is_some_and(|target| target.generation >= continued_generation)
        },
        "renamed Agent title CAS readback",
    )
    .await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-renamed",
        "same_agent_session_id_returned_the_renamed_title_after_production_readback",
    )
    .await?;

    let (lifecycle, terminal_text) = wait_for_agent_output(
        cx,
        root,
        window,
        ContinuityTarget::Fixture(host_id),
        &agent_session_id,
        &terminal_session_id,
        AgentOutputExpectation {
            marker: setup.output_marker(),
            lifecycle: SessionLifecycle::Exited,
        },
    )
    .await?;
    if lifecycle != SessionLifecycle::Exited || !terminal_text.contains(setup.output_marker()) {
        return Err(io::Error::other(
            "Agent terminal did not return the exact marker and Exited state",
        )
        .into());
    }
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-output-exited",
        "unique_marker_read_from_agent_renderer_snapshot_and_same_session_exited_normally",
    )
    .await?;

    poll_root(
        cx,
        root,
        window,
        "打开生产 Agent 删除确认",
        |root, window, cx| {
            if !root.right_rail_acceptance_agent_archive_confirmation_ready(
                host_id,
                &agent_session_id,
                cx,
            )? {
                root.archive_right_rail_acceptance_agent(host_id, &agent_session_id, window, cx)?;
            }
            root.right_rail_acceptance_agent_archive_confirmation_ready(
                host_id,
                &agent_session_id,
                cx,
            )
            .map(|ready| ready.then_some(()))
        },
    )
    .await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-delete-confirmation",
        "production_delete_confirmation_mounted_for_exact_agent_before_submission",
    )
    .await?;
    assert_agent_delete_geometry(cx, window)?;
    capture_agent_delete_themes(cx, root, window, capture, records).await?;
    poll_root(
        cx,
        root,
        window,
        "生产 Agent 删除确认提交",
        |root, window, cx| {
            root.archive_right_rail_acceptance_agent(host_id, &agent_session_id, window, cx)
                .map(|submitted| submitted.then_some(()))
        },
    )
    .await?;
    let archived_view = wait_for_agent_view(
        cx,
        root,
        window,
        ContinuityTarget::Fixture(host_id),
        Some(&agent_session_id),
        |view| view.session.status == AgentSessionStatus::Archived,
        "archived Agent history readback",
    )
    .await?;
    if archived_view.session.agent_session_id != agent_session_id
        || archived_view.session.title != renamed_title
    {
        return Err(io::Error::other(
            "Agent archive readback changed the accepted identity or title",
        )
        .into());
    }
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-archived",
        "production_archive_preserved_the_same_renamed_agent_history",
    )
    .await?;

    // Standard fixture flows keep their original boundaries; local continuity uses only the separate agent-only entry,
    // so no pwsh7, split-pane, or extra session preconditions may be appended here.
    Ok(())
}

/// Switch the app theme within the same production confirmation dialog, covering popup theme inheritance, then restore the functional round's dark baseline.
/// Does not modify the user's system theme; follow-system resolves only the isolated window's actual appearance.
///
/// @author kongweiguang
async fn capture_agent_delete_themes(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &super::RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
) -> Result<(), Box<dyn Error>> {
    for (mode, operation) in [
        (ThemeMode::Light, "agent-delete-confirmation-light"),
        (ThemeMode::System, "agent-delete-confirmation-system"),
        (ThemeMode::Dark, "agent-delete-confirmation-dark"),
    ] {
        window.update(cx, |_, _, app| {
            root.update(app, |root, cx| {
                root.set_right_rail_acceptance_theme(mode, cx)
            });
        })?;
        checkpoint(
            cx,
            window,
            capture,
            records,
            operation,
            "same_production_delete_dialog_keeps_theme_and_centered_bounded_layout",
        )
        .await?;
        assert_agent_delete_geometry(cx, window)?;
    }
    Ok(())
}

/// Switch light/follow-system/dark on the entry landing page and read back real centered column bounds; finally restore the functional round's dark baseline.
/// Does not change selection, binding, or history; only verifies theme inheritance, vertical centering, and narrow-column boundaries.
///
/// @author kongweiguang
async fn capture_agent_landing_themes(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &super::RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
) -> Result<(), Box<dyn Error>> {
    for (mode, operation) in [
        (ThemeMode::Light, "agent-continuity-landing-light"),
        (ThemeMode::System, "agent-continuity-landing-system"),
        (ThemeMode::Dark, "agent-continuity-landing-dark"),
    ] {
        window.update(cx, |_, _, app| {
            root.update(app, |root, cx| {
                root.set_right_rail_acceptance_theme(mode, cx)
            });
        })?;
        checkpoint(
            cx,
            window,
            capture,
            records,
            operation,
            "same_production_landing_keeps_theme_and_centered_group",
        )
        .await?;
        assert_landing_geometry(cx, window)?;
    }
    window.update(cx, |_, _, app| {
        root.update(app, |root, cx| {
            root.set_right_rail_acceptance_theme(ThemeMode::Dark, cx)
        });
    })?;
    Ok(())
}

/// Read back real entry column and scroll content bounds, confirming the column centers within available height and stays inside the narrow-column viewport.
///
/// @author kongweiguang
fn assert_landing_geometry(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
) -> Result<(), Box<dyn Error>> {
    let result = window.update(cx, |_, window, _| {
        let column = window
            .debug_selector_bounds("rr-agent-landing-column")
            .ok_or_else(|| "入口列未挂载".to_owned())?;
        let content = window
            .debug_selector_bounds("rr-agent-landing-scroll-content")
            .ok_or_else(|| "入口滚动内容未挂载".to_owned())?;
        let viewport = window.viewport_size();
        if column.size.width.as_f32() > viewport.width.as_f32() + 0.5
            || column.origin.x.as_f32() < -0.5
        {
            return Err(format!(
                "入口列超出窄栏视口：{column:?} viewport={viewport:?}"
            ));
        }
        let top_gap = column.origin.y.as_f32() - content.origin.y.as_f32();
        let bottom_gap =
            content.origin.y.as_f32() + content.size.height.as_f32()
                - (column.origin.y.as_f32() + column.size.height.as_f32());
        if (top_gap - bottom_gap).abs() > 1.0 {
            return Err(format!(
                "入口列未垂直居中：top_gap={top_gap} bottom_gap={bottom_gap} column={column:?} content={content:?}"
            ));
        }
        Ok(())
    })?;
    result.map_err(|detail| io::Error::other(detail).into())
}

/// Read entry, history title, fixed viewport, list, and current window height; the four real records share the same anchor set.
///
/// @author kongweiguang
fn history_viewport_bounds(
    window: &mut gpui_kit::Window,
) -> Result<
    (
        Bounds<Pixels>,
        Bounds<Pixels>,
        Bounds<Pixels>,
        Bounds<Pixels>,
        f32,
    ),
    String,
> {
    let picker = window
        .debug_selector_bounds("rr-agent-picker")
        .ok_or_else(|| "历史视口补测缺少入口选择器".to_owned())?;
    let heading = window
        .debug_selector_bounds("rr-agent-history-heading")
        .ok_or_else(|| "历史视口补测缺少历史标题".to_owned())?;
    let body = window
        .debug_selector_bounds("rr-agent-history-body")
        .ok_or_else(|| "历史视口补测缺少固定视口".to_owned())?;
    let list = window
        .debug_selector_bounds("rr-agent-history-list")
        .ok_or_else(|| "历史视口补测缺少历史列表".to_owned())?;
    let viewport = window.viewport_size();
    Ok((picker, heading, body, list, viewport.height.as_f32()))
}

/// Read window bounds of the specified real history row and sort by top; dynamic selectors can only query via Window.
///
/// @author kongweiguang
fn history_rows_bounds(
    window: &mut gpui_kit::Window,
    agent_ids: &[AgentSessionId],
) -> Result<Vec<Bounds<Pixels>>, String> {
    let mut rows = Vec::with_capacity(agent_ids.len());
    for id in agent_ids {
        let selector = format!("rr-agent-history-row-{}", id.as_str());
        let row = window
            .debug_selector_bounds(&selector)
            .ok_or_else(|| format!("历史视口补测缺少行 {id:?}"))?;
        rows.push(row);
    }
    rows.sort_by(|left, right| left.top().as_f32().total_cmp(&right.top().as_f32()));
    Ok(rows)
}

/// Internal scroll events must fall inside the intersection of list and window viewport; in short windows the list bottom may be outside,
/// and using list.center() directly lands in an uninputtable area where the wheel cannot reach the list. Return None on empty intersection,
/// and let the caller safely outer-scroll first, never injecting out-of-window coordinates into internal scroll.
///
/// @author kongweiguang
fn history_scroll_position(window: &mut gpui_kit::Window) -> Result<Option<(f32, f32)>, String> {
    let (_, _, _, list, viewport_height) = history_viewport_bounds(window)?;
    let viewport_width = window.viewport_size().width.as_f32();
    let visible_top = list.top().as_f32().max(0.0);
    let visible_bottom = list.bottom().as_f32().min(viewport_height);
    let visible_left = list.left().as_f32().max(0.0);
    let visible_right = list.right().as_f32().min(viewport_width);
    if visible_bottom <= visible_top || visible_right <= visible_left {
        return Ok(None);
    }
    Ok(Some((
        (visible_left + visible_right) / 2.0,
        (visible_top + visible_bottom) / 2.0,
    )))
}

/// Outer scroll events must fall inside window and outer scroll container and avoid the history list; landing on the list is consumed by the inner layer,
/// so outer-scroll fallback cannot be proven. Fail explicitly when no valid coordinate exists instead of pretending to hit the outer layer.
///
/// @author kongweiguang
fn outer_scroll_position(window: &mut gpui_kit::Window) -> Result<(f32, f32), String> {
    let outer = window
        .debug_selector_bounds("rr-agent-landing-scroll")
        .ok_or_else(|| "历史视口补测缺少外层滚动".to_owned())?;
    let list = window.debug_selector_bounds("rr-agent-history-list");
    let viewport = window.viewport_size();
    let (viewport_width, viewport_height) = (viewport.width.as_f32(), viewport.height.as_f32());
    let candidates = [
        (outer.center().x.as_f32(), outer.top().as_f32() + 8.0),
        (outer.center().x.as_f32(), outer.bottom().as_f32() - 8.0),
        (outer.left().as_f32() + 8.0, outer.center().y.as_f32()),
        (outer.right().as_f32() - 8.0, outer.center().y.as_f32()),
    ];
    for (x, y) in candidates {
        if x < 0.5 || x > viewport_width - 0.5 || y < 0.5 || y > viewport_height - 0.5 {
            continue;
        }
        if x < outer.left().as_f32()
            || x > outer.right().as_f32()
            || y < outer.top().as_f32()
            || y > outer.bottom().as_f32()
        {
            continue;
        }
        if list.is_some_and(|list| {
            x >= list.left().as_f32()
                && x <= list.right().as_f32()
                && y >= list.top().as_f32()
                && y <= list.bottom().as_f32()
        }) {
            continue;
        }
        return Ok((x, y));
    }
    Err("外层滚动没有既在窗口内又避开历史列表的可输入坐标".to_owned())
}

/// Uniformly construct real wheel events; touch_phase uses Moved so GPUI follows the same hit path as user wheel input.
///
/// @author kongweiguang
fn dispatch_scroll(
    window: &mut gpui_kit::Window,
    app: &mut gpui_kit::App,
    x: f32,
    y: f32,
    delta_y: f32,
) {
    let _ = window.dispatch_event(
        ScrollEvent {
            position: point(px(x), px(y)),
            delta: ScrollDelta::Pixels(point(px(0.), px(delta_y))),
            touch_phase: TouchPhase::Moved,
            ..ScrollEvent::default()
        }
        .to_platform_input(),
        app,
    );
}

/// In short windows, if the whole list is outside the window, internal wheel has no inputtable coordinate; safely scroll down inside the outer scroll container first
/// until list and window intersect, then let the caller re-fetch anchors and rows, avoiding treating out-of-window points as internal scroll.
///
/// @author kongweiguang
async fn outer_scroll_until_list_reachable(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
) -> Result<(), Box<dyn Error>> {
    for _ in 0..20 {
        if window
            .update(cx, |_, window, _| history_scroll_position(window))??
            .is_some()
        {
            return Ok(());
        }
        let (x, y) = window.update(cx, |_, window, _| outer_scroll_position(window))??;
        window.update(cx, |_, window, app| {
            dispatch_scroll(window, app, x, y, -10_000.);
        })?;
        let _ = frame_signature(cx, window)?;
        cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
    }
    Err(io::Error::other("外层滚动后历史列表仍不在窗口可触达区域").into())
}

/// With four real records the fixed viewport fully shows only the first three, and the fourth must fall outside the list viewport;
/// extract this for repeated checks before/after outer scroll, avoiding missed layout assertions after re-fetching anchors.
///
/// @author kongweiguang
fn assert_history_rows_layout(
    rows: &[Bounds<Pixels>],
    list: &Bounds<Pixels>,
) -> Result<(), Box<dyn Error>> {
    if rows.len() != 4 {
        return Err(io::Error::other(format!(
            "历史视口补测需要恰好四条真实记录，实际 {}",
            rows.len()
        ))
        .into());
    }
    for row in rows.iter().take(3) {
        if row.top().as_f32() < list.top().as_f32() - 0.5
            || row.bottom().as_f32() > list.bottom().as_f32() + 0.5
        {
            return Err(io::Error::other(format!(
                "固定视口前三条历史未完整展示：row={row:?} list={list:?}"
            ))
            .into());
        }
    }
    let fourth = rows[3];
    // Viewport height is three row heights plus a 2px border compensation; after rem1 subpixel rounding the fourth top shows at most about 2px;
    // so allow this border-level exposure while requiring the fourth bottom to remain outside the list, proving it is not fully shown.
    if fourth.top().as_f32() < list.bottom().as_f32() - 2.5
        || fourth.bottom().as_f32() <= list.bottom().as_f32() + 0.5
    {
        return Err(io::Error::other(format!(
            "固定视口第四条历史不应完整可见：row={fourth:?} list={list:?}"
        ))
        .into());
    }
    Ok(())
}

/// In a real window verify the fixed three-row viewport: with four records the first three are complete and the fourth is outside; after internal wheel reaches bottom
/// the last row is reachable inside the list while entry/title/viewport do not move. When window height cannot fully fit the fixed three slots, outer
/// scroll fallback runs first, and the same frame rechecks that the last row lies in both list and window; a row scrolled outside the window is not success.
///
/// @author kongweiguang
async fn assert_history_fixed_viewport(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    agent_ids: &[AgentSessionId],
) -> Result<&'static str, Box<dyn Error>> {
    let (picker_before, heading_before, body_before, list_before, viewport_height) =
        window.update(cx, |_, window, _| history_viewport_bounds(window))??;
    let rows_before =
        window.update(cx, |_, window, _| history_rows_bounds(window, agent_ids))??;
    assert_history_rows_layout(&rows_before, &list_before)?;
    let initially_fits_window = list_before.top().as_f32() >= -0.5
        && list_before.bottom().as_f32() <= viewport_height + 0.5;

    // In short windows the whole list may lie outside the window, making any internal wheel coordinate uninputtable;
    // safely outer-scroll first to bring the list into the window, then continue with new anchors, avoiding injecting out-of-window coordinates for fake success.
    let mut anchors = (picker_before, heading_before, body_before);
    if window
        .update(cx, |_, window, _| history_scroll_position(window))??
        .is_none()
    {
        outer_scroll_until_list_reachable(cx, window).await?;
        let (picker, heading, body, list, _) =
            window.update(cx, |_, window, _| history_viewport_bounds(window))??;
        let rows = window.update(cx, |_, window, _| history_rows_bounds(window, agent_ids))??;
        assert_history_rows_layout(&rows, &list)?;
        anchors = (picker, heading, body);
    }
    let (anchor_picker, anchor_heading, anchor_body) = anchors;

    // Internal list scroll only changes list content position; entry, title, and fixed viewport must stay put.
    let (scroll_x, scroll_y) = window
        .update(cx, |_, window, _| history_scroll_position(window))??
        .ok_or_else(|| io::Error::other("历史列表没有窗口内可输入的滚动坐标"))?;
    window.update(cx, |_, window, app| {
        dispatch_scroll(window, app, scroll_x, scroll_y, -10_000.);
    })?;
    let mut last_reached = false;
    for _ in 0..20 {
        let _ = frame_signature(cx, window)?;
        let (picker, heading, body, list, _) =
            window.update(cx, |_, window, _| history_viewport_bounds(window))??;
        for (label, before, after) in [
            ("入口", anchor_picker.top(), picker.top()),
            ("标题", anchor_heading.top(), heading.top()),
            ("视口", anchor_body.top(), body.top()),
        ] {
            if (before.as_f32() - after.as_f32()).abs() > 0.5 {
                return Err(io::Error::other(format!(
                    "历史内部滚动移动了{label}：before={before:?} after={after:?}"
                ))
                .into());
            }
        }
        let rows = window.update(cx, |_, window, _| history_rows_bounds(window, agent_ids))??;
        let last = rows
            .last()
            .copied()
            .ok_or_else(|| io::Error::other("滚动后历史行为空"))?;
        let within_list = last.top().as_f32() >= list.top().as_f32() - 0.5
            && last.bottom().as_f32() <= list.bottom().as_f32() + 1.5;
        let within_window =
            last.top().as_f32() >= -0.5 && last.bottom().as_f32() <= viewport_height + 1.5;
        // In normal fit the last row must enter the window too; when over height, internal scroll only proves the last row is reachable in the list,
        // and window visibility is left to the outer-scroll fallback below rechecked in the same frame.
        last_reached = within_list && (within_window || !initially_fits_window);
        if last_reached {
            break;
        }
        cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
    }
    if !last_reached {
        return Err(io::Error::other("历史列表滚到底后末条仍不可达").into());
    }

    if !initially_fits_window {
        // When the fixed three slots exceed window height the design allows outer-scroll fallback; after scrolling to bottom the same frame must prove the last row
        // lies in both list and window, never counting an off-window row reachable by internal list bounds alone.
        let (outer_x, outer_y) =
            window.update(cx, |_, window, _| outer_scroll_position(window))??;
        window.update(cx, |_, window, app| {
            dispatch_scroll(window, app, outer_x, outer_y, -10_000.);
        })?;
        let mut bottom_reached = false;
        for _ in 0..20 {
            let _ = frame_signature(cx, window)?;
            let (_, _, _, list, _) =
                window.update(cx, |_, window, _| history_viewport_bounds(window))??;
            let rows =
                window.update(cx, |_, window, _| history_rows_bounds(window, agent_ids))??;
            let last = rows
                .last()
                .copied()
                .ok_or_else(|| io::Error::other("外层滚动后历史行为空"))?;
            let within_list = last.top().as_f32() >= list.top().as_f32() - 0.5
                && last.bottom().as_f32() <= list.bottom().as_f32() + 1.5;
            let within_window =
                last.top().as_f32() >= -0.5 && last.bottom().as_f32() <= viewport_height + 1.5;
            bottom_reached = within_list && within_window;
            if bottom_reached {
                break;
            }
            cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
        }
        if !bottom_reached {
            return Err(io::Error::other(
                "窗口高度不足且外层滚动后末条未同时落在列表和窗口可见区域内",
            )
            .into());
        }
        // Scroll back to top so the checkpoint screenshot keeps the default state; the entry returning to its original Y also proves outer scroll is reversible.
        let (restore_x, restore_y) =
            window.update(cx, |_, window, _| outer_scroll_position(window))??;
        window.update(cx, |_, window, app| {
            dispatch_scroll(window, app, restore_x, restore_y, 10_000.);
        })?;
        let mut restored = false;
        for _ in 0..20 {
            let _ = frame_signature(cx, window)?;
            let (picker, _, _, _, _) =
                window.update(cx, |_, window, _| history_viewport_bounds(window))??;
            restored = (picker.top().as_f32() - picker_before.top().as_f32()).abs() <= 0.5;
            if restored {
                break;
            }
            cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
        }
        if !restored {
            return Err(io::Error::other("外层滚动回顶后入口未回到原位置").into());
        }
    }

    // Scroll the internal list back to top; the final screenshot still shows the default three complete rows and the fourth outside the viewport.
    // After outer scroll returns to top the whole list may again lie outside the window; safely outer-scroll to reachable first then return to top, and wheel coordinates must likewise
    // lie in the list/window intersection, never injecting out-of-window points.
    let mut outer_scrolled_for_top = false;
    if window
        .update(cx, |_, window, _| history_scroll_position(window))??
        .is_none()
    {
        outer_scroll_until_list_reachable(cx, window).await?;
        outer_scrolled_for_top = true;
    }
    let (top_x, top_y) = window
        .update(cx, |_, window, _| history_scroll_position(window))??
        .ok_or_else(|| io::Error::other("历史列表回顶时没有窗口内可输入的滚动坐标"))?;
    window.update(cx, |_, window, app| {
        dispatch_scroll(window, app, top_x, top_y, 10_000.);
    })?;
    let mut top_reached = false;
    for _ in 0..20 {
        let _ = frame_signature(cx, window)?;
        let (_, _, _, list, _) =
            window.update(cx, |_, window, _| history_viewport_bounds(window))??;
        let rows = window.update(cx, |_, window, _| history_rows_bounds(window, agent_ids))??;
        let first = rows
            .first()
            .copied()
            .ok_or_else(|| io::Error::other("滚回顶部后历史行为空"))?;
        let within_list = first.top().as_f32() >= list.top().as_f32() - 0.5;
        // When over height the list top may still be clipped; only require the first row back inside the list, not claiming the whole row is inside the window.
        let within_window = list.top().as_f32() < -0.5
            || (first.top().as_f32() >= -0.5 && first.bottom().as_f32() <= viewport_height + 1.5);
        top_reached = within_list && within_window;
        if top_reached {
            break;
        }
        cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
    }
    if !top_reached {
        return Err(io::Error::other("历史列表滚回顶部后首条仍不可见").into());
    }
    if outer_scrolled_for_top {
        // Outer scroll was temporarily used for returning to top; restore outer top so the final screenshot does not stay at a non-default position.
        let (restore_x, restore_y) =
            window.update(cx, |_, window, _| outer_scroll_position(window))??;
        window.update(cx, |_, window, app| {
            dispatch_scroll(window, app, restore_x, restore_y, 10_000.);
        })?;
        let mut restored = false;
        for _ in 0..20 {
            let _ = frame_signature(cx, window)?;
            let (picker, _, _, _, _) =
                window.update(cx, |_, window, _| history_viewport_bounds(window))??;
            restored = (picker.top().as_f32() - picker_before.top().as_f32()).abs() <= 0.5;
            if restored {
                break;
            }
            cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
        }
        if !restored {
            return Err(io::Error::other("回顶后外层滚动未恢复默认位置").into());
        }
    }

    Ok(if initially_fits_window {
        "four_real_local_history_rows_fit_window_internal_scroll_kept_entry_fixed_three_complete_rows_and_last_row_reachable_in_window"
    } else {
        "four_real_local_history_rows_overflowed_window_outer_scroll_fallback_last_row_reachable_in_window_and_outer_scroll_restored"
    })
}

/// Append a real local history row at the end of the continuity flow so the fixed viewport covers both default three rows and the fourth internal scroll;
/// the new session follows extra_agent_sessions' exact-identity archive/close, not scanning by Tab.
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
async fn verify_history_fixed_viewport(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &super::RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
    resources: &mut ContinuityResources,
    target: ContinuityTarget<'_>,
    launcher_id: &str,
    output_marker: &str,
    known_agent_ids: &[AgentSessionId],
) -> Result<(), Box<dyn Error>> {
    resources.pending_creation = Some("历史视口补测 Agent");
    let started = window.update(cx, |_, _, app| {
        root.update(app, |root, cx| match target {
            ContinuityTarget::Fixture(host_id) => {
                root.start_right_rail_acceptance_agent(host_id, launcher_id, cx)
            }
            ContinuityTarget::Local => {
                root.start_right_rail_acceptance_agent_local(launcher_id, cx)
            }
        })
    })??;
    if !started {
        return Err(io::Error::other("历史视口补测没有发起新建").into());
    }
    let created = wait_for_agent_view(
        cx,
        root,
        window,
        target,
        None,
        |view| {
            !known_agent_ids.contains(&view.session.agent_session_id)
                && view
                    .terminal
                    .as_ref()
                    .is_some_and(|terminal| terminal.lifecycle == SessionLifecycle::Running)
        },
        "history viewport fourth Agent",
    )
    .await?;
    let fourth_agent_id = created.session.agent_session_id.clone();
    let fourth_terminal_id = created
        .terminal
        .as_ref()
        .map(|terminal| terminal.session_id.clone())
        .ok_or_else(|| io::Error::other("历史视口补测没有真实终端"))?;
    resources
        .extra_agent_sessions
        .push((fourth_agent_id.clone(), fourth_terminal_id.clone()));
    resources.pending_creation = None;
    wait_for_agent_root_text(
        cx,
        root,
        window,
        target,
        &fourth_agent_id,
        &fourth_terminal_id,
        &[format!("{output_marker}-ready")],
        "history viewport fourth Agent ready",
    )
    .await?;

    if !window.update(cx, |_, _, app| {
        root.update(app, |root, cx| match target {
            ContinuityTarget::Fixture(host_id) => {
                root.prepare_right_rail_acceptance_agent(host_id, cx)
            }
            ContinuityTarget::Local => root.prepare_right_rail_acceptance_local_agent(cx),
        })
    })?? {
        return Err(io::Error::other("历史视口补测无法返回新建视图").into());
    }
    wait_for_agent_panel_idle(cx, root, window, target, "历史视口补测返回列表").await?;

    let mut agent_ids = known_agent_ids.to_vec();
    agent_ids.push(fourth_agent_id);
    let outcome = assert_history_fixed_viewport(cx, window, &agent_ids).await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-history-fixed-viewport",
        outcome,
    )
    .await?;
    Ok(())
}

/// Read the actual surface of a stable frame, proving natural content centers and caps per main; transitions during entry are not final layout.
///
/// @author kongweiguang
fn assert_agent_delete_geometry(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, window, _| {
        let bounds = window
            .debug_selector_bounds("dialog-0")
            .ok_or_else(|| io::Error::other("Agent 删除确认实际表面未挂载"))?;
        let viewport = window.viewport_size();
        let expected_y = (viewport.height.as_f32() - bounds.size.height.as_f32()) / 2.0;
        let expected_x = (viewport.width.as_f32() - bounds.size.width.as_f32()) / 2.0;
        if (bounds.origin.y.as_f32() - expected_y).abs() > 0.75
            || (bounds.origin.x.as_f32() - expected_x).abs() > 0.75
            || bounds.size.height.as_f32() > 288.75
        {
            return Err(io::Error::other(format!(
                "Agent 删除确认未遵守 main 的居中/限高：{bounds:?}"
            )));
        }
        Ok(())
    })??;
    Ok(())
}

/// Activate the Agent tool and go through the formal new-session entry first, eliminating other target history choices a fixture may carry.
///
/// @author kongweiguang
async fn activate_agent_panel(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    host_id: &HostId,
) -> Result<(), Box<dyn Error>> {
    // The active tool in the compact drawer comes from the previous frame's render projection; preparing immediately in the same update after activation reads the old tool,
    // falsely reporting "not the current acceptance panel" on narrow screens; force one draw frame first, matching the activation path of other tool acceptance.
    window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.activate_right_rail_tool_for_acceptance(
                ToolRailToolId::AgentLauncher,
                window,
                root_cx,
            );
        })
    })?;
    let _ = frame_signature(cx, window)?;
    let selected = window.update(cx, |_, _, app| {
        root.read(app).right_rail_acceptance_active_tool() == Some(ToolRailToolId::AgentLauncher)
    })?;
    if !selected {
        return Err(io::Error::other("Agent 工具未能成为当前验收面板").into());
    }
    let ready = window.update(cx, |_, _, app| {
        root.update(app, |root, root_cx| {
            root.prepare_right_rail_acceptance_agent(host_id, root_cx)
        })
    })??;
    if !ready {
        return Err(
            io::Error::other("Agent panel could not enter its production new-chat state").into(),
        );
    }
    super::wait_for_panel_readiness(
        cx,
        root,
        window,
        ToolRailToolId::AgentLauncher,
        host_id,
        "Agent",
    )
    .await
}

/// Read production history by stable Agent ID and return real state errors to the acceptance report after loading ends.
///
/// @author kongweiguang
async fn wait_for_agent_view(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    target: ContinuityTarget<'_>,
    agent_session_id: Option<&AgentSessionId>,
    predicate: impl Fn(&AgentSessionView) -> bool,
    label: &str,
) -> Result<AgentSessionView, Box<dyn Error>> {
    let deadline = Instant::now() + super::PANEL_FRAME_TIMEOUT;
    loop {
        let (view, operation_state) = window.update(cx, |_, _, app| {
            root.update(app, |root, root_cx| {
                let (view, state) = match target {
                    ContinuityTarget::Fixture(host_id) => {
                        let view = root.right_rail_acceptance_agent_view(
                            host_id,
                            agent_session_id,
                            root_cx,
                        )?;
                        let state =
                            root.right_rail_acceptance_agent_operation_state(host_id, root_cx)?;
                        (view, state)
                    }
                    ContinuityTarget::Local => {
                        let view =
                            root.right_rail_acceptance_agent_view_local(agent_session_id, root_cx)?;
                        let state =
                            root.right_rail_acceptance_agent_operation_state_local(root_cx)?;
                        (view, state)
                    }
                };
                Ok::<_, String>((view, state))
            })
        })??;
        if let Some(view) = view.filter(&predicate) {
            return Ok(view);
        }
        let (busy, loading, sessions_verified, status) = operation_state;
        if !busy
            && !loading
            && sessions_verified
            && let Some(status) = status.filter(|message| {
                message.contains("失败")
                    || message.contains("不可用")
                    || message.contains("拒绝")
                    || message.contains("failed")
                    || message.contains("unavailable")
            })
        {
            return Err(io::Error::other(format!("Agent {label} failed: {status}")).into());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!("timed out waiting for Agent {label}")).into());
        }
        let _ = frame_signature(cx, window)?;
        cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
    }
}

/// Wait for the production panel to complete a history verification, avoiding opening the entry selector before the reload triggered by "back to list" ends.
/// Read only the existing operation state; do not trigger reload or selection.
///
/// @author kongweiguang
async fn wait_for_agent_panel_idle(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    target: ContinuityTarget<'_>,
    label: &str,
) -> Result<(), Box<dyn Error>> {
    poll_root(cx, root, window, label, |root, _, cx| {
        let (busy, loading, verified, status) = match target {
            ContinuityTarget::Fixture(host_id) => {
                root.right_rail_acceptance_agent_operation_state(host_id, cx)?
            }
            ContinuityTarget::Local => {
                root.right_rail_acceptance_agent_operation_state_local(cx)?
            }
        };
        if busy || loading {
            return Ok(None);
        }
        if !verified {
            return Err(status.unwrap_or_else(|| "Agent 面板未完成历史核验".to_owned()));
        }
        Ok(Some(()))
    })
    .await?;
    Ok(())
}

/// Keeps the expected output and terminal lifecycle together without weakening identity checks.
struct AgentOutputExpectation<'a> {
    marker: &'a str,
    lifecycle: SessionLifecycle,
}
/// Accept only the unique visible output marker and terminal state for the currently selected Agent and the same PTY renderer snapshot.
///
/// @author kongweiguang
async fn wait_for_agent_output(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    target: ContinuityTarget<'_>,
    agent_session_id: &AgentSessionId,
    terminal_session_id: &SessionId,
    expectation: AgentOutputExpectation<'_>,
) -> Result<(SessionLifecycle, String), Box<dyn Error>> {
    let AgentOutputExpectation {
        marker: output_marker,
        lifecycle: expected_lifecycle,
    } = expectation;
    let deadline = Instant::now() + super::PANEL_FRAME_TIMEOUT;
    loop {
        let output = window.update(cx, |_, _, app| {
            root.update(app, |root, _| match target {
                ContinuityTarget::Fixture(host_id) => root.right_rail_acceptance_agent_output(
                    host_id,
                    agent_session_id,
                    terminal_session_id,
                ),
                ContinuityTarget::Local => root.right_rail_acceptance_agent_output_local(
                    agent_session_id,
                    terminal_session_id,
                ),
            })
        })??;
        if let Some((lifecycle, text)) = output
            && lifecycle == expected_lifecycle
            && text.contains(output_marker)
        {
            return Ok((lifecycle, text));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "Agent terminal did not return marker {output_marker} with {expected_lifecycle:?} lifecycle"
            ))
            .into());
        }
        let _ = frame_signature(cx, window)?;
        cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
    }
}

/// File operations all go to the shared ApplicationTaskExecutor's blocking workers, avoiding synchronous create/write/delete of trigger files
/// blocking the GPUI foreground; the inner `Result<T, String>` keeps paths and underlying causes so AppError's sanitized copy does not lose cleanup evidence.
///
/// @author kongweiguang
async fn run_continuity_file_task<T, F>(
    services: &AppServices,
    operation: F,
) -> Result<T, Box<dyn Error>>
where
    T: Send + 'static,
    F: FnOnce() -> io::Result<T> + Send + 'static,
{
    let outcome = services
        .executor
        .run(move |_| async move {
            let joined = tokio::task::spawn_blocking(operation)
                .await
                .map_err(|error| {
                    AppError::infrastructure_with_source("Agent 连续性文件 worker 未能完成", error)
                })?;
            Ok::<_, AppError>(joined.map_err(|error| error.to_string()))
        })
        .await?;
    outcome.map_err(|detail| io::Error::other(detail).into())
}

/// Each round creates an exclusive run directory under the isolated output directory; `create_dir` rather than `create_dir_all` makes collisions fail explicitly,
/// and after bounded rename retries still failing returns an error, avoiding reuse or overwriting trigger files from other rounds.
///
/// @author kongweiguang
async fn create_continuity_run_directory(
    services: &AppServices,
    capture: &super::RightRailCaptureContext,
) -> Result<PathBuf, Box<dyn Error>> {
    let base = capture.output_directory.clone();
    if !base.is_absolute() {
        return Err(io::Error::other(
            "Agent 连续性输出目录必须是绝对路径，拒绝在子进程不同 cwd 下解析 stage 文件",
        )
        .into());
    }
    run_continuity_file_task(services, move || {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| io::Error::other(format!("无法读取运行时间戳：{error}")))?
            .as_millis();
        for attempt in 0..8 {
            let candidate = base.join(format!(
                "agent-continuity-{}-{stamp}-{attempt}",
                std::process::id()
            ));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(candidate),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "无法创建 Agent 连续性运行目录 {}：{error}",
                        candidate.display()
                    )));
                }
            }
        }
        Err(io::Error::other(
            "Agent 连续性运行目录连续碰撞，拒绝复用既有目录",
        ))
    })
    .await
}

/// The empty file only serves as an existence signal: create_new a `.pending` in this round's exclusive directory first, then after closing the handle atomically rename
/// to `trigger.stage` so pwsh never sees a half-written file. On failure clean only pending files actually created this round.
///
/// @author kongweiguang
fn publish_continuity_stage_file(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("Agent 连续性触发目标已存在，拒绝覆盖 {}", path.display()),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let pending = path.with_extension("pending");
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&pending)?;
    // Close the exclusive handle first, then publish the path; the script never tries to delete while the file is still held.
    drop(file);
    match fs::rename(&pending, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let message = format!("无法发布 Agent 连续性触发文件 {}：{error}", path.display());
            match fs::remove_file(&pending) {
                Ok(()) => Err(io::Error::other(message)),
                Err(cleanup_error) if cleanup_error.kind() == io::ErrorKind::NotFound => {
                    Err(io::Error::other(message))
                }
                Err(cleanup_error) => Err(io::Error::other(format!(
                    "{message}；清理 {} 失败：{cleanup_error}",
                    pending.display()
                ))),
            }
        }
    }
}

/// Cleanup is bounded by this round's exclusive run directory: delete any stage/pending then remove the empty directory.
/// If files not from this round appear inside, remove_dir fails and reports an error; never use remove_dir_all.
///
/// @author kongweiguang
fn cleanup_continuity_stage_files(directory: &Path) -> io::Result<()> {
    for name in ["trigger.stage", "trigger.pending"] {
        let path = directory.join(name);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(io::Error::other(format!(
                    "无法清理本轮 Agent 触发文件 {}：{error}",
                    path.display()
                )));
            }
        }
    }
    fs::remove_dir(directory).map_err(|error| {
        io::Error::other(format!(
            "无法清理 Agent 连续性运行目录 {}：{error}",
            directory.display()
        ))
    })
}

/// Publish the contentless trigger signal; callers do not infer file ownership from the return value, and cleanup uniformly uses this round's run dir as boundary.
///
/// @author kongweiguang
async fn publish_continuity_stage(
    services: &AppServices,
    path: &Path,
) -> Result<(), Box<dyn Error>> {
    let path = path.to_path_buf();
    run_continuity_file_task(services, move || publish_continuity_stage_file(&path)).await
}

/// Clean up this round's stage files and empty run dir on the application executor's blocking worker, preserving real cleanup errors.
///
/// @author kongweiguang
async fn cleanup_continuity_run_directory(
    services: &AppServices,
    directory: &Path,
) -> Result<(), Box<dyn Error>> {
    let directory = directory.to_path_buf();
    run_continuity_file_task(services, move || cleanup_continuity_stage_files(&directory)).await
}

/// Before writing any fixture file, confirm that `config` under the output directory is the actual config root used by this process,
/// preventing a command-line config from writing trigger files and reports into different isolation domains.
///
/// @author kongweiguang
async fn ensure_continuity_isolation(
    services: &AppServices,
    capture: &super::RightRailCaptureContext,
) -> Result<(), Box<dyn Error>> {
    let output = capture.output_directory.clone();
    let config = capture.config_directory.clone();
    if !output.is_absolute() {
        return Err(io::Error::other(
            "Agent 连续性输出目录必须是绝对路径，确保 config 与 stage 属于同一身份",
        )
        .into());
    }
    run_continuity_file_task(services, move || {
        let expected = fs::canonicalize(output.join("config"))?;
        let actual = fs::canonicalize(config)?;
        if actual != expected {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Agent 连续性验收要求配置根位于本轮隔离输出目录的 config 下",
            ));
        }
        Ok(())
    })
    .await
}

/// On failure explicitly close the same Agent PTY and read back the registry; `close_until` timeout/cancel/cleanup errors propagate via `?`
/// into reclaim failure as-is, and later registry showing `None`/`Closed`/`Exited` cannot rewrite it as success.
/// close returns Ok only after transport, reader, and child exit observer all converge, without relying on the script self-exiting.
///
/// @author kongweiguang
async fn reclaim_continuity_agent(
    services: &AppServices,
    launcher_key: Option<&str>,
    known_agent_session_id: Option<&AgentSessionId>,
    known_terminal_session_id: Option<&SessionId>,
) -> Result<String, String> {
    let agents = services
        .agents
        .clone()
        .ok_or_else(|| "连续性验收缺少 AgentService，无法回收集群".to_owned())?;
    let sessions = services.sessions.clone();
    let launcher_key = launcher_key.map(str::to_owned);
    let known_agent = known_agent_session_id.cloned();
    let known_terminal = known_terminal_session_id.cloned();
    services
        .executor
        .run(move |cancellation| async move {
            // Startup requests may fail before projection completes; poll the registry with a bound by this round's launcher key,
            // close immediately when found, and report "no registered PTY" only when not found, avoiding silently leaving a still-registering process.
            let discovery_deadline = SessionDeadline::now() + Duration::from_secs(3);
            let mut agent_id = known_agent;
            if agent_id.is_none()
                && let Some(key) = launcher_key.as_deref()
            {
                loop {
                    agent_id = agents
                        .list(cancellation.clone())
                        .await?
                        .into_iter()
                        .find(|view| {
                            view.session
                                .launcher_key
                                .as_ref()
                                .is_some_and(|candidate| candidate.as_str() == key)
                        })
                        .map(|view| view.session.agent_session_id);
                    if agent_id.is_some() || SessionDeadline::now() >= discovery_deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            let mut terminal_id = known_terminal;
            let mut terminal_discovery_error = None;
            if terminal_id.is_none()
                && let Some(agent_id) = agent_id.clone()
            {
                let terminal_deadline = SessionDeadline::now() + Duration::from_secs(3);
                loop {
                    // Retries are allowed during probing, but giving up must carry the last read error; otherwise a service failure would be
                    // reported as "no exposed PTY", letting real registration/read failures vanish from cleanup evidence.
                    match agents.get(agent_id.clone(), cancellation.clone()).await {
                        Ok(view) => {
                            terminal_id = view
                                .terminal
                                .as_ref()
                                .map(|terminal| terminal.session_id.clone());
                            terminal_discovery_error = None;
                        }
                        Err(error) => terminal_discovery_error = Some(error),
                    }
                    if terminal_id.is_some() || SessionDeadline::now() >= terminal_deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            let Some(terminal_id) = terminal_id else {
                return if agent_id.is_some() {
                    // Read failures return as-is first (preserving type and source); only when the read succeeds and there is truly no
                    // terminal use the fixed conflict copy, avoiding reporting a service failure as "no exposed PTY".
                    match terminal_discovery_error {
                        Some(error)
                            if error.public_code()
                                != kerminal_application::PublicErrorCode::NotFound =>
                        {
                            Err(error)
                        }
                        _ => Err(AppError::conflict("Agent 会话已登记但未暴露可回收的 PTY")),
                    }
                } else {
                    Ok("本轮没有注册 Agent PTY".to_owned())
                };
            };
            let close = sessions
                .close_until(
                    terminal_id.clone(),
                    SessionDeadline::now() + Duration::from_secs(10),
                )
                .await;
            // On close failure do not read the registry again, avoiding later Exited/Closed rewriting the real cleanup error;
            // after close success still read back lifecycle as supplementary evidence for the same session ID.
            let remaining = if close.is_ok() {
                sessions
                    .list(SessionFilter::default())
                    .await
                    .map(|sessions| {
                        sessions
                            .into_iter()
                            .find(|session| session.session_id == terminal_id)
                            .map(|session| session.lifecycle)
                    })
            } else {
                Ok(None)
            };
            continuity_reclaim_result(&terminal_id, close, remaining)
        })
        .await
        .map_err(|error| error.to_string())
}

/// `close_until` returns Ok only after transport/channel close, reader, and child exit observer all converge;
/// its errors must be returned as-is first, and later registry `None`/`Closed`/`Exited` cannot override timeout or cancel failures.
/// After close success, reclaimed only when the registry entry was removed or reached `Closed`: `Exited` only means the child ended,
/// while ManagedSession remains in the registry holding writer, engine, and pending cleanup ownership, so reclaim IDs cannot be dropped on that basis.
///
/// @author kongweiguang
fn continuity_reclaim_result(
    terminal_id: &SessionId,
    close: AppResult<()>,
    remaining: AppResult<Option<SessionLifecycle>>,
) -> AppResult<String> {
    close?;
    match remaining? {
        None | Some(SessionLifecycle::Closed) => Ok(format!("{} 已回收", terminal_id)),
        Some(_) => Err(AppError::conflict("Agent PTY 在显式关闭期限后仍未回收")),
    }
}

/// Independent deadlines for creation and close of each matrix item; one hung shell cannot consume the whole acceptance budget.
/// Timeout cancels only that sub-item; the manager-owned creation task retains cleanup ownership of unpublished transport.
///
/// @author kongweiguang
const LOCAL_PTY_MATRIX_CREATE_TIMEOUT: Duration = Duration::from_secs(10);
const LOCAL_PTY_MATRIX_CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// Fixed shell labels and launch arguments in the matrix; output skipped when program is missing, never treating missing as success.
struct LocalPtyMatrixTarget {
    label: &'static str,
    program: Option<OsString>,
    args: Vec<OsString>,
}

/// Build the matrix from fixed system directories and absolute paths explicitly passed by the acceptance script, never searching PATH,
/// avoiding shim/alias mixing into real install path comparison; cmd and Windows PowerShell are diagnostic controls only.
///
/// @author kongweiguang
fn local_pty_shell_matrix_targets() -> Vec<LocalPtyMatrixTarget> {
    let cmd = std::env::var_os("COMSPEC")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_file())
        .or_else(|| {
            let fallback = PathBuf::from(r"C:\Windows\System32\cmd.exe");
            fallback.is_file().then_some(fallback)
        });
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let powershell = system_root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let mut targets = vec![
        LocalPtyMatrixTarget {
            label: "cmd",
            program: cmd.map(OsString::from),
            args: ["/d", "/q", "/c", "exit", "0"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        },
        LocalPtyMatrixTarget {
            label: "powershell",
            program: (powershell.is_absolute() && powershell.is_file())
                .then(|| powershell.into_os_string()),
            args: [
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "exit 0",
            ]
            .into_iter()
            .map(OsString::from)
            .collect(),
        },
    ];
    for (label, variable) in [
        ("pwsh_real", "KERMINAL_ACCEPTANCE_PWSH_REAL"),
        ("pwsh_alias", "KERMINAL_ACCEPTANCE_PWSH_ALIAS"),
    ] {
        let program = std::env::var_os(variable)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute() && path.is_file())
            .map(PathBuf::into_os_string);
        targets.push(LocalPtyMatrixTarget {
            label,
            program,
            args: [
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "exit 0",
            ]
            .into_iter()
            .map(OsString::from)
            .collect(),
        });
    }
    targets
}

/// Under the real acceptance boot's same owned Job, private desktop, and ConPTY, use fixed short-lived commands
/// to create local PTYs for cmd, Windows PowerShell, real pwsh, and optional App Execution Alias pwsh.
/// Only to distinguish which executable/launch branch hits run7's 0xC0070005; successful items are explicitly closed by the same SessionId
/// and read back, while failures output only fixed shell labels and existing probe lines, never commands, paths, or environment.
/// Creation and close each have independent deadlines; timeout or cancellation affects only the current sub-item without blocking the UI thread.
///
/// @author kongweiguang
async fn run_local_pty_shell_matrix(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &super::RightRailCaptureContext,
) -> Result<(), Box<dyn Error>> {
    // Shares the same explicit switch as the local_pty probe; regular startup and unapproved acceptance create no matrix sessions.
    if std::env::var("KERMINAL_ACCEPTANCE_PTY_PROBE")
        .ok()
        .as_deref()
        != Some("1")
    {
        return Ok(());
    }
    let services = window.update(cx, |_, _, app| {
        root.read(app).right_rail_acceptance_agent_services()
    })?;
    let sessions = services.sessions.clone();
    let working_directory = capture.output_directory.join("pty-matrix");
    services
        .executor
        .run(move |cancellation| async move {
            // Directory creation also runs on the shared executor's async path, avoiding synchronous IO occupying the GPUI foreground.
            tokio::fs::create_dir_all(&working_directory)
                .await
                .map_err(|error| {
                    AppError::infrastructure_with_source(
                        "本地 PTY 矩阵工作目录创建失败",
                        error,
                    )
                })?;
            let mut close_failure: Option<AppError> = None;
            for target in local_pty_shell_matrix_targets() {
                let label = target.label;
                let Some(program) = target.program else {
                    eprintln!("KERMINAL_ACCEPTANCE_PTY_MATRIX shell={label} result=skipped");
                    continue;
                };
                eprintln!("KERMINAL_ACCEPTANCE_PTY_MATRIX shell={label} result=start");
                let request = CreateSessionRequest {
                    target: SessionTarget::Local(LocalSessionTarget {
                        program,
                        args: target.args,
                        working_directory: Some(working_directory.clone()),
                        environment: Default::default(),
                    }),
                    // Matrix sessions only borrow the UI owner's metadata and create no Tab; random identity avoids conflict with real panes.
                    owner: SessionOwner::Ui {
                        tab_id: TabId::new(),
                        pane_id: PaneId::new(),
                    },
                    size: TerminalSize::default(),
                    initial_palette: None,
                };
                let create_cancellation = cancellation.child_token();
                let create = sessions.create_cancellable(request, create_cancellation.clone());
                tokio::pin!(create);
                // Timeout/cancel only cancels the child token and drops the waiter; the manager-owned creation task keeps cleaning up unpublished
                // transport, so the UI thread must not wait synchronously or treat timeout as reclaimed.
                let outcome = tokio::select! {
                    biased;
                    result = &mut create => Some(result),
                    _ = tokio::time::sleep(LOCAL_PTY_MATRIX_CREATE_TIMEOUT) => {
                        create_cancellation.cancel();
                        eprintln!("KERMINAL_ACCEPTANCE_PTY_MATRIX shell={label} result=timeout");
                        None
                    }
                    _ = cancellation.cancelled() => {
                        create_cancellation.cancel();
                        eprintln!("KERMINAL_ACCEPTANCE_PTY_MATRIX shell={label} result=cancelled");
                        None
                    }
                };
                match outcome {
                    Some(Ok(session)) => {
                        let session_id = session.session_id;
                        eprintln!(
                            "KERMINAL_ACCEPTANCE_PTY_MATRIX shell={label} result=ok session={session_id}"
                        );
                        let close = sessions
                            .close_until(
                                session_id.clone(),
                                SessionDeadline::now() + LOCAL_PTY_MATRIX_CLOSE_TIMEOUT,
                            )
                            .await;
                        let remaining = if close.is_ok() {
                            sessions
                                .list(SessionFilter::default())
                                .await
                                .map(|listed| {
                                    listed
                                        .into_iter()
                                        .find(|item| item.session_id == session_id)
                                        .map(|item| item.lifecycle)
                                })
                        } else {
                            Ok(None)
                        };
                        match continuity_reclaim_result(&session_id, close, remaining) {
                            Ok(_) => {
                                eprintln!("KERMINAL_ACCEPTANCE_PTY_MATRIX shell={label} close=ok")
                            }
                            Err(error) => {
                                eprintln!(
                                    "KERMINAL_ACCEPTANCE_PTY_MATRIX shell={label} close=failed"
                                );
                                if close_failure.is_none() {
                                    close_failure = Some(error);
                                }
                            }
                        }
                    }
                    Some(Err(_)) => {
                        // The local_pty failure path already outputs fixed stage/code probe lines; here only append the shell label,
                        // never concatenating error text, avoiding commands, paths, or environment entering acceptance logs.
                        eprintln!("KERMINAL_ACCEPTANCE_PTY_MATRIX shell={label} result=failed");
                    }
                    None => {}
                }
            }
            match close_failure {
                Some(error) => Err(error),
                None => Ok(()),
            }
        })
        .await?;
    Ok(())
}

/// Service-side identity snapshot of the same Agent/PTY; compare item by item before and after switching, avoiding treating "old screen still visible" as unchanged process.
struct AgentContinuityIdentity {
    terminal_session_id: SessionId,
    lifecycle: SessionLifecycle,
    status: AgentSessionStatus,
    target: Option<AgentTargetBinding>,
    process_id: Option<u32>,
    resume_recovery_present: bool,
    agent_session_ids: BTreeSet<String>,
}

/// Local template terminal continuity entry only: first create a real session through production local Tab creation, then enter the same subject.
/// Reads no fixture manifest, known_hosts, vault/key, and creates no remote target.
///
/// @author kongweiguang
pub(super) async fn run_local_agent_continuity_flow(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &super::RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
) -> Result<(), Box<dyn Error>> {
    // The matrix reads only explicit acceptance switches and runs before real local Tab creation; it only proves spawn/reclaim branches,
    // and cannot replace the pass decision of the subsequent production Agent flow.
    run_local_pty_shell_matrix(cx, root, window, capture).await?;
    let (fixture_tab_id, a1_pane_id, a1_session_id) = ensure_local_continuity_tab(cx, root, window)
        .await
        .map_err(|error| {
            // If failure occurs between A1 create request and registry read-back there is no provable SessionId; cannot scan by Tab to reclaim,
            // relying only on composition root shutdown and private Job fallback, so error text must state this explicitly.
            io::Error::other(format!(
                "本地 Agent 验收 Tab 创建失败；A1 未登记唯一身份，未按会话回收，仅依赖组合根 shutdown 与 Job 兜底：{error}"
            ))
        })?;
    activate_local_agent_panel(cx, root, window).await?;
    let mut resources = ContinuityResources {
        a1_session_id: Some(a1_session_id),
        a1_pane_id: Some(a1_pane_id),
        ..ContinuityResources::default()
    };
    run_agent_continuity_body(
        cx,
        root,
        window,
        capture,
        records,
        ContinuityTarget::Local,
        fixture_tab_id,
        &mut resources,
    )
    .await
}

/// First obtain a real Session via production "New Local Terminal", then confirm it is the visible and sole local acceptance Tab.
/// Not ready only keeps polling, avoiding treating a brief gap during production creation as failure or fabricating a pane.
///
/// @author kongweiguang
async fn ensure_local_continuity_tab(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
) -> Result<(TabId, PaneId, SessionId), Box<dyn Error>> {
    // The new entry is gated by normal settings load and workspace recovery; wait for the same production state first so a one-shot request is not rejected during startup.
    poll_root(
        cx,
        root,
        window,
        "等待本地 Agent 验收设置与工作区就绪",
        |root, _, _| {
            Ok(root
                .right_rail_acceptance_local_tab_creation_ready()
                .then_some(()))
        },
    )
    .await?;
    let tabs_before = window.update(cx, |_, _, app| {
        root.update(app, |root, _| {
            root.right_rail_acceptance_shell_snapshot()
                .tab_ids()
                .to_vec()
        })
    })?;
    window.update(cx, |_, window, app| {
        root.update(app, |root, cx| {
            root.request_right_rail_acceptance_local_tab(window, cx)
        })
    })?;
    // Save an initial state immediately after request returns; status may be cleared after the 4-second toast, so keep the last non-empty value while polling.
    let initial_state = window.update(cx, |_, _, app| {
        root.read(app)
            .right_rail_acceptance_local_tab_creation_state()
    })?;
    let mut last_state = String::from("no poll");
    let mut last_non_empty_status: Option<String> = None;
    let created = poll_root(
        cx,
        root,
        window,
        "创建并激活本地 Agent 验收 Tab",
        |root, _, _| {
            let snapshot = root.right_rail_acceptance_shell_snapshot();
            let added = snapshot
                .tab_ids()
                .iter()
                .filter(|tab_id| !tabs_before.contains(tab_id))
                .cloned()
                .collect::<Vec<TabId>>();
            let ready = root.right_rail_acceptance_local_terminal_ready_tab_id()?;
            let panes = added
                .first()
                .map(|tab_id| root.right_rail_acceptance_terminal_panes(tab_id))
                .unwrap_or_default();
            // The timeout receipt keeps the last projection, distinguishing which of added/active/ready/panes was unsatisfied;
            // do not extend the 30s deadline or relax later mount assertions.
            let (creation_state, status) =
                root.right_rail_acceptance_local_tab_creation_state();
            if let Some(status) = status.filter(|status| !status.trim().is_empty()) {
                last_non_empty_status = Some(status);
            }
            last_state = format!(
                "{creation_state} tabs_before={tabs_before:?} tabs={:?} active={:?} added={added:?} ready={ready:?} panes={panes:?}",
                snapshot.tab_ids(),
                snapshot.active_tab()
            );
            if added.len() != 1 {
                return Ok(None);
            }
            let Some(added) = added.into_iter().next() else {
                return Ok(None);
            };
            if snapshot.active_tab() != Some(&added) {
                return Ok(None);
            }
            let tab_ready = ready.as_ref() == Some(&added);
            if !tab_ready {
                return Ok(None);
            }
            // Record the A1 pane/session identity really created this round; cleanup closes only by this ID, not batch-reclaiming by Tab,
            // so even after switching tabs the original pane can be verified as unreplaced.
            let mut panes = root.right_rail_acceptance_terminal_panes(&added);
            if panes.len() != 1 {
                return Ok(None);
            }
            let (pane_id, session_id) = panes.remove(0);
            Ok(Some((added, pane_id, session_id)))
        },
    )
    .await
    .map_err(|error| {
        io::Error::other(format!(
            "创建并激活本地 Agent 验收 Tab 失败；request 后初态：{initial_state:?}；最后投影：{last_state}；最后非空 status：{last_non_empty_status:?}；原始错误：{error}"
        ))
    })?;
    Ok(created)
}

/// After activating the Agent tool, wait for the production panel to mount and expose the same Tab's local target; real launcher selection and
/// session errors are still strictly returned by later catalog/readback steps; here only wait for UI readiness.
///
/// @author kongweiguang
async fn activate_local_agent_panel(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
) -> Result<(), Box<dyn Error>> {
    // Local and SSH entries share the compact projection rule: let the drawer render the Agent first, then run production "New Chat",
    // otherwise narrow screens reuse the previous frame's active tool and refuse panel preparation.
    window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.activate_right_rail_tool_for_acceptance(
                ToolRailToolId::AgentLauncher,
                window,
                root_cx,
            );
        })
    })?;
    let _ = frame_signature(cx, window)?;
    let selected = window.update(cx, |_, _, app| {
        root.read(app).right_rail_acceptance_active_tool() == Some(ToolRailToolId::AgentLauncher)
    })?;
    if !selected {
        return Err(io::Error::other(
            "local Agent panel did not become the active acceptance tool",
        )
        .into());
    }
    let prepared = window.update(cx, |_, _, app| {
        root.update(app, |root, root_cx| {
            root.prepare_right_rail_acceptance_local_agent(root_cx)
        })
    })??;
    if !prepared {
        return Err(io::Error::other(
            "local Agent panel could not enter its production new-chat state",
        )
        .into());
    }
    let deadline = Instant::now() + super::PANEL_FRAME_TIMEOUT;
    loop {
        let ready = window.update(cx, |_, _, app| {
            root.read(app).right_rail_acceptance_local_agent_ready(app)
        })?;
        if ready {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("等待本地 Agent 面板就绪超时").into());
        }
        let _ = frame_signature(cx, window)?;
        cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
    }
}

/// The primary error of archive/close/catalog cleanup must keep type and source while attaching cleanup failures to the same chain.
/// Return the original error directly on single-side failure, avoiding losing AppError category or underlying cause for uniform formatting.
///
/// @author kongweiguang
#[derive(Debug)]
struct ContinuityCombinedError {
    primary: Box<dyn Error>,
    cleanup: Vec<String>,
}

impl Display for ContinuityCombinedError {
    /// Output the primary error text and all cleanup reasons; cleanup details do not replace the primary failure, helping locate the earlier error.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.primary, formatter)?;
        if !self.cleanup.is_empty() {
            write!(formatter, "; 连续性收尾未证明：{}", self.cleanup.join("；"))?;
        }
        Ok(())
    }
}

impl Error for ContinuityCombinedError {
    /// The primary error always stays as source so callers can still read type and timeout cause along the original chain.
    ///
    /// @author kongweiguang
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.primary.as_ref())
    }
}

/// Cleanup errors on failure paths do not override the original flow error; when both exist, merge display while keeping the primary chain.
///
/// @author kongweiguang
fn combine_continuity_failure(failure: Box<dyn Error>, cleanup: Vec<String>) -> Box<dyn Error> {
    if cleanup.is_empty() {
        failure
    } else {
        Box::new(ContinuityCombinedError {
            primary: failure,
            cleanup,
        })
    }
}

/// Merge archive, session reclaim, and catalog cleanup in order: success on either side never swallows the other's failure,
/// single-side failure keeps original type/source, and double-side failure attaches cleanup reasons to the primary chain.
///
/// @author kongweiguang
fn merge_continuity_outcomes(
    primary: Result<(), Box<dyn Error>>,
    cleanup: Result<(), Box<dyn Error>>,
    cleanup_label: &str,
) -> Result<(), Box<dyn Error>> {
    match (primary, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(primary), Err(cleanup)) => Err(combine_continuity_failure(
            primary,
            vec![format!("{cleanup_label}：{cleanup}")],
        )),
    }
}

/// The shared continuity subject only handles production actions, identity read-back, reclamation, and catalog cleanup; target differences are decided by scope.
/// On failure reclaim only this round's Agent/A1/A2/B sessions with recorded identity, merging any cleanup error with the original failure;
/// on success likewise explicitly close_until and read back, returning an error when convergence cannot be proven and leaving composition root shutdown as fallback.
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
async fn run_agent_continuity_body(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &super::RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
    target: ContinuityTarget<'_>,
    fixture_tab_id: TabId,
    resources: &mut ContinuityResources,
) -> Result<(), Box<dyn Error>> {
    // Reuse the same service instance injected by the Root composition root; hidden read/write by session ID still goes through the production session registry;
    // isolation checks and fixture file operations also use its blocking workers, avoiding synchronous IO occupying the GPUI foreground.
    let services = window.update(cx, |_, _, app| {
        root.read(app).right_rail_acceptance_agent_services()
    })?;
    // The manifest is read-only and config is copied to this round's output directory at startup; recheck the actual config root here to avoid writing to another isolation domain.
    ensure_continuity_isolation(&services, capture).await?;
    let run_directory = create_continuity_run_directory(&services, capture).await?;
    let stage_path = run_directory.join("trigger.stage");

    let flow = run_continuity_agent_session(
        cx,
        root,
        window,
        capture,
        records,
        &services,
        &stage_path,
        resources,
        target,
        &fixture_tab_id,
    )
    .await;

    if let Err(error) = flow {
        let mut cleanup_failures = Vec::new();
        if let Err(detail) = reclaim_continuity_agent(
            &services,
            resources.launcher_key.as_deref(),
            resources.agent_session_id.as_ref(),
            resources.agent_terminal_session_id.as_ref(),
        )
        .await
        {
            cleanup_failures.push(format!("Agent 回收失败：{detail}"));
        }
        // Extra Agents newly created from the entry selector reclaim only by read-back identity; the creation window without read-back identity is explicitly reported
        // by pending_creation, still never scanning by Tab/owner.
        for (agent_session_id, terminal_session_id) in &resources.extra_agent_sessions {
            if let Err(detail) = reclaim_continuity_agent(
                &services,
                resources.launcher_key.as_deref(),
                Some(agent_session_id),
                Some(terminal_session_id),
            )
            .await
            {
                cleanup_failures.push(format!("入口新建 Agent 回收失败：{detail}"));
            }
        }
        if let Err(detail) =
            reclaim_tracked_sessions_if_present(&services, resources.local_terminal_session_ids())
                .await
        {
            cleanup_failures.push(format!("本轮本地会话回收失败：{detail}"));
        }
        // When the create request was sent but the unique identity is not read back, any Tab/owner scan could harm user sessions;
        // do not pretend per-session reclaim here, explicitly relying only on composition root shutdown and private Job fallback.
        if let Some(phase) = resources.pending_creation {
            cleanup_failures.push(format!(
                "{phase} 创建窗口未登记唯一会话身份，未逐会话回收；仅依赖组合根 shutdown 与 Job 兜底"
            ));
        }
        if let Err(cleanup) = cleanup_continuity_run_directory(&services, &run_directory).await {
            cleanup_failures.push(format!("运行目录清理失败：{cleanup}"));
        }
        return Err(combine_continuity_failure(error, cleanup_failures));
    }

    let mut archived: Result<(), Box<dyn Error>> = match resources.agent_session_id.as_ref() {
        Some(agent_session_id) => {
            archive_continuity_agent(cx, root, window, target, agent_session_id).await
        }
        None => Err(io::Error::other("Agent 连续性流程成功但缺少可归档的 Agent 会话身份").into()),
    };
    // Agents explicitly created from the entry selector or via no-Running direct new must also be archived, avoiding leaving an extra running
    // CLI after acceptance succeeds; failures on either side keep the original error and continue trying the remaining cleanup.
    for (agent_session_id, _) in &resources.extra_agent_sessions {
        archived = merge_continuity_outcomes(
            archived,
            archive_continuity_agent(cx, root, window, target, agent_session_id).await,
            "入口新建 Agent 归档",
        );
    }
    // Archiving may have removed the Agent session; skip IDs gone from the registry, then run close_until on local PTYs
    // still identified this round, avoiding misreporting "no longer in registry" as close failure.
    let session_cleanup =
        reclaim_tracked_sessions_if_present(&services, resources.all_terminal_session_ids())
            .await
            .map(|_| ());
    let directory_cleanup = cleanup_continuity_run_directory(&services, &run_directory).await;
    let outcome = merge_continuity_outcomes(archived, session_cleanup, "本轮会话回收");
    merge_continuity_outcomes(outcome, directory_cleanup, "运行目录清理")
}

/// close_until each this-round ID actually present in the registry; no Tab or owner scanning, so fixture/user sessions
/// outside this round are never closed. IDs no longer in the registry are treated as needing no close, not as a faked successful close.
/// On failure keep the first typed `AppError` as primary error, with all session failure reasons retained via `ContinuityCombinedError`
/// detail chain: AppError public copy is by safety convention only a source constant, so dynamic details cannot enter public messages.
///
/// @author kongweiguang
async fn reclaim_tracked_sessions_if_present(
    services: &AppServices,
    session_ids: Vec<SessionId>,
) -> Result<String, Box<dyn Error>> {
    if session_ids.is_empty() {
        return Ok("本轮没有可追踪的本地会话".to_owned());
    }
    let sessions = services.sessions.clone();
    let outcome = services
        .executor
        .run(move |_cancellation| async move {
            let listed = sessions.list(SessionFilter::default()).await?;
            let present = listed
                .into_iter()
                .map(|session| session.session_id)
                .collect::<BTreeSet<_>>();
            let mut details = Vec::new();
            let mut failure_reasons = Vec::new();
            let mut first_failure: Option<AppError> = None;
            for session_id in session_ids {
                if !present.contains(&session_id) {
                    details.push(format!("{session_id} 已不在注册表"));
                    continue;
                }
                match reclaim_continuity_session_direct(&sessions, &session_id).await {
                    Ok(detail) => details.push(detail),
                    Err(error) => {
                        failure_reasons.push(format!("{session_id}：{error}"));
                        if first_failure.is_none() {
                            first_failure = Some(error);
                        }
                    }
                }
            }
            // Failure reasons return as data folded by the outer layer: the executor result error type only accepts `AppError`,
            // whose public copy must be fixed constants, so neither can carry per-session dynamic details inside the closure.
            let outcome = match first_failure {
                None => Ok(details.join("；")),
                Some(primary) => Err((primary, failure_reasons.join("；"))),
            };
            Ok::<_, AppError>(outcome)
        })
        .await?;
    match outcome {
        Ok(detail) => Ok(detail),
        Err((primary, reasons)) => Err(combine_continuity_failure(
            Box::new(primary),
            vec![format!("本轮会话回收失败：{reasons}")],
        )),
    }
}

/// Closing and convergence checks start no new task, letting extra session cleanup loops reuse the same semantics.
///
/// @author kongweiguang
async fn reclaim_continuity_session_direct(
    sessions: &std::sync::Arc<dyn kerminal_application::sessions::SessionService>,
    session_id: &SessionId,
) -> AppResult<String> {
    let close = sessions
        .close_until(
            session_id.clone(),
            SessionDeadline::now() + Duration::from_secs(10),
        )
        .await;
    let remaining = if close.is_ok() {
        sessions.list(SessionFilter::default()).await.map(|listed| {
            listed
                .into_iter()
                .find(|item| item.session_id == *session_id)
                .map(|item| item.lifecycle)
        })
    } else {
        Ok(None)
    };
    continuity_reclaim_result(session_id, close, remaining)
}

/// The continuity subject only handles production actions and identity read-back; resource reclaim, catalog cleanup, and archiving are handled uniformly outside,
/// ensuring no phase failure skips cleaning up this round's PTYs or trigger files.
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
async fn run_continuity_agent_session(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &super::RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
    services: &AppServices,
    stage_path: &Path,
    resources: &mut ContinuityResources,
    target: ContinuityTarget<'_>,
    fixture_tab_id: &TabId,
) -> Result<(), Box<dyn Error>> {
    let setup = window.update(cx, |_, _, app| {
        root.update(app, |root, root_cx| match target {
            ContinuityTarget::Fixture(host_id) => root
                .configure_right_rail_acceptance_staged_agent(
                    host_id,
                    stage_path.to_path_buf(),
                    root_cx,
                ),
            ContinuityTarget::Local => root.configure_right_rail_acceptance_staged_local_agent(
                stage_path.to_path_buf(),
                root_cx,
            ),
        })
    })??;
    let custom_key = format!("custom:{}", setup.launcher_id());
    resources.launcher_key = Some(custom_key.clone());
    poll_root(
        cx,
        root,
        window,
        "Agent 连续性 launcher CAS 与 catalog 读回",
        |root, _, cx| match target {
            ContinuityTarget::Fixture(host_id) => root
                .right_rail_acceptance_agent_launcher_ready(host_id, setup.launcher_id(), cx)
                .map(|ready| ready.then_some(())),
            ContinuityTarget::Local => root
                .right_rail_acceptance_agent_launcher_ready_local(setup.launcher_id(), cx)
                .map(|ready| ready.then_some(())),
        },
    )
    .await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-launcher-ready",
        "isolated_staged_custom_launcher_saved_and_read_back_through_production_catalog",
    )
    .await?;

    let started = window.update(cx, |_, _, app| {
        root.update(app, |root, root_cx| match target {
            ContinuityTarget::Fixture(host_id) => {
                root.start_right_rail_acceptance_agent(host_id, setup.launcher_id(), root_cx)
            }
            ContinuityTarget::Local => {
                root.start_right_rail_acceptance_agent_local(setup.launcher_id(), root_cx)
            }
        })
    })??;
    if !started {
        return Err(io::Error::other(format!(
            "{} Agent continuity create action did not start",
            target.label()
        ))
        .into());
    }
    let created = wait_for_agent_view(
        cx,
        root,
        window,
        target,
        None,
        |view| {
            view.session
                .launcher_key
                .as_ref()
                .is_some_and(|key| key.as_str() == custom_key)
        },
        "continuity Agent projection",
    )
    .await?;
    let agent_session_id = created.session.agent_session_id.clone();
    resources.agent_session_id = Some(agent_session_id.clone());
    let running = wait_for_agent_view(
        cx,
        root,
        window,
        target,
        Some(&agent_session_id),
        |view| {
            view.terminal
                .as_ref()
                .is_some_and(|terminal| terminal.lifecycle == SessionLifecycle::Running)
        },
        "running continuity Agent PTY",
    )
    .await?;
    let terminal_session_id = running
        .terminal
        .as_ref()
        .map(|terminal| terminal.session_id.clone())
        .ok_or_else(|| io::Error::other("continuity Agent has no real terminal session"))?;
    resources.agent_terminal_session_id = Some(terminal_session_id.clone());
    let marker = setup.output_marker().to_owned();
    wait_for_agent_root_text(
        cx,
        root,
        window,
        target,
        &agent_session_id,
        &terminal_session_id,
        &[format!("{marker}-psversion:7"), format!("{marker}-ready")],
        "continuity Agent pwsh 7 ready marker",
    )
    .await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-started",
        "staged_custom_agent_started_on_pwsh7_with_exact_marker_and_no_profile",
    )
    .await?;

    let panel_before = window.update(cx, |_, _, app| {
        root.read(app).right_rail_acceptance_agent_panel_state(app)
    })?;
    if panel_before.panel_tab_id() != Some(&fixture_tab_id)
        || panel_before.selected_agent_session_id() != Some(&agent_session_id)
        || panel_before.selected_terminal_session_id() != Some(&terminal_session_id)
        || panel_before.terminal_lifecycle() != Some(SessionLifecycle::Running)
    {
        return Err(io::Error::other(format!(
            "continuity Agent panel did not expose the exact running selection: {panel_before:?}"
        ))
        .into());
    }
    let identity_before =
        read_agent_continuity_identity(services, &agent_session_id, &terminal_session_id).await?;
    assert_continuity_identity(&identity_before, &identity_before, "before tab switch")?;

    // Overwrite real unfocused output before the persistence involved in history continuation, avoiding unrelated binding write failures masking this regression.
    run_native_window_activity(
        cx,
        root,
        window,
        capture,
        records,
        services,
        target,
        &agent_session_id,
        &terminal_session_id,
        Some(""),
        "agent-continuity-native-window-activity-output",
        "native_second_top_level_window_kept_agent_output_current",
    )
    .await?;
    // After successful creation the production panel stays in the session view; theme and centering evidence must first return to the entry landing page via production "New Chat"
    // or the entry column is unmounted and the session view is mistaken for landing.
    if !window.update(cx, |_, _, app| {
        root.update(app, |root, cx| match target {
            ContinuityTarget::Fixture(host_id) => {
                root.prepare_right_rail_acceptance_agent(host_id, cx)
            }
            ContinuityTarget::Local => root.prepare_right_rail_acceptance_local_agent(cx),
        })
    })?? {
        return Err(io::Error::other("入口主题取证前无法返回新建视图").into());
    }
    wait_for_agent_panel_idle(cx, root, window, target, "入口主题取证前返回列表").await?;
    capture_agent_landing_themes(cx, root, window, capture, records).await?;
    run_native_window_activity(
        cx,
        root,
        window,
        capture,
        records,
        services,
        target,
        &agent_session_id,
        &terminal_session_id,
        None,
        "agent-continuity-native-window-activity-landing",
        "native_second_top_level_window_kept_landing_and_history_filter",
    )
    .await?;

    // Old sessions are entered only from history rows: continue the original running session, keeping the same Agent/terminal identity without creating or rebinding.
    if !window.update(cx, |_, _, app| {
        root.update(app, |root, cx| match target {
            ContinuityTarget::Fixture(host_id) => {
                root.continue_right_rail_acceptance_agent(host_id, &agent_session_id, cx)
            }
            ContinuityTarget::Local => {
                root.continue_right_rail_acceptance_agent_local(&agent_session_id, cx)
            }
        })
    })?? {
        return Err(io::Error::other("历史行继续没有受理运行中会话").into());
    }
    let mut continue_state = String::from("no poll");
    poll_root(
        cx,
        root,
        window,
        "历史行继续保留原 Agent/终端身份",
        |root, _, cx| {
            let state = root.right_rail_acceptance_agent_panel_state(cx);
            let (busy, loading, verified, status) = match target {
                ContinuityTarget::Fixture(host_id) => {
                    root.right_rail_acceptance_agent_operation_state(host_id, cx)?
                }
                ContinuityTarget::Local => {
                    root.right_rail_acceptance_agent_operation_state_local(cx)?
                }
            };
            // The timeout receipt keeps the last projection, distinguishing selection not updated or lifecycle not Running;
            // do not extend the deadline or relax later identity assertions.
            continue_state = format!(
                "busy={busy} loading={loading} verified={verified} status={status:?} selected_agent={:?} selected_terminal={:?} lifecycle={:?} target_terminal={:?} target_generation={:?} session_count={}",
                state.selected_agent_session_id(),
                state.selected_terminal_session_id(),
                state.terminal_lifecycle(),
                state.target_terminal_session_id(),
                state.target_generation(),
                state.session_count(),
            );
            Ok((state.selected_agent_session_id() == Some(&agent_session_id)
                && state.selected_terminal_session_id() == Some(&terminal_session_id)
                && state.terminal_lifecycle() == Some(SessionLifecycle::Running))
            .then_some(()))
        },
    )
    .await
    .map_err(|error| {
        io::Error::other(format!(
            "历史行继续保留原 Agent/终端身份失败；最后投影：{continue_state}；原始错误：{error}"
        ))
    })?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-history-continued",
        "history_continue_kept_the_same_agent_and_terminal_identity",
    )
    .await?;
    wait_for_agent_panel_idle(cx, root, window, target, "历史行继续后刷新完成").await?;
    // History continuation may persist the preferred terminal and advance the binding generation per existing rules; use the post-action state as the
    // baseline for later Tab-switch continuity, avoiding mistaking an explicit action for a rebind during switching.
    let panel_before = window.update(cx, |_, _, app| {
        root.read(app).right_rail_acceptance_agent_panel_state(app)
    })?;
    let identity_before =
        read_agent_continuity_identity(services, &agent_session_id, &terminal_session_id).await?;

    let suffix = &setup.output_marker()[9..];
    let draft_token = format!("continuity-draft-{suffix}");
    write_agent_terminal_input(services, &terminal_session_id, draft_token.clone()).await?;
    wait_for_agent_root_text(
        cx,
        root,
        window,
        target,
        &agent_session_id,
        &terminal_session_id,
        &[draft_token.clone()],
        "Agent CLI draft echo before tab switch",
    )
    .await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-draft-before-switch",
        "same_pty_echoed_the_unsubmitted_draft_while_the_fixture_tab_was_active",
    )
    .await?;

    // The second native activity segment runs after the draft echoed and selection collapsed, proving draft/filter/identity are not lost across window switches.
    run_native_window_activity(
        cx,
        root,
        window,
        capture,
        records,
        services,
        target,
        &agent_session_id,
        &terminal_session_id,
        Some(&draft_token),
        "agent-continuity-native-window-activity-draft",
        "native_second_top_level_window_kept_draft_filter_and_identity",
    )
    .await?;

    // The local isolation entry additionally covers real split of the same Tab: create and switch to A2 via production Split/Focus events,
    // then prove via service identity, panel selection, and draft read-back that the Agent is still bound to A1, finally reclaim A2 explicitly.
    if matches!(target, ContinuityTarget::Local) {
        verify_same_tab_second_pane(
            cx,
            root,
            window,
            capture,
            records,
            services,
            resources,
            fixture_tab_id,
            &agent_session_id,
            &terminal_session_id,
            &draft_token,
        )
        .await?;
    }

    // Pin A1's process identity before switching tabs; after restoring the original Tab it must still be the same SessionId/PID, and that Tab can only
    // return to the original A1 pane, never impersonated by a new pane or another local session.
    let a1_identity_before = match resources.a1_session_id.as_ref() {
        Some(a1_session_id) => {
            let identity = read_continuity_session_identity(services, a1_session_id).await?;
            if identity.lifecycle != SessionLifecycle::Running || identity.process_id.is_none() {
                return Err(io::Error::other(format!(
                    "A1 在切 Tab 前不是带进程身份的 Running 会话：{identity:?}"
                ))
                .into());
            }
            Some(identity)
        }
        None => None,
    };

    let tabs_before = window.update(cx, |_, _, app| {
        root.update(app, |root, _| {
            root.right_rail_acceptance_shell_snapshot()
                .tab_ids()
                .to_vec()
        })
    })?;
    window.update(cx, |_, window, app| {
        root.update(app, |root, cx| {
            root.request_right_rail_acceptance_local_tab(window, cx)
        })
    })?;
    resources.pending_creation = Some("第二个本地 Tab 的 B");
    let other_tab = poll_root(
        cx,
        root,
        window,
        "创建并激活第二个本地 Tab",
        |root, _, _| {
            let snapshot = root.right_rail_acceptance_shell_snapshot();
            let added = snapshot
                .tab_ids()
                .iter()
                .filter(|tab_id| !tabs_before.contains(tab_id))
                .cloned()
                .collect::<Vec<TabId>>();
            // Accept only exactly one new Tab which has become active, avoiding treating duplicate creation or activation failure as success.
            if added.len() != 1 {
                return Ok(None);
            }
            let added = added.into_iter().next().expect("checked one added tab");
            Ok((snapshot.active_tab() == Some(&added)).then_some(added))
        },
    )
    .await?;
    let b_tab = other_tab.clone();
    let b_session = poll_root(
        cx,
        root,
        window,
        "第二个 Tab 的真实本地会话就绪",
        |root, _, _| {
            let panes = root.right_rail_acceptance_terminal_panes(&b_tab);
            if panes.len() != 1 {
                return Ok(None);
            }
            Ok(Some(panes[0].1.clone()))
        },
    )
    .await?;
    if Some(&b_session) == resources.a1_session_id.as_ref()
        || Some(&b_session) == resources.agent_terminal_session_id.as_ref()
        || Some(&b_session) == resources.a2_session_id.as_ref()
    {
        return Err(io::Error::other("第二个 Tab 未暴露独立于本轮既有 PTY 的真实会话").into());
    }
    resources.b_session_id = Some(b_session.clone());
    resources.pending_creation = None;
    // B must be a Running session with a real process ID; A2's pre-close identity stays in resources,
    // excluding both session ID and PID reuse here so A2 residue or rebuild is not mistaken for the new Tab's B.
    let b_identity = read_continuity_session_identity(services, &b_session).await?;
    if b_identity.lifecycle != SessionLifecycle::Running || b_identity.process_id.is_none() {
        return Err(io::Error::other(format!(
            "第二个 Tab 的 B 不是带进程身份的 Running 会话：{b_identity:?}"
        ))
        .into());
    }
    if b_reuses_closed_a2(&b_identity, resources.a2_closed_identity.as_ref()) {
        return Err(io::Error::other(format!(
            "B 复用了已关闭 A2 的 SessionId 或进程身份：B {b_identity:?}, A2 {:?}",
            resources.a2_closed_identity
        ))
        .into());
    }
    let other_tab_for_panel = other_tab.clone();
    poll_root(
        cx,
        root,
        window,
        "第二个 Tab 的 Agent 面板换挂",
        |root, _, cx| {
            let state = root.right_rail_acceptance_agent_panel_state(cx);
            Ok((state.panel_tab_id() == Some(&other_tab_for_panel)
                && state.selected_agent_session_id().is_none()
                && state.panel_entity_id() != panel_before.panel_entity_id())
            .then_some(()))
        },
    )
    .await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-other-tab-active",
        "second_production_tab_became_active_with_its_own_agent_panel_and_no_selection",
    )
    .await?;

    let identity_hidden =
        read_agent_continuity_identity(services, &agent_session_id, &terminal_session_id).await?;
    assert_continuity_identity(
        &identity_before,
        &identity_hidden,
        "while the other tab is active",
    )?;

    let hidden_marker = format!("{marker}-stage");
    publish_continuity_stage(services, stage_path).await?;
    let hidden_text = wait_for_hidden_agent_text(
        cx,
        services,
        &agent_session_id,
        &terminal_session_id,
        &hidden_marker,
    )
    .await?;
    // Under narrow columns/200% the marker may wrap; recheck on whitespace-stripped text like the wait function.
    let normalized_hidden: String = hidden_text
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    if !normalized_hidden.contains(&hidden_marker) {
        return Err(io::Error::other(
            "hidden Agent PTY did not return the synchronized stage output",
        )
        .into());
    }
    // The second controlled stage only proves the background PTY can respond to the same trigger file again; this is bounded two-stage verification,
    // not exaggerating two successes into "unlimited continuous output". The template outputs another stage marker after each trigger file consumption.
    publish_continuity_stage(services, stage_path).await?;
    // The second call only verifies the background PTY responds to the same trigger file again, with output content already covered by the previous stage assertion;
    // timeout or read failure still returns errors inside the function, so discarding the return value here is safe.
    let _hidden_text = wait_for_hidden_stage_count(
        cx,
        services,
        &agent_session_id,
        &terminal_session_id,
        &hidden_marker,
        2,
    )
    .await?;
    let active_after_hidden = window.update(cx, |_, _, app| {
        root.update(app, |root, _| {
            let snapshot = root.right_rail_acceptance_shell_snapshot();
            snapshot.active_tab().cloned()
        })
    })?;
    if active_after_hidden.as_ref() != Some(&other_tab) {
        return Err(io::Error::other(
            "Agent hidden output was observed after the second tab stopped being active",
        )
        .into());
    }
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-hidden-output-observed",
        "two_bounded_synchronized_stage_outputs_read_from_the_agent_pty_while_the_other_tab_remained_active",
    )
    .await?;

    let restored = window.update(cx, |_, window, app| {
        root.update(app, |root, cx| {
            root.restore_right_rail_acceptance_fixture_tab(&fixture_tab_id, window, cx)
        })
    })?;
    if !restored {
        return Err(
            io::Error::other("continuity flow could not restore the original fixture tab").into(),
        );
    }
    poll_root(
        cx,
        root,
        window,
        "切回原 Tab 并恢复 Agent 面板",
        |root, _, cx| {
            let state = root.right_rail_acceptance_agent_panel_state(cx);
            Ok((state.panel_tab_id() == Some(&fixture_tab_id)
                && state.panel_entity_id() == panel_before.panel_entity_id()
                && state.selected_agent_session_id() == Some(&agent_session_id)
                && state.selected_terminal_session_id() == Some(&terminal_session_id)
                && state.terminal_lifecycle() == Some(SessionLifecycle::Running))
            .then_some(()))
        },
    )
    .await?;
    let returned_text = wait_for_agent_root_text(
        cx,
        root,
        window,
        target,
        &agent_session_id,
        &terminal_session_id,
        &[
            format!("{marker}-ready"),
            draft_token.clone(),
            hidden_marker.clone(),
        ],
        "complete Agent output after switching back",
    )
    .await?;
    // The right-rail terminal is narrow and the marker may wrap; recheck on whitespace-stripped text like wait_for_agent_root_text,
    // avoiding mistaking wrapped rendering for lost output or draft after switching tabs.
    let normalized_returned: String = returned_text
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    if !normalized_returned.contains(&draft_token) || !normalized_returned.contains(&hidden_marker)
    {
        return Err(io::Error::other(
            "Agent output or draft was lost while another tab was active",
        )
        .into());
    }
    let panel_after = window.update(cx, |_, _, app| {
        root.read(app).right_rail_acceptance_agent_panel_state(app)
    })?;
    if panel_after.panel_entity_id() != panel_before.panel_entity_id()
        || panel_after.selected_agent_session_id() != panel_before.selected_agent_session_id()
        || panel_after.selected_terminal_session_id() != panel_before.selected_terminal_session_id()
        || panel_after.target_generation() != panel_before.target_generation()
        || panel_after.target_terminal_session_id() != panel_before.target_terminal_session_id()
        || panel_after.session_count() != panel_before.session_count()
        || panel_after.history_mode() != panel_before.history_mode()
    {
        return Err(io::Error::other(format!(
            "continuity panel identity changed across tabs: before {panel_before:?}, after {panel_after:?}"
        ))
        .into());
    }
    let identity_after =
        read_agent_continuity_identity(services, &agent_session_id, &terminal_session_id).await?;
    assert_continuity_identity(&identity_before, &identity_after, "after switching back")?;
    // After switching back to the original Tab, recheck A1's pane/session and PID continuity; seeing old output or the panel still selecting the same
    // SessionId is insufficient to prove the original pane process was not replaced.
    if let (Some(a1_pane_id), Some(a1_session_id), Some(a1_before)) = (
        resources.a1_pane_id.as_ref(),
        resources.a1_session_id.as_ref(),
        a1_identity_before.as_ref(),
    ) {
        let panes = window.update(cx, |_, _, app| {
            root.read(app)
                .right_rail_acceptance_terminal_panes(&fixture_tab_id)
        })?;
        if panes != vec![(a1_pane_id.clone(), a1_session_id.clone())] {
            return Err(io::Error::other(format!(
                "切回原 Tab 后 A1 pane/session 身份改变：expected {:?}/{:?}, actual {panes:?}",
                a1_pane_id, a1_session_id
            ))
            .into());
        }
        let a1_after = read_continuity_session_identity(services, a1_session_id).await?;
        if !continuity_running_identity_continues(a1_before, &a1_after) {
            return Err(io::Error::other(format!(
                "切回原 Tab 后 A1 的 Running/PID 身份改变：before {a1_before:?}, after {a1_after:?}"
            ))
            .into());
        }
    }
    if let Some(b_session_id) = resources.b_session_id.as_ref() {
        let b_after = read_continuity_session_identity(services, b_session_id).await?;
        if !continuity_running_identity_continues(&b_identity, &b_after) {
            return Err(io::Error::other(format!(
                "切回原 Tab 后 B 的 Running/PID 身份改变：before {b_identity:?}, after {b_after:?}"
            ))
            .into());
        }
    }
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-returned",
        "same_panel_entity_agent_pty_target_binding_and_complete_output_returned",
    )
    .await?;

    write_agent_terminal_input(services, &terminal_session_id, "\r".to_owned()).await?;
    wait_for_agent_root_text(
        cx,
        root,
        window,
        target,
        &agent_session_id,
        &terminal_session_id,
        &[format!("{marker}-line:{draft_token}")],
        "submitted Agent draft after switching back",
    )
    .await?;
    let return_stage = format!("return-{suffix}");
    write_agent_terminal_input(services, &terminal_session_id, format!("{return_stage}\r")).await?;
    wait_for_agent_root_text(
        cx,
        root,
        window,
        target,
        &agent_session_id,
        &terminal_session_id,
        &[format!("{marker}-line:{return_stage}")],
        "post-return Agent output",
    )
    .await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-resumed-input",
        "draft_was_submitted_and_new_input_was_accepted_by_the_same_agent_pty",
    )
    .await?;

    // After returning to the entry, "Enter" always creates new: obtains a new Agent/terminal identity without restoring the old session; then exit the extra session,
    // ensuring the later no-Running step is not disturbed by it.
    if !window.update(cx, |_, _, app| {
        root.update(app, |root, cx| match target {
            ContinuityTarget::Fixture(host_id) => {
                root.prepare_right_rail_acceptance_agent(host_id, cx)
            }
            ContinuityTarget::Local => root.prepare_right_rail_acceptance_local_agent(cx),
        })
    })?? {
        return Err(io::Error::other("入口新建前无法返回新建视图").into());
    }
    wait_for_agent_panel_idle(cx, root, window, target, "入口新建前返回列表").await?;
    resources.pending_creation = Some("入口新建 Agent");
    if !window.update(cx, |_, _, app| {
        root.update(app, |root, cx| match target {
            ContinuityTarget::Fixture(host_id) => {
                root.start_right_rail_acceptance_agent(host_id, setup.launcher_id(), cx)
            }
            ContinuityTarget::Local => {
                root.start_right_rail_acceptance_agent_local(setup.launcher_id(), cx)
            }
        })
    })?? {
        return Err(io::Error::other("入口没有发起新建").into());
    }
    let new_chat = wait_for_agent_view(
        cx,
        root,
        window,
        target,
        None,
        |view| {
            view.session.agent_session_id != agent_session_id
                && view
                    .terminal
                    .as_ref()
                    .is_some_and(|terminal| terminal.lifecycle == SessionLifecycle::Running)
        },
        "entry new chat",
    )
    .await?;
    let new_agent_session_id = new_chat.session.agent_session_id.clone();
    let new_terminal_session_id = new_chat
        .terminal
        .as_ref()
        .map(|terminal| terminal.session_id.clone())
        .ok_or_else(|| io::Error::other("入口新建没有真实终端"))?;
    if new_agent_session_id == agent_session_id || new_terminal_session_id == terminal_session_id {
        return Err(io::Error::other("入口新建复用了原 Agent 或终端身份").into());
    }
    resources.extra_agent_sessions.push((
        new_agent_session_id.clone(),
        new_terminal_session_id.clone(),
    ));
    resources.pending_creation = None;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-entry-new-chat",
        "entry_created_a_distinct_running_agent_and_terminal",
    )
    .await?;

    // Wait for the extra CLI's ready marker first, then send exit, avoiding misjudging startup input buffering as exit failure.
    wait_for_agent_root_text(
        cx,
        root,
        window,
        target,
        &new_agent_session_id,
        &new_terminal_session_id,
        &[format!("{}-ready", setup.output_marker())],
        "entry explicit new chat marker",
    )
    .await?;
    write_agent_terminal_input(services, &new_terminal_session_id, "exit\r".to_owned()).await?;
    wait_for_agent_output(
        cx,
        root,
        window,
        target,
        &new_agent_session_id,
        &new_terminal_session_id,
        AgentOutputExpectation {
            marker: setup.output_marker(),
            lifecycle: SessionLifecycle::Exited,
        },
    )
    .await?;
    // After the explicitly created CLI exits the panel may still be refreshing history; wait for busy/loading convergence and reverify,
    // then switch back to the original running session, avoiding mistaking the refresh window for "cannot switch back".
    wait_for_agent_panel_idle(cx, root, window, target, "入口显式新建退出后刷新完成").await?;
    if !window.update(cx, |_, _, app| {
        root.update(app, |root, cx| match target {
            ContinuityTarget::Fixture(host_id) => {
                root.continue_right_rail_acceptance_agent(host_id, &agent_session_id, cx)
            }
            ContinuityTarget::Local => {
                root.continue_right_rail_acceptance_agent_local(&agent_session_id, cx)
            }
        })
    })?? {
        return Err(io::Error::other("入口新建后无法从历史切回原运行会话").into());
    }
    poll_root(
        cx,
        root,
        window,
        "入口新建后从历史切回原 Agent",
        |root, _, cx| {
            let state = root.right_rail_acceptance_agent_panel_state(cx);
            Ok(
                (state.selected_agent_session_id() == Some(&agent_session_id)
                    && state.selected_terminal_session_id() == Some(&terminal_session_id)
                    && state.terminal_lifecycle() == Some(SessionLifecycle::Running))
                .then_some(()),
            )
        },
    )
    .await?;

    write_agent_terminal_input(services, &terminal_session_id, "exit\r".to_owned()).await?;
    let (lifecycle, _) = wait_for_agent_output(
        cx,
        root,
        window,
        target,
        &agent_session_id,
        &terminal_session_id,
        AgentOutputExpectation {
            marker: setup.output_marker(),
            lifecycle: SessionLifecycle::Exited,
        },
    )
    .await?;
    if lifecycle != SessionLifecycle::Exited {
        return Err(io::Error::other("continuity Agent did not exit normally").into());
    }
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-exited",
        "same_agent_pty_accepted_exit_and_reached_exited_after_resuming_from_the_other_tab",
    )
    .await?;

    // After stopping with no Running (history still present): "Enter" still only creates new and does not restore ended records.
    if !window.update(cx, |_, _, app| {
        root.update(app, |root, cx| match target {
            ContinuityTarget::Fixture(host_id) => {
                root.prepare_right_rail_acceptance_agent(host_id, cx)
            }
            ContinuityTarget::Local => root.prepare_right_rail_acceptance_local_agent(cx),
        })
    })?? {
        return Err(io::Error::other("无 Running 入口新建前无法返回新建视图").into());
    }
    wait_for_agent_panel_idle(cx, root, window, target, "无 Running 入口新建前返回列表").await?;
    resources.pending_creation = Some("无 Running 入口新建 Agent");
    if !window.update(cx, |_, _, app| {
        root.update(app, |root, cx| match target {
            ContinuityTarget::Fixture(host_id) => {
                root.start_right_rail_acceptance_agent(host_id, setup.launcher_id(), cx)
            }
            ContinuityTarget::Local => {
                root.start_right_rail_acceptance_agent_local(setup.launcher_id(), cx)
            }
        })
    })?? {
        return Err(io::Error::other("无 Running 时“进入”没有直接新建").into());
    }
    let direct_chat = wait_for_agent_view(
        cx,
        root,
        window,
        target,
        None,
        |view| {
            view.session.agent_session_id != agent_session_id
                && view
                    .terminal
                    .as_ref()
                    .is_some_and(|terminal| terminal.lifecycle == SessionLifecycle::Running)
        },
        "entry direct create without running chat",
    )
    .await?;
    let direct_agent_session_id = direct_chat.session.agent_session_id.clone();
    let direct_terminal_session_id = direct_chat
        .terminal
        .as_ref()
        .map(|terminal| terminal.session_id.clone())
        .ok_or_else(|| io::Error::other("无 Running 入口直接新建没有真实终端"))?;
    if direct_agent_session_id == agent_session_id
        || direct_terminal_session_id == terminal_session_id
        || resources
            .extra_agent_sessions
            .iter()
            .any(|(extra_agent_id, extra_terminal_id)| {
                *extra_agent_id == direct_agent_session_id
                    || *extra_terminal_id == direct_terminal_session_id
            })
    {
        return Err(io::Error::other(
            "无 Running 入口直接新建复用了原会话或已退出额外会话的 Agent/PTY 身份",
        )
        .into());
    }
    resources.extra_agent_sessions.push((
        direct_agent_session_id.clone(),
        direct_terminal_session_id.clone(),
    ));
    resources.pending_creation = None;
    wait_for_agent_root_text(
        cx,
        root,
        window,
        target,
        &direct_agent_session_id,
        &direct_terminal_session_id,
        &[format!("{}-ready", setup.output_marker())],
        "entry direct create marker",
    )
    .await?;
    poll_root(
        cx,
        root,
        window,
        "无 Running 入口直接新建并选中新会话",
        |root, _, cx| {
            let state = root.right_rail_acceptance_agent_panel_state(cx);
            Ok(
                (state.selected_agent_session_id() == Some(&direct_agent_session_id)
                    && state.terminal_lifecycle() == Some(SessionLifecycle::Running))
                .then_some(()),
            )
        },
    )
    .await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-entry-after-exit-direct-create",
        "entry_created_a_new_running_chat_when_no_running_chat_remained",
    )
    .await?;

    // With four real history rows, additionally test the fixed viewport: default three complete, fourth outside internal scroll range, wheel reaches the last row.
    let mut known_agent_ids = vec![agent_session_id.clone()];
    known_agent_ids.extend(
        resources
            .extra_agent_sessions
            .iter()
            .map(|(agent_id, _)| agent_id.clone()),
    );
    verify_history_fixed_viewport(
        cx,
        root,
        window,
        capture,
        records,
        resources,
        target,
        setup.launcher_id(),
        setup.output_marker(),
        &known_agent_ids,
    )
    .await?;
    Ok(())
}

/// Use production Split/Focus events in the same Tab to create a second real local pane, verifying the Agent stays bound to A1 and draft,
/// panel entity, and preferred binding stay unchanged, finally reclaiming A2 via production pane close and reading back registry and pane convergence.
/// A2 creation, focus, and reclaim never use acceptance setters to fake or service-level close bypassing UI resource state.
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
async fn verify_same_tab_second_pane(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &super::RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
    services: &AppServices,
    resources: &mut ContinuityResources,
    tab_id: &TabId,
    agent_session_id: &AgentSessionId,
    agent_terminal_session_id: &SessionId,
    draft_token: &str,
) -> Result<(), Box<dyn Error>> {
    let (a1_pane, a1_session) = window.update(cx, |_, _, app| {
        let mut panes = root.read(app).right_rail_acceptance_terminal_panes(tab_id);
        if panes.len() != 1 {
            return Err(format!(
                "同一 Tab 分屏前应恰有一个 Ready 本地 pane，实际 {}",
                panes.len()
            ));
        }
        Ok(panes.remove(0))
    })??;
    if a1_session == *agent_terminal_session_id {
        return Err(io::Error::other("A1 pane session 不能等同于 Agent PTY").into());
    }
    if resources
        .a1_session_id
        .as_ref()
        .is_some_and(|session_id| session_id != &a1_session)
    {
        return Err(io::Error::other("A1 pane 与会话创建阶段记录的身份不一致").into());
    }
    if resources
        .a1_pane_id
        .as_ref()
        .is_some_and(|pane_id| pane_id != &a1_pane)
    {
        return Err(io::Error::other("A1 pane 与会话创建阶段记录的 PaneId 不一致").into());
    }
    resources
        .a1_session_id
        .get_or_insert_with(|| a1_session.clone());
    // Record A1's actual PaneId; after switching back to the original Tab it must still be carried by the same pane/session pair, not merely
    // the same SessionId selected in the panel, to claim the original pane is unchanged.
    resources.a1_pane_id = Some(a1_pane.clone());
    let panel_before = window.update(cx, |_, _, app| {
        root.read(app).right_rail_acceptance_agent_panel_state(app)
    })?;
    let identity_before =
        read_agent_continuity_identity(services, agent_session_id, agent_terminal_session_id)
            .await?;
    assert_continuity_identity(&identity_before, &identity_before, "before same-tab split")?;

    window.update(cx, |_, window, app| {
        root.update(app, |root, cx| {
            root.request_right_rail_acceptance_local_split(
                tab_id.clone(),
                a1_pane.clone(),
                window,
                cx,
            )
        })
    })?;
    resources.pending_creation = Some("同一 Tab 的 A2 分屏");
    let (a2_pane, a2_session) = poll_root(
        cx,
        root,
        window,
        "同一 Tab 创建第二个真实本地 pane",
        |root, _, _| {
            let panes = root.right_rail_acceptance_terminal_panes(tab_id);
            if panes.len() != 2 {
                return Ok(None);
            }
            let added = panes
                .into_iter()
                .filter(|(pane, session)| {
                    pane != &a1_pane
                        && session != &a1_session
                        && session != agent_terminal_session_id
                })
                .collect::<Vec<_>>();
            // Accept only exactly one new pane/session, avoiding mistaking a remounted original pane or the Agent PTY for A2.
            if added.len() != 1 {
                return Ok(None);
            }
            let Some((pane, session)) = added.into_iter().next() else {
                return Ok(None);
            };
            Ok(Some((pane, session)))
        },
    )
    .await?;
    if a2_session == a1_session || a2_session == *agent_terminal_session_id {
        return Err(io::Error::other("A2 必须是独立于 A1 与 Agent PTY 的真实会话").into());
    }
    // Register immediately once the split exposes a new real session; if later Running or focus checks fail,
    // abnormal cleanup can still close A2 by this identity instead of scanning the whole Tab.
    resources.a2_session_id = Some(a2_session.clone());
    resources.pending_creation = None;
    // Freeze A2's session and process identity first, then close explicitly; later B verification must exclude this closed identity,
    // so removing A2 from the cleanup set does not lose evidence that B is not a reuse of A2.
    let a2_identity = read_continuity_session_identity(services, &a2_session).await?;
    if a2_identity.lifecycle != SessionLifecycle::Running || a2_identity.process_id.is_none() {
        return Err(io::Error::other(format!(
            "A2 分屏后未进入带进程身份的 Running 真实会话：{a2_identity:?}"
        ))
        .into());
    }
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-same-tab-second-pane-ready",
        "production_split_event_created_a_second_running_local_pane_and_session_in_the_same_tab",
    )
    .await?;

    window.update(cx, |_, window, app| {
        root.update(app, |root, cx| {
            root.request_right_rail_acceptance_focus_local_pane(
                tab_id.clone(),
                a2_pane.clone(),
                window,
                cx,
            )
        })
    })?;
    poll_root(
        cx,
        root,
        window,
        "生产事件把同一 Tab 焦点切到 A2",
        |root, _, _| {
            let focused = root.right_rail_acceptance_focused_terminal();
            Ok(
                (focused == Some((tab_id.clone(), a2_pane.clone(), a2_session.clone())))
                    .then_some(()),
            )
        },
    )
    .await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-same-tab-focus-switched",
        "production_focus_event_moved_the_active_pane_to_the_second_real_local_session",
    )
    .await?;

    wait_for_agent_root_text(
        cx,
        root,
        window,
        ContinuityTarget::Local,
        agent_session_id,
        agent_terminal_session_id,
        &[draft_token.to_owned()],
        "Agent draft while the same-tab second pane is focused",
    )
    .await?;
    let panel_after = window.update(cx, |_, _, app| {
        root.read(app).right_rail_acceptance_agent_panel_state(app)
    })?;
    if panel_after.panel_tab_id() != Some(tab_id)
        || panel_after.panel_entity_id() != panel_before.panel_entity_id()
        || panel_after.selected_agent_session_id() != panel_before.selected_agent_session_id()
        || panel_after.selected_terminal_session_id() != panel_before.selected_terminal_session_id()
        || panel_after.target_generation() != panel_before.target_generation()
        || panel_after.target_terminal_session_id() != panel_before.target_terminal_session_id()
        || panel_after.session_count() != panel_before.session_count()
        || panel_after.history_mode() != panel_before.history_mode()
        || panel_after.terminal_lifecycle() != Some(SessionLifecycle::Running)
    {
        return Err(io::Error::other(format!(
            "聚焦同一 Tab 的 A2 后 Agent 面板或首选绑定发生变化：before {panel_before:?}, after {panel_after:?}"
        ))
        .into());
    }
    let identity_after =
        read_agent_continuity_identity(services, agent_session_id, agent_terminal_session_id)
            .await?;
    assert_continuity_identity(
        &identity_before,
        &identity_after,
        "while the same-tab second pane is focused",
    )?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-same-tab-continuity-preserved",
        "same_agent_pty_draft_panel_entity_and_preferred_binding_survived_focusing_a2",
    )
    .await?;

    window.update(cx, |_, window, app| {
        root.update(app, |root, cx| {
            root.request_right_rail_acceptance_focus_local_pane(
                tab_id.clone(),
                a1_pane.clone(),
                window,
                cx,
            )
        })
    })?;
    poll_root(
        cx,
        root,
        window,
        "生产事件把焦点恢复到 A1",
        |root, _, _| {
            let focused = root.right_rail_acceptance_focused_terminal();
            Ok(
                (focused == Some((tab_id.clone(), a1_pane.clone(), a1_session.clone())))
                    .then_some(()),
            )
        },
    )
    .await?;
    // Reclaim A2 via the production UI close path (Close event -> controller -> Root resource close -> remove_closed_session):
    // only this path removes the pane from workspace_runtime and layout. Calling service-level
    // close_until only closes the PTY, leaving a dead-session pane in Ready state, so the later single-pane assertion necessarily fails.
    let (a2_pane_for_close, a2_session_for_close) = (a2_pane.clone(), a2_session.clone());
    window.update(cx, |_, window, app| {
        root.update(app, |root, cx| {
            root.right_rail_acceptance_close_pane(
                tab_id.clone(),
                a2_pane_for_close,
                a2_session_for_close,
                window,
                cx,
            )
        })
    })?;
    // Wait for real reclaim convergence; three conditions must all hold:
    // 1) Registry read-back authoritative lifecycle is Closed (`Exited` only means the child ended, while ManagedSession still holds
    //    writer, engine, and pending cleanup ownership, so it cannot be considered reclaimed); when the entry is removed read-back also folds to Closed;
    // 2) Runtime pane and session mappings have both disappeared — `right_rail_acceptance_terminal_panes` filters non-layout and non-Ready panes,
    //    so it cannot prove a Closing pane in workspace_runtime was removed;
    // 3) The committed layout no longer references A2. The candidate layout synchronously removes A2 at controller `begin_close_pane`,
    //    so checking only layout or only Ready panes passes early before close completes.
    // After list finds the entry, runtime_metadata may return NotFound if close removes it at that moment; retry only within the absolute deadline,
    // and fail on deadline or other errors, never inferring closed from "cannot read".
    let convergence_deadline = Instant::now() + super::PANEL_FRAME_TIMEOUT;
    let mut last_registry: Option<ContinuitySessionIdentity> = None;
    // Do not pre-seed a success value: only a poll that truly ran has a "latest" result, avoiding treating unobserved as converged.
    let mut last_removal: Option<Result<(), String>>;
    let a2_closed_lifecycle = loop {
        let registry = read_continuity_session_identity(services, &a2_session).await;
        let deadline_reached = Instant::now() >= convergence_deadline;
        let registry = match continuity_convergence_step(registry, deadline_reached)? {
            ContinuityConvergenceStep::Observed(identity) => Some(identity),
            ContinuityConvergenceStep::Retry => None,
        };
        let (removal, panes) = window.update(cx, |_, _, app| {
            let root = root.read(app);
            (
                root.right_rail_acceptance_pane_removed(tab_id, &a2_pane, &a2_session),
                root.right_rail_acceptance_terminal_panes(tab_id),
            )
        })?;
        let registry_converged = registry
            .as_ref()
            .is_some_and(|registry| registry.lifecycle == SessionLifecycle::Closed);
        let panes_converged = panes == vec![(a1_pane.clone(), a1_session.clone())];
        last_registry = registry.or(last_registry);
        last_removal = Some(removal.clone());
        if registry_converged && removal.is_ok() && panes_converged {
            break SessionLifecycle::Closed;
        }
        if deadline_reached {
            return Err(io::Error::other(format!(
                "A2 经生产关闭路径后未同时收敛：注册表 {last_registry:?}，存在性 {last_removal:?}，\
                 Ready pane {panes:?}（期望仅 {:?}/{:?}）",
                a1_pane, a1_session
            ))
            .into());
        }
        cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
    };
    resources.a2_closed_identity = Some(ContinuitySessionIdentity {
        lifecycle: a2_closed_lifecycle,
        ..a2_identity
    });
    resources.a2_session_id = None;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "agent-continuity-same-tab-second-pane-reclaimed",
        "a2_was_closed_through_the_production_ui_close_path_and_both_pane_and_registry_converged",
    )
    .await?;
    Ok(())
}

/// Read registry lifecycle and PTY process ID of any real local session; query only by exact SessionId,
/// never scanning Tabs or guessing targets, avoiding treating other panes in the same Tab as this round's resources.
/// Skip `runtime_metadata` only when the registry no longer has the entry (removed on close success, missing means converged);
/// while the entry exists, metadata read failures must propagate as-is, never swallowed into `process_id=None` making Running/PID assertions
/// fail with ambiguous identity differences and mask real registry or cancel causes. The return type keeps `AppError` without boxing immediately,
/// so the reclaim poll can narrow the `NotFound` race by public error code while other errors still fail as-is.
///
/// @author kongweiguang
async fn read_continuity_session_identity(
    services: &AppServices,
    session_id: &SessionId,
) -> AppResult<ContinuitySessionIdentity> {
    let sessions = services.sessions.clone();
    let session_id = session_id.clone();
    let lookup_id = session_id.clone();
    let metadata_id = session_id.clone();
    let (lifecycle, metadata) = services
        .executor
        .run(move |_cancellation| async move {
            let lifecycle = sessions
                .list(SessionFilter::default())
                .await?
                .into_iter()
                .find(|item| item.session_id == lookup_id)
                .map(|item| item.lifecycle);
            // Read metadata only when the entry still exists; keep the result as AppResult instead of `?` immediately, so "read failure" and
            // "entry disappeared" are handled separately in pure functions, avoiding folding failures into process_id=None.
            let metadata = match lifecycle {
                Some(_) => Some(
                    sessions
                        .runtime_metadata(metadata_id)
                        .await
                        .map(|metadata| metadata.process_id),
                ),
                None => None,
            };
            Ok::<_, kerminal_application::AppError>((lifecycle, metadata))
        })
        .await?;
    continuity_session_observation(session_id, lifecycle, metadata)
}

/// Classification of one registry read by the reclaim poll. After `list` finds the entry, `runtime_metadata` returns
/// `NotFound` if close removes it at that moment; this is a retryable race, not reclaim evidence; retry only within the absolute deadline, fail as-is on deadline or other errors,
/// and never infer closed without authoritative read-back.
///
/// @author kongweiguang
#[derive(Debug)]
enum ContinuityConvergenceStep {
    Observed(ContinuitySessionIdentity),
    Retry,
}

/// Treat only `NotFound` as a possibly concurrent-removal retryable race, and require the absolute deadline not yet reached;
/// all other errors (including cancel, timeout, infrastructure failure) keep type and source and return immediately.
///
/// @author kongweiguang
fn continuity_convergence_step(
    observed: AppResult<ContinuitySessionIdentity>,
    deadline_reached: bool,
) -> Result<ContinuityConvergenceStep, AppError> {
    match observed {
        Ok(identity) => Ok(ContinuityConvergenceStep::Observed(identity)),
        Err(error) if !deadline_reached && error.public_code() == PublicErrorCode::NotFound => {
            Ok(ContinuityConvergenceStep::Retry)
        }
        Err(error) => Err(error),
    }
}

/// Fold "registry lifecycle + optional metadata result" into identity evidence. Pure function so
/// "entry missing = Closed" and "entry exists but read failed = fail as-is" boundaries are pinned by unit tests,
/// without real session services or windows. The metadata result corresponds to `SessionRuntimeMetadata.process_id`,
/// and the process ID itself may be missing, so the inner type stays `Option<u32>`, never conflating "no metadata result" with "no process ID".
///
/// @author kongweiguang
fn continuity_session_observation(
    session_id: SessionId,
    lifecycle: Option<SessionLifecycle>,
    metadata: Option<AppResult<Option<u32>>>,
) -> AppResult<ContinuitySessionIdentity> {
    let process_id = match (lifecycle, metadata) {
        // Registry removed: the converged form of close success, with no runtime metadata to read.
        (None, None) => None,
        // Entry still present but missing metadata result is an internal inconsistency; fail explicitly instead of guessing closed.
        (Some(_), None) => {
            return Err(AppError::conflict(
                "Agent 连续性会话仍在注册表中，但缺少运行时元数据读取结果",
            ));
        }
        (None, Some(_)) => {
            return Err(AppError::conflict(
                "Agent 连续性会话已不在注册表中，却仍读取了运行时元数据",
            ));
        }
        (Some(_), Some(result)) => result?,
    };
    Ok(ContinuitySessionIdentity {
        session_id,
        process_id,
        // Treat registry removal as Closed; only for evidence of closed resources, while Running assertions are explicitly required
        // by callers as Some(Running), never treating a missing entry as still alive.
        lifecycle: lifecycle.unwrap_or(SessionLifecycle::Closed),
    })
}

/// `RuntimeMetadata` process_id may be missing, and identity continuity must require a process ID before close; only
/// the same SessionId is insufficient to prove the PTY was not rebuilt after close, so compare lifecycle, Running, and PID together.
///
/// @author kongweiguang
fn continuity_running_identity_continues(
    before: &ContinuitySessionIdentity,
    current: &ContinuitySessionIdentity,
) -> bool {
    current.lifecycle == SessionLifecycle::Running
        && current.process_id.is_some()
        && current.process_id == before.process_id
        && current.session_id == before.session_id
}

/// B must exclude both the closed A2's SessionId and process ID; comparing only one mistakes PID reuse or residual
/// sessions for the new Tab's independent resource.
///
/// @author kongweiguang
fn b_reuses_closed_a2(
    b: &ContinuitySessionIdentity,
    a2: Option<&ContinuitySessionIdentity>,
) -> bool {
    a2.is_some_and(|a2| {
        b.session_id == a2.session_id || (b.process_id.is_some() && b.process_id == a2.process_id)
    })
}

/// Read the Agent/PTY identity directly from shared services; do not rely on Root's current selection during switching or start a second watcher.
///
/// @author kongweiguang
async fn read_agent_continuity_identity(
    services: &AppServices,
    agent_session_id: &AgentSessionId,
    terminal_session_id: &SessionId,
) -> Result<AgentContinuityIdentity, Box<dyn Error>> {
    let agents = services
        .agents
        .clone()
        .ok_or_else(|| io::Error::other("continuity acceptance lacks AgentService"))?;
    let sessions = services.sessions.clone();
    let agent_id = agent_session_id.clone();
    let terminal_id = terminal_session_id.clone();
    let (view, listed, metadata) = services
        .executor
        .run(move |cancellation| async move {
            let view = agents.get(agent_id, cancellation.clone()).await?;
            let listed = agents.list(cancellation.clone()).await?;
            let metadata: SessionRuntimeMetadata = sessions.runtime_metadata(terminal_id).await?;
            Ok::<_, kerminal_application::AppError>((view, listed, metadata))
        })
        .await?;
    // The flow already obtained and keeps using the same terminal session; a projection suddenly lacking terminal means the Agent
    // view disagrees with expectations. Never generate a random SessionId as substitute: that only makes later identity comparison report
    // "identity changed", hiding the real cause and corresponding to no real process.
    let terminal = view.terminal.as_ref().ok_or_else(|| {
        io::Error::other(format!(
            "Agent continuity view lost its terminal while expecting {terminal_session_id}"
        ))
    })?;
    Ok(AgentContinuityIdentity {
        terminal_session_id: terminal.session_id.clone(),
        lifecycle: terminal.lifecycle,
        status: view.session.status,
        target: view.session.target.clone(),
        process_id: metadata.process_id,
        resume_recovery_present: view.resume_recovery.is_some(),
        agent_session_ids: listed
            .iter()
            .map(|view| view.session.agent_session_id.to_string())
            .collect(),
    })
}

/// Before and after switching, only identity, lifecycle, binding, and session set may stay unchanged; any difference means creation, recovery, stop, or rebind occurred.
///
/// @author kongweiguang
fn assert_continuity_identity(
    before: &AgentContinuityIdentity,
    current: &AgentContinuityIdentity,
    phase: &str,
) -> Result<(), Box<dyn Error>> {
    if current.terminal_session_id != before.terminal_session_id {
        return Err(io::Error::other(format!("Agent PTY identity changed {phase}")).into());
    }
    if current.lifecycle != SessionLifecycle::Running {
        return Err(io::Error::other(format!(
            "Agent PTY stopped {phase}: {:?}",
            current.lifecycle
        ))
        .into());
    }
    if current.status != AgentSessionStatus::Active {
        return Err(io::Error::other(format!(
            "Agent session left Active {phase}: {:?}",
            current.status
        ))
        .into());
    }
    if current.target != before.target {
        return Err(io::Error::other(format!(
            "Agent preferred target changed {phase}: before {:?}, after {:?}",
            before.target, current.target
        ))
        .into());
    }
    if before.process_id.is_none() || current.process_id != before.process_id {
        return Err(io::Error::other(format!(
            "Agent PTY process identity changed {phase}: before {:?}, after {:?}",
            before.process_id, current.process_id
        ))
        .into());
    }
    if current.resume_recovery_present {
        return Err(io::Error::other(format!("Agent entered resume recovery {phase}")).into());
    }
    if current.agent_session_ids != before.agent_session_ids {
        return Err(
            io::Error::other(format!("Agent history gained or lost sessions {phase}")).into(),
        );
    }
    Ok(())
}

/// Write to the same Agent PTY through shared services; while hidden do not borrow Root input binding and do not change owner/generation.
///
/// @author kongweiguang
async fn write_agent_terminal_input(
    services: &AppServices,
    terminal_session_id: &SessionId,
    text: String,
) -> Result<(), Box<dyn Error>> {
    let sessions = services.sessions.clone();
    let session_id = terminal_session_id.clone();
    services
        .executor
        .run(move |_| async move {
            sessions
                .write_input(session_id, TerminalInputEvent::Text(text))
                .await
        })
        .await?;
    Ok(())
}

/// Read render text and lifecycle of the explicit Agent/PTY; while B is active use it to prove A still produces new output.
///
/// @author kongweiguang
async fn read_hidden_agent_terminal(
    services: &AppServices,
    agent_session_id: &AgentSessionId,
    terminal_session_id: &SessionId,
) -> Result<(SessionLifecycle, String), Box<dyn Error>> {
    let sessions = services.sessions.clone();
    let owner = SessionOwner::Agent {
        agent_session_id: agent_session_id.clone(),
    };
    let terminal_id = terminal_session_id.clone();
    let (lifecycle, text) = services
        .executor
        .run(move |_| async move {
            let snapshot = sessions
                .render_snapshot(terminal_id.clone(), RenderSnapshotRequest::default())
                .await?;
            let lifecycle = sessions
                .list(SessionFilter {
                    owner: Some(owner),
                    ..SessionFilter::default()
                })
                .await?
                .into_iter()
                .find(|session| session.session_id == terminal_id)
                .map_or(SessionLifecycle::Closed, |session| session.lifecycle);
            Ok::<_, kerminal_application::AppError>((lifecycle, continuity_render_text(&snapshot)))
        })
        .await?;
    Ok((lifecycle, text))
}

/// Poll A's PTY snapshot while B is active until the sync marker truly appears; timeout fails as new output unobserved.
///
/// @author kongweiguang
async fn wait_for_hidden_agent_text(
    cx: &mut AsyncApp,
    services: &AppServices,
    agent_session_id: &AgentSessionId,
    terminal_session_id: &SessionId,
    required: &str,
) -> Result<String, Box<dyn Error>> {
    let deadline = Instant::now() + super::PANEL_FRAME_TIMEOUT;
    loop {
        let (lifecycle, text) =
            read_hidden_agent_terminal(services, agent_session_id, terminal_session_id).await?;
        // At 200% UI rem/narrow columns the terminal has fewer columns and long stage markers may wrap; markers contain no whitespace,
        // so check content on whitespace-stripped text, avoiding mistaking wrapping for no background PTY output.
        let normalized: String = text
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        if lifecycle == SessionLifecycle::Running && normalized.contains(required) {
            return Ok(text);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "hidden Agent PTY did not produce {required} while the other tab was active"
            ))
            .into());
        }
        cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
    }
}

/// Bound-wait for the background Agent PTY to emit the specified number of stage outputs for the same trigger file. Only require reaching the count,
/// never polling an infinite stream or interpreting two stages as continuous output capability; timeout still returns current text for locating issues.
///
/// @author kongweiguang
async fn wait_for_hidden_stage_count(
    cx: &mut AsyncApp,
    services: &AppServices,
    agent_session_id: &AgentSessionId,
    terminal_session_id: &SessionId,
    marker: &str,
    expected: usize,
) -> Result<String, Box<dyn Error>> {
    let deadline = Instant::now() + super::PANEL_FRAME_TIMEOUT;
    loop {
        let (lifecycle, text) =
            read_hidden_agent_terminal(services, agent_session_id, terminal_session_id).await?;
        // Count on whitespace-stripped text like the first segment, compatible with line wrapping under narrow columns/200%.
        let normalized: String = text
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        let count = normalized.matches(marker).count();
        if lifecycle == SessionLifecycle::Running && count >= expected {
            return Ok(text);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "hidden Agent PTY produced {count} of {expected} bounded stage outputs while the other tab was active"
            ))
            .into());
        }
        cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
    }
}

/// Treat as transient only UI-explicit "pane/candidate/panel not yet established"; target mismatch, tool errors, or
/// renderer identity mismatch still fail immediately, avoiding masking production binding errors as timeout.
///
/// @author kongweiguang
fn continuity_agent_not_ready(message: &str) -> bool {
    matches!(
        message,
        "Agent 验收没有活动的 fixture SSH pane"
            | "Agent 验收没有活动的本地终端 pane"
            | "Agent 验收没有完整的活动终端候选"
            | "Agent panel 不可用"
    )
}

/// Wait for the Root current Agent canvas to contain all stage markers; accept only the production watcher projection.
/// During focus switch or panel remount, the candidate may briefly error before being established; retry only those explicit transients within the unified deadline,
/// returning other errors immediately, avoiding masking real target changes. Parameters are required independent identities; compressing into a struct
/// would only turn existing helper direct-call conventions in this file into task-specific wrappers.
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
async fn wait_for_agent_root_text(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    target: ContinuityTarget<'_>,
    agent_session_id: &AgentSessionId,
    terminal_session_id: &SessionId,
    required: &[String],
    label: &str,
) -> Result<String, Box<dyn Error>> {
    let deadline = Instant::now() + super::PANEL_FRAME_TIMEOUT;
    let mut last_not_ready = None;
    // Timeout receipts keep only a bounded tail of the last projection, distinguishing "input not arrived/echoed" from "render snapshot not refreshed";
    // output no full terminal content and do not relax Running or marker assertions.
    let mut last_output: Option<(SessionLifecycle, usize, String)> = None;
    loop {
        let output = window.update(cx, |_, _, app| {
            root.update(app, |root, _| match target {
                ContinuityTarget::Fixture(host_id) => root.right_rail_acceptance_agent_output(
                    host_id,
                    agent_session_id,
                    terminal_session_id,
                ),
                ContinuityTarget::Local => root.right_rail_acceptance_agent_output_local(
                    agent_session_id,
                    terminal_session_id,
                ),
            })
        })?;
        let output = match output {
            Ok(output) => output,
            Err(message) if continuity_agent_not_ready(&message) => {
                last_not_ready = Some(message);
                None
            }
            Err(message) => {
                return Err(io::Error::other(format!(
                    "Agent root projection failed while waiting for {label}: {message}"
                ))
                .into());
            }
        };
        if let Some((lifecycle, text)) = output {
            let head: String = text.chars().take(400).collect();
            let tail: String = text
                .chars()
                .rev()
                .take(200)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            last_output = Some((
                lifecycle,
                text.len(),
                format!("head={head:?} tail={tail:?}"),
            ));
            // The right-rail terminal is narrow and long markers may wrap; markers themselves contain no whitespace, so check content on
            // whitespace-stripped text, avoiding mistaking render width for missing content.
            let normalized: String = text
                .chars()
                .filter(|character| !character.is_whitespace())
                .collect();
            if lifecycle == SessionLifecycle::Running
                && required.iter().all(|marker| normalized.contains(marker))
            {
                return Ok(text);
            }
        }
        if Instant::now() >= deadline {
            let detail = match last_output {
                Some((lifecycle, len, detail)) => {
                    format!("; last lifecycle={lifecycle:?} text_len={len} {detail}")
                }
                None => last_not_ready
                    .as_deref()
                    .map(|message| format!("; last transient state: {message}"))
                    .unwrap_or_default(),
            };
            return Err(io::Error::other(format!(
                "Agent root projection did not show {label} with a Running lifecycle{detail}"
            ))
            .into());
        }
        let _ = frame_signature(cx, window)?;
        cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
    }
}

/// Show this process's window only on a proven isolated private desktop, letting Windows emit native show events to sync GPUI visibility.
///
/// @author kongweiguang
fn set_activity_main_window_visible(
    cx: &mut AsyncApp,
    handle: AnyWindowHandle,
    visible: bool,
) -> Result<(), Box<dyn Error>> {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
        use std::ffi::c_void;
        unsafe extern "system" {
            fn GetCurrentThreadId() -> u32;
            fn GetWindowThreadProcessId(hwnd: *mut c_void, process_id: *mut u32) -> u32;
            fn ShowWindow(hwnd: *mut c_void, command: i32) -> i32;
        }
        handle.update(cx, |_, window, _| {
            super::isolation::capture()?
                .validate_activity_window_state(window.is_visible(), window.is_window_active())?;
            let raw = window
                .window_handle()
                .map_err(|error| io::Error::other(error.to_string()))?;
            let RawWindowHandle::Win32(win32) = raw.as_raw() else {
                return Err(io::Error::other("验收窗口不是 Win32 原生窗口"));
            };
            let hwnd = win32.hwnd.get() as *mut c_void;
            let mut owner_process = 0u32;
            let owner_thread = unsafe { GetWindowThreadProcessId(hwnd, &mut owner_process) };
            if owner_process != std::process::id()
                || owner_thread != unsafe { GetCurrentThreadId() }
            {
                return Err(io::Error::other("验收窗口不属于当前进程/UI 线程"));
            }
            unsafe {
                ShowWindow(hwnd, if visible { 4 } else { 0 });
            }
            Ok::<_, io::Error>(())
        })??;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (cx, handle, visible);
        Err(io::Error::new(io::ErrorKind::Unsupported, "仅支持 Windows 私有桌面").into())
    }
}

/// Wait for the specified native window to reach the expected visible state; after open_window/set_visibility the event loop may
/// not yet have committed visibility, so confirm before activating, avoiding misjudging "just created but not shown" as activation failure.
///
/// @author kongweiguang
async fn wait_for_window_visible(
    cx: &mut AsyncApp,
    handle: AnyWindowHandle,
    expected: bool,
    label: &str,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + super::PANEL_FRAME_TIMEOUT;
    loop {
        let visible = handle.update(cx, |_, window, _| window.is_visible())?;
        if visible == expected {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!("等待{label}超时")).into());
        }
        cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
    }
}

/// Wait for the specified native window to reach the expected active state; poll only this round's explicit handle, never enumerating other windows.
///
/// @author kongweiguang
async fn wait_for_window_active(
    cx: &mut AsyncApp,
    handle: AnyWindowHandle,
    expected: bool,
    label: &str,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + super::PANEL_FRAME_TIMEOUT;
    loop {
        let active = handle.update(cx, |_, window, _| window.is_window_active())?;
        if active == expected {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!("等待{label}超时")).into());
        }
        cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
    }
}

/// Read the production Agent canvas while the main window stays deactivated, avoiding switching back to the window or reading the engine directly to hide stalled snapshots.
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
async fn wait_for_inactive_agent_output(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    target: ContinuityTarget<'_>,
    agent_session_id: &AgentSessionId,
    terminal_session_id: &SessionId,
    marker: &str,
    marker_present: bool,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + super::PANEL_FRAME_TIMEOUT;
    loop {
        let (active, visible, output) = window.update(cx, |_, window, app| {
            let output = match target {
                ContinuityTarget::Fixture(host_id) => {
                    root.read(app).right_rail_acceptance_agent_output(
                        host_id,
                        agent_session_id,
                        terminal_session_id,
                    )
                }
                ContinuityTarget::Local => root.read(app).right_rail_acceptance_agent_output_local(
                    agent_session_id,
                    terminal_session_id,
                ),
            };
            (window.is_window_active(), window.is_visible(), output)
        })?;
        if active || !visible {
            return Err(io::Error::other(format!(
                "Agent 输出验收期间主窗口未保持可见且失活：active={active} visible={visible}"
            ))
            .into());
        }
        if let Some((SessionLifecycle::Running, text)) = output.map_err(io::Error::other)? {
            let normalized: String = text
                .chars()
                .filter(|character| !character.is_whitespace())
                .collect();
            if normalized.contains(marker) == marker_present {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "失焦期间 Agent 画布的输出标记 {marker} 未达到预期状态：present={marker_present}"
            ))
            .into());
        }
        cx.background_executor().timer(super::ACCEPTANCE_POLL).await;
    }
}

/// A second native top-level window on the same private desktop lets the main window truly deactivate then reactivate; proves only native window switching,
/// not impersonating mouse input to other apps. Inside the step close the helper window first then activate the main window; failures are closed by the outer layer.
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
async fn run_native_window_activity_steps(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &super::RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
    services: &AppServices,
    target: ContinuityTarget<'_>,
    agent_session_id: &AgentSessionId,
    terminal_session_id: &SessionId,
    draft_token: Option<&str>,
    operation: &'static str,
    outcome: &'static str,
    helper: &mut Option<AnyWindowHandle>,
) -> Result<(), Box<dyn Error>> {
    let panel_before = window.update(cx, |_, _, app| {
        root.read(app).right_rail_acceptance_agent_panel_state(app)
    })?;
    let identity_before =
        read_agent_continuity_identity(services, agent_session_id, terminal_session_id).await?;
    set_activity_main_window_visible(cx, window, true)?;
    wait_for_window_visible(cx, window, true, "主窗口显示").await?;
    super::activate_acceptance_window(cx, window)?;
    wait_for_window_active(cx, window, true, "主窗口激活").await?;
    window.update(cx, |_, window, app| {
        root.update(app, |root, cx| {
            root.set_right_rail_acceptance_activity_override(false, window, cx);
        });
    })?;
    window.update(cx, |_, _, app| {
        root.update(app, |root, _| {
            root.reset_right_rail_acceptance_window_activation_events();
            root.reset_right_rail_acceptance_unavailable_fallback_render_count();
        })
    })?;
    let helper_handle = helper.ok_or_else(|| io::Error::other("辅助窗口句柄缺失"))?;
    // The open_window focus option does not guarantee becoming active immediately on a private desktop; explicitly show and activate the same handle,
    // then wait until truly active to prove the main window received the deactivation event.
    super::set_acceptance_window_visibility(cx, helper_handle, true)?;
    wait_for_window_visible(cx, helper_handle, true, "辅助窗口显示").await?;
    super::activate_acceptance_window(cx, helper_handle)?;
    wait_for_window_active(cx, helper_handle, true, "辅助窗口激活").await?;
    wait_for_window_active(cx, window, false, "主窗口失活").await?;
    if operation == "agent-continuity-native-window-activity-output" {
        let marker = "inactiveprobe";
        write_agent_terminal_input(services, terminal_session_id, marker.to_owned()).await?;
        wait_for_inactive_agent_output(
            cx,
            root,
            window,
            target,
            agent_session_id,
            terminal_session_id,
            marker,
            true,
        )
        .await?;
        checkpoint_visible(
            cx,
            window,
            capture,
            records,
            "agent-continuity-inactive-output",
            "visible_agent_snapshot_updated_while_native_window_inactive",
        )
        .await?;
        wait_for_window_active(cx, window, false, "失焦输出截图后主窗口仍失活").await?;
        write_agent_terminal_input(services, terminal_session_id, "\u{8}".repeat(marker.len()))
            .await?;
        wait_for_inactive_agent_output(
            cx,
            root,
            window,
            target,
            agent_session_id,
            terminal_session_id,
            marker,
            false,
        )
        .await?;
    }
    super::close_acceptance_activity_window(cx, helper_handle)?;
    *helper = None;
    super::activate_acceptance_window(cx, window)?;
    wait_for_window_active(cx, window, true, "主窗口重新激活").await?;
    // The activation observer synchronously projects the first frame in the event phase; take one frame and read counts immediately, avoiding only the stabilized final image.
    let _ = frame_signature_visible(cx, window)?;
    let (activations, deactivations) = window.update(cx, |_, _, app| {
        root.read(app)
            .right_rail_acceptance_window_activation_events()
    })?;
    if activations == 0 || deactivations == 0 {
        return Err(io::Error::other(format!(
            "原生 activity observer 未记录完整失活/激活：activations={activations} deactivations={deactivations}"
        ))
        .into());
    }
    let fallback = window.update(cx, |_, _, app| {
        root.read(app)
            .right_rail_acceptance_unavailable_fallback_render_count()
    })?;
    if fallback != 0 {
        return Err(io::Error::other(format!(
            "原生 activity 首帧出现 {fallback} 次 unavailable fallback"
        ))
        .into());
    }
    let panel_after = window.update(cx, |_, _, app| {
        root.read(app).right_rail_acceptance_agent_panel_state(app)
    })?;
    if panel_after.panel_entity_id() != panel_before.panel_entity_id()
        || panel_after.selected_agent_session_id() != panel_before.selected_agent_session_id()
        || panel_after.selected_terminal_session_id() != panel_before.selected_terminal_session_id()
        || panel_after.history_mode() != panel_before.history_mode()
    {
        return Err(io::Error::other(format!(
            "原生 activity 改变了面板/选择/过滤：before {panel_before:?}, after {panel_after:?}"
        ))
        .into());
    }
    let identity_after =
        read_agent_continuity_identity(services, agent_session_id, terminal_session_id).await?;
    assert_continuity_identity(&identity_before, &identity_after, "native window activity")?;
    if let Some(draft_token) = draft_token {
        wait_for_agent_root_text(
            cx,
            root,
            window,
            target,
            agent_session_id,
            terminal_session_id,
            &[draft_token.to_owned()],
            "draft after native window activity",
        )
        .await?;
    }
    // First-frame evidence is captured immediately after restoring activation, then hide the main window, avoiding leaving only the stabilized final image.
    checkpoint_visible(cx, window, capture, records, operation, outcome).await?;
    Ok(())
}

/// Open the helper window and guarantee closing on all paths; the main window returns to hidden on success or failure, avoiding occupying the user desktop.
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
async fn run_native_window_activity(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &super::RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
    services: &AppServices,
    target: ContinuityTarget<'_>,
    agent_session_id: &AgentSessionId,
    terminal_session_id: &SessionId,
    draft_token: Option<&str>,
    operation: &'static str,
    outcome: &'static str,
) -> Result<(), Box<dyn Error>> {
    let mut helper = Some(super::open_acceptance_activity_window(cx).await?);
    let result = run_native_window_activity_steps(
        cx,
        root,
        window,
        capture,
        records,
        services,
        target,
        agent_session_id,
        terminal_session_id,
        draft_token,
        operation,
        outcome,
        &mut helper,
    )
    .await;
    let close = match helper.take() {
        Some(handle) => super::close_acceptance_activity_window(cx, handle),
        None => Ok(()),
    };
    let _ = window.update(cx, |_, window, app| {
        root.update(app, |root, cx| {
            root.set_right_rail_acceptance_activity_override(true, window, cx);
        });
    });
    let visibility = match set_activity_main_window_visible(cx, window, false) {
        Ok(()) => wait_for_window_visible(cx, window, false, "主窗口恢复隐藏").await,
        Err(error) => Err(error),
    };
    match (result, close, visibility) {
        (Ok(()), Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(()), Ok(())) => Err(error),
        (Ok(()), Err(error), Ok(())) | (Ok(()), Ok(()), Err(error)) => Err(error),
        (Err(primary), Err(close), Ok(())) => Err(combine_continuity_failure(
            primary,
            vec![format!("辅助窗口关闭失败：{close}")],
        )),
        (Err(primary), Err(close), Err(visibility)) => Err(combine_continuity_failure(
            primary,
            vec![
                format!("辅助窗口关闭失败：{close}"),
                format!("主窗口恢复隐藏失败：{visibility}"),
            ],
        )),
        (Err(primary), Ok(()), Err(cleanup)) => Err(combine_continuity_failure(
            primary,
            vec![format!("主窗口恢复隐藏失败：{cleanup}")],
        )),
        (Ok(()), Err(close), Err(visibility)) => Err(combine_continuity_failure(
            close,
            vec![format!("主窗口恢复隐藏失败：{visibility}")],
        )),
    }
}

/// After the continuity Agent exits it still goes through production archive confirmation and CAS, avoiding leftover running records from isolated acceptance.
///
/// @author kongweiguang
async fn archive_continuity_agent(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    target: ContinuityTarget<'_>,
    agent_session_id: &AgentSessionId,
) -> Result<(), Box<dyn Error>> {
    poll_root(
        cx,
        root,
        window,
        "打开连续性 Agent 删除确认",
        |root, window, cx| {
            let ready = match target {
                ContinuityTarget::Fixture(host_id) => root
                    .right_rail_acceptance_agent_archive_confirmation_ready(
                        host_id,
                        agent_session_id,
                        cx,
                    )?,
                ContinuityTarget::Local => root
                    .right_rail_acceptance_agent_archive_confirmation_ready_local(
                        agent_session_id,
                        cx,
                    )?,
            };
            if !ready {
                match target {
                    ContinuityTarget::Fixture(host_id) => {
                        root.archive_right_rail_acceptance_agent(
                            host_id,
                            agent_session_id,
                            window,
                            cx,
                        )?;
                    }
                    ContinuityTarget::Local => {
                        root.archive_right_rail_acceptance_agent_local(
                            agent_session_id,
                            window,
                            cx,
                        )?;
                    }
                }
            }
            let confirmation_ready = match target {
                ContinuityTarget::Fixture(host_id) => root
                    .right_rail_acceptance_agent_archive_confirmation_ready(
                        host_id,
                        agent_session_id,
                        cx,
                    )?,
                ContinuityTarget::Local => root
                    .right_rail_acceptance_agent_archive_confirmation_ready_local(
                        agent_session_id,
                        cx,
                    )?,
            };
            Ok(confirmation_ready.then_some(()))
        },
    )
    .await?;
    poll_root(
        cx,
        root,
        window,
        "提交连续性 Agent 删除确认",
        |root, window, cx| {
            let submitted = match target {
                ContinuityTarget::Fixture(host_id) => {
                    root.archive_right_rail_acceptance_agent(host_id, agent_session_id, window, cx)?
                }
                ContinuityTarget::Local => {
                    root.archive_right_rail_acceptance_agent_local(agent_session_id, window, cx)?
                }
            };
            Ok(submitted.then_some(()))
        },
    )
    .await?;
    wait_for_agent_view(
        cx,
        root,
        window,
        target,
        Some(agent_session_id),
        |view| view.session.status == AgentSessionStatus::Archived,
        "archived continuity Agent history readback",
    )
    .await?;
    Ok(())
}

/// Join the renderer's visible runs in viewport line order into plain text for exact read-back of hidden-stage markers.
/// The acceptance side copies the same joining method without changing UI private implementation, avoiding exposing more production interfaces just for assertions.
///
/// @author kongweiguang
fn continuity_render_text(snapshot: &RenderSnapshot) -> String {
    snapshot
        .rows
        .iter()
        .map(|row| {
            row.runs
                .iter()
                .map(|run| run.text.as_ref())
                .collect::<Vec<_>>()
                .join("")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
#[path = "../../unit/right_rail_continuity_stage.rs"]
mod continuity_stage_tests;

#[cfg(test)]
#[path = "../../unit/right_rail_continuity_reclaim.rs"]
mod continuity_reclaim_tests;
