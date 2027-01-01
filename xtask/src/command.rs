//! Unified subprocess execution boundary; arguments pass as arrays, avoiding shell quoting and path space ambiguity.
//!
//! @author kongweiguang

use std::{
    env,
    error::Error,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Output},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const CARGO_ABOUT_VERSION: &str = "cargo-about 0.9.2";
const THIRD_PARTY_REPORT: &str = "licenses/THIRD_PARTY_DEPENDENCIES.html";
/// create-dmg calling hdiutil on macOS runners occasionally hits volume/index busy (Resource busy),
/// retrying at most 3 times (including 2 backoff retries), with prepare cleaning leftover DMG/App before each retry.
const MACOS_PACKAGER_MAX_ATTEMPTS: usize = 3;
const MACOS_PACKAGER_RETRY_BASE_DELAY_SECS: u64 = 5;

/// The performance probe reuses the private desktop launcher; explicit candidate and output directories make raw data correspond to a verifiable build.
/// No implicit build or use of the current desktop at this entry, letting the main task queue heavy work uniformly.
pub fn run_plugin_list_probe(root: &Path, arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let [executable_flag, executable, output_flag, output] = arguments else {
        return Err(
            "usage: cargo xtask plugin-list-probe --executable <path> --output-dir <path>".into(),
        );
    };
    if executable_flag != "--executable" || output_flag != "--output-dir" {
        return Err("expected --executable and --output-dir".into());
    }
    if !cfg!(windows) {
        return Err("Windows private desktop launcher requires Windows; use --native-list-probe in isolated Xvfb on Linux".into());
    }
    let status = Command::new("pwsh")
        .current_dir(root)
        .args([
            "-NoProfile",
            "-File",
            "scripts/acceptance/native-list-probe.ps1",
            "-ExecutablePath",
            executable,
            "-OutputDirectory",
            output,
        ])
        .status()?;
    require_success("native plugin list probe", status)
}

/// An explicit --config changes cargo-packager's relative path base, so input paths in the temp config must be absolutized.
pub(super) struct TemporaryPackagerConfig {
    pub(super) path: PathBuf,
}

impl TemporaryPackagerConfig {
    /// Deletes the temp file explicitly on normal return; Drop still covers abnormal exit paths.
    fn remove(self) -> io::Result<()> {
        fs::remove_file(&self.path)
    }
}

impl Drop for TemporaryPackagerConfig {
    /// Best-effort cleanup of the config copy on packager error or process panic, without affecting the static source config.
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Derives the workspace root from the xtask crate's manifest location, avoiding dependence on the caller's current directory.
pub fn workspace_root() -> Result<PathBuf, Box<dyn Error>> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "xtask is not located under the workspace root".into())
}

/// The macOS default soft file descriptor limit is only 256, and running `cargo test --workspace` in parallel triggers EMFILE;
/// before launching cargo subcommands raise it clamped to the system hard limit up to 8192, and child processes inherit that soft limit.
///
/// @author kongweiguang
#[cfg(target_os = "macos")]
fn ensure_macos_file_descriptor_limit() {
    #[repr(C)]
    struct RLimit {
        rlim_cur: u64,
        rlim_max: u64,
    }
    const RLIMIT_NOFILE: i32 = 8;
    const TARGET_NOFILE: u64 = 8192;

    unsafe extern "C" {
        fn getrlimit(resource: i32, rlp: *mut RLimit) -> i32;
        fn setrlimit(resource: i32, rlp: *const RLimit) -> i32;
    }

    let mut limit = RLimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `getrlimit`/`setrlimit` are POSIX syscalls, and `limit` stays validly aligned during the call.
    unsafe {
        if getrlimit(RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < TARGET_NOFILE {
            let desired = TARGET_NOFILE.min(limit.rlim_max);
            if desired > limit.rlim_cur {
                limit.rlim_cur = desired;
                let _ = setrlimit(RLIMIT_NOFILE, &limit);
            }
        }
    }
}

/// Runs gates via cargo subcommands and keeps the original exit code on failure.
pub fn cargo(root: &Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
    #[cfg(target_os = "macos")]
    ensure_macos_file_descriptor_limit();
    let status = Command::new("cargo")
        .current_dir(root)
        .args(arguments)
        .status()?;
    require_success("cargo", status)
}

/// Normal launches follow the desktop's user config root; smoke is isolated by default, and parallel acceptance can still pass an absolute dev root.
/// Without an override, keep the caller's KERMINAL_CONFIG_ROOT, letting both normal launch entries follow the same rule.
///
/// @author kongweiguang
pub fn run_desktop(root: &Path, smoke: bool) -> Result<(), Box<dyn Error>> {
    let config_root = match std::env::var_os("KERMINAL_DEV_CONFIG_ROOT") {
        Some(path) => {
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                return Err("KERMINAL_DEV_CONFIG_ROOT must be an absolute isolated path".into());
            }
            Some(path)
        }
        None if smoke => Some(root.join("target").join("kerminal-native-smoke")),
        None => None,
    };

    let mut command = Command::new("cargo");
    command
        .current_dir(root)
        .args(["--locked", "run", "--package", "kerminal-desktop"]);
    if let Some(config_root) = config_root {
        fs::create_dir_all(&config_root)?;
        command.env("KERMINAL_CONFIG_ROOT", config_root);
    }
    let status = command.status()?;
    require_success("cargo run -p kerminal-desktop", status)
}

