//! Host-environment restoration for the AppImage AppRun-injected environment.
//!
//! The AppRun copied verbatim by cargo-packager 0.11.8 unconditionally overwrites PYTHONHOME and prepends AppDir
//! paths to PATH, LD_LIBRARY_PATH, PYTHONPATH and similar variables. Kerminal does need these values while running inside the
//! AppImage to load bundled dependencies, but newly spawned local PTYs belong to the host shell; continuing to inherit
//! the mount directories would break host python3 and similar programs when the AppDir lacks their standard library or once it is unmounted.
//! Re-running the outer AppImage must also restore the host environment so the new launcher only injects its own AppDir.
//!
//! @author kongweiguang

use std::ffi::{OsStr, OsString};
use std::path::Path;

/// Path-list variables AppRun injects in the form "<AppDir prefix>:<host original value>".
///
/// The list comes from the AppRun source downloaded by cargo-packager 0.11.8; every entry keeps the host original value in the
/// trailing part, so restoration can key on the AppDir components without the launcher saving extra backup variables. Only path-like
/// variables are restored; the AppImage app's own process environment and other non-path variables are left untouched.
///
/// @author kongweiguang
const APPIMAGE_PATH_LIST_VARIABLES: &[&str] = &[
    "PATH",
    "LD_LIBRARY_PATH",
    "PYTHONPATH",
    "XDG_DATA_DIRS",
    "PERLLIB",
    "GSETTINGS_SCHEMA_DIR",
    "QT_PLUGIN_PATH",
    "GST_PLUGIN_SYSTEM_PATH",
    "GST_PLUGIN_SYSTEM_PATH_1_0",
];

/// Identifies the AppImage AppDir from the real executable path.
///
/// Requires both the `<AppDir>/usr/bin/<binary>` layout and the `<AppDir>/AppRun` marker:
/// raw FUSE mounts and directly executed unpacked AppRun binaries both satisfy this contract; a DEB-installed `/usr/bin/kerminal`
/// has no `/AppRun` and development builds do not live inside an AppDir layout, so system paths are never stripped by mistake.
///
/// @author kongweiguang
#[cfg(any(target_os = "linux", test))]
pub(crate) fn appdir_from_executable(executable: &Path) -> Option<std::path::PathBuf> {
    let bin_dir = executable.parent()?;
    if bin_dir.file_name() != Some(OsStr::new("bin")) {
        return None;
    }
    let usr_dir = bin_dir.parent()?;
    if usr_dir.file_name() != Some(OsStr::new("usr")) {
        return None;
    }
    let appdir = usr_dir.parent()?;
    // The filesystem root can never carry the AppDir marker; exclude it explicitly so a system-level layout is not mistaken for a packaging directory.
    if appdir.parent().is_none() || !appdir.join("AppRun").is_file() {
        return None;
    }
    Some(appdir.to_path_buf())
}

/// Strips AppDir-internal components from a path-list variable and returns the host original value.
///
/// AppRun places AppDir components first and the host original value afterwards, so filtering by path component restores
/// the user's own search order without any backup of the original value. Relative paths, other absolute paths and empty
/// components cannot be attributed, so they keep their position to avoid misclassifying explicit machine configuration as launcher injection; when no
/// valid components remain after filtering, returns None, meaning the variable was originally unset or empty.
///
/// @author kongweiguang
fn restore_path_list(value: &OsStr, appdir: &Path) -> Option<OsString> {
    let mut removed = false;
    let mut retained = Vec::new();
    for component in std::env::split_paths(value) {
        if component.starts_with(appdir) {
            removed = true;
        } else {
            retained.push(component);
        }
    }
    if !removed {
        return Some(value.to_os_string());
    }
    if retained.is_empty()
        || retained
            .iter()
            .all(|component| component.as_os_str().is_empty())
    {
        return None;
    }
    // When keeping the host original value, the remaining filtered paths must not be reinterpreted as other paths; if joining fails, conservatively keep the original value.
    match std::env::join_paths(retained) {
        Ok(joined) => Some(joined),
        Err(_) => Some(value.to_os_string()),
    }
}

/// Cleans AppImage launcher-injected values before writing the profile and shell startup environments.
///
/// Only mutates the environment snapshot inherited by CommandBuilder and never touches the process's own environment, so
/// dependency lookup and update self-replacement at AppImage runtime are unaffected. Explicit profile/startup overrides are written
/// by the caller afterwards, so priority is unchanged. AppRun overwrites PYTHONHOME unconditionally and no backup exists
/// for a pre-override machine-explicit value; here we only remove the definite AppDir Python root to avoid fabricating a wrong value.
///
/// @author kongweiguang
pub(crate) fn restore_host_environment(command: &mut portable_pty::CommandBuilder, appdir: &Path) {
    let changes = host_environment_changes(appdir, |name| {
        command.get_env(name).map(OsStr::to_os_string)
    });
    for (name, value) in changes {
        match value {
            Some(restored) => command.env(name, restored),
            None => command.env_remove(name),
        }
    }
}

/// Unifies the restoration rules for PTY spawn and restart; callers provide their own inherited snapshots so the parent process environment is never modified.
fn host_environment_changes(
    appdir: &Path,
    mut get: impl FnMut(&str) -> Option<OsString>,
) -> Vec<(&'static str, Option<OsString>)> {
    let mut changes = Vec::new();
    for &name in APPIMAGE_PATH_LIST_VARIABLES {
        if let Some(value) = get(name) {
            let restored = restore_path_list(&value, appdir);
            if restored.as_deref() != Some(value.as_os_str()) {
                changes.push((name, restored));
            }
        }
    }
    if get("PYTHONHOME").is_some_and(|value| Path::new(&value) == appdir.join("usr")) {
        changes.push(("PYTHONHOME", None));
    }
    changes
}

/// AppImage installation replaces the outer files in place, so restarts must go through this entry point. Only absolute paths outside the recognized AppDir are trusted,
/// and the new launcher is allowed to rebuild mount-related environment, preventing the new process from depending on the old mount or a temporary unpack directory.
#[cfg(target_os = "linux")]
pub fn restart_command(
    executable: &Path,
    appimage: Option<&OsStr>,
    working_directory: &Path,
) -> std::io::Result<Option<std::process::Command>> {
    let Some((appdir, appimage)) = appdir_from_executable(executable).zip(appimage.map(Path::new))
    else {
        return Ok(None);
    };
    if !appimage.is_absolute() || appimage.starts_with(&appdir) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "AppImage 重启入口必须是旧 AppDir 之外的绝对路径",
        ));
    }

    let mut command = std::process::Command::new(appimage);
    let directory = if working_directory.starts_with(&appdir) {
        appimage.parent().unwrap_or(Path::new("/"))
    } else {
        working_directory
    };
    command.current_dir(directory);
    for (name, value) in host_environment_changes(&appdir, |name| std::env::var_os(name)) {
        match value {
            Some(restored) => command.env(name, restored),
            None => command.env_remove(name),
        };
    }
    for name in ["APPIMAGE", "APPDIR", "ARGV0", "OWD"] {
        command.env_remove(name);
    }
    Ok(Some(command))
}
