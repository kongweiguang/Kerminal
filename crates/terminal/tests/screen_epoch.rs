//! 验证备用屏协议语义、DECRQM 回报、重复/混合切换与屏幕复位的统一代次行为。
//!
//! @author kongweiguang

use kerminal_domain::identity::SessionId;
use kerminal_domain::sessions::TerminalSize;
use kerminal_terminal::engine::{TerminalEngine, TerminalLimits, TerminalResizePolicy};
use kerminal_terminal::snapshot::{RenderSnapshotRequest, TerminalRow};

/// 创建可观察网格与屏幕代次的最小终端。
fn engine() -> TerminalEngine {
    TerminalEngine::new(
        SessionId::new(),
        TerminalSize::new(24, 5, 0, 0).expect("positive terminal size"),
        TerminalLimits::default(),
    )
    .expect("bounded terminal engine")
}

/// 读取 ASCII 测试单元格，验证主屏、备用屏与保存光标写回的真实列位置。
fn ascii_cell(row: &TerminalRow, column: u16) -> Option<char> {
    row.runs.iter().find_map(|run| {
        if column < run.start_column || column >= run.end_column {
            return None;
        }
        run.text.chars().nth(usize::from(column - run.start_column))
    })
}

/// 触发一次 DECRQM 私有模式查询，返回解析器写给 PTY 的原始回报。
fn decrqm(terminal: &mut TerminalEngine, mode: u16) -> String {
    let query = format!("\x1b[?{mode}$p");
    let output = terminal.process_output(query.as_bytes());
    String::from_utf8(output.pty_writes.concat()).expect("DECRQM reply is ASCII")
}

/// 47/1047 与引擎原生能力保持一致：忽略模式、不换屏、不动保存光标且 DECRQM 回报不支持。
///
/// @author kongweiguang
#[test]
fn unsupported_47_and_1047_do_not_fake_switch_or_corrupt_saved_cursor() {
    for mode in [47u16, 1047] {
        let mut terminal = engine();
        terminal.process_output(b"main-line");
        terminal.process_output(b"\x1b[2;6H\x1b7");
        let before = terminal.render_snapshot(RenderSnapshotRequest::default());
        assert!(
            !before.modes.alternate_screen,
            "mode {mode} starts on primary"
        );
        let initial_epoch = before.modes.screen_epoch;
        let initial_grid_epoch = before.grid_epoch;
        assert_eq!(decrqm(&mut terminal, mode), format!("\x1b[?{mode};0$y"));

        terminal.process_output(format!("\x1b[?{mode}h").as_bytes());
        let entered = terminal.render_snapshot(RenderSnapshotRequest::default());
        assert!(
            !entered.modes.alternate_screen,
            "mode {mode} is not a supported alternate-screen switch"
        );
        assert_eq!(entered.modes.screen_epoch, initial_epoch);
        assert_eq!(entered.grid_epoch, initial_grid_epoch);
        assert_eq!(ascii_cell(&entered.rows[0], 0), Some('m'));
        assert_eq!(ascii_cell(&entered.rows[0], 8), Some('e'));

        // 重复进入与退出都必须幂等，DECRQM 始终回报 NotSupported(0)。
        terminal.process_output(format!("\x1b[?{mode}h\x1b[?{mode}l").as_bytes());
        assert_eq!(decrqm(&mut terminal, mode), format!("\x1b[?{mode};0$y"));
        let repeated = terminal.render_snapshot(RenderSnapshotRequest::default());
        assert!(!repeated.modes.alternate_screen);
        assert_eq!(repeated.modes.screen_epoch, initial_epoch);
        assert_eq!(repeated.grid_epoch, initial_grid_epoch);

        // 忽略的 47/1047 不得覆盖 DECSC 保存位置：恢复后写入应落在原保存的 (row1, col5)。
        terminal.process_output(b"\x1b8X");
        let restored = terminal.render_snapshot(RenderSnapshotRequest::default());
        assert_eq!(ascii_cell(&restored.rows[1], 5), Some('X'));
        assert_eq!(restored.modes.screen_epoch, initial_epoch);
        assert_eq!(restored.grid_epoch, initial_grid_epoch);
    }
}

