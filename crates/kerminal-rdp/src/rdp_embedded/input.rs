//! Convert the application input intentions into IronRDP events, and maintain the state of remote buttons.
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

/// For servers that do not use the Fast-Path mechanism, they must receive an equivalent Slow-Path input. The E1 prefix should still be retained.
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

/// Only continuous folding is allowed. Keep buttons, scroll wheels, keys, and channel commands as sequential boundaries to avoid dragging or clicking on the wrong positions.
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

/// The input database is responsible for eliminating duplicate releases. E1 is maintained separately, as the upstream Scancode only supports normal and E0 types of releases.
#[derive(Default)]
pub struct RdpInputTranslator {
    database: Database,
    extended1_pressed: HashSet<u8>,
}

impl RdpInputTranslator {
    /// It only processes protocol inputs; displaying information and clipboard commands must be handled separately through the session channel.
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

    /// Update the mouse database based on the current position of the event, ensuring that the button and scroll wheel do not land at old coordinates.
    fn mouse_move(&mut self, x: u16, y: u16, events: &mut Vec<FastPathInputEvent>) {
        events.extend(
            self.database
                .apply([Operation::MouseMove(MousePosition { x, y })]),
        );
    }

    /// E1 retains its independent prefix and state, and cannot have its boolean values folded together with those of upstream E0 devices.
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

    /// The blur function only releases the left and right modifier keys that are actually pressed, without accidentally releasing other keys or mouse buttons.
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

    /// The temporary combination key only releases the modifier key that it itself presses, while retaining the left and right Ctrl/Alt keys that the user originally held.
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
