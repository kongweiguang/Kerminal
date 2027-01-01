//! Release and dev builds select the data root in the same entry; prerelease packages never take over the formal config.
//!
//! @author kongweiguang

use std::{
    env,
    error::Error,
    ffi::OsString,
    fmt,
    path::{Component, Path, PathBuf},
};

#[cfg(windows)]
use std::ffi::OsStr;

pub(crate) const CONFIG_ROOT_ENV: &str = "KERMINAL_CONFIG_ROOT";

/// A resolved data root; keep the type boundary so callers cannot mistake the working directory for a persistent directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigRoot(PathBuf);

impl ConfigRoot {
    /// Desktop and maintenance tools share the release identity and explicit override rules so precheck and startup do not land on different roots.
    ///
    /// @author kongweiguang
    pub fn resolve() -> Result<Self, ConfigRootError> {
        let override_path = env::var_os(CONFIG_ROOT_ENV);
        let formal_build = Self::uses_formal_default();
        let home = override_path.is_none().then(|| {
            if formal_build {
                dirs::home_dir()
            } else {
                development_home_dir()
            }
        });
        let path = resolve_from_inputs(override_path, home.flatten(), formal_build)?;
        Ok(Self(path))
    }

    /// Return the default root for this build when unaffected by env vars, for exported config to compare the actual effective root.
    ///
    /// @author kongweiguang
    pub(crate) fn default_root() -> Result<PathBuf, ConfigRootError> {
        let formal_build = Self::uses_formal_default();
        let home = if formal_build {
            dirs::home_dir()
        } else {
            development_home_dir()
        };
        resolve_from_inputs(None, home, formal_build)
    }

    /// Ordinary dev builds and any prerelease package never touch the legacy formal root; installation status is not guessed from the executable path.
    pub(crate) const fn uses_formal_default() -> bool {
        !cfg!(debug_assertions) && env!("CARGO_PKG_VERSION_PRE").is_empty()
    }

    /// Share one resolved root directory across config, vault, and database adapters.
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// Keep the same type boundary when switching to an isolated root after recovery succeeds; never implicitly treat an arbitrary path as a validated config.
    ///
    /// @author kongweiguang
    pub(crate) fn from_path(path: PathBuf) -> Self {
        Self(path)
    }

    /// Backup policy uses strict identity matching: return false when unresolvable or unprovably equal, never opening whole-root renames for arbitrary external directories.
    /// Both formal and dev default roots are recognized, and the whole process only reads existing path metadata.
    ///
    /// @author kongweiguang
    pub(crate) fn points_to_default(path: &Path) -> bool {
        let current_dir = env::current_dir().ok();
        points_to_named_default(path, dirs::home_dir(), current_dir.as_deref(), ".kerminal")
            || points_to_named_default(
                path,
                if Self::uses_formal_default() {
                    dirs::home_dir()
                } else {
                    development_home_dir()
                },
                current_dir.as_deref(),
                ".kerminal-gpui",
            )
    }
}

/// Explicit override wins; the formal build reuses the legacy root so the same data is migrated instead of creating an empty workspace.
///
/// @author kongweiguang
fn resolve_from_inputs(
    override_path: Option<OsString>,
    home_dir: Option<PathBuf>,
    formal_build: bool,
) -> Result<PathBuf, ConfigRootError> {
    if let Some(path) = override_path {
        if path.is_empty() {
            return Err(ConfigRootError::EmptyOverride);
        }
        return Ok(PathBuf::from(path));
    }

    if formal_build {
        formal_default_root(home_dir)
    } else {
        home_dir
            .map(|home| home.join(".kerminal-gpui"))
            .ok_or(ConfigRootError::HomeDirectoryUnavailable)
    }
}

/// Use the same system home directory join rules as 0.3, unaffected by custom Windows `USERPROFILE` values.
///
/// @author kongweiguang
#[cfg_attr(not(test), allow(dead_code))] // Called only by `points_to_formal_default_from_inputs` and unit tests.
fn formal_default_root(home_dir: Option<PathBuf>) -> Result<PathBuf, ConfigRootError> {
    home_dir
        .map(|home| home.join(".kerminal"))
        .ok_or(ConfigRootError::HomeDirectoryUnavailable)
}

/// Skip the legacy instance check only when paths are provably distinct directories; conservatively enable it when home, cwd, or platform path identity is unclear.
///
/// @author kongweiguang
#[cfg_attr(not(test), allow(dead_code))] // Called only by unit tests, preserving regression coverage for the formal root path identity boundary.
fn points_to_formal_default_from_inputs(
    path: &Path,
    home_dir: Option<PathBuf>,
    current_dir: Option<PathBuf>,
) -> bool {
    let Ok(formal_root) = formal_default_root(home_dir) else {
        return true;
    };
    // A relative home cannot be proven identical to the formal directory used by legacy versions.
    if !formal_root.is_absolute() {
        return true;
    }
    let Some(path) = resolved_path_identity(path, current_dir.as_deref()) else {
        return true;
    };
    let Some(formal_root) = resolved_path_identity(&formal_root, current_dir.as_deref()) else {
        return true;
    };
    paths_may_match_formal_root(&path, &formal_root)
}

