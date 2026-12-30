//! 应用配色单选组的稳定枚举映射。
//!
//! @author kongweiguang

use super::{AppColorScheme, color_scheme_name};

/// 展示名称与配置身份使用同一枚举顺序，避免点击与保存映射到不同色板。
///
/// @author kongweiguang
#[test]
fn palette_names_and_stable_ids_cover_each_builtin_scheme() {
    assert_eq!(
        AppColorScheme::ALL.map(color_scheme_name),
        [
            "Kerminal",
            "JetBrains",
            "Fleet",
            "Xcode",
            "Claude",
            "VS Code"
        ]
    );
    assert_eq!(
        AppColorScheme::ALL.map(AppColorScheme::as_str),
        [
            "kerminal",
            "jetbrains",
            "fleet",
            "xcode",
            "claude",
            "vscode"
        ]
    );
}
