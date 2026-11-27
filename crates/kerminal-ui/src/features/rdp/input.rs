//! 不依赖 RDP 协议实现的画布坐标与键盘输入编码。
//!
//! @author kongweiguang

use gpui_kit::{Keystroke, Modifiers};

/// UI 与后续会话适配层之间的输入事件，不携带传输协议类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RdpEncodedInput {
    MouseMove {
        x: u16,
        y: u16,
    },
    MouseButton {
        button: RdpMouseButton,
        pressed: bool,
        x: u16,
        y: u16,
    },
    MouseWheel {
        horizontal: bool,
        delta_units: i16,
        x: u16,
        y: u16,
    },
    KeyScancode {
        scancode: u8,
        extended: bool,
        pressed: bool,
    },
    UnicodeChar {
        ch: char,
        pressed: bool,
    },
    ReleaseAllModifiers,
}

/// 保留前进和后退按键，交由会话适配层选择对应的扩展鼠标事件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RdpMouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// 由画布显式发起的远端系统按键，不依赖本机系统是否允许捕获原组合键。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RdpSpecialKeyCombo {
    CtrlAltDel,
    WinKey,
    AltTab,
    PrintScreen,
}

/// 按顺序按下并逆序释放所有组成键；调用方须先处理正在持有的同名修饰键。
pub(crate) fn encode_special_combo(combo: RdpSpecialKeyCombo) -> Vec<RdpEncodedInput> {
    let keys: &[(u8, bool)] = match combo {
        RdpSpecialKeyCombo::CtrlAltDel => &[(0x1d, false), (0x38, false), (0x53, true)],
        RdpSpecialKeyCombo::WinKey => &[(0x5b, true)],
        RdpSpecialKeyCombo::AltTab => &[(0x38, false), (0x0f, false)],
        RdpSpecialKeyCombo::PrintScreen => &[(0x37, true)],
    };
    keys.iter()
        .map(|&(scancode, extended)| key_event(scancode, extended, true))
        .chain(
            keys.iter()
                .rev()
                .map(|&(scancode, extended)| key_event(scancode, extended, false)),
        )
        .collect()
}

/// 记录画布与图像的同一份几何，避免绘制和指针转换使用不同的缩放参数。
#[derive(Clone, Copy, Debug)]
pub(crate) struct RdpViewportGeometry {
    container_width: f32,
    container_height: f32,
    remote_width: u16,
    remote_height: u16,
    image_bounds: (f32, f32, f32, f32),
}

impl RdpViewportGeometry {
    /// 在建立几何快照时固定画布和远端尺寸，尺寸变化时由调用方重新创建。
    pub(crate) fn new(
        container_width: f32,
        container_height: f32,
        remote_width: u16,
        remote_height: u16,
        fit: bool,
    ) -> Self {
        Self {
            container_width,
            container_height,
            remote_width,
            remote_height,
            image_bounds: Self::compute_image_bounds(
                container_width,
                container_height,
                remote_width,
                remote_height,
                fit,
            ),
        }
    }

    /// Fit 居中等比缩放；原生尺寸溢出时从左上角开始，方便逐像素平移到任意边缘。
    pub(crate) fn compute_image_bounds(
        container_width: f32,
        container_height: f32,
        remote_width: u16,
        remote_height: u16,
        fit: bool,
    ) -> (f32, f32, f32, f32) {
        if !container_width.is_finite()
            || !container_height.is_finite()
            || container_width <= 0.0
            || container_height <= 0.0
            || remote_width == 0
            || remote_height == 0
        {
            return (0.0, 0.0, 0.0, 0.0);
        }

        // 中间运算使用 f64，避免极大或极小画布使 f32 比例上溢或下溢。
        let container_width = f64::from(container_width);
        let container_height = f64::from(container_height);
        let remote_width = f64::from(remote_width);
        let remote_height = f64::from(remote_height);
        let scale = if fit {
            (container_width / remote_width).min(container_height / remote_height)
        } else {
            1.0
        };
        let width = remote_width * scale;
        let height = remote_height * scale;
        let origin_x = (container_width - width) / 2.0;
        let origin_y = (container_height - height) / 2.0;
        (
            (if fit { origin_x } else { origin_x.max(0.0) }) as f32,
            (if fit { origin_y } else { origin_y.max(0.0) }) as f32,
            width as f32,
            height as f32,
        )
    }

