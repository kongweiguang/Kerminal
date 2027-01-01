//! User snippet definitions, template variables, and security metadata constraints.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

use crate::model::connections::RemoteShellDialect;

/// Terminal scope a snippet targets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SnippetScope {
    #[default]
    Any,
    Local,
    Ssh,
}

/// Source of a snippet in the catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SnippetCatalogOrigin {
    User,
    Builtin,
}

/// Snippet preferences are isolated by source and stable ID, preventing user snippets and built-in snippets from overwriting each other.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetPreferenceKey {
    pub origin: SnippetCatalogOrigin,
    pub snippet_id: String,
}

/// Favorites and usage history record only the action types the user actually completed, not the rendered command body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SnippetUsageAction {
    Insert,
    Run,
    CopyRendered,
}

/// The catalog preference projection is separate from snippet definitions; missing statistics must not change template content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetPreference {
    pub key: SnippetPreferenceKey,
    pub favorite: bool,
    pub use_count: u64,
    pub last_action: Option<SnippetUsageAction>,
    pub last_used_at_unix_ms: Option<i64>,
}

/// A snippet action completed by one user confirmation uses a stable receipt, so retries after cancellation do not double count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetUsageRecordRequest {
    pub receipt_id: String,
    pub key: SnippetPreferenceKey,
    pub action: SnippetUsageAction,
}

/// A committed usage receipt does not carry sensitive variables or expanded command text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetUsageReceipt {
    pub receipt_id: String,
    pub key: SnippetPreferenceKey,
    pub action: SnippetUsageAction,
    pub occurred_at_unix_ms: i64,
}

/// Cleaning usage traces preserves user favorites and returns the deleted receipt count and the reset preference count separately.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetUsageClearResult {
    pub receipts_removed: u64,
    pub preferences_reset: u64,
}

/// The risk level is given explicitly by snippet metadata, not inferred from the title, tags, or hostname.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SnippetRisk {
    Inspect,
    Change,
    Destructive,
    Unknown,
}

/// Default interaction for insert or execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SnippetDefaultAction {
    Insert,
    Run,
}

/// User-visible context binding type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SnippetContextBindingKind {
    Global,
    Workspace,
    Host,
    HostGroup,
}

/// Snippet applicability binding; non-global must specify a target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetContextBinding {
    pub kind: SnippetContextBindingKind,
    pub target_id: Option<String>,
}

/// Supported variable types; template parsing does not accept arbitrary unknown types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SnippetVariableKind {
    Text,
    Path,
    Port,
    Integer,
    Host,
    Url,
    Service,
    Container,
    Enum,
    Secret,
    Raw,
}

/// Escaping strategy applied when a variable is written into a shell command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SnippetVariableRenderStrategy {
    ShellArg,
    ValidatedRaw,
    Literal,
}

/// Template variable; sensitive variables must not persist default or suggested values in the catalog file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetVariable {
    pub name: String,
    pub label: String,
    pub description: String,
    pub kind: SnippetVariableKind,
    pub required: bool,
    pub default_value: Option<String>,
    pub suggestions: Vec<String>,
    pub validation: Option<String>,
    pub render_strategy: SnippetVariableRenderStrategy,
    pub sensitive: bool,
}

/// User-maintained definition that can be written to `.kerminal/snippets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetDefinition {
    pub id: String,
    pub title: String,
    pub command: String,
    pub description: Option<String>,
    pub tags: Vec<String>,
    /// The catalog order is user-maintained; editing the body should round-trip with the definition through the versioned port.
    pub sort_order: i64,
    pub scope: SnippetScope,
    pub category: Option<String>,
    pub risk: SnippetRisk,
    pub default_action: SnippetDefaultAction,
    pub variables: Vec<SnippetVariable>,
    pub context_bindings: Vec<SnippetContextBinding>,
    pub derived_from: Option<String>,
}

