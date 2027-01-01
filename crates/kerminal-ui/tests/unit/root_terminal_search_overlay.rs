//! The layout of the real Root search floating layer host is regressing. It has been confirmed that the display or hiding of the floating layer does not affect the Canvas grid.
//!
//! @author kongweiguang

use super::{OVERLAY_MAX_WIDTH, terminal_search_overlay_element};
use crate::{
    features::terminal_tools::TerminalToolsView, terminal_canvas::terminal_size_for_canvas,
    terminal_metrics::TerminalMetrics,
};
use gpui_kit::{
    AppContext as _, Bounds, Context, Entity, IntoElement, Pixels, Render, TestAppContext,
    VisualTestContext, Window, div, prelude::*, px, size,
};
use kerminal_application::preferences::{TerminalSettings, ThemeMode};
use kerminal_domain::{identity::SessionId, sessions::TerminalSize};
use std::{cell::RefCell, rc::Rc};

struct SearchOverlayHarness {
    tools: Entity<TerminalToolsView>,
    metrics: TerminalMetrics,
}

impl Render for SearchOverlayHarness {
    /// Test the reuse of the Root absolute positioning layer builder. Only measure the fixed host size using a measurable Canvas.
    ///
    /// @author kongweiguang
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut host = div()
            .id("terminal-search-test-canvas-host")
            .size_full()
            .relative()
            .child(
                div()
                    .id("terminal-search-test-canvas")
                    .debug_selector(|| "terminal-search-test-canvas".to_owned())
                    .size_full(),
            );
        if let Some(search) = self.tools.read(cx).search_overlay() {
            let placement = search.read(cx).overlay_placement();
            host = host.child(terminal_search_overlay_element(
                search,
                placement,
                &self.metrics,
            ));
        }
        host
    }
}

/// Initialize the actual TerminalToolsView and Root overlay host, ensuring that the testing covers the actual GPUI layout rather than just copies of the width-and-height formulas.
///
/// @author kongweiguang
fn fixture(
    cx: &mut TestAppContext,
) -> (
    Entity<SearchOverlayHarness>,
    SessionId,
    &mut VisualTestContext,
) {
    cx.update(|app| {
        gpui_kit::init(app);
        app.set_reduce_motion(true);
    });
    let session_id = SessionId::new();
    let tool_session_id = session_id.clone();
    let returned = Rc::new(RefCell::new(None));
    let output = returned.clone();
    let (_, visual) = cx.add_window_view(move |window, cx| {
        let tools = cx.new(|cx| TerminalToolsView::new(Some(tool_session_id.clone()), window, cx));
        let harness = cx.new(|_| SearchOverlayHarness {
            tools,
            metrics: TerminalMetrics::from_settings(
                &TerminalSettings::default(),
                &["Consolas".to_owned()],
            ),
        });
        *output.borrow_mut() = Some(harness.clone());
        gpui_kit::base::Root::new(harness, window, cx)
    });
    let harness = returned
        .borrow_mut()
        .take()
        .expect("search overlay harness mounted");
    draw(visual);
    (harness, session_id, visual)
}

/// Refresh the asynchronous entity data to reflect changes over two frames. Wait for the actual floating layer measurements to be written back into the stable search entity.
///
/// @author kongweiguang
fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, app| window.draw(app).clear(app));
    cx.run_until_parked();
    cx.update(|window, app| window.draw(app).clear(app));
}

/// Open the production search control within the same session. The Root Host will then directly access its stableToolbar entities for processing purposes.
///
/// @author kongweiguang
fn open_search(
    harness: &Entity<SearchOverlayHarness>,
    session_id: &SessionId,
    cx: &mut VisualTestContext,
) {
    cx.update(|window, app| {
        harness.update(app, |harness, cx| {
            harness.tools.update(cx, |tools, cx| {
                assert!(tools.open_search_for(session_id, window, cx));
            });
        });
    });
    draw(cx);
}

/// Close the search but retain the tool entity. This will overwrite the layout path that is opened again in the same pane after the user closes it.
///
/// @author kongweiguang
fn close_search(harness: &Entity<SearchOverlayHarness>, cx: &mut VisualTestContext) {
    cx.update(|window, app| {
        harness.update(app, |harness, cx| {
            harness
                .tools
                .update(cx, |tools, cx| tools.close_search(window, cx));
        });
    });
    draw(cx);
}

/// Use the terminal Canvas’s official size function to derive the PTY grid from the actual bounds of this frame, and use this as input for the resize request gate.
///
/// @author kongweiguang
fn canvas_geometry(
    cx: &mut VisualTestContext,
    harness: &Entity<SearchOverlayHarness>,
) -> (Bounds<Pixels>, Option<TerminalSize>) {
    let bounds = cx
        .debug_bounds("terminal-search-test-canvas")
        .expect("test Canvas has measured bounds");
    let size = cx.update(|window, app| {
        harness.read_with(app, |harness, _| {
            let metrics = &harness.metrics;
            terminal_size_for_canvas(
                bounds,
                metrics,
                metrics.cell_width(window),
                window.scale_factor(),
            )
        })
    });
    (bounds, size)
}

/// Compare the current snapshot size of the terminal with the actual Canvas resize conditions, and determine whether the overlay makes a new size request.
///
/// @author kongweiguang
fn resize_request_count(measured: Option<TerminalSize>, snapshot_size: TerminalSize) -> usize {
    if measured.is_some_and(|size| size != snapshot_size) {
        1
    } else {
        0
    }
}

