//! Canvas coordinates and keyboard input encoding independent of the RDP protocol implementation.
//!
//! @author kongweiguang

use gpui_kit::{Keystroke, Modifiers};

/// Input events between the UI and the later session adaptation layer, carrying no transport protocol types.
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

/// Forward and Back buttons are preserved for the session adaptation layer to select the corresponding extended mouse events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RdpMouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Remote system keys explicitly initiated by the canvas, independent of whether the local system allows capturing the original combination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RdpSpecialKeyCombo {
    CtrlAltDel,
    WinKey,
    AltTab,
    PrintScreen,
}

/// Presses all constituent keys in order and releases them in reverse; the caller must handle same-named modifiers already held first.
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

/// Records one shared geometry for canvas and image, so painting and pointer conversion never use different scale parameters.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RdpViewportGeometry {
    container_width: f32,
    container_height: f32,
    remote_width: u16,
    remote_height: u16,
    image_bounds: (f32, f32, f32, f32),
}

impl RdpViewportGeometry {
    /// Canvas and remote dimensions are fixed when the geometry snapshot is built; the caller recreates it on size changes.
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

    /// Fit scales proportionally centered; native size overflow starts at the top-left corner for pixel-exact panning to any edge.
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

        // Intermediate arithmetic uses f64, avoiding f32 scale overflow or underflow on extremely large or small canvases.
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

    /// Overflow distances are expressed in logical pixels; invalid geometry and non-finite scroll values are zeroed, avoiding paint/hit-test drift.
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

    /// The same scroll geometry is reused for painting and mouse hit-testing, avoiding taskbar and click coordinate misalignment.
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

    /// Only exposes paint bounds from the same snapshot; callers no longer derive positions independently.
    pub(crate) fn image_bounds(&self) -> (f32, f32, f32, f32) {
        self.image_bounds
    }

    /// Converts only the half-open region actually painted inside the canvas; multiply before divide so 1:1 integer coordinates never drift a pixel from float rounding.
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
        // f32 layout rounding can map the bottom-right edge exactly onto the size itself; clamp to the last real pixel.
        let remote_x = ((x * f64::from(self.remote_width) / width) as u16)
            .min(self.remote_width.saturating_sub(1));
        let remote_y = ((y * f64::from(self.remote_height) / height) as u16)
            .min(self.remote_height.saturating_sub(1));
        Some((remote_x, remote_y))
    }
}

/// Tracks the state of sent modifiers; GPUI provides no reliable left/right identity, so left-side keys are used uniformly.
#[derive(Debug, Default)]
pub(crate) struct RdpKeyboardEncoder {
    modifiers: Modifiers,
}

impl RdpKeyboardEncoder {
    /// Menu key combinations release only the Windows key they pressed themselves, avoiding damage to modifiers already held by the canvas.
    pub(super) fn platform_pressed(&self) -> bool {
        self.modifiers.platform
    }

    /// Maps GPUI key names to XT Set 1 by US layout; key names cannot reliably reconstruct physical positions of non-US layouts.
    /// On Windows CapsLock is reported through modifier-change events; the wiring side must synthesize one press and release per lock-state change.
    ///
    /// Pause needs E1/EXTENDED1 while this stage's event contract can only express E0; returning None prevents misfiring NumLock.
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

    /// Release the old key before pressing the new one, avoiding accidental extra combinations when switching state snapshots.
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

    /// On focus loss, capture exit, or disconnect, release every key already sent one by one; repeated calls stay idempotent.
    pub(crate) fn release_all_modifiers(&mut self) -> Vec<RdpEncodedInput> {
        self.encode_modifiers_changed(Modifiers::none())
    }

    /// Only committed Unicode scalars are sent and released pairwise; C0 control keys are handled by the separate scancode path.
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

    /// Capture is exited with Ctrl+Alt+Shift+Escape, avoiding interception of remote combinations containing only those three modifiers.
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

/// The extended flag and press state are kept as independent fields for the later adaptation layer to encode RDP flag bits.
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
