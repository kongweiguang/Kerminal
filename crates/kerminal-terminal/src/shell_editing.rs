//! Strips private edit snapshot frames before session output is split, preventing their body from entering logs and the terminal grid.
//!
//! @author kongweiguang

/// Isolates by namespace first, then the upper layer checks the version; unknown versions also cannot enter logs or the terminal grid.
pub const SHELL_EDITING_FRAME_PREFIX: &[u8] = b"\x1b]6977;Kerminal;";

/// Input, directory, and encoding costs are all bounded; an over-limit frame stays dropped until the terminator, and its latter half must not leak.
pub const MAX_SHELL_EDITING_FRAME_BYTES: usize = 128 * 1024;
/// Snapshot and appended input share the Unicode scalar limit, avoiding mistakenly rejecting multibyte characters by UTF-8 bytes.
pub const MAX_SHELL_EDITING_INPUT_CHARACTERS: usize = 4_000;
const MAX_FRAMES_PER_CHUNK: usize = 32;

/// Keeps a bounded unfinished frame only within the current reader; each reconnect must create a new filter.
#[derive(Default)]
pub struct ShellEditingFrameFilter {
    prefix_len: usize,
    in_frame: bool,
    pending_escape: bool,
    overflowed: bool,
    payload: Vec<u8>,
}

/// A private frame may contain sensitive text not yet committed, so the whole value deliberately does not implement Debug.
pub struct FilteredShellEditingOutput {
    pub visible: Vec<u8>,
    pub frames: Vec<ShellEditingFrame>,
    /// Once over the limit, the reader explicitly disables the capability; the remaining bytes of an unfinished frame cannot be treated as ordinary output.
    pub overflowed: bool,
}

/// Frame positions are expressed as visible bytes after stripping, ensuring prompt markers and snapshots are processed in original PTY order.
pub struct ShellEditingFrame {
    pub visible_offset: usize,
    pub payload: Vec<u8>,
}

/// The exact Shell kind is declared by bootstrap, not interpreting a generic POSIX dialect as a specific implementation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditingShell {
    Bash,
    Zsh,
    Fish,
    PowerShell,
}

/// Accepts only bounded messages of this version; uncommitted body and directory must not be exposed through Debug.
pub enum EditingMessage {
    Hello {
        nonce: String,
        shell: EditingShell,
        version: String,
        installed: bool,
    },
    Snapshot {
        nonce: String,
        shell: EditingShell,
        version: String,
        cwd: Option<String>,
        input: String,
        cursor: usize,
        prediction_visible: Option<bool>,
    },
    InputTooLong {
        nonce: String,
        shell: EditingShell,
        version: String,
    },
}

