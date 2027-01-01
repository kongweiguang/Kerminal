//! It represents the pure data directories contributed by static plugins. The actual execution of services and view instances remains under the control of their respective combination roots.
//!
//! @author kongweiguang

use std::{collections::BTreeSet, fmt, str::FromStr};

use thiserror::Error;

mod builtin;

/// The authoritative version of the host plugin API contract; this constant is uniformly referenced in desktop startup, directory assembly, and migration processes.
///
/// Design rationale: This version describes the contract that the host exposes to plugins
/// (including new features such as QR codes and directory selectors since 1.1.0). Therefore,
/// official plugins marked with `>=1.1.0 <2.0.0` must be rejected by the old 1.0 host. This is a
/// separate dimension from the SDK crate itself and JSON-RPC `PROTOCOL_VERSION`
/// (`sdk/protocol/src/runtime.rs`). They cannot be upgraded together or inferred from each other.
/// The authoritative value should be located on the application host side, rather than the SDK, to
/// prevent older builds from misusing the crate version as if it were part of the current host’s
/// capabilities. This also ensures that the desktop and UI rely on the same source.
///
/// @author kongweiguang
pub const HOST_API_VERSION: &str = "1.1.0";

/// It represents the only entity that is explicitly identified as a provider. The host’s codec, tools, and content types are all statically declared by this provider.
///
/// @author kongweiguang
pub const BUILTIN_PROVIDER_ID: &str = "kerminal";

/// The installer, drop-in scanning, and old layout migration share the same retention identity
/// determination. External plugins that conflict with the built-in providers and the officially
/// retained namespaces are rejected.
///
/// @author kongweiguang
pub fn is_reserved_plugin_id(id: &str) -> bool {
    id == BUILTIN_PROVIDER_ID
        || (id.starts_with("kerminal.") && kerminal_domain::plugins::PluginId::parse(id).is_ok())
}

/// Registration failed. The specific identity information is retained, which helps in identifying static assembly errors during the initialization phase.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum PluginRegistryError {
    #[error("invalid contribution identifier: {0}")]
    InvalidId(String),
    #[error("duplicate plugin or contribution identifier: {0}")]
    DuplicateId(String),
    #[error("contribution {contribution} references missing provider {provider}")]
    MissingProvider {
        contribution: String,
        provider: String,
    },
    #[error("contribution {contribution} references missing content type {content}")]
    MissingContent {
        contribution: String,
        content: String,
    },
    #[error("plugin or contribution {0} has an empty name")]
    EmptyName(String),
}

/// It is compatible with existing static identities, and provides a unique namespace separator for
/// external contributions. Providers continue to use the domain plugin ID (with hyphens at the
/// end), while the contribution section still follows the local ID rules. The namespace prefix must
/// be the domain plugin ID. For old built-in identities, the original rules apply, provided that
/// there is no separator present.
///
/// @author kongweiguang
pub(crate) fn validate_id(value: &str) -> Result<(), PluginRegistryError> {
    let valid_segment = |segment: &str| {
        let bytes = segment.as_bytes();
        bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
            && bytes
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'.' | b'-' | b'_'))
    };
    let (provider, contribution) = value
        .split_once('/')
        .map_or((value, None), |(provider, contribution)| {
            (provider, Some(contribution))
        });
    let valid_provider = if contribution.is_some() {
        kerminal_domain::plugins::PluginId::parse(provider).is_ok()
    } else {
        valid_segment(provider) || kerminal_domain::plugins::PluginId::parse(provider).is_ok()
    };
    if value.len() > 192
        || !valid_provider
        || contribution.is_some_and(|contribution| !valid_segment(contribution))
    {
        return Err(PluginRegistryError::InvalidId(value.to_owned()));
    }
    Ok(())
}