    /// 溢出距离以逻辑像素表示；无效几何和非有限滚动值均归零，避免绘制与命中漂移。
    pub(crate) fn clamp_native_scroll(
        container_width: f32,
        container_height: f32,
        remote_width: u16,
        remote_height: u16,
        scroll: (f32, f32),
    ) -> (f32, f32) {
        if !container_width.is_finite()
            || !container_height.is_finite()
            || container_width <= 0.0
            || container_height <= 0.0
        {
            return (0.0, 0.0);
        }
        let clamp = |value: f32, maximum: f32| {
            if value.is_finite() {
                value.clamp(0.0, maximum.max(0.0))
            } else {
                0.0
            }
        };
        (
            clamp(scroll.0, f32::from(remote_width) - container_width),
            clamp(scroll.1, f32::from(remote_height) - container_height),
        )
    }

    /// 相同的滚动几何供画面绘制和鼠标命中复用，避免任务栏与点击坐标错位。
    pub(crate) fn with_native_scroll(mut self, scroll: (f32, f32)) -> Self {
        let scroll = Self::clamp_native_scroll(
            self.container_width,
            self.container_height,
            self.remote_width,
            self.remote_height,
            scroll,
        );
        self.image_bounds.0 -= scroll.0;
        self.image_bounds.1 -= scroll.1;
        self
    }

    /// 只暴露同一快照中的绘制边界，调用方不再独立推导位置。
    pub(crate) fn image_bounds(&self) -> (f32, f32, f32, f32) {
        self.image_bounds
    }

    /// 仅转换画布内真实绘制的半开区域；先乘后除避免 1:1 整数坐标因浮点舍入偏移一像素。
    pub(crate) fn map_pointer(&self, local_x: f32, local_y: f32) -> Option<(u16, u16)> {
        let (origin_x, origin_y, width, height) = self.image_bounds;
        if !local_x.is_finite()
            || !local_y.is_finite()
            || width <= 0.0
            || height <= 0.0
            || local_x < 0.0
            || local_y < 0.0
            || local_x >= self.container_width
            || local_y >= self.container_height
        {
            return None;
        }

        let x = f64::from(local_x) - f64::from(origin_x);
        let y = f64::from(local_y) - f64::from(origin_y);
        let width = f64::from(width);
        let height = f64::from(height);
        if x < 0.0 || y < 0.0 || x >= width || y >= height {
            return None;
        }
        // f32 布局舍入可能让右下边缘恰好映射到尺寸本身，限定在最后一个真实像素。
        let remote_x = ((x * f64::from(self.remote_width) / width) as u16)
            .min(self.remote_width.saturating_sub(1));
        let remote_y = ((y * f64::from(self.remote_height) / height) as u16)
            .min(self.remote_height.saturating_sub(1));
        Some((remote_x, remote_y))
    }
}

/// 跟踪已发送的修饰键状态；GPUI 不提供可靠左右身份，因此统一使用左侧键。
#[derive(Debug, Default)]
pub(crate) struct RdpKeyboardEncoder {
    modifiers: Modifiers,
}

impl RdpKeyboardEncoder {
    /// 菜单组合键只释放自己按下的 Windows 键，避免破坏画布已经持有的修饰键。
    pub(super) fn platform_pressed(&self) -> bool {
        self.modifiers.platform
    }

