//! 将应用输入意图转成 IronRDP 事件，并维护远端按键状态。
//!
//! @author kongweiguang

use std::collections::HashSet;

use ironrdp_input::{Database, MouseButton, MousePosition, Operation, Scancode, WheelRotations};
use ironrdp_pdu::input::{
    InputEvent, InputEventPdu, ScanCodePdu, SyncPdu, UnicodePdu,
    fast_path::{FastPathInputEvent, KeyboardFlags},
    scan_code, sync, unicode,
};
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{
        RdpInputCommand, RdpMouseButton, RdpScancodeKind, RdpSpecialKeyCombo,
    },
};

/// 未协商 Fast-Path 的服务端必须收到等价的 Slow-Path 输入，E1 前缀仍需保留。
pub fn slow_path_input(events: &[FastPathInputEvent]) -> AppResult<InputEventPdu> {
    let mut converted = Vec::with_capacity(events.len());
    for event in events {
        let event = match *event {
            FastPathInputEvent::KeyboardEvent(flags, code) => {
                let mut slow = if flags.contains(KeyboardFlags::RELEASE) {
                    scan_code::KeyboardFlags::RELEASE
                } else {
                    scan_code::KeyboardFlags::DOWN
                };
                if flags.contains(KeyboardFlags::EXTENDED) {
                    slow |= scan_code::KeyboardFlags::EXTENDED;
                }
                if flags.contains(KeyboardFlags::EXTENDED1) {
                    slow |= scan_code::KeyboardFlags::EXTENDED_1;
                }
                InputEvent::ScanCode(ScanCodePdu {
                    flags: slow,
                    key_code: u16::from(code),
                })
            }
            FastPathInputEvent::UnicodeKeyboardEvent(flags, code) => {
                let slow = if flags.contains(KeyboardFlags::RELEASE) {
                    unicode::KeyboardFlags::RELEASE
                } else {
                    unicode::KeyboardFlags::empty()
                };
                InputEvent::Unicode(UnicodePdu {
                    flags: slow,
                    unicode_code: code,
                })
            }
            FastPathInputEvent::MouseEvent(mouse) => InputEvent::Mouse(mouse),
            FastPathInputEvent::MouseEventEx(mouse) => InputEvent::MouseX(mouse),
            FastPathInputEvent::MouseEventRel(mouse) => InputEvent::MouseRel(mouse),
            FastPathInputEvent::SyncEvent(flags) => InputEvent::Sync(SyncPdu {
                flags: sync::SyncToggleFlags::from_bits_retain(u32::from(flags.bits())),
            }),
            FastPathInputEvent::QoeEvent(_) => {
                return Err(AppError::capability_not_supported(
                    "RDP QoE slow-path input",
                ));
            }
        };
        converted.push(event);
    }
    Ok(InputEventPdu(converted))
}

/// 只折叠连续移动，保留按钮、滚轮、按键和通道命令作为顺序边界，避免拖拽或点击落错位置。
pub fn coalesce_mouse_moves(
    commands: impl IntoIterator<Item = RdpInputCommand>,
) -> Vec<RdpInputCommand> {
    let mut result = Vec::new();
    for command in commands {
        match (result.last_mut(), command) {
            (
                Some(last @ RdpInputCommand::MouseMove { .. }),
                next @ RdpInputCommand::MouseMove { .. },
            ) => {
                *last = next;
            }
            (_, command) => result.push(command),
        }
    }
    result
}

/// 输入数据库负责消除重复释放；E1 单独维护，因为上游 Scancode 只支持普通与 E0。
#[derive(Default)]
pub struct RdpInputTranslator {
    database: Database,
    extended1_pressed: HashSet<u8>,
}

impl RdpInputTranslator {
    /// 只处理协议输入；显示与剪贴板命令须由会话通道单独处理。
    pub fn translate(&mut self, command: &RdpInputCommand) -> AppResult<Vec<FastPathInputEvent>> {
        let mut events = Vec::new();
        match *command {
            RdpInputCommand::MouseMove { x, y } => self.mouse_move(x, y, &mut events),
            RdpInputCommand::MouseButton {
                button,
                pressed,
                x,
                y,
            } => {
                self.mouse_move(x, y, &mut events);
                let button = match button {
                    RdpMouseButton::Left => MouseButton::Left,
                    RdpMouseButton::Right => MouseButton::Right,
                    RdpMouseButton::Middle => MouseButton::Middle,
                    RdpMouseButton::Back => MouseButton::X1,
                    RdpMouseButton::Forward => MouseButton::X2,
                };
                let operation = if pressed {
                    Operation::MouseButtonPressed(button)
                } else {
                    Operation::MouseButtonReleased(button)
                };
                events.extend(self.database.apply([operation]));
            }
            RdpInputCommand::MouseWheel {
                horizontal,
                delta_units,
                x,
                y,
            } => {
                self.mouse_move(x, y, &mut events);
                let mut remaining = i32::from(delta_units);
                while remaining != 0 {
                    let step = remaining.clamp(-256, 255);
                    let step =
                        i16::try_from(step).map_err(|_| AppError::invalid("RDP 滚轮数据无效"))?;
                    events.extend(self.database.apply([Operation::WheelRotations(
                        WheelRotations {
                            is_vertical: !horizontal,
                            rotation_units: step,
                        },
                    )]));
                    remaining -= i32::from(step);
                }
            }
            RdpInputCommand::KeyScancode {
                scancode,
                kind,
                pressed,
            } => {
                self.key(scancode, kind, pressed, &mut events);
            }
            RdpInputCommand::UnicodeChar { ch, pressed } => {
                let operation = if pressed {
                    Operation::UnicodeKeyPressed(ch)
                } else {
                    Operation::UnicodeKeyReleased(ch)
                };
                events.extend(self.database.apply([operation]));
            }
            RdpInputCommand::ReleaseAllModifiers => self.release_modifiers(&mut events),
            RdpInputCommand::SyncLockKeys {
                caps_lock,
                num_lock,
                scroll_lock,
            } => {
                events.push(ironrdp_input::synchronize_event(
                    scroll_lock,
                    num_lock,
                    caps_lock,
                    false,
                ));
            }
            RdpInputCommand::SendSpecialCombo(combo) => self.special_combo(combo, &mut events),
            RdpInputCommand::RequestResize { .. }
            | RdpInputCommand::SetClipboardText(_)
            | RdpInputCommand::SetClipboardImagePng(_)
            | RdpInputCommand::SetClipboardFiles(_)
            | RdpInputCommand::DropLocalFiles { .. } => {
                return Err(AppError::capability_not_supported(
                    "RDP channel command is not an input event",
                ));
            }
        }
        Ok(events)
    }

