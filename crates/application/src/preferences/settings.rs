//! 设置应用投影、字段定义与领域校验；磁盘编解码由 Infrastructure 负责。
//!
//! @author kongweiguang

use kerminal_domain::preferences::ConfigRevision;
use serde::{Deserialize, Serialize};

use crate::{AppError, AppResult};

mod advanced;
mod keybindings;
mod mcp;
mod terminal;

use self::keybindings::default_keybindings;
pub use advanced::{
    AgentLauncherSettings, CustomAgentDefinition, DesktopNotificationSettings,
    ExternalLaunchSettings, ExternalLaunchToolSetting, SftpPerformanceSettings,
    ToolRailPanelPlacement, ToolRailSettings, ToolRailToolId, ToolbarItemId, ToolbarZone,
    WorkbenchActionItemId, WorkbenchLayoutSettings,
};
pub use keybindings::{KeybindingPreference, KeybindingScope};
pub use mcp::{McpBindMode, McpSettings};
pub use terminal::{
    CustomTerminalColorScheme, MAX_KEYWORD_HIGHLIGHT_RULES, TerminalBellMode, TerminalColorScheme,
    TerminalCommandSuggestionMenuShortcut, TerminalCommandSuggestionPresentation,
    TerminalCommandSuggestionRemoteRefresh, TerminalCursorStyle, TerminalFontWeight,
    TerminalInlineSuggestionAcceptKey, TerminalInlineSuggestionProviderSettings,
    TerminalInlineSuggestionSettings, TerminalKeywordHighlightColorPair,
    TerminalKeywordHighlightCustomColors, TerminalKeywordHighlightMatchMode,
    TerminalKeywordHighlightRule, TerminalKeywordHighlightSettings, TerminalKeywordHighlightStyle,
    TerminalKeywordTriggerAction, TerminalRightClickBehavior, TerminalSettings,
};
/// 设置用例使用的稳定应用投影；它不直接描述任何 TOML 表层级。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsSnapshot {
    pub theme_mode: ThemeMode,
    #[serde(default)]
    pub app_color_scheme: AppColorScheme,
    pub interface_language: InterfaceLanguage,
    pub interface_density: InterfaceDensity,
    pub background_enabled: bool,
    pub background_fit: BackgroundFit,
    pub background_image_path: String,
    pub background_opacity: u8,
    pub window_opacity: u8,
    #[serde(default)]
    pub window_backdrop: WindowBackdrop,
    pub terminal: TerminalSettings,
    pub keybindings: Vec<KeybindingPreference>,
    pub desktop_notifications: DesktopNotificationSettings,
    pub external_launch: ExternalLaunchSettings,
    #[serde(default)]
    pub mcp: McpSettings,
    /// 是否在启动后及运行期间每 24 小时后台静默检查应用更新；默认开启。
    #[serde(default = "default_auto_check_updates")]
    pub auto_check_updates: bool,
    /// 插件目录地址；空串表示官方默认，非空时必须是合法 HTTP(S) 地址。
    ///
    /// 保存前统一在这里校验，避免界面、组合根和基础设施各自解释空值与 URL 规则。
    /// 自定义来源允许局域网、回环和非默认端口，因此复用插件资产 URL 契约而不是
    /// 另建白名单。
    #[serde(default)]
    pub plugin_catalog_url: String,
    pub agent_launcher: AgentLauncherSettings,
    pub sftp: SftpPerformanceSettings,
    pub tool_rail: ToolRailSettings,
    pub workbench_layout: WorkbenchLayoutSettings,
}

impl Default for SettingsSnapshot {
    /// 提供新安装和缺失设置文档的产品缺省值，不在首次启动时写出文件。
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            theme_mode: ThemeMode::Dark,
            app_color_scheme: AppColorScheme::default(),
            interface_language: InterfaceLanguage::System,
            interface_density: InterfaceDensity::Compact,
            background_enabled: false,
            background_fit: BackgroundFit::Cover,
            background_image_path: String::new(),
            background_opacity: 100,
            window_opacity: 100,
            window_backdrop: WindowBackdrop::default(),
            terminal: TerminalSettings::default(),
            keybindings: default_keybindings(),
            desktop_notifications: DesktopNotificationSettings::default(),
            external_launch: ExternalLaunchSettings::default(),
            mcp: McpSettings::default(),
            auto_check_updates: default_auto_check_updates(),
            plugin_catalog_url: String::new(),
            agent_launcher: AgentLauncherSettings::default(),
            sftp: SftpPerformanceSettings::default(),
            tool_rail: ToolRailSettings::default(),
            workbench_layout: WorkbenchLayoutSettings::default(),
        }
    }
}

