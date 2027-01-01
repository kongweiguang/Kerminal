//! Verified the isolation of private snapshots and one-time addition through real SessionManager readers and writers.
//!
//! @author kongweiguang

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use kerminal_application::AppResult;
use kerminal_application::sessions::logging::{
    OutputRecordResult, SessionLogState, SessionOutputRecorder,
};
use kerminal_application::sessions::{
    CreateSessionRequest, PlainTextSnapshotRequest, SessionService, SessionTransport,
    SessionTransportControl, SessionTransportFactory, SessionTransportOpenError,
    ShellEditingAvailability, ShellEditingSnapshot, ShellEditingUnavailableReason,
    TerminalCommandAvailability, TerminalCommandUnavailableReason, TerminalResizeCapability,
    UiInputProjection, UiSessionBinding, UiTerminalInputRequest,
};
use kerminal_domain::connections::RemoteShellDialect;
use kerminal_domain::identity::{HostId, PaneId, SessionId, TabId};
use kerminal_domain::sessions::{
    LocalSessionTarget, SessionExitStatus, SessionOwner, SessionTarget, SshSessionTarget,
    TerminalSize,
};
use kerminal_infrastructure::sessions::{SessionManager, SessionRuntimeConfig};
use kerminal_terminal::input::{
    InputModifiers, KeyPhase, TerminalInputEvent, TerminalKey, TerminalKeyEvent,
};
use kerminal_terminal::shell_editing::{MAX_SHELL_EDITING_FRAME_BYTES, SHELL_EDITING_FRAME_PREFIX};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf, ReadHalf, WriteHalf,
};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

const NONCE: &str = "0123456789abcdef0123456789abcdef";
const PROBE: &[u8] = b"\x1b[24;8~";
const HIDE_AND_QUERY: &[u8] = b"\x1b[?25l\x1b[6n";
const BASH_ERASE_AND_QUERY: &[u8] = b"\r\x1b[K\x1b[6n";

#[derive(Default)]
struct Recorder(StdMutex<Vec<u8>>);

#[async_trait]
impl SessionOutputRecorder for Recorder {
    /// Keep the original output to ensure that filtering occurs at the log boundary, rather than only hiding the interface text.
    ///
    /// @author kongweiguang
    fn try_record_output(&self, _: &SessionId, _: u64, bytes: &[u8]) -> OutputRecordResult {
        self.0
            .lock()
            .expect("recorder lock")
            .extend_from_slice(bytes);
        OutputRecordResult::Queued
    }

    /// The testing recorder has no background workers. When turned off, it remains in an inactive state.
    ///
    /// @author kongweiguang
    async fn finish_session(&self, _: &SessionId, _: Instant) -> AppResult<SessionLogState> {
        Ok(SessionLogState::inactive())
    }

    /// No backend resources are created, so the application can be closed without any additional waiting time.
    ///
    /// @author kongweiguang
    async fn shutdown_until(&self, _: Instant) -> AppResult<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Factory {
    peer: Mutex<Option<DuplexStream>>,
    suffix_gate: Option<Arc<SuffixGate>>,
    /// Enable the Windows CONPTY capability. This is used solely for verifying the correctness of the rules regarding reader aggregation and private frame filtering.
    conpty: bool,
    ssh_powershell: bool,
    ssh_bash: bool,
    write_gate: Option<Arc<WriteGate>>,
}

/// Let the reader generate a deterministic backpressure during the transport process, thereby distinguishing between situations where “all batches have been processed” and those where only the first segment of each batch has been processed.
#[derive(Default)]
struct WriteGate {
    blocked: AtomicBool,
    hide_read: Notify,
    waiting: Notify,
    waker: StdMutex<Option<Waker>>,
}

impl WriteGate {
    /// Remove the backpressure and wake up any suspended writers, ensuring that there are no blocked reader tasks remaining at the end of the test.
    ///
    /// @author kongweiguang
    fn release(&self) {
        self.blocked.store(false, Ordering::Release);
        if let Some(waker) = self.waker.lock().expect("gate waker").take() {
            waker.wake();
        }
    }
}

/// Only the target suffix is blocked; the probe frames still go through the real writer. This prevents any attempts to simulate impossible timing conditions by artificially blocking locks.
#[derive(Default)]
struct SuffixGate {
    blocked: AtomicBool,
    write_prefix: AtomicBool,
    fail_flush: AtomicBool,
    suffix_written: AtomicBool,
    waiting: Notify,
}

struct ObservedReader {
    inner: ReadHalf<DuplexStream>,
    gate: Option<Arc<WriteGate>>,
}

impl AsyncRead for ObservedReader {
    /// It has been confirmed that the first segment of the notification has been successfully read. Now, the test can proceed to establish the boundaries of the underlying shards before sending the recovery segment.
    ///
    /// @author kongweiguang
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let offset = buffer.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buffer);
        if matches!(result, Poll::Ready(Ok(())))
            && let Some(gate) = &self.gate
            && [HIDE_AND_QUERY, BASH_ERASE_AND_QUERY].contains(&&buffer.filled()[offset..])
        {
            gate.hide_read.notify_one();
        }
        result
    }
}

struct GatedWriter {
    inner: WriteHalf<DuplexStream>,
    suffix_gate: Option<Arc<SuffixGate>>,
    write_gate: Option<Arc<WriteGate>>,
}

impl AsyncWrite for GatedWriter {
    /// In the test mode, backpressure is created before or after the first byte, while maintaining the original FIFO order of the probe frames.
    ///
    /// @author kongweiguang
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if let Some(gate) = &self.write_gate
            && gate.blocked.load(Ordering::Acquire)
        {
            // First, save the Waker, then notify the tester. This ensures that when the backpressure is removed during testing, the writer will still be scheduled again.
            *gate.waker.lock().expect("gate waker") = Some(cx.waker().clone());
            gate.waiting.notify_one();
            return Poll::Pending;
        }
        if let Some(gate) = self.suffix_gate.clone() {
            if gate.blocked.load(Ordering::Acquire) && (bytes == b"tus" || bytes == b"us") {
                if bytes == b"tus" && gate.write_prefix.load(Ordering::Acquire) {
                    return Pin::new(&mut self.inner).poll_write(cx, &bytes[..1]);
                }
                gate.waiting.notify_one();
                return Poll::Pending;
            }
            let written = Pin::new(&mut self.inner).poll_write(cx, bytes);
            if bytes == b"tus" && matches!(&written, Poll::Ready(Ok(count)) if *count > 0) {
                gate.suffix_written.store(true, Ordering::Release);
            }
            return written;
        }
        Pin::new(&mut self.inner).poll_write(cx, bytes)
    }

    /// The “flush” failure can only be applied after certain suffixes in the test scenario. Other frames continue to use the original duplex mode.
    ///
    /// @author kongweiguang
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(gate) = &self.suffix_gate
            && gate.fail_flush.load(Ordering::Acquire)
            && gate.suffix_written.swap(false, Ordering::AcqRel)
        {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "injected suffix flush failure",
            )));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    /// Disabling this option will ensure that the original transmission method is still used, thereby preventing the test controller from having additional writers.
    ///
    /// @author kongweiguang
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[async_trait]
impl SessionTransportFactory for Factory {
    /// Use memory duplexing to preserve the actual reader/writer paths, as well as the pre-generated unique nonce values.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        _: &SessionTarget,
        _: TerminalSize,
        _: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        let (peer, server) = tokio::io::duplex(65536);
        *self.peer.lock().await = Some(peer);
        let (reader, writer) = tokio::io::split(server);
        let reader = ObservedReader {
            inner: reader,
            gate: self.write_gate.clone(),
        };
        let writer = GatedWriter {
            inner: writer,
            suffix_gate: self.suffix_gate.clone(),
            write_gate: self.write_gate.clone(),
        };
        let transport = if self.conpty {
            SessionTransport::new(reader, writer, ConPtyControl)
        } else {
            SessionTransport::new(reader, writer, Control)
        };
        Ok(transport
            .with_shell_dialect(if self.ssh_powershell {
                RemoteShellDialect::PowerShell
            } else {
                RemoteShellDialect::Posix
            })
            .with_shell_integration_enabled(true)
            .with_shell_editing_nonce(Some(NONCE.to_owned())))
    }
}

