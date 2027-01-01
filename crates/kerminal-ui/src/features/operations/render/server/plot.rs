//! Server monitoring trend charts, hover crosshairs, and percentage progress bar painting.
//!
//! @author kongweiguang

use super::super::super::state::{ServerInfoMetricSample, time_series_position};
use super::format::{percentage_label, server_rate_label, server_timestamp_label};
use crate::theme::ThemeTokens;
use gpui_kit::{
    AnyElement, App, Bounds, Corners, ElementId, Hsla, IntoElement, PathBuilder, Pixels, Point,
    SharedString, Window,
    assets::IconName,
    component::{
        Icon,
        plot::{
            Grid, Plot, PlotElement,
            tooltip::{CrossLine, Dot, Tooltip as PlotTooltip, TooltipState},
        },
        tooltip::Tooltip,
    },
    div, fill, linear_color_stop, linear_gradient, point,
    prelude::*,
    px, relative, size,
};

/// Fixed height (logical pixels) of the overview 2x2 trend charts; balances area fill and hover readability within the two-row structure.
pub(super) const SERVER_METRIC_PLOT_HEIGHT_PX: f32 = 36.0;
/// Fixed height (logical pixels) of the full-width trend charts on the resource detail page.
pub(super) const SERVER_RESOURCE_PLOT_HEIGHT_PX: f32 = 48.0;

const PLOT_HORIZONTAL_INSET_PX: f32 = 3.0;
const PLOT_TOP_INSET_PX: f32 = 4.0;
const PLOT_BOTTOM_INSET_PX: f32 = 3.0;
const PLOT_STROKE_WIDTH_PX: f32 = 1.5;
const PLOT_LATEST_DOT_SIZE_PX: f32 = 4.0;
const PLOT_LATEST_HALO_SIZE_PX: f32 = 8.0;
const PLOT_SINGLE_POINT_DOT_SIZE_PX: f32 = 3.0;
const METER_HEIGHT_PX: f32 = 6.0;

/// Numeric formatting unit of a trend chart, letting hover bubbles present percentages or transfer rates semantically.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ServerPlotUnit {
    Percent,
    BytesPerSecond,
}

/// Complete semantic and interactive configuration needed to paint a trend chart.
///
/// @author kongweiguang
pub(super) struct ServerHistoryPlotSpec {
    pub(super) id: ElementId,
    pub(super) series_label: SharedString,
    pub(super) unit: ServerPlotUnit,
    pub(super) samples: Vec<ServerInfoMetricSample>,
    pub(super) minimum: f64,
    pub(super) maximum: f64,
    pub(super) line: Hsla,
    pub(super) height_px: f32,
}

/// Compact data structure of the overview 2x2 trend cells; dynamic numbers are uniformly fixed-width and right-aligned to eliminate refresh jitter.
///
/// @author kongweiguang
pub(super) struct ServerMetricTileData {
    pub(super) id: &'static str,
    pub(super) icon: IconName,
    pub(super) title: String,
    pub(super) current: String,
    pub(super) sublabel_prefix: Option<String>,
    pub(super) sublabel_value: String,
    pub(super) sublabel_tooltip: Option<String>,
    pub(super) unit: ServerPlotUnit,
    pub(super) samples: Vec<ServerInfoMetricSample>,
    pub(super) minimum: f64,
    pub(super) maximum: f64,
    pub(super) accent: Hsla,
}

/// PlotElement lets operations trends directly use GPUI Kit's native painting and hover lifecycle without stealing focus.
///
/// @author kongweiguang
struct OperationsTimelinePlot {
    id: ElementId,
    series_label: SharedString,
    unit: ServerPlotUnit,
    samples: Vec<ServerInfoMetricSample>,
    minimum: f64,
    maximum: f64,
    line: Hsla,
    reference_line: Hsla,
    dot_stroke: Hsla,
}

impl IntoElement for OperationsTimelinePlot {
    type Element = PlotElement<Self>;