/// Runs real PTY load tests in the standalone example; arguments forward as argv, not through a shell or fake UI session.
pub fn run_session_acceptance(root: &Path, arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let mut command = Command::new("cargo");
    command
        .current_dir(root)
        .args([
            "--locked",
            "run",
            "--release",
            "-p",
            "kerminal-infrastructure",
            "--example",
            "session-acceptance",
            "--",
        ])
        .args(arguments);
    let status = command.status()?;
    require_success("cargo run --example session-acceptance", status)
}

/// Selects the platform config from a fixed target list, preventing callers from splicing arbitrary paths or packaging another platform's artifacts.
pub(super) fn packaging_config(target: &str) -> Result<&'static str, Box<dyn Error>> {
    match target {
        "x86_64-pc-windows-msvc" => Ok("Packager.windows.toml"),
        "x86_64-unknown-linux-gnu" => Ok("Packager.linux.toml"),
        "x86_64-apple-darwin" | "aarch64-apple-darwin" => Ok("Packager.macos.toml"),
        _ => Err(format!("unsupported packaging target: {target}").into()),
    }
}

/// The plugin authoring tool ships with the app but keeps the SDK's own version; rebuild on every package, rejecting stale cached artifacts.
///
/// @author kongweiguang
pub(super) fn plugin_helper_build_arguments(target: &str) -> Result<Vec<&str>, Box<dyn Error>> {
    packaging_config(target)?;
    Ok(vec![
        "--locked",
        "build",
        "--release",
        "--package",
        "kerminal-plugin-cli",
        "--bins",
        "--target",
        target,
    ])
}

/// The local stdio MCP binary ships next to the main binary; rebuild per target before packaging to prevent stale artifacts mixing in.
///
/// @author kongweiguang
pub(super) fn mcp_helper_build_arguments(target: &str) -> Result<Vec<&str>, Box<dyn Error>> {
    packaging_config(target)?;
    Ok(vec![
        "--locked",
        "build",
        "--release",
        "--package",
        "kerminal-desktop",
        "--bin",
        "kerminal-mcp",
        "--target",
        target,
    ])
}

/// Packages in the desktop crate directory with the specified platform config, isolating the workspace virtual root's package discovery.
/// First build the plugin and stdio MCP helper for current source and target (3 distributed binaries total), then assemble resources, avoiding stale files on disk.
/// The license report is still generated from the lockfile; local candidate packages neither read nor pass signing private keys.
///
/// @author kongweiguang
pub fn package(root: &Path, target: &str) -> Result<(), Box<dyn Error>> {
    let config = packaging_config(target)?;
    run_package_candidate_collector(root, target, "prepare")?;
    generate_third_party_report(root)?;
    cargo(root, &plugin_helper_build_arguments(target)?)
        .map_err(|error| format!("build plugin helpers for {target}: {error}"))?;
    cargo(root, &mcp_helper_build_arguments(target)?)
        .map_err(|error| format!("build stdio MCP helper for {target}: {error}"))?;
    let temporary_config = prepare_packager_config(root, target, config)?;
    let packager_result = run_cargo_packager(root, target, &temporary_config.path);
    temporary_config.remove()?;
    packager_result?;
    run_package_candidate_collector(root, target, "collect")
}