macro_rules! contribution_id {
    ($name:ident, $description:literal) => {
        #[doc = $description]
        #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        pub struct $name(String);

        impl $name {
            /// Only stable ASCII identities are accepted. Blank spaces and localized names should be avoided to prevent persistent references to them.
            ///
            /// @author kongweiguang
            pub fn new(value: impl Into<String>) -> Result<Self, PluginRegistryError> {
                let value = value.into();
                validate_id(&value)?;
                Ok(Self(value))
            }

            /// The original stable string is exposed for explicit mapping in configuration settings and UI boundaries.
            ///
            /// @author kongweiguang
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl AsRef<str> for $name {
            /// Only the stable identity is borrowed, and no additional string is assigned.
            ///
            /// @author kongweiguang
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        impl fmt::Display for $name {
            /// Logs and diagnostic data retain their original identities. The displayed text does not participate in identity verification processes.
            ///
            /// @author kongweiguang
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = PluginRegistryError;

            /// Both parsing and direct construction use the same verification mechanism, ensuring that different entries cannot be accepted as different identities.
            ///
            /// @author kongweiguang
            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::new(value)
            }
        }
    };
}

contribution_id!(PluginId, "提供方的稳定身份，不依赖显示名称。");
contribution_id!(HostTypeId, "主机类型的稳定身份，与具体主机实例区分。");
contribution_id!(ContentTypeId, "工作区内容类型的稳定身份。");
contribution_id!(ToolId, "工具入口的稳定身份。");

/// The source of the plugin determines how its status is determined during initialization or
/// termination: For built-in units, the persistent status is read from a table. For external
/// plugins, their activation status is determined by the installation record, which is stored as
/// `default_enabled` during installation. The directory itself is not written to the disk.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PluginSource {
    Builtin,
    External,
}

impl PluginSource {
    /// It is necessary to distinguish between built-in and external components during the start/stop verification process, to avoid treating external plugins as built-in components that can be modified.
    ///
    /// @author kongweiguang
    pub fn is_builtin(self) -> bool {
        matches!(self, Self::Builtin)
    }
}

/// The source of plugins only describes the static contributions involved; the initiation/termination of processes or their execution is not managed by directories.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct PluginDescriptor {
    pub id: PluginId,
    pub name: String,
    pub default_enabled: bool,
    /// The status of both built-in units and external plugins comes from different sources, so it’s essential to be able to distinguish between them during the assembly process.
    pub source: PluginSource,
    /// The core unit must always be enabled. Any attempts to disable it due to the presence of additional pages or state-related data will be rejected.
    pub can_disable: bool,
}

impl PluginDescriptor {
    /// It is recommended to explicitly specify the default enabled state, afin of avoiding any
    /// issues when additional description fields need to be added in the future. At this point,
    /// third-party plugins can only come from external directories; therefore, they are considered
    /// as external sources that can be disabled.
    ///
    /// @author kongweiguang
    pub fn new(id: PluginId, name: impl Into<String>, default_enabled: bool) -> Self {
        Self {
            id,
            name: name.into(),
            default_enabled,
            source: PluginSource::External,
            can_disable: true,
        }
    }

    /// All built-in units are enabled by default. Only those core units are marked as non-disabling, thereby avoiding the need for the caller to specify additional switch tables.
    ///
    /// @author kongweiguang
    pub fn builtin(id: PluginId, name: impl Into<String>, can_disable: bool) -> Self {
        Self {
            id,
            name: name.into(),
            default_enabled: true,
            source: PluginSource::Builtin,
            can_disable,
        }
    }
}

/// The host can reference the actual workspace content, or it can be empty, just like a system RDP launcher.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct HostTypeDescriptor {
    pub id: HostTypeId,
    pub provider: PluginId,
    /// The built-in host continues to use the existing file keys. The plugin contributor identity must still be unique across all categories.
    pub configuration_type: String,
    pub name: String,
    pub content_type: Option<ContentTypeId>,
}

impl HostTypeDescriptor {
    /// Pass both the contribution identity and disk configuration keys in order to maintain compatibility with the persistent format used by existing built-in hosts.
    ///
    /// @author kongweiguang
    pub fn new(
        id: HostTypeId,
        provider: PluginId,
        configuration_type: impl Into<String>,
        name: impl Into<String>,
        content_type: Option<ContentTypeId>,
    ) -> Self {
        Self {
            id,
            provider,
            configuration_type: configuration_type.into(),
            name: name.into(),
            content_type,
        }
    }
}

