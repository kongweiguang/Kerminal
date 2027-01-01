//! Persistent settings for the appearance of the terminal, input suggestions, and highlighting of keywords within the contract.
//!
//! @author kongweiguang

use std::collections::HashSet;

use regex::Regex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{AppError, AppResult};

/// Terminal color preset; the GPUI renderer is responsible for mapping the logical preset to the current theme.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalColorScheme {
    #[default]
    Kerminal,
    TokyoNight,
    Solarized,
    Github,
    Catppuccin,
    Dracula,
    Nord,
    Gruvbox,
    OneDark,
}

/// The ringing settings only save the intended behavior; subsequent visual, auditory, and
/// notification feedback mechanisms are implemented separately. This feature is disabled by default
/// to avoid issues caused by BEL signals triggered by normal backspace or tab key inputs, which
/// could cause the terminal border or screen to flash repeatedly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalBellMode {
    #[default]
    None,
    Visual,
    Sound,
    Notification,
}

/// The custom color palette is stored separately from the copied preset colors. The ANSI ordering scheme corresponds to the 16-color standard used by most terminals.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CustomTerminalColorScheme {
    pub id: String,
    pub name: String,
    pub foreground: String,
    pub background: String,
    pub cursor: String,
    pub ansi: [String; 16],
}

/// Terminal cursor position.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalCursorStyle {
    #[default]
    Block,
    Bar,
    Underline,
}

/// The font weight for regular text on the terminal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalFontWeight {
    #[default]
    Normal,
    Medium,
    Bold,
}

/// A specific action performed by right-clicking on the terminal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalRightClickBehavior {
    None,
    Paste,
    #[default]
    Menu,
}

/// Inline suggestions accept key inputs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalInlineSuggestionAcceptKey {
    Disabled,
    #[default]
    RightArrow,
}

/// The presentation mode for the command candidates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalCommandSuggestionPresentation {
    Off,
    Inline,
    #[default]
    InlineAndMenu,
}

/// Command suggests the menu trigger key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalCommandSuggestionMenuShortcut {
    #[default]
    CtrlSpace,
}

/// Remote recommendations for caching refresh strategies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalCommandSuggestionRemoteRefresh {
    Off,
    #[default]
    Safe,
}

/// The inline suggestions can be activated or disabled independently.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct TerminalInlineSuggestionProviderSettings {
    pub history: bool,
    pub remote_path: bool,
    pub remote_command: bool,
    pub git: bool,
    pub spec: bool,
}

impl Default for TerminalInlineSuggestionProviderSettings {
    /// When certain fields are missing, the five types of providers used in the older version will still be retained.
    fn default() -> Self {
        Self {
            history: true,
            remote_path: true,
            remote_command: true,
            git: true,
            spec: true,
        }
    }
}

/// Terminal commands and menu suggestions should follow these behavioral parameters.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct TerminalInlineSuggestionSettings {
    pub enabled: bool,
    pub accept_key: TerminalInlineSuggestionAcceptKey,
    pub presentation: TerminalCommandSuggestionPresentation,
    pub menu_shortcut: TerminalCommandSuggestionMenuShortcut,
    pub tab_opens_menu: bool,
    pub partial_accept: bool,
    pub remote_refresh: TerminalCommandSuggestionRemoteRefresh,
    pub providers: TerminalInlineSuggestionProviderSettings,
    pub remote_probe_enabled: bool,
    pub audit_retention_days: u32,
    pub feedback_retention_days: u32,
}

impl Default for TerminalInlineSuggestionSettings {
    /// Keep the default values for the “Right Arrow” button, inline+menu functionality, and remote security refresh settings from the previous version.
    fn default() -> Self {
        Self {
            enabled: true,
            accept_key: TerminalInlineSuggestionAcceptKey::RightArrow,
            presentation: TerminalCommandSuggestionPresentation::InlineAndMenu,
            menu_shortcut: TerminalCommandSuggestionMenuShortcut::CtrlSpace,
            tab_opens_menu: false,
            partial_accept: true,
            remote_refresh: TerminalCommandSuggestionRemoteRefresh::Safe,
            providers: TerminalInlineSuggestionProviderSettings::default(),
            remote_probe_enabled: true,
            audit_retention_days: 30,
            feedback_retention_days: 365,
        }
    }
}

