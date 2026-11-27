//! 终端外观、输入建议与关键词高亮的持久化设置契约。
//!
//! @author kongweiguang

use std::collections::HashSet;

use regex::Regex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{AppError, AppResult};

/// 终端配色 preset；GPUI 渲染器负责把逻辑 preset 映射到当前主题。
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

/// 响铃设置只保存意图，后续运行态分别实现视觉、声音和通知反馈。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalBellMode {
    None,
    #[default]
    Visual,
    Sound,
    Notification,
}

/// 自定义色盘与 Copy 预设分开存储，ANSI 顺序与终端标准 16 色一致。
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

/// 终端光标形态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalCursorStyle {
    #[default]
    Block,
    Bar,
    Underline,
}

/// 终端普通文本字重。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalFontWeight {
    #[default]
    Normal,
    Medium,
    Bold,
}

/// 终端右键的明确动作。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalRightClickBehavior {
    None,
    Paste,
    #[default]
    Menu,
}

/// inline suggestion 接受键。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalInlineSuggestionAcceptKey {
    Disabled,
    #[default]
    RightArrow,
}

/// 命令候选的呈现模式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalCommandSuggestionPresentation {
    Off,
    Inline,
    #[default]
    InlineAndMenu,
}

/// 命令建议菜单触发键。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalCommandSuggestionMenuShortcut {
    #[default]
    CtrlSpace,
}

/// 远端建议缓存刷新策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalCommandSuggestionRemoteRefresh {
    Off,
    #[default]
    Safe,
}

/// inline suggestion 的可独立启停来源。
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
    /// 缺字段时维持旧版启用的五类 provider。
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

/// 终端命令 inline 与菜单建议的行为参数。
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
    /// 保持旧版右方向接受、inline+menu 和远端安全刷新默认值。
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
    /// 沿用旧版建议开关的互斥规则，并限制本地诊断保留期避免无界增长。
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

/// 关键词的匹配模式。
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum TerminalKeywordHighlightMatchMode {
    #[default]
    Literal,
    WholeWord,
    Regex,
}

/// 关键词高亮预置色。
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

/// 单主题下可选的自定义前景和背景颜色。
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct TerminalKeywordHighlightColorPair {
    pub foreground: Option<String>,
    pub background: Option<String>,
}

/// 浅色和深色主题分别使用的自定义高亮颜色。
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct TerminalKeywordHighlightCustomColors {
    pub light: TerminalKeywordHighlightColorPair,
    pub dark: TerminalKeywordHighlightColorPair,
}

/// 关键词命中后的轻量动作；默认不触发额外通知。
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum TerminalKeywordTriggerAction {
    #[default]
    None,
    Notify,
    TabBadge,
}

/// 单条关键词规则；数组顺序决定重叠匹配时的优先级。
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
    /// 只为 TOML 反序列化提供字段缺省；无 pattern 的规则仍会被 validated 拒绝。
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
    /// 在设置用例边界创建带稳定 UUID 的新规则，避免 UI 自行定义持久身份。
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

/// 全局终端关键词高亮和有序规则集合。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct TerminalKeywordHighlightSettings {
    pub enabled: bool,
    pub rules: Vec<TerminalKeywordHighlightRule>,
}

impl Default for TerminalKeywordHighlightSettings {
    /// 高亮默认可用，但不额外预置会改变现有终端文本颜色的规则。
    fn default() -> Self {
        Self {
            enabled: true,
            rules: Vec::new(),
        }
    }
}

impl TerminalKeywordHighlightSettings {
    /// 验证规则身份、长度、regex 运行时边界与主题色，拒绝零宽和回溯特性。
    pub(super) fn validated(mut self) -> AppResult<Self> {
        if self.rules.len() > 64 {
            return Err(AppError::invalid("关键词高亮规则不能超过 64 条"));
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

/// 终端关键视觉、输入行为与显示开关，rendererType 刻意不建模以保留旧文件字段但不暴露失效选项。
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
    /// 旧文件缺少单一主题字段时保留来源事实；此状态只存在于读取结果，不写入 TOML。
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
    /// 右侧栏 Agent 的终端写入是否进入可见终端；关闭后只允许显式 headless 会话。
    ///
    /// 默认保持旧行为（可见终端），避免升级后改变既有交互；路由判定仍由 MCP
    /// 在每次请求时读取已提交设置，不额外缓存或要求重启。
    ///
    /// @author kongweiguang
    pub agent_commands_in_terminal: bool,
    pub inline_suggestion: TerminalInlineSuggestionSettings,
    pub keyword_highlights: TerminalKeywordHighlightSettings,
    pub scrollback: u32,
}

impl Default for TerminalSettings {
    /// 与现行 settings.toml 的终端默认值一致，避免初次读取改变用户体验。
    fn default() -> Self {
        Self {
            auto_reconnect: true,
            color_scheme: TerminalColorScheme::Kerminal,
            light_color_scheme: TerminalColorScheme::Kerminal,
            dark_color_scheme: TerminalColorScheme::Kerminal,
            custom_color_scheme_id: None,
            custom_color_schemes: Vec::new(),
            bell_mode: TerminalBellMode::Visual,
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
    /// 在窗口外观已知后一次性归并旧浅深选择；只改变快照，磁盘更新仍走原有 CAS 保存。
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

    /// 在设置边界统一校验新字段，再收敛已有建议和关键词配置。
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

/// 保持缺失字段的旧行为，不依赖 serde 对 bool 的默认 false。
fn default_enabled() -> bool {
    true
}

/// 与旧行为兼容的后台通知默认阈值；零由调用方解释为关闭。
fn default_background_command_notify_seconds() -> u32 {
    10
}

/// 对比度默认不额外改写终端文字色。
fn default_minimum_contrast() -> f32 {
    1.0
}

/// 严格按 ASCII 字节检查，避免非 ASCII 字符切片触发 panic。
fn is_hex_color(color: &str) -> bool {
    let bytes = color.as_bytes();
    bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit)
}

/// 拒绝高成本回溯特征与零宽匹配，终端输出路径只接受有限时间 regex 子集。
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

/// 规范化主题颜色并拒绝无法映射成 GPUI 颜色的配置。
fn normalize_color_pair(pair: &mut TerminalKeywordHighlightColorPair) -> AppResult<()> {
    normalize_hex_color(&mut pair.foreground)?;
    normalize_hex_color(&mut pair.background)
}

/// 保证非空颜色符合 #RRGGBB，空白值被当作未覆盖颜色。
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

/// 自定义主题只有提供前景色或背景色时才有可见效果。
fn has_custom_color(pair: &TerminalKeywordHighlightColorPair) -> bool {
    pair.foreground.is_some() || pair.background.is_some()
}

#[cfg(test)]
mod wp1b_tests {
    use super::*;
    use crate::preferences::SettingsSnapshot;

    /// 生成完整的 16 色样本，供引用和格式边界共用。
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

    /// 旧设置与旧规则缺省新字段，不能因为升级改变已有用户行为。
    #[test]
    fn legacy_fields_default_and_enum_names_are_stable() {
        let terminal: TerminalSettings = serde_json::from_str("{}").expect("legacy terminal");
        assert_eq!(terminal.bell_mode, TerminalBellMode::Visual);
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

    /// 自定义色盘必须引用存在的唯一 ID，颜色只能是完整 ASCII 六位 RGB。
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

    /// 数值、Unicode 字符数和控制字符均在保存及 validator 共用的边界拒绝。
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
}