    /// Kit PlotElement hosts painting and the hover hit area, so the view layer maintains no extra hover entity state.
    ///
    /// @author kongweiguang
    fn into_element(self) -> Self::Element {
        PlotElement::new(self)
    }
}

impl OperationsTimelinePlot {
    /// Compute inner plot geometry so strokes, dots, and the 50% reference line are not cropped flush against container edges.
    ///
    /// @author kongweiguang
    fn inner_rect(&self, bounds: Bounds<Pixels>) -> Option<(Pixels, Pixels, Pixels, Pixels)> {
        let width = bounds.size.width - px(PLOT_HORIZONTAL_INSET_PX * 2.0);
        let height = bounds.size.height - px(PLOT_TOP_INSET_PX + PLOT_BOTTOM_INSET_PX);
        if width <= px(2.0) || height <= px(2.0) {
            return None;
        }
        Some((
            px(PLOT_HORIZONTAL_INSET_PX),
            px(PLOT_TOP_INSET_PX),
            width,
            height,
        ))
    }

    /// Return the series start/end timestamps; None when there are no samples.
    ///
    /// @author kongweiguang
    fn time_window(&self) -> Option<(u64, u64)> {
        let start = self.samples.first()?.sampled_at_unix_ms;
        let end = self
            .samples
            .last()
            .map_or(start, |sample| sample.sampled_at_unix_ms);
        Some((start, end))
    }
}

impl Plot for OperationsTimelinePlot {
    /// A stable element identity enables PlotElement's native hover hit-testing and crosshair transitions.
    ///
    /// @author kongweiguang
    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    /// Paint the 50% light dashed reference line, the segmented low-alpha area gradient fill, the main polyline, and the latest valid point dot;
    /// `None` or out-of-range samples continue to act as pen-up gaps, never connecting lines across gaps.
    ///
    /// @author kongweiguang
    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, _cx: &mut App) {
        let Some((rel_left, rel_top, width, height)) = self.inner_rect(bounds) else {
            return;
        };
        let Some((start_at_unix_ms, end_at_unix_ms)) = self.time_window() else {
            return;
        };

        // The 50% horizontal light dashed reference line is only presented as a visual ruler when there is enough height.
        let mid_y_rel = rel_top + height * 0.5;
        Grid::new()
            .y([mid_y_rel])
            .stroke(self.reference_line)
            .dash_array(&[px(3.0), px(3.0)])
            .paint(&bounds, window);

        let left = bounds.origin.x + rel_left;
        let top = bounds.origin.y + rel_top;
        let baseline_y = top + height;

        let mut segment: Vec<Point<Pixels>> = Vec::new();
        let mut latest_valid_point: Option<Point<Pixels>> = None;

        for sample in &self.samples {
            let Some(value) = sample.value else {
                paint_timeline_segment(&segment, baseline_y, self.line, window);
                segment.clear();
                continue;
            };
            let Some((x_ratio, y_ratio)) = time_series_position(
                sample.sampled_at_unix_ms,
                value,
                start_at_unix_ms,
                end_at_unix_ms,
                self.minimum,
                self.maximum,
            ) else {
                paint_timeline_segment(&segment, baseline_y, self.line, window);
                segment.clear();
                continue;
            };
            let current_point = point(left + width * x_ratio as f32, top + height * y_ratio as f32);
            segment.push(current_point);
            latest_valid_point = Some(current_point);
        }
        paint_timeline_segment(&segment, baseline_y, self.line, window);

        if let Some(latest) = latest_valid_point {
            paint_dot_quad(
                latest,
                px(PLOT_LATEST_HALO_SIZE_PX),
                self.line.opacity(0.22),
                window,
            );
            paint_dot_quad(latest, px(PLOT_LATEST_DOT_SIZE_PX), self.line, window);
        }
    }

    /// Hit-test the nearest valid sample on the time axis by mouse x-coordinate, skipping missing or out-of-range gaps.
    ///
    /// @author kongweiguang
    fn tooltip_state(
        &self,
        position: Point<Pixels>,
        bounds: Bounds<Pixels>,
        _cx: &App,
    ) -> Option<TooltipState> {
        let (rel_left, rel_top, width, height) = self.inner_rect(bounds)?;
        let (start_at_unix_ms, end_at_unix_ms) = self.time_window()?;
        let x_ratio = ((position.x - rel_left).as_f32() / width.as_f32()).clamp(0.0, 1.0) as f64;
        let index = nearest_valid_sample_index(&self.samples, x_ratio, self.minimum, self.maximum)?;
        let sample = self.samples.get(index)?;
        let value = sample.value?;
        let (px_ratio, py_ratio) = time_series_position(
            sample.sampled_at_unix_ms,
            value,
            start_at_unix_ms,
            end_at_unix_ms,
            self.minimum,
            self.maximum,
        )?;
        let dot = point(
            rel_left + width * px_ratio as f32,
            rel_top + height * py_ratio as f32,
        );
        Some(TooltipState::new(index, dot, vec![dot]))
    }

    /// Render the compact hover vertical crosshair, focus dot, and value-time bubble; a deferred overlay neither steals focus nor gets cropped out of bounds.
    ///
    /// @author kongweiguang
    fn tooltip(
        &self,
        state: &TooltipState,
        cursor: Point<Pixels>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<AnyElement> {
        let sample = self.samples.get(state.index)?;
        let value = sample.value?;
        let value_label = format_plot_sample_value(value, self.unit);
        let time_label = server_timestamp_label(Some(sample.sampled_at_unix_ms));

        let tooltip = PlotTooltip::new(cursor, bounds.size)
            .gap(px(6.0))
            .min_w(px(116.0))
            .cross_line(CrossLine::new(state.cross_line).height(bounds.size.height.as_f32()))
            .dots(state.dots.iter().map(|dot| {
                Dot::new(*dot)
                    .size(px(5.0))
                    .halo(px(11.0))
                    .stroke(self.dot_stroke)
                    .fill(self.line)
            }))
            .title(time_label)
            .row(self.line, self.series_label.clone(), value_label);

        Some(tooltip.into_any_element())
    }
}

