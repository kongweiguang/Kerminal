//! 行缓存回归覆盖：保留完整快照 DTO，同时验证干净 runs 真正跨 revision 复用。
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_domain::identity::SessionId;
use kerminal_domain::sessions::TerminalSize;
use kerminal_terminal::engine::{TerminalEngine, TerminalLimits};
use kerminal_terminal::snapshot::{
    RenderSnapshot, RenderSnapshotRequest, TerminalColor, TerminalPalette, TerminalPoint,
    TerminalRgb, TerminalSearchRequest, TerminalSelection, TerminalSelectionKind,
};

/// 创建小型真实 VT 网格，让缓存命中和各类失效行为保持可读且确定。
///
/// @author kongweiguang
fn engine(columns: u16, rows: u16) -> TerminalEngine {
    let size = TerminalSize::new(columns, rows, 0, 0).expect("positive terminal grid");
    TerminalEngine::new(SessionId::new(), size, TerminalLimits::default()).expect("bounded engine")
}

/// 读取每行已合并的 UTF-8 文本，避免测试依赖 UI 字体和渲染器。
///
/// @author kongweiguang
fn row_text(snapshot: &RenderSnapshot, row: usize) -> String {
    snapshot.rows[row]
        .runs
        .iter()
        .map(|run| run.text.as_ref())
        .collect::<Vec<_>>()
        .join("")
        .trim_end()
        .to_owned()
}

/// 验证一次只改一行时，干净行复用原 runs Arc，修改行重新解析并冻结 runs。
///
/// @author kongweiguang
#[test]
fn partial_damage_rebuilds_only_the_changed_row_runs() {
    let mut engine = engine(16, 3);
    engine.process_output(b"row0\r\nrow1\r\nrow2");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());

    engine.process_output(b"\x1b[2;1Hchanged");
    let after = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(before.revision),
    });

    assert_eq!(
        after.rows.len(),
        3,
        "snapshot keeps the complete viewport contract"
    );
    assert_eq!(row_text(&after, 1).trim_end(), "changed");
    assert!(Arc::ptr_eq(&before.rows[0].runs, &after.rows[0].runs));
    assert!(!Arc::ptr_eq(&before.rows[1].runs, &after.rows[1].runs));
    assert!(after.dirty_rows.contains(&1));
}

/// 验证 cursor-only 更新仍使用 Alacritty 的 damage 行刷新，同时快照光标与屏幕文本保持同步。
///
/// @author kongweiguang
#[test]
fn cursor_movement_refreshes_cursor_without_changing_screen_text() {
    let mut engine = engine(16, 2);
    engine.process_output(b"abcdef");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());

    engine.process_output(b"\x1b[1;5H");
    let after = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(before.revision),
    });

    assert_eq!(after.cursor.column, 4);
    assert!(after.cursor.visible);
    assert_eq!(
        after.cursor_cell.as_ref().map(|cell| cell.text.as_ref()),
        Some("e")
    );
    assert_eq!(row_text(&before, 0), row_text(&after, 0));
    assert!(after.dirty_rows.contains(&0));
}

/// 验证 selection/theme/search 元数据变更会照常出现在快照，但不重建独立的 cell runs。
///
/// @author kongweiguang
#[test]
fn selection_palette_and_search_keep_cached_cell_runs() {
    let mut engine = engine(16, 2);
    engine.process_output(b"searchable text");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());

    engine.set_selection(Some(TerminalSelection {
        start: TerminalPoint { line: 0, column: 0 },
        end: TerminalPoint { line: 0, column: 3 },
        kind: TerminalSelectionKind::Character,
    }));
    engine.set_palette(TerminalPalette::with_defaults(
        TerminalRgb::new(0x11, 0x22, 0x33),
        TerminalRgb::new(0x04, 0x05, 0x06),
        TerminalRgb::new(0x77, 0x88, 0x99),
    ));
    let search = engine.search(&TerminalSearchRequest {
        query: "searchable".to_owned(),
        case_sensitive: true,
        regex: false,
        backwards: false,
        max_matches: 4,
    });
    assert!(search.is_ok());

    let after = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(before.revision),
    });

    assert!(after.selection.is_some());
    assert_eq!(after.palette.foreground, TerminalRgb::new(0x11, 0x22, 0x33));
    assert!(after.dirty_rows.contains(&0));
    assert!(Arc::ptr_eq(&before.rows[0].runs, &after.rows[0].runs));
}