/// Runs cargo-packager uniformly; macOS targets back off and retry only on transient hdiutil/create-dmg resource busy,
/// other platforms or non-transient errors fail immediately, avoiding masking real packaging defects.
///
/// @author kongweiguang
fn run_cargo_packager(
    root: &Path,
    target: &str,
    temporary_config_path: &Path,
) -> Result<(), Box<dyn Error>> {
    let target_directory = root.join("crates").join("kerminal-desktop");
    let build_command = || {
        let mut command = Command::new("cargo");
        command
            .current_dir(&target_directory)
            .args(["--locked", "packager", "--config"])
            .arg(temporary_config_path)
            .args(["--release", "--target", target])
            .env_remove("CARGO_PACKAGER_SIGN_PRIVATE_KEY")
            .env_remove("CARGO_PACKAGER_SIGN_PRIVATE_KEY_PASSWORD")
            .env_remove("TAURI_SIGNING_PRIVATE_KEY")
            .env_remove("TAURI_SIGNING_PRIVATE_KEY_PASSWORD");
        command
    };

    if !is_macos_target(target) {
        let status = build_command().status()?;
        return require_success("cargo packager", status);
    }

    for attempt in 1..=MACOS_PACKAGER_MAX_ATTEMPTS {
        let output = build_command().output()?;
        io::stdout().write_all(&output.stdout)?;
        io::stderr().write_all(&output.stderr)?;
        if output.status.success() {
            return Ok(());
        }

        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if attempt < MACOS_PACKAGER_MAX_ATTEMPTS
            && is_transient_macos_dmg_failure(target, &combined)
        {
            let delay = Duration::from_secs(MACOS_PACKAGER_RETRY_BASE_DELAY_SECS * attempt as u64);
            eprintln!(
                "cargo packager hit transient macOS DMG/hdiutil busy error on attempt {attempt}/{MACOS_PACKAGER_MAX_ATTEMPTS}; cleaning output and retrying in {}s...",
                delay.as_secs()
            );
            run_package_candidate_collector(root, target, "prepare")?;
            thread::sleep(delay);
            continue;
        }

        return require_success("cargo packager", output.status);
    }

    unreachable!("MACOS_PACKAGER_MAX_ATTEMPTS must be at least 1")
}

/// Decides whether the target is a macOS delivery triple that needs a DMG.
///
/// @author kongweiguang
fn is_macos_target(target: &str) -> bool {
    matches!(target, "x86_64-apple-darwin" | "aarch64-apple-darwin")
}

/// Recognizes common transient mount and volume lock errors from create-dmg / hdiutil on macOS CI, avoiding infinite retries or swallowing real failures.
///
/// @author kongweiguang
pub(super) fn is_transient_macos_dmg_failure(target: &str, output: &str) -> bool {
    if !is_macos_target(target) {
        return false;
    }
    let lowered = output.to_ascii_lowercase();
    let from_dmg_tool = lowered.contains("hdiutil") || lowered.contains("create-dmg");
    if !from_dmg_tool {
        return false;
    }
    [
        "resource busy",
        "temporarily unavailable",
        "could not detach",
        "attach failed",
    ]
    .iter()
    .any(|pattern| lowered.contains(pattern))
}

/// Lets local xtask and manual CI use the same candidate collector, avoiding missing the updater tar or stale artifacts after packaging.
fn run_package_candidate_collector(
    root: &Path,
    target: &str,
    action: &str,
) -> Result<(), Box<dyn Error>> {
    let mut invocation = package_candidate_collector_command(root, target, action)?;
    let status = invocation.status()?;
    require_success("package candidate collector", status)
}

/// Passes repository root and target explicitly to the collector, avoiding dependence on the current directory or host platform inference.
pub(super) fn package_candidate_collector_command(
    root: &Path,
    target: &str,
    action: &str,
) -> Result<Command, Box<dyn Error>> {
    packaging_config(target)?;
    if !matches!(action, "prepare" | "collect") {
        return Err(format!("unsupported package collector action: {action}").into());
    }
    let workspace = root.canonicalize()?;
    let script = workspace.join("packaging").join("collect_candidates.py");
    if !script.is_file() {
        return Err(format!(
            "package candidate collector is missing: {}",
            script.display()
        )
        .into());
    }
    let mut command = Command::new("python");
    command
        .current_dir(&workspace)
        .arg(&script)
        .arg(action)
        .arg("--target")
        .arg(target)
        .arg("--workspace")
        .arg(workspace);
    Ok(command)
}

