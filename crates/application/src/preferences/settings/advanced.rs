//! Notify, initiate externally, transfer, configure the toolbar and Agent Launcher settings related to the contract.
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{AppError, AppResult};

/// Desktop notification policies: The duration field is expressed in milliseconds, and there are boundaries regarding how long notifications can be displayed.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct DesktopNotificationSettings {
    pub enabled: bool,
    pub background_only: bool,
    pub important_only: bool,
    pub min_duration_ms: u32,
    pub throttle_ms: u32,
}

impl Default for DesktopNotificationSettings {
    /// Same as the default notification policy in the old version: it helps prevent any interruptions during the migration process.
    fn default() -> Self {
        Self {
            enabled: false,
            background_only: true,
            important_only: false,
            min_duration_ms: 10_000,
            throttle_ms: 30_000,
        }
    }
}

impl DesktopNotificationSettings {
    /// Limit the frequency of notifications to a safe range as supported by the old product, to avoid notification storms caused by zero intervals.
    pub(super) fn normalized(mut self) -> Self {
        self.min_duration_ms = self.min_duration_ms.clamp(1_000, 120_000);
        self.throttle_ms = self.throttle_ms.min(600_000);
        self
    }
}

/// It can be recognized by compatible clients in external SSH startup requests.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ExternalLaunchToolSetting {
    Putty,
    Mobaxterm,
    Xshell,
    Securecrt,
    Openssh,
    SftpClient,
    KerminalNative,
}

/// Receiving user-level policies related to third-party terminal parameters and protocol URLs.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct ExternalLaunchSettings {
    pub enabled: bool,
    pub accept_vendor_args: bool,
    pub auto_open_sftp: bool,
    pub disabled_tools: Vec<ExternalLaunchToolSetting>,
}

impl Default for ExternalLaunchSettings {
    /// The existing compatible access points must remain available. However, the SFTP connection will only be enabled if the user explicitly grants permission for it to do so.
    fn default() -> Self {
        Self {
            enabled: true,
            accept_vendor_args: true,
            auto_open_sftp: false,
            disabled_tools: Vec::new(),
        }
    }
}

impl ExternalLaunchSettings {
    /// Disables the deduplication of duplicate items. This ensures that user preferences are not rearranged during saving.
    pub(super) fn normalized(mut self) -> Self {
        let mut unique = Vec::with_capacity(self.disabled_tools.len());
        for tool in self.disabled_tools {
            if !unique.contains(&tool) {
                unique.push(tool);
            }
        }
        self.disabled_tools = unique;
        self
    }
}

/// Custom launch agents that can be saved in the Agent Launcher.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CustomAgentDefinition {
    pub id: String,
    pub name: String,
    pub command: String,
}

impl CustomAgentDefinition {
    /// Generate custom Agent IDs in a stable format at the application boundary, to avoid reliance on the UI for identity encoding.
    pub fn new(name: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            name: name.into(),
            command: command.into(),
        }
    }
}

/// Global Agent Launcher allows selection of status and custom startup commands.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentLauncherSettings {
    pub selected_agent_key: String,
    pub custom_agents: Vec<CustomAgentDefinition>,
}

impl Default for AgentLauncherSettings {
    /// In the old version, the built-in Codex is selected by default, and no custom commands are created initially.
    fn default() -> Self {
        Self {
            selected_agent_key: "builtin:codex".to_owned(),
            custom_agents: Vec::new(),
        }
    }
}

