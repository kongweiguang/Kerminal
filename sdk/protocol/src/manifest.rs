//! 声明式清单、平台与描述性权限；安装、启动和开发工具共用同一入口。
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ProtocolError, invalid, parse_json, validate_extensions, validate_package_path};

pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
pub const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
pub const MANIFEST_FILE_NAME: &str = "kerminal-plugin.json";
/// 内置 Lucide 图标名沿用稳定的 kebab-case 文本，长度上限只用于拒绝明显的
/// 路径或任意长字符串，不试图枚举当前宿主版本的全部图标。
pub const MAX_BUILTIN_ICON_NAME_LEN: usize = 64;
/// Oneshot 插件单次执行超时下限（毫秒），避免零值或极小值导致无法完成进程启动。
pub const MIN_ONESHOT_TIMEOUT_MS: u64 = 100;
/// Oneshot 插件单次执行超时上限（毫秒），与双向 RPC 最长等待上限保持一致。
pub const MAX_ONESHOT_TIMEOUT_MS: u64 = 300_000;
/// Oneshot 插件未显式声明超时时使用的默认超时（毫秒）。
pub const DEFAULT_ONESHOT_TIMEOUT_MS: u64 = 30_000;
/// 单个插件最多声明的 MCP 工具数量，防止工具目录无界膨胀。
pub const MAX_MCP_TOOLS_PER_PLUGIN: usize = 64;
/// MCP 工具完整暴露名称的最大字节长度，兼容主流模型与 Agent 宿主 `^[A-Za-z0-9_-]{1,64}$` 限制。
pub const MAX_MCP_TOOL_NAME_LEN: usize = 64;
/// 外部插件 MCP 工具的统一前缀；因 `PluginId` 两段仅含 `[a-z0-9-]` 且永不含 `_`，
/// 以单下划线拼接 `plugin_<publisher>_<name>_<tool>` 可 100% 无歧义反解析且避免 `.` 被宿主拒绝。
pub const PLUGIN_MCP_TOOL_PREFIX: &str = "plugin_";
/// 外部插件局部 MCP 工具名理论上限：完整名上限 64 减去 `plugin_`（7）与最短 `pp_nn_`（6）= 51 字节，
/// 使 JSON Schema 静态校验与运行时完整名称长度约束精确对齐。
pub const MAX_PLUGIN_MCP_LOCAL_TOOL_NAME_LEN: usize =
    MAX_MCP_TOOL_NAME_LEN - PLUGIN_MCP_TOOL_PREFIX.len() - 6;
/// 单个 MCP 工具 `input_schema` 序列化体积上限。
pub const MAX_MCP_TOOL_SCHEMA_BYTES: usize = 64 * 1024;

/// 图标声明只有两种来源：包内已验证的 SVG 资源，或宿主内置图标目录。
///
/// 这个判定必须同时被清单校验、包清点和启动资源快照复用；如果各层各自按
/// “是否以 .svg 结尾”猜测，内置图标名会被误当成缺失文件，带点的路径又可能
/// 被当成图标名。因此把规则集中在协议层，由调用方只消费分类结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IconReference {
    Builtin,
    PackagePath,
}

/// 区分包内路径与内置图标名；路径继续走统一的 `validate_package_path`，
/// 内置名则只接受 ASCII 字母、数字和连字符，避免把任意 URI 或 HTML 引入渲染层。
pub fn classify_icon_reference(value: &str) -> Result<IconReference, ProtocolError> {
    if value.is_empty() {
        return Err(invalid("icon", "图标声明不能为空"));
    }
    // 含点或斜杠的值一律按包内相对路径处理：`.svg` 是现有兼容格式，
    // 其他扩展名同样要求包内存在，由渲染层决定是否支持，而不是在这里静默
    // 把它降级成内置名。
    if value.ends_with(".svg") || value.contains('/') || value.contains('.') {
        validate_package_path(value)?;
        return Ok(IconReference::PackagePath);
    }
    if value.len() <= MAX_BUILTIN_ICON_NAME_LEN
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Ok(IconReference::Builtin);
    }
    Err(invalid("icon", "图标只能是包内 SVG 相对路径或内置图标名"))
}

/// 命名空间信任由调用方根据经过验证的来源决定，而不是相信清单自报。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ManifestPolicy {
    #[default]
    ThirdParty,
    Official,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PluginManifest {
    pub schema: u32,
    pub id: String,
    pub name: BTreeMap<String, String>,
    pub description: BTreeMap<String, String>,
    pub version: String,
    pub api: String,
    pub publisher: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub runtime: PluginRuntime,
    /// 权限字符串仅作为插件能力描述保留，宿主不再据此限制任何宿主方法。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub contributes: Contributions,
    #[serde(default)]
    pub views: BTreeMap<String, ViewDefinition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub l10n: Option<String>,
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
}

