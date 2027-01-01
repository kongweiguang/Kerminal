//! Bounded OSC 133/7 parsing for Shell Integration; accepts only markers and directories actually output by the same PTY.
//!
//! @author kongweiguang

/// Raw payload budget for a single OSC, shared by all VTE input and shell marker scanning.
pub(crate) const MAX_OSC_BYTES: usize = 16 * 1024;
const MAX_SHELL_MARKER_BYTES: usize = 256;

/// Standard markers by which OSC 133 proves shell prompt and command lifecycle boundaries.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellIntegrationMarker {
    PromptStart,
    PromptEnd,
    CommandStart,
    CommandFinished { exit_code: Option<i32> },
}

/// Position where a complete OSC 133 marker ends in the current read chunk; `end_offset` is an exclusive byte index.
///
/// When the sequence spans chunks, the offset still accurately points to the chunk containing the terminator, for capture to split the byte stream after termination.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ScannedShellMarker {
    pub marker: ShellIntegrationMarker,
    pub end_offset: usize,
}

/// Notifications and markers share the same scan stream; the offset is used to merge-sort with VT host events.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ScannedNotification {
    pub title: Option<String>,
    pub body: String,
    pub end_offset: usize,
}

/// Finite state machine kept across PTY read chunks, avoiding chunk boundaries cutting an OSC or copying an unbounded payload.
///
/// @author kongweiguang
#[derive(Default)]
pub(crate) struct Osc133Scanner {
    in_osc: bool,
    pending_start_escape: bool,
    pending_escape: bool,
    overflowed: bool,
    payload: Vec<u8>,
    /// Only stages the last valid directory of this scan; after it is taken, no second persistent directory state is formed.
    current_working_directory: Option<String>,
    notifications: Vec<ScannedNotification>,
}

impl Osc133Scanner {
    /// Handles OSC133 and OSC7 in one shared cross-chunk scan; cancellation or a new escape isolates the unfinished sequence and keeps the marker offset.
    ///
    /// @author kongweiguang
    pub(crate) fn advance_with_offsets(&mut self, bytes: &[u8]) -> Vec<ScannedShellMarker> {
        let mut markers = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            if !self.in_osc && !self.pending_start_escape {
                // In the ordinary output state, batch-skips consecutive bytes without ESC to improve throughput on large log streams.
                match bytes[index..].iter().position(|&byte| byte == 0x1b) {
                    Some(offset) => {
                        self.pending_start_escape = true;
                        index += offset + 1;
                    }
                    None => break,
                }
                continue;
            }
            let byte = bytes[index];
            if !self.in_osc {
                if byte == b']' {
                    self.start_osc();
                } else {
                    self.pending_start_escape = byte == 0x1b;
                }
                index += 1;
                continue;
            }

            if self.pending_escape {
                if byte == b'\\' {
                    self.finish_osc(&mut markers, index + 1);
                } else {
                    self.discard_osc();
                    match byte {
                        b']' => self.start_osc(),
                        0x1b => self.pending_start_escape = true,
                        _ => {}
                    }
                }
                index += 1;
                continue;
            }
            match byte {
                0x07 => self.finish_osc(&mut markers, index + 1),
                0x18 | 0x1a => self.discard_osc(),
                0x1b => self.pending_escape = true,
                value => self.push_payload(value),
            }
            index += 1;
        }
        markers
    }

    /// Hands a valid directory to the engine as a one-shot parse event; the scanner itself does not hold the session directory truth.
    ///
    /// @author kongweiguang
    pub(crate) fn take_current_working_directory(&mut self) -> Option<String> {
        self.current_working_directory.take()
    }

    /// Returns the notification recognized by this scan to the engine, avoiding duplicate emission across read chunks.
    ///
    /// @author kongweiguang
    pub(crate) fn take_notifications(&mut self) -> Vec<ScannedNotification> {
        std::mem::take(&mut self.notifications)
    }

    /// Starts an OSC candidate with a maximum payload after finding a complete ESC ] sequence.
    ///
    /// @author kongweiguang
    fn start_osc(&mut self) {
        self.in_osc = true;
        self.pending_start_escape = false;
        self.pending_escape = false;
        self.overflowed = false;
        self.payload.clear();
    }

    /// Bounds the memory usage of an untrusted OSC payload; when over the limit, drops until the terminator of this sequence.
    ///
    /// @author kongweiguang
    fn push_payload(&mut self, byte: u8) {
        if self.payload.len() == MAX_OSC_BYTES {
            self.overflowed = true;
            return;
        }
        if !self.overflowed {
            self.payload.push(byte);
        }
    }

    /// OSC7 only updates the pending directory event; it does not enter the OSC133 capture state machine or change command-completion semantics.
    ///
    /// @author kongweiguang
    fn finish_osc(&mut self, markers: &mut Vec<ScannedShellMarker>, end_offset: usize) {
        if !self.overflowed {
            if let Some(marker) = parse_marker(&self.payload) {
                markers.push(ScannedShellMarker { marker, end_offset });
            } else if let Some(directory) = parse_working_directory(&self.payload) {
                self.current_working_directory = Some(directory);
            } else if let Some((title, body)) = parse_notification(&self.payload) {
                self.notifications.push(ScannedNotification {
                    title,
                    body,
                    end_offset,
                });
            }
        }
        self.discard_osc();
    }

    /// An invalid or already-consumed OSC must not remain for the next sequence; an accepted directory event is kept independently.
    ///
    /// @author kongweiguang
    fn discard_osc(&mut self) {
        self.in_osc = false;
        self.pending_start_escape = false;
        self.pending_escape = false;
        self.overflowed = false;
        self.payload.clear();
    }
}