/// Strictly compare a named default root; unlike the conservative true branch of the legacy instance check, uncertainty here forbids high-risk operations.
///
/// @author kongweiguang
fn points_to_named_default(
    path: &Path,
    home_dir: Option<PathBuf>,
    current_dir: Option<&Path>,
    directory_name: &str,
) -> bool {
    let Some(home_dir) = home_dir else {
        return false;
    };
    let default_root = home_dir.join(directory_name);
    if !default_root.is_absolute() {
        return false;
    }
    let Some(path) = resolved_path_identity(path, current_dir) else {
        return false;
    };
    let Some(default_root) = resolved_path_identity(&default_root, current_dir) else {
        return false;
    };
    paths_strictly_match_default(&path, &default_root)
}

/// Resolve formal root identity in filesystem order to avoid treating `..` after a symlink/junction as a purely lexical path.
///
/// Canonicalize the still-existing prefix segment by segment; after a missing suffix is cancelled by `..`, continue resolving later directory aliases.
/// Callers conservatively enable legacy instance probing when identity is unknown; this function only reads metadata and creates no root directory or migration file.
/// Component's Prefix variant exists on all platforms; matching stays exhaustive and platform-specific prefix checks are limited to Windows separately.
///
/// @author kongweiguang
pub(crate) fn resolved_path_identity(path: &Path, current_dir: Option<&Path>) -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(Component::Prefix(prefix)) = path.components().next()
        && !matches!(
            prefix.kind(),
            std::path::Prefix::Disk(_)
                | std::path::Prefix::VerbatimDisk(_)
                | std::path::Prefix::UNC(_, _)
                | std::path::Prefix::VerbatimUNC(_, _)
        )
    {
        return None;
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        #[cfg(windows)]
        if path.has_root() || matches!(path.components().next(), Some(Component::Prefix(_))) {
            return None;
        }
        let current_dir = current_dir.filter(|directory| directory.is_absolute())?;
        current_dir.join(path)
    };

    let mut resolved = PathBuf::new();
    let mut unresolved_suffix = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(_) => {
                resolved.push(component.as_os_str());
            }
            Component::RootDir => {
                resolved.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                // After a missing suffix is cancelled by `..`, subsequent components must retry resolving link identity.
                if !unresolved_suffix.pop() {
                    resolved.pop();
                }
            }
            Component::Normal(name) if !unresolved_suffix.as_os_str().is_empty() => {
                unresolved_suffix.push(name);
            }
            Component::Normal(name) => {
                let candidate = resolved.join(name);
                match std::fs::symlink_metadata(&candidate) {
                    Ok(_) => {
                        // Each existing component resolves links first so later `..` follows filesystem path semantics.
                        resolved = std::fs::canonicalize(candidate).ok()?;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        unresolved_suffix.push(name);
                    }
                    Err(_) => return None,
                }
            }
        }
    }

    if !unresolved_suffix.as_os_str().is_empty() {
        resolved.push(unresolved_suffix);
    }
    // At this point ParentDir is handled against the truly resolved prefix; normalization only unifies the Windows verbatim prefix.
    Some(normalize_path(&resolved))
}

/// Single-instance identity preserves filesystem case semantics on top of normal path resolution.
/// Existing components keep canonicalizing; missing suffixes normalize using the nearest existing parent's case flag to avoid identity changes before and after first creation.
///
/// @author kongweiguang
pub(crate) fn resolved_instance_identity(
    path: &Path,
    current_dir: Option<&Path>,
) -> Option<PathBuf> {
    let resolved = resolved_path_identity(path, current_dir)?;
    #[cfg(windows)]
    let resolved = match normalize_windows_instance_identity(&resolved) {
        Some(identity) => identity,
        None => normalize_instance_prefix(resolved),
    };
    Some(resolved)
}

/// Unify the prefix before final hashing; on resolution failure only conservative lexical normalization is done, never guessing directory case.
///
/// @author kongweiguang
pub(crate) fn normalize_instance_identity(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        normalize_instance_prefix(path)
    }
    #[cfg(not(windows))]
    {
        normalize_path(&path)
    }
}