impl SnippetDefinition {
    /// Validates fields, variable policies, and template placeholders all at once before saving the file, avoiding runtime guessing.
    pub fn validate(&self) -> Result<(), SnippetValidationError> {
        if self.title.trim().is_empty() {
            return Err(SnippetValidationError::EmptyTitle);
        }
        if self.title.chars().count() > 80 {
            return Err(SnippetValidationError::TitleTooLong);
        }
        if self.command.trim().is_empty() {
            return Err(SnippetValidationError::EmptyCommand);
        }
        if self.command.chars().count() > 8_000 {
            return Err(SnippetValidationError::CommandTooLong);
        }
        if self.tags.len() > 12 || self.tags.iter().any(|tag| tag.chars().count() > 32) {
            return Err(SnippetValidationError::InvalidTags);
        }
        if self.variables.len() > 32 {
            return Err(SnippetValidationError::TooManyVariables);
        }
        let mut names = HashSet::with_capacity(self.variables.len());
        for variable in &self.variables {
            if !valid_variable_name(&variable.name) || variable.label.trim().is_empty() {
                return Err(SnippetValidationError::InvalidVariableName);
            }
            if !names.insert(variable.name.as_str()) {
                return Err(SnippetValidationError::DuplicateVariable);
            }
            if (variable.kind == SnippetVariableKind::Secret || variable.sensitive)
                && (variable
                    .default_value
                    .as_deref()
                    .is_some_and(|value| !value.is_empty())
                    || !variable.suggestions.is_empty())
            {
                return Err(SnippetValidationError::SensitiveDefaultsForbidden);
            }
            if variable.render_strategy == SnippetVariableRenderStrategy::ValidatedRaw
                && !matches!(
                    variable.kind,
                    SnippetVariableKind::Port
                        | SnippetVariableKind::Integer
                        | SnippetVariableKind::Host
                        | SnippetVariableKind::Service
                        | SnippetVariableKind::Container
                        | SnippetVariableKind::Enum
                )
            {
                return Err(SnippetValidationError::UnsafeRawVariable);
            }
            if variable
                .validation
                .as_deref()
                .is_some_and(invalid_validation_pattern)
            {
                return Err(SnippetValidationError::InvalidValidationPattern);
            }
        }
        if self.context_bindings.iter().any(|binding| {
            binding.kind != SnippetContextBindingKind::Global
                && binding
                    .target_id
                    .as_deref()
                    .is_none_or(|target| target.trim().is_empty())
        }) {
            return Err(SnippetValidationError::MissingContextTarget);
        }
        if !placeholders_are_declared(&self.command, &names) {
            return Err(SnippetValidationError::UndeclaredPlaceholder);
        }
        Ok(())
    }
}

/// Catalog display projection. Statistics and favorites do not change snippet template content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetCatalogItem {
    pub id: String,
    pub origin: SnippetCatalogOrigin,
    pub title: String,
    pub description: String,
    pub template: String,
    pub category: String,
    pub pack: String,
    pub tags: Vec<String>,
    pub scope: SnippetScope,
    pub platforms: Vec<String>,
    pub shells: Vec<String>,
    pub capabilities: Vec<String>,
    pub risk: SnippetRisk,
    pub sensitive: bool,
    pub duration: String,
    pub default_action: SnippetDefaultAction,
    pub variables: Vec<SnippetVariable>,
    pub context_bindings: Vec<SnippetContextBinding>,
    /// Source identity a user snippet keeps when derived from a built-in template, for JSON v1 export round-trip.
    pub derived_from: Option<String>,
    pub catalog_version: Option<String>,
    /// Canonical command identifier from the frozen V2 catalog; user snippets do not have this field.
    pub command_spec: Option<String>,
    /// Maintainer metadata for built-in snippets; trust or execution permission is not inferred from it.
    pub owner: Option<String>,
    /// Verification version declared by a built-in snippet, used only for catalog information display.
    pub tested_version: Option<String>,
    pub source_name: Option<String>,
    pub source_url: Option<String>,
    pub deprecated: bool,
    pub favorite: bool,
    pub use_count: u64,
    pub last_used_at_unix_ms: Option<i64>,
    pub sort_order: i64,
    pub updated_at: String,
}