/// 兼容宿主使用外部插件这一领域名称，同时只维护一种清单模型。
pub type ExternalPluginManifest = PluginManifest;

#[derive(
    Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize, JsonSchema,
)]
pub enum Platform {
    #[serde(rename = "any")]
    Any,
    #[serde(rename = "windows-x86_64")]
    WindowsX86_64,
    #[serde(rename = "windows-aarch64")]
    WindowsAarch64,
    #[serde(rename = "linux-x86_64")]
    LinuxX86_64,
    #[serde(rename = "linux-aarch64")]
    LinuxAarch64,
    #[serde(rename = "macos-x86_64")]
    MacosX86_64,
    #[serde(rename = "macos-aarch64")]
    MacosAarch64,
}

impl Platform {
    /// 不支持的平台返回空值，不能回退到其他架构的可执行文件。
    pub fn current() -> Option<Self> {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("windows", "x86_64") => Some(Self::WindowsX86_64),
            ("windows", "aarch64") => Some(Self::WindowsAarch64),
            ("linux", "x86_64") => Some(Self::LinuxX86_64),
            ("linux", "aarch64") => Some(Self::LinuxAarch64),
            ("macos", "x86_64") => Some(Self::MacosX86_64),
            ("macos", "aarch64") => Some(Self::MacosAarch64),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Activation {
    #[default]
    OnDemand,
    Startup,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum PluginRuntime {
    None {
        #[serde(flatten)]
        extensions: BTreeMap<String, Value>,
    },
    Sidecar {
        main: BTreeMap<Platform, String>,
        #[serde(default)]
        activation: Activation,
        #[serde(flatten)]
        extensions: BTreeMap<String, Value>,
    },
    Oneshot {
        main: BTreeMap<Platform, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        #[serde(flatten)]
        extensions: BTreeMap<String, Value>,
    },
}

impl PluginRuntime {
    /// Sidecar 的完全访问由执行形态隐含，仅用于界面展示而非授权判断。
    pub fn is_sidecar(&self) -> bool {
        matches!(self, Self::Sidecar { .. })
    }

    /// Oneshot 为按请求拉起的一次性受控进程，不维护常驻进程状态。
    ///
    /// @author kongweiguang
    pub fn is_oneshot(&self) -> bool {
        matches!(self, Self::Oneshot { .. })
    }

    /// Sidecar 与 Oneshot 均以当前用户完整权限执行原生二进制，用于界面安全披露而非授权门禁。
    ///
    /// @author kongweiguang
    pub fn runs_native_process(&self) -> bool {
        self.is_sidecar() || self.is_oneshot()
    }

    /// 返回包含可执行入口的平台映射；纯声明插件没有二进制入口。
    ///
    /// @author kongweiguang
    pub fn main(&self) -> Option<&BTreeMap<Platform, String>> {
        match self {
            Self::None { .. } => None,
            Self::Sidecar { main, .. } | Self::Oneshot { main, .. } => Some(main),
        }
    }

    /// 返回 Oneshot 运行形态声明的单次超时毫秒数；非 Oneshot 或未声明时返回 `None`。
    ///
    /// @author kongweiguang
    pub fn oneshot_timeout_ms(&self) -> Option<u64> {
        match self {
            Self::Oneshot { timeout_ms, .. } => *timeout_ms,
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ViewDefinition {
    Native {
        file: String,
        #[serde(flatten)]
        extensions: BTreeMap<String, Value>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Contributions {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolContribution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tabs: Vec<TabContribution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<SettingsContribution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_types: Vec<HostTypeContribution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<CommandContribution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_tools: Vec<McpToolContribution>,
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ToolScope {
    Window,
    Tab,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolContribution {
    pub id: String,
    pub title: String,
    pub view: String,
    pub scope: ToolScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TabContribution {
    pub id: String,
    pub title: String,
    pub view: String,
    pub state_version: u32,
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SettingsContribution {
    pub schema: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<String>,
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HostTypeContribution {
    pub id: String,
    pub title: String,
    pub schema: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<String>,
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CommandContribution {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keybinding: Option<String>,
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
}

/// 插件通过清单暴露给外部 MCP 桥接的工具声明；局部名称在插件内唯一，输入须符合 JSON Schema。
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct McpToolContribution {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
}

impl McpToolContribution {
    /// 在插件进程被拉起前，按冻结清单中的 `input_schema` 校验外部 MCP 调用参数。
    ///
    /// @author kongweiguang
    pub fn validate_arguments(&self, arguments: &Value) -> Result<(), ProtocolError> {
        let schema = parse_mcp_tool_schema(&self.input_schema)?;
        schema.validate(arguments)
    }
}

/// 校验 MCP 工具的 `input_schema`：必须是顶层 `type = "object"` 的本地自包含 JSON Schema，
/// 禁止外部 `$ref` 与超限体积，并立即编译以保证调用期校验可用。
///
/// @author kongweiguang
fn parse_mcp_tool_schema(value: &Value) -> Result<crate::ConfigurationSchema, ProtocolError> {
    if value.get("type").and_then(Value::as_str) != Some("object") {
        return Err(invalid(
            "contributes.mcp_tools.input_schema",
            "MCP 工具 input_schema 必须声明 type 为 object",
        ));
    }
    let bytes = serde_json::to_vec(value).map_err(|source| ProtocolError::Json {
        location: "contributes.mcp_tools.input_schema".into(),
        source,
    })?;
    if bytes.len() > MAX_MCP_TOOL_SCHEMA_BYTES {
        return Err(invalid(
            "contributes.mcp_tools.input_schema",
            "MCP 工具 input_schema 超过大小上限",
        ));
    }
    crate::ConfigurationSchema::parse(&bytes).map_err(|error| match error {
        ProtocolError::Invalid { reason, .. } => {
            invalid("contributes.mcp_tools.input_schema", reason)
        }
        other => other,
    })
}

/// 宿主、安装器和开发工具共享此入口，不能各自放宽同一清单的规则。
pub fn parse_manifest(
    bytes: &[u8],
    policy: ManifestPolicy,
) -> Result<PluginManifest, ProtocolError> {
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(invalid("manifest", "清单超过大小上限"));
    }
    let value = parse_json(bytes, "manifest")?;
    let manifest: PluginManifest =
        serde_json::from_value(value).map_err(|source| ProtocolError::Json {
            location: "manifest".into(),
            source,
        })?;
    manifest.validate(policy)?;
    Ok(manifest)
}

impl PluginManifest {
    /// npm 风格范围由 node-semver 计算，避免把 Cargo 的版本范围当成 npm 语义。
    pub fn supports_host_api(&self, host_api: &str) -> Result<bool, ProtocolError> {
        let range = node_semver::Range::parse(&self.api)
            .map_err(|_| invalid("manifest.api", "无效的 npm 版本范围"))?;
        let version = node_semver::Version::parse(host_api)
            .map_err(|_| invalid("host_api", "无效的宿主 API 版本"))?;
        Ok(range.satisfies(&version))
    }

    /// 安装前检查身份、引用与运行形态，文件内容再由同一个包校验入口检查。
    pub fn validate(&self, policy: ManifestPolicy) -> Result<(), ProtocolError> {
        validate_extensions(&self.extensions, "manifest")?;
        if self.schema != MANIFEST_SCHEMA_VERSION {
            return Err(invalid("manifest.schema", "不支持的清单版本"));
        }
        let (publisher, name) = self
            .id
            .split_once('.')
            .ok_or_else(|| invalid("manifest.id", "插件 ID 必须为 publisher.name"))?;
        if !valid_id_segment(publisher, 39)
            || !valid_id_segment(name, 63)
            || self.publisher != publisher
        {
            return Err(invalid("manifest.id", "插件 ID 或发布者无效"));
        }
        // 身份在宿主侧直接用作 `plugins/<id>` 目录名，与 domain PluginId::parse 共用同一套
        // 保留名规则：Windows 把设备名视为保留 stem 且只看第一个点前的段（所以 `acme.con`
        // 仍合法），`state.toml`、`state.json` 与 `state-recovery-*.json` 是宿主状态文件的固定命名；
        // SDK 若不在此拒绝，市场会构建出宿主无法反序列化的条目。
        let first_segment = self.id.split('.').next().unwrap_or(&self.id);
        let reserved = matches!(
            first_segment,
            "con"
                | "prn"
                | "aux"
                | "nul"
                | "com1"
                | "com2"
                | "com3"
                | "com4"
                | "com5"
                | "com6"
                | "com7"
                | "com8"
                | "com9"
                | "lpt1"
                | "lpt2"
                | "lpt3"
                | "lpt4"
                | "lpt5"
                | "lpt6"
                | "lpt7"
                | "lpt8"
                | "lpt9"
                | "conin$"
                | "conout$"
        ) || self.id == "state.toml"
            || self.id == "state.json"
            || (self.id.starts_with("state-recovery-") && self.id.ends_with(".json"));
        if reserved {
            return Err(invalid(
                "manifest.id",
                "插件 ID 与 Windows 设备名或宿主状态文件名冲突",
            ));
        }
        if publisher == "kerminal" && policy != ManifestPolicy::Official {
            return Err(invalid("manifest.id", "官方命名空间只允许可信官方插件使用"));
        }
        semver::Version::parse(&self.version)
            .map_err(|_| invalid("manifest.version", "无效的 SemVer 版本"))?;
        if self.api.len() > 256 || node_semver::Range::parse(&self.api).is_err() {
            return Err(invalid("manifest.api", "无效的 npm 版本范围"));
        }
        validate_localized(&self.name, "manifest.name")?;
        validate_localized(&self.description, "manifest.description")?;
        if self
            .license
            .as_ref()
            .is_some_and(|value| !valid_text(value, 256))
            || self
                .repository
                .as_ref()
                .is_some_and(|value| !value.starts_with("https://") || !valid_text(value, 2048))
            || self.categories.iter().any(|value| !valid_local_id(value))
        {
            return Err(invalid("manifest", "许可、仓库或分类无效"));
        }
        if let Some(icon) = &self.icon {
            classify_icon_reference(icon)?;
        }
        if let Some(l10n) = &self.l10n {
            validate_package_path(l10n)?;
        }

        // 权限只作为展示描述，不参与安装校验，也不再限定运行形态。
        match &self.runtime {
            PluginRuntime::None { extensions } => validate_extensions(extensions, "runtime")?,
            PluginRuntime::Sidecar {
                main, extensions, ..
            } => {
                validate_extensions(extensions, "runtime")?;
                if main.is_empty() || main.contains_key(&Platform::Any) {
                    return Err(invalid("runtime.main", "Sidecar 必须声明具体平台"));
                }
                for path in main.values() {
                    validate_package_path(path)?;
                }
            }
            PluginRuntime::Oneshot {
                main,
                timeout_ms,
                extensions,
            } => {
                validate_extensions(extensions, "runtime")?;
                if main.is_empty() || main.contains_key(&Platform::Any) {
                    return Err(invalid("runtime.main", "Oneshot 必须声明具体平台"));
                }
                for path in main.values() {
                    validate_package_path(path)?;
                }
                if timeout_ms.is_some_and(|ms| {
                    !(MIN_ONESHOT_TIMEOUT_MS..=MAX_ONESHOT_TIMEOUT_MS).contains(&ms)
                }) {
                    return Err(invalid("runtime.timeout_ms", "Oneshot 超时超出允许范围"));
                }
            }
        }
        self.validate_contributions()
    }

    /// 不同贡献类型共享插件内的 ID 空间，避免注册顺序决定最终路由。
    fn validate_contributions(&self) -> Result<(), ProtocolError> {
        let contributions = &self.contributes;
        validate_extensions(&contributions.extensions, "contributes")?;
        if contributions.mcp_tools.len() > MAX_MCP_TOOLS_PER_PLUGIN {
            return Err(invalid("contributes.mcp_tools", "MCP 工具数量超过上限"));
        }
        let mut ids = BTreeSet::new();
        for tool in &contributions.tools {
            validate_contribution(&tool.id, &tool.title, &tool.extensions, &mut ids)?;
            self.require_view(&tool.view)?;
            if let Some(icon) = &tool.icon {
                classify_icon_reference(icon)?;
            }
        }
        for tab in &contributions.tabs {
            validate_contribution(&tab.id, &tab.title, &tab.extensions, &mut ids)?;
            self.require_view(&tab.view)?;
            if tab.state_version == 0 {
                return Err(invalid("contributes.tabs", "状态版本必须大于零"));
            }
        }
        if let Some(settings) = &contributions.settings {
            validate_extensions(&settings.extensions, "contributes.settings")?;
            validate_package_path(&settings.schema)?;
            if let Some(view) = &settings.view {
                self.require_view(view)?;
            }
        }
        for host in &contributions.host_types {
            validate_contribution(&host.id, &host.title, &host.extensions, &mut ids)?;
            validate_package_path(&host.schema)?;
            if let Some(view) = &host.view {
                self.require_view(view)?;
            }
        }
        for command in &contributions.commands {
            validate_contribution(&command.id, &command.title, &command.extensions, &mut ids)?;
            if command
                .keybinding
                .as_ref()
                .is_some_and(|value| !valid_text(value, 128))
            {
                return Err(invalid("contributes.commands", "快捷键无效"));
            }
        }
        let plugin_parts = self.id.split_once('.');
        let mut mcp_tool_names = BTreeSet::new();
        for mcp_tool in &contributions.mcp_tools {
            validate_extensions(&mcp_tool.extensions, "contributes.mcp_tools")?;
            let full_name_valid = plugin_parts.is_some_and(|(publisher, name)| {
                is_valid_mcp_tool_name(&format_plugin_mcp_tool_name(
                    publisher,
                    name,
                    &mcp_tool.name,
                ))
            });
            if !is_valid_mcp_tool_name(&mcp_tool.name)
                || !full_name_valid
                || !valid_text(&mcp_tool.description, 1024)
                || !mcp_tool_names.insert(mcp_tool.name.as_str())
            {
                return Err(invalid(
                    "contributes.mcp_tools",
                    "MCP 工具名称重复、格式无效（禁止点号且完整暴露名不得超过 64 字符）或描述无效",
                ));
            }
            parse_mcp_tool_schema(&mcp_tool.input_schema)?;
        }
        for (id, view) in &self.views {
            if !valid_local_id(id) {
                return Err(invalid("views", "视图 ID 无效"));
            }
            match view {
                ViewDefinition::Native { file, extensions } => {
                    validate_extensions(extensions, "views")?;
                    validate_package_path(file)?;
                }
            }
        }
        Ok(())
    }

    /// 所有视图贡献均只接受清单中已声明的原生视图。
    fn require_view(&self, view: &str) -> Result<(), ProtocolError> {
        match self.views.get(view) {
            Some(ViewDefinition::Native { .. }) => Ok(()),
            None => Err(invalid("contributes.view", "引用的视图不存在")),
        }
    }
}

/// 身份规则与设计文档中的小写 ASCII 正则保持一致。
fn valid_id_segment(value: &str, max: usize) -> bool {
    (2..=max).contains(&value.len())
        && value.as_bytes()[0].is_ascii_lowercase_or_digit()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase_or_digit() || byte == b'-')
}

trait LowercaseOrDigit {
    fn is_ascii_lowercase_or_digit(&self) -> bool;
}
impl LowercaseOrDigit for u8 {
    /// 身份不受区域设置影响，数字和小写字母才具有稳定含义。
    fn is_ascii_lowercase_or_digit(&self) -> bool {
        self.is_ascii_lowercase() || self.is_ascii_digit()
    }
}

/// 局部身份与注册器共用首尾规则，避免路径式或无法注册的名称进入运行时。
pub(crate) fn valid_local_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

/// 校验 MCP 工具名称是否满足跨宿主安全规则：仅允许 `[A-Za-z0-9_-]`、首尾为字母或数字、长度 1..=64。
///
/// 禁止 `.` 等字符是为了避免 OpenAI / Anthropic / Antigravity 等下游宿主按函数名正则拒绝或静默丢弃工具。
///
/// @author kongweiguang
pub fn is_valid_mcp_tool_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_MCP_TOOL_NAME_LEN
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// 按统一命名空间拼装外部插件 MCP 工具完整名称 `plugin_<publisher>_<name>_<tool>`。
///
/// @author kongweiguang
pub fn format_plugin_mcp_tool_name(publisher: &str, name: &str, tool_name: &str) -> String {
    format!("{PLUGIN_MCP_TOOL_PREFIX}{publisher}_{name}_{tool_name}")
}

/// 保留国际化文本，但拒绝空文案和控制字符。
pub(crate) fn valid_text(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

/// 英文是兜底语言，不能只为当前开发环境提供翻译。
fn validate_localized(
    values: &BTreeMap<String, String>,
    location: &str,
) -> Result<(), ProtocolError> {
    if !values.contains_key("en")
        || values.len() > 128
        || values
            .iter()
            .any(|(locale, value)| !valid_text(locale, 64) || !valid_text(value, 4096))
    {
        return Err(invalid(location, "本地化字典必须包含非空 en 文案"));
    }
    Ok(())
}

/// 集中检查所有贡献的 ID，防止不同类型之间发生碰撞。
fn validate_contribution<'a>(
    id: &'a str,
    title: &str,
    extensions: &BTreeMap<String, Value>,
    ids: &mut BTreeSet<&'a str>,
) -> Result<(), ProtocolError> {
    validate_extensions(extensions, "contributes")?;
    if id.len() > 63 || !valid_local_id(id) || !valid_text(title, 512) || !ids.insert(id) {
        return Err(invalid("contributes", "贡献 ID 重复或文案无效"));
    }
    Ok(())
}