/// Generates a short-lived config from the platform static policy, filling absolute resource paths, exact version and the target release binary directory.
fn prepare_packager_config(
    root: &Path,
    target: &str,
    config_name: &str,
) -> Result<TemporaryPackagerConfig, Box<dyn Error>> {
    let metadata = Command::new("cargo")
        .current_dir(root)
        .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
        .output()?;
    if !metadata.status.success() {
        return Err(format!(
            "cargo metadata failed while resolving the packaging target directory: {}",
            String::from_utf8_lossy(&metadata.stderr).trim()
        )
        .into());
    }
    let metadata: serde_json::Value = serde_json::from_slice(&metadata.stdout)?;
    let target_directory = metadata
        .get("target_directory")
        .and_then(serde_json::Value::as_str)
        .ok_or("cargo metadata did not return a target directory")?;
    let release_directory = PathBuf::from(target_directory)
        .join(target)
        .join("release")
        .canonicalize()?;
    if target.ends_with("-pc-windows-msvc") {
        validate_windows_release_binaries_crt(&release_directory)?;
    }
    let workspace = root.canonicalize()?;
    prepare_packager_config_at(&workspace, target, config_name, &release_directory)
}

/// Writes the Cargo package name explicitly, avoiding cargo-packager probing the package name from the temp config file path.
/// The migration helper is added as a package resource only from this target's release directory; when missing, refuse to fall back to PATH or an old package.
///
/// @author kongweiguang
pub(super) fn prepare_packager_config_at(
    root: &Path,
    target: &str,
    config_name: &str,
    release_directory: &Path,
) -> Result<TemporaryPackagerConfig, Box<dyn Error>> {
    let root = root.canonicalize()?;
    let release_directory = release_directory.canonicalize()?;
    let config_path = root.join("packaging").join(config_name).canonicalize()?;
    let config_directory = config_path
        .parent()
        .ok_or("packager config has no parent directory")?;
    let mut config: toml::Value = toml::from_str(&fs::read_to_string(&config_path)?)?;
    let table = config
        .as_table_mut()
        .ok_or("packager config root must be a table")?;

    table.insert(
        "name".to_owned(),
        toml::Value::String("kerminal-desktop".to_owned()),
    );

    let workspace_manifest: toml::Value =
        toml::from_str(&fs::read_to_string(root.join("Cargo.toml"))?)?;
    let version = workspace_manifest
        .get("workspace")
        .and_then(|value| value.get("package"))
        .and_then(|value| value.get("version"))
        .and_then(toml::Value::as_str)
        .ok_or("workspace package version is missing")?;
    table.insert(
        "version".to_owned(),
        toml::Value::String(version.to_owned()),
    );

    let target_directory = root.join("target").canonicalize()?;
    let output_directory = target_directory.join("package-output");
    fs::create_dir_all(&output_directory)?;
    let output_directory = output_directory.canonicalize()?;
    if !output_directory.starts_with(&target_directory) {
        return Err("packager output directory must remain inside target".into());
    }
    table.insert(
        "out-dir".to_owned(),
        toml::Value::String(path_to_utf8(&output_directory)?.to_owned()),
    );
    table.insert(
        "binaries-dir".to_owned(),
        toml::Value::String(path_to_utf8(&release_directory)?.to_owned()),
    );

    absolutize_packager_input_paths(table, &root, config_directory)?;
    configure_windows_installer(
        table,
        target,
        &root.join("packaging/cargo-packager-nsis/installer.nsi"),
    )?;
    validate_packager_binary(table, target, &release_directory)?;
    validate_kerminal_deep_link(table)?;

    let serialized = toml::to_string_pretty(&config)?;
    let temporary_directory = root.join("target").canonicalize()?;
    let temporary_path = temporary_directory.join(format!(
        ".packager-config-{}-{}.toml",
        std::process::id(),
        log_run_id()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_path)?;
    let temporary_config = TemporaryPackagerConfig {
        path: temporary_path,
    };
    file.write_all(serialized.as_bytes())?;
    file.sync_all()?;
    Ok(temporary_config)
}

/// All Windows builds (including pre-release) always use this repository's override install template and main binary exit check section.
/// The install stage does not read or judge user data and carries no migration helper path; the new program self-heals migration or enters the native recovery window on first start.
///
/// @author kongweiguang
pub(super) fn configure_windows_installer(
    config: &mut toml::map::Map<String, toml::Value>,
    target: &str,
    template: &Path,
) -> Result<(), Box<dyn Error>> {
    if target != "x86_64-pc-windows-msvc" {
        return Ok(());
    }
    let section = include_str!("../../packaging/stable-preinstall.nsi");
    if section.contains("$\\n") {
        return Err("Windows preinstall section cannot contain NSIS newline escapes".into());
    }
    let nsis = config
        .get_mut("nsis")
        .and_then(toml::Value::as_table_mut)
        .ok_or("Windows packaging requires nsis configuration")?;
    if nsis.contains_key("template")
        || nsis.contains_key("preinstallSection")
        || nsis.contains_key("preinstall-section")
        || nsis.contains_key("preinstall_section")
    {
        return Err("Windows NSIS template or preinstall section is already configured".into());
    }
    if !fs::symlink_metadata(template)?.file_type().is_file() {
        return Err("Windows NSIS template must be a regular file".into());
    }
    let template = template.canonicalize()?;
    nsis.insert(
        "template".to_owned(),
        toml::Value::String(path_to_utf8(&template)?.to_owned()),
    );
    nsis.insert(
        "preinstallSection".to_owned(),
        toml::Value::String(section.to_owned()),
    );
    Ok(())
}

/// Turns the license, icons and each packaged resource's source file into absolute paths constrained to the workspace root.
fn absolutize_packager_input_paths(
    config: &mut toml::map::Map<String, toml::Value>,
    root: &Path,
    config_directory: &Path,
) -> Result<(), Box<dyn Error>> {
    let license = config
        .get("license-file")
        .and_then(toml::Value::as_str)
        .ok_or("packager license-file is missing")?;
    config.insert(
        "license-file".to_owned(),
        toml::Value::String(resolve_workspace_file(root, config_directory, license)?),
    );

    let icons = config
        .get_mut("icons")
        .and_then(toml::Value::as_array_mut)
        .ok_or("packager icons must be an array")?;
    for icon in icons {
        let path = icon
            .as_str()
            .ok_or("each packager icon must be a path string")?;
        *icon = toml::Value::String(resolve_workspace_file(root, config_directory, path)?);
    }

    let resources = config
        .get_mut("resources")
        .and_then(toml::Value::as_array_mut)
        .ok_or("packager resources must be an array")?;
    for resource in resources {
        let resource = resource
            .as_table_mut()
            .ok_or("each packager resource must be a table")?;
        let source = resource
            .get("src")
            .and_then(toml::Value::as_str)
            .ok_or("each packager resource must have a src path")?;
        let target = resource
            .get("target")
            .and_then(toml::Value::as_str)
            .ok_or("each packager resource must have a target path")?;
        validate_relative_package_path(target)?;
        resource.insert(
            "src".to_owned(),
            toml::Value::String(resolve_workspace_file(root, config_directory, source)?),
        );
    }
    Ok(())
}

/// Accepts only resources already existing inside the workspace, avoiding accidentally reading other directories after config cwd changes.
fn resolve_workspace_file(
    root: &Path,
    config_directory: &Path,
    source: &str,
) -> Result<String, Box<dyn Error>> {
    let path = PathBuf::from(source);
    let path = if path.is_absolute() {
        path
    } else {
        config_directory.join(path)
    }
    .canonicalize()?;
    if !path.starts_with(root) || !path.is_file() {
        return Err(format!("packager source path is not a workspace file: {source}").into());
    }
    Ok(path_to_utf8(&path)?.to_owned())
}

/// Checks packaged resources use relative paths inside the installer, rejecting absolute paths and escaping components.
fn validate_relative_package_path(path: &str) -> Result<(), Box<dyn Error>> {
    let path = Path::new(path);
    if path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir | std::path::Component::Prefix(_)
            )
        })
    {
        return Err("packager resource target must remain inside the package".into());
    }
    Ok(())
}

