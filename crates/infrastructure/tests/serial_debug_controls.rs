//! Serial port debugging involves pure encoding/decoding functions, as well as tests for contracts without the need for hardware actors.
//!
//! @author kongweiguang

use std::{
    pin::Pin,
    sync::{Arc, Mutex, mpsc as std_mpsc},
    task::{Context, Poll},
    time::Duration,
};

use kerminal_application::{
    AppError, AppResult,
    sessions::{SessionOpenCleanupOwner, SessionTransport},
};
use kerminal_domain::sessions::{SerialDisplayOptions, SerialLineControl, SerialLineEnding};
use kerminal_infrastructure::connections::serial::{
    apply_line_ending, format_hex_dump, parse_hex_payload, prepend_line_timestamps,
};
use tokio::io::{self, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

// The same source code is used for both testing and production purposes. This allows for the adaptation of private devices to inject short codes and block certain actions, while keeping the simulated devices hidden from production APIs.
#[allow(dead_code)]
#[path = "../src/connections/serial.rs"]
mod serial_source;

#[path = "support/serial_session_binding.rs"]
mod serial_session_binding;

/// It accepts both continuous and separated formats. Any illegal characters or half-bytes will result in incomplete outputs.
#[test]
fn parses_complete_hex_bytes_and_rejects_bad_tokens() {
    assert_eq!(
        parse_hex_payload("48 65 6C 6c 6F").expect("valid"),
        b"Hello"
    );
    assert_eq!(
        parse_hex_payload("0x48,0X65\n6c6f").expect("valid"),
        b"Helo"
    );
    assert_eq!(parse_hex_payload(" \t,\r\n").expect("empty"), b"");
    for invalid in ["1", "123", "0x", "0x1", "0xZZ", "48;65", "0x480x65", "é"] {
        assert!(
            matches!(parse_hex_payload(invalid), Err(AppError::Invalid { .. })),
            "{invalid}"
        );
    }
}

/// Verified that the data is in 16-byte chunks, with columns aligned properly, within printable range, and with proper line terminators at the end of each line.
#[test]
fn formats_aligned_hex_and_printable_ascii_with_per_line_timestamp() {
    let bytes = b"Hello\x00\x7f0123456789";
    let dump = String::from_utf8(format_hex_dump(bytes, Some("12:34:56.789"))).expect("ASCII dump");
    let lines: Vec<_> = dump.split("\r\n").collect();
    assert_eq!(lines.len(), 3);
    assert!(lines[0].starts_with("[12:34:56.789] 48 65 6C 6C 6F 00 7F 30  31"));
    assert!(lines[0].ends_with("|Hello..012345678|"));
    assert!(lines[1].starts_with("[12:34:56.789] 39 "));
    assert!(lines[1].ends_with("|9|"));
    assert_eq!(lines[0].find('|'), lines[1].find('|'));
    assert!(format_hex_dump(b"", Some("12:34:56.789")).is_empty());
}

/// Combine CR, LF, and CRLF into a single target newline character. Do not change any other binary bytes.
#[test]
fn converts_all_line_endings_without_double_conversion() {
    let input = b"a\r\nb\rc\nd\x00";
    assert_eq!(
        apply_line_ending(input, SerialLineEnding::Lf),
        b"a\nb\nc\nd\x00"
    );
    assert_eq!(
        apply_line_ending(input, SerialLineEnding::Cr),
        b"a\rb\rc\rd\x00"
    );
    assert_eq!(
        apply_line_ending(input, SerialLineEnding::CrLf),
        b"a\r\nb\r\nc\r\nd\x00"
    );
}

/// CRLF maintains the correct line start status across slices and empty lines. Timestamps are not written into empty lines in advance.
#[test]
fn timestamps_follow_line_state_across_fragments() {
    let mut start = true;
    assert_eq!(
        prepend_line_timestamps(b"", &mut start, "01:02:03.004"),
        b""
    );
    assert_eq!(
        prepend_line_timestamps(b"a\r", &mut start, "01:02:03.004"),
        b"[01:02:03.004] a\r"
    );
    assert!(!start);
    assert_eq!(
        prepend_line_timestamps(b"\nb\n\n", &mut start, "05:06:07.008"),
        b"\n[05:06:07.008] b\n[05:06:07.008] \n"
    );
    assert!(start);
    assert_eq!(
        prepend_line_timestamps(b"z", &mut start, "09:10:11.012"),
        b"[09:10:11.012] z"
    );
    assert!(!start);
}

/// Simulates the state of observable routes. In case of failure, it does not attempt to continue driving the route after it has been applied.
#[derive(Default)]
struct MockSignals {
    dtr: Option<bool>,
    rts: Option<bool>,
    fail_rts: bool,
    panic_on_dtr: bool,
    block_writes: bool,
    release_writes_on_dtr: bool,
    write_waker: Option<std::task::Waker>,
    allow_read_half_close: bool,
    read_eof_observed: bool,
    fail_after_bytes: Option<usize>,
    written_bytes: usize,
}

/// Use duplex simulation devices; short codes and blocking line calls allow verification without the need for a real serial port.
struct MockSerial {
    stream: io::DuplexStream,
    signals: Arc<Mutex<MockSignals>>,
    gate: Option<std_mpsc::Receiver<()>>,
    started: Option<tokio::sync::oneshot::Sender<()>>,
}

impl AsyncRead for MockSerial {
    /// Forward the actual Tokyo-ready behavior, ensuring that tests can cover the asynchronous reading paths of the actors.
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.stream).poll_read(cx, buf);
        if matches!(result, Poll::Ready(Ok(()))) && buf.filled().len() == before {
            self.signals.lock().expect("signals lock").read_eof_observed = true;
        }
        result
    }
}

