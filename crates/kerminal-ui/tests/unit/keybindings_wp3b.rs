//! 新增快捷键必须能在三个平台编译且不能占用普通 Ctrl+C 和 Tab。
//!
//! @author kongweiguang

use super::{CompiledKeybindings, KeybindingDiagnosticKind, KeybindingPlatform};
use gpui_kit::Keystroke;
use kerminal_application::preferences::SettingsSnapshot;

/// 编译真实默认配置而非自造键表，能捕获新增动作与既有不同作用域的冲突。
///
/// @author kongweiguang
#[test]
fn default_shortcuts_are_valid_and_do_not_shadow_terminal_input() {
    let settings = SettingsSnapshot::default();
    for platform in [
        KeybindingPlatform::Windows,
        KeybindingPlatform::Linux,
        KeybindingPlatform::Mac,
    ] {
        let compiled = CompiledKeybindings::compile(&settings.keybindings, platform);
        let errors = compiled
            .diagnostics()
            .iter()
            .filter(|diagnostic| {
                matches!(
                    diagnostic.kind,
                    KeybindingDiagnosticKind::InvalidBinding | KeybindingDiagnosticKind::Conflict
                )
            })
            .collect::<Vec<_>>();
        assert!(errors.is_empty(), "{platform:?}: {errors:?}");
        for key in ["ctrl-c", "tab"] {
            let stroke = Keystroke::parse(key).expect("合法终端按键");
            assert!(
                !compiled.keymap().bindings().any(|binding| binding
                    .match_keystrokes(std::slice::from_ref(&stroke))
                    .is_some()),
                "{platform:?}: {key}"
            );
        }
    }
}
