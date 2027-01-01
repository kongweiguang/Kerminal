//! Narrow deserialization model for the builtin command suggestion resources.
//!
//! @author kongweiguang

use serde::Deserialize;

/// One static command definition with its provenance metadata.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(super) struct CommandSpec {
    pub schema_version: u32,
    pub command: String,
    pub aliases: Vec<String>,
    pub platforms: Vec<Platform>,
    pub shells: Vec<Shell>,
    pub description: String,
    pub source: SourceSpec,
    pub tested_version: String,
    pub owner: String,
    pub updated_at: String,
    pub safety: SafetySpec,
    pub subcommands: Vec<SubcommandSpec>,
    pub options: Vec<OptionSpec>,
    pub arguments: Vec<ArgumentSpec>,
}

impl Default for CommandSpec {
    /// Missing fields take schema v1 base values; later versions are explicitly rejected by the loader.
    fn default() -> Self {
        Self {
            schema_version: 0,
            command: String::new(),
            aliases: Vec::new(),
            platforms: Vec::new(),
            shells: Vec::new(),
            description: String::new(),
            source: SourceSpec::default(),
            tested_version: String::new(),
            owner: String::new(),
            updated_at: String::new(),
            safety: SafetySpec::default(),
            subcommands: Vec::new(),
            options: Vec::new(),
            arguments: Vec::new(),
        }
    }
}

/// Source name and link only serve as candidate provenance notes, never as execution instructions.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(super) struct SourceSpec {
    pub name: String,
    pub url: String,
}

/// Platforms declared by the resource; when a remote target has no trusted platform info, never guess from this.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Platform {
    Windows,
    Macos,
    Linux,
}

impl Platform {
    /// Only match platforms known to this machine with local session constraints.
    pub(super) fn is_current(self) -> bool {
        matches!(
            (self, std::env::consts::OS),
            (Self::Windows, "windows") | (Self::Macos, "macos") | (Self::Linux, "linux")
        )
    }
}

/// Shell names supported by schema v1.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Shell {
    Bash,
    Zsh,
    Fish,
    #[serde(rename = "power_shell")]
    Pwsh,
    Cmd,
}

/// Static safety markers; sensitive content never enters suggestion display, dangerous items only enter the active menu.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(super) enum Sensitivity {
    #[default]
    Normal,
    Dangerous,
    Sensitive,
}

/// Display safety rules shared by root commands, subcommands and options.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(super) struct SafetySpec {
    pub sensitivity: Sensitivity,
    pub allow_inline: bool,
    pub warning: Option<String>,
}

impl Default for SafetySpec {
    /// When schema v1 declares no safety field, treat as an ordinary inline-completable command.
    fn default() -> Self {
        Self {
            sensitivity: Sensitivity::Normal,
            allow_inline: true,
            warning: None,
        }
    }
}

/// Optional hierarchical subcommands; path denotes their direct parent command.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(super) struct SubcommandSpec {
    pub name: String,
    pub aliases: Vec<String>,
    pub path: Vec<String>,
    pub description: String,
    pub safety: SafetySpec,
}

impl Default for SubcommandSpec {
    /// Missing fields stay empty; the loader rejects subcommands without a stable name.
    fn default() -> Self {
        Self {
            name: String::new(),
            aliases: Vec::new(),
            path: Vec::new(),
            description: String::new(),
            safety: SafetySpec::default(),
        }
    }
}

/// Read-only option descriptions and possible argument values.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(super) struct OptionSpec {
    pub name: String,
    pub aliases: Vec<String>,
    pub path: Vec<String>,
    pub description: String,
    pub argument: Option<OptionArgumentSpec>,
    pub relationships: RelationshipSpec,
    pub safety: SafetySpec,
}

impl Default for OptionSpec {
    /// Optional fields use schema v1 defaults, staying compatible with originally valid resources that omit fields.
    fn default() -> Self {
        Self {
            name: String::new(),
            aliases: Vec::new(),
            path: Vec::new(),
            description: String::new(),
            argument: None,
            relationships: RelationshipSpec::default(),
            safety: SafetySpec::default(),
        }
    }
}

/// Placeholder values accepted by the option; completions are only generated for static enum values.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(super) struct OptionArgumentSpec {
    pub placeholder: String,
    pub values: Vec<String>,
}

/// Command positional arguments with enum values may participate in exact completion.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum ArgumentKind {
    #[default]
    String,
    Path,
    Directory,
    File,
    Integer,
    Enum,
    Host,
    Url,
}

/// Positional argument descriptions; to avoid guessing argument positions, only unique enum arguments are used.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(super) struct ArgumentSpec {
    pub name: String,
    pub path: Vec<String>,
    pub description: String,
    pub kind: ArgumentKind,
    pub required: bool,
    pub values: Vec<String>,
    pub relationships: RelationshipSpec,
    pub safety: SafetySpec,
}

impl Default for ArgumentSpec {
    /// Missing fields adapt to schema v1 defaults, never inferring path or enum meaning.
    fn default() -> Self {
        Self {
            name: String::new(),
            path: Vec::new(),
            description: String::new(),
            kind: ArgumentKind::String,
            required: false,
            values: Vec::new(),
            relationships: RelationshipSpec::default(),
            safety: SafetySpec::default(),
        }
    }
}

/// Option relations are used to avoid displaying candidates that conflict with current input.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(super) struct RelationshipSpec {
    pub conflicts_with: Vec<String>,
    pub requires: Vec<String>,
}
