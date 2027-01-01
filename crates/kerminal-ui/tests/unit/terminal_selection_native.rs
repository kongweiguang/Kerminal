//! Probe for native visual data in the selected area: Draw samples using generated geometry and text colors in a window outside the screen, to read the actual renderer pixels.
//!
//! The probe does not create terminal sessions, does not read user configurations, and does not
//! focus the window (the window is placed outside the screen and allowed to display for one frame,
//! then removed before exiting). PNG is only used as a reference material for review purposes;
//! screenshots are not considered equivalent to aesthetic acceptance or actual terminal function
//! acceptance. DirectX requires a desktop environment with rendering capabilities. If the window is
//! brought back into view on the platform, it will briefly appear and then close immediately. For
//! hidden windows, the system may always return a 1×1 rendering target. In case of failure, the
//! real size will be recorded in the report, and no placeholder images will be generated.
//!
//! @author kongweiguang

use std::{
    env, fs, io,
    path::{Path as FilePath, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use gpui_kit::{
    AnyWindowHandle, App, AsyncApp, Bounds, Context, Entity, Hsla, Path, Pixels, Point, Render,
    ShapedLine, TextAlign, TextStyle, Window, WindowBounds, WindowOptions, canvas,
    component::TitleBar, div, fill, point, prelude::*, px, size,
};
use image::{RgbaImage, imageops::FilterType};
use kerminal_application::preferences::{TerminalColorScheme, TerminalSettings, ThemeMode};
use kerminal_terminal::snapshot::{
    TerminalAttributes, TerminalColor, TerminalPalette, TerminalRgb, TerminalStyle,
};
use serde::Serialize;

use super::overlay::{CellOverlayPaint, TerminalOverlayKind};
use super::selection_geometry::{
    SelectionRowSpan, outline_vertices, selection_bands, selection_paths, selection_regions,
};
use super::shape_cached_line;
use super::style::{
    apply_overlay_paint, apply_terminal_style, effective_terminal_foreground, terminal_rgb,
};
use crate::terminal_metrics::TerminalMetrics;
use crate::theme::{
    TerminalSelectionStyle, terminal_background_color, terminal_palette_for_mode,
    terminal_selection_style,
};

/// The fixed physical pixel size of the probe sample; windows are rendered according to logical sizes and then saved within that size.
const OUTPUT_WIDTH: u32 = 900;
const OUTPUT_HEIGHT: u32 = 520;
const FONT_SIZE: f32 = 14.0;
const LINE_COLUMNS: u16 = 120;
const CHECKER_LAST_ROW: u16 = 12;
const SINGLE_ROW: u16 = 4;
const SINGLE_START_COLUMN: u16 = 12;
const SINGLE_END_COLUMN: u16 = 28;
const CONTINUOUS_ROWS: [(u16, u16, u16); 3] = [(6, 0, 14), (7, 0, 32), (8, 0, 20)];
const DISJOINT_ROWS: [(u16, u16, u16); 2] = [(11, 50, 70), (12, 50, 70)];
const CURSOR_ROW: u16 = 14;
const CURSOR_COLUMN: u16 = 80;
const CHECKER_A: u32 = 0xE4572E;
const CHECKER_B: u32 = 0x2E86AB;
/// The renderer returns values that allow for a certain level of anti-aliasing/color management error compared to the theoretical color values.
const PIXEL_TOLERANCE: i16 = 4;

/// The Canvas preview only saves the geometries and text that are ready to be drawn, without creating any underlying resources.
struct SelectionNativeHarness {
    palette: TerminalPalette,
    selection: TerminalSelectionStyle,
    metrics: TerminalMetrics,
    facts: Arc<Mutex<SceneFacts>>,
}

impl Render for SelectionNativeHarness {
    /// Each frame is re-generated according to the current terminal’s palette. After the test runner updates its state, screenshots can be taken immediately.
    ///
    /// @author kongweiguang
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let selection = self.selection;
        let metrics = self.metrics.clone();
        let facts = Arc::clone(&self.facts);
        let preview = canvas(
            move |bounds, window, _cx| {
                build_scene(bounds, window, &metrics, &palette, selection, &facts)
            },
            paint_scene,
        )
        .size_full();
        div().size_full().child(preview)
    }
}

/// The order in which frames are drawn is fixed during the construction phase. The paint process is carried out in accordance with this order, which is consistent with the production camera’s settings.
struct SelectionScene {
    background: Hsla,
    checker: Vec<(Bounds<Pixels>, Hsla)>,
    selection_paths: Vec<Path>,
    selection_color: Hsla,
    text: Vec<ShapedText>,
    cursor: Option<(Bounds<Pixels>, Hsla)>,
}

/// The shaped characters and their grid origins have been determined; no reformatting is necessary during the painting phase.
struct ShapedText {
    origin: Point<Pixels>,
    line: ShapedLine,
}

/// It provides the runner with the actual Canvas geometry of the sampling points, thereby avoiding repeated guesses about the layout during testing.
#[derive(Clone, Copy, Default)]
struct SceneFacts {
    origin_x: f32,
    origin_y: f32,
    width: f32,
    height: f32,
    cell_width: f32,
    line_height: f32,
    inset: f32,
    path_count: usize,
    left_boundary_corners_sharp: bool,
    scale_factor: f32,
    window_active: bool,
}

/// A sample grid that is homologous to the `TerminalMetrics::cell_origin` production, used solely for probe coordinate conversion.
#[derive(Clone, Copy)]
struct SceneLayout {
    content: Bounds<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
}

impl SceneLayout {
    /// The content grid is established based on the actual boundaries of the canvas and terminal measurements.
    ///
    /// @author kongweiguang
    fn new(bounds: Bounds<Pixels>, cell_width: Pixels, line_height: Pixels, inset: Pixels) -> Self {
        let content = gpui_kit::bounds(
            point(bounds.origin.x + inset, bounds.origin.y + inset),
            size(
                (bounds.size.width - inset * 2.0).max(px(0.0)),
                (bounds.size.height - inset * 2.0).max(px(0.0)),
            ),
        );
        Self {
            content,
            cell_width,
            line_height,
        }
    }

    /// The origin formula for cells is the same as that used in the Canvas interface, ensuring that text and selected areas are positioned on the same grid.
    ///
    /// @author kongweiguang
    fn cell_origin(&self, row: u16, column: u16) -> Point<Pixels> {
        point(
            self.content.origin.x + self.cell_width * usize::from(column),
            self.content.origin.y + self.line_height * usize::from(row),
        )
    }

    /// Return to the entire grid boundary; used for the color blocks on the chessboard, without any clipping or decimal scaling.
    ///
    /// @author kongweiguang
    fn cell_bounds(&self, row: u16, column: u16) -> Bounds<Pixels> {
        gpui_kit::bounds(
            self.cell_origin(row, column),
            size(self.cell_width, self.line_height),
        )
    }

    /// The content area can accommodate a certain number of rows. It’s important to ensure that the chessboard doesn’t extend beyond the inset boundaries.
    ///
    /// @author kongweiguang
    fn columns(&self) -> u16 {
        (self.content.size.width / self.cell_width)
            .floor()
            .clamp(0.0, f32::from(u16::MAX)) as u16
    }
}

/// The sample regions used by the probe include: a single line, three lines aligned with the left boundary, and a second region where the lines do not intersect.
///
/// @author kongweiguang
fn sample_spans() -> Vec<SelectionRowSpan> {
    let mut spans = vec![SelectionRowSpan {
        viewport_row: SINGLE_ROW,
        start_column: SINGLE_START_COLUMN,
        end_column: SINGLE_END_COLUMN,
    }];
    spans.extend(
        CONTINUOUS_ROWS
            .iter()
            .map(|(row, start, end)| SelectionRowSpan {
                viewport_row: *row,
                start_column: *start,
                end_column: *end,
            }),
    );
    spans.extend(
        DISJOINT_ROWS
            .iter()
            .map(|(row, start, end)| SelectionRowSpan {
                viewport_row: *row,
                start_column: *start,
                end_column: *end,
            }),
    );
    spans
}

/// Select the colors of the simulation image based on a 2×2 grid pattern. Make sure that the unselected areas remain clearly visible.
///
/// @author kongweiguang
fn checker_hex(row: u16, column: u16) -> u32 {
    if ((row / 2) + (column / 2)).is_multiple_of(2) {
        CHECKER_A
    } else {
        CHECKER_B
    }
}

/// Create sample layouts: Background color of the terminal → Material used for the board pattern → Path for producing text colors → Optional cursor color.
///
/// @author kongweiguang
fn build_scene(
    bounds: Bounds<Pixels>,
    window: &mut Window,
    metrics: &TerminalMetrics,
    palette: &TerminalPalette,
    selection: TerminalSelectionStyle,
    facts: &Mutex<SceneFacts>,
) -> SelectionScene {
    let cell_width = metrics.cell_width(window);
    let line_height = px(metrics.line_height);
    let inset = px(metrics.inset);
    let layout = SceneLayout::new(bounds, cell_width, line_height, inset);

    let mut checker = Vec::new();
    for row in 0..=CHECKER_LAST_ROW {
        for column in 0..layout.columns().min(LINE_COLUMNS) {
            checker.push((
                layout.cell_bounds(row, column),
                gpui_kit::rgb(checker_hex(row, column)).into(),
            ));
        }
    }

    let spans = sample_spans();
    let paths = selection_paths(&spans, bounds, cell_width, line_height, inset);
    let text_style = metrics.text_style(window);
    let mut text = Vec::new();
    for spec in sample_text() {
        push_text_cells(
            &mut text,
            window,
            &layout,
            &text_style,
            palette,
            selection,
            spec,
        );
    }

    let cursor = Some((
        layout.cell_bounds(CURSOR_ROW, CURSOR_COLUMN),
        terminal_rgb(palette.cursor),
    ));
    let left_boundary_corners_sharp = left_boundary_corners_sharp(&spans, &layout, line_height);

    *facts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = SceneFacts {
        origin_x: bounds.origin.x.as_f32(),
        origin_y: bounds.origin.y.as_f32(),
        width: bounds.size.width.as_f32(),
        height: bounds.size.height.as_f32(),
        cell_width: cell_width.as_f32(),
        line_height: line_height.as_f32(),
        inset: inset.as_f32(),
        path_count: paths.len(),
        left_boundary_corners_sharp,
        scale_factor: window.scale_factor(),
        window_active: window.is_window_active(),
    };

    SelectionScene {
        background: terminal_background_color(*palette),
        checker,
        selection_paths: paths,
        selection_color: terminal_rgb(selection.background),
        text,
        cursor,
    }
}

/// A description of the text in the line format. Whether to select this text or not determines whether the production process will proceed or not. The color of the selection overlay also affects this decision.
struct TextSpec {
    row: u16,
    column: u16,
    text: &'static str,
    color: TerminalColor,
    selected: bool,
}

/// It covers the default color, ANSI red/bluish colors, the blank cells within the selection area, as well as low-contrast ANSI colors.
///
/// @author kongweiguang
fn sample_text() -> Vec<TextSpec> {
    vec![
        TextSpec {
            row: 3,
            column: 4,
            text: "default",
            color: TerminalColor::DefaultForeground,
            selected: false,
        },
        TextSpec {
            row: 3,
            column: 14,
            text: "red",
            color: TerminalColor::Ansi(1),
            selected: false,
        },
        TextSpec {
            row: 3,
            column: 20,
            text: "blue",
            color: TerminalColor::Ansi(4),
            selected: false,
        },
        TextSpec {
            row: SINGLE_ROW,
            column: 16,
            text: "selected",
            color: TerminalColor::DefaultForeground,
            selected: true,
        },
        TextSpec {
            row: SINGLE_ROW,
            column: 25,
            text: "low",
            color: TerminalColor::Ansi(8),
            selected: true,
        },
        TextSpec {
            row: 6,
            column: 1,
            text: "stair",
            color: TerminalColor::DefaultForeground,
            selected: true,
        },
        TextSpec {
            row: 7,
            column: 1,
            text: "wide middle row",
            color: TerminalColor::DefaultForeground,
            selected: true,
        },
        TextSpec {
            row: 8,
            column: 1,
            text: "narrow bottom",
            color: TerminalColor::DefaultForeground,
            selected: true,
        },
        TextSpec {
            row: 11,
            column: 51,
            text: "disjoint",
            color: TerminalColor::DefaultForeground,
            selected: true,
        },
        TextSpec {
            row: 12,
            column: 51,
            text: "region",
            color: TerminalColor::DefaultForeground,
            selected: true,
        },
        TextSpec {
            row: 15,
            column: 8,
            text: "terminal background",
            color: TerminalColor::DefaultForeground,
            selected: false,
        },
    ]
}

/// Text is displayed according to the shape of each cell. Realistic production styles and selected text colors are used, without using hand-written color constants.
///
/// @author kongweiguang
fn push_text_cells(
    scene: &mut Vec<ShapedText>,
    window: &mut Window,
    layout: &SceneLayout,
    text_style: &TextStyle,
    palette: &TerminalPalette,
    selection: TerminalSelectionStyle,
    spec: TextSpec,
) {
    let terminal_style = TerminalStyle {
        foreground: spec.color,
        background: TerminalColor::DefaultBackground,
        underline_color: None,
        attributes: TerminalAttributes::default(),
    };
    for (index, character) in spec.text.chars().enumerate() {
        let mut buffer = [0_u8; 4];
        let glyph = character.encode_utf8(&mut buffer);
        let mut run = text_style.to_run(glyph.len());
        apply_terminal_style(&mut run, terminal_style, palette);
        if spec.selected {
            let effective_foreground = effective_terminal_foreground(terminal_style, palette);
            apply_overlay_paint(
                &mut run,
                CellOverlayPaint {
                    kind: TerminalOverlayKind::Selection,
                    style: None,
                },
                palette,
                effective_foreground,
                selection,
            );
        }
        let line = shape_cached_line(
            window,
            glyph,
            px(FONT_SIZE),
            &[run],
            Some(layout.cell_width),
        );
        scene.push(ShapedText {
            origin: layout.cell_origin(spec.row, spec.column + index as u16),
            line,
        });
    }
}

/// Verify that the three regions marked on the left side of the content boundary all maintain a right angle at their vertices located on the left boundary.
///
/// @author kongweiguang
fn left_boundary_corners_sharp(
    spans: &[SelectionRowSpan],
    layout: &SceneLayout,
    line_height: Pixels,
) -> bool {
    let content_left = layout.content.origin.x.as_f32();
    let content_top = layout.content.origin.y.as_f32();
    let content_right = content_left + layout.content.size.width.as_f32();
    let content_bottom = content_top + layout.content.size.height.as_f32();
    let cell_width = layout.cell_width.as_f32();
    let line_height = line_height.as_f32();

    let mut saw_left_edge = false;
    for region in selection_regions(spans, content_left, cell_width, content_right) {
        let bands = selection_bands(
            &region,
            content_left,
            content_right,
            content_top,
            content_bottom,
            cell_width,
            line_height,
        );
        for vertex in outline_vertices(
            &bands,
            content_left,
            content_right,
            content_top,
            content_bottom,
        ) {
            if (vertex.x - content_left).abs() <= 0.01 {
                saw_left_edge = true;
                if !vertex.on_boundary {
                    return false;
                }
            }
        }
    }
    saw_left_edge
}

/// Submit samples in the order of production: background color, chessboard pattern, selected contours, text, and cursor.
///
/// @author kongweiguang
fn paint_scene(bounds: Bounds<Pixels>, scene: SelectionScene, window: &mut Window, cx: &mut App) {
    let SelectionScene {
        background,
        checker,
        selection_paths,
        selection_color,
        text,
        cursor,
    } = scene;
    window.paint_quad(fill(bounds, background));
    for (cell, color) in checker {
        window.paint_quad(fill(cell, color));
    }
    for path in selection_paths {
        window.paint_path(path, selection_color);
    }
    for run in text {
        let _ = run
            .line
            .paint(run.origin, px(FONT_SIZE), TextAlign::Left, None, window, cx);
    }
    if let Some((cursor, color)) = cursor {
        window.paint_quad(fill(cursor, color));
    }
}

#[derive(Clone, Serialize)]
struct SampleReport {
    name: &'static str,
    logical: [f32; 2],
    actual_rgba: [u8; 4],
    expected_rgba: Option<[u8; 4]>,
    expectation: &'static str,
    passed: bool,
}

#[derive(Clone, Serialize)]
struct ImageReport {
    scheme: &'static str,
    mode: &'static str,
    file: String,
    render_size: [u32; 2],
    image_size: [u32; 2],
    scale: [f32; 2],
    window_active: bool,
    physical_scale: f32,
    palette_background: [u8; 4],
    selection_background: [u8; 4],
    foreground_fallback: [u8; 4],
    path_count: usize,
    left_boundary_corners_sharp: bool,
    samples: Vec<SampleReport>,
}

impl ImageReport {
    /// Failed to aggregate geometry and pixels. The report includes actual values to distinguish between render issues and sampling issues.
    ///
    /// @author kongweiguang
    fn failure_summary(&self) -> Option<String> {
        let mut issues = Vec::new();
        if !self.left_boundary_corners_sharp {
            issues.push("left content-boundary corners are not sharp".to_owned());
        }
        if self.path_count < 3 {
            issues.push(format!(
                "expected at least 3 selection paths, got {}",
                self.path_count
            ));
        }
        for sample in &self.samples {
            if !sample.passed {
                issues.push(format!(
                    "{}: actual {:?}, expected {:?} ({})",
                    sample.name, sample.actual_rgba, sample.expected_rgba, sample.expectation
                ));
            }
        }
        (!issues.is_empty()).then(|| format!("{}: {}", self.file, issues.join("; ")))
    }
}

/// Explicitly ignored entries are only called by the visual inspection runner. Normal tests do not create any native windows.
///
/// @author kongweiguang
#[test]
#[ignore = "requires the isolated Windows native renderer and KERMINAL_TERMINAL_SELECTION_OUTPUT"]
fn terminal_selection_native_acceptance() {
    let output = env::var_os("KERMINAL_TERMINAL_SELECTION_OUTPUT")
        .map(PathBuf::from)
        .expect("runner must set KERMINAL_TERMINAL_SELECTION_OUTPUT");
    fs::create_dir_all(&output).expect("create terminal selection output directory");
    let report_path = output.join("report.json");
    if report_path.exists() {
        fs::remove_file(&report_path).expect("remove stale terminal selection report");
    }

    let failure = Arc::new(Mutex::new(None::<String>));
    let reports = Arc::new(Mutex::new(Vec::<ImageReport>::new()));
    let failure_for_app = Arc::clone(&failure);
    let reports_for_app = Arc::clone(&reports);
    let output_for_app = output.clone();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            crate::init(cx);
            let window_options = WindowOptions {
                // Hiding a window will not trigger the WM_PAINT message. The test is performed by
                // moving the window out of view and allowing it to be displayed for one frame,
                // thereby enabling the platform to create a real rendering target. If the window
                // reappears within the visible area, the test will immediately close the window.
                window_bounds: Some(WindowBounds::Windowed(gpui_kit::bounds(
                    point(px(-4000.0), px(-4000.0)),
                    size(px(900.0), px(520.0)),
                ))),
                window_min_size: Some(size(px(900.0), px(520.0))),
                show: true,
                focus: false,
                ..TitleBar::window_options()
            };
            let failure_for_window = Arc::clone(&failure_for_app);
            let reports_for_window = Arc::clone(&reports_for_app);
            let output_for_window = output_for_app.clone();
            let result = gpui_kit::open_window(window_options, cx, move |window, cx| {
                let installed = window.text_system().all_font_names();
                let settings = TerminalSettings {
                    font_size: FONT_SIZE as u16,
                    line_height: f64::from(20.0 / FONT_SIZE),
                    ..TerminalSettings::default()
                };
                let metrics = TerminalMetrics::from_settings(&settings, &installed);
                let palette = terminal_palette_for_mode(
                    window.appearance(),
                    ThemeMode::Light,
                    TerminalColorScheme::Kerminal,
                );
                let harness = cx.new(|_| SelectionNativeHarness {
                    selection: terminal_selection_style(&palette),
                    palette,
                    metrics: metrics.clone(),
                    facts: Arc::new(Mutex::new(SceneFacts::default())),
                });
                let window_handle = window.window_handle();
                let task_failure = Arc::clone(&failure_for_window);
                let task_reports = Arc::clone(&reports_for_window);
                let output = output_for_window.clone();
                let task_harness = harness.clone();
                cx.spawn(async move |cx| {
                    let result =
                        run_native_selection(cx, window_handle, task_harness, output, task_reports)
                            .await;
                    if let Err(error) = result {
                        record_failure(&task_failure, error.to_string());
                    }
                    let _ = window_handle.update(cx, |_, window, _| window.remove_window());
                    cx.update(|cx| cx.quit());
                })
                .detach();
                harness
            });
            cx.spawn(async move |cx| {
                if let Err(error) = result.await {
                    record_failure(&failure_for_app, error.to_string());
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });

    let error = failure
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    let reports = reports
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let report = serde_json::json!({
        "status": if error.is_none() { "passed" } else { "failed" },
        "error": error,
        "images": reports,
    });
    fs::write(
        &report_path,
        serde_json::to_vec_pretty(&report).expect("serialize terminal selection report"),
    )
    .expect("write terminal selection report");

    if let Some(error) = error {
        panic!("terminal selection native acceptance failed: {error}");
    }
    assert_eq!(reports.len(), 8, "one image for each scheme and mode");
}

/// The serial version features four different color schemes and appearances for the terminals. Each image is based on real-world scenarios where the same screen window is used across various devices.
///
/// @author kongweiguang
async fn run_native_selection(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    harness: Entity<SelectionNativeHarness>,
    output: PathBuf,
    reports: Arc<Mutex<Vec<ImageReport>>>,
) -> Result<(), Box<dyn std::error::Error>> {
    window.update(cx, |_, window, app| {
        window.resize(size(px(900.0), px(520.0)));
        // First, draw and simulate two frames. Let the platform process WM_SIZE before reading the rendered target.
        draw_simulated_frames(window, app);
        window.refresh();
    })?;
    cx.background_executor()
        .timer(Duration::from_millis(200))
        .await;
    window.update(cx, |_, window, app| draw_simulated_frames(window, app))?;
    cx.background_executor()
        .timer(Duration::from_millis(80))
        .await;

    let schemes = [
        TerminalColorScheme::Kerminal,
        TerminalColorScheme::TokyoNight,
        TerminalColorScheme::Solarized,
        TerminalColorScheme::Github,
    ];
    for scheme in schemes {
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            window.update(cx, |_, window, app| {
                let palette = terminal_palette_for_mode(window.appearance(), mode, scheme);
                harness.update(app, |harness, cx| {
                    harness.palette = palette;
                    harness.selection = terminal_selection_style(&palette);
                    cx.notify();
                });
                draw_simulated_frames(window, app);
            })?;
            // The platform consumes the resize request in the next frame. After waiting, it redraws the image, ensuring that the screenshot matches the desired size.
            cx.background_executor()
                .timer(Duration::from_millis(60))
                .await;
            let report = window.update(cx, |_, window, app| {
                let palette = terminal_palette_for_mode(window.appearance(), mode, scheme);
                let selection = terminal_selection_style(&palette);
                draw_simulated_frames(window, app);
                let image = window.render_to_image().map_err(io::Error::other)?;
                let facts = *harness
                    .read(app)
                    .facts
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                render_report(&image, facts, &palette, selection, scheme, mode, &output)
                    .map_err(io::Error::other)
            })??;
            if let Some(summary) = report.failure_summary() {
                eprintln!("{summary}");
                reports
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(report);
                return Err(io::Error::other(summary).into());
            }
            reports
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(report);
            cx.background_executor()
                .timer(Duration::from_millis(40))
                .await;
        }
    }
    Ok(())
}

/// Generate PNG files by sampling actual pixels and recording expected results. Any sampling failures will result in a readable description of the differences between the original and updated images.
///
/// @author kongweiguang
fn render_report(
    image: &RgbaImage,
    facts: SceneFacts,
    palette: &TerminalPalette,
    selection: TerminalSelectionStyle,
    scheme: TerminalColorScheme,
    mode: ThemeMode,
    output: &FilePath,
) -> Result<ImageReport, String> {
    if image.width() == 0 || image.height() == 0 {
        return Err("native renderer returned a zero-sized image".to_owned());
    }
    if !image.pixels().any(|pixel| pixel[3] != 0) {
        return Err("native renderer returned a fully transparent image".to_owned());
    }
    if facts.width <= 0.0 || facts.height <= 0.0 || facts.cell_width <= 0.0 {
        return Err("scene facts missing or invalid".to_owned());
    }
    // If the window is hidden and no paint is received, the render target will stop at a 1×1 size.
    // In this case, what is saved is just stretched color blocks. It must fail directly, rather
    // than generating a seemingly valid placeholder PNG file.
    let logical_aspect = facts.width / facts.height;
    let image_aspect = image.width() as f32 / image.height() as f32;
    if image.width() < 2 || image.height() < 2 || (image_aspect - logical_aspect).abs() > 0.01 {
        return Err(format!(
            "native renderer returned {}x{} for a {}x{} logical canvas (scale {:.3}, window_active={}); native window did not receive a paint/resize",
            image.width(),
            image.height(),
            facts.width,
            facts.height,
            facts.scale_factor,
            facts.window_active
        ));
    }

    let file = format!("{}-{}.png", scheme_name(scheme), mode_name(mode));
    save_normalized(image, &output.join(&file))?;

    let scale_x = image.width() as f32 / facts.width;
    let scale_y = image.height() as f32 / facts.height;
    let content_left = facts.origin_x + facts.inset;
    let content_top = facts.origin_y + facts.inset;
    let single_x0 = content_left + facts.cell_width * f32::from(SINGLE_START_COLUMN);
    let single_y0 = content_top + facts.line_height * f32::from(SINGLE_ROW);

    let selection_rgba = rgb_bytes(selection.background);
    let background_rgba = rgb_bytes(palette.background);
    let checker_rgba = hex_bytes(checker_hex(2, 60));

    let mut samples = Vec::new();
    let selected_blank = (
        content_left + facts.cell_width * (f32::from(SINGLE_START_COLUMN) + 2.5),
        content_top + facts.line_height * (f32::from(SINGLE_ROW) + 0.5),
    );
    let checker = (
        content_left + facts.cell_width * 60.5,
        content_top + facts.line_height * 2.5,
    );
    let corner_outside = (single_x0 - 0.2, single_y0 - 0.2);
    let corner_arc_outside = (single_x0 + 0.4, single_y0 + 0.4);
    let corner_inside = (single_x0 + 4.0, single_y0 + 4.0);
    let terminal_blank = (
        content_left + facts.cell_width * 80.5,
        content_top + facts.line_height * 15.5,
    );

    let actual = sample_pixel(image, selected_blank, scale_x, scale_y);
    samples.push(sample(
        "selected_blank_center",
        selected_blank,
        actual,
        Some(selection_rgba),
        "equals selection background",
        close_rgba(actual, selection_rgba),
    ));

    let actual = sample_pixel(image, checker, scale_x, scale_y);
    samples.push(sample(
        "unselected_checker",
        checker,
        actual,
        Some(checker_rgba),
        "differs from selection background",
        !close_rgba(actual, selection_rgba),
    ));

    let actual = sample_pixel(image, corner_outside, scale_x, scale_y);
    samples.push(sample(
        "rounded_corner_outside",
        corner_outside,
        actual,
        None,
        "outside the selection corner",
        !close_rgba(actual, selection_rgba),
    ));

    let actual = sample_pixel(image, corner_arc_outside, scale_x, scale_y);
    samples.push(sample(
        "rounded_corner_arc_outside",
        corner_arc_outside,
        actual,
        None,
        "inside selection bounds but outside rounded arc",
        !close_rgba(actual, selection_rgba),
    ));

    let actual = sample_pixel(image, corner_inside, scale_x, scale_y);
    samples.push(sample(
        "rounded_corner_inside",
        corner_inside,
        actual,
        Some(selection_rgba),
        "equals selection background at 4px inward",
        close_rgba(actual, selection_rgba),
    ));

    let actual = sample_pixel(image, terminal_blank, scale_x, scale_y);
    samples.push(sample(
        "unselected_terminal_blank",
        terminal_blank,
        actual,
        Some(background_rgba),
        "equals terminal background",
        close_rgba(actual, background_rgba),
    ));

    Ok(ImageReport {
        scheme: scheme_name(scheme),
        mode: mode_name(mode),
        file,
        render_size: [image.width(), image.height()],
        image_size: [OUTPUT_WIDTH, OUTPUT_HEIGHT],
        scale: [scale_x, scale_y],
        window_active: facts.window_active,
        physical_scale: facts.scale_factor,
        palette_background: background_rgba,
        selection_background: selection_rgba,
        foreground_fallback: rgb_bytes(selection.foreground_fallback),
        path_count: facts.path_count,
        left_boundary_corners_sharp: facts.left_boundary_corners_sharp,
        samples,
    })
}

/// The pixel samples serve as records of actual versus expected values. Any failure-related information is collected by ImageReport and then printed out in a unified manner.
///
/// @author kongweiguang
fn sample(
    name: &'static str,
    logical: (f32, f32),
    actual_rgba: [u8; 4],
    expected_rgba: Option<[u8; 4]>,
    expectation: &'static str,
    passed: bool,
) -> SampleReport {
    SampleReport {
        name,
        logical: [logical.0, logical.1],
        actual_rgba,
        expected_rgba,
        expectation,
        passed,
    }
}

/// Read pixels from the real RGBA image based on logical coordinates. Supports scaling at resolutions other than 1.0 DPI.
///
/// @author kongweiguang
fn sample_pixel(image: &RgbaImage, logical: (f32, f32), scale_x: f32, scale_y: f32) -> [u8; 4] {
    let x = ((logical.0 * scale_x).floor() as i64)
        .clamp(0, i64::from(image.width().saturating_sub(1))) as u32;
    let y = ((logical.1 * scale_y).floor() as i64)
        .clamp(0, i64::from(image.height().saturating_sub(1))) as u32;
    image.get_pixel(x, y).0
}

/// Compare the colors read back per channel; the tolerance only accounts for anti-aliasing, DPI scaling, and color management errors.
///
/// @author kongweiguang
fn close_rgba(actual: [u8; 4], expected: [u8; 4]) -> bool {
    actual.iter().zip(expected).all(|(actual, expected)| {
        (i16::from(*actual) - i16::from(expected)).abs() <= PIXEL_TOLERANCE
    })
}

/// Ensuring that the DPI scaling does not affect the size of the delivered files; the sampling process still reads from the original renderer image.
///
/// @author kongweiguang
fn save_normalized(image: &RgbaImage, path: &FilePath) -> Result<(), String> {
    let normalized = if image.width() == OUTPUT_WIDTH && image.height() == OUTPUT_HEIGHT {
        image.clone()
    } else {
        image::imageops::resize(image, OUTPUT_WIDTH, OUTPUT_HEIGHT, FilterType::Triangle)
    };
    normalized
        .save(path)
        .map_err(|error| format!("save {}: {error}", path.display()))
}

/// Render a frame synchronously and simulate the callback for the next two frames, giving the platform time to handle size-related events and reconstruct the rendering targets.
///
/// @author kongweiguang
fn draw_simulated_frames(window: &mut Window, app: &mut App) {
    draw_frame(window, app);
    window.simulate_next_frame(app);
    draw_frame(window, app);
    window.simulate_next_frame(app);
}

/// The dirty markers in the same layout only serve for testing purposes; they are cleared after the test is completed to prevent accumulation in subsequent assertions.
///
/// @author kongweiguang
fn draw_frame(window: &mut Window, app: &mut App) {
    let clear = window.draw(app);
    clear.clear(app);
}

/// The first failure will be retained. Any subsequent corrections to errors will not overwrite the original causes of the problems.
///
/// @author kongweiguang
fn record_failure(failure: &Mutex<Option<String>>, message: String) {
    let mut slot = failure
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if slot.is_none() {
        *slot = Some(message);
    }
}

/// The terminal RGB value serves as a reliable source for reporting the actual pixel values, thereby avoiding errors that may occur due to frequent conversions between different color spaces.
///
/// @author kongweiguang
fn rgb_bytes(color: TerminalRgb) -> [u8; 4] {
    [color.red, color.green, color.blue, 0xff]
}

/// The color blocks on the chessboard are generated from the same hexadecimal source, resulting in colors that meet the requirements for both the visualization and reporting purposes.
///
/// @author kongweiguang
fn hex_bytes(hex: u32) -> [u8; 4] {
    [
        ((hex >> 16) & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        (hex & 0xff) as u8,
        0xff,
    ]
}

/// The file names directly reflect the color scheme and lighting effects, which makes it easy to identify them during visual inspection.
///
/// @author kongweiguang
fn scheme_name(scheme: TerminalColorScheme) -> &'static str {
    match scheme {
        TerminalColorScheme::Kerminal => "kerminal",
        TerminalColorScheme::TokyoNight => "tokyonight",
        TerminalColorScheme::Solarized => "solarized",
        TerminalColorScheme::Github => "github",
        TerminalColorScheme::Catppuccin => "catppuccin",
        TerminalColorScheme::Dracula => "dracula",
        TerminalColorScheme::Nord => "nord",
        TerminalColorScheme::Gruvbox => "gruvbox",
        TerminalColorScheme::OneDark => "onedark",
    }
}

/// The file names directly reflect the color scheme and lighting effects, which makes it easy to identify them during visual inspection.
///
/// @author kongweiguang
fn mode_name(mode: ThemeMode) -> &'static str {
    match mode {
        ThemeMode::Light => "light",
        ThemeMode::Dark => "dark",
        ThemeMode::System => "system",
    }
}