impl AsyncWrite for MockSerial {
    /// Each time, only two bytes can be written at a time. It is necessary to wait for all the short writes to complete before proceeding to the next one.
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        {
            let mut signals = self.signals.lock().expect("signals lock");
            if signals.block_writes {
                signals.write_waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            if signals
                .fail_after_bytes
                .is_some_and(|limit| signals.written_bytes >= limit)
            {
                return Poll::Ready(Err(io::Error::other("simulated serial write failure")));
            }
        }
        let result = Pin::new(&mut self.stream).poll_write(cx, &bytes[..bytes.len().min(2)]);
        if let Poll::Ready(Ok(count)) = result {
            self.signals.lock().expect("signals lock").written_bytes += count;
        }
        result
    }

    /// Adopt the “flush” semantics used in duplex architecture, to avoid creating additional buffering at the end-of-stream level.
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    /// Following the closed semantics of duplex, it allows the other party to observe the release of resources.
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl serial_source::SerialDevice for MockSerial {
    /// Simulate a system call that cannot be canceled at the optional latch position, to verify that the deadline will not be falsely reported as having been reclaimed.
    fn write_dtr(&mut self, level: bool) -> AppResult<()> {
        let should_panic = self.signals.lock().expect("signals lock").panic_on_dtr;
        assert!(!should_panic, "simulated serial control panic");
        if let Some(started) = self.started.take() {
            let _ = started.send(());
        }
        if let Some(gate) = self.gate.take() {
            gate.recv()
                .map_err(|error| AppError::infrastructure_with_source("测试门闩关闭", error))?;
        }
        let waker = {
            let mut signals = self.signals.lock().expect("signals lock");
            signals.dtr = Some(level);
            if signals.release_writes_on_dtr {
                signals.block_writes = false;
                signals.write_waker.take()
            } else {
                None
            }
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(())
    }

    /// The simulation of the second control path failed. This confirms that the status of the first control path can still be verified.
    fn write_rts(&mut self, level: bool) -> AppResult<()> {
        let mut signals = self.signals.lock().expect("signals lock");
        if signals.fail_rts {
            return Err(AppError::infrastructure("模拟 RTS 失败"));
        }
        signals.rts = Some(level);
        Ok(())
    }

    /// The semi-closed state can be switched between, simulating both the situation where the native serial port is disconnected, and the situation where a general-purpose bidirectional stream is used.
    fn read_eof_is_disconnect(&self) -> bool {
        !self
            .signals
            .lock()
            .expect("signals lock")
            .allow_read_half_close
    }
}

/// Create real actors and registers on the isolated memory stream, without accessing the local serial port.
fn mock_session(
    gate: Option<std_mpsc::Receiver<()>>,
    started: Option<tokio::sync::oneshot::Sender<()>>,
) -> (
    SessionTransport,
    io::DuplexStream,
    serial_source::SerialControlRegistry,
    Arc<Mutex<MockSignals>>,
) {
    let (device, peer) = io::duplex(512);
    let registry = serial_source::SerialControlRegistry::default();
    let signals = Arc::new(Mutex::new(MockSignals::default()));
    let transport = serial_source::make_serial_transport(
        MockSerial {
            stream: device,
            signals: Arc::clone(&signals),
            gate,
            started,
        },
        128,
        "virtual-device".to_owned(),
        registry.clone(),
    );
    (transport, peer, registry, signals)
}

/// By default, the control characters for both directions, binary bytes, and CRLF are retained as they are, including the short forms used by devices.
#[tokio::test]
async fn default_actor_transfers_raw_bytes_and_unregisters_on_disconnect() {
    let (mut transport, mut peer, registry, _) = mock_session(None, None);
    let handle = registry.sessions().pop().expect("registered session");
    assert_eq!(handle.device(), "virtual-device");
    assert_eq!(handle.display_options(), SerialDisplayOptions::default());
    assert!(registry.get(handle.id()).is_some());
    let input = b"\x1b[31m\r\n\0\xff";
    transport
        .writer
        .write_all(input)
        .await
        .expect("terminal sends");
    let mut actual = vec![0; input.len()];
    tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut actual))
        .await
        .expect("read deadline")
        .expect("device receives");
    assert_eq!(actual, input);
    let response = b"\r\n\0\xffresponse";
    peer.write_all(response).await.expect("device sends");
    let mut actual = vec![0; response.len()];
    tokio::time::timeout(
        Duration::from_secs(2),
        transport.reader.read_exact(&mut actual),
    )
    .await
    .expect("read deadline")
    .expect("terminal receives");
    assert_eq!(actual, response);
    drop(peer);
    tokio::time::timeout(Duration::from_secs(2), transport.control.wait_exit())
        .await
        .expect("exit deadline")
        .expect("device disconnected");
    assert!(registry.get(handle.id()).is_none());
    assert!(
        handle
            .set_display_options(SerialDisplayOptions::default())
            .is_err()
    );
    assert!(handle.send_hex("41").await.is_err());
}

