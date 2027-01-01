//! Verify ConPTY reader integration: immediate delivery for normal outputs, hidden/repainting for atomic deliveries, as well as handling timeout/outlimits/exceptions during cleanup.
//!
//! @author kongweiguang

use super::conpty_output_coalescer::{
    BASH_REDRAW_HOLD_DEADLINE, CURSOR_HOLD_DEADLINE, ReaderEvent, SessionOutputReader,
};
use super::editing_runtime::BashProbeGate;
use std::{
    collections::VecDeque,
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWriteExt, ReadBuf, duplex},
    sync::oneshot,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

const HIDE: &[u8] = b"\x1b[m\x1b[?25l";
const CAPTURED_REDRAW: &[u8] = b"\x1b[93m\x1b[1;20Hab \x08\x1b[?25h";

/// There is a bounded wait for the reader event; if the timeout occurs, the operation will fail directly, preventing test suspension due to errors in the commit state.
///
/// @author kongweiguang
async fn next_event(reader: &mut SessionOutputReader, buffer: &mut [u8]) -> ReaderEvent {
    timeout(Duration::from_millis(500), reader.read(buffer))
        .await
        .expect("reader event timed out")
}

/// Perform an explicit poll once without discarding the future, to assert that the batch is still pending and does not depend on sleep timing.
///
/// @author kongweiguang
async fn poll_once<F: Future>(mut future: Pin<&mut F>) -> Poll<F::Output> {
    std::future::poll_fn(|context| Poll::Ready(future.as_mut().poll(context))).await
}

/// Perform a read operation within the independent task, which helps to check whether it is still waiting without canceling the future.
///
/// @author kongweiguang
async fn read_owned(
    mut reader: SessionOutputReader,
    mut buffer: Vec<u8>,
) -> (ReaderEvent, Vec<u8>, SessionOutputReader) {
    let event = reader.read(&mut buffer).await;
    (event, buffer, reader)
}

/// The standard output mode does not support hidden switching options; the data must be delivered immediately, in its original form.
///
/// @author kongweiguang
#[tokio::test]
async fn ordinary_output_is_delivered_immediately() {
    let (mut writer, reader) = duplex(64);
    writer.write_all(b"plain prompt").await.expect("write");
    let mut reader = SessionOutputReader::new(Box::pin(reader), CancellationToken::new(), true);
    let mut buffer = [0_u8; 128];
    match next_event(&mut reader, &mut buffer).await {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), b"plain prompt"),
        _ => panic!("ordinary output must be data"),
    }
}

/// The two segments of ConPTY output that are actually captured must remain unpublished until the second segment is processed. After the display, they should be delivered in their original order.
///
/// @author kongweiguang
#[tokio::test]
async fn captured_hide_and_redraw_are_published_atomically() {
    let (mut writer, reader) = duplex(4096);
    writer.write_all(HIDE).await.expect("write hide");
    let mut reader = SessionOutputReader::new(Box::pin(reader), CancellationToken::new(), true);
    let mut buffer = [0_u8; 8192];
    let event = {
        let read = reader.read(&mut buffer);
        tokio::pin!(read);
        assert!(
            poll_once(read.as_mut()).await.is_pending(),
            "hide must not be published before the redraw arrives"
        );

        writer
            .write_all(CAPTURED_REDRAW)
            .await
            .expect("write redraw");
        read.await
    };
    match event {
        ReaderEvent::Data(output) => {
            let combined = [HIDE, CAPTURED_REDRAW].concat();
            assert_eq!(output.visible.as_slice(), combined.as_slice());
        }
        _ => panic!("captured pair must be data"),
    }
}