/// Pins the single desktop entry and two same-directory plugin programs, rejecting symlinks, omissions and extra executables mixing into the installer.
///
/// @author kongweiguang
fn validate_packager_binary(
    config: &toml::map::Map<String, toml::Value>,
    target: &str,
    release_directory: &Path,
) -> Result<(), Box<dyn Error>> {
    let binaries = config
        .get("binaries")
        .and_then(toml::Value::as_array)
        .ok_or("packager binaries must be an array")?;
    let main_binaries = binaries
        .iter()
        .filter(|binary| {
            binary
                .get("main")
                .and_then(toml::Value::as_bool)
                .unwrap_or(false)
        })
        .collect::<Vec<_>>();
    if main_binaries.len() != 1 {
        return Err("packager config must declare exactly one main binary".into());
    }
    let binary_name = main_binaries[0]
        .get("path")
        .and_then(toml::Value::as_str)
        .ok_or("packager main binary path is missing")?;
    let relative = Path::new(binary_name);
    if relative.is_absolute() || relative.components().count() != 1 || binary_name != "kerminal" {
        return Err("packager main binary must be the Kerminal executable".into());
    }
    let mut names = std::collections::BTreeSet::new();
    for binary in binaries {
        let name = binary
            .get("path")
            .and_then(toml::Value::as_str)
            .ok_or("packager binary path is missing")?;
        if !matches!(name, "kerminal" | "kerminal-plugin" | "kerminal-mcp") || !names.insert(name) {
            return Err(
                "packager binaries must be the unique desktop, plugin, and stdio MCP binaries"
                    .into(),
            );
        }
        let executable = if target == "x86_64-pc-windows-msvc" {
            release_directory.join(name).with_extension("exe")
        } else {
            release_directory.join(name)
        };
        if !fs::symlink_metadata(&executable).is_ok_and(|metadata| metadata.file_type().is_file()) {
            return Err(format!(
                "packager binary is missing or not a regular file at {}",
                executable.display()
            )
            .into());
        }
    }
    if names.len() != 3 {
        return Err(
            "packager config must include the plugin and stdio MCP helpers beside the desktop binary"
                .into(),
        );
    }
    Ok(())
}

