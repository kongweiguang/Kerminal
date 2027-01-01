//! Stable identity and persisted state for external plugins, independent of processes or the filesystem.
//! @author kongweiguang

use std::{collections::BTreeMap, fmt, path::PathBuf, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// An invalid identity carries no file content, avoiding bringing untrusted input into the persistence path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvalidPluginIdentity;

impl fmt::Display for InvalidPluginIdentity {
    /// Uses a fixed description, leaving the concrete input for the caller to diagnose in a controlled context.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("invalid external plugin identity")
    }
}

impl std::error::Error for InvalidPluginIdentity {}

/// Identity is used for both config keys and directory names, so it is always validated at construction and deserialization.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PluginId(String);

impl PluginId {
    /// Fixes the ASCII syntax of publisher.name, blocking path separators and case aliases from entering storage;
    /// also rejects segments that would conflict with state files or Windows device names, because the identity is used directly as a directory name.
    pub fn parse(value: impl Into<String>) -> Result<Self, InvalidPluginIdentity> {
        let value = value.into();
        let Some((publisher, name)) = value.split_once('.') else {
            return Err(InvalidPluginIdentity);
        };
        if !valid_part(publisher, 39) || !valid_part(name, 63) {
            return Err(InvalidPluginIdentity);
        }
        // Windows reserved-name detection only looks at the stem before the first dot (e.g. `con.txt`), so `acme.con`
        // would still land as a device name; it must be rejected uniformly at the identity layer.
        let first_segment = value.split('.').next().unwrap_or(&value);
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
        ) || value == "state.toml"
            || value == "state.json"
            || (value.starts_with("state-recovery-") && value.ends_with(".json"));
        if reserved {
            return Err(InvalidPluginIdentity);
        }
        Ok(Self(value))
    }

    /// Returns the validated raw identity, for reuse in persistence keys and protocol messages.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The identity has completed reserved-name and syntax validation at construction and can be used directly as the single-level `plugins/<id>` directory name;
    /// exposing this entry point lets path construction and identity validation share the same rule, avoiding each module splicing its own.
    pub fn storage_segment(&self) -> &str {
        self.as_str()
    }
}

/// The first character cannot be a hyphen; the remaining characters allow only lowercase ASCII, keeping directory identity consistent across platforms.
fn valid_part(value: &str, maximum: usize) -> bool {
    let bytes = value.as_bytes();
    (2..=maximum).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

impl fmt::Display for PluginId {
    /// Displays the stable identity instead of a localized name, avoiding runtime mapping depending on UI language.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for PluginId {
    type Err = InvalidPluginIdentity;

    /// The string entry point and storage entry point use the same identity rule.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl Serialize for PluginId {
    /// JSON object keys keep the human-readable raw stable identity.
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for PluginId {
    /// Does not trust keys in on-disk files; deserialization must also pass the identity gate.
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::parse(String::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

/// The version must follow SemVer; arbitrary text cannot participate in version directory splicing.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PluginVersion(semver::Version);

impl PluginVersion {
    /// Accepts only the canonical form, avoiding multiple directories for the same version or comparison identity.
    pub fn parse(value: &str) -> Result<Self, InvalidPluginIdentity> {
        let version = semver::Version::parse(value).map_err(|_| InvalidPluginIdentity)?;
        if version.to_string() != value {
            return Err(InvalidPluginIdentity);
        }
        Ok(Self(version))
    }

    /// Exposes SemVer rules for compatibility decisions, not guessing the host API version at the domain layer.
    pub fn as_semver(&self) -> &semver::Version {
        &self.0
    }
}

impl fmt::Display for PluginVersion {
    /// Outputs a directory identity consistent with parsing, preserving pre-release and build metadata.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for PluginVersion {
    type Err = InvalidPluginIdentity;

    /// All string construction paths accept the same SemVer spec.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl Serialize for PluginVersion {
    /// Persisted state uses standard SemVer text, easing manual review and protocol interop.
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for PluginVersion {
    /// A corrupted version cannot become a file path, nor be silently normalized at startup.
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::parse(&String::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

/// The directory-tree fingerprint turns 'which content was seen' into a persistable comparison identity; the algorithm version is written into the value,
/// so old records are not mistaken as consistent when the digest rule is later upgraded.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PluginFingerprint(String);

impl PluginFingerprint {
    /// Accepts only a fixed version prefix and a lowercase hex body, preventing arbitrary plugin text from impersonating a verified conclusion.
    pub fn parse(value: impl Into<String>) -> Result<Self, InvalidPluginIdentity> {
        let value = value.into();
        let Some(hex) = value.strip_prefix("v1:") else {
            return Err(InvalidPluginIdentity);
        };
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(InvalidPluginIdentity);
        }
        Ok(Self(value))
    }

    /// Exposes the full value, for persistence and cross-startup comparison to share the same representation.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PluginFingerprint {
    /// Both the state file and diagnostics use the full digest with the algorithm version.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for PluginFingerprint {
    /// The persisted format stays a single string, avoiding a second field convention for the struct.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for PluginFingerprint {
    /// On-disk content is untrusted; deserialization must also pass the same digest format gate.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(String::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

/// Installation source and runtime capability are separate; drop-in means the user placed it directly into the directory without install confirmation.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginSource {
    Official,
    Local,
    DropIn,
}

/// Installation status describes only on-disk evidence and does not replace runtime process status.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PluginInstallStatus {
    #[default]
    Ready,
    Missing,
    Corrupt,
    /// Legacy script packages keep their on-site files for uninstall, but the current host no longer runs their views or runtime.
    Unsupported {
        reason: PluginUnsupportedReason,
    },
}

/// Unsupported reasons use a fixed enum, avoiding writing plugin text into persisted state.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginUnsupportedReason {
    ScriptRemoved,
}

/// The startup window records only crashes frozen before the first frame, avoiding safe mode on ordinary exits.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginBootPhase {
    #[default]
    Starting,
    RegistryFrozen,
    FirstFrame,
}

/// The startup identity prevents a late first-frame receipt from clearing crash evidence left by a newer process.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PluginBootMarker {
    pub id: String,
    pub phase: PluginBootPhase,
    pub consecutive_early_crashes: u8,
}

/// Current format version (v3) of the plugin state file `state.toml`.
///
/// @author kongweiguang
pub const PLUGIN_STORE_SCHEMA: u32 = 3;

/// In-memory projection of the single authoritative state file `state.toml`; an unknown schema must be rejected by the storage layer rather than overwritten.
///
/// v3 keeps only the enable switch, dev links, and marketplace source, removing redundant transitional states such as `builtins`/`pending`/`failures`/
/// `pending_failures`; disk changes are completed by `.pending/` and the 5-step startup convergence.
/// Scalar and array fields are placed before table fields, ensuring TOML serialization always follows the table ordering constraint.
///
/// @author kongweiguang
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PluginStoreState {
    pub schema: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marketplace_sources: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub enabled: BTreeMap<PluginId, bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dev_links: BTreeMap<PluginId, PathBuf>,
}

impl Default for PluginStoreState {
    /// A missing state starts from an empty v3 version; a corrupted file is reported separately by the storage layer and cannot use this default.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            schema: PLUGIN_STORE_SCHEMA,
            marketplace_sources: Vec::new(),
            enabled: BTreeMap::new(),
            dev_links: BTreeMap::new(),
        }
    }
}

/// Process state and installation state are separate; a runtime failure does not secretly rewrite the user enable choice.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PluginRuntimeState {
    Idle,
    Starting,
    Ready { generation: u64 },
    Crashed { generation: u64 },
    Failed,
    Stopping,
}