/// 重复应用相同主题色盘不推进 revision，也不伪造全屏 damage 或重建语义 cell runs。
///
/// @author kongweiguang
#[test]
fn identical_palette_does_not_advance_revision_or_damage_rows() {
    let mut engine = engine(16, 2);
    engine.process_output(b"stable palette");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());

    engine.set_palette(before.palette);
    let after = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(before.revision),
    });

    assert_eq!(after.revision, before.revision);
    assert_eq!(after.palette, before.palette);
    assert!(after.dirty_rows.is_empty());
    assert!(Arc::ptr_eq(&before.rows[0].runs, &after.rows[0].runs));
}

/// 真正改变主题色仍推进一次 revision 并标记全屏 damage，同时让语义色解析到新 RGB。
///
/// @author kongweiguang
#[test]
fn changed_palette_advances_revision_damages_all_rows_and_updates_resolved_color() {
    let mut engine = engine(16, 2);
    engine.process_output(b"\x1b[39mX");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());
    let palette = TerminalPalette::with_defaults(
        TerminalRgb::new(0x11, 0x22, 0x33),
        TerminalRgb::new(0x04, 0x05, 0x06),
        TerminalRgb::new(0x77, 0x88, 0x99),
    );

    engine.set_palette(palette);
    let after = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(before.revision),
    });

    assert_eq!(after.revision, before.revision.wrapping_add(1));
    assert_eq!(after.dirty_rows.as_ref(), &[0, 1]);
    assert_eq!(
        after.palette.resolve(TerminalColor::DefaultForeground),
        palette.foreground
    );
    assert!(Arc::ptr_eq(&before.rows[0].runs, &after.rows[0].runs));
}

/// 验证 OSC override/reset 与主题切换共享一份有效色盘，cell run 只保存稳定语义色。
///
/// @author kongweiguang
#[test]
fn osc_palette_and_theme_changes_keep_effective_colors_consistent() {
    let mut engine = engine(16, 2);
    let default = TerminalPalette::default();
    let base_color = TerminalRgb::new(0x10, 0x20, 0x30);
    let mut base_ansi = default.ansi;
    base_ansi[0] = base_color;
    let base = TerminalPalette::from_ansi(
        default.foreground,
        default.background,
        default.cursor,
        base_ansi,
    );
    engine.set_palette(base);
    engine.process_output(b"\x1b[30mX\r\ncursor");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());
    let original_style = before.rows[0]
        .runs
        .iter()
        .find(|run| run.text.contains('X'))
        .expect("indexed-color glyph exists before OSC override")
        .style
        .foreground;
    assert_eq!(original_style, TerminalColor::Ansi(0));
    assert_eq!(before.palette.resolve(original_style), base_color);

    let override_color = TerminalRgb::new(0x12, 0x34, 0x56);
    engine.process_output(b"\x1b]4;0;rgb:12/34/56\x07");
    let overridden = engine.render_snapshot(RenderSnapshotRequest::default());
    let run = overridden.rows[0]
        .runs
        .iter()
        .find(|run| run.text.contains('X'))
        .expect("ANSI-color glyph remains in grid");

    assert_eq!(
        overridden.palette.resolve(run.style.foreground),
        override_color
    );
    assert_eq!(run.style.foreground, original_style);

    let theme_color = TerminalRgb::new(0x70, 0x80, 0x90);
    let mut theme_ansi = base.ansi;
    theme_ansi[0] = theme_color;
    let theme =
        TerminalPalette::from_ansi(base.foreground, base.background, base.cursor, theme_ansi);
    engine.set_palette(theme);
    let themed = engine.render_snapshot(RenderSnapshotRequest::default());
    let themed_run = themed.rows[0]
        .runs
        .iter()
        .find(|run| run.text.contains('X'))
        .expect("ANSI-color glyph remains after theme change");
    assert_eq!(
        themed.palette.resolve(themed_run.style.foreground),
        override_color
    );
    assert!(Arc::ptr_eq(&overridden.rows[0].runs, &themed.rows[0].runs));

    engine.process_output(b"\x1b]104;0\x07");
    let reset = engine.render_snapshot(RenderSnapshotRequest::default());
    let reset_run = reset.rows[0]
        .runs
        .iter()
        .find(|run| run.text.contains('X'))
        .expect("ANSI-color glyph remains after reset");
    assert_eq!(
        reset.palette.resolve(reset_run.style.foreground),
        theme_color
    );
    assert_eq!(reset_run.style.foreground, original_style);
}