/// The input has already been canonicalized segment by segment by `resolved_path_identity`; only case projection is done here.
/// If the filesystem changes the parent directory between two reads, return the conservative original text instead of chasing a moving link.
///
/// @author kongweiguang
#[cfg(windows)]
fn normalize_windows_instance_identity(path: &Path) -> Option<PathBuf> {
    let mut current = PathBuf::new();
    let mut identity = PathBuf::new();
    let mut missing_case_sensitive = None;

    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                if missing_case_sensitive.is_some() {
                    return None;
                }
                current.push(component.as_os_str());
                identity.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => return None,
            Component::Normal(name) => {
                if let Some(case_sensitive) = missing_case_sensitive {
                    identity.push(identity_component(name, case_sensitive));
                    continue;
                }
                let candidate = current.join(name);
                match std::fs::symlink_metadata(&candidate) {
                    Ok(_) => {
                        let canonical = std::fs::canonicalize(&candidate).ok()?;
                        if canonical.parent().map(normalize_path) != Some(normalize_path(&current))
                        {
                            return None;
                        }
                        let case_sensitive = directory_case_sensitive(&current).unwrap_or(true);
                        let actual_name = canonical.file_name()?;
                        identity.push(identity_component(actual_name, case_sensitive));
                        current = canonical;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        // Missing directories inherit the nearest existing parent's rule; on query failure prefer splitting over wrongly merging.
                        let case_sensitive = directory_case_sensitive(&current).unwrap_or(true);
                        missing_case_sensitive = Some(case_sensitive);
                        identity.push(identity_component(name, case_sensitive));
                    }
                    Err(_) => return None,
                }
            }
        }
    }
    Some(normalize_instance_prefix(identity))
}

/// Open the directory read-only and read Windows' per-directory case flag; creates no files and modifies no reparse points.
///
/// @author kongweiguang
#[cfg(windows)]
fn directory_case_sensitive(path: &Path) -> Option<bool> {
    use std::{
        mem::size_of,
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_CASE_SENSITIVE_INFO, FILE_FLAG_BACKUP_SEMANTICS, FileCaseSensitiveInfo,
        GetFileInformationByHandleEx,
    };

    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut info = FILE_CASE_SENSITIVE_INFO::default();
    // SAFETY: `info` is a writable output buffer with exact length, and `file` stays a valid handle for the duration of the call.
    let result = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileCaseSensitiveInfo,
            (&mut info as *mut FILE_CASE_SENSITIVE_INFO).cast(),
            size_of::<FILE_CASE_SENSITIVE_INFO>() as u32,
        )
    };
    // Unknown flags are also treated conservatively as case-sensitive; do not assume the meaning of future bits.
    (result != 0).then_some(info.Flags != 0)
}

/// Fold only components proven case-insensitive. Unicode uses the Windows invariant uppercase and verifies back with Ordinal comparison;
/// When the mapping cannot be proven, keep the original text so names Windows considers distinct are not merged.
///
/// @author kongweiguang
#[cfg(windows)]
fn identity_component(component: &OsStr, case_sensitive: bool) -> OsString {
    if case_sensitive {
        return component.to_os_string();
    }
    if let Some(value) = component.to_str().filter(|value| value.is_ascii()) {
        return OsString::from(value.to_ascii_uppercase());
    }
    windows_case_key(component).unwrap_or_else(|| component.to_os_string())
}

/// After generating an uppercase candidate, accept only mappings confirmed equivalent by Windows Ordinal case-insensitive comparison.
///
/// @author kongweiguang
#[cfg(windows)]
fn windows_case_key(component: &OsStr) -> Option<OsString> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};

    let source: Vec<u16> = component.encode_wide().collect();
    let mapped = component.to_str()?.to_uppercase();
    let mapped_wide: Vec<u16> = mapped.encode_utf16().collect();
    if source.is_empty()
        || source.contains(&0)
        || mapped_wide.is_empty()
        || mapped_wide.contains(&0)
    {
        return None;
    }
    let source_len = i32::try_from(source.len()).ok()?;
    let mapped_len = i32::try_from(mapped_wide.len()).ok()?;
    // SAFETY: Both UTF-16 buffers are valid during the call; explicit lengths do not rely on NUL termination.
    let comparison = unsafe {
        CompareStringOrdinal(
            source.as_ptr(),
            source_len,
            mapped_wide.as_ptr(),
            mapped_len,
            1,
        )
    };
    (comparison == CSTR_EQUAL).then(|| OsString::from(mapped))
}