/// In illegal private text content, the “show” function must not be terminated prematurely; otherwise, the filtered image will still continue to flash.
///
/// @author kongweiguang
#[tokio::test]
async fn private_frame_bytes_cannot_close_a_redraw() {
    let (mut writer, reader) = duplex(128);
    writer.write_all(HIDE).await.expect("write hide");
    writer
        .write_all(b"\x1b]6977;Kerminal;\x1b[?25h\x07")
        .await
        .expect("write private frame");
    let mut reader = SessionOutputReader::new(Box::pin(reader), CancellationToken::new(), true);
    let mut buffer = [0_u8; 128];
    let read = reader.read(&mut buffer);
    tokio::pin!(read);
    assert!(poll_once(read.as_mut()).await.is_pending());
    writer
        .write_all(CAPTURED_REDRAW)
        .await
        .expect("write redraw");
    match read.await {
        ReaderEvent::Data(output) => {
            assert_eq!(output.visible, [HIDE, CAPTURED_REDRAW].concat());
            assert_eq!(output.frames.len(), 1);
            assert_eq!(output.frames[0].visible_offset, HIDE.len());
        }
        _ => panic!("the real redraw must close the batch"),
    }
}

/// The same segment will be delivered immediately upon request for the “show” function, without any additional waiting time.
///
/// @author kongweiguang
#[tokio::test]
async fn chunk_containing_show_does_not_wait() {
    let (mut writer, reader) = duplex(128);
    let mut wire = HIDE.to_vec();
    wire.extend_from_slice(CAPTURED_REDRAW);
    writer.write_all(&wire).await.expect("write");
    let mut reader = SessionOutputReader::new(Box::pin(reader), CancellationToken::new(), true);
    let mut buffer = [0_u8; 256];
    match next_event(&mut reader, &mut buffer).await {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), wire.as_slice()),
        _ => panic!("combined chunk must be data"),
    }
}

/// When the application intentionally keeps it hidden, a one-time release of the absolute deadline
/// is allowed. After the timeout, the normal hide-repaint process will be immediately executed.
/// However, for the same segment, the show→hide transition must wait again from scratch.
///
/// @author kongweiguang
#[tokio::test]
async fn intentional_hiding_times_out_then_resumes_immediately() {
    let (mut writer, reader) = duplex(256);
    writer.write_all(HIDE).await.expect("write hide");
    let mut reader = SessionOutputReader::new(Box::pin(reader), CancellationToken::new(), true);
    let mut buffer = [0_u8; 256];
    let started = tokio::time::Instant::now();
    match next_event(&mut reader, &mut buffer).await {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), HIDE),
        _ => panic!("deadline must release held hide"),
    }
    assert!(
        started.elapsed() >= CURSOR_HOLD_DEADLINE - Duration::from_millis(8),
        "deadline released too early: {:?}",
        started.elapsed()
    );

    // The cursor is still not visible. However, there are no new hidden periods currently. The repaint must be performed immediately.
    writer.write_all(b"still-hidden").await.expect("write");
    match next_event(&mut reader, &mut buffer).await {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), b"still-hidden"),
        _ => panic!("hidden output after timeout must pass through"),
    }

    // After the timeout period ends, the cursor remains hidden. The "show→hide" cycle within the same segment is a new hiding cycle, and a new wait is required.
    let show_hide = b"\x1b[?25h\x1b[?25l";
    writer
        .write_all(show_hide)
        .await
        .expect("write show then hide");
    let read = {
        let read = reader.read(&mut buffer);
        tokio::pin!(read);
        assert!(
            poll_once(read.as_mut()).await.is_pending(),
            "show then hide must start a new hold period"
        );
        writer
            .write_all(CAPTURED_REDRAW)
            .await
            .expect("write redraw");
        read.await
    };
    match read {
        ReaderEvent::Data(output) => {
            let mut combined = show_hide.to_vec();
            combined.extend_from_slice(CAPTURED_REDRAW);
            assert_eq!(output.visible.as_slice(), combined.as_slice());
        }
        _ => panic!("second cycle must publish atomically"),
    }
}

