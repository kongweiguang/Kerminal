//! Bounded OSC cache before all VTE parsers; when over the limit, isolates until the terminator.
//!
//! @author kongweiguang

use std::borrow::Cow;

use crate::shell_integration::MAX_OSC_BYTES;

/// ESC has been delivered downstream but `]` has not yet been delivered, avoiding the prefix of an overlong sequence being dispatched by VTE.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum State {
    #[default]
    Ground,
    Escape,
    Osc,
    Discard,
    DiscardEscape,
}

/// A single instance keeps state across chunks following the terminal session; caches no history input other than the current bounded OSC.
#[derive(Default)]
pub(crate) struct OscInputFilter {
    state: State,
    payload: Vec<u8>,
}

impl OscInputFilter {
    /// Delivers to VTE only after a valid OSC is complete; when over the limit, uses CAN to exit the Escape state that has not yet entered OSC.
    ///
    /// VTE 0.15 dispatches the prefix when it receives CAN or ESC inside an OSC, so an unconfirmed `]` and payload must not be streamed.
    /// Inserts only one CAN in the output, and it can only affect the already-delivered ESC; over-limit content is all dropped until BEL/ST.
    /// When in Ground state and the whole block has no ESC, borrows the original slice with zero allocation, avoiding meaningless copying of high-throughput text streams.
    ///
    /// @author kongweiguang
    pub(crate) fn advance<'a>(&mut self, bytes: &'a [u8]) -> Cow<'a, [u8]> {
        if self.state == State::Ground && !bytes.contains(&0x1b) {
            return Cow::Borrowed(bytes);
        }
        let mut output = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if self.state == State::Ground {
                match bytes[index..].iter().position(|&byte| byte == 0x1b) {
                    Some(offset) => {
                        let esc_index = index + offset;
                        output.extend_from_slice(&bytes[index..=esc_index]);
                        self.state = State::Escape;
                        index = esc_index + 1;
                    }
                    None => {
                        output.extend_from_slice(&bytes[index..]);
                        break;
                    }
                }
                continue;
            }
            let byte = bytes[index];
            index += 1;
            match self.state {
                State::Ground => {}
                State::Escape => match byte {
                    b']' => {
                        self.payload.clear();
                        self.state = State::Osc;
                    }
                    // VTE's Escape state executes or ignores these bytes, but still waits for the subsequent `]`.
                    0x00..=0x17 | 0x19 | 0x1b | 0x1c..=0x1f | 0x7f..=0xff => {
                        output.push(byte);
                    }
                    _ => {
                        output.push(byte);
                        self.state = State::Ground;
                    }
                },
                State::Osc => match byte {
                    0x07 | 0x18 | 0x1a | 0x1b => {
                        output.push(b']');
                        output.extend_from_slice(&self.payload);
                        output.push(byte);
                        self.payload.clear();
                        self.state = if byte == 0x1b {
                            State::Escape
                        } else {
                            State::Ground
                        };
                    }
                    _ if self.payload.len() < MAX_OSC_BYTES => self.payload.push(byte),
                    _ => {
                        self.payload.clear();
                        output.push(0x18);
                        self.state = State::Discard;
                    }
                },
                State::Discard => match byte {
                    0x07 => self.state = State::Ground,
                    0x1b => self.state = State::DiscardEscape,
                    _ => {}
                },
                State::DiscardEscape => match byte {
                    b'\\' | 0x07 => self.state = State::Ground,
                    0x1b => {}
                    _ => self.state = State::Discard,
                },
            }
        }
        Cow::Owned(output)
    }
}

#[cfg(test)]
#[path = "../tests/unit/osc_filter.rs"]
mod tests;