/// Parses a frame stripped by the private filter; any encoding error is rejected outright, without echoing the raw body.
///
/// Format is `1;H;nonce;shell;installed;version` or
/// `1;S;nonce;shell;unit;cursor;version;cwd;input;prediction`, or an over-limit response without a body
/// `1;R;nonce;shell;input_too_long;version`。
/// Text fields are transmitted as percent-encoded UTF-8 bytes; `-` means the directory is unknown.
///
/// @author kongweiguang
pub fn parse_editing_message(payload: &[u8]) -> Option<EditingMessage> {
    let text = std::str::from_utf8(payload).ok()?;
    let mut fields = text.split(';');
    if fields.next()? != "1" {
        return None;
    }
    let kind = fields.next()?;
    let nonce = fields.next()?;
    if nonce.len() != 32 || !nonce.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let shell = match fields.next()? {
        "bash" => EditingShell::Bash,
        "zsh" => EditingShell::Zsh,
        "fish" => EditingShell::Fish,
        "powershell" => EditingShell::PowerShell,
        _ => return None,
    };
    match kind {
        "H" => {
            let installed = match fields.next()? {
                "1" => true,
                "0" => false,
                _ => return None,
            };
            let version = decode_field(fields.next()?, 256)?;
            if fields.next().is_some() || version.chars().any(char::is_control) {
                return None;
            }
            Some(EditingMessage::Hello {
                nonce: nonce.to_owned(),
                shell,
                version,
                installed,
            })
        }
        "R" => {
            if fields.next()? != "input_too_long" {
                return None;
            }
            let version = decode_field(fields.next()?, 256)?;
            if fields.next().is_some() || version.chars().any(char::is_control) {
                return None;
            }
            Some(EditingMessage::InputTooLong {
                nonce: nonce.to_owned(),
                shell,
                version,
            })
        }
        "S" => {
            let unit = fields.next()?;
            let position = fields.next()?.parse::<usize>().ok()?;
            let version = decode_field(fields.next()?, 256)?;
            let cwd_field = fields.next()?;
            let cwd = if cwd_field == "-" {
                None
            } else {
                let cwd = decode_field(cwd_field, 16 * 1024)?;
                if cwd.is_empty() || cwd.chars().any(char::is_control) {
                    return None;
                }
                Some(cwd)
            };
            let input = decode_field(fields.next()?, 32 * 1024)?;
            let prediction_visible = match fields.next()? {
                "?" => None,
                "0" => Some(false),
                "1" => Some(true),
                _ => return None,
            };
            if fields.next().is_some()
                || version.chars().any(char::is_control)
                || input.chars().count() > MAX_SHELL_EDITING_INPUT_CHARACTERS
            {
                return None;
            }
            let cursor = normalize_cursor(&input, unit, position)?;
            Some(EditingMessage::Snapshot {
                nonce: nonce.to_owned(),
                shell,
                version,
                cwd,
                input,
                cursor,
                prediction_visible,
            })
        }
        _ => None,
    }
}

/// Strictly validates percent encoding and UTF-8, avoiding different encodings or semicolon escapes changing field boundaries.
///
/// @author kongweiguang
fn decode_field(field: &str, max_bytes: usize) -> Option<String> {
    let mut decoded = Vec::with_capacity(field.len().min(max_bytes));
    let bytes = field.as_bytes();
    let mut offset = 0;
    while offset < bytes.len() {
        let byte = if bytes[offset] == b'%' {
            let high = (bytes.get(offset + 1)? as &u8).to_ascii_lowercase();
            let low = (bytes.get(offset + 2)? as &u8).to_ascii_lowercase();
            offset += 3;
            hex_digit(high)? * 16 + hex_digit(low)?
        } else {
            let byte = bytes[offset];
            if !byte.is_ascii_alphanumeric() && !b"-._~/".contains(&byte) {
                return None;
            }
            offset += 1;
            byte
        };
        if decoded.len() == max_bytes {
            return None;
        }
        decoded.push(byte);
    }
    String::from_utf8(decoded).ok()
}

/// Each encoded digit allows only ASCII hex, rejecting truncation and other characters.
///
/// @author kongweiguang
fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// Accepts only complete UTF-8 byte or UTF-16 code unit boundaries, uniformly converting to Unicode scalar offsets.
///
/// @author kongweiguang
fn normalize_cursor(input: &str, unit: &str, position: usize) -> Option<usize> {
    if !matches!(unit, "byte" | "utf16" | "scalar") {
        return None;
    }
    let mut consumed = 0;
    for (index, character) in input.chars().enumerate() {
        if consumed == position {
            return Some(index);
        }
        consumed += match unit {
            "byte" => character.len_utf8(),
            "utf16" => character.len_utf16(),
            "scalar" => 1,
            _ => return None,
        };
    }
    if consumed == position {
        Some(input.chars().count())
    } else {
        None
    }
}

impl ShellEditingFrameFilter {
    /// Consumes raw reader chunks continuously; delays only the few bytes that may belong to the private prefix, not changing the rest of the order.
    ///
    /// @author kongweiguang
    pub fn advance(&mut self, bytes: &[u8]) -> FilteredShellEditingOutput {
        let mut output = FilteredShellEditingOutput {
            visible: Vec::with_capacity(bytes.len()),
            frames: Vec::new(),
            overflowed: false,
        };
        self.advance_into(bytes, &mut output);
        output
    }