/// When scheduling recovery is initiated, if both the deadline and PTY output are ready, this batch of tasks will be executed first. Subsequent outputs will then be processed accordingly.
///
/// @author kongweiguang
#[tokio::test]
async fn ready_output_does_not_overtake_the_deadline() {
    let (mut writer, reader) = duplex(128);
    writer.write_all(HIDE).await.expect("write hide");
    let mut reader = SessionOutputReader::new(Box::pin(reader), CancellationToken::new(), true);
    let mut buffer = [0_u8; 128];
    let event = {
        let read = reader.read(&mut buffer);
        tokio::pin!(read);
        assert!(poll_once(read.as_mut()).await.is_pending());
        tokio::time::sleep(CURSOR_HOLD_DEADLINE + Duration::from_millis(5)).await;
        writer
            .write_all(CAPTURED_REDRAW)
            .await
            .expect("write redraw");
        read.await
    };
    match event {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), HIDE),
        _ => panic!("deadline must release the held bytes first"),
    }
    match next_event(&mut reader, &mut buffer).await {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), CAPTURED_REDRAW),
        _ => panic!("queued output must remain available after the deadline"),
    }
}

/// EOF occurs when, during the holding period, the system first delivers the read bytes, and then reports the end of the process.
///
/// @author kongweiguang
#[tokio::test]
async fn eof_flushes_held_bytes_before_end() {
    let (mut writer, reader) = duplex(128);
    writer.write_all(HIDE).await.expect("write hide");
    drop(writer);
    let mut reader = SessionOutputReader::new(Box::pin(reader), CancellationToken::new(), true);
    let mut buffer = [0_u8; 128];
    match next_event(&mut reader, &mut buffer).await {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), HIDE),
        _ => panic!("held bytes must be delivered before EOF"),
    }
    assert!(matches!(
        next_event(&mut reader, &mut buffer).await,
        ReaderEvent::End
    ));
}

/// Cancel occurs during the holding period, where the read bytes are delivered first. The cancel is only reported in the next call.
///
/// @author kongweiguang
#[tokio::test]
async fn cancellation_flushes_held_bytes_before_exit() {
    let (signal, ready) = oneshot::channel();
    let reader = ScriptedReader::with_pending_after(vec![Ok(HIDE.to_vec())], signal);
    let cancellation = CancellationToken::new();
    let reader = SessionOutputReader::new(Box::pin(reader), cancellation.clone(), true);
    let task = tokio::spawn(read_owned(reader, vec![0_u8; 128]));
    timeout(Duration::from_millis(500), ready)
        .await
        .expect("reader must consume hide before cancellation")
        .expect("pending signal dropped");
    cancellation.cancel();
    let (event, mut buffer, mut reader) = timeout(Duration::from_millis(500), task)
        .await
        .expect("cancelled read timed out")
        .expect("read task failed");
    match event {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), HIDE),
        _ => panic!("cancellation must flush consumed bytes first"),
    }
    assert!(matches!(
        next_event(&mut reader, &mut buffer).await,
        ReaderEvent::Cancelled
    ));
}

/// When reading from the bottom layer, errors are also reported after the already read bytes have been processed.
///
/// @author kongweiguang
#[tokio::test]
async fn read_error_flushes_held_bytes_before_failure() {
    let reader = ScriptedReader::new(vec![Ok(HIDE.to_vec()), Err(io::Error::other("pty failed"))]);
    let mut reader = SessionOutputReader::new(Box::pin(reader), CancellationToken::new(), true);
    let mut buffer = [0_u8; 128];
    match next_event(&mut reader, &mut buffer).await {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), HIDE),
        _ => panic!("error path must flush consumed bytes first"),
    }
    match next_event(&mut reader, &mut buffer).await {
        ReaderEvent::Failed(error) => assert_eq!(error.kind(), io::ErrorKind::Other),
        _ => panic!("original error must be preserved"),
    }
}