/// Verifies all 3 executables in the Windows release directory do not dynamically link the VC++ runtime (e.g. VCRUNTIME140.dll),
/// preventing a fresh Windows machine without Visual C++ Redistributable from failing with 0xC0000135 on install or start.
///
/// @author kongweiguang
pub(super) fn validate_windows_release_binaries_crt(
    release_directory: &Path,
) -> Result<(), Box<dyn Error>> {
    for binary in ["kerminal.exe", "kerminal-mcp.exe", "kerminal-plugin.exe"] {
        validate_windows_binary_crt_imports(&release_directory.join(binary))?;
    }
    Ok(())
}

/// Parses the Windows PE/PE32+ import table and rejects any dynamic MSVC runtime DLL dependency.
///
/// @author kongweiguang
pub(super) fn validate_windows_binary_crt_imports(executable: &Path) -> Result<(), Box<dyn Error>> {
    let bytes = fs::read(executable)
        .map_err(|error| format!("read Windows binary {}: {error}", executable.display()))?;
    let imports = parse_pe_imported_dlls(&bytes)
        .map_err(|reason| format!("invalid PE binary {}: {reason}", executable.display()))?;
    let forbidden: Vec<String> = imports
        .into_iter()
        .filter(|dll| is_forbidden_dynamic_vc_crt_dll(dll))
        .collect();
    if !forbidden.is_empty() {
        return Err(format!(
            "Windows binary {} imports dynamic MSVC runtime DLL(s): {}; ensure -C target-feature=+crt-static is active",
            executable.display(),
            forbidden.join(", ")
        )
        .into());
    }
    Ok(())
}

/// Recognizes dynamic Visual C++ / debug CRT DLL prefixes that a fresh Windows system does not ship by default.
fn is_forbidden_dynamic_vc_crt_dll(dll_name: &str) -> bool {
    let lower = dll_name.to_ascii_lowercase();
    lower.starts_with("vcruntime")
        || lower.starts_with("msvcp")
        || lower.starts_with("concrt")
        || lower.starts_with("vccorlib")
        || lower.starts_with("vcomp")
        || lower.starts_with("ucrtbased")
}

