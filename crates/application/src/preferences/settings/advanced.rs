//! 通知、外部启动、传输、工具栏与 Agent Launcher 设置契约。
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{AppError, AppResult};

/// 桌面通知策略；时长字段统一以毫秒表达并在保存边界限制范围。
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
    /// 与旧版默认通知策略相同，避免迁移时突然打断前台操作。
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
    /// 将通知节流限制在旧产品支持的安全区间，避免零间隔造成通知风暴。
    pub(super) fn normalized(mut self) -> Self {
        self.min_duration_ms = self.min_duration_ms.clamp(1_000, 120_000);
        self.throttle_ms = self.throttle_ms.min(600_000);
        self
    }
}

/// 可在外部 SSH 启动请求中识别的兼容客户端。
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

/// 接收第三方终端参数与协议 URL 的用户级策略。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct ExternalLaunchSettings {
    pub enabled: bool,
    pub accept_vendor_args: bool,
    pub auto_open_sftp: bool,
    pub disabled_tools: Vec<ExternalLaunchToolSetting>,
}

impl Default for ExternalLaunchSettings {
    /// 保持现有兼容入口可用，SFTP 自动打开仍须用户显式启用。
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
    /// 去重被禁用的来源，保存时不重排有效用户偏好。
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

/// Agent Launcher 中可保存的自定义启动器。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CustomAgentDefinition {
    pub id: String,
    pub name: String,
    pub command: String,
}

impl CustomAgentDefinition {
    /// 在应用边界生成稳定格式的自定义 Agent ID，避免 UI 自己实现身份编码。
    pub fn new(name: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            name: name.into(),
            command: command.into(),
        }
    }
}

/// 全局 Agent Launcher 选择状态和自定义启动命令集合。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentLauncherSettings {
    pub selected_agent_key: String,
    pub custom_agents: Vec<CustomAgentDefinition>,
}

impl Default for AgentLauncherSettings {
    /// 旧版默认选择内置 Codex，且初始不创建任何自定义命令。
    fn default() -> Self {
        Self {
            selected_agent_key: "builtin:codex".to_owned(),
            custom_agents: Vec::new(),
        }
    }
}

impl AgentLauncherSettings {
    /// 在一次设置保存前校验引用闭合，避免所选 custom key 指向缺失定义。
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

/// SFTP 并发和在途窗口设置。
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct SftpPerformanceSettings {
    pub global_transfers: usize,
    pub host_transfers: usize,
    pub pipeline_depth: usize,
    pub packet_bytes: u32,
    /// 磁盘契约使用 `idleTimeoutSeconds`；旧版本改名只由一次性数据迁移处理。
    pub idle_timeout_seconds: u16,
}

impl Default for SftpPerformanceSettings {
    /// 缺字段时沿用现行并发和 2 MiB 在途数据默认边界。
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
    /// 限制并发和网络窗口，且单主机任务数不能超过全局预算。
    pub(super) fn normalized(mut self) -> Self {
        self.global_transfers = self.global_transfers.clamp(1, 16);
        self.host_transfers = self.host_transfers.clamp(1, 8).min(self.global_transfers);
        self.pipeline_depth = self.pipeline_depth.clamp(1, 256);
        self.packet_bytes = self.packet_bytes.clamp(32 * 1024, 256 * 1024);
        self.idle_timeout_seconds = self.idle_timeout_seconds.clamp(30, 3600);
        self
    }
}

/// 全局工作台的稳定布局意图；尺寸使用逻辑像素且不含分隔槽。
///
/// @author kongweiguang
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct WorkbenchLayoutSettings {
    pub host_sidebar_collapsed: bool,
    pub host_sidebar_width: u16,
    /// 按稳定 ToolId 稀疏保存；缺少项继续使用对应工具的动态默认宽度。
    pub dock_panel_widths: BTreeMap<ToolRailToolId, u16>,
    pub top_panel_height: u16,
    pub bottom_panel_height: u16,
}

impl Default for WorkbenchLayoutSettings {
    /// 缺字段或新配置根沿用当前工作台首次启动布局，不在读取时写出配置。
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
    /// 将持久布局限制在工作台可交互范围；响应式夹紧尺寸仍由 Root 临时投影而不写回。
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
/// 右栏工具标识；内置名称保持原值，合法的新贡献按原字符串往返。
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

/// 外部贡献包含插件命名空间；192 字节容纳清单上限，同时保留 Copy 身份和有界存储。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PluginToolRailId {
    bytes: [u8; 192],
    len: u8,
}

impl ToolRailToolId {
    /// 复用注册校验与历史映射；命名空间贡献也按完整身份保存，不截断或哈希。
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

    /// 持久化与工厂查找使用同一稳定字符串，展示名称不能改变身份。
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
    /// TOML 表键和数组都沿用字符串编码，避免改变现有配置格式。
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
    /// 未注册但合法的工具仍保留身份，注册目录恢复后可重新使用原偏好。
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

/// 工具面板在工作区中的停靠方式。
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

/// 工作台内置工具栏动作标识；不对应可停靠面板槽位，避免污染工具面板类型。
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
    /// 按稳定 camelCase 配置键识别内置动作，未命中时由调用方回退到工具 ID 解析。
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

    /// 返回与 TOML 键和序列化一致的稳定动作字符串。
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

/// 工具栏图标在工作台六个锚点分区中的归属位置。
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

/// 统一工具栏图标标识：组合工作台内置动作与工具入口（含插件），共享排序、分区与显隐。
///
/// @author kongweiguang
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ToolbarItemId {
    Action(WorkbenchActionItemId),
    Tool(ToolRailToolId),
}

impl ToolbarItemId {
    /// 先匹配五个内置动作 ID，再委托工具 ID 校验，严格沿用插件命名空间规则拒绝非法值。
    ///
    /// @author kongweiguang
    pub fn from_id(value: &str) -> Result<Self, crate::plugins::PluginRegistryError> {
        if let Some(action) = WorkbenchActionItemId::from_id(value) {
            return Ok(Self::Action(action));
        }
        ToolRailToolId::from_id(value).map(Self::Tool)
    }