/// When the buffer becomes full, the read portion is immediately delivered. Abnormalities are hidden and do not accumulate beyond the maximum amount that can be read in a single operation.
///
/// @author kongweiguang
#[tokio::test]
async fn bounded_buffer_releases_at_read_cap() {
    let reader = ScriptedReader::new(vec![Ok(HIDE.to_vec()), Ok(b"redraw".to_vec())]);
    let mut reader = SessionOutputReader::new(Box::pin(reader), CancellationToken::new(), true);
    let mut buffer = [0_u8; 12];
    match next_event(&mut reader, &mut buffer).await {
        ReaderEvent::Data(output) => assert_eq!(output.visible, [HIDE, &b"red"[..]].concat()),
        _ => panic!("full buffer must release held bytes"),
    }
    let mut rest = [0_u8; 8];
    match next_event(&mut reader, &mut rest).await {
        ReaderEvent::Data(output) => assert_eq!(output.visible, b"raw"),
        _ => panic!("remaining held bytes must follow"),
    }
}

/// For non-ConPTY transports, batch processing is not enabled. Sequences are also delivered immediately, without any delay.
///
/// @author kongweiguang
#[tokio::test]
async fn generic_transport_never_holds() {
    let (mut writer, reader) = duplex(128);
    writer.write_all(HIDE).await.expect("write hide");
    let mut reader = SessionOutputReader::new(Box::pin(reader), CancellationToken::new(), false);
    let mut buffer = [0_u8; 128];
    match next_event(&mut reader, &mut buffer).await {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), HIDE),
        _ => panic!("generic transport must pass through"),
    }
}

/// The actual detection response captured by WSL Bash 5.1 shows that readline first erases the
/// prompt line, and then the private snapshot frame and PS1 are restored. The frame text is
/// structured in `1;S;nonce;bash;unit;cursor;version;cwd;input;prediction` format, which makes it
/// easy to verify. Even if it is submitted to an actual parser, it can still pass the
/// authentication field format check.
const BASH_ERASE: &[u8] = b"\r\x1b[K";
const BASH_PROMPT_VISIBLE: &[u8] = b"testuser@host:$ \x1b]133;B\x07a";
const BASH_SNAPSHOT: &[u8] =
    b"\x1b]6977;Kerminal;1;S;0123456789abcdef0123456789abcdef;bash;byte;1;5.1.0;/root;a;0\x07";

/// The private frame content of the captured samples must be accepted by the real parser, to prevent the regression fixture from degenerating into unrecognizable text.
///
/// @author kongweiguang
#[test]
fn captured_bash_snapshot_payload_parses() {
    use kerminal_terminal::shell_editing::{EditingMessage, parse_editing_message};
    let prefix = kerminal_terminal::shell_editing::SHELL_EDITING_FRAME_PREFIX;
    let payload = &BASH_SNAPSHOT[prefix.len()..BASH_SNAPSHOT.len() - 1];
    assert!(matches!(
        parse_editing_message(payload),
        Some(EditingMessage::Snapshot { .. })
    ));
}

/// When detecting that the prompt line is being erased during transmission, it is necessary to wait until the prompt is restored before redrawing it. Otherwise, empty lines may appear during SSH segment-based delivery.
///
/// @author kongweiguang
#[tokio::test]
async fn bash_probe_erase_is_published_with_the_prompt_redraw() {
    let (mut writer, transport) = duplex(4096);
    writer.write_all(BASH_ERASE).await.expect("write erase");
    let mut reader = SessionOutputReader::new(Box::pin(transport), CancellationToken::new(), false)
        .with_bash_probe(Some(BashProbeGate::bash_for_test(true)));
    let mut buffer = [0_u8; 4096];
    let event = {
        let read = reader.read(&mut buffer);
        tokio::pin!(read);
        assert!(
            poll_once(read.as_mut()).await.is_pending(),
            "bash erase must wait for the prompt boundary"
        );
        let mut redraw = BASH_SNAPSHOT.to_vec();
        redraw.extend_from_slice(BASH_PROMPT_VISIBLE);
        writer.write_all(&redraw).await.expect("write redraw");
        read.await
    };
    match event {
        ReaderEvent::Data(output) => {
            assert_eq!(output.visible, [BASH_ERASE, BASH_PROMPT_VISIBLE].concat());
            assert_eq!(output.frames.len(), 1);
            assert_eq!(output.frames[0].visible_offset, BASH_ERASE.len());
        }
        _ => panic!("bash erase and redraw must be one batch"),
    }
}