/// Paint one continuous run of valid samples: two or more points first draw the vertical low-alpha area gradient then the main polyline; a single point draws only a solid dot.
///
/// @author kongweiguang
fn paint_timeline_segment(
    points: &[Point<Pixels>],
    baseline_y: Pixels,
    color: Hsla,
    window: &mut Window,
) {
    match points {
        [] => {}
        [single] => {
            paint_dot_quad(*single, px(PLOT_SINGLE_POINT_DOT_SIZE_PX), color, window);
        }
        [first, .., last] => {
            let mut area = PathBuilder::fill();
            area.move_to(point(first.x, baseline_y));
            area.line_to(*first);
            for pt in &points[1..] {
                area.line_to(*pt);
            }
            area.line_to(point(last.x, baseline_y));
            area.close();
            if let Ok(path) = area.build() {
                window.paint_path(
                    path,
                    linear_gradient(
                        180.0,
                        linear_color_stop(color.opacity(0.22), 0.0),
                        linear_color_stop(color.opacity(0.02), 1.0),
                    ),
                );
            }

            let mut stroke = PathBuilder::stroke(px(PLOT_STROKE_WIDTH_PX));
            stroke.move_to(*first);
            for pt in &points[1..] {
                stroke.line_to(*pt);
            }
            if let Ok(path) = stroke.build() {
                window.paint_path(path, color);
            }
        }
    }
}

/// Use rounded quads for light dots or soft halos, avoiding triangle-mesh tessellation for every small circle during high-frequency repaints.
///
/// @author kongweiguang
fn paint_dot_quad(center: Point<Pixels>, diameter: Pixels, color: Hsla, window: &mut Window) {
    let half = diameter * 0.5;
    let rect = Bounds::new(
        point(center.x - half, center.y - half),
        size(diameter, diameter),
    );
    window.paint_quad(fill(rect, color).corner_radii(Corners::all(half)));
}