    /// 将 GPUI 键名按 US 布局映射为 XT Set 1；键名不能可靠还原非 US 布局的物理位置。
    /// Windows 的 CapsLock 经修饰键变化事件报告，接线方须按锁状态变化合成一次按下和释放。
    ///
    /// Pause 需要 E1/EXTENDED1，而此阶段的事件契约只能表示 E0；返回 None 防止误发 NumLock。
    pub(crate) fn encode_key(
        &self,
        keystroke: &Keystroke,
        pressed: bool,
    ) -> Option<RdpEncodedInput> {
        let key = keystroke.key.to_ascii_lowercase();
        let (scancode, extended) = match key.as_str() {
            "escape" | "esc" => (0x01, false),
            "1" | "!" => (0x02, false),
            "2" | "@" => (0x03, false),
            "3" | "#" => (0x04, false),
            "4" | "$" => (0x05, false),
            "5" | "%" => (0x06, false),
            "6" | "^" => (0x07, false),
            "7" | "&" => (0x08, false),
            "8" | "*" => (0x09, false),
            "9" | "(" => (0x0a, false),
            "0" | ")" => (0x0b, false),
            "-" | "_" => (0x0c, false),
            "=" | "+" => (0x0d, false),
            "backspace" => (0x0e, false),
            "tab" => (0x0f, false),
            "q" => (0x10, false),
            "w" => (0x11, false),
            "e" => (0x12, false),
            "r" => (0x13, false),
            "t" => (0x14, false),
            "y" => (0x15, false),
            "u" => (0x16, false),
            "i" => (0x17, false),
            "o" => (0x18, false),
            "p" => (0x19, false),
            "[" | "{" => (0x1a, false),
            "]" | "}" => (0x1b, false),
            "enter" | "return" => (0x1c, false),
            "a" => (0x1e, false),
            "s" => (0x1f, false),
            "d" => (0x20, false),
            "f" => (0x21, false),
            "g" => (0x22, false),
            "h" => (0x23, false),
            "j" => (0x24, false),
            "k" => (0x25, false),
            "l" => (0x26, false),
            ";" | ":" => (0x27, false),
            "'" | "\"" => (0x28, false),
            "`" | "~" => (0x29, false),
            "\\" | "|" => (0x2b, false),
            "z" => (0x2c, false),
            "x" => (0x2d, false),
            "c" => (0x2e, false),
            "v" => (0x2f, false),
            "b" => (0x30, false),
            "n" => (0x31, false),
            "m" => (0x32, false),
            "," | "<" => (0x33, false),
            "." | ">" => (0x34, false),
            "/" | "?" => (0x35, false),
            "space" | " " => (0x39, false),
            "capslock" | "caps_lock" => (0x3a, false),
            "f1" => (0x3b, false),
            "f2" => (0x3c, false),
            "f3" => (0x3d, false),
            "f4" => (0x3e, false),
            "f5" => (0x3f, false),
            "f6" => (0x40, false),
            "f7" => (0x41, false),
            "f8" => (0x42, false),
            "f9" => (0x43, false),
            "f10" => (0x44, false),
            "numlock" | "num_lock" => (0x45, false),
            "scrolllock" | "scroll_lock" => (0x46, false),
            "f11" => (0x57, false),
            "f12" => (0x58, false),
            "printscreen" | "print_screen" | "print" => (0x37, true),
            "home" => (0x47, true),
            "up" | "arrowup" => (0x48, true),
            "pageup" | "page_up" => (0x49, true),
            "left" | "arrowleft" => (0x4b, true),
            "right" | "arrowright" => (0x4d, true),
            "end" => (0x4f, true),
            "down" | "arrowdown" => (0x50, true),
            "pagedown" | "page_down" => (0x51, true),
            "insert" => (0x52, true),
            "delete" => (0x53, true),
            _ => return None,
        };
        Some(key_event(scancode, extended, pressed))
    }

    /// 先释放旧键再按下新键，避免状态快照切换时意外形成额外组合键。
    pub(crate) fn encode_modifiers_changed(
        &mut self,
        new_modifiers: Modifiers,
    ) -> Vec<RdpEncodedInput> {
        let keys = [
            (self.modifiers.control, new_modifiers.control, 0x1d, false),
            (self.modifiers.alt, new_modifiers.alt, 0x38, false),
            (self.modifiers.shift, new_modifiers.shift, 0x2a, false),
            (self.modifiers.platform, new_modifiers.platform, 0x5b, true),
        ];
        let mut events = Vec::new();
        for &(old, new, scancode, extended) in keys.iter().rev() {
            if old && !new {
                events.push(key_event(scancode, extended, false));
            }
        }
        for &(old, new, scancode, extended) in &keys {
            if !old && new {
                events.push(key_event(scancode, extended, true));
            }
        }
        self.modifiers = new_modifiers;
        events
    }

    /// 焦点丢失、退出捕获或断开连接时逐个释放已发出的键，重复调用保持幂等。
    pub(crate) fn release_all_modifiers(&mut self) -> Vec<RdpEncodedInput> {
        self.encode_modifiers_changed(Modifiers::none())
    }

    /// 只发送已经提交的 Unicode 标量并成对释放；C0 控制键由独立扫描码路径处理。
    pub(crate) fn encode_ime_text(text: &str) -> Vec<RdpEncodedInput> {
        text.chars()
            .filter(|&ch| ch >= '\u{20}')
            .flat_map(|ch| {
                [
                    RdpEncodedInput::UnicodeChar { ch, pressed: true },
                    RdpEncodedInput::UnicodeChar { ch, pressed: false },
                ]
            })
            .collect()
    }

    /// 用 Ctrl+Alt+Shift+Escape 退出捕获，避免拦截仅包含这三个修饰键的远端组合。
    pub(crate) fn is_release_capture_shortcut(keystroke: &Keystroke) -> bool {
        let modifiers = keystroke.modifiers;
        modifiers.control
            && modifiers.alt
            && modifiers.shift
            && !modifiers.platform
            && !modifiers.function
            && keystroke.key.eq_ignore_ascii_case("escape")
    }
}

/// 把扩展标志与按下状态保留为独立字段，由后续适配层编码 RDP 标志位。
fn key_event(scancode: u8, extended: bool, pressed: bool) -> RdpEncodedInput {
    RdpEncodedInput::KeyScancode {
        scancode,
        extended,
        pressed,
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/rdp_input.rs"]
mod tests;