/// Accepts only two explicit notification protocols, trimming per character and removing control characters to constrain untrusted text.
///
/// @author kongweiguang
fn parse_notification(payload: &[u8]) -> Option<(Option<String>, String)> {
    let (title, body, require_body) = if let Some(message) = payload.strip_prefix(b"9;") {
        if message.starts_with(b"4;") {
            return None;
        }
        (None, message, true)
    } else {
        let fields = payload.strip_prefix(b"777;notify;")?;
        let separator = fields.iter().position(|byte| *byte == b';')?;
        let title = sanitize_notification(&fields[..separator], 128);
        (
            (!title.is_empty()).then_some(title),
            &fields[separator + 1..],
            false,
        )
    };
    let body = sanitize_notification(body, 512);
    (!require_body || !body.is_empty()).then_some((title, body))
}

/// Replaces invalid UTF-8 and limits character count; the raw OSC already has its own byte limit.
///
/// @author kongweiguang
fn sanitize_notification(bytes: &[u8], limit: usize) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .filter(|character| !character.is_control())
        .take(limit)
        .collect()
}

/// Parses the OSC 133 subtype and optional exit code from the OSC payload, ignoring other OSCs and extension fields.
///
/// @author kongweiguang
fn parse_marker(payload: &[u8]) -> Option<ShellIntegrationMarker> {
    if payload.len() > MAX_SHELL_MARKER_BYTES {
        return None;
    }
    let suffix = payload.strip_prefix(b"133;")?;
    let mut fields = suffix.split(|byte| *byte == b';');
    match fields.next()? {
        b"A" => Some(ShellIntegrationMarker::PromptStart),
        b"B" => Some(ShellIntegrationMarker::PromptEnd),
        b"C" => Some(ShellIntegrationMarker::CommandStart),
        b"D" => {
            let exit_code = fields.next().and_then(parse_exit_code);
            Some(ShellIntegrationMarker::CommandFinished { exit_code })
        }
        _ => None,
    }
}

/// Accepts only the absolute path of a file URI; authority does not participate in session routing, and illegal encoding does not override the previous valid directory.
///
/// @author kongweiguang
fn parse_working_directory(payload: &[u8]) -> Option<String> {
    let uri = payload.strip_prefix(b"7;file://")?;
    let path_start = uri.iter().position(|byte| *byte == b'/')?;
    let authority = std::str::from_utf8(&uri[..path_start]).ok()?;
    if !valid_file_authority(authority) {
        return None;
    }
    let encoded = &uri[path_start..];
    let mut decoded = Vec::with_capacity(encoded.len());
    let mut index = 0;
    while index < encoded.len() {
        let byte = encoded[index];
        if byte == b'%' {
            let high = hex_digit(*encoded.get(index + 1)?)?;
            let low = hex_digit(*encoded.get(index + 2)?)?;
            decoded.push(high * 16 + low);
            index += 3;
        } else if byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/".contains(&byte) {
            decoded.push(byte);
            index += 1;
        } else {
            return None;
        }
    }
    let path = String::from_utf8(decoded).ok()?;
    if !path.starts_with('/') || path.chars().any(char::is_control) {
        return None;
    }
    // file:///C:/... is the standard drive URI; expose a native-compatible path without
    // treating the URI authority as another host or changing the PTY's existing target.
    let bytes = path.as_bytes();
    if bytes.len() >= 4 && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' && bytes[3] == b'/' {
        Some(path[1..].to_owned())
    } else {
        Some(path)
    }
}

/// Allows an empty host, ordinary hostnames, and bracketed IPv6, but rejects ambiguities such as ports, userinfo, and URI queries.
///
/// @author kongweiguang
fn valid_file_authority(authority: &str) -> bool {
    if let Some(address) = authority
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
    {
        address.parse::<std::net::Ipv6Addr>().is_ok()
    } else {
        authority
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    }
}

/// Percent encoding must be complete and ASCII hex, forbidding replacement characters from masking bad UTF8 or a truncated path.
///
/// @author kongweiguang
fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Accepts only unsigned decimal exit status in the protocol field, rejecting overflow and injected text.
///
/// @author kongweiguang
fn parse_exit_code(value: &[u8]) -> Option<i32> {
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(value).ok()?.parse().ok()
}
