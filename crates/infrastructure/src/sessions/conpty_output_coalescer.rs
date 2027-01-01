//! For Windows ConPTY, recognized remote PowerShell and Bash probes, coalesces segmented repaints while preserving the position of private frames within the batch.
//!
//! The normal output is delivered immediately. Only when the visible indicators are hidden, or when the Bash prompt line is erased due to detection, will a recovery be attempted.
//!
//! @author kongweiguang

use super::editing_runtime::BashProbeGate;
use super::zmodem_protocol::{Handshake, HandshakeDetector};
use kerminal_application::sessions::{SessionTransport, TerminalResizeCapability};
use kerminal_domain::{connections::RemoteShellDialect, sessions::SessionTarget};
use kerminal_terminal::{
    cursor_visibility::CursorVisibilityTracker,
    shell_editing::{FilteredShellEditingOutput, ShellEditingFrameFilter},
};
use std::{io, pin::Pin, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// The maximum time that can pass before the cursor is redrawn after it is hidden. In actual use, the redrawing process takes between 10 and 23 milliseconds.
pub(super) const CURSOR_HOLD_DEADLINE: Duration = Duration::from_millis(32);

/// Before the Bash read-only detection is executed, readline will erase the current prompt line. This reset occurs after the next SSH segment is received.
///
/// 32 ms is consistent with the cursor position: It covers one roundtrip transaction within the local network. Any amount exceeding this value will be rejected to prevent slowing down normal operations.
pub(super) const BASH_REDRAW_HOLD_DEADLINE: Duration = Duration::from_millis(32);

const ZMODEM_PREFIX_DEADLINE: Duration = Duration::from_millis(250);

/// Before calling the button binding function, readline erases the entire line. The actual flashing effect occurs when the erased text is displayed again, after the prompt has been restored.
const BASH_REDRAW_ERASE: &[u8] = b"\r\x1b[K";

/// The Bash hook places the OSC 133 B in the PS1 environment. Initially, a line of text is printed
/// using the label mechanism. Only after the prompt returns to normal does the label become
/// visible. The end symbol can be either BEL or ST; both indicate that the prompt is now ready for
/// interaction.
const PROMPT_BOUNDARY_PREFIX: &[u8] = b"\x1b]133;B";

/// SSH does not guarantee that all remote repaints are caused by the same message. Waiting mechanisms are only enabled for identified PowerShell commands and local ConPTY instances.
///
/// @author kongweiguang
pub(super) fn enabled(target: &SessionTarget, transport: &SessionTransport) -> bool {
    transport.control.terminal_resize_capability() == TerminalResizeCapability::WindowsConPty
        || (matches!(target, SessionTarget::Ssh(_))
            && transport.shell_dialect == RemoteShellDialect::PowerShell)
}

/// Single events can be processed in batches by the reader. Event termination will be delayed until after the cached data has been delivered.
pub(super) enum ReaderEvent {
    Data(FilteredShellEditingOutput),
    End,
    Failed(io::Error),
    Cancelled,
}

/// The packaging function for PTY readers involves organizing all real-time read operations, repaint requests, batch processing tasks, and termination signals into a single helper function.
///
/// The caller reuses the original read buffer. The filter directly appends visible bytes and
/// private frames to the same delivery batch. If an EOF, error, or cancel occurs during the holding
/// period, the system first returns the read batch and then reports the termination event,
/// maintaining the consumption order.
pub(super) struct SessionOutputReader {
    reader: Pin<Box<dyn AsyncRead + Send + 'static>>,
    cancellation: CancellationToken,
    filter: ShellEditingFrameFilter,
    tracker: Option<CursorVisibilityTracker>,
    /// The Bash detection and pacing feature is only activated if Bash is already installed in this instance, and the detection process is still ongoing. “None” means that no such processing occurs for that task.
    bash_probe: Option<BashProbeGate>,
    /// The erase sequence may be split into two reads by the transport mechanism. It is necessary to maintain a consistent progress across batches.
    erase: EraseScanner,
    terminated: Option<ReaderEvent>,
    zmodem: Option<HandshakeDetector>,
    zmodem_detected: Option<(Handshake, Vec<u8>)>,
    resumed_bytes: Vec<u8>,
}

impl SessionOutputReader {
    /// Initialize the current read state to prevent reconnection from using the private frames or cursor state of the previous transport.
    ///
    /// @author kongweiguang
    pub(super) fn new(
        reader: Pin<Box<dyn AsyncRead + Send + 'static>>,
        cancellation: CancellationToken,
        coalesce_cursor: bool,
    ) -> Self {
        Self {
            reader,
            cancellation,
            filter: ShellEditingFrameFilter::default(),
            tracker: coalesce_cursor.then(CursorVisibilityTracker::default),
            bash_probe: None,
            erase: EraseScanner::default(),
            terminated: None,
            zmodem: None,
            zmodem_detected: None,
            resumed_bytes: Vec::new(),
        }
    }

    /// Only the normal SSH client can recognize this protocol; other clients will continue to use direct communication methods.
    pub(super) fn enable_zmodem(&mut self) {
        self.zmodem = Some(HandshakeDetector::default());
    }

    /// The regular output of this batch will be delivered first, while the original bytes of the same transport will be passed to the protocol state machine.
    pub(super) fn take_zmodem(&mut self) -> Option<(Handshake, Vec<u8>)> {
        self.zmodem_detected.take()
    }

    /// The protocol drives the borrowing of the original reader; there is no second reader, and it does not go through the Shell OSC filter.
    pub(super) fn zmodem_reader(&mut self) -> &mut Pin<Box<dyn AsyncRead + Send + 'static>> {
        &mut self.reader
    }

    /// The bytes after the end of the frame are still processed through the normal filter. Any EOF or read errors are handled according to the existing procedures.
    pub(super) fn resume_zmodem(&mut self, terminal: Vec<u8>, end: Option<ReaderEvent>) {
        self.resumed_bytes = terminal;
        self.terminated = end;
    }

    /// It handles both new read blocks and the remaining data from the previous session. Continuous handshakes can still be recognized.
    fn filter_transport(&mut self, raw: &[u8], output: &mut FilteredShellEditingOutput) {
        if let Some(detector) = &mut self.zmodem {
            let detected = detector.push(raw);
            self.filter.advance_into(&detected.visible, output);
            if let Some(handshake) = detected.handshake {
                self.zmodem_detected = Some((handshake, detected.remaining));
            }
        } else {
            self.filter.advance_into(raw, output);
        }
    }

    /// Bind the Bash detection settings of the current generation. If editing capabilities are not installed, set it to “None”. The default output path remains unchanged.
    ///
    /// @author kongweiguang
    pub(super) fn with_bash_probe(mut self, gate: Option<BashProbeGate>) -> Self {
        self.bash_probe = gate;
        self
    }

    /// When EOF occurs or reading fails, the temporary storage space used by the filter should be released. Any remaining private frame fragments still need to be discarded.
    ///
    /// @author kongweiguang
    pub(super) fn finish(&mut self) -> Vec<u8> {
        if let Some(detector) = &mut self.zmodem {
            let mut output = FilteredShellEditingOutput {
                visible: Vec::new(),
                frames: Vec::new(),
                overflowed: false,
            };
            self.filter.advance_into(&detector.flush(), &mut output);
            output.visible.extend(self.filter.finish());
            return output.visible;
        }
        self.filter.finish()
    }

    /// Disables the repaint functionality for this instance, but retains the private frame filtering mechanism. This helps prevent any read operations from being discarded due to premature termination of the confirmation window.
    ///
    /// @author kongweiguang
    pub(super) fn disable_coalescing(&mut self) {
        self.tracker = None;
        self.bash_probe = None;
        self.zmodem = None;
    }

    /// First, filter out the private frames. Then, use the visible bytes to determine which parts
    /// need to be redrawn, thereby preventing any private OSC data from entering the VTE cache. The
    /// original bytes are counted towards the batch budget. Even if more private frames are
    /// received, the total time or capacity limit should not be exceeded.
    ///
    /// The deletion and restoration operations performed by Bash sensors may be delivered via SSH.
    /// These operations continue to be executed only during the transmission process, starting from
    /// the point where the deletion occurred. They are finally completed at OSC 133 B or at some
    /// absolute deadline, thereby avoiding any appearance of an empty prompt screen.
    ///
    /// @author kongweiguang
    pub(super) async fn read(&mut self, buffer: &mut [u8]) -> ReaderEvent {
        let mut output = FilteredShellEditingOutput {
            visible: Vec::new(),
            frames: Vec::new(),
            overflowed: false,
        };
        if !self.resumed_bytes.is_empty() {
            let resumed = std::mem::take(&mut self.resumed_bytes);
            self.filter_transport(&resumed, &mut output);
            return ReaderEvent::Data(output);
        }
        if let Some(event) = self.terminated.take() {
            return event;
        }
        let mut filled = 0;
        let mut cursor_deadline: Option<Instant> = None;
        let mut handshake_deadline = self
            .zmodem
            .as_ref()
            .filter(|detector| detector.has_pending())
            .map(|_| Instant::now() + ZMODEM_PREFIX_DEADLINE);
        // “None” means that there is no waiting period for the prompt to resume. “Some” indicates that the time of the first deletion is retained, and subsequent segments cannot be extended.
        let mut bash_hold: Option<BashRedrawHold> = None;
        loop {
            let deadline = match (
                cursor_deadline,
                bash_hold.as_ref().map(|hold| hold.deadline),
            ) {
                (Some(cursor), Some(bash)) => Some(cursor.min(bash)),
                (cursor, bash) => cursor.or(bash),
            };
            let hold = async move {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let terminal_event = tokio::select! {
                // When the deadline or cancelation is approaching, deliver the read bytes first to avoid prolonging the wait time for PTYs that are still readable.
                biased;
                _ = self.cancellation.cancelled() => ReaderEvent::Cancelled,
                _ = hold => return ReaderEvent::Data(output),
                _ = async {
                    if let Some(deadline) = handshake_deadline {
                        tokio::time::sleep_until(deadline).await;
                    }
                }, if handshake_deadline.is_some() => {
                    if let Some(detector) = &mut self.zmodem {
                        self.filter.advance_into(&detector.flush(), &mut output);
                    }
                    return ReaderEvent::Data(output);
                }
                result = self.reader.read(&mut buffer[filled..]) => match result {
                    Ok(0) => ReaderEvent::End,
                    Err(error) => ReaderEvent::Failed(error),
                    Ok(read) => {
                        let visible_start = output.visible.len();
                        output.visible.reserve(read);
                        let raw = &buffer[filled..filled + read];
                        self.filter_transport(raw, &mut output);
                        if self.zmodem_detected.is_some() {
                            return ReaderEvent::Data(output);
                        }
                        if self.zmodem.as_ref().is_some_and(HandshakeDetector::has_pending) {
                            handshake_deadline.get_or_insert(Instant::now() + ZMODEM_PREFIX_DEADLINE);
                        } else {
                            handshake_deadline = None;
                        }
                        filled += read;
                        let visible = &output.visible[visible_start..];
                        let cursor_change = self
                            .tracker
                            .as_mut()
                            .map(|tracker| tracker.advance(visible));
                        let cursor_should_hold = cursor_change.is_some_and(|change| {
                            change.newly_hidden || (cursor_deadline.is_some() && !change.after_visible)
                        });
                        match cursor_change {
                            // The hidden period must be cleared once the “show” operation is
                            // completed. Otherwise, it will continue to cause delays in Bash, and the
                            // same batch of data will be released prematurely, exposing the empty
                            // lines that were previously deleted.
                            Some(change) if change.after_visible => cursor_deadline = None,
                            Some(change) if change.newly_hidden => {
                                cursor_deadline
                                    .get_or_insert_with(|| Instant::now() + CURSOR_HOLD_DEADLINE);
                            }
                            _ => {}
                        }
                        let mut boundary = false;
                        if let Some(hold) = bash_hold.as_mut() {
                            boundary = hold.boundary.scan(visible);
                        } else if self.bash_probe.as_ref().is_some_and(BashProbeGate::in_flight) {
                            // Only those detections while the device is in transit deserve waiting; all other outputs are delivered immediately, just like when using the Shell interface.
                            if let Some(end) = self.erase.scan(visible) {
                                let mut scanner = PromptBoundaryScanner::default();
                                boundary = scanner.scan(&visible[end..]);
                                bash_hold = Some(BashRedrawHold {
                                    deadline: Instant::now() + BASH_REDRAW_HOLD_DEADLINE,
                                    boundary: scanner,
                                });
                            }
                        } else {
                            // When the device is not in range, the state machine is completely
                            // skipped. The erasure sequence can only occur after the probe message is
                            // sent, so skipping the current segment does not cause any loss of the
                            // actual response.
                            self.erase.reset();
                        }
                        if boundary {
                            bash_hold = None;
                        }
                        let has_room = filled < buffer.len();
                        if handshake_deadline.is_some() && output.visible.is_empty() && output.frames.is_empty() {
                            filled = 0;
                            continue;
                        }
                        if has_room && (cursor_should_hold || bash_hold.is_some()) {
                            continue;
                        }
                        return ReaderEvent::Data(output);
                    }
                },
            };
            if filled == 0 {
                return terminal_event;
            }
            self.terminated = Some(terminal_event);
            return ReaderEvent::Data(output);
        }
    }
}

/// It refers to those batches where the prompt still cannot be restored after a Bash detection and elimination operation is performed. The expiration times and boundaries related to boundary scanning are only valid for this particular read operation.
struct BashRedrawHold {
    deadline: Instant,
    boundary: PromptBoundaryScanner,
}

/// Cross-reading detection completed successfully for `\r ESC [ K`. In case of mismatch, the process resumes from the current byte, and any previously broken ESC or CSI prefixes are re-established.
#[derive(Default)]
struct EraseScanner {
    matched: usize,
}

impl EraseScanner {
    /// Returns the end position of the complete erase sequence (relative to the bytes that are currently visible). If the process is not completed, only the progress information will be retained.
    ///
    /// In the empty state, first look for `\r`; most normal outputs don’t include a newline character at the end, so it’s necessary to avoid running the entire state machine for each chunk.
    ///
    /// @author kongweiguang
    fn scan(&mut self, bytes: &[u8]) -> Option<usize> {
        let start = if self.matched == 0 {
            bytes
                .iter()
                .position(|&byte| byte == BASH_REDRAW_ERASE[0])?
        } else {
            0
        };
        for (index, &byte) in bytes.iter().enumerate().skip(start) {
            if byte == BASH_REDRAW_ERASE[self.matched] {
                self.matched += 1;
                if self.matched == BASH_REDRAW_ERASE.len() {
                    self.matched = 0;
                    return Some(index + 1);
                }
            } else {
                self.matched = if byte == BASH_REDRAW_ERASE[0] { 1 } else { 0 };
            }
        }
        None
    }

    /// When the device is not in transit, cross-batch progress data will be discarded. Any subsequent erase sequences received will no longer be concatenated with the old prefix.
    ///
    /// @author kongweiguang
    fn reset(&mut self) {
        self.matched = 0;
    }
}

/// Recognized the OSC 133 B end marker of PS1; supports BEL and ST formats. The matching state can be retained across different segments.
#[derive(Default)]
struct PromptBoundaryScanner {
    phase: BoundaryPhase,
}

#[derive(Clone, Copy)]
enum BoundaryPhase {
    Prefix(usize),
    Terminator,
    Escape,
}

impl Default for BoundaryPhase {
    /// The new Scanner starts with an empty match; `#[default]` cannot be used to mark variants that contain fields.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self::Prefix(0)
    }
}