/// When the “transport” function breaks down the erase sequence into `\r ESC [` and `K`, the second batch of processes still needs to wait for the prompt to be displayed again, starting from `K`.
///
/// @author kongweiguang
#[tokio::test]
async fn bash_erase_split_across_reads_is_still_held() {
    let (mut writer, transport) = duplex(4096);
    writer.write_all(b"\r\x1b[").await.expect("write prefix");
    let mut reader = SessionOutputReader::new(Box::pin(transport), CancellationToken::new(), false)
        .with_bash_probe(Some(BashProbeGate::bash_for_test(true)));
    let mut buffer = [0_u8; 4096];
    match next_event(&mut reader, &mut buffer).await {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), b"\r\x1b["),
        _ => panic!("partial erase prefix must pass through"),
    }
    writer.write_all(b"K").await.expect("write erase tail");
    let event = {
        let read = reader.read(&mut buffer);
        tokio::pin!(read);
        assert!(
            poll_once(read.as_mut()).await.is_pending(),
            "split erase must still wait for the prompt boundary"
        );
        writer
            .write_all(b"$ \x1b]133;B\x07")
            .await
            .expect("write prompt boundary");
        read.await
    };
    match event {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), b"K$ \x1b]133;B\x07"),
        _ => panic!("erase tail and prompt must be one batch"),
    }
}

/// The OSC 133 B itself can also be disassembled. Additionally, the ST end marker is equivalent to BEL. Both of these elements must wait for a complete end marker before being considered processed.
///
/// @author kongweiguang
#[tokio::test]
async fn bash_prompt_boundary_split_and_st_terminator_are_held() {
    let (mut writer, transport) = duplex(4096);
    writer.write_all(BASH_ERASE).await.expect("write erase");
    let mut reader = SessionOutputReader::new(Box::pin(transport), CancellationToken::new(), false)
        .with_bash_probe(Some(BashProbeGate::bash_for_test(true)));
    let mut buffer = [0_u8; 4096];
    let event = {
        let read = reader.read(&mut buffer);
        tokio::pin!(read);
        assert!(poll_once(read.as_mut()).await.is_pending());
        writer
            .write_all(b"testuser@host:$ \x1b]133;")
            .await
            .expect("write partial boundary");
        assert!(
            poll_once(read.as_mut()).await.is_pending(),
            "partial prompt marker must not close the hold"
        );
        writer
            .write_all(b"B\x1b")
            .await
            .expect("write boundary with ST prefix");
        assert!(
            poll_once(read.as_mut()).await.is_pending(),
            "unfinished ST must not close the hold"
        );
        writer
            .write_all(b"\\a")
            .await
            .expect("write ST terminator and echo");
        read.await
    };
    match event {
        ReaderEvent::Data(output) => assert_eq!(
            output.visible,
            [BASH_ERASE, b"testuser@host:$ \x1b]133;B\x1b\\a"].concat()
        ),
        _ => panic!("complete ST must close the batch"),
    }
}