    /// 返回稳定持久化字符串，供 TOML 数组项与表键复用。
    ///
    /// @author kongweiguang
    pub fn as_str(&self) -> &str {
        match self {
            Self::Action(action) => action.as_str(),
            Self::Tool(tool) => tool.as_str(),
        }
    }

    /// 返回新配置与缺项补齐使用的全部 13 个内置工具栏项默认全局顺序。
    ///
    /// 顶栏右上默认依次为传输工作台与命令面板，使搜索按钮紧靠窗口控制区；
    /// 主机侧栏底部左右分别默认承载设置与新建/导入入口。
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

    /// 返回各工具栏项的默认分区：主机栏开关位于顶左，传输工作台与命令面板位于顶右，
    /// 设置与新建/导入分列左底左右两侧，日志位于右底，其余工具位于右栏主区。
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

    /// 禁止主机栏折叠开关落入主机栏底部的左右两侧分区，防止主机栏收起后无法重新展开。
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
    /// 便捷包装内置动作标识，避免调用方手写变体匹配。
    ///
    /// @author kongweiguang
    fn from(action: WorkbenchActionItemId) -> Self {
        Self::Action(action)
    }
}

impl From<ToolRailToolId> for ToolbarItemId {
    /// 便捷包装工具标识，避免调用方手写变体匹配。
    ///
    /// @author kongweiguang
    fn from(tool: ToolRailToolId) -> Self {
        Self::Tool(tool)
    }
}

impl Serialize for ToolbarItemId {
    /// 与 ToolRailToolId 保持同一扁平字符串编码，兼容既有 settings.toml 数组与映射表。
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
    /// 严格解码动作、内置工具和合法插件 ID；非法字符串进入既有校验错误链路。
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

/// 统一工具栏顺序、可见性、六区锚点归属与每工具的面板停靠位置。
///
/// 字段级默认值确保反序列化遗留配置（仅有 `bottom` 而无 `zones`）时不会用默认 `zones`
/// 提前覆盖遗留映射；`normalized()` 之后 `zones` 成为唯一真相源并清空 `bottom`。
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
    /// 新配置包含全部 13 个内置工具栏项、默认六区归属与 8 个工具的贴靠设置，不再写出遗留 bottom。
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
    /// 查询工具栏项的生效分区；缺失时回退默认分区，并对禁止区域做安全兜底。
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

    /// 停靠位置由每个工具独立决定，旧 Context 键只作为可读配置兼容项。
    ///
    /// @author kongweiguang
    pub fn effective_panel_placement(&self, tool: ToolRailToolId) -> ToolRailPanelPlacement {
        self.panel_placements
            .get(&tool)
            .copied()
            .unwrap_or_default()
    }

    /// 判断工具栏项是否被用户隐藏；允许全部工具隐藏以支持右栏自动收起。
    ///
    /// @author kongweiguang
    pub fn is_hidden(&self, item: ToolbarItemId) -> bool {
        self.hidden.contains(&item)
    }

    /// 将工具栏项投放到目标项上并归入指定分区；供工作台直接拖拽与设置页复用。
    ///
    /// 同区可见重排且源项原在目标项之前时，将源项插到目标项之后，避免两项同区向后拖拽
    /// 落回原位导致无法互换；跨区投放或从隐藏区拖入时始终插到目标项之前。
    /// 退役的 `Context` 项与违反 `allows_zone` 防自锁规则的目标分区直接拒绝。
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

    /// 将工具栏项投放到目标分区末尾；供空白分区接收与同区拖尾共用。
    ///
    /// 若源项已在目标分区可见且本身即为该区最后一个可见项，直接返回 `false` 以避免无意义的
    /// 全局顺序改写与配置写盘；若目标分区尚无可见项则追加到 `order` 末尾。
    /// 退役的 `Context` 项与违反 `allows_zone` 防自锁规则的目标分区直接拒绝。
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

    /// 归一化顺序、显隐、六区归属与停靠位置：将遗留 `bottom` 无损并入 `zones` 并清空 `bottom`。
    ///
    /// 当配置仅含遗留 `bottom` 而缺少 `zones` 时，`bottom` 代表用户完整的右底区列表；
    /// 需先将默认位于右底区的内置工具回落到右栏主区再应用 `bottom`，避免把用户已移出的
    /// 日志图标强行拉回；全新缺省配置（`zones` 与 `bottom` 均为空）保持默认归属。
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

/// 生成全部 13 个内置工具栏项的默认分区映射，确保 `zones` 作为单一真相源完整覆盖。
///
/// @author kongweiguang
fn default_toolbar_zones() -> BTreeMap<ToolbarItemId, ToolbarZone> {
    ToolbarItemId::default_toolbar_order()
        .into_iter()
        .map(|item| (item, item.default_zone()))
        .collect()
}

/// 生成当前八个内置工具的默认面板停靠映射，缺省统一贴靠右栏。
///
/// @author kongweiguang
fn default_panel_placements() -> BTreeMap<ToolRailToolId, ToolRailPanelPlacement> {
    default_tool_rail_order()
        .into_iter()
        .map(|tool| (tool, ToolRailPanelPlacement::Attached))
        .collect()
}

/// 新安装顺序与 main 右栏一致，容器入口位于八项工具末尾。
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