/// The content of the workspace only declares the identity and source, while the specific GPUI factory is retained on the UI side.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct ContentDescriptor {
    pub id: ContentTypeId,
    pub provider: PluginId,
    pub name: String,
}

impl ContentDescriptor {
    /// The construction process only involves declarations of stable identities; cross-contribution references are verified during the freezing phase.
    ///
    /// @author kongweiguang
    pub fn new(id: ContentTypeId, provider: PluginId, name: impl Into<String>) -> Self {
        Self {
            id,
            provider,
            name: name.into(),
        }
    }
}

/// The tool panel can be associated with workspace content, but it does not own the sessions or tasks corresponding to that content.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct ToolDescriptor {
    pub id: ToolId,
    pub provider: PluginId,
    pub name: String,
    pub content_type: Option<ContentTypeId>,
}

impl ToolDescriptor {
    /// Content association is optional, so tools that only provide sidebar views do not need to fake the workspace content.
    ///
    /// @author kongweiguang
    pub fn new(
        id: ToolId,
        provider: PluginId,
        name: impl Into<String>,
        content_type: Option<ContentTypeId>,
    ) -> Self {
        Self {
            id,
            provider,
            name: name.into(),
            content_type,
        }
    }
}

/// It becomes variable only during the initialization phase of the assembly process. This allows for the declaration of contributions in any order, with all references being verified uniformly.
#[derive(Default)]
pub struct PluginRegistryBuilder {
    providers: Vec<PluginDescriptor>,
    host_types: Vec<HostTypeDescriptor>,
    content_types: Vec<ContentDescriptor>,
    tools: Vec<ToolDescriptor>,
}

impl PluginRegistryBuilder {
    /// Returns an empty assembler. After being frozen, it cannot be registered anymore due to restrictions imposed by type boundaries.
    ///
    /// @author kongweiguang
    pub fn new() -> Self {
        Self::default()
    }

    /// After the built-in metadata for reuse is defined, other static sources can be added to it. Ultimately, all these elements need to be unified and verified before use.
    ///
    /// @author kongweiguang
    pub fn register_builtins(&mut self) -> Result<&mut Self, PluginRegistryError> {
        builtin::register(self)?;
        Ok(self)
    }

    /// The recording of providers should be done later, with any duplicate entries or references being verified after all static sources have been compiled.
    ///
    /// @author kongweiguang
    pub fn register_provider(&mut self, descriptor: PluginDescriptor) -> &mut Self {
        self.providers.push(descriptor);
        self
    }

    /// Records the type of host, without taking over any protocol services or host configurations.
    ///
    /// @author kongweiguang
    pub fn register_host_type(&mut self, descriptor: HostTypeDescriptor) -> &mut Self {
        self.host_types.push(descriptor);
        self
    }

    /// Record the type of content in the workspace. The runtime factory is assembled from higher-level components.
    ///
    /// @author kongweiguang
    pub fn register_content_type(&mut self, descriptor: ContentDescriptor) -> &mut Self {
        self.content_types.push(descriptor);
        self
    }

    /// Record the entry point for this tool, to prevent the directory from becoming part of another panel or service’s ownership.
    ///
    /// @author kongweiguang
    pub fn register_tool(&mut self, descriptor: ToolDescriptor) -> &mut Self {
        self.tools.push(descriptor);
        self
    }