/// Even after closing the terminal and entering commands, you can still receive the output from the device. This avoids disrupting the existing semi-closed semantics of the two-way replication mechanism.
#[tokio::test]
async fn terminal_write_half_close_preserves_device_output() {
    let (mut transport, mut peer, registry, _) = mock_session(None, None);
    transport
        .writer
        .shutdown()
        .await
        .expect("close terminal write half");
    peer.write_all(b"tail\r\n").await.expect("device output");
    let mut output = [0; 6];
    tokio::time::timeout(
        Duration::from_secs(2),
        transport.reader.read_exact(&mut output),
    )
    .await
    .expect("read deadline")
    .expect("receive tail");
    assert_eq!(&output, b"tail\r\n");
    peer.shutdown().await.expect("close device write half");
    tokio::time::timeout(Duration::from_secs(2), transport.control.wait_exit())
        .await
        .expect("exit deadline")
        .expect("device disconnected");
    assert!(registry.sessions().is_empty());
}

/// After the read direction of the device is partially closed, continue writing data to the device until both directions are completed.
#[tokio::test]
async fn device_read_half_close_preserves_terminal_input() {
    let (mut transport, mut peer, registry, signals) = mock_session(None, None);
    signals.lock().expect("signals lock").allow_read_half_close = true;
    let handle = registry.sessions().pop().expect("registered session");
    handle
        .set_display_options(SerialDisplayOptions {
            local_echo: true,
            ..Default::default()
        })
        .expect("enable echo");
    peer.shutdown().await.expect("close device write half");
    tokio::time::timeout(Duration::from_secs(2), async {
        while !signals.lock().expect("signals lock").read_eof_observed {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("device EOF observed");
    transport
        .writer
        .write_all(b"after EOF")
        .await
        .expect("terminal input");
    let mut received = [0; 9];
    tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut received))
        .await
        .expect("input deadline")
        .expect("device receives");
    assert_eq!(&received, b"after EOF");
    let mut echo = [0; 9];
    tokio::time::timeout(
        Duration::from_secs(2),
        transport.reader.read_exact(&mut echo),
    )
    .await
    .expect("echo deadline")
    .expect("local echo");
    assert_eq!(&echo, b"after EOF");
    transport
        .writer
        .write_all(b"!")
        .await
        .expect("further input");
    let mut last = [0; 1];
    peer.read_exact(&mut last)
        .await
        .expect("device receives more");
    assert_eq!(&last, b"!");
    transport
        .reader
        .read_exact(&mut last)
        .await
        .expect("more echo");
    assert_eq!(&last, b"!");
    transport
        .writer
        .shutdown()
        .await
        .expect("close terminal write half");
    tokio::time::timeout(Duration::from_secs(2), transport.control.wait_exit())
        .await
        .expect("exit deadline")
        .expect("session ended");
    let mut empty = [0; 1];
    assert_eq!(
        transport
            .reader
            .read(&mut empty)
            .await
            .expect("terminal EOF"),
        0
    );
    assert!(registry.sessions().is_empty());
}

/// After the last transport is discarded, the operation will automatically cancel and log out, even if there is no output from the device.
#[tokio::test]
async fn dropping_transport_releases_idle_device_and_registry_entry() {
    let (transport, _peer, registry, _) = mock_session(None, None);
    assert_eq!(registry.sessions().len(), 1);
    drop(transport);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !registry.sessions().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("device owner released");
}

/// In real-time mode, both piece-by-piece submission of Hex data and direct transmission are supported. Both methods follow the same display format for the received data.
#[tokio::test]
async fn actor_sends_hex_after_enter_and_echoes_actual_bytes() {
    let (mut transport, mut peer, registry, _) = mock_session(None, None);
    let handle = registry.sessions().pop().expect("registered session");
    let options = SerialDisplayOptions {
        hex_view: true,
        hex_send: true,
        local_echo: true,
        ..Default::default()
    };
    handle
        .set_display_options(options.clone())
        .expect("set options");
    assert_eq!(handle.display_options(), options);
    transport
        .writer
        .write_all(b"48 6")
        .await
        .expect("partial hex");
    let mut first = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(30), peer.read(&mut first))
            .await
            .is_err()
    );
    transport
        .writer
        .write_all(b"5\r\n")
        .await
        .expect("finish hex");
    let mut received = [0; 2];
    tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut received))
        .await
        .expect("read deadline")
        .expect("device receives");
    assert_eq!(&received, b"He");
    let expected = format_hex_dump(b"He", None);
    let mut echo = vec![0; expected.len()];
    tokio::time::timeout(
        Duration::from_secs(2),
        transport.reader.read_exact(&mut echo),
    )
    .await
    .expect("echo deadline")
    .expect("echo");
    assert_eq!(echo, expected);
    assert_eq!(handle.send_hex("0xAB,0xcd").await.expect("direct hex"), 2);
    peer.read_exact(&mut received).await.expect("direct bytes");
    assert_eq!(received, [0xab, 0xcd]);
    let expected = format_hex_dump(&received, None);
    let mut echo = vec![0; expected.len()];
    transport
        .reader
        .read_exact(&mut echo)
        .await
        .expect("direct echo");
    assert_eq!(echo, expected);
    let padded = format!("{}0x41{}", " ".repeat(600), ",".repeat(600));
    assert_eq!(handle.send_hex(&padded).await.expect("separated byte"), 1);
    let mut padded_byte = [0; 1];
    peer.read_exact(&mut padded_byte)
        .await
        .expect("separated byte arrives");
    assert_eq!(padded_byte, [0x41]);
    let expected = format_hex_dump(&padded_byte, None);
    let mut echo = vec![0; expected.len()];
    transport
        .reader
        .read_exact(&mut echo)
        .await
        .expect("separated byte echo");
    assert_eq!(echo, expected);
    assert!(matches!(
        handle.send_hex("0x1").await,
        Err(AppError::Invalid { .. })
    ));
    transport
        .control
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("close");
    assert!(registry.sessions().is_empty());
}