impl AgentLauncherSettings {
    /// Perform verification to ensure that references are properly closed before saving the configuration. This prevents the selected custom key from pointing to undefined locations.
    pub(super) fn validated(mut self) -> AppResult<Self> {
        if self.custom_agents.len() > 32 {
            return Err(AppError::invalid("自定义 Agent 最多保存 32 个"));
        }
        let mut ids = BTreeSet::new();
        let mut names = BTreeSet::new();
        for agent in &mut self.custom_agents {
            let id = Uuid::parse_str(agent.id.trim())
                .map_err(|_| AppError::invalid("自定义 Agent id 必须是有效 UUID"))?;
            agent.id = id.to_string();
            agent.name = agent.name.trim().to_owned();
            agent.command = agent.command.trim().to_owned();
            if agent.name.is_empty() || agent.name.chars().count() > 64 {
                return Err(AppError::invalid(
                    "自定义 Agent 名称不能为空或超过 64 个字符",
                ));
            }
            if agent.command.is_empty() || agent.command.chars().count() > 4096 {
                return Err(AppError::invalid(
                    "自定义 Agent 命令不能为空或超过 4096 个字符",
                ));
            }
            if !ids.insert(agent.id.clone()) || !names.insert(agent.name.to_lowercase()) {
                return Err(AppError::invalid("自定义 Agent 的 ID 和名称都必须唯一"));
            }
        }
        self.selected_agent_key = self.selected_agent_key.trim().to_owned();
        if !matches!(
            self.selected_agent_key.as_str(),
            "builtin:codex" | "builtin:claude" | "builtin:pi"
        ) {
            let id = self
                .selected_agent_key
                .strip_prefix("custom:")
                .and_then(|value| Uuid::parse_str(value).ok())
                .map(|id| id.to_string())
                .ok_or_else(|| AppError::invalid("Agent 选择项不受支持"))?;
            if !ids.contains(&id) {
                return Err(AppError::invalid("选中的自定义 Agent 不存在"));
            }
            self.selected_agent_key = format!("custom:{id}");
        }
        Ok(self)
    }
}

/// Settings for SFTP concurrency and pending windows.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct SftpPerformanceSettings {
    pub global_transfers: usize,
    pub host_transfers: usize,
    pub pipeline_depth: usize,
    pub packet_bytes: u32,
    /// The disk contract uses `idleTimeoutSeconds`; the renaming in older versions is only handled through one-time data migration.
    pub idle_timeout_seconds: u16,
}

impl Default for SftpPerformanceSettings {
    /// In cases where certain fields are missing, the current default limits for concurrency and 2 MiB of in-transit data will be used instead.
    fn default() -> Self {
        Self {
            global_transfers: 4,
            host_transfers: 2,
            pipeline_depth: 8,
            packet_bytes: 256 * 1024,
            idle_timeout_seconds: 180,
        }
    }
}

impl SftpPerformanceSettings {
    /// Concurrency and network resources are limited. The number of tasks that can run on a single host cannot exceed the global budget.
    pub(super) fn normalized(mut self) -> Self {
        self.global_transfers = self.global_transfers.clamp(1, 16);
        self.host_transfers = self.host_transfers.clamp(1, 8).min(self.global_transfers);
        self.pipeline_depth = self.pipeline_depth.clamp(1, 256);
        self.packet_bytes = self.packet_bytes.clamp(32 * 1024, 256 * 1024);
        self.idle_timeout_seconds = self.idle_timeout_seconds.clamp(30, 3600);
        self
    }
}

/// The stable layout intention of the global workbench; dimensions are in logical pixels and do not include any separation slots.
///
/// @author kongweiguang
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct WorkbenchLayoutSettings {
    pub host_sidebar_collapsed: bool,
    pub host_sidebar_width: u16,
    /// Save with a sparse format, using the stable ToolId. For items that are missing, continue to use the dynamic default width of the corresponding tool.
    pub dock_panel_widths: BTreeMap<ToolRailToolId, u16>,
    pub top_panel_height: u16,
    pub bottom_panel_height: u16,
}

impl Default for WorkbenchLayoutSettings {
    /// If there are missing fields or new configurations, the layout used during the first startup of the current workspace will be retained. No configurations will be written during reading.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            host_sidebar_collapsed: false,
            host_sidebar_width: 220,
            dock_panel_widths: BTreeMap::new(),
            top_panel_height: 240,
            bottom_panel_height: 240,
        }
    }
}