impl TerminalInlineSuggestionSettings {
    /// Adhere to the mutual exclusion rules proposed in the previous version of the guidelines. Also, limit the duration of local diagnostics to prevent any potential unbounded growth.
    pub(super) fn normalized(mut self) -> Self {
        self.audit_retention_days = self.audit_retention_days.clamp(1, 3650);
        self.feedback_retention_days = self.feedback_retention_days.clamp(1, 3650);
        if !self.enabled {
            self.presentation = TerminalCommandSuggestionPresentation::Off;
        }
        if self.presentation == TerminalCommandSuggestionPresentation::Off {
            self.enabled = false;
        }
        if !self.remote_probe_enabled {
            self.remote_refresh = TerminalCommandSuggestionRemoteRefresh::Off;
        }
        if self.remote_refresh == TerminalCommandSuggestionRemoteRefresh::Off {
            self.remote_probe_enabled = false;
        }
        self
    }
}

/// The matching mode for keywords.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum TerminalKeywordHighlightMatchMode {
    #[default]
    Literal,
    WholeWord,
    Regex,
}

/// Keywords are highlighted with a predefined color.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum TerminalKeywordHighlightStyle {
    Red,
    Orange,
    #[default]
    Yellow,
    Green,
    Cyan,
    Blue,
    Purple,
    Pink,
    Custom,
}

/// Custom foreground and background colors are available under a single theme.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct TerminalKeywordHighlightColorPair {
    pub foreground: Option<String>,
    pub background: Option<String>,
}

/// Light and dark themes use custom highlighting colors respectively.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct TerminalKeywordHighlightCustomColors {
    pub light: TerminalKeywordHighlightColorPair,
    pub dark: TerminalKeywordHighlightColorPair,
}

/// The total number of keyword highlighting rules has a limit. The same limit applies to applications for verification, as well as the interface used for importing and setting up rules.
pub const MAX_KEYWORD_HIGHLIGHT_RULES: usize = 64;

/// Lightweight actions taken when keywords are matched; by default, no additional notifications are triggered.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum TerminalKeywordTriggerAction {
    #[default]
    None,
    Notify,
    TabBadge,
}

/// Single keyword rules; the order of elements in an array determines the priority of overlapping matches.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct TerminalKeywordHighlightRule {
    pub id: String,
    pub enabled: bool,
    pub pattern: String,
    pub match_mode: TerminalKeywordHighlightMatchMode,
    pub case_sensitive: bool,
    pub note: String,
    pub style: TerminalKeywordHighlightStyle,
    pub custom_colors: Option<TerminalKeywordHighlightCustomColors>,
    #[serde(default)]
    pub trigger_action: TerminalKeywordTriggerAction,
}

impl Default for TerminalKeywordHighlightRule {
    /// Only fields are provided as defaults for deserialization using TOML format. Rules without a specific pattern will still be rejected during validation.
    fn default() -> Self {
        Self {
            id: String::new(),
            enabled: true,
            pattern: String::new(),
            match_mode: TerminalKeywordHighlightMatchMode::Literal,
            case_sensitive: false,
            note: String::new(),
            style: TerminalKeywordHighlightStyle::Yellow,
            custom_colors: None,
            trigger_action: TerminalKeywordTriggerAction::None,
        }
    }
}

impl TerminalKeywordHighlightRule {
    /// When setting the boundaries of use cases, create new rules with stable UUIDs to prevent the UI from defining persistent identities on its own.
    pub fn new(pattern: impl Into<String>, note: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            enabled: true,
            pattern: pattern.into(),
            match_mode: TerminalKeywordHighlightMatchMode::Literal,
            case_sensitive: false,
            note: note.into(),
            style: TerminalKeywordHighlightStyle::Yellow,
            custom_colors: None,
            trigger_action: TerminalKeywordTriggerAction::None,
        }
    }
}