/// 验证滚动、resize 与备用屏切换不会把另一 viewport 或 screen 的缓存内容重放出来。
///
/// @author kongweiguang
#[test]
fn scroll_resize_and_alternate_screen_invalidate_viewport_cache() {
    let mut engine = engine(12, 2);
    engine.process_output(b"first\r\nsecond\r\nthird");
    let bottom = engine.render_snapshot(RenderSnapshotRequest::default());
    assert!(row_text(&bottom, 1).contains("third"));

    engine.scroll(1);
    let scrolled = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(bottom.revision),
    });
    assert_eq!(scrolled.scrollback_offset, 1);
    assert!(scrolled.history_size >= scrolled.scrollback_offset);
    assert!(
        scrolled
            .rows
            .iter()
            .any(|row| row_text(&scrolled, usize::from(row.viewport_row)).contains("first"))
    );

    let resized = TerminalSize::new(20, 3, 0, 0).expect("valid resized grid");
    assert!(engine.resize(resized).is_ok());
    let resized_snapshot = engine.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(resized_snapshot.size, resized);
    assert_eq!(resized_snapshot.rows.len(), 3);

    engine.process_output(b"\x1b[?1049hALT");
    let alternate = engine.render_snapshot(RenderSnapshotRequest::default());
    assert!(alternate.modes.alternate_screen);
    assert!(
        alternate
            .rows
            .iter()
            .any(|row| row_text(&alternate, usize::from(row.viewport_row)).contains("ALT"))
    );
    assert!(
        !alternate
            .rows
            .iter()
            .any(|row| row_text(&alternate, usize::from(row.viewport_row)).contains("first"))
    );

    engine.process_output(b"\x1b[?1049l");
    let main = engine.render_snapshot(RenderSnapshotRequest::default());
    assert!(!main.modes.alternate_screen);
    assert!(
        main.rows
            .iter()
            .any(|row| row_text(&main, usize::from(row.viewport_row)).contains("third"))
    );
}

/// 已离开底部的视口在持续输出时保持同一阅读锚点，快照刷新只读引擎当前 offset。
///
/// @author kongweiguang
#[test]
fn scrolled_snapshot_stays_anchored_while_output_continues() {
    let mut engine = engine(16, 2);
    engine.process_output(b"line-0\r\nline-1\r\nline-2\r\nline-3");

    engine.scroll(1);
    let paused = engine.render_snapshot(RenderSnapshotRequest::default());
    let paused_rows = paused
        .rows
        .iter()
        .map(|row| row_text(&paused, usize::from(row.viewport_row)))
        .collect::<Vec<_>>();
    assert_eq!(paused.scrollback_offset, 1);

    engine.process_output(b"\r\nline-4");
    let after_output = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(paused.revision),
    });

    assert!(after_output.scrollback_offset > paused.scrollback_offset);
    assert_eq!(
        after_output
            .rows
            .iter()
            .map(|row| row_text(&after_output, usize::from(row.viewport_row)))
            .collect::<Vec<_>>(),
        paused_rows,
        "Alacritty's increased offset must keep the previously visible lines anchored"
    );
}

