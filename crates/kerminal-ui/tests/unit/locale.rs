//! Testing of shared interface language policies.
//!
//! @author kongweiguang

use kerminal_application::preferences::InterfaceLanguage;

use super::{UiLanguage, resolve_language};

/// Explicit settings take precedence over the system’s locale settings. This ensures that the interface remains in the language used during startup, even after the user has saved their preferences.
#[test]
fn explicit_language_overrides_system_locale() {
    assert_eq!(
        resolve_language(InterfaceLanguage::EnUs, "zh-CN"),
        UiLanguage::EnUs
    );
    assert_eq!(
        resolve_language(InterfaceLanguage::ZhCn, "en-US"),
        UiLanguage::ZhCn
    );
}

/// The System mode consolidates the BCP-47 locale provided by the platform into two languages that are supported by the current product.
#[test]
fn system_language_uses_platform_locale_prefix() {
    assert_eq!(
        resolve_language(InterfaceLanguage::System, "zh-Hans-CN"),
        UiLanguage::ZhCn
    );
    assert_eq!(
        resolve_language(InterfaceLanguage::System, "en-GB"),
        UiLanguage::EnUs
    );
}
