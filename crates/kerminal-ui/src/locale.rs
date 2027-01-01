//! Bilingual copy selection entry shared by the whole window; the UI uniformly consumes the GPUI Kit locale.
//!
//! @author kongweiguang

use gpui_kit::SharedString;
use kerminal_application::preferences::InterfaceLanguage;

/// The Simplified Chinese or American English actually selected by the application.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UiLanguage {
    ZhCn,
    EnUs,
}

/// Application settings and the resolved system locale are merged at one entry point and written into the Kit global locale.
pub fn apply_interface_language(preference: InterfaceLanguage, system_locale: &str) -> UiLanguage {
    let language = resolve_language(preference, system_locale);
    let locale = match language {
        UiLanguage::ZhCn => "zh-CN",
        UiLanguage::EnUs => "en-US",
    };
    gpui_kit::component::set_locale(locale);
    language
}

/// Reads the Kit's current locale so all features share the same language choice instead of probing the system individually.
pub fn current_language() -> UiLanguage {
    let locale = gpui_kit::component::locale();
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
