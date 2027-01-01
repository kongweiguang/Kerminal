//! Bilingual copy selection entry shared by the whole window; the UI uniformly consumes the GPUI Kit locale.
//!
//! @author kongweiguang

use std::cell::Cell;

use gpui_kit::SharedString;
use kerminal_core::preferences::InterfaceLanguage;

thread_local! {
    /// Under `cargo test`, parallel test threads share the process-global `rust_i18n` locale.
    /// Keeping test overrides thread-local eliminates cross-thread layout/copy races without
    /// altering production builds (where `if cfg!(test)` is constant-folded away).
    static TEST_LOCALE: Cell<Option<&'static str>> = const { Cell::new(None) };
}

/// The Simplified Chinese or American English actually selected by the application.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UiLanguage {
    ZhCn,
    EnUs,
}

/// Application settings and the resolved system locale are merged at one entry point and written into the Kit global locale.
/// In test builds (`cfg!(test)`), the selection stays thread-local so parallel UI tests cannot race on `rust_i18n` global state.
///
/// @author kongweiguang
pub fn apply_interface_language(preference: InterfaceLanguage, system_locale: &str) -> UiLanguage {
    let language = resolve_language(preference, system_locale);
    let locale = match language {
        UiLanguage::ZhCn => "zh-CN",
        UiLanguage::EnUs => "en-US",
    };
    if cfg!(test) {
        TEST_LOCALE.with(|slot| slot.set(Some(locale)));
    } else {
        gpui_kit::component::set_locale(locale);
    }
    language
}

/// Reads the active BCP-47 locale tag so every feature and plugin view consumes the same language source.
/// In test builds (`cfg!(test)`), returns the current thread's override before falling back to Kit's global default.
///
/// @author kongweiguang
pub(crate) fn current_locale_tag() -> String {
    if cfg!(test)
        && let Some(locale) = TEST_LOCALE.with(Cell::get)
    {
        return locale.to_owned();
    }
    gpui_kit::component::locale().to_string()
}

/// Reads the active locale so all features share the same language choice instead of probing the system individually.
///
/// @author kongweiguang
pub fn current_language() -> UiLanguage {
    let locale = current_locale_tag();
    if locale.to_ascii_lowercase().starts_with("zh") {
        UiLanguage::ZhCn
    } else {
        UiLanguage::EnUs
    }
}

/// Selects one of a pair of bilingual texts and returns a string GPUI can render directly.
pub fn text(zh_cn: impl Into<SharedString>, en_us: impl Into<SharedString>) -> SharedString {
    match current_language() {
        UiLanguage::ZhCn => zh_cn.into(),
        UiLanguage::EnUs => en_us.into(),
    }
}

/// Maps settings and system language to the only two product languages currently maintained.
fn resolve_language(preference: InterfaceLanguage, system_locale: &str) -> UiLanguage {
    match preference {
        InterfaceLanguage::ZhCn => UiLanguage::ZhCn,
        InterfaceLanguage::EnUs => UiLanguage::EnUs,
        InterfaceLanguage::System => {
            if system_locale.trim().to_ascii_lowercase().starts_with("zh") {
                UiLanguage::ZhCn
            } else {
                UiLanguage::EnUs
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/locale.rs"]
mod tests;