/// A collection of rules for highlighting global terminal keywords and organizing them in a specific order.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct TerminalKeywordHighlightSettings {
    pub enabled: bool,
    pub rules: Vec<TerminalKeywordHighlightRule>,
}

impl Default for TerminalKeywordHighlightSettings {
    /// Highlighting is available by default, but the rule that changes the text color of existing terminals does not change due to any additional settings.
    fn default() -> Self {
        Self {
            enabled: true,
            rules: Vec::new(),
        }
    }
}

impl TerminalKeywordHighlightSettings {
    /// Verify the identity of the rule, its length, compliance with regex regulations, and adherence to the theme color scheme. Zero-width characters and backtracking features must be avoided.
    pub(super) fn validated(mut self) -> AppResult<Self> {
        if self.rules.len() > MAX_KEYWORD_HIGHLIGHT_RULES {
            return Err(AppError::invalid("关键词高亮规则数量超过上限"));
        }
        let mut ids = HashSet::with_capacity(self.rules.len());
        for rule in &mut self.rules {
            rule.id = rule.id.trim().to_owned();
            rule.pattern = rule.pattern.trim().to_owned();
            rule.note = rule.note.trim().to_owned();
            if rule.id.is_empty() || !ids.insert(rule.id.clone()) {
                return Err(AppError::invalid("关键词规则 ID 不能为空且不能重复"));
            }
            if rule.pattern.is_empty() || rule.pattern.chars().count() > 256 {
                return Err(AppError::invalid("关键词内容不能为空或超过 256 个字符"));
            }
            if rule.note.chars().count() > 160 {
                return Err(AppError::invalid("关键词备注不能超过 160 个字符"));
            }
            if rule.match_mode == TerminalKeywordHighlightMatchMode::Regex {
                validate_keyword_regex(&rule.pattern)?;
            }
            if let Some(colors) = rule.custom_colors.as_mut() {
                normalize_color_pair(&mut colors.light)?;
                normalize_color_pair(&mut colors.dark)?;
            }
            if rule.style == TerminalKeywordHighlightStyle::Custom
                && rule.custom_colors.as_ref().is_none_or(|colors| {
                    !has_custom_color(&colors.light) || !has_custom_color(&colors.dark)
                })
            {
                return Err(AppError::invalid(
                    "自定义关键词颜色需要分别配置浅色和深色主题",
                ));
            }
        }
        Ok(self)
    }
}

/// For terminal-related key visual elements, input behaviors, and display controls, rendererType deliberately avoids modeling these components, thereby preserving the old file fields while preventing users from accessing invalid options.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct TerminalSettings {
    pub auto_reconnect: bool,
    pub color_scheme: TerminalColorScheme,
    pub light_color_scheme: TerminalColorScheme,
    pub dark_color_scheme: TerminalColorScheme,
    #[serde(default)]
    pub custom_color_scheme_id: Option<String>,
    #[serde(default)]
    pub custom_color_schemes: Vec<CustomTerminalColorScheme>,
    #[serde(default)]
    pub bell_mode: TerminalBellMode,
    #[serde(default = "default_background_command_notify_seconds")]
    pub background_command_notify_seconds: u32,
    #[serde(default = "default_enabled")]
    pub osc52_clipboard_write: bool,
    #[serde(default = "default_enabled")]
    pub confirm_multiline_paste: bool,
    #[serde(default)]
    pub font_fallbacks: Vec<String>,
    #[serde(default = "default_enabled")]
    pub font_ligatures: bool,
    #[serde(default = "default_minimum_contrast")]
    pub minimum_contrast: f32,
    /// When old files lack a single “subject” field, the source information is still retained. This status only applies to the reading results; it is not written into the TOML file.
    #[serde(skip)]
    pub legacy_color_scheme_missing: bool,
    pub font_family: String,
    pub font_size: u16,
    pub font_weight: TerminalFontWeight,
    pub mac_option_is_meta: bool,
    pub line_height: f64,
    pub cursor_style: TerminalCursorStyle,
    pub cursor_blink: bool,
    pub right_click_behavior: TerminalRightClickBehavior,
    pub selection_copy: bool,
    pub show_command_block_rail: bool,
    pub show_tab_numbers: bool,
    pub confirm_close_tab: bool,
    /// In the right-side column, check whether the terminal of the Agent is visible to other terminals. Once this option is disabled, only explicit headless sessions will be allowed.
    ///
    /// The default setting preserves the old behavior (terminal is still visible). This prevents
    /// any changes to existing interactions after the upgrade. Route decisions are still determined
    /// by the MCP at each request, without the need for additional caching or restarts.
    ///
    /// @author kongweiguang
    pub agent_commands_in_terminal: bool,
    pub inline_suggestion: TerminalInlineSuggestionSettings,
    pub keyword_highlights: TerminalKeywordHighlightSettings,
    pub scrollback: u32,
}

