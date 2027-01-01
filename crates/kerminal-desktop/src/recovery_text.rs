//! Read-only preferences and bilingual text projection for the recovery window.
//!
//! @author kongweiguang

use std::path::Path;

use kerminal_application::{
    AppError,
    preferences::{InterfaceLanguage, ThemeMode},
};

use crate::recovery_support::{
    MAX_RECOVERY_READ_BYTES, is_plain_directory, read_bounded_regular_file,
};

#[derive(Clone, Copy, Default)]
pub(crate) struct RecoveryPreferences {
    pub(crate) theme_mode: Option<ThemeMode>,
    pub(crate) language: Option<InterfaceLanguage>,
}

/// The recovery window reads only bounded settings.toml; unreadable roots, abnormal files, or future formats all fall back to system preferences.
///
/// @author kongweiguang
pub(crate) fn read_recovery_preferences(root: &Path) -> RecoveryPreferences {
    if !is_plain_directory(root) || std::fs::read_dir(root).is_err() {
        return RecoveryPreferences::default();
    }
    let Some(bytes) =
        read_bounded_regular_file(&root.join("settings.toml"), MAX_RECOVERY_READ_BYTES)
    else {
        return RecoveryPreferences::default();
    };
    let Ok(source) = String::from_utf8(bytes) else {
        return RecoveryPreferences::default();
    };
    parse_recovery_preferences(&source)
}

/// Extract only known enum fields; unknown keys, invalid values, and unsupported TOML shapes do not block recovery.
///
/// @author kongweiguang
fn parse_recovery_preferences(source: &str) -> RecoveryPreferences {
    let mut preferences = RecoveryPreferences::default();
    let mut theme_conflict = false;
    let mut language_conflict = false;
    let mut section = String::new();
    for raw_line in source.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = normalize_preference_key(&line[1..line.len() - 1]);
            continue;
        }
        let Some((key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let key = normalize_preference_key(key);
        let value = parse_preference_string(raw_value);
        match (section.as_str(), key.as_str()) {
            ("", "thememode" | "preferredthememode") => merge_preference(
                &mut preferences.theme_mode,
                &mut theme_conflict,
                value.as_deref().and_then(parse_theme_mode),
            ),
            ("", "interfacelanguage" | "preferredlanguage")
            | ("appearance", "interfacelanguage" | "preferredlanguage") => merge_preference(
                &mut preferences.language,
                &mut language_conflict,
                value.as_deref().and_then(parse_interface_language),
            ),
            _ => {}
        }
    }
    preferences
}

fn normalize_preference_key(key: &str) -> String {
    key.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_ascii_lowercase()
        .replace(['_', '-'], "")
}

/// Accept only TOML basic or literal strings, avoiding mistaking future-format numbers, arrays, and bare values for preferences.
///
/// @author kongweiguang
fn parse_preference_string(raw: &str) -> Option<String> {
    let raw = raw.split('#').next().unwrap_or(raw).trim();
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        Some(raw[1..raw.len() - 1].to_owned())
    } else {
        None
    }
}

fn parse_theme_mode(value: &str) -> Option<ThemeMode> {
    match value.to_ascii_lowercase().as_str() {
        "dark" => Some(ThemeMode::Dark),
        "light" => Some(ThemeMode::Light),
        "system" => Some(ThemeMode::System),
        _ => None,
    }
}

fn parse_interface_language(value: &str) -> Option<InterfaceLanguage> {
    match normalize_preference_key(value).as_str() {
        "system" => Some(InterfaceLanguage::System),
        "zh" | "zhcn" => Some(InterfaceLanguage::ZhCn),
        "en" | "enus" => Some(InterfaceLanguage::EnUs),
        _ => None,
    }
}

/// On conflicting fields, prefer falling back to system rather than guessing which preference the user chose.
///
/// @author kongweiguang
fn merge_preference<T: PartialEq>(slot: &mut Option<T>, conflict: &mut bool, candidate: Option<T>) {
    if *conflict {
        return;
    }
    let Some(candidate) = candidate else {
        return;
    };
    match slot.as_ref() {
        None => *slot = Some(candidate),
        Some(current) if *current == candidate => {}
        _ => {
            *slot = None;
            *conflict = true;
        }
    }
}

/// When the preference is explicit, select the matching language directly; for System/missing, reuse UI locale and system locale.
///
/// @author kongweiguang
pub(crate) fn localized_recovery_text(
    zh_cn: &str,
    en_us: &str,
    language: Option<InterfaceLanguage>,
) -> String {
    match language {
        Some(InterfaceLanguage::ZhCn) => zh_cn.to_owned(),
        Some(InterfaceLanguage::EnUs) => en_us.to_owned(),
        Some(InterfaceLanguage::System) => system_recovery_text(zh_cn, en_us),
        None => {
            let current_locale = gpui_kit::component::locale();
            if &*current_locale == "en" {
                // rust-i18n starts as en; before entering the UI use the system language so the first screen does not wrongly show English.
                system_recovery_text(zh_cn, en_us)
            } else {
                kerminal_ui::locale::text(zh_cn, en_us).to_string()
            }
        }
    }
}

fn system_recovery_text(zh_cn: &str, en_us: &str) -> String {
    let locale = sys_locale::get_locale().unwrap_or_default();
    if locale.to_ascii_lowercase().starts_with("zh") {
        zh_cn.to_owned()
    } else {
        en_us.to_owned()
    }
}

/// Keep AppError's public Chinese for the Chinese UI; the English UI uses controlled English copy for the same error code.
///
/// @author kongweiguang
pub(crate) fn localized_app_error(error: &AppError, language: Option<InterfaceLanguage>) -> String {
    let english = match error.public_message() {
        "数据目录需要确认" => "The data folder needs confirmation.",
        "另一个 Kerminal 实例已占用当前数据根，请先切换到该实例" => {
            "Another Kerminal instance is using this data folder. Switch to that instance first."
        }
        "无法恢复单实例监听器" => "Could not restore the single-instance listener.",
        "无法计算隔离工作区单实例身份" => {
            "Could not calculate the isolated workspace's single-instance identity."
        }
        "该恢复动作不需要后台迁移" => {
            "This recovery action does not require a background migration."
        }
        "旧工作台日志仍持有数据根，请先完成清理后重试" => {
            "The old Workbench log still holds this data folder. Finish cleanup before retrying."
        }
        "恢复后台任务意外终止" => "The recovery background task stopped unexpectedly.",
        "工作台窗口打开失败" => "Could not open the Kerminal Workbench window.",
        "工作台日志初始化失败" => "Could not initialize Workbench logging.",
        "桌面日志状态不可用" => "The desktop logging state is unavailable.",
        "用户数据迁移预检存在阻断项" => {
            "The data folder has a migration blocker that needs recovery."
        }
        "数据根正在被其他进程使用，无法执行整根备份" => {
            "Another process is using the data folder, so the full-folder backup was not started."
        }
        _ => match error.public_code() {
            kerminal_application::PublicErrorCode::Conflict => {
                "The data folder is locked or needs recovery. Retry after closing other Kerminal instances, or choose a new folder."
            }
            kerminal_application::PublicErrorCode::Timeout => {
                "The recovery operation timed out. Retry or choose a new folder."
            }
            kerminal_application::PublicErrorCode::Cancelled => {
                "The recovery operation was cancelled. No further action was taken."
            }
            _ => {
                "Kerminal could not complete the recovery operation. Retry or choose a new folder."
            }
        },
    };
    localized_recovery_text(error.public_message(), english, language)
}