/// Declare Windows CONPTY capabilities, ensuring that real readers use local approval paths for processing; other behaviors follow the general control rules.
struct ConPtyControl;

struct Control;

#[async_trait]
impl SessionTransportControl for Control {
    /// The size of the transport component does not depend on the native window it is located in.
    ///
    /// @author kongweiguang
    async fn resize(&self, _: TerminalSize) -> AppResult<()> {
        Ok(())
    }

    /// The test controller does not hold a duplex counterpart; the counterpart must be released first for the manager to confirm that the reader has indeed exited the system.
    ///
    /// @author kongweiguang
    async fn close_until(&self, _: tokio::time::Instant) -> AppResult<()> {
        Ok(())
    }

    /// Return to the confirmed exit state, and do not consider the snapshot as a successful command execution.
    ///
    /// @author kongweiguang
    async fn wait_exit(&self) -> AppResult<SessionExitStatus> {
        Ok(SessionExitStatus {
            code: Some(0),
            signal: None,
            success: true,
        })
    }
}

#[async_trait]
impl SessionTransportControl for ConPtyControl {
    /// It declares the ability to approve local changes in conjunction with other processes, allowing the reader to follow the path of “hiding the element and waiting for it to be redrawn”.
    ///
    /// @author kongweiguang
    fn terminal_resize_capability(&self) -> TerminalResizeCapability {
        TerminalResizeCapability::WindowsConPty
    }

    /// The size of the transport component does not depend on the native window it is located in.
    ///
    /// @author kongweiguang
    async fn resize(&self, _: TerminalSize) -> AppResult<()> {
        Ok(())
    }

    /// The test controller does not hold a duplex counterpart; the counterpart must be released first for the manager to confirm that the reader has indeed exited the system.
    ///
    /// @author kongweiguang
    async fn close_until(&self, _: tokio::time::Instant) -> AppResult<()> {
        Ok(())
    }

    /// Return to the confirmed exit state, and do not consider the snapshot as a successful command execution.
    ///
    /// @author kongweiguang
    async fn wait_exit(&self) -> AppResult<SessionExitStatus> {
        Ok(SessionExitStatus {
            code: Some(0),
            signal: None,
            success: true,
        })
    }
}

/// Create a single-bound session, using small read chunks to enforce cross-package parsing and log splitting.
///
/// @author kongweiguang
async fn setup() -> (
    Arc<SessionManager>,
    Arc<Recorder>,
    UiSessionBinding,
    DuplexStream,
) {
    setup_with_suffix_gate(None).await
}

/// Only the selected tests use the suffix backpressure, while all other tests continue to use the same real reader/writer contract.
///
/// @author kongweiguang
async fn setup_with_suffix_gate(
    suffix_gate: Option<Arc<SuffixGate>>,
) -> (
    Arc<SessionManager>,
    Arc<Recorder>,
    UiSessionBinding,
    DuplexStream,
) {
    setup_with(
        Factory {
            suffix_gate,
            ..Factory::default()
        },
        7,
    )
    .await
}

/// Create real sessions using the capabilities of ConPTY and one-time writer backpressure, to verify the end-to-end connectivity of readers.
///
/// @author kongweiguang
async fn setup_redraw_transport(
    ssh_powershell: bool,
    write_gate: Arc<WriteGate>,
) -> (
    Arc<SessionManager>,
    Arc<Recorder>,
    UiSessionBinding,
    DuplexStream,
) {
    setup_with(
        Factory {
            conpty: !ssh_powershell,
            ssh_powershell,
            write_gate: Some(write_gate),
            ..Factory::default()
        },
        4096,
    )
    .await
}

/// Shared sessions are created and established during the handshake process. The caller only determines the transport capabilities, backpressure, and the maximum number of single reads.
///
/// @author kongweiguang
async fn setup_with(
    factory: Factory,
    read_chunk_bytes: usize,
) -> (
    Arc<SessionManager>,
    Arc<Recorder>,
    UiSessionBinding,
    DuplexStream,
) {
    let factory = Arc::new(factory);
    let recorder = Arc::new(Recorder::default());
    let config = SessionRuntimeConfig {
        read_chunk_bytes,
        ..SessionRuntimeConfig::default()
    };
    let manager = Arc::new(
        SessionManager::new(factory.clone(), tokio::runtime::Handle::current(), config)
            .with_output_recorder(recorder.clone()),
    );
    let owner = SessionOwner::Ui {
        tab_id: TabId::new(),
        pane_id: PaneId::new(),
    };
    let info = manager
        .create(CreateSessionRequest {
            target: if factory.ssh_powershell || factory.ssh_bash {
                SessionTarget::Ssh(SshSessionTarget {
                    host_id: HostId::new(),
                    working_directory: None,
                    command: None,
                })
            } else {
                SessionTarget::Local(LocalSessionTarget {
                    program: OsString::from("test-shell"),
                    args: Vec::new(),
                    working_directory: None,
                    environment: BTreeMap::new(),
                })
            },
            owner: owner.clone(),
            size: TerminalSize::new(80, 24, 0, 0).expect("size"),
            initial_palette: None,
        })
        .await
        .expect("session");
    let binding = UiSessionBinding {
        session_id: info.session_id,
        owner,
        session_generation: 0,
    };
    let mut peer = factory.peer.lock().await.take().expect("peer");
    let startup = format!(
        "visible-start\x1b]133;A\x07\x1b]6977;Kerminal;1;H;{NONCE};bash;1;5.2\x07\x1b]133;B\x07visible-end"
    );
    peer.write_all(startup.as_bytes()).await.expect("startup");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if manager
                .shell_editing_availability(binding.clone())
                .await
                .expect("availability")
                == ShellEditingAvailability::Available
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("handshake");
    (manager, recorder, binding, peer)
}

/// Standardize the format of protocol messages to ensure that test inputs are not treated as valid commands or used in historical records.
///
/// @author kongweiguang
fn frame(nonce: &str, encoded_input: &str, cursor: usize) -> Vec<u8> {
    format!("\x1b]6977;Kerminal;1;S;{nonce};bash;scalar;{cursor};5.2;/private/path;{encoded_input};0\x07").into_bytes()
}