impl WorkbenchLayoutSettings {
    /// Limit the persistent layout to within the interactive range of the workbench; the responsive clamping dimensions are still temporarily projected by Root without being written back.
    ///
    /// @author kongweiguang
    pub(super) fn normalized(mut self) -> Self {
        self.host_sidebar_width = self.host_sidebar_width.clamp(168, 360);
        for width in self.dock_panel_widths.values_mut() {
            *width = (*width).clamp(130, 1_360);
        }
        self.top_panel_height = self.top_panel_height.clamp(180, 4_000);
        self.bottom_panel_height = self.bottom_panel_height.clamp(180, 4_000);
        self
    }
}
/// Right rail tool identifiers; the built-in names remain unchanged, and valid new contributions are processed according to the original strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ToolRailToolId {
    Context,
    AgentLauncher,
    Sftp,
    Containers,
    Snippets,
    Tmux,
    Ports,
    System,
    Logs,
    Plugin(PluginToolRailId),
}

/// External contributions include plugin namespaces. A maximum of 192 bytes can be used for manifests, while copy identities and bounded storage are still supported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PluginToolRailId {
    bytes: [u8; 192],
    len: u8,
}

impl ToolRailToolId {
    /// Reused registration verification and historical mappings are also preserved in their entirety, without any truncation or hashing operations. Namespace contributions are also stored as complete identities, without any modifications.
    ///
    /// @author kongweiguang
    pub fn from_id(value: &str) -> Result<Self, crate::plugins::PluginRegistryError> {
        let _ = crate::plugins::ToolId::new(value)?;
        Ok(match value {
            "context" => Self::Context,
            "agentLauncher" => Self::AgentLauncher,
            "sftp" => Self::Sftp,
            "containers" => Self::Containers,
            "snippets" => Self::Snippets,
            "tmux" => Self::Tmux,
            "ports" => Self::Ports,
            "system" => Self::System,
            "logs" => Self::Logs,
            _ => {
                let mut bytes = [0; 192];
                bytes[..value.len()].copy_from_slice(value.as_bytes());
                Self::Plugin(PluginToolRailId {
                    bytes,
                    len: value.len() as u8,
                })
            }
        })
    }

    /// Persistence and factory lookup use the same stable string. The displayed name cannot change the identity of the object.
    ///
    /// @author kongweiguang
    pub fn as_str(&self) -> &str {
        match self {
            Self::Context => "context",
            Self::AgentLauncher => "agentLauncher",
            Self::Sftp => "sftp",
            Self::Containers => "containers",
            Self::Snippets => "snippets",
            Self::Tmux => "tmux",
            Self::Ports => "ports",
            Self::System => "system",
            Self::Logs => "logs",
            Self::Plugin(id) => std::str::from_utf8(&id.bytes[..usize::from(id.len)])
                .expect("tool identity is copied from validated UTF-8"),
        }
    }
}

impl Serialize for ToolRailToolId {
    /// Both TOML table keys and arrays use string encoding, ensuring that the existing configuration format remains unchanged.
    ///
    /// @author kongweiguang
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ToolRailToolId {
    /// Tools that are not registered yet still remain valid. After registration, these tools can be reused with their original preferences.
    ///
    /// @author kongweiguang
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::from_id(&value).map_err(serde::de::Error::custom)
    }
}

/// The docking method of the tool panel in the workspace.
///
/// @author kongweiguang
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ToolRailPanelPlacement {
    #[default]
    Attached,
    Left,
    Top,
    Bottom,
    Center,
}

/// The workbench includes built-in toolbar icons. These icons are not intended to be placed in any dockable panels, to prevent interference with the functionality of the tool panel.
///
/// @author kongweiguang
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkbenchActionItemId {
    ToggleHostSidebar,
    CommandPalette,
    Settings,
    CreateHost,
    SftpWorkbench,
}

impl WorkbenchActionItemId {
    /// When the stable camelCase configuration key fails to identify the built-in action, the caller will fall back to tool ID parsing.
    ///
    /// @author kongweiguang
    pub fn from_id(value: &str) -> Option<Self> {
        match value {
            "toggleHostSidebar" => Some(Self::ToggleHostSidebar),
            "commandPalette" => Some(Self::CommandPalette),
            "settings" => Some(Self::Settings),
            "createHost" => Some(Self::CreateHost),
            "sftpWorkbench" => Some(Self::SftpWorkbench),
            _ => None,
        }
    }