impl SettingsSnapshot {
    /// 校验可编辑范围并保留用户选定的动作集合，避免日常读取重新启用已移除动作。
    ///
    /// @author kongweiguang
    pub fn validated(mut self) -> AppResult<Self> {
        self.background_image_path = self.background_image_path.trim().to_owned();
        if self.background_image_path.len() > 1024 {
            return Err(AppError::invalid("背景图路径不能超过 1024 个字符"));
        }
        self.background_opacity = self.background_opacity.min(100);
        self.window_opacity = self.window_opacity.clamp(35, 100);
        self.terminal.font_family = self.terminal.font_family.trim().to_owned();
        if self.terminal.font_family.is_empty() || self.terminal.font_family.len() > 160 {
            return Err(AppError::invalid("终端字体配置无效"));
        }
        if !(10..=24).contains(&self.terminal.font_size) {
            return Err(AppError::invalid("终端字号需要在 10 到 24 之间"));
        }
        if !(1.0..=1.8).contains(&self.terminal.line_height) {
            return Err(AppError::invalid("终端行高需要在 1.0 到 1.8 之间"));
        }
        if !(1_000..=50_000).contains(&self.terminal.scrollback) {
            return Err(AppError::invalid("滚屏缓冲需要在 1000 到 50000 行之间"));
        }
        self.terminal = self.terminal.validated()?;
        self.desktop_notifications = self.desktop_notifications.normalized();
        self.external_launch = self.external_launch.normalized();
        self.mcp = self.mcp.validated()?;
        // 空串是官方默认来源的显式表示；非空地址必须符合共享 HTTP(S) 契约，
        // 否则保存成功后再切运行态才失败，会把设置页与真实来源分开。
        self.plugin_catalog_url = self.plugin_catalog_url.trim().to_owned();
        if self.plugin_catalog_url.len() > 2048 {
            return Err(AppError::invalid("插件目录地址不能超过 2048 个字符"));
        }
        if !self.plugin_catalog_url.is_empty()
            && kerminal_plugin_protocol::validate_asset_url(&self.plugin_catalog_url).is_err()
        {
            return Err(AppError::invalid("插件目录地址无效"));
        }
        self.agent_launcher = self.agent_launcher.validated()?;
        self.sftp = self.sftp.normalized();
        self.tool_rail = self.tool_rail.normalized();
        self.workbench_layout = self.workbench_layout.normalized();
        let mut actions = std::collections::BTreeSet::new();
        if self.keybindings.iter().any(|binding| {
            binding.action.trim().is_empty()
                || binding.binding.len() > 128
                || binding.windows_binding.len() > 128
                || binding.mac_binding.len() > 128
                || binding
                    .linux_binding
                    .as_ref()
                    .is_some_and(|value| value.len() > 128)
                || !actions.insert(binding.action.clone())
        }) {
            return Err(AppError::invalid("快捷键配置重复或超出长度限制"));
        }
        Ok(self)
    }
}

/// 缺失自动检查字段的旧配置与新安装统一默认启用后台静默更新检测。
const fn default_auto_check_updates() -> bool {
    true
}

/// 深浅色主题策略；值沿用磁盘 TOML 的现行枚举拼写。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}

/// 应用界面的内置色板；终端 ANSI 与光标颜色由独立设置控制。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AppColorScheme {
    #[default]
    Kerminal,
    #[serde(rename = "jetbrains")]
    JetBrains,
    Fleet,
    Xcode,
    Claude,
    #[serde(rename = "vscode")]
    VsCode,
}

impl AppColorScheme {
    /// 内置选项顺序作为设置界面的稳定顺序，避免显示与持久化各自维护列表。
    pub const ALL: [Self; 6] = [
        Self::Kerminal,
        Self::JetBrains,
        Self::Fleet,
        Self::Xcode,
        Self::Claude,
        Self::VsCode,
    ];

    /// 返回与 TOML 序列化一致的稳定标识，避免用本地化标签作为配置值。
    ///
    /// @author kongweiguang
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Kerminal => "kerminal",
            Self::JetBrains => "jetbrains",
            Self::Fleet => "fleet",
            Self::Xcode => "xcode",
            Self::Claude => "claude",
            Self::VsCode => "vscode",
        }
    }
}

/// 设置界面语言策略；System 表示沿用当前应用语言选择。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InterfaceLanguage {
    #[default]
    System,
    ZhCn,
    EnUs,
}

/// 工作台界面密度，与旧版 TOML 枚举保持一致。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InterfaceDensity {
    #[default]
    Compact,
    Comfortable,
    Spacious,
}

/// 背景图铺放方式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BackgroundFit {
    #[default]
    Cover,
    Contain,
    Tile,
}

/// 窗口透明时的系统背景合成方式；仅在 `window_opacity < 100` 时生效，不透明窗口始终使用原生不透明表面。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WindowBackdrop {
    /// 透出桌面并叠加平台背景模糊（Windows Acrylic、macOS NSVisualEffectView、Linux Wayland 模糊）。
    #[default]
    Blurred,
    /// 纯 Alpha 透出桌面与下层窗口，不叠加模糊。
    Transparent,
}

/// 一次加载结果中的 UI 设置与原始文件 revision；缺失文件以 None 表示尚未持久化。
#[derive(Debug, Clone, PartialEq)]
pub struct VersionedSettings {
    pub settings: SettingsSnapshot,
    pub revision: Option<ConfigRevision>,
}