/// When the end-of-line strategy is enabled explicitly, the CRLF characters at the end of each line will still be treated as a single line break.
#[tokio::test]
async fn actor_normalizes_crlf_across_input_fragments() {
    let (mut transport, mut peer, registry, _) = mock_session(None, None);
    let handle = registry.sessions().pop().expect("registered session");
    assert!(!handle.is_line_ending_normalization_enabled());
    handle
        .set_display_options(SerialDisplayOptions {
            line_ending: SerialLineEnding::CrLf,
            ..Default::default()
        })
        .expect("set options");
    assert!(handle.is_line_ending_normalization_enabled());
    transport
        .writer
        .write_all(b"x\r")
        .await
        .expect("first fragment");
    let mut first = [0; 3];
    peer.read_exact(&mut first).await.expect("first conversion");
    assert_eq!(&first, b"x\r\n");
    transport
        .writer
        .write_all(b"\ny\n")
        .await
        .expect("second fragment");
    let mut second = [0; 3];
    peer.read_exact(&mut second)
        .await
        .expect("second conversion");
    assert_eq!(&second, b"y\r\n");
    handle.reset_display_options().expect("restore native mode");
    assert!(!handle.is_line_ending_normalization_enabled());
    transport
        .writer
        .write_all(b"raw\r\n")
        .await
        .expect("raw input");
    let mut raw = [0; 5];
    tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut raw))
        .await
        .expect("raw deadline")
        .expect("raw bytes");
    assert_eq!(&raw, b"raw\r\n");
    transport
        .control
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("close");
}

