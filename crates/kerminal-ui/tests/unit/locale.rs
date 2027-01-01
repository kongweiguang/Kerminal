//! Testing of shared interface language policies.
//!
//! @author kongweiguang

use kerminal_core::preferences::InterfaceLanguage;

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

/// Parallel test threads must not observe each other's locale overrides, preventing cross-thread layout races.
///
/// @author kongweiguang
#[test]
fn apply_interface_language_is_thread_local_in_tests() {
    let previous = super::current_language();
    super::apply_interface_language(InterfaceLanguage::EnUs, "en-US");
    let sibling = std::thread::spawn(|| {
        super::apply_interface_language(InterfaceLanguage::ZhCn, "zh-CN");
        super::current_language()
    })
    .join()
    .expect("sibling locale thread should finish cleanly");
    assert_eq!(sibling, UiLanguage::ZhCn);
    assert_eq!(super::current_language(), UiLanguage::EnUs);
    super::apply_interface_language(
        match previous {
            UiLanguage::ZhCn => InterfaceLanguage::ZhCn,
            UiLanguage::EnUs => InterfaceLanguage::EnUs,
        },
        "",
    );
}