/// Decide whether the sample series contains at least two valid points within the physical range; never fabricate a trend curve when there are too few.
///
/// @author kongweiguang
pub(super) fn has_plottable_series(
    samples: &[ServerInfoMetricSample],
    minimum: f64,
    maximum: f64,
) -> bool {
    if !minimum.is_finite() || !maximum.is_finite() || maximum <= minimum {
        return false;
    }
    samples
        .iter()
        .filter_map(|sample| sample.value)
        .filter(|value| value.is_finite() && *value >= minimum && *value <= maximum)
        .take(2)
        .count()
        == 2
}

/// Find the nearest valid sample index by normalized x-coordinate, ignoring nulls and out-of-range bad samples.
///
/// @author kongweiguang
pub(super) fn nearest_valid_sample_index(
    samples: &[ServerInfoMetricSample],
    target_x_ratio: f64,
    minimum: f64,
    maximum: f64,
) -> Option<usize> {
    if !target_x_ratio.is_finite() || samples.is_empty() {
        return None;
    }
    let start_at_unix_ms = samples.first()?.sampled_at_unix_ms;
    let end_at_unix_ms = samples
        .last()
        .map_or(start_at_unix_ms, |sample| sample.sampled_at_unix_ms);
    let target_x = target_x_ratio.clamp(0.0, 1.0);

    let mut best: Option<(usize, f64)> = None;
    for (index, sample) in samples.iter().enumerate() {
        let Some(value) = sample.value else {
            continue;
        };
        let Some((x_ratio, _)) = time_series_position(
            sample.sampled_at_unix_ms,
            value,
            start_at_unix_ms,
            end_at_unix_ms,
            minimum,
            maximum,
        ) else {
            continue;
        };
        let distance = (x_ratio - target_x).abs();
        if best.is_none_or(|(_, best_distance)| distance < best_distance) {
            best = Some((index, distance));
        }
    }
    best.map(|(index, _)| index)
}

/// Format hover readings by the chart metric unit, keeping precision and unit rules consistent with the main readings and the resource page.
///
/// @author kongweiguang
pub(super) fn format_plot_sample_value(value: f64, unit: ServerPlotUnit) -> String {
    match unit {
        ServerPlotUnit::Percent => percentage_label(Some(value)),
        ServerPlotUnit::BytesPerSecond => server_rate_label(Some(value)),
    }
}

/// Show a soft horizontal baseline placeholder when fewer than two valid historical samples exist, never disguising a single point or nulls as a historical trend.
///
/// @author kongweiguang
pub(super) fn server_history_plot(
    spec: ServerHistoryPlotSpec,
    theme: ThemeTokens,
) -> impl IntoElement {
    let has_series = has_plottable_series(&spec.samples, spec.minimum, spec.maximum);
    div()
        .w_full()
        .h(px(spec.height_px))
        .when(!has_series, |plot| {
            plot.flex().items_center().child(
                div()
                    .w_full()
                    .h(px(1.0))
                    .border_b_1()
                    .border_dashed()
                    .border_color(theme.tool_panel_border),
            )
        })
        .when(has_series, |plot| {
            plot.child(
                OperationsTimelinePlot {
                    id: spec.id,
                    series_label: spec.series_label,
                    unit: spec.unit,
                    samples: spec.samples,
                    minimum: spec.minimum,
                    maximum: spec.maximum,
                    line: spec.line,
                    reference_line: theme.tool_panel_border.opacity(0.75),
                    dot_stroke: theme.panel,
                }
                .into_element(),
            )
        })
}