    /// Returns a stable action string that is consistent with TOML keys and serialization mechanisms.
    ///
    /// @author kongweiguang
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ToggleHostSidebar => "toggleHostSidebar",
            Self::CommandPalette => "commandPalette",
            Self::Settings => "settings",
            Self::CreateHost => "createHost",
            Self::SftpWorkbench => "sftpWorkbench",
        }
    }
}

/// The toolbar icons are positioned within the six designated areas on the workspace.
///
/// @author kongweiguang
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolbarZone {
    TopLeft,
    TopRight,
    LeftBottom,
    LeftBottomRight,
    #[default]
    RightMain,
    RightBottom,
}

/// Unified toolbar icon design: All actions and tools within the integrated workspace are grouped together, with shared sorting mechanisms, partitioning options, and controls for showing or hiding elements.
///
/// @author kongweiguang
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ToolbarItemId {
    Action(WorkbenchActionItemId),
    Tool(ToolRailToolId),
}

impl ToolbarItemId {
    /// First, five built-in action IDs are matched. Then, a tool-specific ID is used for verification. The system strictly adheres to the plugin namespace rules, thereby preventing the acceptance of invalid values.
    ///
    /// @author kongweiguang
    pub fn from_id(value: &str) -> Result<Self, crate::plugins::PluginRegistryError> {
        if let Some(action) = WorkbenchActionItemId::from_id(value) {
            return Ok(Self::Action(action));
        }
        ToolRailToolId::from_id(value).map(Self::Tool)
    }

    /// Returns a stable and durable string, which can be reused as keys for TOML array items.
    ///
    /// @author kongweiguang
    pub fn as_str(&self) -> &str {
        match self {
            Self::Action(action) => action.as_str(),
            Self::Tool(tool) => tool.as_str(),
        }
    }

    /// Returns the default global order of all 13 built-in toolbar items, including those used for configuring new settings and filling in missing items.
    ///
    /// In the top-right corner of the sidebar, there are two default elements: the transfer
    /// interface and the command panel. The search button is located close to the window’s control
    /// area. At the bottom of the host sidebar, there are additional buttons for setting options,
    /// as well as links to create new files or import data.
    ///
    /// @author kongweiguang
    pub fn default_toolbar_order() -> Vec<Self> {
        vec![
            Self::Action(WorkbenchActionItemId::ToggleHostSidebar),
            Self::Action(WorkbenchActionItemId::SftpWorkbench),
            Self::Action(WorkbenchActionItemId::CommandPalette),
            Self::Action(WorkbenchActionItemId::Settings),
            Self::Action(WorkbenchActionItemId::CreateHost),
            Self::Tool(ToolRailToolId::AgentLauncher),
            Self::Tool(ToolRailToolId::Sftp),
            Self::Tool(ToolRailToolId::Snippets),
            Self::Tool(ToolRailToolId::Tmux),
            Self::Tool(ToolRailToolId::Ports),
            Self::Tool(ToolRailToolId::System),
            Self::Tool(ToolRailToolId::Logs),
            Self::Tool(ToolRailToolId::Containers),
        ]
    }

    /// The default partitions for each toolbar item are as follows: The host column switch is
    /// located at the top left, while the transfer workbench and command panel are located at the
    /// top right. Settings and new/import operations are located on the left and bottom sides of
    /// the interface. Logs are located at the bottom right, and other tools are located in the main
    /// area of the right rail.
    ///
    /// @author kongweiguang
    pub fn default_zone(&self) -> ToolbarZone {
        match self {
            Self::Action(WorkbenchActionItemId::ToggleHostSidebar) => ToolbarZone::TopLeft,
            Self::Action(
                WorkbenchActionItemId::SftpWorkbench | WorkbenchActionItemId::CommandPalette,
            ) => ToolbarZone::TopRight,
            Self::Action(WorkbenchActionItemId::Settings) => ToolbarZone::LeftBottom,
            Self::Action(WorkbenchActionItemId::CreateHost) => ToolbarZone::LeftBottomRight,
            Self::Tool(ToolRailToolId::Logs) => ToolbarZone::RightBottom,
            Self::Tool(_) => ToolbarZone::RightMain,
        }
    }

