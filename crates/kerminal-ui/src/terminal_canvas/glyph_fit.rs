//! 单列非 ASCII/私用区图符的溢出裁剪与实际墨迹等比缩放定位。
//!
//! 仅当右邻确认为显式单列 ASCII 空格时借用一格裁剪；否则按字形实际墨迹框
//! 最小比例缩放并居中到原单元格内。Linux 额外复测最终字号的栅格墨迹框并对齐
//! 设备像素基线，以防 fractional DPI 下 hint 取整导致贴边裁切。
//!
//! @author kongweiguang

use std::ops::Range;

use gpui_kit::{
    Bounds, FontId, GlyphId, Pixels, Point, ShapedLine, TextRun, Window, point, px, size,
};
use kerminal_terminal::snapshot::TerminalRow;

use super::paint::{TerminalPaintGrid, shape_cached_line};

/// 单列非 ASCII 字形（含基字符携带组合符的单列簇）只在右邻确认为显式单列 ASCII 空格时
/// 向右放宽一格裁剪；无空格可借的单列私用区图符由 `fit_private_use_glyph` 在原格内等比缩小。
/// 宽字、右邻带组合符、部分可见和视口末列保持原裁剪；不改逻辑列宽、背景、选区、光标占位或
/// 命中几何，避免按字体名、图标或固定像素打补丁。
///
/// @author kongweiguang
pub(crate) fn glyph_clip_columns(
    row: &TerminalRow,
    glyph: &str,
    glyph_columns: Range<u16>,
    visible_glyph_columns: Range<u16>,
    viewport_columns: u16,
) -> Range<u16> {
    let single_cell = glyph_columns.end == glyph_columns.start.saturating_add(1);
    if glyph.is_ascii()
        || !single_cell
        || visible_glyph_columns != glyph_columns
        || glyph_columns.end >= viewport_columns
        || !terminal_cell_is_blank(row, glyph_columns.end)
    {
        return visible_glyph_columns;
    }
    visible_glyph_columns.start
        ..visible_glyph_columns
            .end
            .saturating_add(1)
            .min(viewport_columns)
}

/// 真实快照由 `push_cell_run` 生成按列有序且不重叠的 run/span；空白只认右邻精确覆盖单列且
/// 字节恰为 ASCII 空格的 span。组合字符沿用基字符列宽，带组合符的空格字节不等于单空格，
/// 宽字尾列和缺失 span 均按占用处理，防止相邻图标、中文或组合簇被覆盖。
///
/// @author kongweiguang
pub(crate) fn terminal_cell_is_blank(row: &TerminalRow, column: u16) -> bool {
    let run_index = row.runs.partition_point(|run| run.end_column <= column);
    let Some(run) = row.runs.get(run_index) else {
        return false;
    };
    if !(run.start_column..run.end_column).contains(&column) {
        return false;
    }
    let span_index = run
        .cell_spans
        .partition_point(|span| span.column_range.end <= column);
    let Some(span) = run.cell_spans.get(span_index) else {
        return false;
    };
    span.column_range.start == column
        && span.column_range.end == column.saturating_add(1)
        && run.text.as_bytes().get(span.byte_range.clone()) == Some(b" ")
}

/// 仅通用 Unicode 私用区单码位图符参与额外墨迹测量，覆盖 BMP 与第 15/16 补充平面；
/// Powerline 分隔符段按终端约定跨格拼接，排除在外以保护接缝。
///
/// @author kongweiguang
pub(crate) fn is_private_use_icon(glyph: &str) -> bool {
    let mut chars = glyph.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    if chars.next().is_some() {
        return false;
    }
    let code = ch as u32;
    let in_private_use = (0xE000..=0xF8FF).contains(&code)
        || (0xF0000..=0xFFFFD).contains(&code)
        || (0x100000..=0x10FFFD).contains(&code);
    in_private_use && !(0xE0B0..=0xE0D7).contains(&code)
}

/// 以单元格左上为原点的实际墨迹框计算最小必要等比缩放；完整落在格内或尺寸无效时返回 None。
/// 只决定字形绘制比例，不改逻辑列宽、背景、选区、光标占位或命中几何。
///
/// @author kongweiguang
pub(crate) fn fit_icon_scale(
    ink: Bounds<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
) -> Option<f32> {
    let width = ink.size.width.as_f32();
    let height = ink.size.height.as_f32();
    if !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
        || !cell_width.as_f32().is_finite()
        || !line_height.as_f32().is_finite()
        || cell_width <= px(0.0)
        || line_height <= px(0.0)
    {
        return None;
    }
    let epsilon = px(0.01);
    if ink.origin.x >= -epsilon
        && ink.origin.y >= -epsilon
        && ink.right() <= cell_width + epsilon
        && ink.bottom() <= line_height + epsilon
    {
        return None;
    }
    let scale = (cell_width.as_f32() / width)
        .min(line_height.as_f32() / height)
        .min(1.0);
    (scale.is_finite() && scale > 0.0).then_some(scale)
}

