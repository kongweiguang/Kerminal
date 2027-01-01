//! Declarative manifest, platform, and descriptive permissions; install, startup, and dev tools
//! share the same entry.
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ProtocolError, invalid, parse_json, validate_extensions, validate_package_path};

pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
pub const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
pub const MANIFEST_FILE_NAME: &str = "kerminal-plugin.json";
/// Built-in Lucide icon names use stable kebab-case text; the length cap only rejects obvious paths
/// or arbitrarily long strings and does not try to enumerate every icon of the current host
/// version.
pub const MAX_BUILTIN_ICON_NAME_LEN: usize = 64;
/// Lower bound (ms) of a Oneshot plugin's single-execution timeout, avoiding zero or tiny values
/// preventing process startup.
pub const MIN_ONESHOT_TIMEOUT_MS: u64 = 100;
/// Upper bound (ms) of a Oneshot plugin's single-execution timeout, consistent with the maximum
/// bidirectional RPC wait.
pub const MAX_ONESHOT_TIMEOUT_MS: u64 = 300_000;
/// Default timeout (ms) used when a Oneshot plugin does not declare a timeout explicitly.
pub const DEFAULT_ONESHOT_TIMEOUT_MS: u64 = 30_000;
/// Maximum number of MCP tools a single plugin may declare, preventing unbounded catalog growth.
pub const MAX_MCP_TOOLS_PER_PLUGIN: usize = 64;
/// Maximum byte length of a fully exposed MCP tool name, compatible with the `^[A-Za-z0-9_-]{1,64}$`
/// restriction of mainstream models and Agent hosts.
pub const MAX_MCP_TOOL_NAME_LEN: usize = 64;
/// Uniform prefix for external plugin MCP tools; because both segments of `PluginId` contain only
/// `[a-z0-9-]` and never `_`, joining with single underscores as `plugin_<publisher>_<name>_<tool>`
/// round-trips unambiguously 100% of the time and avoids `.` being rejected by hosts.
pub const PLUGIN_MCP_TOOL_PREFIX: &str = "plugin_";
/// Theoretical upper bound of a local MCP tool name for external plugins: full name cap 64 minus
/// `plugin_` (7) and the shortest `pp_nn_` (6) = 51 bytes, aligning JSON Schema static validation
/// exactly with the runtime full-name length constraint.
pub const MAX_PLUGIN_MCP_LOCAL_TOOL_NAME_LEN: usize =
    MAX_MCP_TOOL_NAME_LEN - PLUGIN_MCP_TOOL_PREFIX.len() - 6;
/// Upper bound of a single MCP tool `input_schema` serialized size.
pub const MAX_MCP_TOOL_SCHEMA_BYTES: usize = 64 * 1024;

/// Icon declarations have only two sources: a validated in-package SVG resource, or the host
/// built-in icon catalog.
///
/// This judgment must be reused by manifest validation, package enumeration, and the startup
/// resource snapshot; if each layer guessed by "ends with .svg", built-in icon names would be
/// mistaken for missing files and dotted paths might be mistaken for icon names. Therefore the rule
/// is centralized in the protocol layer, and callers only consume the classification result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IconReference {
    Builtin,
    PackagePath,
}

/// Distinguish package paths from built-in icon names; paths still go through unified
/// `validate_package_path`, while built-in names accept only ASCII letters, digits, and hyphens,
/// avoiding introducing arbitrary URIs or HTML into the render layer.
pub fn classify_icon_reference(value: &str) -> Result<IconReference, ProtocolError> {
    if value.is_empty() {
        return Err(invalid("icon", "图标声明不能为空"));
    }
    // Values containing a dot or slash are always treated as package-relative paths: `.svg` is the
    // existing compatible format, other extensions likewise require the file to exist in the
    // package and the render layer decides whether to support them, rather than silently
    // downgrading to a built-in name here.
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

/// Namespace trust is decided by the caller from the validated source, not by trusting the manifest's
/// self-report.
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
    /// The permissions string is kept only as a plugin capability description; the host no longer
    /// restricts any host method by it.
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

/// Compatible with the host's domain name for external plugins, while maintaining only one manifest
/// model.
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
    /// Unsupported platforms return None and never fall back to another architecture's executable.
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
    /// Sidecar's full access is implied by the execution form and is only for UI display, not
    /// authorization judgment.
    pub fn is_sidecar(&self) -> bool {
        matches!(self, Self::Sidecar { .. })
    }

    /// Oneshot is a one-shot controlled process launched per request and maintains no persistent
    /// process state.
    ///
    /// @author kongweiguang
    pub fn is_oneshot(&self) -> bool {
        matches!(self, Self::Oneshot { .. })
    }

    /// Both Sidecar and Oneshot run native binaries with the current user's full privileges, for UI
    /// security disclosure rather than an authorization gate.
    ///
    /// @author kongweiguang
    pub fn runs_native_process(&self) -> bool {
        self.is_sidecar() || self.is_oneshot()
    }

    /// Return the platform map containing executable entries; pure declarative plugins have no binary
    /// entry.
    ///
    /// @author kongweiguang
    pub fn main(&self) -> Option<&BTreeMap<Platform, String>> {
        match self {
            Self::None { .. } => None,
            Self::Sidecar { main, .. } | Self::Oneshot { main, .. } => Some(main),
        }
    }

    /// Return the single-execution timeout in milliseconds declared by the Oneshot runtime form;
    /// returns `None` for non-Oneshot or when undeclared.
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

/// Tool declaration exposed by a plugin to the external MCP bridge through the manifest; the local
/// name is unique within the plugin, and the input must conform to JSON Schema.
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
    /// Validate external MCP call arguments against the frozen manifest's `input_schema` before the
    /// plugin process is started.
    ///
    /// @author kongweiguang
    pub fn validate_arguments(&self, arguments: &Value) -> Result<(), ProtocolError> {
        let schema = parse_mcp_tool_schema(&self.input_schema)?;
        schema.validate(arguments)
    }
}