impl Default for TerminalSettings {
    /// This setting matches the default values in the current settings.toml file. This ensures that the user’s experience remains consistent upon first use of this setting.
    fn default() -> Self {
        Self {
            auto_reconnect: true,
            color_scheme: TerminalColorScheme::Kerminal,
            light_color_scheme: TerminalColorScheme::Kerminal,
            dark_color_scheme: TerminalColorScheme::Kerminal,
            custom_color_scheme_id: None,
            custom_color_schemes: Vec::new(),
            bell_mode: TerminalBellMode::None,
            background_command_notify_seconds: default_background_command_notify_seconds(),
            osc52_clipboard_write: true,
            confirm_multiline_paste: true,
            font_fallbacks: Vec::new(),
            font_ligatures: true,
            minimum_contrast: default_minimum_contrast(),
            legacy_color_scheme_missing: false,
            font_family: r#""JetBrains Mono", "SF Mono", "Cascadia Code", Consolas, monospace"#
                .to_owned(),
            font_size: 15,
            font_weight: TerminalFontWeight::Normal,
            mac_option_is_meta: false,
            line_height: 1.35,
            cursor_style: TerminalCursorStyle::Block,
            cursor_blink: true,
            right_click_behavior: TerminalRightClickBehavior::Menu,
            selection_copy: false,
            show_command_block_rail: true,
            show_tab_numbers: false,
            confirm_close_tab: true,
            agent_commands_in_terminal: true,
            inline_suggestion: TerminalInlineSuggestionSettings::default(),
            keyword_highlights: TerminalKeywordHighlightSettings::default(),
            scrollback: 5000,
        }
    }
}

impl TerminalSettings {
    /// After the window appearance is known, the old shallow depth selection can be merged in one go. Only the snapshot is changed, and the disk update still follows the original CAS preservation method.
    ///
    /// @author kongweiguang
    pub fn resolve_legacy_terminal_scheme(&mut self, effective_dark: bool) {
        if !self.legacy_color_scheme_missing {
            return;
        }
        let selected = if effective_dark {
            self.dark_color_scheme
        } else {
            self.light_color_scheme
        };
        self.color_scheme = selected;
        self.light_color_scheme = selected;
        self.dark_color_scheme = selected;
        self.legacy_color_scheme_missing = false;
    }