/// 保留缩放前墨迹中心并夹紧到单元格内，返回缩放后墨迹相对单元格左上角的目标位置。
/// 仅贴边时平移最小必要距离，避免缩放后图标偏离原视觉重心；Linux 走设备像素定位，
/// 该函数仍用于其他平台与跨平台单测。
///
/// @author kongweiguang
#[cfg(any(not(target_os = "linux"), test))]
pub(crate) fn fitted_icon_target(
    ink: Bounds<Pixels>,
    scaled_size: gpui_kit::Size<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
) -> Point<Pixels> {
    let center_x = ink.origin.x.as_f32() + ink.size.width.as_f32() * 0.5;
    let center_y = ink.origin.y.as_f32() + ink.size.height.as_f32() * 0.5;
    let left = (center_x - scaled_size.width.as_f32() * 0.5).clamp(
        0.0,
        (cell_width.as_f32() - scaled_size.width.as_f32()).max(0.0),
    );
    let top = (center_y - scaled_size.height.as_f32() * 0.5).clamp(
        0.0,
        (line_height.as_f32() - scaled_size.height.as_f32()).max(0.0),
    );
    point(px(left), px(top))
}

/// 读取已塑形的单字形信息；多 run、多 glyph 或 emoji 不参与图标适配。
///
/// @author kongweiguang
fn single_shaped_glyph(line: &ShapedLine) -> Option<(FontId, GlyphId, Pixels, Point<Pixels>)> {
    let [run] = line.runs.as_slice() else {
        return None;
    };
    let [glyph] = &*run.glyphs else {
        return None;
    };
    (!glyph.is_emoji).then_some((run.font_id, glyph.id, line.font_size, glyph.position))
}

/// 返回已塑形单字形的实际墨迹框（逻辑像素，与 typographic_bounds 同坐标约定）。
/// Linux 复用 GPUI 栅格缓存按真实 glyph_id 度量；其他平台保持 typographic_bounds。
///
/// @author kongweiguang
fn measure_glyph_ink_bounds(
    window: &mut Window,
    _glyph: &str,
    line: &ShapedLine,
) -> Option<Bounds<Pixels>> {
    let (font_id, glyph_id, font_size, _) = single_shaped_glyph(line)?;
    #[cfg(target_os = "linux")]
    let scale_factor = window.scale_factor();
    let text_system = window.text_system();
    #[cfg(target_os = "linux")]
    let bounds = text_system
        .glyph_ink_bounds(font_id, glyph_id, font_size, scale_factor)
        .ok()?;
    #[cfg(not(target_os = "linux"))]
    let bounds = {
        let _ = glyph_id;
        let ch = _glyph.chars().next()?;
        text_system
            .typographic_bounds(font_id, font_size, ch)
            .ok()?
    };
    let finite = [
        bounds.origin.x,
        bounds.origin.y,
        bounds.size.width,
        bounds.size.height,
    ]
    .iter()
    .all(|value| value.as_f32().is_finite());
    (finite && bounds.size.width > px(0.0) && bounds.size.height > px(0.0)).then_some(bounds)
}

/// 把墨迹框换算为相对单元格左上角的屏幕坐标框，并返回基线相对 origin 的纵向偏移。
///
/// @author kongweiguang
fn shaped_glyph_ink_rect(
    line: &ShapedLine,
    bounds: Bounds<Pixels>,
    line_height: Pixels,
) -> Option<(Bounds<Pixels>, Pixels)> {
    let (_, _, _, position) = single_shaped_glyph(line)?;
    let baseline = (line_height - line.ascent - line.descent) / 2.0 + line.ascent + position.y;
    let ink = Bounds {
        origin: point(
            position.x + bounds.origin.x,
            baseline - bounds.origin.y - bounds.size.height,
        ),
        size: bounds.size,
    };
    Some((ink, baseline))
}

