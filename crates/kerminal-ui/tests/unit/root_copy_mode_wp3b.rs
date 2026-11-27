//! 验证 Vi 模式对大小写和控制字符的映射，防止平台文本与物理按键混淆。
//!
//! @author kongweiguang

use gpui_kit::{KeyDownEvent, Keystroke};
use kerminal_terminal::copy_mode::CopyModeKey;

use super::copy_key;

/// Ctrl+V 可能携带控制字符，块选必须根据物理键识别；大写 V 继续表示行选。
///
/// @author kongweiguang
#[test]
fn copy_mode_resolves_control_and_shift_independently() {
    let mut control = KeyDownEvent {
        keystroke: Keystroke::parse("ctrl-v").expect("合法控制键"),
        is_held: false,
        prefer_character_input: false,
    };
    control.keystroke.key_char = Some("\u{16}".into());
    assert_eq!(copy_key(&control), Some(CopyModeKey::Control('v')));

    let shifted = KeyDownEvent {
        keystroke: Keystroke::parse("shift-v").expect("合法大写键"),
        is_held: false,
        prefer_character_input: true,
    };
    assert_eq!(copy_key(&shifted), Some(CopyModeKey::Character('V')));
    let escape = KeyDownEvent {
        keystroke: Keystroke::parse("escape").expect("合法退出键"),
        is_held: false,
        prefer_character_input: false,
    };
    assert_eq!(copy_key(&escape), Some(CopyModeKey::Escape));
}
