//! 单次有界扫描追踪光标形状来源与 ConPTY 丢失鼠标模式后的窄能力协商信号。
//!
//! @author kongweiguang

const MAX_CSI_PARAMETERS: usize = 64;
const MAX_CSI_INTERMEDIATES: usize = 8;
const MAX_OSC_QUERY_BYTES: usize = 16;

/// 只在同一备用屏会话内累积 Pi 1.10.0 实测会发出的 VT 协商信号；
/// 显式 1007、显式关闭鼠标、退出备用屏或 RIS 都会撤销恢复资格，
/// 避免把普通无鼠标全屏工具的滚轮改写成 SGR。
#[derive(Default)]
struct ConPtyMouseCapability {
    alt_screen: bool,
    bracketed_paste: bool,
    kitty_keyboard_push_7: bool,
    kitty_keyboard_query: bool,
    osc4_palette_query: bool,
    explicit_alternate_scroll: bool,
    explicit_mouse_disable: bool,
}

impl ConPtyMouseCapability {
    /// 进入备用屏时开始新一段能力观察，旧会话的协商特征不能泄漏到下一个工具，
    /// 但主屏阶段显式关闭过的 1007/鼠标仍须保持用户选择。
    fn enter_alt_screen(&mut self) {
        *self = Self {
            alt_screen: true,
            explicit_alternate_scroll: self.explicit_alternate_scroll,
            explicit_mouse_disable: self.explicit_mouse_disable,
            ..Self::default()
        };
    }

    /// 退出备用屏或 RIS 同时清掉能力与显式退出标记，下次应用重新协商。
    fn clear(&mut self) {
        *self = Self::default();
    }

    /// 只有完整协商组合且未被显式关闭时才恢复隐藏鼠标滚轮。
    fn recovery_eligible(&self) -> bool {
        self.alt_screen
            && self.bracketed_paste
            && self.kitty_keyboard_push_7
            && self.kitty_keyboard_query
            && self.osc4_palette_query
            && !self.explicit_alternate_scroll
            && !self.explicit_mouse_disable
    }

    /// OSC 4 调色板查询是当前 Pi 启动主题协商的稳定可观察特征，限制恢复不代表普遍鼠标能力。
    fn observe_osc(&mut self, payload: &[u8]) {
        if self.alt_screen && is_osc4_palette_query(payload) {
            self.osc4_palette_query = true;
        }
    }
}