    /// The switch for disabling the folding function of the host column should be placed on either side of the bottom portion of the host column. This ensures that the column cannot be reopened after it has been folded back.
    ///
    /// @author kongweiguang
    pub fn allows_zone(&self, zone: ToolbarZone) -> bool {
        !matches!(
            (self, zone),
            (
                Self::Action(WorkbenchActionItemId::ToggleHostSidebar),
                ToolbarZone::LeftBottom | ToolbarZone::LeftBottomRight
            )
        )
    }
}

impl From<WorkbenchActionItemId> for ToolbarItemId {
    /// The convenient packaging includes built-in action indicators, preventing the need for the caller to manually match different variants.
    ///
    /// @author kongweiguang
    fn from(action: WorkbenchActionItemId) -> Self {
        Self::Action(action)
    }
}

impl From<ToolRailToolId> for ToolbarItemId {
    /// Easy-to-use packaging tools for identifying identifiers, preventing issues caused by handwritten variations in the calling party’s input.
    ///
    /// @author kongweiguang
    fn from(tool: ToolRailToolId) -> Self {
        Self::Tool(tool)
    }
}

impl Serialize for ToolbarItemId {
    /// Maintains the same flat string encoding as ToolRailToolId, ensuring compatibility with both the existing settings.toml array and mapping structure.
    ///
    /// @author kongweiguang
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ToolbarItemId {
    /// The decoding process is strictly controlled, with built-in tools and valid plugin IDs being utilized. Illegal strings will trigger validation errors.
    ///
    /// @author kongweiguang
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::from_id(&value).map_err(serde::de::Error::custom)
    }
}

/// Unify the order, visibility of toolbars, assignment of six-area anchors, and the panel placement for each tool.
///
/// The field-level default values ensure that when legacy configurations are deserialized (only
/// containing `bottom`, without `zones`), the default value `zones` will not be used to override
/// the legacy mappings. After `normalized()`, `zones` becomes the sole source of truth, and
/// `bottom` is cleared.
///
/// @author kongweiguang
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ToolRailSettings {
    #[serde(default = "ToolbarItemId::default_toolbar_order")]
    pub order: Vec<ToolbarItemId>,
    #[serde(default)]
    pub hidden: Vec<ToolbarItemId>,
    #[serde(default)]
    pub zones: BTreeMap<ToolbarItemId, ToolbarZone>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bottom: Vec<ToolRailToolId>,
    #[serde(default = "default_panel_placements")]
    pub panel_placements: BTreeMap<ToolRailToolId, ToolRailPanelPlacement>,
}

impl Default for ToolRailSettings {
    /// The new configuration includes all 13 built-in toolbar items, default settings for six regions, and 8 tools for proximity management. There’s no need to mention the remaining options here.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            order: ToolbarItemId::default_toolbar_order(),
            hidden: Vec::new(),
            zones: default_toolbar_zones(),
            bottom: Vec::new(),
            panel_placements: default_panel_placements(),
        }
    }
}

impl ToolRailSettings {
    /// Query the effective partition for toolbar items; if it is missing, revert to the default partition, and implement security measures for prohibited areas.
    ///
    /// @author kongweiguang
    pub fn effective_zone(&self, item: ToolbarItemId) -> ToolbarZone {
        let zone = self
            .zones
            .get(&item)
            .copied()
            .unwrap_or_else(|| item.default_zone());
        if item.allows_zone(zone) {
            zone
        } else {
            item.default_zone()
        }
    }

    /// The location of each tool is determined independently. The old “Context” key serves only as a readable configuration item for compatibility purposes.
    ///
    /// @author kongweiguang
    pub fn effective_panel_placement(&self, tool: ToolRailToolId) -> ToolRailPanelPlacement {
        self.panel_placements
            .get(&tool)
            .copied()
            .unwrap_or_default()
    }