/// Validate an MCP tool's `input_schema`: it must be a local self-contained JSON Schema with
/// top-level `type = "object"`, forbidding external `$ref` and oversized content, and is compiled
/// immediately to keep call-time validation usable.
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

/// The host, installer, and dev tools share this entry and must not relax the same manifest's rules
/// individually.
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
    /// npm-style ranges are computed by node-semver, avoiding treating Cargo's version range as npm
    /// semantics.
    pub fn supports_host_api(&self, host_api: &str) -> Result<bool, ProtocolError> {
        let range = node_semver::Range::parse(&self.api)
            .map_err(|_| invalid("manifest.api", "无效的 npm 版本范围"))?;
        let version = node_semver::Version::parse(host_api)
            .map_err(|_| invalid("host_api", "无效的宿主 API 版本"))?;
        Ok(range.satisfies(&version))
    }

    /// Check identity, references, and runtime form before install; file content is then checked by
    /// the same package validation entry.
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
        // The identity is used directly as the `plugins/<id>` directory name on the host side, sharing
        // the same reserved-name rules as domain PluginId::parse: Windows treats device names as a
        // reserved stem and only looks at the segment before the first dot (so `acme.con` is still
        // legal), and `state.toml`, `state.json`, and `state-recovery-*.json` are fixed names of host
        // state files; if the SDK did not reject them here, the marketplace would build entries the
        // host cannot deserialize.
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

        // Permissions are only a display description, do not participate in install validation, and no
        // longer restrict the runtime form.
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

    /// Different contribution types share the ID space within a plugin, avoiding registration order
    /// deciding the final route.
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

    /// All view contributions accept only native views declared in the manifest.
    fn require_view(&self, view: &str) -> Result<(), ProtocolError> {
        match self.views.get(view) {
            Some(ViewDefinition::Native { .. }) => Ok(()),
            None => Err(invalid("contributes.view", "引用的视图不存在")),
        }
    }
}

/// Identity rules stay consistent with the lowercase ASCII regex in the design document.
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
    /// Identity is unaffected by locale; only digits and lowercase letters have stable meaning.
    fn is_ascii_lowercase_or_digit(&self) -> bool {
        self.is_ascii_lowercase() || self.is_ascii_digit()
    }
}

/// Local IDs share head/tail rules with the registry, avoiding path-like or unregistrable names
/// entering the runtime.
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

/// Validate whether an MCP tool name satisfies the cross-host safety rule: only `[A-Za-z0-9_-]`,
/// first and last characters alphanumeric, length 1..=64.
///
/// Forbidding characters such as `.` prevents downstream hosts like OpenAI / Anthropic /
/// Antigravity from rejecting or silently dropping tools by function-name regex.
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

/// Assemble the full external plugin MCP tool name `plugin_<publisher>_<name>_<tool>` under the
/// unified namespace.
///
/// @author kongweiguang
pub fn format_plugin_mcp_tool_name(publisher: &str, name: &str, tool_name: &str) -> String {
    format!("{PLUGIN_MCP_TOOL_PREFIX}{publisher}_{name}_{tool_name}")
}

/// Keep localized text but reject empty messages and control characters.
pub(crate) fn valid_text(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

/// English is the fallback language and must not only provide translations for the current dev
/// environment.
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

/// Check all contribution IDs centrally to prevent collisions between different types.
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