/// If the prompt message doesn’t appear after a long time, it’s necessary to trigger the deletion process by reaching the absolute deadline. Do not rely on any default output mechanisms for this purpose.
///
/// @author kongweiguang
#[tokio::test]
async fn bash_probe_hold_releases_at_deadline() {
    let (mut writer, transport) = duplex(256);
    writer.write_all(BASH_ERASE).await.expect("write erase");
    let mut reader = SessionOutputReader::new(Box::pin(transport), CancellationToken::new(), false)
        .with_bash_probe(Some(BashProbeGate::bash_for_test(true)));
    let mut buffer = [0_u8; 256];
    let started = tokio::time::Instant::now();
    let event = {
        let read = reader.read(&mut buffer);
        tokio::pin!(read);
        assert!(poll_once(read.as_mut()).await.is_pending());
        tokio::time::sleep(BASH_REDRAW_HOLD_DEADLINE + Duration::from_millis(5)).await;
        read.await
    };
    match event {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), BASH_ERASE),
        _ => panic!("deadline must release the held erase"),
    }
    assert!(
        started.elapsed() >= BASH_REDRAW_HOLD_DEADLINE - Duration::from_millis(8),
        "deadline released too early: {:?}",
        started.elapsed()
    );
}

/// When EOF occurs during the period when waiting for the prompt to resume operation, the erase bytes are first processed, followed by an indication of completion. No read-only data is lost as a result.
///
/// @author kongweiguang
#[tokio::test]
async fn bash_probe_hold_flushes_before_eof() {
    let (mut writer, transport) = duplex(256);
    writer.write_all(BASH_ERASE).await.expect("write erase");
    drop(writer);
    let mut reader = SessionOutputReader::new(Box::pin(transport), CancellationToken::new(), false)
        .with_bash_probe(Some(BashProbeGate::bash_for_test(true)));
    let mut buffer = [0_u8; 256];
    match next_event(&mut reader, &mut buffer).await {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), BASH_ERASE),
        _ => panic!("held erase must be delivered before EOF"),
    }
    assert!(matches!(
        next_event(&mut reader, &mut buffer).await,
        ReaderEvent::End
    ));
}

/// The OSC 133 B segment that appears in the private snapshot text is not visible after filtering,
/// and cannot be terminated prematurely. Only the marker delivered after PS1 is actually recovered
/// can be considered as the prompt boundary.
///
/// @author kongweiguang
#[tokio::test]
async fn prompt_marker_inside_private_frame_does_not_close_the_batch() {
    let (mut writer, transport) = duplex(4096);
    writer.write_all(BASH_ERASE).await.expect("write erase");
    let mut reader = SessionOutputReader::new(Box::pin(transport), CancellationToken::new(), false)
        .with_bash_probe(Some(BashProbeGate::bash_for_test(true)));
    let mut buffer = [0_u8; 4096];
    let event = {
        let read = reader.read(&mut buffer);
        tokio::pin!(read);
        assert!(poll_once(read.as_mut()).await.is_pending());
        writer
            .write_all(
                b"\x1b]6977;Kerminal;1;S;nonce;bash;byte;8;5.1.0;L3RtcA==;YQ==;0\x1b]133;B\x07",
            )
            .await
            .expect("write private frame with boundary text");
        assert!(
            poll_once(read.as_mut()).await.is_pending(),
            "private payload must not close the hold"
        );
        writer
            .write_all(BASH_PROMPT_VISIBLE)
            .await
            .expect("write prompt boundary");
        read.await
    };
    match event {
        ReaderEvent::Data(output) => {
            assert_eq!(output.visible, [BASH_ERASE, BASH_PROMPT_VISIBLE].concat());
            assert_eq!(output.frames.len(), 1);
        }
        _ => panic!("real prompt boundary must close the batch"),
    }
}

/// The probes that have timed out but have not yet been cleared cannot continue to retain erased bytes in the reader, otherwise it will slow down the normal output process.
///
/// @author kongweiguang
#[tokio::test]
async fn expired_probe_does_not_hold_the_erase() {
    let (mut writer, transport) = duplex(256);
    writer.write_all(BASH_ERASE).await.expect("write erase");
    let mut reader = SessionOutputReader::new(Box::pin(transport), CancellationToken::new(), false)
        .with_bash_probe(Some(BashProbeGate::bash_with_expired_probe_for_test()));
    let mut buffer = [0_u8; 256];
    match next_event(&mut reader, &mut buffer).await {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), BASH_ERASE),
        _ => panic!("expired probe must not hold ordinary output"),
    }
}