    /// Appends segments to the same delivery batch, so frame offsets and the per-batch frame count limit are unaffected by the underlying read boundary.
    ///
    /// @author kongweiguang
    pub fn advance_into(&mut self, bytes: &[u8], output: &mut FilteredShellEditingOutput) {
        for &byte in bytes {
            if self.in_frame {
                let was_overflowed = self.overflowed;
                self.consume_frame_byte(byte, output.visible.len(), &mut output.frames);
                output.overflowed |= !was_overflowed && self.overflowed;
            } else {
                self.consume_visible_byte(byte, &mut output.visible);
            }
        }
    }

    /// When the prefix does not match, returns the full ordinary output; repeated ESC can immediately become the next candidate prefix.
    ///
    /// @author kongweiguang
    fn consume_visible_byte(&mut self, byte: u8, visible: &mut Vec<u8>) {
        if byte == SHELL_EDITING_FRAME_PREFIX[self.prefix_len] {
            self.prefix_len += 1;
            if self.prefix_len == SHELL_EDITING_FRAME_PREFIX.len() {
                self.prefix_len = 0;
                self.in_frame = true;
                self.pending_escape = false;
                self.overflowed = false;
                self.payload.clear();
            }
            return;
        }
        visible.extend_from_slice(&SHELL_EDITING_FRAME_PREFIX[..self.prefix_len]);
        if byte == SHELL_EDITING_FRAME_PREFIX[0] {
            self.prefix_len = 1;
        } else {
            self.prefix_len = 0;
            visible.push(byte);
        }
    }

    /// Both BEL and ST end a private frame; incomplete or illegal frame bodies always stay within the filter boundary.
    ///
    /// @author kongweiguang
    fn consume_frame_byte(
        &mut self,
        byte: u8,
        visible_offset: usize,
        frames: &mut Vec<ShellEditingFrame>,
    ) {
        if self.pending_escape {
            self.pending_escape = false;
            if byte == b'\\' {
                self.finish_frame(visible_offset, frames);
                return;
            }
            self.push_payload(0x1b);
        }
        match byte {
            0x07 => self.finish_frame(visible_offset, frames),
            0x1b => self.pending_escape = true,
            byte => self.push_payload(byte),
        }
    }

    /// After exceeding the limit, no further memory is allocated, but subsequent body is still masked until the current OSC actually ends.
    ///
    /// @author kongweiguang
    fn push_payload(&mut self, byte: u8) {
        if self.overflowed {
            return;
        }
        if self.payload.len() == MAX_SHELL_EDITING_FRAME_BYTES {
            self.overflowed = true;
            self.payload.clear();
            return;
        }
        self.payload.push(byte);
    }

    /// The number of frames per chunk is also limited, so malicious shell output cannot accumulate unlimited event objects.
    ///
    /// @author kongweiguang
    fn finish_frame(&mut self, visible_offset: usize, frames: &mut Vec<ShellEditingFrame>) {
        if !self.overflowed && frames.len() < MAX_FRAMES_PER_CHUNK {
            frames.push(ShellEditingFrame {
                visible_offset,
                payload: std::mem::take(&mut self.payload),
            });
        } else {
            self.payload.clear();
        }
        self.in_frame = false;
        self.pending_escape = false;
        self.overflowed = false;
    }

    /// On reader close, releases only an unmatched ordinary prefix; private frame fragments must not enter logs.
    ///
    /// @author kongweiguang
    pub fn finish(&mut self) -> Vec<u8> {
        let visible = if self.in_frame {
            Vec::new()
        } else {
            SHELL_EDITING_FRAME_PREFIX[..self.prefix_len].to_vec()
        };
        *self = Self::default();
        visible
    }
}