/// 在单元格安全设备像素区间内定位 Linux 缩放字形：返回整数基线绝对设备坐标与墨迹像素宽高；
/// 放不下时返回下一次收缩比例，无效输入返回 0。左/上取 ceil、右/下取 floor 保留设备像素
/// 量化余量；整数基线可消除子像素变体带来的宽度偏移；其他平台保留该纯函数供单测覆盖。
///
/// @author kongweiguang
#[cfg(any(target_os = "linux", test))]
pub(crate) fn place_linux_scaled_ink(
    measured: Bounds<Pixels>,
    scale_factor: f32,
    cell_origin: Point<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
    original_center: Point<Pixels>,
) -> Result<(i32, i32, i32, i32), f32> {
    let finite = [
        measured.origin.x,
        measured.origin.y,
        measured.size.width,
        measured.size.height,
    ]
    .iter()
    .all(|value| value.as_f32().is_finite())
        && scale_factor.is_finite();
    if !finite
        || scale_factor <= 0.0
        || measured.size.width <= px(0.0)
        || measured.size.height <= px(0.0)
    {
        return Err(0.0);
    }
    let min_x_dev = (cell_origin.x.as_f32() * scale_factor).ceil() as i32;
    let max_x_dev = ((cell_origin.x.as_f32() + cell_width.as_f32()) * scale_factor).floor() as i32;
    let min_y_dev = (cell_origin.y.as_f32() * scale_factor).ceil() as i32;
    let max_y_dev = ((cell_origin.y.as_f32() + line_height.as_f32()) * scale_factor).floor() as i32;
    let available_width = max_x_dev - min_x_dev;
    let available_height = max_y_dev - min_y_dev;
    if available_width <= 0 || available_height <= 0 {
        return Err(0.0);
    }
    let left_dev = (measured.origin.x.as_f32() * scale_factor).round() as i32;
    let top_dev = (-(measured.origin.y.as_f32() + measured.size.height.as_f32()) * scale_factor)
        .round() as i32;
    let width_dev = (measured.size.width.as_f32() * scale_factor)
        .round()
        .max(1.0) as i32;
    let height_dev = (measured.size.height.as_f32() * scale_factor)
        .round()
        .max(1.0) as i32;
    if width_dev > available_width || height_dev > available_height {
        let ratio = (available_width as f32 / width_dev as f32)
            .min(available_height as f32 / height_dev as f32);
        return Err(if ratio.is_finite() && ratio > 0.0 && ratio < 1.0 {
            ratio
        } else {
            0.0
        });
    }
    let scaled_width = width_dev as f32 / scale_factor;
    let scaled_height = height_dev as f32 / scale_factor;
    let target_left = (original_center.x.as_f32() - scaled_width * 0.5)
        .clamp(0.0, (cell_width.as_f32() - scaled_width).max(0.0));
    let target_top = (original_center.y.as_f32() - scaled_height * 0.5)
        .clamp(0.0, (line_height.as_f32() - scaled_height).max(0.0));
    let desired_baseline_x =
        ((cell_origin.x.as_f32() + target_left) * scale_factor - left_dev as f32).round() as i32;
    let min_baseline_x = min_x_dev - left_dev;
    let max_baseline_x = max_x_dev - left_dev - width_dev;
    let desired_baseline_y =
        ((cell_origin.y.as_f32() + target_top) * scale_factor - top_dev as f32).round() as i32;
    let min_baseline_y = min_y_dev - top_dev;
    let max_baseline_y = max_y_dev - top_dev - height_dev;
    Ok((
        desired_baseline_x.clamp(min_baseline_x, max_baseline_x),
        desired_baseline_y.clamp(min_baseline_y, max_baseline_y),
        width_dev,
        height_dev,
    ))
}

/// Linux 缩放后复测最终字号的实际栅格墨迹框；因 hint 像素取整仍超出时最多再修正两次，
/// 最终把基线对齐到设备像素栅格并按单元格内像素范围夹紧，避免无界循环、过度缩小或
/// 子像素变体导致贴边裁切。
///
/// @author kongweiguang
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn fit_linux_scaled_glyph(
    window: &mut Window,
    glyph: &str,
    text_run: &TextRun,
    font_size: Pixels,
    initial_scale: f32,
    original_ink: Bounds<Pixels>,
    cell_origin: Point<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
) -> Option<(Point<Pixels>, ShapedLine)> {
    let scale_factor = window.scale_factor();
    if !scale_factor.is_finite() || scale_factor <= 0.0 {
        return None;
    }
    let original_center = point(
        px(original_ink.origin.x.as_f32() + original_ink.size.width.as_f32() * 0.5),
        px(original_ink.origin.y.as_f32() + original_ink.size.height.as_f32() * 0.5),
    );
    let mut scale = initial_scale;
    for _ in 0..3 {
        let scaled_font_size = px(font_size.as_f32() * scale);
        if !scaled_font_size.as_f32().is_finite() || scaled_font_size <= px(0.0) {
            return None;
        }
        let scaled_line = shape_cached_line(
            window,
            glyph,
            scaled_font_size,
            std::slice::from_ref(text_run),
            None,
        );
        let (font_id, glyph_id, line_font_size, glyph_position) =
            single_shaped_glyph(&scaled_line)?;
        let measured = window
            .text_system()
            .glyph_ink_bounds(font_id, glyph_id, line_font_size, scale_factor)
            .ok()?;
        match place_linux_scaled_ink(
            measured,
            scale_factor,
            cell_origin,
            cell_width,
            line_height,
            original_center,
        ) {
            Ok((baseline_x, baseline_y, _, _)) => {
                let baseline_offset = (line_height - scaled_line.ascent - scaled_line.descent)
                    / 2.0
                    + scaled_line.ascent
                    + glyph_position.y;
                let origin = point(
                    px(baseline_x as f32 / scale_factor) - glyph_position.x,
                    px(baseline_y as f32 / scale_factor) - baseline_offset,
                );
                return Some((origin, scaled_line));
            }
            Err(ratio) if ratio.is_finite() && ratio > 0.0 && ratio < 1.0 => {
                scale *= ratio;
            }
            Err(_) => return None,
        }
    }
    None
}