/// 验证 damage 后宽字符、组合字符和 OSC 8 超链接都从当前 cell 重建，而不是命中旧 runs。
///
/// @author kongweiguang
#[test]
fn damaged_wide_combining_and_hyperlink_cells_are_rebuilt() {
    let mut engine = engine(16, 2);
    engine.process_output(b"\x1b]8;;https://old.example\x1b\\");
    engine.process_output("界e\u{301}".as_bytes());
    engine.process_output(b"\x1b]8;;\x1b\\");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(row_text(&before, 0), "界e\u{301}");

    engine.process_output(b"\r\x1b]8;;https://new.example\x1b\\");
    engine.process_output("猫o\u{301}".as_bytes());
    engine.process_output(b"\x1b]8;;\x1b\\");
    let after = engine.render_snapshot(RenderSnapshotRequest::default());

    assert_eq!(row_text(&after, 0), "猫o\u{301}");
    let run = after.rows[0]
        .runs
        .iter()
        .find(|run| !run.text.is_empty())
        .expect("updated linked glyph run");
    assert_eq!(run.cell_spans[0].column_range, 0..2);
    assert_eq!(run.cell_spans[1].column_range, 2..3);
    assert_eq!(
        run.hyperlink.as_ref().map(|link| link.uri.as_ref()),
        Some("https://new.example")
    );
    assert!(!Arc::ptr_eq(&before.rows[0].runs, &after.rows[0].runs));
}

/// 验证稳态 0 脏行快照直接复用冻结的 rows/prompt_markers/dirty_rows Arc，且 `render_snapshot_if_changed` 短路返回 None。
///
/// @author kongweiguang
#[test]
fn steady_state_snapshot_reuses_frozen_arcs_and_short_circuits() {
    let mut engine = engine(20, 4);
    engine.process_output(b"\x1b]133;A\x07hello\r\nworld");
    let first = engine.render_snapshot(RenderSnapshotRequest::default());
    let second = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(first.revision),
    });
    let third = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(first.revision),
    });

    assert!(Arc::ptr_eq(&first.rows, &second.rows));
    assert!(Arc::ptr_eq(&second.rows, &third.rows));
    assert!(Arc::ptr_eq(&first.prompt_markers, &second.prompt_markers));
    assert!(Arc::ptr_eq(&second.dirty_rows, &third.dirty_rows));
    assert!(second.dirty_rows.is_empty());
    assert!(engine.render_snapshot_if_changed(first.revision).is_none());

    engine.process_output(b"!");
    let updated = engine
        .render_snapshot_if_changed(first.revision)
        .expect("changed revision produces snapshot");
    assert!(updated.revision > first.revision);
    assert!(!Arc::ptr_eq(&third.rows, &updated.rows));
    assert!(Arc::ptr_eq(&third.rows[0].runs, &updated.rows[0].runs));
    assert!(!Arc::ptr_eq(&third.rows[1].runs, &updated.rows[1].runs));
}

/// 验证空输出不推进 revision 也不作废稳态缓存；畸形 DCS 遇到 CAN/SUB 后恢复协议追踪。
///
/// @author kongweiguang
#[test]
fn empty_output_is_noop_and_malformed_dcs_recovers_on_cancel() {
    let mut engine = engine(20, 3);
    engine.process_output(b"hello");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());
    let _ = engine.process_output(&[]);
    assert_eq!(engine.revision(), before.revision);
    assert!(engine.render_snapshot_if_changed(before.revision).is_none());

    // 未闭合 DCS 含 CAN (0x18) 终止后，后续备用屏切换必须被 CursorStyleTracker 正确追踪。
    let initial_epoch = engine.input_modes().screen_epoch;
    engine.process_output(b"\x1bPqbroken-dcs\x18\x1b[?1049h");
    assert!(engine.input_modes().alternate_screen);
    assert_ne!(engine.input_modes().screen_epoch, initial_epoch);
}

/// 验证 O(1) cursor_cell 下标读取能正确回退宽字符尾部 spacer 到左侧基字形。
///
/// @author kongweiguang
#[test]
fn direct_cursor_cell_handles_wide_char_and_spacer() {
    let mut engine = engine(12, 2);
    engine.process_output("界x".as_bytes());
    // 移动光标到宽字符“界”的第 2 列（WIDE_CHAR_SPACER，1-based 列 2）。
    engine.process_output(b"\x1b[1;2H");
    let snapshot = engine.render_snapshot(RenderSnapshotRequest::default());
    let cursor_cell = snapshot.cursor_cell.expect("visible cursor cell");
    assert_eq!(cursor_cell.text.as_ref(), "界");
    assert_eq!(cursor_cell.columns, 2);
    assert_eq!(cursor_cell.start_column, 0);
}

