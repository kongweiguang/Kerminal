//! Stable enumeration mapping for the color selection group in applications.
//!
//! @author kongweiguang

use super::{AppColorScheme, color_scheme_name};

/// The display name follows the same enumeration order as the configured identity names. This ensures that clicks and saves are not mapped to different color palettes.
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