    /// Determine whether the toolbar items are hidden by the user; allow all tools to be hidden to support automatic hiding of the right rail.
    ///
    /// @author kongweiguang
    pub fn is_hidden(&self, item: ToolbarItemId) -> bool {
        self.hidden.contains(&item)
    }

    /// The toolbar items are placed onto the target elements and assigned to the specified partitions. These items can be directly dragged into the workbench for reuse on subsequent pages.
    ///
    /// When there are rearrangements within the same region, and the source item originally
    /// precedes the target item. In such cases, the source item will be inserted after the target
    /// item, thereby preventing both items from being dragged back to their original positions,
    /// which could lead to an inability to swap them. When items are moved across regions or
    /// dragged in from the hidden area, they should always be inserted before the target item.
    /// Decommissioned `Context` items, as well as target partitions that violate the `allows_zone`
    /// anti-self-locking rule, will be rejected.
    ///
    /// @author kongweiguang
    pub fn reorder_drop_onto(
        &mut self,
        source: ToolbarItemId,
        target: ToolbarItemId,
        target_zone: ToolbarZone,
    ) -> bool {
        if source == target
            || matches!(source, ToolbarItemId::Tool(ToolRailToolId::Context))
            || !source.allows_zone(target_zone)
        {
            return false;
        }

        let before = self.clone();
        if !self.order.contains(&source) {
            self.order.push(source);
        }
        if !self.order.contains(&target) {
            self.order.push(target);
        }

        let same_visible_zone =
            !self.is_hidden(source) && self.effective_zone(source) == target_zone;
        let source_was_before_target = match (
            self.order.iter().position(|item| *item == source),
            self.order.iter().position(|item| *item == target),
        ) {
            (Some(source_idx), Some(target_idx)) => source_idx < target_idx,
            _ => false,
        };

        self.hidden.retain(|candidate| *candidate != source);
        self.zones.insert(source, target_zone);
        self.order.retain(|candidate| *candidate != source);

        if let Some(target_idx) = self.order.iter().position(|item| *item == target) {
            let insert_idx = if same_visible_zone && source_was_before_target {
                target_idx + 1
            } else {
                target_idx
            };
            self.order.insert(insert_idx, source);
        } else {
            self.order.push(source);
        }

        *self != before
    }

    /// The toolbar items are placed at the end of the target partition. They can be used by empty partitions to share with other partitions that also need to use these items.
    ///
    /// If the source item is already visible in the target partition and serves as the last visible
    /// item in that partition, then `false` will be returned directly, to avoid any unnecessary
    /// global reordering or configuration writing to the disk. If there are no visible items in the
    /// target partition, the item will be appended at the end of `order`. Target partitions that
    /// contain deprecated `Context` items, or those that violate the `allows_zone`
    /// anti-self-locking rule, will be rejected outright.
    ///
    /// @author kongweiguang
    pub fn reorder_drop_at_zone_end(
        &mut self,
        source: ToolbarItemId,
        target_zone: ToolbarZone,
    ) -> bool {
        if matches!(source, ToolbarItemId::Tool(ToolRailToolId::Context))
            || !source.allows_zone(target_zone)
        {
            return false;
        }

        let already_last_visible_in_zone =
            !self.is_hidden(source)
                && self.effective_zone(source) == target_zone
                && self.order.contains(&source)
                && self.order.iter().rev().find(|item| {
                    !self.is_hidden(**item) && self.effective_zone(**item) == target_zone
                }) == Some(&source);
        if already_last_visible_in_zone {
            return false;
        }

        let before = self.clone();
        self.hidden.retain(|candidate| *candidate != source);
        self.zones.insert(source, target_zone);
        self.order.retain(|candidate| *candidate != source);

        let last_visible_idx = self
            .order
            .iter()
            .rposition(|item| !self.is_hidden(*item) && self.effective_zone(*item) == target_zone);
        match last_visible_idx {
            Some(index) => self.order.insert(index + 1, source),
            None => self.order.push(source),
        }

        *self != before
    }