/// 验证二分 span 表在含宽字符的行上仍能返回准确的 QuickSelect 单元格范围。
///
/// @author kongweiguang
#[test]
fn quick_select_maps_wide_prefix_coordinates_accurately() {
    let mut engine = engine(40, 2);
    engine.process_output("中文 https://example.com/ok".as_bytes());
    let snapshot = engine.render_snapshot(RenderSnapshotRequest::default());
    let hits = kerminal_terminal::quick_select::find_quick_select(&snapshot)
        .expect("quick select succeeds");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].text, "https://example.com/ok");
    // “中文 ” = 2*2 + 1 = 5 列。
    assert_eq!(hits[0].range.start.column, 5);
    assert_eq!(
        hits[0].range.end.column,
        5 + "https://example.com/ok".len() as u16
    );
}

/// 验证拖选手势进入 tombstone 清除选区时会推进 revision 并使 `render_snapshot_if_changed` 返回新快照。
///
/// @author kongweiguang
#[test]
fn selection_tombstone_advances_revision_and_invalidates_snapshot_cache() {
    let mut engine = engine(16, 3);
    engine.process_output(b"alpha beta");
    let gesture_id = 77;
    assert!(engine.update_selection_gesture(
        gesture_id,
        TerminalSelection {
            start: TerminalPoint { line: 0, column: 0 },
            end: TerminalPoint { line: 0, column: 4 },
            kind: TerminalSelectionKind::Character,
        },
    ));
    let before = engine.render_snapshot(RenderSnapshotRequest::default());
    assert!(before.selection.is_some());
    assert!(engine.render_snapshot_if_changed(before.revision).is_none());

    // clear_history 会递增 grid_epoch，使后续同 gesture_id 进入 anchor_epoch_stale tombstone 路径；
    // 先重新制造一次未清除的选区以验证 tombstone 自身会推进 revision 并刷新缓存。
    engine.clear_history();
    let after_clear = engine.render_snapshot(RenderSnapshotRequest::default());
    assert!(after_clear.selection.is_none());

    let next_gesture = 78;
    assert!(engine.update_selection_gesture(
        next_gesture,
        TerminalSelection {
            start: TerminalPoint { line: 0, column: 0 },
            end: TerminalPoint { line: 0, column: 3 },
            kind: TerminalSelectionKind::Character,
        },
    ));
    let selected = engine.render_snapshot(RenderSnapshotRequest::default());
    assert!(selected.selection.is_some());
    // 模拟历史裁剪后选区失效但旧手势继续推进：engine 必须清选区并推进 revision。
    engine.set_scrollback_limit(0);
    engine.process_output(b"line1\r\nline2\r\nline3\r\nline4\r\nline5");
    let after_scroll = engine.render_snapshot(RenderSnapshotRequest::default());
    let _ = engine.update_selection_gesture(
        next_gesture,
        TerminalSelection {
            start: TerminalPoint { line: 0, column: 0 },
            end: TerminalPoint { line: 0, column: 3 },
            kind: TerminalSelectionKind::Character,
        },
    );
    let updated = engine
        .render_snapshot_if_changed(after_scroll.revision)
        .expect("tombstone must advance revision and invalidate cache");
    assert!(updated.revision > after_scroll.revision);
    assert!(updated.selection.is_none());
}

/// 验证零历史边界上的显式 `scroll(1)` 仍推进 revision（回执契约），同时复用行缓存避免全屏重建。
///
/// @author kongweiguang
#[test]
fn scroll_at_boundary_advances_revision_while_reusing_cached_rows() {
    let mut engine = engine(16, 3);
    engine.process_output(b"empty-history");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(before.scrollback_offset, 0);

    engine.scroll(1);
    let after = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(before.revision),
    });

    assert!(after.revision > before.revision);
    assert_eq!(after.scrollback_offset, 0);
    assert!(after.dirty_rows.is_empty());
    assert!(Arc::ptr_eq(&before.rows, &after.rows));
}