impl PromptBoundaryScanner {
    /// Only when the end symbol is completely processed can the prompt signal be restored. Individual prefix bytes cannot be released in advance to allow for erasure operations.
    ///
    /// @author kongweiguang
    fn scan(&mut self, bytes: &[u8]) -> bool {
        for &byte in bytes {
            self.phase = match self.phase {
                BoundaryPhase::Prefix(index) if byte == PROMPT_BOUNDARY_PREFIX[index] => {
                    let next = index + 1;
                    if next == PROMPT_BOUNDARY_PREFIX.len() {
                        BoundaryPhase::Terminator
                    } else {
                        BoundaryPhase::Prefix(next)
                    }
                }
                BoundaryPhase::Terminator if byte == b'\x07' => return true,
                BoundaryPhase::Terminator if byte == b'\x1b' => BoundaryPhase::Escape,
                BoundaryPhase::Escape if byte == b'\\' => return true,
                BoundaryPhase::Escape if byte == b'\x1b' => BoundaryPhase::Escape,
                _ => restart_boundary(byte),
            };
        }
        false
    }
}

/// If the byte that causes the mismatch is an ESC character, it should be treated as the first byte of the new marker. This ensures that any subsequent repaints are not missed.
fn restart_boundary(byte: u8) -> BoundaryPhase {
    if byte == PROMPT_BOUNDARY_PREFIX[0] {
        BoundaryPhase::Prefix(1)
    } else {
        BoundaryPhase::Prefix(0)
    }
}