/// Minimal standard PE/PE32+ Import Directory parser without extra dependencies, extracting only the imported DLL name list.
///
/// @author kongweiguang
fn parse_pe_imported_dlls(data: &[u8]) -> Result<Vec<String>, &'static str> {
    if data.len() < 0x40 || &data[0..2] != b"MZ" {
        return Err("missing DOS MZ header");
    }
    let pe_offset = read_u32_le(data, 0x3c)? as usize;
    if pe_offset.checked_add(24).is_none_or(|end| end > data.len())
        || &data[pe_offset..pe_offset + 4] != b"PE\0\0"
    {
        return Err("missing PE signature");
    }
    let section_count = read_u16_le(data, pe_offset + 6)? as usize;
    let optional_header_size = read_u16_le(data, pe_offset + 20)? as usize;
    let optional_offset = pe_offset + 24;
    if optional_offset
        .checked_add(optional_header_size)
        .is_none_or(|end| end > data.len())
        || optional_header_size < 2
    {
        return Err("truncated PE optional header");
    }
    let magic = read_u16_le(data, optional_offset)?;
    let data_dir_offset = match magic {
        0x10b => optional_offset + 96,  // PE32
        0x20b => optional_offset + 112, // PE32+
        _ => return Err("unsupported PE optional header magic"),
    };
    let import_dir_offset = data_dir_offset + 8;
    if import_dir_offset + 8 > optional_offset + optional_header_size {
        return Ok(Vec::new());
    }
    let import_rva = read_u32_le(data, import_dir_offset)?;
    let import_size = read_u32_le(data, import_dir_offset + 4)?;
    if import_rva == 0 || import_size == 0 {
        return Ok(Vec::new());
    }

    let sections_offset = optional_offset + optional_header_size;
    let mut sections = Vec::with_capacity(section_count);
    for index in 0..section_count {
        let header = sections_offset + index * 40;
        if header + 40 > data.len() {
            return Err("truncated PE section table");
        }
        let virtual_size = read_u32_le(data, header + 8)?;
        let virtual_address = read_u32_le(data, header + 12)?;
        let raw_size = read_u32_le(data, header + 16)?;
        let raw_pointer = read_u32_le(data, header + 20)?;
        sections.push((virtual_address, virtual_size.max(raw_size), raw_pointer));
    }

    let rva_to_offset = |rva: u32| -> Option<usize> {
        for &(va, span, raw_ptr) in &sections {
            if rva >= va && rva < va.saturating_add(span) {
                let offset = (raw_ptr as usize).checked_add((rva - va) as usize)?;
                if offset < data.len() {
                    return Some(offset);
                }
            }
        }
        None
    };

    let mut descriptor_offset =
        rva_to_offset(import_rva).ok_or("import directory RVA outside PE sections")?;
    let mut dlls = Vec::new();
    while descriptor_offset + 20 <= data.len() {
        let orig_first_thunk = read_u32_le(data, descriptor_offset)?;
        let name_rva = read_u32_le(data, descriptor_offset + 12)?;
        let first_thunk = read_u32_le(data, descriptor_offset + 16)?;
        if orig_first_thunk == 0 && name_rva == 0 && first_thunk == 0 {
            break;
        }
        let name_offset = rva_to_offset(name_rva).ok_or("import DLL name RVA outside sections")?;
        let name_end = data[name_offset..]
            .iter()
            .position(|&byte| byte == 0)
            .ok_or("unterminated import DLL name")?;
        let dll_name =
            String::from_utf8_lossy(&data[name_offset..name_offset + name_end]).into_owned();
        dlls.push(dll_name);
        descriptor_offset += 20;
    }
    Ok(dlls)
}

fn read_u16_le(data: &[u8], offset: usize) -> Result<u16, &'static str> {
    let slice: [u8; 2] = data
        .get(offset..offset + 2)
        .ok_or("unexpected EOF reading u16")?
        .try_into()
        .map_err(|_| "unexpected EOF reading u16")?;
    Ok(u16::from_le_bytes(slice))
}

fn read_u32_le(data: &[u8], offset: usize) -> Result<u32, &'static str> {
    let slice: [u8; 4] = data
        .get(offset..offset + 4)
        .ok_or("unexpected EOF reading u32")?
        .try_into()
        .map_err(|_| "unexpected EOF reading u32")?;
    Ok(u32::from_le_bytes(slice))
}

/// Candidate installers register only the app's own kerminal scheme, not claiming generic ssh or sftp URLs.
fn validate_kerminal_deep_link(
    config: &toml::map::Map<String, toml::Value>,
) -> Result<(), Box<dyn Error>> {
    let protocols = config
        .get("deep-link-protocols")
        .and_then(toml::Value::as_array)
        .ok_or("packager config must declare the kerminal URL scheme")?;
    let only_protocol = protocols.as_slice();
    let valid = matches!(only_protocol, [protocol]
        if protocol.get("schemes").and_then(toml::Value::as_array)
            .is_some_and(|schemes| schemes.len() == 1 && schemes[0].as_str() == Some("kerminal"))
            && protocol.get("role").and_then(toml::Value::as_str) == Some("viewer"));
    if !valid {
        return Err("packager config must register only the kerminal URL scheme".into());
    }
    Ok(())
}

/// Converts paths referenced by the platform config into UTF-8 command arguments; when unrepresentable, refuse packaging rather than silently changing paths.
fn path_to_utf8(path: &Path) -> Result<&str, Box<dyn Error>> {
    path.to_str()
        .ok_or_else(|| "packager path is not valid Unicode".into())
}