/// 1049 真实切换备用屏，保留主屏内容与光标位置，重复进入不破坏备用屏内容。
///
/// @author kongweiguang
#[test]
fn supported_1049_switches_screen_preserves_contents_and_reports_state() {
    let mut terminal = engine();
    terminal.process_output(b"main-line");
    terminal.process_output(b"\x1b[2;4H");
    let initial = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(decrqm(&mut terminal, 1049), "\x1b[?1049;2$y");
    assert_eq!(decrqm(&mut terminal, 47), "\x1b[?47;0$y");
    assert_eq!(decrqm(&mut terminal, 1047), "\x1b[?1047;0$y");

    terminal.process_output(b"\x1b[?1049h");
    let entered = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(entered.modes.alternate_screen);
    assert_eq!(
        entered.modes.screen_epoch,
        initial.modes.screen_epoch.wrapping_add(1)
    );
    assert!(entered.grid_epoch > initial.grid_epoch);
    assert_eq!(decrqm(&mut terminal, 1049), "\x1b[?1049;1$y");

    terminal.process_output(b"\x1b[Halt-line");
    let mut alt = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(ascii_cell(&alt.rows[0], 0), Some('a'));
    assert_eq!(decrqm(&mut terminal, 47), "\x1b[?47;0$y");
    assert_eq!(decrqm(&mut terminal, 1047), "\x1b[?1047;0$y");

    // 重复进入已激活的备用屏不换屏、不清空备用屏内容，也不推进任何代次。
    terminal.process_output(b"\x1b[?1049h");
    let repeated = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(repeated.modes.screen_epoch, entered.modes.screen_epoch);
    assert_eq!(repeated.grid_epoch, entered.grid_epoch);
    assert_eq!(ascii_cell(&repeated.rows[0], 0), Some('a'));

    // 47/1047 的退出指令在备用屏中同样被忽略，不能把 1049 会话切回主屏。
    terminal.process_output(b"\x1b[?47l\x1b[?1047l");
    alt = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(alt.modes.alternate_screen);
    assert_eq!(alt.modes.screen_epoch, entered.modes.screen_epoch);
    assert_eq!(ascii_cell(&alt.rows[0], 0), Some('a'));

    terminal.process_output(b"\x1b[?1049l");
    let exited = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(!exited.modes.alternate_screen);
    assert_eq!(
        exited.modes.screen_epoch,
        entered.modes.screen_epoch.wrapping_add(1)
    );
    assert!(exited.grid_epoch > entered.grid_epoch);
    assert_eq!(decrqm(&mut terminal, 1049), "\x1b[?1049;2$y");
    assert_eq!(ascii_cell(&exited.rows[0], 0), Some('m'));
    assert_eq!(ascii_cell(&exited.rows[0], 8), Some('e'));
    // 主屏光标在进入前位于 (row1, col3)，退出后必须恢复原位。
    assert_eq!((exited.cursor.row, exited.cursor.column), (1, 3));

    // 重复退出主屏不推进代次，也不影响主屏内容。
    terminal.process_output(b"\x1b[?1049l");
    let repeated_exit = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(repeated_exit.modes.screen_epoch, exited.modes.screen_epoch);
    assert_eq!(repeated_exit.grid_epoch, exited.grid_epoch);
    assert_eq!(ascii_cell(&repeated_exit.rows[0], 0), Some('m'));
}

/// 同一 CSI 中混合 47/1047/1049 或多个 1049 参数时，代次只按真实 1049 切换次数推进。
///
/// @author kongweiguang
#[test]
fn mixed_and_repeated_sequential_switches_advance_only_on_real_1049_transitions() {
    let mut terminal = engine();
    let initial = terminal.render_snapshot(RenderSnapshotRequest::default());

    terminal.process_output(b"\x1b[?47;1049h");
    let entered = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(entered.modes.alternate_screen);
    assert_eq!(
        entered.modes.screen_epoch,
        initial.modes.screen_epoch.wrapping_add(1)
    );

    // 同块退出再进入：真实切换两次，代次必须递增两次，即使最终模式与进入时相同。
    terminal.process_output(b"\x1b[?1049l\x1b[?1049h");
    let reentered = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(reentered.modes.alternate_screen);
    assert_eq!(
        reentered.modes.screen_epoch,
        entered.modes.screen_epoch.wrapping_add(2)
    );

    // 混合仅含 47/1047 的退出参数不会改变真实 1049 状态。
    terminal.process_output(b"\x1b[?47;1047l");
    let ignored_exit = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(ignored_exit.modes.alternate_screen);
    assert_eq!(
        ignored_exit.modes.screen_epoch,
        reentered.modes.screen_epoch
    );

    terminal.process_output(b"\x1b[?1047;1049l");
    let exited = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(!exited.modes.alternate_screen);
    assert_eq!(
        exited.modes.screen_epoch,
        reentered.modes.screen_epoch.wrapping_add(1)
    );
}