/// Receive and display the status of shared lines at the beginning of each row. Timestamps are not repeated across different files, and the end of each row is converted using the explicit LF format.
#[tokio::test]
async fn actor_timestamps_fragments_and_local_text_echo() {
    let (mut transport, mut peer, registry, _) = mock_session(None, None);
    let handle = registry.sessions().pop().expect("registered session");
    handle
        .set_display_options(SerialDisplayOptions {
            show_timestamps: true,
            local_echo: true,
            ..Default::default()
        })
        .expect("set options");
    peer.write_all(b"A\r").await.expect("first fragment");
    let mut first = [0; 17];
    tokio::time::timeout(
        Duration::from_secs(2),
        transport.reader.read_exact(&mut first),
    )
    .await
    .expect("first deadline")
    .expect("first output");
    assert_eq!(&first[..1], b"[");
    assert_eq!(&first[13..], b"] A\r");
    peer.write_all(b"\nB\n").await.expect("second fragment");
    let mut second = [0; 18];
    tokio::time::timeout(
        Duration::from_secs(2),
        transport.reader.read_exact(&mut second),
    )
    .await
    .expect("second deadline")
    .expect("second output");
    assert_eq!(&second[..2], b"\n[");
    assert_eq!(&second[14..], b"] B\n");
    transport.writer.write_all(b"X\r\n").await.expect("input");
    let mut sent = [0; 2];
    tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut sent))
        .await
        .expect("send deadline")
        .expect("device receives");
    assert_eq!(&sent, b"X\n");
    let mut echo = [0; 17];
    tokio::time::timeout(
        Duration::from_secs(2),
        transport.reader.read_exact(&mut echo),
    )
    .await
    .expect("echo deadline")
    .expect("echo output");
    assert_eq!(&echo[..1], b"[");
    assert_eq!(&echo[13..], b"] X\n");
    transport
        .control
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("close");
}

/// If there is an error in the Hex row, visible feedback will be displayed, but no actual bytes will be transmitted. You can then submit the correct row instead.
#[tokio::test]
async fn actor_rejects_bad_hex_line_and_accepts_retry() {
    let (mut transport, mut peer, registry, _) = mock_session(None, None);
    let handle = registry.sessions().pop().expect("registered session");
    handle
        .set_display_options(SerialDisplayOptions {
            hex_send: true,
            ..Default::default()
        })
        .expect("set options");
    transport
        .writer
        .write_all(b"41 GG\r")
        .await
        .expect("invalid line");
    let expected = "\r\n[十六进制输入无效或超过缓冲容量]\r\n".as_bytes();
    let mut error = vec![0; expected.len()];
    tokio::time::timeout(
        Duration::from_secs(2),
        transport.reader.read_exact(&mut error),
    )
    .await
    .expect("feedback deadline")
    .expect("feedback");
    assert_eq!(error, expected);
    let mut byte = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(30), peer.read(&mut byte))
            .await
            .is_err()
    );
    transport
        .writer
        .write_all(b"42\r")
        .await
        .expect("retry line");
    tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut byte))
        .await
        .expect("retry deadline")
        .expect("retry byte");
    assert_eq!(&byte, b"B");
    transport
        .control
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("close");
}

/// When the line worker panics, the device owner and registration entries will still be reclaimed, causing errors to be propagated to the caller and the lifecycle entry.
#[tokio::test]
async fn line_control_panic_releases_device_and_reports_failure() {
    let (transport, _peer, registry, signals) = mock_session(None, None);
    let handle = registry.sessions().pop().expect("registered session");
    signals.lock().expect("signals lock").panic_on_dtr = true;
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        handle.set_line_control(SerialLineControl {
            dtr: Some(true),
            rts: None,
        }),
    )
    .await
    .expect("control deadline");
    assert!(result.is_err());
    assert!(transport.control.wait_exit().await.is_err());
    assert!(registry.sessions().is_empty());
}