/// Overview 2x2 metric cell: top row icon title + fixed-width right-aligned current value, second row fixed-width right-aligned subtitle/peak, bottom row area trend chart.
///
/// @author kongweiguang
pub(super) fn server_metric_tile(
    data: ServerMetricTileData,
    theme: ThemeTokens,
    mono_font_family: SharedString,
) -> impl IntoElement {
    let ServerMetricTileData {
        id,
        icon,
        title,
        current,
        sublabel_prefix,
        sublabel_value,
        sublabel_tooltip,
        unit,
        samples,
        minimum,
        maximum,
        accent,
    } = data;
    let tooltip_text =
        SharedString::from(
            sublabel_tooltip.unwrap_or_else(|| match sublabel_prefix.as_deref() {
                Some(prefix) => format!("{prefix} {sublabel_value}"),
                None => sublabel_value.clone(),
            }),
        );
    let sublabel_row = div()
        .id(SharedString::from(format!(
            "operations-server-tile-sub-{id}"
        )))
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(theme.metrics.gap * 0.5)
        .text_size(theme.text_xs)
        .line_height(relative(1.35))
        .text_color(theme.muted)
        .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
        .when_some(sublabel_prefix, |row, prefix| {
            row.child(div().flex_shrink_0().child(prefix))
        })
        .child(
            div()
                .min_w_0()
                .flex_1()
                .text_right()
                .font_family(mono_font_family.clone())
                .truncate()
                .child(sublabel_value),
        );

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap * 0.5)
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(theme.metrics.gap * 0.5)
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(theme.metrics.gap * 0.5)
                        .text_size(theme.text_xs)
                        .line_height(relative(1.4))
                        .text_color(theme.muted)
                        .child(
                            Icon::new(icon)
                                .size(theme.metrics.icon_size * 0.875)
                                .text_color(accent),
                        )
                        .child(div().min_w_0().truncate().child(title.clone())),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_right()
                        .text_size(theme.text_sm)
                        .line_height(relative(1.4))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .font_family(mono_font_family)
                        .text_color(theme.foreground)
                        .child(current),
                ),
        )
        .child(sublabel_row)
        .child(server_history_plot(
            ServerHistoryPlotSpec {
                id: ElementId::from(SharedString::from(format!(
                    "operations-server-plot-overview-{id}"
                ))),
                series_label: SharedString::from(title),
                unit,
                samples,
                minimum,
                maximum,
                line: accent,
                height_px: SERVER_METRIC_PLOT_HEIGHT_PX,
            },
            theme,
        ))
}

/// The two columns of metric rows share hairline separators; the last row draws no bottom edge to avoid doubling the outer frame line.
///
/// @author kongweiguang
pub(super) fn server_metric_pair(
    left: impl IntoElement,
    right: impl IntoElement,
    theme: ThemeTokens,
    last_row: bool,
) -> impl IntoElement {
    div()
        .w_full()
        .flex()
        .flex_row()
        .when(!last_row, |row| {
            row.border_b_1().border_color(theme.tool_panel_border)
        })
        .child(server_metric_column(left, true, theme))
        .child(server_metric_column(right, false, theme))
}

/// A single trend cell keeps flexible width and moderate padding; the right column draws no extra separator.
///
/// @author kongweiguang
fn server_metric_column(
    content: impl IntoElement,
    divider: bool,
    theme: ThemeTokens,
) -> impl IntoElement {
    div()
        .min_w_0()
        .flex_1()
        .p(theme.metrics.gap * 1.25)
        .when(divider, |column| {
            column.border_r_1().border_color(theme.tool_panel_border)
        })
        .child(content)
}

/// Thin 6px utilization progress bar with rounded-corner clipping; expresses normal/warning/alert levels via `ThemeTokens::monitor_usage_color`,
/// unknown or out-of-range samples keep an empty track instead of fabricating zero utilization.
///
/// @author kongweiguang
pub(super) fn server_percentage_meter(value: Option<f64>, theme: ThemeTokens) -> impl IntoElement {
    let valid = value.filter(|value| value.is_finite() && (0.0..=100.0).contains(value));
    let ratio = valid.map_or(0.0, |value| (value / 100.0) as f32);
    let fill_color = valid.map_or(theme.accent, |percent| theme.monitor_usage_color(percent));
    div()
        .w_full()
        .h(px(METER_HEIGHT_PX))
        .rounded_full()
        .overflow_hidden()
        .bg(theme.hover)
        .when(valid.is_some(), |track| {
            track.child(
                div()
                    .w(relative(ratio))
                    .h_full()
                    .rounded_full()
                    .bg(fill_color),
            )
        })
}
