//! Tests for terminal settings defaults and validation boundaries.
//!
//! @author kongweiguang

use super::*;
use crate::preferences::SettingsSnapshot;

/// Generate the full 16-color sample shared by reference and format boundary tests.
fn scheme(id: &str) -> CustomTerminalColorScheme {
    CustomTerminalColorScheme {
        id: id.to_owned(),
        name: "Example".to_owned(),
        foreground: "#123456".to_owned(),
        background: "#abcdef".to_owned(),
        cursor: "#ABCDEF".to_owned(),
        ansi: std::array::from_fn(|_| "#102030".to_owned()),
    }
}

/// Legacy settings and legacy rules omit the new fields; upgrading must not change existing user behavior.
#[test]
fn legacy_fields_default_and_enum_names_are_stable() {
    let terminal: TerminalSettings = serde_json::from_str("{}").expect("legacy terminal");
    assert_eq!(terminal.bell_mode, TerminalBellMode::None);
    assert_eq!(terminal.background_command_notify_seconds, 10);
    assert!(
        terminal.osc52_clipboard_write
            && terminal.confirm_multiline_paste
            && terminal.font_ligatures
    );
    assert_eq!(terminal.minimum_contrast, 1.0);
    assert!(terminal.font_fallbacks.is_empty() && terminal.custom_color_schemes.is_empty());
    let rule: TerminalKeywordHighlightRule =
        serde_json::from_str(r#"{"pattern":"error"}"#).expect("legacy rule");
    assert_eq!(rule.trigger_action, TerminalKeywordTriggerAction::None);
    for (value, encoded) in [
        (TerminalColorScheme::Catppuccin, "catppuccin"),
        (TerminalColorScheme::Dracula, "dracula"),
        (TerminalColorScheme::Nord, "nord"),
        (TerminalColorScheme::Gruvbox, "gruvbox"),
        (TerminalColorScheme::OneDark, "oneDark"),
    ] {
        assert_eq!(serde_json::to_value(value).expect("serialize"), encoded);
    }
    assert_eq!(
        serde_json::to_value(TerminalKeywordTriggerAction::TabBadge).expect("serialize"),
        "tabBadge"
    );
}

/// Custom palettes must reference existing unique IDs, and colors may only be full ASCII six-digit RGB.
#[test]
fn custom_schemes_validate_colors_ids_counts_and_references() {
    let mut snapshot = SettingsSnapshot::default();
    snapshot.terminal.custom_color_schemes = vec![scheme(" first ")];
    snapshot.terminal.custom_color_scheme_id = Some("first".to_owned());
    let valid = snapshot.clone().validated().expect("valid palette");
    assert_eq!(valid.terminal.custom_color_schemes[0].id, "first");
    snapshot.terminal.custom_color_scheme_id = Some("missing".to_owned());
    assert!(snapshot.clone().validated().is_err());
    snapshot.terminal.custom_color_scheme_id = None;
    snapshot.terminal.custom_color_schemes.push(scheme("first"));
    assert!(snapshot.clone().validated().is_err());
    snapshot.terminal.custom_color_schemes = vec![scheme(" ")];
    assert!(snapshot.clone().validated().is_err());
    for color in ["#12345", "#12345G", "123456", " #123456", "#é1234"] {
        snapshot.terminal.custom_color_schemes = vec![scheme("first")];
        snapshot.terminal.custom_color_schemes[0].ansi[15] = color.to_owned();
        assert!(
            snapshot.clone().validated().is_err(),
            "invalid color {color}"
        );
    }
    snapshot.terminal.custom_color_schemes = (0..32).map(|i| scheme(&i.to_string())).collect();
    assert!(snapshot.clone().validated().is_ok());
    snapshot.terminal.custom_color_schemes.push(scheme("extra"));
    assert!(snapshot.validated().is_err());
}

/// Values, Unicode character counts, and control characters are all rejected at the boundary shared by save and validator.
#[test]
fn new_numeric_and_font_limits_are_enforced() {
    let mut snapshot = SettingsSnapshot::default();
    for contrast in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.99, 21.01] {
        snapshot.terminal.minimum_contrast = contrast;
        assert!(snapshot.clone().validated().is_err());
    }
    snapshot.terminal.minimum_contrast = 21.0;
    snapshot.terminal.background_command_notify_seconds = 3600;
    snapshot.terminal.font_fallbacks = vec!["中".repeat(128); 8];
    assert!(snapshot.clone().validated().is_ok());
    snapshot.terminal.background_command_notify_seconds = 3601;
    assert!(snapshot.clone().validated().is_err());
    snapshot.terminal.background_command_notify_seconds = 0;
    for family in [
        String::new(),
        " ".to_owned(),
        "font\n".to_owned(),
        "字".repeat(129),
    ] {
        snapshot.terminal.font_fallbacks = vec![family];
        assert!(snapshot.clone().validated().is_err());
    }
    snapshot.terminal.font_fallbacks = vec!["Mono".to_owned(); 9];
    assert!(snapshot.validated().is_err());
}