    /// 按事件携带的位置先更新鼠标数据库，使按钮与滚轮不会落在旧坐标。
    fn mouse_move(&mut self, x: u16, y: u16, events: &mut Vec<FastPathInputEvent>) {
        events.extend(
            self.database
                .apply([Operation::MouseMove(MousePosition { x, y })]),
        );
    }

    /// E1 保留独立前缀和按下状态，不能经上游 E0 布尔值折叠。
    fn key(
        &mut self,
        code: u8,
        kind: RdpScancodeKind,
        pressed: bool,
        events: &mut Vec<FastPathInputEvent>,
    ) {
        if kind == RdpScancodeKind::Extended1 {
            if pressed {
                if !self.extended1_pressed.insert(code) {
                    events.push(FastPathInputEvent::KeyboardEvent(
                        KeyboardFlags::EXTENDED1 | KeyboardFlags::RELEASE,
                        code,
                    ));
                }
                events.push(FastPathInputEvent::KeyboardEvent(
                    KeyboardFlags::EXTENDED1,
                    code,
                ));
            } else if self.extended1_pressed.remove(&code) {
                events.push(FastPathInputEvent::KeyboardEvent(
                    KeyboardFlags::EXTENDED1 | KeyboardFlags::RELEASE,
                    code,
                ));
            }
            return;
        }
        let scancode = Scancode::from_u8(kind == RdpScancodeKind::Extended, code);
        let operation = if pressed {
            Operation::KeyPressed(scancode)
        } else {
            Operation::KeyReleased(scancode)
        };
        events.extend(self.database.apply([operation]));
    }

    /// 失焦只释放实际按住的左右修饰键，不意外释放普通键或鼠标按钮。
    fn release_modifiers(&mut self, events: &mut Vec<FastPathInputEvent>) {
        for (extended, code) in [
            (false, 0x2a),
            (false, 0x36),
            (false, 0x1d),
            (true, 0x1d),
            (false, 0x38),
            (true, 0x38),
            (true, 0x5b),
            (true, 0x5c),
        ] {
            let scancode = Scancode::from_u8(extended, code);
            if self.database.is_key_pressed(scancode) {
                events.extend(self.database.apply([Operation::KeyReleased(scancode)]));
            }
        }
    }

    /// 临时组合键只释放自己按下的修饰键，保留用户原本按住的左右 Ctrl/Alt。
    fn special_combo(&mut self, combo: RdpSpecialKeyCombo, events: &mut Vec<FastPathInputEvent>) {
        let ctrl = self.database.is_key_pressed(Scancode::from_u8(false, 0x1d))
            || self.database.is_key_pressed(Scancode::from_u8(true, 0x1d));
        let alt = self.database.is_key_pressed(Scancode::from_u8(false, 0x38))
            || self.database.is_key_pressed(Scancode::from_u8(true, 0x38));
        let mut temporary = Vec::new();
        if matches!(combo, RdpSpecialKeyCombo::CtrlAltDel) && !ctrl {
            temporary.push(Scancode::from_u8(false, 0x1d));
        }
        if matches!(
            combo,
            RdpSpecialKeyCombo::CtrlAltDel | RdpSpecialKeyCombo::AltTab
        ) && !alt
        {
            temporary.push(Scancode::from_u8(false, 0x38));
        }
        for key in &temporary {
            events.extend(self.database.apply([Operation::KeyPressed(*key)]));
        }
        let key = match combo {
            RdpSpecialKeyCombo::CtrlAltDel => Scancode::from_u8(true, 0x53),
            RdpSpecialKeyCombo::WinKey => Scancode::from_u8(true, 0x5b),
            RdpSpecialKeyCombo::AltTab => Scancode::from_u8(false, 0x0f),
            RdpSpecialKeyCombo::PrintScreen => Scancode::from_u8(true, 0x37),
        };
        let was_pressed = self.database.is_key_pressed(key);
        events.extend(self.database.apply([Operation::KeyPressed(key)]));
        if !was_pressed {
            events.extend(self.database.apply([Operation::KeyReleased(key)]));
        }
        for key in temporary.into_iter().rev() {
            events.extend(self.database.apply([Operation::KeyReleased(key)]));
        }
    }
}