/// Drive letters and UNC server/share names do not change with directory case flags; unify their ASCII case and prefix form separately.
///
/// @author kongweiguang
#[cfg(windows)]
fn normalize_instance_prefix(path: PathBuf) -> PathBuf {
    let normalized = normalize_path(&path);
    let mut identity = PathBuf::new();
    for component in normalized.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                std::path::Prefix::Disk(drive) => {
                    identity.push(format!("{}:", char::from(drive).to_ascii_uppercase()));
                }
                std::path::Prefix::UNC(server, share) => {
                    let mut unc = OsString::from(r"\\");
                    unc.push(identity_component(server, false));
                    unc.push(r"\");
                    unc.push(identity_component(share, false));
                    identity.push(unc);
                }
                _ => identity.push(prefix.as_os_str()),
            },
            other => identity.push(other.as_os_str()),
        }
    }
    identity
}

/// Return true only when both path identities are provably identical; unknown identities are treated as different paths, and exports conservatively carry the actual root.
///
/// @author kongweiguang
pub(crate) fn paths_match(left: &Path, right: &Path) -> bool {
    let current_dir = env::current_dir().ok();
    let Some(left) = resolved_path_identity(left, current_dir.as_deref()) else {
        return false;
    };
    let Some(right) = resolved_path_identity(right, current_dir.as_deref()) else {
        return false;
    };
    paths_strictly_match_default(&left, &right)
}

/// Single-instance identity and migration source checks share existing lexical rules; Windows only unifies disk/UNC prefixes without accessing or reopening paths.
///
/// @author kongweiguang
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            #[cfg(windows)]
            Component::Prefix(prefix) => match prefix.kind() {
                std::path::Prefix::VerbatimDisk(drive) => {
                    normalized.push(format!("{}:", char::from(drive)));
                }
                std::path::Prefix::VerbatimUNC(server, share) => {
                    let mut unc = OsString::from(r"\\");
                    unc.push(server);
                    unc.push(r"\");
                    unc.push(share);
                    normalized.push(unc);
                }
                _ => normalized.push(prefix.as_os_str()),
            },
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Windows ASCII case is compared by directory identity; Unicode is not folded here, and when equality or inequality cannot be proven, defer to the conservative gate.
///
/// @author kongweiguang
#[cfg(windows)]
fn paths_may_match_formal_root(left: &Path, right: &Path) -> bool {
    let left: Vec<_> = left.components().collect();
    let right: Vec<_> = right.components().collect();
    if left.len() != right.len() {
        return false;
    }
    for (left, right) in left.into_iter().zip(right) {
        let left = left.as_os_str().as_encoded_bytes();
        let right = right.as_os_str().as_encoded_bytes();
        if left == right || left.eq_ignore_ascii_case(right) {
            continue;
        }
        if left.is_ascii() && right.is_ascii() {
            return false;
        }
    }
    true
}

/// Unix preserves filesystem case semantics and does not rename directories to match the Windows default-root policy.
///
/// @author kongweiguang
#[cfg(not(windows))]
fn paths_may_match_formal_root(left: &Path, right: &Path) -> bool {
    left == right
}

/// Backup authorization does not reuse the legacy instance check's "uncertain counts as match" branch; non-ASCII case that cannot be proven is rejected outright.
///
/// @author kongweiguang
#[cfg(windows)]
fn paths_strictly_match_default(left: &Path, right: &Path) -> bool {
    let left: Vec<_> = left.components().collect();
    let right: Vec<_> = right.components().collect();
    if left.len() != right.len() {
        return false;
    }
    left.into_iter().zip(right).all(|(left, right)| {
        let left = left.as_os_str().as_encoded_bytes();
        let right = right.as_os_str().as_encoded_bytes();
        left == right || (left.is_ascii() && right.is_ascii() && left.eq_ignore_ascii_case(right))
    })
}

/// Unix strict comparison matches formal root comparison, both using case-sensitive path equality.
///
/// @author kongweiguang
#[cfg(not(windows))]
fn paths_strictly_match_default(left: &Path, right: &Path) -> bool {
    left == right
}

/// Dev builds keep environment-based root selection for isolated debugging launches; the formal root is not inferred from mutable Windows env values.
fn development_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let key = "USERPROFILE";
    #[cfg(not(windows))]
    let key = "HOME";

    env::var_os(key).map(PathBuf::from)
}

/// Preserve the error cause when startup directory resolution fails, so the desktop launcher can show actionable diagnostics.
#[derive(Debug)]
pub enum ConfigRootError {
    EmptyOverride,
    HomeDirectoryUnavailable,
}

impl fmt::Display for ConfigRootError {
    /// Show only actionable causes and never echo the user path when directory resolution fails.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyOverride => formatter.write_str("KERMINAL_CONFIG_ROOT cannot be empty"),
            Self::HomeDirectoryUnavailable => {
                formatter.write_str("user home directory is unavailable")
            }
        }
    }
}

impl Error for ConfigRootError {}

#[cfg(test)]
#[path = "../tests/support/config_root_unit.rs"]
mod tests;