/// When there are no ongoing probes in progress, the same erase sequences will be delivered immediately through standard output, and are not affected by any Bash batch operations.
///
/// @author kongweiguang
#[tokio::test]
async fn bash_erase_without_probe_passes_through() {
    let (mut writer, transport) = duplex(256);
    writer.write_all(BASH_ERASE).await.expect("write erase");
    let mut reader = SessionOutputReader::new(Box::pin(transport), CancellationToken::new(), false)
        .with_bash_probe(Some(BashProbeGate::bash_for_test(false)));
    let mut buffer = [0_u8; 256];
    match next_event(&mut reader, &mut buffer).await {
        ReaderEvent::Data(output) => assert_eq!(output.visible.as_slice(), BASH_ERASE),
        _ => panic!("erase without an in-flight probe must pass through"),
    }
}

/// When the device is in transit, normal output still gets delivered immediately. Only those erase sequences that have already been processed will enter the waiting state.
///
/// @author kongweiguang
#[tokio::test]
async fn ordinary_output_with_pending_probe_is_immediate() {
    let (mut writer, transport) = duplex(256);
    writer
        .write_all(b"ordinary command output")
        .await
        .expect("write output");
    let mut reader = SessionOutputReader::new(Box::pin(transport), CancellationToken::new(), false)
        .with_bash_probe(Some(BashProbeGate::bash_for_test(true)));
    let mut buffer = [0_u8; 256];
    match next_event(&mut reader, &mut buffer).await {
        ReaderEvent::Data(output) => {
            assert_eq!(output.visible.as_slice(), b"ordinary command output")
        }
        _ => panic!("ordinary output must not wait for the probe"),
    }
}

/// Cancel the test reader by returning a fixed chunk or an error, to ensure that errors, capacity issues, and cancellation paths are thoroughly covered.
struct ScriptedReader {
    chunks: VecDeque<io::Result<Vec<u8>>>,
    pending: bool,
    pending_signal: Option<oneshot::Sender<()>>,
}

impl ScriptedReader {
    /// Create a reader that returns results in order; the queue will be exhausted, indicating an EOF.
    ///
    /// @author kongweiguang
    fn new(chunks: Vec<io::Result<Vec<u8>>>) -> Self {
        Self {
            chunks: chunks.into(),
            pending: false,
            pending_signal: None,
        }
    }

    /// After the queue runs out, it remains in the Pending state and notifications are sent to the tester, simulating the situation where the real readers have no data to process during the hidden period.
    ///
    /// @author kongweiguang
    fn with_pending_after(chunks: Vec<io::Result<Vec<u8>>>, signal: oneshot::Sender<()>) -> Self {
        Self {
            chunks: chunks.into(),
            pending: true,
            pending_signal: Some(signal),
        }
    }
}

impl AsyncRead for ScriptedReader {
    /// Each time the system polls for results from the script; if the buffer becomes insufficient, the remaining bytes will be kept at the beginning of the queue.
    ///
    /// @author kongweiguang
    fn poll_read(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if let Some(chunk) = this.chunks.pop_front() {
            return match chunk {
                Ok(bytes) => {
                    let length = bytes.len().min(buffer.remaining());
                    buffer.put_slice(&bytes[..length]);
                    if length < bytes.len() {
                        this.chunks.push_front(Ok(bytes[length..].to_vec()));
                    }
                    Poll::Ready(Ok(()))
                }
                Err(error) => Poll::Ready(Err(error)),
            };
        }
        if this.pending {
            if let Some(signal) = this.pending_signal.take() {
                let _ = signal.send(());
            }
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    }
}