/// Overlimit frames do not carry any actual data; the type and version of the Shell still need to match exactly with the results of the negotiation carried out with this connection.
///
/// @author kongweiguang
fn oversized_refusal(nonce: &str, shell: &str, version: &str) -> Vec<u8> {
    format!("\x1b]6977;Kerminal;1;R;{nonce};{shell};input_too_long;{version}\x07").into_bytes()
}

/// It has been proven that the probe only sends out negotiation messages, without including any commands or commands to be executed.
///
/// @author kongweiguang
async fn expect_probe(peer: &mut DuplexStream) {
    let mut actual = [0; 7];
    tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut actual))
        .await
        .expect("probe timeout")
        .expect("probe read");
    assert_eq!(&actual, PROBE);
}

/// Request a real snapshot and have the controlled shell return a packet frame with private text.
///
/// @author kongweiguang
async fn read_snapshot(
    manager: &Arc<SessionManager>,
    binding: &UiSessionBinding,
    peer: &mut DuplexStream,
) -> ShellEditingSnapshot {
    let manager = Arc::clone(manager);
    let binding = binding.clone();
    let request = tokio::spawn(async move {
        manager
            .request_shell_editing_snapshot(binding, CancellationToken::new())
            .await
    });
    expect_probe(peer).await;
    let frame = frame(NONCE, "git%20sta", 7);
    for chunk in frame.chunks(3) {
        peer.write_all(chunk).await.expect("frame chunk");
    }
    request.await.expect("request join").expect("snapshot")
}

/// The snapshot text and directory are neither logged nor displayed in any external terminal text; the append operation only writes the suffix once.
///
/// @author kongweiguang
#[tokio::test]
async fn private_frames_are_filtered_and_append_is_confirmed_once() {
    let (manager, recorder, binding, mut peer) = setup().await;
    let before = read_snapshot(&manager, &binding, &mut peer).await;
    assert_eq!(before.input, "git sta");
    let manager_for_append = Arc::clone(&manager);
    let append_snapshot = before.clone();
    let append = tokio::spawn(async move {
        manager_for_append
            .append_shell_editing_suffix(
                append_snapshot,
                "tus".to_owned(),
                CancellationToken::new(),
            )
            .await
    });
    expect_probe(&mut peer).await;
    peer.write_all(&frame(NONCE, "git%20sta", 7))
        .await
        .expect("revalidation");
    let mut suffix = [0; 3];
    tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut suffix))
        .await
        .expect("suffix timeout")
        .expect("suffix");
    assert_eq!(&suffix, b"tus");
    expect_probe(&mut peer).await;
    peer.write_all(&frame(NONCE, "git%20status", 10))
        .await
        .expect("readback");
    let after = append
        .await
        .expect("append join")
        .expect("confirmed append");
    assert_eq!(after.input, "git status");
    assert_eq!(
        after.context.input_generation,
        before.context.input_generation + 1
    );
    assert!(after.revision > before.revision);
    let mut extra = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut extra))
            .await
            .is_err()
    );
    let visible = manager
        .plaintext_snapshot(
            binding.session_id.clone(),
            PlainTextSnapshotRequest::default(),
        )
        .await
        .expect("snapshot")
        .text;
    let recorded =
        String::from_utf8(recorder.0.lock().expect("recorder lock").clone()).expect("utf8");
    for output in [&visible, &recorded] {
        assert!(output.contains("visible-start"));
        assert!(!output.contains("git%20sta"));
        assert!(!output.contains("/private/path"));
        assert!(!output.contains(NONCE));
    }
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// In the real ConPTY combined approval path, private frames that are hidden or repainted cannot be
/// published separately. When the writer experiences backpressure, the final snapshot must already
/// include the repainted text. Private frames do not appear in the log or as visible text.
///
/// The old wiring will be released immediately after the first delivery and will wait for the writer. Here, reading the snapshot at the backpressure point can ensure a reliable identification.
///
/// @author kongweiguang
#[tokio::test]
async fn conpty_batch_publishes_redraw_only_after_private_frame() {
    verify_redraw_transport(false).await;
}

/// Even if the same PowerShell command is repainted as an SSH message from the remote side, only the final snapshot will be published.
#[tokio::test]
async fn ssh_powershell_batch_publishes_redraw_only_after_private_frame() {
    verify_redraw_transport(true).await;
}