/// When the device tries to write data but encounters obstacles, the DTR signal can still be activated, thereby relieving backpressure and preventing mutual locking between data and line control signals.
#[tokio::test]
async fn line_control_can_release_stalled_device_write() {
    let (mut transport, mut peer, registry, signals) = mock_session(None, None);
    let handle = registry.sessions().pop().expect("registered session");
    {
        let mut state = signals.lock().expect("signals lock");
        state.block_writes = true;
        state.release_writes_on_dtr = true;
    }
    transport
        .writer
        .write_all(b"AB")
        .await
        .expect("enqueue bytes");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if signals.lock().expect("signals lock").write_waker.is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("device write stalled");
    let state = tokio::time::timeout(
        Duration::from_secs(2),
        handle.set_line_control(SerialLineControl {
            dtr: Some(true),
            rts: None,
        }),
    )
    .await
    .expect("line control deadline")
    .expect("line control succeeds");
    assert_eq!(state.dtr, Some(true));
    assert_eq!(signals.lock().expect("signals lock").dtr, Some(true));
    let mut received = [0; 2];
    tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut received))
        .await
        .expect("write deadline")
        .expect("device receives");
    assert_eq!(&received, b"AB");
    transport
        .control
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("close");
}

/// Even when there is continuous backpressure on the output side, the circuit control should still be functional. This helps prevent local echoes from delaying the hardware operations.
#[tokio::test]
async fn line_control_remains_available_during_output_backpressure() {
    let (transport, peer, registry, _) = mock_session(None, None);
    let handle = registry.sessions().pop().expect("registered session");
    handle
        .set_display_options(SerialDisplayOptions {
            local_echo: true,
            ..Default::default()
        })
        .expect("enable echo");
    let (_device_reader, mut device_writer) = io::split(peer);
    let mut output = tokio::spawn(async move { device_writer.write_all(&[b'X'; 2048]).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut output)
            .await
            .is_err()
    );
    let state = tokio::time::timeout(
        Duration::from_secs(2),
        handle.set_line_control(SerialLineControl {
            dtr: Some(true),
            rts: None,
        }),
    )
    .await
    .expect("control deadline")
    .expect("line control");
    assert_eq!(state.dtr, Some(true));
    transport
        .control
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("close");
    let _ = output.await;
}

/// If DTR succeeds and RTS fails, only the actual status of the connection will be retained. Subsequent attempts to reconnect will only affect the specified lines.
#[tokio::test]
async fn line_control_reports_partial_failure_and_keeps_known_state() {
    let (transport, _peer, registry, signals) = mock_session(None, None);
    let handle = registry.sessions().pop().expect("registered session");
    signals.lock().expect("signals lock").fail_rts = true;
    assert!(
        handle
            .set_line_control(SerialLineControl {
                dtr: Some(true),
                rts: Some(true)
            })
            .await
            .is_err()
    );
    let state = handle
        .set_line_control(SerialLineControl::default())
        .await
        .expect("query state");
    assert_eq!(state.dtr, Some(true));
    assert_eq!(state.rts, None);
    {
        let device_state = signals.lock().expect("signals lock");
        assert_eq!(device_state.dtr, Some(true));
        assert_eq!(device_state.rts, None);
    }
    signals.lock().expect("signals lock").fail_rts = false;
    let state = handle
        .set_line_control(SerialLineControl {
            dtr: None,
            rts: Some(false),
        })
        .await
        .expect("retry RTS");
    assert_eq!(state.dtr, Some(true));
    assert_eq!(state.rts, Some(false));
    transport
        .control
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("close");
}

/// Two rapid switches will merge the watch notifications together. However, any old, uncommitted Hex code lines must be explicitly removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rapid_hex_mode_changes_discard_old_partial_input() {
    let (release, gate) = std_mpsc::channel();
    let (started, started_rx) = tokio::sync::oneshot::channel();
    let (mut transport, mut peer, registry, _) = mock_session(Some(gate), Some(started));
    let handle = registry.sessions().pop().expect("registered session");
    let enabled = SerialDisplayOptions {
        hex_send: true,
        ..Default::default()
    };
    handle
        .set_display_options(enabled.clone())
        .expect("enable hex");
    transport
        .writer
        .write_all(b"GG\r41")
        .await
        .expect("invalid and partial lines");
    let feedback = "\r\n[十六进制输入无效或超过缓冲容量]\r\n".as_bytes();
    let mut received = vec![0; feedback.len()];
    tokio::time::timeout(
        Duration::from_secs(2),
        transport.reader.read_exact(&mut received),
    )
    .await
    .expect("feedback deadline")
    .expect("feedback");
    assert_eq!(received, feedback);
    let control_handle = handle.clone();
    let control = tokio::spawn(async move {
        control_handle
            .set_line_control(SerialLineControl {
                dtr: Some(true),
                rts: None,
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), started_rx)
        .await
        .expect("control deadline")
        .expect("control started");
    handle
        .set_display_options(SerialDisplayOptions::default())
        .expect("disable hex");
    handle.set_display_options(enabled).expect("reenable hex");
    release.send(()).expect("release control");
    control
        .await
        .expect("control task")
        .expect("control result");
    let canceled = "\r\n[未提交的十六进制输入已取消]\r\n".as_bytes();
    let mut received = vec![0; canceled.len()];
    tokio::time::timeout(
        Duration::from_secs(2),
        transport.reader.read_exact(&mut received),
    )
    .await
    .expect("cancel feedback deadline")
    .expect("cancel feedback");
    assert_eq!(received, canceled);
    transport
        .writer
        .write_all(b"\r")
        .await
        .expect("submit empty line");
    let mut byte = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(30), peer.read(&mut byte))
            .await
            .is_err()
    );
    transport
        .control
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("close");
}