    /// Normalization order, visibility settings, region allocation, and docking locations: The remaining `bottom` elements will be seamlessly integrated into `zones`, while `bottom` will be cleared.
    ///
    /// When the configuration only includes legacy `bottom` and lacks `zones`, `bottom` represents
    /// the complete right rail list of tools. It is necessary to move the built-in tools, which are
    /// currently located in the right rail, back to the main area of the right rail before applying
    /// `bottom`. This prevents the forced reappearance of log icons that have been removed by the
    /// user. The default configuration (where both `zones` and `bottom` are empty) remains
    /// unchanged.
    ///
    /// @author kongweiguang
    pub(super) fn normalized(mut self) -> Self {
        let mut order = Vec::new();
        for item in self.order {
            if !order.contains(&item) {
                order.push(item);
            }
        }
        for item in ToolbarItemId::default_toolbar_order() {
            if !order.contains(&item) {
                order.push(item);
            }
        }

        let mut hidden = Vec::new();
        for item in self.hidden {
            if (order.contains(&item)
                || matches!(item, ToolbarItemId::Tool(ToolRailToolId::Plugin(_))))
                && !hidden.contains(&item)
            {
                hidden.push(item);
            }
        }

        let mut zones = default_toolbar_zones();
        if self.zones.is_empty() && !self.bottom.is_empty() {
            for (item, zone) in &mut zones {
                if matches!(item, ToolbarItemId::Tool(_)) && *zone == ToolbarZone::RightBottom {
                    *zone = ToolbarZone::RightMain;
                }
            }
        }
        for tool in self.bottom {
            let item = ToolbarItemId::Tool(tool);
            if (order.contains(&item) || matches!(tool, ToolRailToolId::Plugin(_)))
                && !self.zones.contains_key(&item)
            {
                zones.insert(item, ToolbarZone::RightBottom);
            }
        }
        for (item, zone) in self.zones {
            if order.contains(&item)
                || matches!(item, ToolbarItemId::Tool(ToolRailToolId::Plugin(_)))
            {
                zones.insert(item, zone);
            }
        }
        for (item, zone) in &mut zones {
            if !item.allows_zone(*zone) {
                *zone = item.default_zone();
            }
        }

        let mut placements = default_panel_placements();
        for (tool, placement) in self.panel_placements {
            if order.contains(&ToolbarItemId::Tool(tool))
                || matches!(tool, ToolRailToolId::Context | ToolRailToolId::Plugin(_))
            {
                placements.insert(tool, placement);
            }
        }

        self.order = order;
        self.hidden = hidden;
        self.zones = zones;
        self.bottom = Vec::new();
        self.panel_placements = placements;
        self
    }
}

/// Default partition mappings for all 13 built-in toolbar items have been generated. Ensure that `zones` is used as the sole source of truth, with all necessary functions being fully covered by it.
///
/// @author kongweiguang
fn default_toolbar_zones() -> BTreeMap<ToolbarItemId, ToolbarZone> {
    ToolbarItemId::default_toolbar_order()
        .into_iter()
        .map(|item| (item, item.default_zone()))
        .collect()
}

/// Generate the default panel docking mappings for the current eight built-in tools. By default, all of them are docked to the right rail.
///
/// @author kongweiguang
fn default_panel_placements() -> BTreeMap<ToolRailToolId, ToolRailPanelPlacement> {
    default_tool_rail_order()
        .into_iter()
        .map(|tool| (tool, ToolRailPanelPlacement::Attached))
        .collect()
}

/// The new installation order is the same as that of the right rail. The container entrance is located at the end of the eight tools.
///
/// @author kongweiguang
fn default_tool_rail_order() -> Vec<ToolRailToolId> {
    vec![
        ToolRailToolId::AgentLauncher,
        ToolRailToolId::Sftp,
        ToolRailToolId::Snippets,
        ToolRailToolId::Tmux,
        ToolRailToolId::Ports,
        ToolRailToolId::System,
        ToolRailToolId::Logs,
        ToolRailToolId::Containers,
    ]
}