/// Coarse-grained result of a snippet's runtime applicability rule; cannot be marked compatible when the platform is not reported by a trusted runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SnippetApplicabilityStatus {
    Unrestricted,
    Compatible,
    Unknown,
    Incompatible,
}

/// The applicability result states only currently provable constraints, not treating a missing platform or exact shell name as a match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SnippetApplicabilityReason {
    TargetNotAvailable,
    PlatformNotReported,
    ExactShellNotReported,
    ShellDialectMismatch,
}

/// Pure applicability judgment result shared by the application and UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetApplicabilityAssessment {
    pub status: SnippetApplicabilityStatus,
    pub reason: Option<SnippetApplicabilityReason>,
}

/// Determines whether a built-in snippet is clearly incompatible based on catalog declarations and the trusted runtime dialect.
///
/// POSIX represents only one class of escaping protocol and cannot be used to determine whether it is Bash or Zsh; the platform must also come from a trusted source bound to the current session,
/// so the unprovable parts return Unknown. User snippets do not inherit the built-in catalog's restrictions.
///
/// @author kongweiguang
pub fn assess_snippet_applicability(
    origin: SnippetCatalogOrigin,
    platforms: &[String],
    shells: &[String],
    shell_dialect: Option<RemoteShellDialect>,
) -> SnippetApplicabilityAssessment {
    if origin == SnippetCatalogOrigin::User || (platforms.is_empty() && shells.is_empty()) {
        return SnippetApplicabilityAssessment {
            status: SnippetApplicabilityStatus::Unrestricted,
            reason: None,
        };
    }

    if !shells.is_empty() {
        let Some(dialect) = shell_dialect else {
            return unknown_applicability(SnippetApplicabilityReason::TargetNotAvailable);
        };
        match assess_shell_dialect(shells, dialect) {
            ShellApplicability::Incompatible => {
                return SnippetApplicabilityAssessment {
                    status: SnippetApplicabilityStatus::Incompatible,
                    reason: Some(SnippetApplicabilityReason::ShellDialectMismatch),
                };
            }
            ShellApplicability::Unknown => {
                return unknown_applicability(SnippetApplicabilityReason::ExactShellNotReported);
            }
            ShellApplicability::Compatible => {}
        }
    }

    if !platforms.is_empty() {
        return unknown_applicability(SnippetApplicabilityReason::PlatformNotReported);
    }

    SnippetApplicabilityAssessment {
        status: SnippetApplicabilityStatus::Compatible,
        reason: None,
    }
}

/// Compares the trusted shell dialect with the declared shell family; POSIX cannot distinguish Bash/Zsh, and an unknown declaration is not enough to prove a conflict.
///
/// @author kongweiguang
fn assess_shell_dialect(shells: &[String], dialect: RemoteShellDialect) -> ShellApplicability {
    let declared = shells
        .iter()
        .map(|shell| declared_shell_family(shell))
        .collect::<Vec<_>>();
    let has_unknown_name = declared.iter().any(Option::is_none);
    let families = declared.into_iter().flatten().collect::<Vec<_>>();

    match dialect {
        RemoteShellDialect::Unknown => ShellApplicability::Unknown,
        RemoteShellDialect::Posix => {
            if families.contains(&DeclaredShellFamily::Posix) || has_unknown_name {
                ShellApplicability::Unknown
            } else {
                ShellApplicability::Incompatible
            }
        }
        RemoteShellDialect::Fish => {
            assess_named_shell_family(&families, has_unknown_name, DeclaredShellFamily::Fish)
        }
        RemoteShellDialect::PowerShell => {
            assess_named_shell_family(&families, has_unknown_name, DeclaredShellFamily::PowerShell)
        }
    }
}