/// Calls that are canceled during the waiting period should not have any negative effects on the device after the blocking is lifted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canceled_queued_hex_request_is_not_sent() {
    let (release, gate) = std_mpsc::channel();
    let (started, started_rx) = tokio::sync::oneshot::channel();
    let (transport, mut peer, registry, _) = mock_session(Some(gate), Some(started));
    let handle = registry.sessions().pop().expect("registered session");
    let control_handle = handle.clone();
    let control = tokio::spawn(async move {
        control_handle
            .set_line_control(SerialLineControl {
                dtr: Some(true),
                rts: None,
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), started_rx)
        .await
        .expect("control deadline")
        .expect("control started");
    assert!(
        tokio::time::timeout(Duration::from_millis(30), handle.send_hex("41"))
            .await
            .is_err()
    );
    release.send(()).expect("release control");
    control
        .await
        .expect("control task")
        .expect("control result");
    let mut byte = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(30), peer.read(&mut byte))
            .await
            .is_err()
    );
    transport
        .control
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("close");
}

/// If the request is canceled after the first write operation is suspended, the device will no longer be able to write the canceled data once it becomes writable again.
#[tokio::test]
async fn canceled_hex_request_is_not_sent_after_pending_write() {
    let (transport, mut peer, registry, signals) = mock_session(None, None);
    let handle = registry.sessions().pop().expect("registered session");
    {
        let mut state = signals.lock().expect("signals lock");
        state.block_writes = true;
    }
    let sending_handle = handle.clone();
    let sending = tokio::spawn(async move { sending_handle.send_hex("41").await });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if signals.lock().expect("signals lock").write_waker.is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first write pending");
    sending.abort();
    let _ = sending.await;
    let waker = {
        let mut state = signals.lock().expect("signals lock");
        state.block_writes = false;
        state.write_waker.take().expect("pending writer waker")
    };
    waker.wake();
    assert_eq!(handle.send_hex("42").await.expect("new send"), 1);
    let mut received = [0; 1];
    tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut received))
        .await
        .expect("read deadline")
        .expect("new byte");
    assert_eq!(&received, b"B");
    assert!(
        tokio::time::timeout(Duration::from_millis(30), peer.read(&mut received))
            .await
            .is_err()
    );
    transport
        .control
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("close");
}