/// 只接受完整的 `4;<1..=3 digits>;?` 查询形态，颜色回复或普通 OSC 文本不会误匹配。
fn is_osc4_palette_query(payload: &[u8]) -> bool {
    let Some(middle) = payload
        .strip_prefix(b"4;")
        .and_then(|rest| rest.strip_suffix(b";?"))
    else {
        return false;
    };
    !middle.is_empty() && middle.len() <= 3 && middle.iter().all(u8::is_ascii_digit)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum ScanState {
    #[default]
    Ground,
    Escape,
    Csi,
    CsiIntermediate,
    Osc,
    OscEscape,
    ControlString,
    ControlStringEscape,
}

/// 有界扫描 VT 光标序列与窄能力协商，避免文本与 OSC 内容误设输入协议状态。
///
/// @author kongweiguang
#[derive(Default)]
pub(crate) struct CursorStyleTracker {
    state: ScanState,
    parameters: Vec<u8>,
    intermediates: Vec<u8>,
    overflowed: bool,
    terminal_styled: bool,
    terminal_blink_styled: bool,
    osc_query: Vec<u8>,
    osc_query_overflow: bool,
    conpty_mouse: ConPtyMouseCapability,
    screen_epoch: u64,
    screen_alt: bool,
}

impl CursorStyleTracker {
    /// 按原始字节顺序跨 PTY 分块识别光标协议及复位；序列缓冲固定有界。
    ///
    /// Ground 状态批量跳过不含 ESC 的连续字节以降低大流量扫描开销；
    /// ControlString 与 Osc 内遵守 ECMA-48 CAN/SUB 取消语义，防止畸形 DCS/OSC 吞掉后续协议追踪。
    ///
    /// @author kongweiguang
    pub(crate) fn advance(&mut self, bytes: &[u8]) {
        let mut index = 0;
        while index < bytes.len() {
            if self.state == ScanState::Ground {
                match bytes[index..].iter().position(|&byte| byte == 0x1b) {
                    Some(offset) => {
                        self.state = ScanState::Escape;
                        index += offset + 1;
                    }
                    None => break,
                }
                continue;
            }
            let byte = bytes[index];
            index += 1;
            match self.state {
                ScanState::Ground => {}
                ScanState::Escape => match byte {
                    b'[' => self.begin_csi(),
                    b']' => self.begin_osc(),
                    b'P' | b'X' | b'^' | b'_' => self.state = ScanState::ControlString,
                    b'c' => {
                        self.screen_epoch = self.screen_epoch.wrapping_add(1);
                        self.screen_alt = false;
                        self.terminal_styled = false;
                        self.terminal_blink_styled = false;
                        self.conpty_mouse.clear();
                        self.state = ScanState::Ground;
                    }
                    0x1b => self.state = ScanState::Escape,
                    _ => self.state = ScanState::Ground,
                },
                ScanState::Csi => self.advance_csi(byte, false),
                ScanState::CsiIntermediate => self.advance_csi(byte, true),
                ScanState::Osc => match byte {
                    0x07 => {
                        self.finish_osc();
                        self.state = ScanState::Ground;
                    }
                    0x18 | 0x1a => {
                        self.osc_query.clear();
                        self.osc_query_overflow = false;
                        self.state = ScanState::Ground;
                    }
                    0x1b => self.state = ScanState::OscEscape,
                    _ => {
                        if !self.osc_query_overflow && self.osc_query.len() < MAX_OSC_QUERY_BYTES {
                            self.osc_query.push(byte);
                        } else {
                            self.osc_query_overflow = true;
                        }
                    }
                },
                ScanState::OscEscape => match byte {
                    b'\\' => {
                        self.finish_osc();
                        self.state = ScanState::Ground;
                    }
                    0x18 | 0x1a => {
                        self.osc_query.clear();
                        self.osc_query_overflow = false;
                        self.state = ScanState::Ground;
                    }
                    0x1b => self.state = ScanState::OscEscape,
                    _ => self.state = ScanState::Osc,
                },
                ScanState::ControlString => match byte {
                    0x18 | 0x1a => self.state = ScanState::Ground,
                    0x1b => self.state = ScanState::ControlStringEscape,
                    _ => {}
                },
                ScanState::ControlStringEscape => match byte {
                    b'\\' | 0x18 | 0x1a => self.state = ScanState::Ground,
                    0x1b => self.state = ScanState::ControlStringEscape,
                    _ => self.state = ScanState::ControlString,
                },
            }
        }
    }

    /// 暴露终端最近一次 reset 后是否显式设置了 cursor shape。
    ///
    /// @author kongweiguang
    pub(crate) const fn is_terminal_styled(&self) -> bool {
        self.terminal_styled
    }

    /// 与形状分开追踪 DEC 模式 12；未显式指定闪烁时允许界面使用用户默认值。
    ///
    /// @author kongweiguang
    pub(crate) const fn is_terminal_blink_styled(&self) -> bool {
        self.terminal_blink_styled
    }

    /// 暴露当前备用屏会话是否满足 ConPTY 隐藏鼠标滚轮的窄能力协商组合。
    ///
    /// @author kongweiguang
    pub(crate) fn conpty_mouse_recovery(&self) -> bool {
        self.conpty_mouse.recovery_eligible()
    }

    /// 屏幕代次只随真实备用屏切换（1049）或 RIS 复位变化，不受普通输出干扰。
    ///
    /// @author kongweiguang
    pub(crate) fn screen_epoch(&self) -> u64 {
        self.screen_epoch
    }

    /// 同 session 位重连重建引擎时延续并推进屏幕代次，避免屏幕水印倒退或重复旧事件。
    ///
    /// @author kongweiguang
    pub(crate) fn restore_screen_epoch_after_reconnect(&mut self, next_epoch: u64) {
        self.screen_epoch = next_epoch;
        self.screen_alt = false;
    }

    /// 初始化一个全新 CSI 候选并清空上次有界参数缓存。
    ///
    /// @author kongweiguang
    fn begin_csi(&mut self) {
        self.parameters.clear();
        self.intermediates.clear();
        self.overflowed = false;
        self.state = ScanState::Csi;
    }

    /// 初始化 OSC 观察缓存；超长载荷只标记溢出，不做全文保存。
    ///
    /// @author kongweiguang
    fn begin_osc(&mut self) {
        self.osc_query.clear();
        self.osc_query_overflow = false;
        self.state = ScanState::Osc;
    }

    /// 仅在完整 OSC 终止后判断是否为 OSC 4 调色板查询，避免回复内容误触发能力。
    ///
    /// @author kongweiguang
    fn finish_osc(&mut self) {
        if !self.osc_query_overflow {
            self.conpty_mouse.observe_osc(&self.osc_query);
        }
        self.osc_query.clear();
        self.osc_query_overflow = false;
    }

    /// 解析 CSI 参数/中间字节直到 final，交由有界规则判断光标来源与复位。
    ///
    /// @author kongweiguang
    fn advance_csi(&mut self, byte: u8, in_intermediate: bool) {
        match byte {
            0x18 | 0x1a => self.state = ScanState::Ground,
            0x1b => self.state = ScanState::Escape,
            0x20..=0x2f if in_intermediate => {
                if self.intermediates.len() >= MAX_CSI_INTERMEDIATES {
                    self.overflowed = true;
                } else {
                    self.intermediates.push(byte);
                }
            }
            0x20..=0x2f => {
                if self.intermediates.len() >= MAX_CSI_INTERMEDIATES {
                    self.overflowed = true;
                } else {
                    self.intermediates.push(byte);
                }
                self.state = ScanState::CsiIntermediate;
            }
            0x30..=0x3f if !in_intermediate => {
                if self.parameters.len() >= MAX_CSI_PARAMETERS {
                    self.overflowed = true;
                } else {
                    self.parameters.push(byte);
                }
            }
            0x40..=0x7e => {
                self.finish_csi(byte);
                self.state = ScanState::Ground;
            }
            _ => self.state = ScanState::Ground,
        }
    }

    /// 只接受有效光标形态或 DEC 私有模式 12；重置序列恢复用户默认优先级。
    ///
    /// @author kongweiguang
    fn finish_csi(&mut self, final_byte: u8) {
        if self.overflowed {
            return;
        }

        self.observe_input_capability(final_byte);
        if final_byte == b'q'
            && self.intermediates.as_slice() == b" "
            && (self.parameters.is_empty()
                || (self.parameters.len() == 1 && (b'0'..=b'6').contains(&self.parameters[0])))
        {
            let uses_terminal_style = !self.parameters.is_empty() && self.parameters != b"0";
            self.terminal_styled = uses_terminal_style;
            self.terminal_blink_styled = uses_terminal_style;
        } else if matches!(final_byte, b'h' | b'l')
            && self.intermediates.is_empty()
            && self.parameters.first() == Some(&b'?')
            && self.parameters[1..]
                .iter()
                .all(|byte| byte.is_ascii_digit() || *byte == b';')
            && self.parameters[1..]
                .split(|byte| *byte == b';')
                .any(|value| {
                    std::str::from_utf8(value)
                        .ok()
                        .and_then(|value| value.parse::<u16>().ok())
                        == Some(12)
                })
        {
            self.terminal_blink_styled = true;
        } else if final_byte == b'p'
            && self.intermediates.as_slice() == b"!"
            && self.parameters.is_empty()
        {
            self.terminal_styled = false;
            self.terminal_blink_styled = false;
        }
    }

    /// 在已完成的 CSI 上收集窄能力组合与显式退出信号，不为鼠标问题再运行第二个 VT 解析器。
    ///
    /// @author kongweiguang
    fn observe_input_capability(&mut self, final_byte: u8) {
        if !self.intermediates.is_empty() {
            return;
        }
        if final_byte == b'u' {
            match self.parameters.as_slice() {
                b">7" => self.conpty_mouse.kitty_keyboard_push_7 = true,
                b"?" => self.conpty_mouse.kitty_keyboard_query = true,
                _ => {}
            }
            return;
        }
        if !matches!(final_byte, b'h' | b'l')
            || self.parameters.first() != Some(&b'?')
            || !self.parameters[1..]
                .iter()
                .all(|byte| byte.is_ascii_digit() || *byte == b';')
        {
            return;
        }
        for value in self.parameters[1..].split(|byte| *byte == b';') {
            let Some(mode) = std::str::from_utf8(value)
                .ok()
                .and_then(|value| value.parse::<u16>().ok())
            else {
                continue;
            };
            match (mode, final_byte) {
                // vte/Alacritty 0.26 仅实现 1049：47/1047 会被当作未知私有模式忽略，
                // DECRQM 也回报 NotSupported；扫描器不得把它们当作备用屏或协商能力信号。
                (1049, b'h') => {
                    if !self.screen_alt {
                        self.screen_epoch = self.screen_epoch.wrapping_add(1);
                        self.screen_alt = true;
                    }
                    self.conpty_mouse.enter_alt_screen();
                }
                (1049, b'l') => {
                    if self.screen_alt {
                        self.screen_epoch = self.screen_epoch.wrapping_add(1);
                        self.screen_alt = false;
                    }
                    self.conpty_mouse.clear();
                }
                (2004, b'h') => self.conpty_mouse.bracketed_paste = true,
                (2004, b'l') => self.conpty_mouse.bracketed_paste = false,
                (1007, _) => self.conpty_mouse.explicit_alternate_scroll = true,
                (1000 | 1002 | 1003 | 1006, b'l') => {
                    self.conpty_mouse.explicit_mouse_disable = true;
                }
                _ => {}
            }
        }
    }
}