/// Returns a match only when the catalog explicitly declares the current shell family; an unknown name blocks negative compatibility judgments.
fn assess_named_shell_family(
    families: &[DeclaredShellFamily],
    has_unknown_name: bool,
    current: DeclaredShellFamily,
) -> ShellApplicability {
    if families.contains(&current) {
        ShellApplicability::Compatible
    } else if has_unknown_name {
        ShellApplicability::Unknown
    } else {
        ShellApplicability::Incompatible
    }
}

/// Normalizes shell names in the frozen catalog; unrecognizable labels stay Unknown rather than having their semantics guessed.
fn declared_shell_family(shell: &str) -> Option<DeclaredShellFamily> {
    let normalized = shell
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    match normalized.as_str() {
        "bash" | "zsh" | "sh" => Some(DeclaredShellFamily::Posix),
        "fish" => Some(DeclaredShellFamily::Fish),
        "powershell" | "powershellcore" | "pwsh" => Some(DeclaredShellFamily::PowerShell),
        "cmd" | "cmdexe" => Some(DeclaredShellFamily::WindowsCommand),
        _ => None,
    }
}

/// Constructs an explicit Unknown, uniformly preserving the unverifiable reason for the UI to display.
fn unknown_applicability(reason: SnippetApplicabilityReason) -> SnippetApplicabilityAssessment {
    SnippetApplicabilityAssessment {
        status: SnippetApplicabilityStatus::Unknown,
        reason: Some(reason),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeclaredShellFamily {
    Posix,
    Fish,
    PowerShell,
    WindowsCommand,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShellApplicability {
    Compatible,
    Unknown,
    Incompatible,
}

/// Query conditions used when listing user or built-in snippets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetCatalogListRequest {
    pub query: Option<String>,
    pub origin: Option<SnippetCatalogOrigin>,
    pub scope: Option<SnippetScope>,
    pub limit: Option<usize>,
}

/// Domain validation error before a snippet file enters the catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnippetValidationError {
    EmptyTitle,
    TitleTooLong,
    EmptyCommand,
    CommandTooLong,
    InvalidTags,
    InvalidVariableName,
    DuplicateVariable,
    SensitiveDefaultsForbidden,
    UnsafeRawVariable,
    InvalidValidationPattern,
    MissingContextTarget,
    UndeclaredPlaceholder,
    TooManyVariables,
}

/// Restricts variable names to template identifiers, preventing the placeholder syntax from being confused by shell fragments or path separators.
fn valid_variable_name(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|character| character == '_' || character.is_ascii_alphabetic())
        && characters.all(|character| character == '_' || character.is_ascii_alphanumeric())
}

/// Confirms that each double-brace placeholder is closed and references a declared variable, avoiding discovering a broken template at runtime after saving.
fn placeholders_are_declared(command: &str, declared: &HashSet<&str>) -> bool {
    let mut remaining = command;
    loop {
        let Some(open) = remaining.find("{{") else {
            return !remaining.contains("}}");
        };
        if remaining[..open].contains("}}") {
            return false;
        }
        let after_open = &remaining[open + 2..];
        let Some(close) = after_open.find("}}") else {
            return false;
        };
        let name = &after_open[..close];
        if !valid_variable_name(name) || !declared.contains(name) {
            return false;
        }
        remaining = &after_open[close + 2..];
    }
}

/// Restricts validation expression capabilities, preventing configuration files from introducing high-risk backtracking features.
fn invalid_validation_pattern(pattern: &str) -> bool {
    pattern.len() > 128
        || pattern
            .chars()
            .any(|value| matches!(value, '(' | ')' | '{' | '}' | '|' | '\r' | '\n'))
        || pattern.contains("(?")
        || (1..=9).any(|digit| pattern.contains(&format!("\\{digit}")))
}