    /// First, verify the global identity and all references. Then, consume the assembler to ensure
    /// that the configuration scan identifies immutable snapshots. The built-in provider `kerminal`
    /// is always enabled; external plugins determine their enabling status based on their default
    /// values.
    ///
    /// @author kongweiguang
    pub fn freeze(self) -> Result<PluginRegistry, PluginRegistryError> {
        let mut ids = BTreeSet::new();
        for (id, name) in self
            .providers
            .iter()
            .map(|entry| (entry.id.as_str(), entry.name.as_str()))
            .chain(
                self.host_types
                    .iter()
                    .map(|entry| (entry.id.as_str(), entry.name.as_str())),
            )
            .chain(
                self.content_types
                    .iter()
                    .map(|entry| (entry.id.as_str(), entry.name.as_str())),
            )
            .chain(
                self.tools
                    .iter()
                    .map(|entry| (entry.id.as_str(), entry.name.as_str())),
            )
        {
            if !ids.insert(id) {
                return Err(PluginRegistryError::DuplicateId(id.to_owned()));
            }
            if name.trim().is_empty() {
                return Err(PluginRegistryError::EmptyName(id.to_owned()));
            }
        }

        let mut host_configuration_types = BTreeSet::new();
        for entry in &self.host_types {
            validate_id(&entry.configuration_type)?;
            if !host_configuration_types.insert(entry.configuration_type.as_str()) {
                return Err(PluginRegistryError::DuplicateId(
                    entry.configuration_type.clone(),
                ));
            }
        }

        let providers = self
            .providers
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<BTreeSet<_>>();
        let content_types = self
            .content_types
            .iter()
            .map(|entry| &entry.id)
            .collect::<BTreeSet<_>>();
        for (id, provider, content) in self
            .host_types
            .iter()
            .map(|entry| {
                (
                    entry.id.as_str(),
                    &entry.provider,
                    entry.content_type.as_ref(),
                )
            })
            .chain(
                self.content_types
                    .iter()
                    .map(|entry| (entry.id.as_str(), &entry.provider, None)),
            )
            .chain(self.tools.iter().map(|entry| {
                (
                    entry.id.as_str(),
                    &entry.provider,
                    entry.content_type.as_ref(),
                )
            }))
        {
            if !providers.contains(provider.as_str()) {
                return Err(PluginRegistryError::MissingProvider {
                    contribution: id.to_owned(),
                    provider: provider.to_string(),
                });
            }
            if let Some(content) = content
                && !content_types.contains(content)
            {
                return Err(PluginRegistryError::MissingContent {
                    contribution: id.to_owned(),
                    content: content.to_string(),
                });
            }
        }

        let enabled = self
            .providers
            .iter()
            .filter(|entry| match entry.source {
                PluginSource::Builtin => true,
                PluginSource::External => entry.default_enabled,
            })
            .map(|entry| entry.id.clone())
            .collect();

        Ok(PluginRegistry {
            providers: self.providers,
            host_types: self.host_types,
            content_types: self.content_types,
            tools: self.tools,
            enabled,
        })
    }
}

/// It is a verified and unmodifiable directory snapshot that does not hold any running services or views.
#[derive(Clone, Debug, Default)]
pub struct PluginRegistry {
    providers: Vec<PluginDescriptor>,
    host_types: Vec<HostTypeDescriptor>,
    content_types: Vec<ContentDescriptor>,
    tools: Vec<ToolDescriptor>,
    /// The set of plugins that are enabled during freezing period. All declarations are retained permanently, and the entry point only queries this view.
    enabled: BTreeSet<PluginId>,
}

impl PluginRegistry {
    /// Empty directories are used for testing without the need for plugins and for creating independent interfaces. Production desktops require explicit injection of complete snapshots.
    ///
    /// @author kongweiguang
    pub fn empty() -> Self {
        Self::default()
    }

    /// Reuse the built-in declarations for production purposes, and verify them before returning them. Invalid declarations will cause the startup to fail outright.
    ///
    /// @author kongweiguang
    pub fn builtin() -> crate::AppResult<Self> {
        let mut builder = PluginRegistryBuilder::new();
        builder.register_builtins().map_err(|source| {
            crate::AppError::infrastructure_with_source("内置插件注册失败", source)
        })?;
        builder.freeze().map_err(|source| {
            crate::AppError::infrastructure_with_source("内置插件注册失败", source)
        })
    }

    /// Return to the verified static sources in the specified assembly order.
    ///
    /// @author kongweiguang
    pub fn providers(&self) -> &[PluginDescriptor] {
        &self.providers
    }

    /// Return to the host description in the order of assembly, so that the configuration settings can be shared with the host UI in the same directory.
    ///
    /// @author kongweiguang
    pub fn host_types(&self) -> &[HostTypeDescriptor] {
        &self.host_types
    }

