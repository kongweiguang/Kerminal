//! 终端入口的超长 OSC 隔离、恢复与宿主事件顺序回归。
//!
//! @author kongweiguang

use kerminal_domain::{identity::SessionId, sessions::TerminalSize};
use kerminal_terminal::{
    TerminalEngine, TerminalHostEvent, TerminalLimits, snapshot::PlainTextSnapshotRequest,
};

/// 使用真实 Alacritty Processor，覆盖接入层而不只测试过滤器本身。
///
/// @author kongweiguang
fn engine() -> TerminalEngine {
    TerminalEngine::new(
        SessionId::new(),
        TerminalSize::new(80, 3, 0, 0).expect("valid dimensions"),
        TerminalLimits::default(),
    )
    .expect("bounded engine")
}

/// 超长通知、剪贴板和未知 OSC 在 BEL/ST 之前均不得触发宿主动作或泄漏正文。
///
/// @author kongweiguang
#[test]
fn oversized_osc_is_discarded_and_next_events_are_preserved() {
    for prefix in [
        b"9;".as_slice(),
        b"777;notify;title;",
        b"52;c;",
        b"0;",
        b"999;",
    ] {
        for terminator in [b"\x07".as_slice(), b"\x1b\\"] {
            let mut terminal = engine();
            let initial = terminal.process_output(&[b"before\x1b]".as_slice(), prefix].concat());
            assert!(initial.host_events.is_empty());
            for _ in 0..64 {
                let output = terminal.process_output(&[b'A'; 4096]);
                assert!(output.host_events.is_empty());
                assert!(output.title_changed.is_none());
                assert_eq!(output.bell_count, 0);
            }
            for byte in terminator {
                let output = terminal.process_output(&[*byte]);
                assert!(output.host_events.is_empty());
                assert_eq!(output.bell_count, 0);
            }
            let output = terminal.process_output(b"after\x1b]52;c;aGk=\x07\x1b]9;ok\x07");
            assert!(matches!(&output.host_events[..], [
                TerminalHostEvent::ClipboardStore { text, .. },
                TerminalHostEvent::DesktopNotification { title: None, body }
            ] if text == "hi" && body == "ok"));
            let plain = terminal.plaintext_snapshot(PlainTextSnapshotRequest {
                include_scrollback: true,
                max_lines: 3,
                max_bytes: Some(256),
            });
            assert!(plain.text.contains("beforeafter"), "{}", plain.text);
        }
    }
}

/// 重连必须丢弃前一代尚未结束的超长 OSC，避免屏蔽新会话的普通输出。
///
/// @author kongweiguang
#[test]
fn reconnect_clears_osc_filter_state() {
    let mut terminal = engine();
    terminal.process_output(b"\x1b]52;c;");
    terminal.process_output(&vec![b'A'; 20_000]);
    terminal.reset_for_reconnect().expect("same-size reconnect");
    let output = terminal.process_output(b"new\x1b]9;ready\x07");
    assert!(
        matches!(&output.host_events[..], [TerminalHostEvent::DesktopNotification { body, .. }] if body == "ready")
    );
    let plain = terminal.plaintext_snapshot(PlainTextSnapshotRequest {
        include_scrollback: false,
        max_lines: 3,
        max_bytes: Some(64),
    });
    assert!(plain.text.contains("new"));
}