/// Uses only the repository-private, pinned cargo-about, avoiding a global PATH tool changing the delivered license set.
/// On failure deletes the temp report and relies on diagnostic logs to locate the cause, keeping no unverified license artifacts.
///
/// @author kongweiguang
fn generate_third_party_report(root: &Path) -> Result<(), Box<dyn Error>> {
    let executable = root
        .join("target")
        .join("tools")
        .join("cargo-about")
        .join("bin")
        .join(if cfg!(windows) {
            "cargo-about.exe"
        } else {
            "cargo-about"
        });
    if !executable.is_file() {
        return Err(format!(
            "required cargo-about 0.9.2 tool is missing at {}; package generation is blocked",
            executable.display()
        )
        .into());
    }

    let version = run_cargo_about_logged(root, &executable, "version", &["--version"])?;
    let version_text = String::from_utf8_lossy(&version.stdout);
    if !version.status.success() || !is_expected_cargo_about_version(&version_text) {
        return Err(format!(
            "cargo-about version check failed (expected {CARGO_ABOUT_VERSION}); see the cargo-about version logs under target/diagnostics"
        )
        .into());
    }

    let report_path = root.join(THIRD_PARTY_REPORT);
    let report_parent = report_path
        .parent()
        .ok_or("third-party report path has no parent directory")?;
    fs::create_dir_all(report_parent)?;
    let temporary_path = report_parent.join(format!(
        ".THIRD_PARTY_DEPENDENCIES.html.{}.{}.tmp",
        std::process::id(),
        log_run_id()
    ));
    let temporary_argument = temporary_path.to_string_lossy().into_owned();
    let arguments = [
        "generate",
        "licenses/third-party-dependencies.hbs",
        "--config",
        "about.toml",
        "--workspace",
        "--locked",
        "--fail",
        "--output-file",
        temporary_argument.as_str(),
    ];
    let generation = run_cargo_about_logged(root, &executable, "generate", &arguments)?;
    if !generation.status.success() {
        let _ = fs::remove_file(&temporary_path);
        return Err("cargo-about failed to resolve or render the locked dependency licenses; see the cargo-about generation logs under target/diagnostics".into());
    }

    let html = match fs::read_to_string(&temporary_path) {
        Ok(html) => html,
        Err(error) => {
            let _ = fs::remove_file(&temporary_path);
            return Err(format!("cargo-about did not produce a readable report: {error}").into());
        }
    };
    if let Err(error) = validate_third_party_report(&html) {
        let _ = fs::remove_file(&temporary_path);
        return Err(error);
    }
    if html.trim().is_empty() {
        let _ = fs::remove_file(&temporary_path);
        return Err("cargo-about generated an empty dependency report".into());
    }

    // Rename from the same directory so the packager only sees a complete report.
    fs::rename(&temporary_path, &report_path)?;
    Ok(())
}

/// Saves cargo-about's raw stdout/stderr so license failures can be reviewed locally without continuing packaging.
fn run_cargo_about_logged(
    root: &Path,
    executable: &Path,
    action: &str,
    arguments: &[&str],
) -> Result<Output, Box<dyn Error>> {
    let output = Command::new(executable)
        .current_dir(root)
        .args(arguments)
        .output()?;
    let diagnostics = root.join("target").join("diagnostics");
    fs::create_dir_all(&diagnostics)?;
    let run_id = log_run_id();
    fs::write(
        diagnostics.join(format!("cargo-about-{action}-{run_id}.stdout.log")),
        &output.stdout,
    )?;
    fs::write(
        diagnostics.join(format!("cargo-about-{action}-{run_id}.stderr.log")),
        &output.stderr,
    )?;
    Ok(output)
}

/// Generates collision-resistant suffixes for the temp report and raw tool logs, avoiding overwriting previous failure evidence.
fn log_run_id() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

/// Pins exact tool versions, because template and lockfile handling are part of the packaging gate.
pub(super) fn is_expected_cargo_about_version(version: &str) -> bool {
    version.trim() == CARGO_ABOUT_VERSION
}

/// Rejects incomplete or unrelated output before the report becomes an installer resource.
pub(super) fn validate_third_party_report(html: &str) -> Result<(), Box<dyn Error>> {
    for required in [
        "<!doctype html>",
        "<title>Kerminal third-party dependency licenses</title>",
        "<h2>Dependency notices and license texts</h2>",
        "<section id=",
    ] {
        if !html.contains(required) {
            return Err(format!(
                "cargo-about report is missing required section marker {required:?}"
            )
            .into());
        }
    }
    Ok(())
}

/// Turns failure exit codes into errors with the command name, preventing gate scripts from swallowing child process failures.
fn require_success(command: &str, status: ExitStatus) -> Result<(), Box<dyn Error>> {
    if status.success() {
        Ok(())
    } else {
        Err(format!("{command} exited with {status}").into())
    }
}