    /// Return the description of the workspace without exposing the ownership of the factory in its operational state.
    ///
    /// @author kongweiguang
    pub fn content_types(&self) -> &[ContentDescriptor] {
        &self.content_types
    }

    /// Returns the description of the tool, without changing the existing order or the lifecycle of the panel.
    ///
    /// @author kongweiguang
    pub fn tools(&self) -> &[ToolDescriptor] {
        &self.tools
    }

    /// It allows the boundary to search for sources using persistent strings. Identities that are unknown will not be replaced by other plugins.
    ///
    /// @author kongweiguang
    pub fn provider(&self, id: &str) -> Option<&PluginDescriptor> {
        self.providers.iter().find(|entry| entry.id.as_str() == id)
    }

    /// Configured to read host descriptions based on stable identities, rather than inferring types based on display names.
    ///
    /// @author kongweiguang
    pub fn host_type(&self, id: &str) -> Option<&HostTypeDescriptor> {
        self.host_types.iter().find(|entry| entry.id.as_str() == id)
    }

    /// Use the original host configuration and source to find relevant contributions, avoiding the mistake of treating old disk keys as cross-category identities.
    ///
    /// @author kongweiguang
    pub fn host_type_for_configuration(
        &self,
        provider: &str,
        kind: &str,
    ) -> Option<&HostTypeDescriptor> {
        self.host_types
            .iter()
            .find(|entry| entry.provider.as_str() == provider && entry.configuration_type == kind)
    }

    /// Allow the content factory to verify their contribution statements, preventing rendering of unknown identities.
    ///
    /// @author kongweiguang
    pub fn content_type(&self, id: &str) -> Option<&ContentDescriptor> {
        self.content_types
            .iter()
            .find(|entry| entry.id.as_str() == id)
    }

    /// It is allowed for the tool factory to verify their contribution statements, thereby preventing the misuse of other entry points.
    ///
    /// @author kongweiguang
    pub fn tool(&self, id: &str) -> Option<&ToolDescriptor> {
        self.tools.iter().find(|entry| entry.id.as_str() == id)
    }

    /// plugin query is synonymous with provider query. The new naming convention makes it easier to express whether a plugin is available or not.
    ///
    /// @author kongweiguang
    pub fn plugin(&self, id: &str) -> Option<&PluginDescriptor> {
        self.provider(id)
    }

    /// Only those directories that exist and are enabled for viewing will return true. All identities that are unknown are considered unavailable.
    ///
    /// @author kongweiguang
    pub fn is_enabled(&self, id: &str) -> bool {
        self.providers
            .iter()
            .any(|entry| entry.id.as_str() == id && self.enabled.contains(&entry.id))
    }

    /// Whether the content is available is determined by the provider. After disabling external plugins, the declaration remains active, allowing the workspace to recognize the original identity again.
    ///
    /// @author kongweiguang
    pub fn content_type_enabled(&self, id: &str) -> bool {
        self.content_type(id)
            .is_some_and(|entry| self.enabled.contains(&entry.provider))
    }

    /// The tool interface can be activated or deactivated depending on the provider. The order in which the panels appear, as well as their positioning preferences, are determined by the settings layer.
    ///
    /// @author kongweiguang
    pub fn tool_enabled(&self, id: &str) -> bool {
        self.tool(id)
            .is_some_and(|entry| self.enabled.contains(&entry.provider))
    }

    /// Determine availability based on the host configuration type. The configuration key must be unique across all instances during freezing period.
    ///
    /// @author kongweiguang
    pub fn host_type_enabled(&self, configuration_type: &str) -> bool {
        self.host_types
            .iter()
            .find(|entry| entry.configuration_type == configuration_type)
            .is_some_and(|entry| self.enabled.contains(&entry.provider))
    }

    /// The old host configuration includes both the provider and type information. It is necessary to determine the location of these elements before checking the activation status of the corresponding providers.
    ///
    /// @author kongweiguang
    pub fn host_type_enabled_for(&self, provider: &str, configuration_type: &str) -> bool {
        self.host_type_for_configuration(provider, configuration_type)
            .is_some_and(|entry| self.enabled.contains(&entry.provider))
    }
}
