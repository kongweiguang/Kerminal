//! 串口调试控制的纯编解码与无硬件 actor 契约测试。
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

// 同一源码以测试模块编译，使私有设备适配缝可注入短写和阻塞，而不为生产 API 暴露模拟设备。
#[allow(dead_code)]
#[path = "../src/connections/serial.rs"]
mod serial_source;

#[path = "support/serial_session_binding.rs"]
mod serial_session_binding;

/// 接受连续和分隔形式，且任何非法字符或半字节都不会产生部分结果。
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

/// 验证 16 字节分组、列对齐、可打印范围和每行终端换行。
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

/// 混合 CR、LF 和 CRLF 各归一为一个目标换行，不改变其他二进制字节。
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

/// CRLF 跨片和空行均保持正确的行首状态，空片不会提前写入时间戳。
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

/// 模拟可观测线路状态，失败时不假装驱动已应用该线路。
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

/// 用 duplex 模拟设备；短写与可阻塞线路调用使生命周期边界无需真实串口即可验证。
struct MockSerial {
    stream: io::DuplexStream,
    signals: Arc<Mutex<MockSignals>>,
    gate: Option<std_mpsc::Receiver<()>>,
    started: Option<tokio::sync::oneshot::Sender<()>>,
}

impl AsyncRead for MockSerial {
    /// 转发真实 Tokio 就绪行为，使测试覆盖 actor 的异步读取路径。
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
    /// 每次最多写两个字节，确保直接发送必须等待所有短写完成。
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

    /// 沿用 duplex 的 flush 语义，避免模拟端制造额外缓冲。
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    /// 沿用 duplex 的关闭语义，允许对端观察资源释放。
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl serial_source::SerialDevice for MockSerial {
    /// 在可选门闩处模拟不可取消的系统调用，验证 deadline 不会虚报回收。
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

    /// 模拟第二路控制失败，以验证第一路成功状态仍可查询。
    fn write_rts(&mut self, level: bool) -> AppResult<()> {
        let mut signals = self.signals.lock().expect("signals lock");
        if signals.fail_rts {
            return Err(AppError::infrastructure("模拟 RTS 失败"));
        }
        signals.rts = Some(level);
        Ok(())
    }

    /// 可切换半关闭语义，分别模拟原生串口断开与通用双向流。
    fn read_eof_is_disconnect(&self) -> bool {
        !self
            .signals
            .lock()
            .expect("signals lock")
            .allow_read_half_close
    }
}

/// 在隔离的内存流上创建真实 actor 与注册表，不触碰本机串口。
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

/// 默认配置对两个方向的控制字符、二进制字节和 CRLF 保持原样，包括设备短写。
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

/// 关闭终端输入后仍可接收设备末尾输出，避免破坏既有双向复制的半关闭语义。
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

/// 设备读方向半关闭后继续向设备写入，直到两个方向均结束。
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

/// 最后一个 transport 被丢弃后，即使设备没有输出也要自动取消并注销。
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

/// 实时模式支持逐片 Hex 提交和直接发送，两者回显都遵循接收显示格式。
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

/// 显式开启行尾策略后，分片 CRLF 仍只变成一个目标换行。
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

/// 接收与回显共享行首状态；跨片 CRLF 不重复添加时间戳，发送行尾按显式 LF 转换。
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

/// 错误 Hex 行产生可见反馈且不会发出任何部分字节，随后可提交正确行。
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

/// 线路 worker panic 时设备 owner 和注册项仍会回收，错误向调用者与生命周期入口传播。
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

/// 设备写入卡住时 DTR 仍可执行并解除背压，避免数据与线路控制互锁。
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

/// 输出侧持续背压时线路控制仍应可用，避免本地回显使硬件操作一起等待。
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

/// DTR 成功、RTS 失败时保留真实的部分状态，后续重试只更改明确指定的线路。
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

/// 两次快速切换会合并 watch 通知，但旧的未提交 Hex 行仍必须被明确清除。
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

/// 排队等待期间取消的调用不应在解除阻塞后仍对设备产生副作用。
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

/// 首次写入挂起后取消请求，设备恢复可写时不能再发出被取消的数据。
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

/// 写端持续不可用时取消仍需唤醒 actor，以便其他直接发送请求继续排队完成。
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

/// 驱动短写后失败时报告结果未知，避免把已发出的前缀当成可安全重试的数据。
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

/// 线路任务已进入阻塞池队列但尚未执行时，取消请求必须阻止后续硬件副作用。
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
        // actor 被排队的线路 worker 占用后不会处理空发送，证明请求已离开 mpsc。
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

/// 被外层 timeout 取消的等待不应丢失阻塞 open 的 owner，也不能在重试时误报已释放。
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

/// 阻塞系统调用未返回时 deadline 必须超时并保留 owner，释放门闩后允许重试关闭。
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