/// RIS 清零两张网格与保存光标并推进代次；DECSTR 不改变屏幕身份或内容。
///
/// @author kongweiguang
#[test]
fn ris_resets_both_screens_while_decstr_keeps_screen_state() {
    let mut terminal = engine();
    terminal.process_output(b"main-line\x1b7");
    terminal.process_output(b"\x1b[?1049h\x1b[Halt-line");
    let entered = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(entered.modes.alternate_screen);
    assert_eq!(decrqm(&mut terminal, 1049), "\x1b[?1049;1$y");

    // DECSTR（CSI ! p）不切换网格也不清空备用屏，屏幕代次与内容保持稳定。
    terminal.process_output(b"\x1b[!p");
    let after_decstr = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(after_decstr.modes.alternate_screen);
    assert_eq!(after_decstr.modes.screen_epoch, entered.modes.screen_epoch);
    assert_eq!(after_decstr.grid_epoch, entered.grid_epoch);
    assert_eq!(ascii_cell(&after_decstr.rows[0], 0), Some('a'));

    terminal.process_output(b"\x1bc");
    let after_ris = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(!after_ris.modes.alternate_screen);
    assert_eq!(
        after_ris.modes.screen_epoch,
        entered.modes.screen_epoch.wrapping_add(1)
    );
    assert!(after_ris.grid_epoch > entered.grid_epoch);
    assert_eq!(decrqm(&mut terminal, 1049), "\x1b[?1049;2$y");
    assert_eq!(decrqm(&mut terminal, 47), "\x1b[?47;0$y");
    assert_eq!(decrqm(&mut terminal, 1047), "\x1b[?1047;0$y");
    assert!(
        after_ris
            .rows
            .iter()
            .all(|row| row.runs.iter().all(|run| run.text.trim().is_empty()))
    );

    // 主屏上的 RIS 仍是真实全量复位，必须继续推进屏幕与网格代次；保存光标也被清除。
    terminal.process_output(b"\x1bc");
    let repeated_ris = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(
        repeated_ris.modes.screen_epoch,
        after_ris.modes.screen_epoch.wrapping_add(1)
    );
    assert!(repeated_ris.grid_epoch > after_ris.grid_epoch);
    terminal.process_output(b"\x1b8Q");
    let written = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(ascii_cell(&written.rows[0], 0), Some('Q'));
}

/// ConPTY 窄能力协商只认引擎真实支持的 1049；47/1047 不得进入或撤销备用屏恢复资格。
///
/// @author kongweiguang
#[test]
fn unsupported_47_and_1047_do_not_touch_conpty_alternate_screen_capability() {
    let make_conpty = || {
        TerminalEngine::new_with_resize_policy(
            SessionId::new(),
            TerminalSize::new(24, 5, 0, 0).expect("positive terminal size"),
            TerminalLimits::default(),
            TerminalResizePolicy::ConPty,
        )
        .expect("bounded conpty engine")
    };
    let signals = b"\x1b[?2004h\x1b[>7u\x1b[?u\x1b]4;0;?\x07";

    let mut unsupported = make_conpty();
    unsupported.process_output(b"\x1b[?47h\x1b[?1047h");
    unsupported.process_output(signals);
    let modes = unsupported.input_modes();
    assert!(!modes.alternate_screen);
    assert!(!modes.conpty_mouse_recovery);

    let mut supported = make_conpty();
    supported.process_output(b"\x1b[?1049h");
    supported.process_output(signals);
    assert!(supported.input_modes().conpty_mouse_recovery);
    // 47/1047 的退出序列不得到达真实 1049 会话或清掉已协商恢复资格。
    supported.process_output(b"\x1b[?47l\x1b[?1047l");
    assert!(supported.input_modes().alternate_screen);
    assert!(supported.input_modes().conpty_mouse_recovery);
}

/// 同代重连重建引擎必须延续并推进屏幕代次，不能把旧水位误当成新代。
///
/// @author kongweiguang
#[test]
fn reconnect_reset_keeps_screen_epoch_monotonic() {
    let mut terminal = engine();
    terminal.process_output(b"\x1b[?1049h");
    let before = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(before.modes.alternate_screen);

    terminal.reset_for_reconnect().expect("reset engine");
    let after = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(!after.modes.alternate_screen);
    assert_eq!(
        after.modes.screen_epoch,
        before.modes.screen_epoch.wrapping_add(1)
    );
    assert_eq!(after.grid_epoch, before.grid_epoch.wrapping_add(1));
}