/// On a real shared host, closing, opening, adjusting error expansion, or using narrow panes does not change the canvas’ boundaries or grid size.
///
/// The counting uses the `snapshot.size != terminal_size_for_canvas(...)` submission condition of
/// terminal_canvas; only when the size of the host itself changes, is the measurement size of the
/// narrow pane used as the new snapshot reference.
///
/// @author kongweiguang
#[gpui_kit::test]
fn floating_search_keeps_canvas_bounds_and_resize_requests_stable(app: &mut TestAppContext) {
    let (harness, session_id, visual) = fixture(app);
    visual.simulate_resize(size(px(900.), px(640.)));
    draw(visual);

    let (closed_bounds, closed_size) = canvas_geometry(visual, &harness);
    let snapshot_size = closed_size.expect("visible test Canvas maps to a terminal grid");

    open_search(&harness, &session_id, visual);
    let (open_bounds, open_size) = canvas_geometry(visual, &harness);
    let card_bounds = visual
        .debug_bounds("terminal-search-overlay-card-bounds")
        .expect("visible search card has actual bounds");
    assert_eq!(open_bounds, closed_bounds);
    assert_eq!(open_size, closed_size);
    assert_eq!(card_bounds.size.width, px(OVERLAY_MAX_WIDTH));
    assert!((card_bounds.size.height.as_f32() - 44.0).abs() <= 2.0);
    assert_eq!(card_bounds.origin.y, closed_bounds.origin.y + px(8.));
    assert_eq!(
        card_bounds.origin.x + card_bounds.size.width,
        closed_bounds.origin.x + closed_bounds.size.width - px(8.),
    );
    assert_eq!(resize_request_count(open_size, snapshot_size), 0);

    let toolbar = visual.update(|_, app| {
        harness.read_with(app, |harness, app| {
            harness
                .tools
                .read(app)
                .search_overlay()
                .expect("search remains open")
        })
    });
    visual.update(|_, app| {
        toolbar.update(app, |toolbar, cx| {
            toolbar.set_error(&session_id, 0, "invalid regular expression", cx);
        });
    });
    draw(visual);
    let (error_bounds, error_size) = canvas_geometry(visual, &harness);
    let error_card_bounds = visual
        .debug_bounds("terminal-search-overlay-card-bounds")
        .expect("error feedback stays inside the floating card");
    assert_eq!(error_bounds, closed_bounds);
    assert_eq!(error_size, closed_size);
    assert!(error_card_bounds.size.height > card_bounds.size.height);
    assert_eq!(resize_request_count(error_size, snapshot_size), 0);

    close_search(&harness, visual);
    let (reclosed_bounds, reclosed_size) = canvas_geometry(visual, &harness);
    assert_eq!(reclosed_bounds, closed_bounds);
    assert_eq!(reclosed_size, closed_size);

    visual.simulate_resize(size(px(360.), px(640.)));
    draw(visual);
    let (narrow_closed_bounds, narrow_closed_size) = canvas_geometry(visual, &harness);
    let narrow_snapshot_size =
        narrow_closed_size.expect("narrow Canvas remains a valid terminal grid");

    open_search(&harness, &session_id, visual);
    let (narrow_open_bounds, narrow_open_size) = canvas_geometry(visual, &harness);
    let narrow_card = visual
        .debug_bounds("terminal-search-overlay-card-bounds")
        .expect("narrow search card has actual bounds");
    assert_eq!(narrow_open_bounds, narrow_closed_bounds);
    assert_eq!(narrow_open_size, narrow_closed_size);
    assert_eq!(narrow_card.size.width, px(344.));
    assert!(narrow_card.size.width < px(400.));
    assert_eq!(narrow_card.origin.y, narrow_closed_bounds.origin.y + px(8.));
    assert_eq!(
        narrow_card.origin.x + narrow_card.size.width,
        narrow_closed_bounds.origin.x + narrow_closed_bounds.size.width - px(8.),
    );
    assert_eq!(
        resize_request_count(narrow_open_size, narrow_snapshot_size),
        0
    );

    close_search(&harness, visual);
}

/// Use the display scaling events provided by GPUI to override the pixel size conversion, and
/// ensure that the same floating layer entity experiences switching between light colors, dark
/// colors, and the system color palette. This verifies the relationship between layout and
/// measurement; independent window-based evidence is still required for the readability of real
/// Windows monitors and human eyes.
///
/// @author kongweiguang
#[gpui_kit::test]
fn floating_search_preserves_geometry_across_themes_and_display_scales(app: &mut TestAppContext) {
    let (harness, session_id, visual) = fixture(app);
    visual.simulate_resize(size(px(900.), px(640.)));
    for scale in [1.0, 1.5, 2.0] {
        visual.simulate_scale_factor_change(scale);
        for mode in [ThemeMode::Light, ThemeMode::Dark, ThemeMode::System] {
            visual.update(|window, app| {
                harness.update(app, |_, cx| {
                    crate::theme::apply_theme_mode(mode, window.appearance(), cx);
                });
            });
            draw(visual);
            let closed = canvas_geometry(visual, &harness);
            open_search(&harness, &session_id, visual);
            assert_eq!(canvas_geometry(visual, &harness), closed);
            let card = visual
                .debug_bounds("terminal-search-overlay-card-bounds")
                .expect("themed card is mounted");
            assert_eq!(card.size.width, px(440.));
            close_search(&harness, visual);
            assert_eq!(canvas_geometry(visual, &harness), closed);
        }
    }
}

/// The safe path is determined based on the height of the card, and this does not depend on the current anchor point. Any exceptions resulting from the measurement process will prevent the generation of edges that can be used for positioning.
///
/// @author kongweiguang
#[test]
fn measured_safe_rows_follow_card_height() {
    assert_eq!(super::measured_safe_top_rows(44.0, 20.0, 12.0), 2,);
    assert_eq!(super::measured_safe_top_rows(72.0, 20.0, 12.0), 4,);
    assert_eq!(super::measured_safe_top_rows(f32::NAN, 20.0, 12.0), 0,);
}
