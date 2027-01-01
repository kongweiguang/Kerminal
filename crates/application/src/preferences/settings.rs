//! Application projection, field definitions, and domain validation settings can be configured. Disk encoding/decoding is handled by the Infrastructure component.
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
/// Set the stable application projection used in the use case; it does not directly describe any TOML table hierarchy.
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
    /// Whether to perform silent updates every 24 hours after startup and during operation. This option is enabled by default.
    #[serde(default = "default_auto_check_updates")]
    pub auto_check_updates: bool,
    /// Plugin directory address. An empty string indicates the official default value. Any non-empty value must be a valid HTTP(S) address.
    ///
    /// It is advisable to perform verification here before saving, to avoid discrepancies between
    /// the interface, combination roots, and infrastructure when dealing with empty values and URL
    /// rules. Custom sources can include local area networks, loop addresses, and non-default
    /// ports. Therefore, it is better to reuse the contract for plugin assets rather than creating
    /// a separate allowlist.
    #[serde(default)]
    pub plugin_catalog_url: String,
    pub agent_launcher: AgentLauncherSettings,
    pub sftp: SftpPerformanceSettings,
    pub tool_rail: ToolRailSettings,
    pub workbench_layout: WorkbenchLayoutSettings,
}

impl Default for SettingsSnapshot {
    /// Products that provide default values for newly installed systems and those with missing configuration documents will not generate these files during the initial startup.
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
    /// Verify the editable range and retain the actions selected by users. This helps prevent the re-enabling of previously removed actions during regular operations.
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
        // An empty string is an explicit representation of the official default source. Non-empty
        // addresses must comply with the shared HTTP(S) contract. Otherwise, the save operation
        // will succeed, but the runtime operation will fail. In this case, the settings page will
        // be separated from the actual source.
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

/// In the old configuration, automatic verification of missing fields was not available. However, with the new installation, background silent updates are now enabled by default.
const fn default_auto_check_updates() -> bool {
    true
}

/// Depth-based theme strategy; the value follows the current enumeration spelling used in disk TOML files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}

/// The application interface uses a built-in color palette; the terminal’s ANSI format and cursor colors are controlled independently.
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
    /// The order of built-in options is determined as a stable sequence for the configuration interface, thereby avoiding the need to maintain separate lists for display and persistence.
    pub const ALL: [Self; 6] = [
        Self::Kerminal,
        Self::JetBrains,
        Self::Fleet,
        Self::Xcode,
        Self::Claude,
        Self::VsCode,
    ];

    /// Returns a stable format that is consistent with TOML serialization, thereby avoiding the use of localized tags as configuration values.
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

/// Set the interface language policy. “System” means continuing to use the current language setting of the application.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InterfaceLanguage {
    #[default]
    System,
    ZhCn,
    EnUs,
}

/// The density of the dashboard interface remains consistent with that of the older TOML enumeration format.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InterfaceDensity {
    #[default]
    Compact,
    Comfortable,
    Spacious,
}

/// Method for applying the background image.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BackgroundFit {
    #[default]
    Cover,
    Contain,
    Tile,
}

/// The method used to combine the system background when the window is transparent. This option only applies under `window_opacity < 100`. For opaque windows, the native opaque surface method is always used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WindowBackdrop {
    /// It appears beneath the desktop and overlays the platform background with a blurred effect (for Windows Acrylic, macOS NSVisualEffectView, and Linux Wayland).
    #[default]
    Blurred,
    /// The pure Alpha color blends seamlessly with the desktop and lower-level windows, without any overlapping or blurring effects.
    Transparent,
}

/// The UI settings in the one-time loading results correspond to the original file revision. Files that are missing are indicated as “None”, meaning they have not been persisted yet.
#[derive(Debug, Clone, PartialEq)]
pub struct VersionedSettings {
    pub settings: SettingsSnapshot,
    pub revision: Option<ConfigRevision>,
}