/// Use the same delivery assertion to verify two production entries that are enabled for batch processing, to avoid testing only policy constants.
async fn verify_redraw_transport(ssh_powershell: bool) {
    let gate = Arc::new(WriteGate::default());
    let (manager, recorder, binding, mut peer) =
        setup_redraw_transport(ssh_powershell, Arc::clone(&gate)).await;
    gate.blocked.store(true, Ordering::Release);
    // The first segment contains a cursor-based query mechanism, used to generate a response backpressure. Subsequently, private frames, repaints, and the cursor are processed.
    peer.write_all(HIDE_AND_QUERY).await.expect("hide");
    tokio::time::timeout(Duration::from_secs(2), gate.hide_read.notified())
        .await
        .expect("first transport read");
    let mut redraw = frame(NONCE, "ignored", 0);
    redraw.extend_from_slice(b"\r\nrestored\x1b[?25h");
    peer.write_all(&redraw).await.expect("frame and redraw");
    tokio::time::timeout(Duration::from_secs(2), gate.waiting.notified())
        .await
        .expect("writer backpressure");

    let text = tokio::time::timeout(
        Duration::from_secs(2),
        manager.plaintext_snapshot(
            binding.session_id.clone(),
            PlainTextSnapshotRequest::default(),
        ),
    )
    .await
    .expect("writer backpressure must not hold the snapshot lock")
    .expect("snapshot")
    .text;
    assert!(
        text.contains("restored"),
        "the whole batch must be processed before transport writes; visible text: {text:?}"
    );
    let recorded =
        String::from_utf8(recorder.0.lock().expect("recorder lock").clone()).expect("utf8");
    assert!(recorded.contains("restored"));
    assert!(!recorded.contains(NONCE));

    gate.release();
    let mut response = [0_u8; 16];
    let read = tokio::time::timeout(Duration::from_secs(2), peer.read(&mut response))
        .await
        .expect("cpr response timeout")
        .expect("cpr response");
    assert!(
        read > 0,
        "the pending parser response must still be written"
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// Let the first paragraph generate terminal query responses to block the reader: If the deletion is performed independently, the snapshot will only contain empty lines during backpressure.
///
/// @author kongweiguang
#[tokio::test]
async fn ssh_bash_probe_keeps_prompt_visible_across_transport_reads() {
    let gate = Arc::new(WriteGate::default());
    let (manager, recorder, binding, mut peer) = setup_with(
        Factory {
            ssh_bash: true,
            write_gate: Some(gate.clone()),
            ..Factory::default()
        },
        4096,
    )
    .await;
    let request = {
        let manager = manager.clone();
        let binding = binding.clone();
        tokio::spawn(async move {
            manager
                .request_shell_editing_snapshot(binding, CancellationToken::new())
                .await
        })
    };
    expect_probe(&mut peer).await;
    gate.blocked.store(true, Ordering::Release);
    peer.write_all(BASH_ERASE_AND_QUERY).await.expect("erase");
    tokio::time::timeout(Duration::from_secs(2), gate.hide_read.notified())
        .await
        .expect("erase read independently");
    let mut redraw = frame(NONCE, "a", 1);
    redraw.extend_from_slice(b"testuser@host:$ \x1b]133;B\x07a");
    peer.write_all(&redraw).await.expect("frame and redraw");
    tokio::time::timeout(Duration::from_secs(2), gate.waiting.notified())
        .await
        .expect("writer backpressure");
    let text = tokio::time::timeout(
        Duration::from_secs(2),
        manager.plaintext_snapshot(
            binding.session_id.clone(),
            PlainTextSnapshotRequest::default(),
        ),
    )
    .await
    .expect("snapshot without waiting on the writer")
    .expect("snapshot")
    .text;
    gate.release();
    assert!(text.contains("testuser@host:$ a"), "visible text: {text:?}");
    assert!(
        !recorder
            .0
            .lock()
            .expect("recorder lock")
            .windows(NONCE.len())
            .any(|value| value == NONCE.as_bytes())
    );
    assert_eq!(
        request
            .await
            .expect("request join")
            .expect("editing snapshot")
            .input,
        "a"
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// When the user cancels the operation after adding the admission but before the first byte, only
/// the current row can be read again. The original candidate cannot be automatically replayed. The
/// controlled writer ensures that it actually experiences backpressure, rather than guessing
/// whether the suffix has been delivered based on scheduling delays.
///
/// @author kongweiguang
#[tokio::test]
async fn cancelled_unwritten_append_recovers_same_prompt_without_replay() {
    let gate = Arc::new(SuffixGate::default());
    gate.blocked.store(true, Ordering::Release);
    let (manager, _recorder, binding, mut peer) =
        setup_with_suffix_gate(Some(Arc::clone(&gate))).await;
    manager
        .write_ui_input(UiTerminalInputRequest {
            binding: binding.clone(),
            expected_context: None,
            projection: UiInputProjection::Tracked,
            event: TerminalInputEvent::Text("git sta".to_owned()),
        })
        .await
        .expect("initial UI input");
    let mut typed = [0; 7];
    peer.read_exact(&mut typed).await.expect("initial input");
    assert_eq!(&typed, b"git sta");
    let before = read_snapshot(&manager, &binding, &mut peer).await;
    let initial_context = manager
        .terminal_command_context(binding.session_id.clone())
        .await
        .expect("initial context");
    let cancellation = CancellationToken::new();
    let request_cancellation = cancellation.clone();
    let cloned = Arc::clone(&manager);
    let append = tokio::spawn(async move {
        cloned
            .append_shell_editing_suffix(before.clone(), "tus".to_owned(), request_cancellation)
            .await
    });
    expect_probe(&mut peer).await;
    peer.write_all(&frame(NONCE, "git%20sta", 7))
        .await
        .expect("preflight snapshot");
    tokio::time::timeout(Duration::from_secs(2), gate.waiting.notified())
        .await
        .expect("suffix reaches zero-byte backpressure");
    cancellation.cancel();
    let error = tokio::time::timeout(Duration::from_secs(2), append)
        .await
        .expect("cancellation settles")
        .expect("join")
        .expect_err("cancelled suffix is not acknowledged");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );
    let mut unexpected = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut unexpected))
            .await
            .is_err(),
        "zero-byte cancellation must not write or replay the suffix"
    );
    assert_eq!(
        manager
            .shell_editing_availability(binding.clone())
            .await
            .expect("availability"),
        ShellEditingAvailability::Available,
        "the unchanged prompt must permit a new authenticated snapshot"
    );
    assert_eq!(
        manager
            .terminal_command_context(binding.session_id.clone())
            .await
            .expect("unconfirmed projection")
            .availability,
        TerminalCommandAvailability::Unavailable(
            TerminalCommandUnavailableReason::UiInputProjectionInvalidated
        ),
        "zero-byte recovery must not restore the old input projection"
    );
    let current = read_snapshot(&manager, &binding, &mut peer).await;
    assert_eq!(current.input, "git sta");
    assert_eq!(current.context.prompt_epoch, initial_context.prompt_epoch);
    assert_eq!(
        current.context.input_generation,
        initial_context.input_generation.wrapping_add(1),
        "input generations remain monotonic even when no bytes were written"
    );
    let current_context = manager
        .terminal_command_context(binding.session_id.clone())
        .await
        .expect("current context");
    assert_eq!(
        current_context.prompt_line_empty,
        initial_context.prompt_line_empty
    );

    // Only when the user re-selects the candidate again will it be written to the snapshot once; the recovered snapshot itself will not reuse the old candidate.
    gate.blocked.store(false, Ordering::Release);
    let cloned = Arc::clone(&manager);
    let retry = tokio::spawn(async move {
        cloned
            .append_shell_editing_suffix(current, "tus".to_owned(), CancellationToken::new())
            .await
    });
    expect_probe(&mut peer).await;
    peer.write_all(&frame(NONCE, "git%20sta", 7))
        .await
        .expect("retry preflight");
    let mut suffix = [0; 3];
    peer.read_exact(&mut suffix).await.expect("retry suffix");
    assert_eq!(&suffix, b"tus");
    expect_probe(&mut peer).await;
    peer.write_all(&frame(NONCE, "git%20status", 10))
        .await
        .expect("retry readback");
    assert_eq!(
        retry.await.expect("join").expect("retry").input,
        "git status"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut unexpected))
            .await
            .is_err()
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// Fallback should directly discard any future messages that are not valid. However, zero-byte tickets cannot be resent or reverted using the old candidates.
///
/// @author kongweiguang
#[tokio::test]
async fn dropped_unwritten_append_recovers_same_prompt_without_replay() {
    let gate = Arc::new(SuffixGate::default());
    gate.blocked.store(true, Ordering::Release);
    let (manager, _recorder, binding, mut peer) =
        setup_with_suffix_gate(Some(Arc::clone(&gate))).await;
    let before = read_snapshot(&manager, &binding, &mut peer).await;
    let original_context = before.context;
    let cloned = Arc::clone(&manager);
    let append = tokio::spawn(async move {
        cloned
            .append_shell_editing_suffix(before, "tus".to_owned(), CancellationToken::new())
            .await
    });
    expect_probe(&mut peer).await;
    peer.write_all(&frame(NONCE, "git%20sta", 7))
        .await
        .expect("preflight snapshot");
    tokio::time::timeout(Duration::from_secs(2), gate.waiting.notified())
        .await
        .expect("suffix reaches zero-byte backpressure");
    append.abort();
    assert!(
        append
            .await
            .expect_err("append task aborted")
            .is_cancelled()
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if manager
                .shell_editing_availability(binding.clone())
                .await
                .expect("availability")
                == ShellEditingAvailability::Available
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("drop cleanup restores same-prompt snapshot eligibility");
    let mut unexpected = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut unexpected))
            .await
            .is_err(),
        "drop cleanup must not write or replay the suffix"
    );
    let current = read_snapshot(&manager, &binding, &mut peer).await;
    assert_eq!(current.input, "git sta");
    assert_eq!(current.context.prompt_epoch, original_context.prompt_epoch);
    assert_eq!(
        current.context.input_generation,
        original_context.input_generation.wrapping_add(1)
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// Some suffixes have been canceled after being accepted by transport. The result must remain unknown, and zero-byte recovery cannot be performed.
///
/// @author kongweiguang
#[tokio::test]
async fn cancelled_partially_written_append_remains_unknown() {
    let gate = Arc::new(SuffixGate::default());
    gate.blocked.store(true, Ordering::Release);
    gate.write_prefix.store(true, Ordering::Release);
    let (manager, _recorder, binding, mut peer) =
        setup_with_suffix_gate(Some(Arc::clone(&gate))).await;
    let before = read_snapshot(&manager, &binding, &mut peer).await;
    let cancellation = CancellationToken::new();
    let request_cancellation = cancellation.clone();
    let cloned = Arc::clone(&manager);
    let append = tokio::spawn(async move {
        cloned
            .append_shell_editing_suffix(before, "tus".to_owned(), request_cancellation)
            .await
    });
    expect_probe(&mut peer).await;
    peer.write_all(&frame(NONCE, "git%20sta", 7))
        .await
        .expect("preflight snapshot");
    tokio::time::timeout(Duration::from_secs(2), gate.waiting.notified())
        .await
        .expect("remaining suffix reaches backpressure");
    let mut prefix = [0; 1];
    peer.read_exact(&mut prefix).await.expect("written prefix");
    assert_eq!(&prefix, b"t");
    cancellation.cancel();
    let error = append.await.expect("join").expect_err("partial suffix");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::OutcomeUnknown
    );
    assert_eq!(
        manager
            .shell_editing_availability(binding.clone())
            .await
            .expect("availability"),
        ShellEditingAvailability::Unavailable(ShellEditingUnavailableReason::PromptNotReady)
    );
    let mut unexpected = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut unexpected))
            .await
            .is_err(),
        "partial suffix must never be automatically replayed"
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// The complete suffix has reached the “transport” state, but the “flush” operation failed. Therefore, it is not possible to downgrade the confirmed failure to zero bytes and cancel the operation.
///
/// @author kongweiguang
#[tokio::test]
async fn failed_append_flush_remains_unknown() {
    let gate = Arc::new(SuffixGate::default());
    gate.fail_flush.store(true, Ordering::Release);
    let (manager, _recorder, binding, mut peer) =
        setup_with_suffix_gate(Some(Arc::clone(&gate))).await;
    let before = read_snapshot(&manager, &binding, &mut peer).await;
    let cloned = Arc::clone(&manager);
    let append = tokio::spawn(async move {
        cloned
            .append_shell_editing_suffix(before, "tus".to_owned(), CancellationToken::new())
            .await
    });
    expect_probe(&mut peer).await;
    peer.write_all(&frame(NONCE, "git%20sta", 7))
        .await
        .expect("preflight snapshot");
    let mut suffix = [0; 3];
    peer.read_exact(&mut suffix).await.expect("suffix");
    assert_eq!(&suffix, b"tus");
    let error = append.await.expect("join").expect_err("flush fails");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::OutcomeUnknown
    );
    assert_eq!(
        manager
            .shell_editing_availability(binding.clone())
            .await
            .expect("availability"),
        ShellEditingAvailability::Unavailable(ShellEditingUnavailableReason::PromptNotReady)
    );
    let mut unexpected = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut unexpected))
            .await
            .is_err(),
        "flush failure must not replay suffix or start readback"
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// The new prompt cannot be restored using the old additional credentials after cancellation. Only the subsequent new prompt can reset the context.
///
/// @author kongweiguang
#[tokio::test]
async fn unwritten_append_crossing_prompt_does_not_restore_old_context() {
    let gate = Arc::new(SuffixGate::default());
    gate.blocked.store(true, Ordering::Release);
    let (manager, _recorder, binding, mut peer) =
        setup_with_suffix_gate(Some(Arc::clone(&gate))).await;
    let before = read_snapshot(&manager, &binding, &mut peer).await;
    let original_epoch = before.context.prompt_epoch;
    let cloned = Arc::clone(&manager);
    let append = tokio::spawn(async move {
        cloned
            .append_shell_editing_suffix(before, "tus".to_owned(), CancellationToken::new())
            .await
    });
    expect_probe(&mut peer).await;
    peer.write_all(&frame(NONCE, "git%20sta", 7))
        .await
        .expect("preflight snapshot");
    tokio::time::timeout(Duration::from_secs(2), gate.waiting.notified())
        .await
        .expect("suffix reaches zero-byte backpressure");
    peer.write_all(b"\x1b]133;A\x07\x1b]133;B\x07")
        .await
        .expect("new prompt cancels old write");
    let error = append.await.expect("join").expect_err("prompt changed");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Conflict
    );
    let new_epoch = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let context = manager
                .terminal_command_context(binding.session_id.clone())
                .await
                .expect("context");
            if context.prompt_epoch > original_epoch && context.prompt_ready {
                assert_eq!(
                    context.availability,
                    TerminalCommandAvailability::Unavailable(
                        TerminalCommandUnavailableReason::ExternalInputObserved
                    )
                );
                break context.prompt_epoch;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("new prompt observed");
    assert_eq!(
        manager
            .shell_editing_availability(binding.clone())
            .await
            .expect("availability"),
        ShellEditingAvailability::Unavailable(ShellEditingUnavailableReason::PromptNotReady)
    );
    let mut unexpected = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut unexpected))
            .await
            .is_err()
    );
    peer.write_all(b"\x1b]133;A\x07\x1b]133;B\x07")
        .await
        .expect("subsequent clean prompt");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let context = manager
                .terminal_command_context(binding.session_id.clone())
                .await
                .expect("context");
            if context.prompt_epoch > new_epoch && context.prompt_ready {
                assert_eq!(context.availability, TerminalCommandAvailability::Available);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("subsequent prompt restores fresh context");
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// Frames with incorrect nonce values cannot be accepted as valid requests. Additionally, the actual content of the frame will never be disclosed, regardless of the order in which the frames are presented.
///
/// @author kongweiguang
#[tokio::test]
async fn wrong_nonce_cannot_satisfy_an_outstanding_probe() {
    let (manager, recorder, binding, mut peer) = setup().await;
    let cloned = Arc::clone(&manager);
    let request_binding = binding.clone();
    let request = tokio::spawn(async move {
        cloned
            .request_shell_editing_snapshot(request_binding, CancellationToken::new())
            .await
    });
    expect_probe(&mut peer).await;
    peer.write_all(&frame("ffffffffffffffffffffffffffffffff", "secret", 6))
        .await
        .expect("wrong nonce");
    peer.write_all(b"processed").await.expect("ordering marker");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let text = manager
                .plaintext_snapshot(
                    binding.session_id.clone(),
                    PlainTextSnapshotRequest::default(),
                )
                .await
                .expect("visible")
                .text;
            if text.contains("processed") {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reader progress");
    assert!(!request.is_finished());
    peer.write_all(&frame(NONCE, "git%20sta", 7))
        .await
        .expect("matching nonce");
    assert_eq!(
        request.await.expect("join").expect("snapshot").input,
        "git sta"
    );
    assert!(
        !String::from_utf8_lossy(&recorder.0.lock().expect("recorder lock")).contains("secret")
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// Even after the “future” is discarded, only the last response that was sent will be cleared. New requests cannot send probes to the Shell before the deadline.
///
/// @author kongweiguang
#[tokio::test]
async fn dropping_probe_drains_late_frame_before_next_request() {
    let (manager, _recorder, binding, mut peer) = setup().await;
    let cloned = Arc::clone(&manager);
    let request_binding = binding.clone();
    let request = tokio::spawn(async move {
        cloned
            .request_shell_editing_snapshot(request_binding, CancellationToken::new())
            .await
    });
    expect_probe(&mut peer).await;
    request.abort();
    let _ = request.await;
    assert_eq!(
        manager
            .shell_editing_availability(binding.clone())
            .await
            .expect("availability"),
        ShellEditingAvailability::Available
    );
    let next_manager = Arc::clone(&manager);
    let next_binding = binding.clone();
    let next = tokio::spawn(async move {
        next_manager
            .request_shell_editing_snapshot(next_binding, CancellationToken::new())
            .await
    });
    let mut extra = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut extra))
            .await
            .is_err()
    );
    peer.write_all(&frame(NONCE, "old", 3))
        .await
        .expect("late frame");
    expect_probe(&mut peer).await;
    peer.write_all(&frame(NONCE, "new", 3))
        .await
        .expect("current frame");
    assert_eq!(next.await.expect("join").expect("snapshot").input, "new");
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// When the new input causes the collaboration to be canceled, the old frames are emptied. Subsequent queries will continue to use the same transport.
///
/// @author kongweiguang
#[tokio::test]
async fn cancelled_probe_drains_late_frame_and_recovers_for_new_input() {
    let (manager, _recorder, binding, mut peer) = setup().await;
    let cancellation = CancellationToken::new();
    let cloned = Arc::clone(&manager);
    let request_binding = binding.clone();
    let request_cancel = cancellation.clone();
    let request = tokio::spawn(async move {
        cloned
            .request_shell_editing_snapshot(request_binding, request_cancel)
            .await
    });
    expect_probe(&mut peer).await;
    cancellation.cancel();
    assert!(request.await.expect("join").is_err());

    let cloned = Arc::clone(&manager);
    let request_binding = binding.clone();
    let next = tokio::spawn(async move {
        cloned
            .request_shell_editing_snapshot(request_binding, CancellationToken::new())
            .await
    });
    let mut extra = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut extra))
            .await
            .is_err()
    );
    peer.write_all(&frame(NONCE, "stale", 5))
        .await
        .expect("drain old frame");
    expect_probe(&mut peer).await;
    peer.write_all(&frame(NONCE, "current", 7))
        .await
        .expect("current frame");
    assert_eq!(
        next.await.expect("join").expect("snapshot").input,
        "current"
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// The ability must be disabled after a probe is sent but never responds, and late frames cannot be allocated to new requests.
///
/// @author kongweiguang
#[tokio::test]
async fn cancelled_probe_without_a_response_eventually_disables_transport() {
    let (manager, _recorder, binding, mut peer) = setup().await;
    let cancellation = CancellationToken::new();
    let cloned = Arc::clone(&manager);
    let request_binding = binding.clone();
    let request_cancel = cancellation.clone();
    let request = tokio::spawn(async move {
        cloned
            .request_shell_editing_snapshot(request_binding, request_cancel)
            .await
    });
    expect_probe(&mut peer).await;
    cancellation.cancel();
    assert!(request.await.expect("join").is_err());
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if manager
                .shell_editing_availability(binding.clone())
                .await
                .expect("availability")
                == ShellEditingAvailability::Unavailable(
                    ShellEditingUnavailableReason::ProbeTimedOut,
                )
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("abandoned probe timeout");
    assert!(
        manager
            .request_shell_editing_snapshot(binding.clone(), CancellationToken::new())
            .await
            .is_err()
    );
    let mut extra = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut extra))
            .await
            .is_err()
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// Only the enhanced functionality related to private frames is disabled when the limit is exceeded. The actual content remains in the log, and input via ordinary terminals continues to work as usual.
///
/// @author kongweiguang
#[tokio::test]
async fn oversized_private_frame_disables_only_the_editing_capability() {
    let (manager, recorder, binding, mut peer) = setup().await;
    let mut oversized = SHELL_EDITING_FRAME_PREFIX.to_vec();
    oversized.extend(std::iter::repeat_n(b'x', MAX_SHELL_EDITING_FRAME_BYTES + 1));
    oversized.extend_from_slice(b"\x07after-overflow");
    tokio::time::timeout(Duration::from_secs(10), peer.write_all(&oversized))
        .await
        .expect("oversized frame timeout")
        .expect("oversized frame");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if manager
                .shell_editing_availability(binding.clone())
                .await
                .expect("availability")
                == ShellEditingAvailability::Unavailable(
                    ShellEditingUnavailableReason::SessionChanged,
                )
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("overflow invalidation");
    assert!(!String::from_utf8_lossy(&recorder.0.lock().expect("recorder lock")).contains("xxxxx"));
    manager
        .write(binding.session_id.clone(), b"x".to_vec())
        .await
        .expect("ordinary input");
    let mut input = [0; 1];
    peer.read_exact(&mut input).await.expect("input byte");
    assert_eq!(&input, b"x");
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// After changes are made to the UI input for the same prompt, the old frame will be consumed. This allows the next detection to use the new version of the input data.
///
/// @author kongweiguang
#[tokio::test]
async fn ui_edit_during_probe_discards_old_frame_and_allows_retry() {
    let (manager, _recorder, binding, mut peer) = setup().await;
    let cloned = Arc::clone(&manager);
    let request_binding = binding.clone();
    let request = tokio::spawn(async move {
        cloned
            .request_shell_editing_snapshot(request_binding, CancellationToken::new())
            .await
    });
    expect_probe(&mut peer).await;
    manager
        .write_ui_input(UiTerminalInputRequest {
            binding: binding.clone(),
            expected_context: None,
            projection: UiInputProjection::Tracked,
            event: TerminalInputEvent::Text("x".to_owned()),
        })
        .await
        .expect("UI input");
    let mut input = [0; 1];
    peer.read_exact(&mut input).await.expect("input byte");
    assert_eq!(&input, b"x");
    peer.write_all(&frame(NONCE, "old", 3))
        .await
        .expect("stale frame");
    assert!(request.await.expect("join").is_err());
    let snapshot = read_snapshot(&manager, &binding, &mut peer).await;
    assert_eq!(snapshot.input, "git sta");
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// After the version is changed, the old responses must be consumed but cannot be delivered. External inputs still prevent the creation of new detections.
///
/// @author kongweiguang
#[tokio::test]
async fn intervening_input_rejects_snapshot_and_prevents_replay() {
    let (manager, recorder, binding, mut peer) = setup().await;
    let cancel = CancellationToken::new();
    let cloned = Arc::clone(&manager);
    let request_binding = binding.clone();
    let request_cancel = cancel.clone();
    let request = tokio::spawn(async move {
        cloned
            .request_shell_editing_snapshot(request_binding, request_cancel)
            .await
    });
    expect_probe(&mut peer).await;
    manager
        .write(binding.session_id.clone(), b"x".to_vec())
        .await
        .expect("external input");
    let mut input = [0; 1];
    peer.read_exact(&mut input).await.expect("input");
    assert_eq!(&input, b"x");
    peer.write_all(&frame(NONCE, "old%20secret", 10))
        .await
        .expect("stale frame");
    peer.write_all(b"after-stale")
        .await
        .expect("progress marker");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let text = manager
                .plaintext_snapshot(
                    binding.session_id.clone(),
                    PlainTextSnapshotRequest::default(),
                )
                .await
                .expect("visible")
                .text;
            if text.contains("after-stale") {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reader progress");
    assert!(request.await.expect("join").is_err());
    assert_eq!(
        manager
            .shell_editing_availability(binding.clone())
            .await
            .expect("availability"),
        ShellEditingAvailability::Unavailable(ShellEditingUnavailableReason::PromptNotReady)
    );
    assert!(
        !String::from_utf8_lossy(&recorder.0.lock().expect("recorder lock"))
            .contains("old%20secret")
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// The UI paste function only works for projected images. Real snapshots can be restored without changing the input generation. This is a recommended approach.
///
/// @author kongweiguang
#[tokio::test]
async fn shell_snapshot_recovers_invalidated_ui_projection_without_changing_version() {
    let (manager, _recorder, binding, mut peer) = setup().await;
    let invalidated = manager
        .write_ui_input(UiTerminalInputRequest {
            binding: binding.clone(),
            expected_context: None,
            projection: UiInputProjection::Invalidates,
            event: TerminalInputEvent::Paste("git sta".to_owned()),
        })
        .await
        .expect("UI paste");
    assert_eq!(
        invalidated.availability,
        TerminalCommandAvailability::Unavailable(
            TerminalCommandUnavailableReason::UiInputProjectionInvalidated
        )
    );
    let mut pasted = [0; 7];
    peer.read_exact(&mut pasted).await.expect("paste bytes");
    assert_eq!(&pasted, b"git sta");
    let snapshot = read_snapshot(&manager, &binding, &mut peer).await;
    let restored = manager
        .terminal_command_context(binding.session_id.clone())
        .await
        .expect("context");
    assert_eq!(snapshot.context, invalidated.version());
    assert_eq!(restored.version(), invalidated.version());
    assert_eq!(
        restored.availability,
        TerminalCommandAvailability::Available
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// Already submitted. “Enter” will take precedence over the old projection failure status. It is not allowed to inject any detection keys into the command execution window.
///
/// @author kongweiguang
#[tokio::test]
async fn submitted_prompt_cannot_be_recovered_from_invalidated_projection() {
    let (manager, _recorder, binding, mut peer) = setup().await;
    manager
        .write_ui_input(UiTerminalInputRequest {
            binding: binding.clone(),
            expected_context: None,
            projection: UiInputProjection::Invalidates,
            event: TerminalInputEvent::Paste("x".to_owned()),
        })
        .await
        .expect("paste");
    let submitted = manager
        .write_ui_input(UiTerminalInputRequest {
            binding: binding.clone(),
            expected_context: None,
            projection: UiInputProjection::Tracked,
            event: TerminalInputEvent::Key(TerminalKeyEvent {
                key: TerminalKey::Enter,
                phase: KeyPhase::Press,
                modifiers: InputModifiers::default(),
            }),
        })
        .await
        .expect("enter");
    assert_eq!(
        submitted.availability,
        TerminalCommandAvailability::Unavailable(TerminalCommandUnavailableReason::PromptNotReady)
    );
    let mut written = [0; 2];
    peer.read_exact(&mut written).await.expect("input bytes");
    assert_eq!(&written, b"x\r");
    assert!(
        manager
            .request_shell_editing_snapshot(binding.clone(), CancellationToken::new())
            .await
            .is_err()
    );
    let mut extra = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut extra))
            .await
            .is_err()
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// When the directory changes after an addition is performed, any already written facts will be retained, but the reporting results remain unknown. In such cases, no re-sending of the files is carried out.
///
/// @author kongweiguang
#[tokio::test]
async fn append_readback_with_changed_directory_is_outcome_unknown() {
    let (manager, _recorder, binding, mut peer) = setup().await;
    let before = read_snapshot(&manager, &binding, &mut peer).await;
    let cloned = Arc::clone(&manager);
    let append = tokio::spawn(async move {
        cloned
            .append_shell_editing_suffix(before, "tus".to_owned(), CancellationToken::new())
            .await
    });
    expect_probe(&mut peer).await;
    peer.write_all(&frame(NONCE, "git%20sta", 7))
        .await
        .expect("revalidation");
    let mut suffix = [0; 3];
    peer.read_exact(&mut suffix).await.expect("suffix");
    assert_eq!(&suffix, b"tus");
    expect_probe(&mut peer).await;
    let changed = String::from_utf8(frame(NONCE, "git%20status", 10))
        .expect("frame utf8")
        .replace("/private/path", "/private/changed");
    peer.write_all(changed.as_bytes()).await.expect("readback");
    assert_eq!(
        append
            .await
            .expect("join")
            .expect_err("changed directory")
            .public_code(),
        kerminal_application::PublicErrorCode::OutcomeUnknown
    );
    let mut extra = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut extra))
            .await
            .is_err()
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// Subdomains containing control characters or exceeding any size limit will be directly rejected before the detection and writer admission process.
///
/// @author kongweiguang
#[tokio::test]
async fn invalid_suffix_is_rejected_before_any_additional_wire_write() {
    let (manager, _recorder, binding, mut peer) = setup().await;
    let before = read_snapshot(&manager, &binding, &mut peer).await;
    for suffix in ["x\n".to_owned(), "😀".repeat(1_025), "x".repeat(3_994)] {
        assert!(
            manager
                .append_shell_editing_suffix(before.clone(), suffix, CancellationToken::new())
                .await
                .is_err()
        );
    }
    let mut extra = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut extra))
            .await
            .is_err()
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// The upper limit for usage includes boundary-based calculations: Multi-byte suffixes are measured on a byte-by-byte basis, while complete inputs are measured using Unicode scalars.
///
/// @author kongweiguang
#[tokio::test]
async fn append_accepts_exact_character_and_byte_limits() {
    for (suffix, encoded_suffix) in [
        ("x".repeat(3_993), "x".repeat(3_993)),
        ("😀".repeat(1_024), "%F0%9F%98%80".repeat(1_024)),
    ] {
        let (manager, _recorder, binding, mut peer) = setup().await;
        let before = read_snapshot(&manager, &binding, &mut peer).await;
        let cloned = Arc::clone(&manager);
        let expected_suffix = suffix.clone();
        let append = tokio::spawn(async move {
            cloned
                .append_shell_editing_suffix(before, suffix, CancellationToken::new())
                .await
        });
        expect_probe(&mut peer).await;
        peer.write_all(&frame(NONCE, "git%20sta", 7))
            .await
            .expect("revalidation");
        let mut written = vec![0; expected_suffix.len()];
        tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut written))
            .await
            .expect("suffix timeout")
            .expect("suffix");
        assert_eq!(written, expected_suffix.as_bytes());
        expect_probe(&mut peer).await;
        peer.write_all(&frame(
            NONCE,
            &format!("git%20sta{encoded_suffix}"),
            7 + expected_suffix.chars().count(),
        ))
        .await
        .expect("readback");
        assert_eq!(
            append.await.expect("join").expect("confirmed append").input,
            format!("git sta{expected_suffix}")
        );
        drop(peer);
        manager.close(binding.session_id).await.expect("close");
    }
}

/// The text that exceeds the upper limit can still be read. If the request exceeds the limit, only the current request will be terminated, and the connection will immediately resume after the limit is reached.
///
/// @author kongweiguang
#[tokio::test]
async fn oversized_refusal_recovers_in_same_session_after_shorter_input() {
    let (manager, recorder, binding, mut peer) = setup().await;
    let cloned = Arc::clone(&manager);
    let requested_binding = binding.clone();
    let maximum = tokio::spawn(async move {
        cloned
            .request_shell_editing_snapshot(requested_binding, CancellationToken::new())
            .await
    });
    expect_probe(&mut peer).await;
    peer.write_all(&frame(NONCE, &"x".repeat(4_000), 4_000))
        .await
        .expect("maximum snapshot");
    assert_eq!(
        maximum.await.expect("join").expect("snapshot").input.len(),
        4_000
    );

    // 4001 and 8001 are reported as exceeding the limit by Shell. The text portion of the message is not repeated for private frames.
    for _length in [4_001, 8_001] {
        let cloned = Arc::clone(&manager);
        let requested_binding = binding.clone();
        let request = tokio::spawn(async move {
            cloned
                .request_shell_editing_snapshot(requested_binding, CancellationToken::new())
                .await
        });
        expect_probe(&mut peer).await;
        peer.write_all(&oversized_refusal(NONCE, "bash", "5.2"))
            .await
            .expect("oversized refusal");
        let error = tokio::time::timeout(Duration::from_secs(1), request)
            .await
            .expect("refusal must settle before probe timeout")
            .expect("join")
            .expect_err("oversized input is not a snapshot");
        assert_eq!(
            error.public_code(),
            kerminal_application::PublicErrorCode::Invalid
        );
        assert_eq!(
            manager
                .shell_editing_availability(binding.clone())
                .await
                .expect("availability"),
            ShellEditingAvailability::Available
        );
    }

    assert_eq!(
        read_snapshot(&manager, &binding, &mut peer).await.input,
        "git sta"
    );
    let recorded = String::from_utf8_lossy(&recorder.0.lock().expect("recorder lock")).into_owned();
    assert!(!recorded.contains("input_too_long"));
    assert!(!recorded.contains(&"x".repeat(100)));
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// Invalid nonce, Shell, or version rejection frames cannot take over the current request; valid frames can still return the original snapshot.
///
/// @author kongweiguang
#[tokio::test]
async fn forged_oversized_refusals_cannot_settle_pending_probe() {
    let (manager, _recorder, binding, mut peer) = setup().await;
    let cloned = Arc::clone(&manager);
    let requested_binding = binding.clone();
    let request = tokio::spawn(async move {
        cloned
            .request_shell_editing_snapshot(requested_binding, CancellationToken::new())
            .await
    });
    expect_probe(&mut peer).await;
    for (nonce, shell, version) in [
        ("ffffffffffffffffffffffffffffffff", "bash", "5.2"),
        (NONCE, "zsh", "5.2"),
        (NONCE, "bash", "5.3"),
    ] {
        peer.write_all(&oversized_refusal(nonce, shell, version))
            .await
            .expect("forged refusal");
    }
    peer.write_all(&frame(NONCE, "git%20sta", 7))
        .await
        .expect("valid frame");
    assert_eq!(
        request.await.expect("join").expect("snapshot").input,
        "git sta"
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// Before accepting any suggestions, it’s important to ensure that no excessive amounts of data are transmitted. Additionally, false positives that haven’t been sent should not be treated as unknown results.
///
/// @author kongweiguang
#[tokio::test]
async fn oversized_refusal_before_append_does_not_write_or_poison_session() {
    let (manager, _recorder, binding, mut peer) = setup().await;
    let before = read_snapshot(&manager, &binding, &mut peer).await;
    let cloned = Arc::clone(&manager);
    let append = tokio::spawn(async move {
        cloned
            .append_shell_editing_suffix(before, "tus".to_owned(), CancellationToken::new())
            .await
    });
    expect_probe(&mut peer).await;
    peer.write_all(&oversized_refusal(NONCE, "bash", "5.2"))
        .await
        .expect("oversized refusal");
    let error = tokio::time::timeout(Duration::from_secs(1), append)
        .await
        .expect("refusal must settle before probe timeout")
        .expect("join")
        .expect_err("preflight refused");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Invalid
    );
    let mut extra = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut extra))
            .await
            .is_err()
    );
    assert_eq!(
        read_snapshot(&manager, &binding, &mut peer).await.input,
        "git sta"
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// The old detectors that are canceled will still be emptied first, and their excessive responses cannot be passed on to new requests or occupy slots permanently.
///
/// @author kongweiguang
#[tokio::test]
async fn cancelled_oversized_refusal_drains_before_next_probe() {
    let (manager, _recorder, binding, mut peer) = setup().await;
    let cancellation = CancellationToken::new();
    let cloned = Arc::clone(&manager);
    let requested_binding = binding.clone();
    let request_cancellation = cancellation.clone();
    let old = tokio::spawn(async move {
        cloned
            .request_shell_editing_snapshot(requested_binding, request_cancellation)
            .await
    });
    expect_probe(&mut peer).await;
    cancellation.cancel();
    assert!(old.await.expect("join").is_err());

    let cloned = Arc::clone(&manager);
    let requested_binding = binding.clone();
    let next = tokio::spawn(async move {
        cloned
            .request_shell_editing_snapshot(requested_binding, CancellationToken::new())
            .await
    });
    let mut extra = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut extra))
            .await
            .is_err()
    );
    peer.write_all(&oversized_refusal(NONCE, "bash", "5.2"))
        .await
        .expect("late oversized refusal");
    expect_probe(&mut peer).await;
    peer.write_all(&frame(NONCE, "git%20sta", 7))
        .await
        .expect("next snapshot");
    assert_eq!(
        next.await.expect("join").expect("snapshot").input,
        "git sta"
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}

/// When the read-back is rejected after the suffix has been written, an unknown result must be reported. No bytes that have already been sent should be replayed.
///
/// @author kongweiguang
#[tokio::test]
async fn oversized_refusal_after_append_is_unknown_and_never_replayed() {
    let (manager, _recorder, binding, mut peer) = setup().await;
    let before = read_snapshot(&manager, &binding, &mut peer).await;
    let cloned = Arc::clone(&manager);
    let append = tokio::spawn(async move {
        cloned
            .append_shell_editing_suffix(before, "tus".to_owned(), CancellationToken::new())
            .await
    });
    expect_probe(&mut peer).await;
    peer.write_all(&frame(NONCE, "git%20sta", 7))
        .await
        .expect("preflight snapshot");
    let mut suffix = [0; 3];
    peer.read_exact(&mut suffix).await.expect("suffix");
    assert_eq!(&suffix, b"tus");
    expect_probe(&mut peer).await;
    peer.write_all(&oversized_refusal(NONCE, "bash", "5.2"))
        .await
        .expect("oversized readback");
    let error = tokio::time::timeout(Duration::from_secs(1), append)
        .await
        .expect("refusal must settle before probe timeout")
        .expect("join")
        .expect_err("readback refused");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::OutcomeUnknown
    );
    let mut extra = [0; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(40), peer.read(&mut extra))
            .await
            .is_err()
    );
    assert_eq!(
        read_snapshot(&manager, &binding, &mut peer).await.input,
        "git sta"
    );
    drop(peer);
    manager.close(binding.session_id).await.expect("close");
}