    /// Please set a unified validation for new fields, and then refine the existing recommendations as well as keyword configurations.
    ///
    /// @author kongweiguang
    pub(super) fn validated(mut self) -> AppResult<Self> {
        if self.background_command_notify_seconds > 3600 {
            return Err(AppError::invalid("后台命令通知阈值不能超过 3600 秒"));
        }
        if !self.minimum_contrast.is_finite() || !(1.0..=21.0).contains(&self.minimum_contrast) {
            return Err(AppError::invalid("终端最小对比度需要在 1.0 到 21.0 之间"));
        }
        if self.font_fallbacks.len() > 8 {
            return Err(AppError::invalid("终端回退字体不能超过 8 项"));
        }
        for family in &mut self.font_fallbacks {
            if family.chars().any(char::is_control) {
                return Err(AppError::invalid("终端回退字体不能包含控制字符"));
            }
            *family = family.trim().to_owned();
            if family.is_empty() || family.chars().count() > 128 {
                return Err(AppError::invalid("终端回退字体不能为空或超过 128 个字符"));
            }
        }
        if self.custom_color_schemes.len() > 32 {
            return Err(AppError::invalid("自定义终端色盘不能超过 32 套"));
        }
        let mut ids = HashSet::with_capacity(self.custom_color_schemes.len());
        for scheme in &mut self.custom_color_schemes {
            scheme.id = scheme.id.trim().to_owned();
            if scheme.id.is_empty() || !ids.insert(scheme.id.clone()) {
                return Err(AppError::invalid("自定义终端色盘 ID 不能为空或重复"));
            }
            if [&scheme.foreground, &scheme.background, &scheme.cursor]
                .into_iter()
                .chain(scheme.ansi.iter())
                .any(|color| !is_hex_color(color))
            {
                return Err(AppError::invalid("自定义终端颜色必须使用 #RRGGBB"));
            }
        }
        self.custom_color_scheme_id = self
            .custom_color_scheme_id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty());
        if self
            .custom_color_scheme_id
            .as_ref()
            .is_some_and(|id| !ids.contains(id))
        {
            return Err(AppError::invalid("自定义终端色盘引用不存在"));
        }
        self.inline_suggestion = self.inline_suggestion.normalized();
        self.keyword_highlights = self.keyword_highlights.validated()?;
        Ok(self)
    }
}

/// Maintain the old behavior for missing fields, without relying on serde’s default handling of bool values, which assigns them to “false”.
fn default_enabled() -> bool {
    true
}

/// Default thresholds for background notifications that are compatible with old behaviors; zero is interpreted by the caller as “off”.
fn default_background_command_notify_seconds() -> u32 {
    10
}

/// By default, the contrast setting does not affect the color of terminal text.
fn default_minimum_contrast() -> f32 {
    1.0
}

/// Check each character strictly as an ASCII byte, to prevent panics caused by slicing non-ASCII characters.
fn is_hex_color(color: &str) -> bool {
    let bytes = color.as_bytes();
    bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit)
}

/// Reject high-cost backtracking features and zero-width matching. The terminal output path only accepts a subset of regular expressions that operate within a limited time frame.
fn validate_keyword_regex(pattern: &str) -> AppResult<()> {
    if pattern.contains("(?=")
        || pattern.contains("(?!")
        || pattern.contains("(?<=")
        || pattern.contains("(?<!")
        || pattern.contains("\\1")
        || pattern.contains("\\2")
        || pattern.contains("\\k")
    {
        return Err(AppError::invalid("关键词正则不支持查找断言或回溯引用"));
    }
    let regex = Regex::new(pattern).map_err(|_| AppError::invalid("关键词正则格式无效"))?;
    const PROBES: [&str; 6] = ["", "a", "0", " ", "中", "ERROR"];
    if PROBES.iter().any(|probe| {
        regex
            .find_iter(probe)
            .any(|matched| matched.start() == matched.end())
    }) {
        return Err(AppError::invalid("关键词正则不能匹配空文本"));
    }
    Ok(())
}

/// Standardize the colors of themes, and reject any configurations that cannot be mapped to GPUI-compatible colors.
fn normalize_color_pair(pair: &mut TerminalKeywordHighlightColorPair) -> AppResult<()> {
    normalize_hex_color(&mut pair.foreground)?;
    normalize_hex_color(&mut pair.background)
}

/// It is ensured that non-empty colors match the format #RRGGBB. Blank values are treated as colors that have not been covered.
fn normalize_hex_color(color: &mut Option<String>) -> AppResult<()> {
    let Some(value) = color.as_mut() else {
        return Ok(());
    };
    *value = value.trim().to_ascii_uppercase();
    if value.is_empty() {
        *color = None;
        return Ok(());
    }
    if value.len() != 7
        || !value.starts_with('#')
        || !value[1..].bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(AppError::invalid("关键词颜色必须使用 #RRGGBB"));
    }
    Ok(())
}

/// Custom themes become visible only when foreground or background colors are specified.
fn has_custom_color(pair: &TerminalKeywordHighlightColorPair) -> bool {
    pair.foreground.is_some() || pair.background.is_some()
}

#[cfg(test)]
#[path = "../../../tests/unit/terminal_settings_wp1b.rs"]
mod wp1b_tests;