/// Even when the writing end is unavailable, the cancel operation still requires waking up the actor, so that other requests that are sent directly can continue to be queued and processed.
#[tokio::test]
async fn canceled_pending_hex_request_wakes_actor_without_device_readiness() {
    let (transport, _peer, registry, signals) = mock_session(None, None);
    let handle = registry.sessions().pop().expect("registered session");
    signals.lock().expect("signals lock").block_writes = true;
    let sending_handle = handle.clone();
    let sending = tokio::spawn(async move { sending_handle.send_hex("41").await });
    tokio::time::timeout(Duration::from_secs(2), async {
        while signals.lock().expect("signals lock").write_waker.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first write pending");
    sending.abort();
    let _ = sending.await;
    let empty = tokio::time::timeout(Duration::from_secs(2), handle.send_hex(""))
        .await
        .expect("actor wakes without device readiness")
        .expect("empty send");
    assert_eq!(empty, 0);
    transport
        .control
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("close");
}

/// When the drive short write fails, the result is reported as unknown. This prevents any already issued prefixes from being considered safe for retrying.
#[tokio::test]
async fn partial_hex_write_reports_unknown_outcome() {
    let (transport, mut peer, registry, signals) = mock_session(None, None);
    let handle = registry.sessions().pop().expect("registered session");
    signals.lock().expect("signals lock").fail_after_bytes = Some(2);
    let result = tokio::time::timeout(Duration::from_secs(2), handle.send_hex("41 42 43"))
        .await
        .expect("send deadline");
    assert!(matches!(result, Err(AppError::OutcomeUnknown { .. })));
    let mut sent = [0; 2];
    peer.read_exact(&mut sent).await.expect("partial prefix");
    assert_eq!(&sent, b"AB");
    assert!(transport.control.wait_exit().await.is_err());
    assert!(registry.sessions().is_empty());
}

/// When a line task has entered the congestion queue but has not yet been executed, canceling the request must prevent any subsequent hardware side effects.
#[test]
fn canceled_line_control_is_skipped_while_blocking_pool_is_full() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("isolated runtime");
    runtime.block_on(async {
        let (release, wait) = std_mpsc::channel();
        let (started, started_rx) = tokio::sync::oneshot::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = started.send(());
            let _ = wait.recv();
        });
        tokio::time::timeout(Duration::from_secs(2), started_rx)
            .await
            .expect("blocker deadline")
            .expect("blocker started");
        let (transport, _peer, registry, signals) = mock_session(None, None);
        let handle = registry.sessions().pop().expect("registered session");
        let first_handle = handle.clone();
        let first = tokio::spawn(async move {
            first_handle
                .set_line_control(SerialLineControl {
                    dtr: Some(true),
                    rts: None,
                })
                .await
        });
        // While the actor is busy with a queued line worker it will not process empty sends, proving the request has left the mpsc channel.
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if tokio::time::timeout(Duration::from_millis(20), handle.send_hex(""))
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("line worker queued");
        first.abort();
        let _ = first.await;
        release.send(()).expect("release blocker");
        blocker.await.expect("blocker ended");
        let state = tokio::time::timeout(
            Duration::from_secs(2),
            handle.set_line_control(SerialLineControl {
                dtr: None,
                rts: Some(true),
            }),
        )
        .await
        .expect("retry deadline")
        .expect("next line request");
        assert_eq!(state.dtr, None);
        assert_eq!(state.rts, Some(true));
        assert_eq!(signals.lock().expect("signals lock").dtr, None);
        transport
            .control
            .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
            .await
            .expect("close");
    });
}

/// The waiting that is canceled by the outer timeout should not be lost, nor should it cause false reports of release during retries.
#[tokio::test]
async fn cancelled_open_cleanup_wait_preserves_owner() {
    let (release, wait) = std_mpsc::channel();
    let task = tokio::task::spawn_blocking(move || {
        let _ = wait.recv();
        Err(tokio_serial::Error::new(
            tokio_serial::ErrorKind::Unknown,
            "simulated open failure",
        ))
    });
    let owner = serial_source::SerialOpenCleanupOwner::new(task);
    assert!(
        tokio::time::timeout(
            Duration::from_millis(30),
            owner.close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        )
        .await
        .is_err()
    );
    assert!(
        owner
            .close_until(tokio::time::Instant::now() + Duration::from_millis(30))
            .await
            .is_err()
    );
    release.send(()).expect("release open");
    owner
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("retry cleanup");
}

/// When the system call is blocked and no response is received, the deadline must time out. The owner should be retained, and after releasing the lock, a retry to close the door is allowed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_deadline_retains_device_until_blocking_control_returns() {
    let (release, gate) = std_mpsc::channel();
    let (started, started_rx) = tokio::sync::oneshot::channel();
    let (transport, _peer, registry, _) = mock_session(Some(gate), Some(started));
    let handle = registry.sessions().pop().expect("registered session");
    let closing_handle = handle.clone();
    let task = tokio::spawn(async move {
        handle
            .set_line_control(SerialLineControl {
                dtr: Some(true),
                rts: None,
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), started_rx)
        .await
        .expect("start deadline")
        .expect("control started");
    assert!(
        tokio::time::timeout(Duration::from_millis(30), transport.control.wait_exit())
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(
            Duration::from_millis(30),
            transport
                .control
                .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        )
        .await
        .is_err()
    );
    assert!(
        transport
            .control
            .close_until(tokio::time::Instant::now() + Duration::from_millis(30))
            .await
            .is_err()
    );
    assert_eq!(registry.sessions().len(), 1);
    assert!(
        closing_handle
            .set_display_options(SerialDisplayOptions::default())
            .is_err()
    );
    assert!(closing_handle.send_hex("41").await.is_err());
    assert!(
        closing_handle
            .set_line_control(SerialLineControl::default())
            .await
            .is_err()
    );
    release.send(()).expect("release control");
    task.await
        .expect("control task")
        .expect("control completes");
    transport
        .control
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("retry close");
    assert!(registry.sessions().is_empty());
}