/// 无空格可借的单列私用区图符按已塑形字形的实际墨迹范围等比缩小并居中到自身单元格；
/// 普通绘制与块光标反色调用同一函数，保证字号与位置一致。Linux 缩放后复测最终字号的实际
/// 墨迹框再做像素栅格定位；任何平台/塑形异常时安全回落原字号与原位置。
///
/// 返回 `(origin, line, did_fit)` 供行缓存判断是否需要跟踪原点相位。
///
/// @author kongweiguang
pub(crate) fn fit_private_use_glyph(
    window: &mut Window,
    glyph: &str,
    text_run: &TextRun,
    line: ShapedLine,
    origin: Point<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
) -> (Point<Pixels>, ShapedLine, bool) {
    let Some(bounds) = measure_glyph_ink_bounds(window, glyph, &line) else {
        return (origin, line, false);
    };
    let Some((ink, _)) = shaped_glyph_ink_rect(&line, bounds, line_height) else {
        return (origin, line, false);
    };
    let Some(scale) = fit_icon_scale(ink, cell_width, line_height) else {
        return (origin, line, false);
    };
    #[cfg(target_os = "linux")]
    {
        match fit_linux_scaled_glyph(
            window,
            glyph,
            text_run,
            line.font_size,
            scale,
            ink,
            origin,
            cell_width,
            line_height,
        ) {
            Some((fitted_origin, fitted_line)) => (fitted_origin, fitted_line, true),
            None => (origin, line, false),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let scaled_font_size = px(line.font_size.as_f32() * scale);
        if !scaled_font_size.as_f32().is_finite() || scaled_font_size <= px(0.0) {
            return (origin, line, false);
        }
        let scaled_line = shape_cached_line(
            window,
            glyph,
            scaled_font_size,
            std::slice::from_ref(text_run),
            None,
        );
        let Some((_, _, _, scaled_position)) = single_shaped_glyph(&scaled_line) else {
            return (origin, line, false);
        };
        let scaled_bounds = bounds.map(|value| value * scale);
        let scaled_baseline = (line_height - scaled_line.ascent - scaled_line.descent) / 2.0
            + scaled_line.ascent
            + scaled_position.y;
        let scaled_ink_left = scaled_position.x + scaled_bounds.origin.x;
        let scaled_ink_top = scaled_baseline - scaled_bounds.origin.y - scaled_bounds.size.height;
        let target = fitted_icon_target(ink, scaled_bounds.size, cell_width, line_height);
        (
            origin + point(target.x - scaled_ink_left, target.y - scaled_ink_top),
            scaled_line,
            true,
        )
    }
}

/// 用该帧唯一网格将绘制范围夹在 inset、可见 cell 列和 Canvas 边界内，保持宽字与半列的原裁剪坐标。
///
/// @author kongweiguang
pub(crate) fn cell_clip(
    grid: &TerminalPaintGrid<'_>,
    row: u16,
    columns: Range<u16>,
) -> Option<Bounds<Pixels>> {
    let TerminalPaintGrid {
        canvas_bounds,
        metrics,
        cell_width,
        line_height,
        inset,
    } = *grid;
    if columns.end <= columns.start {
        return None;
    }
    let row_origin = metrics.cell_origin(canvas_bounds.origin, row, 0, cell_width);
    let left = metrics
        .cell_origin(canvas_bounds.origin, row, columns.start, cell_width)
        .x
        .max(canvas_bounds.origin.x + inset);
    let right = (metrics
        .cell_origin(canvas_bounds.origin, row, columns.end, cell_width)
        .x)
        .min(canvas_bounds.origin.x + canvas_bounds.size.width - inset);
    let top = row_origin.y.max(canvas_bounds.origin.y + inset);
    let bottom = (row_origin.y + line_height)
        .min(canvas_bounds.origin.y + canvas_bounds.size.height - inset);
    (right > left && bottom > top)
        .then(|| gpui_kit::bounds(point(left, top), size(right - left, bottom - top)))
}
