//! 在所有 VTE 解析器之前有界缓存 OSC，超限时隔离至终止符。
//!
//! @author kongweiguang

use crate::shell_integration::MAX_OSC_BYTES;

/// ESC 已交给下游但 `]` 尚未交付，避免超长序列的前缀被 VTE 派发。
#[derive(Clone, Copy, Default)]
enum State {
    #[default]
    Ground,
    Escape,
    Osc,
    Discard,
    DiscardEscape,
}

/// 单一实例跟随终端会话跨块保留状态；除当前受界 OSC 外不缓存历史输入。
#[derive(Default)]
pub(crate) struct OscInputFilter {
    state: State,
    payload: Vec<u8>,
}

impl OscInputFilter {
    /// 合法 OSC 完整后才交付 VTE；超限时用 CAN 退出尚未进入 OSC 的 Escape 状态。
    ///
    /// VTE 0.15 会在 OSC 内收到 CAN 或 ESC 时派发前缀，因此不能把未经确认的 `]` 和载荷流式交付。
    /// 输出中只插入一个 CAN，且它只能作用于已交付的 ESC；超限内容直到 BEL/ST 全部丢弃。
    ///
    /// @author kongweiguang
    pub(crate) fn advance(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut output = Vec::with_capacity(bytes.len().min(MAX_OSC_BYTES));
        for byte in bytes.iter().copied() {
            match self.state {
                State::Ground => {
                    output.push(byte);
                    if byte == 0x1b {
                        self.state = State::Escape;
                    }
                }
                State::Escape => match byte {
                    b']' => {
                        self.payload.clear();
                        self.state = State::Osc;
                    }
                    // VTE 的 Escape 状态会执行或忽略这些字节，但仍等待后续的 `]`。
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
        output
    }
}

#[cfg(test)]
#[path = "../tests/unit/osc_filter.rs"]
mod tests;
