//! Convert author source and static resources into a validated directory independently loadable by
//! the host, with no external JS toolchain dependency throughout.
//! @author kongweiguang

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

use kerminal_plugin_protocol::{
    ManifestPolicy, Platform, PluginRuntime, parse_manifest, validate_package,
    validate_package_path,
};

use crate::{Result, platform_name, windows_crt};

const OWNER_MARKER: &[u8] = b"kerminal-plugin build v1\n";

/// Stage complete resources and the optional Rust Sidecar, and replace the old build only after
/// passing the same host validation; on failure keep the last valid result.
pub fn build(
    project: &Path,
    selected: Option<Platform>,
    policy: ManifestPolicy,
) -> Result<PathBuf> {
    let project = project.canonicalize()?;
    let metadata = project.join(".kerminal");
    if metadata.exists() && !ordinary_directory(&metadata)? {
        return Err(".kerminal 必须是普通目录".into());
    }
    fs::create_dir_all(&metadata)?;
    let metadata = metadata.canonicalize()?;
    if !metadata.starts_with(&project) {
        return Err("构建目录超出项目根目录".into());
    }
    let owner = metadata.join("build-owner");
    let output = metadata.join("build");
    let had_original = match fs::symlink_metadata(&output) {
        Ok(output_metadata) => {
            verify_owner(&owner)?;
            if !output_metadata.is_dir()
                || is_link(&output_metadata)
                || !output.canonicalize()?.starts_with(&metadata)
            {
                return Err("已有构建目录不属于本工具，拒绝覆盖".into());
            }
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    let temporary = tempfile::tempdir_in(&metadata)?;
    let staged = temporary.path().join("package");
    fs::create_dir(&staged)?;
    let declaration = fs::read(project.join("kerminal-plugin.json"))?;
    let manifest = parse_manifest(&declaration, policy)?;
    fs::write(staged.join("kerminal-plugin.json"), declaration)?;
    let resources = project.join("resources");
    match fs::symlink_metadata(&resources) {
        Ok(resource_metadata) if resource_metadata.is_dir() && !is_link(&resource_metadata) => {
            copy_resources(&resources, &staged)?;
        }
        Ok(_) => return Err("resources 必须是普通目录，不能是链接或重解析点".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    match &manifest.runtime {
        PluginRuntime::Sidecar { main, .. } | PluginRuntime::Oneshot { main, .. } => {
            let is_oneshot = manifest.runtime.is_oneshot();
            let runtime_label = if is_oneshot { "Oneshot" } else { "Sidecar" };
            let platform = selected
                .or_else(Platform::current)
                .ok_or_else(|| format!("必须指定支持的 {runtime_label} 平台"))?;
            let output_name = main
                .get(&platform)
                .ok_or_else(|| format!("{runtime_label} 未声明目标平台"))?;
            validate_package_path(output_name)?;
            if project.join("Cargo.toml").is_file() {
                let target = rust_target(platform)?;
                let target_dir = metadata.join("sidecar-target");
                let mut command = Command::new("cargo");
                command
                    .current_dir(&project)
                    .env("CARGO_TARGET_DIR", &target_dir)
                    .env("KERMINAL_PLUGIN_ID", &manifest.id)
                    .env("KERMINAL_PLUGIN_VERSION", &manifest.version)
                    .args(["build", "--release", "--target", target]);
                // Windows plugin binaries must statically link the MSVC CRT, avoiding a fresh system
                // lacking VCRUNTIME140.dll being unable to launch.
                windows_crt::apply_windows_crt_static_flags(&mut command, platform);
                let status = command.status()?;
                if !status.success() {
                    return Err(format!("{runtime_label} 构建失败").into());
                }
                let release_dir = target_dir.join(target).join("release");
                let artifact = resolve_runtime_artifact(&release_dir, platform, is_oneshot);
                let destination = staged.join(output_name);
                fs::create_dir_all(
                    destination
                        .parent()
                        .ok_or_else(|| format!("{runtime_label} 输出缺少父目录"))?,
                )?;
                fs::copy(artifact, &destination)?;
                if windows_crt::is_windows_platform(platform) {
                    windows_crt::validate_windows_binary_crt_imports(&destination)?;
                }
            }
        }
        PluginRuntime::None { .. } => {}
    }
    let package = validate_package(&staged, policy)?;
    let platform = match package.manifest.runtime {
        PluginRuntime::Sidecar { .. } | PluginRuntime::Oneshot { .. } => selected
            .or_else(Platform::current)
            .ok_or("未知原生插件目标平台")?,
        PluginRuntime::None { .. } => selected.unwrap_or(Platform::Any),
    };
    package.validate_for_platform(platform)?;
    windows_crt::validate_package_windows_binaries(&staged, &package, Some(platform))?;
    ensure_owner(&owner)?;
    let previous = temporary.path().join("previous");
    let output_now = match fs::symlink_metadata(&output) {
        Ok(output_metadata) => {
            if !had_original || !output_metadata.is_dir() || is_link(&output_metadata) {
                return Err("构建期间目标目录发生变化，拒绝覆盖".into());
            }
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    if had_original && !output_now {
        return Err("构建期间原目标目录已消失，拒绝覆盖".into());
    }
    if output_now {
        fs::rename(&output, &previous)?;
    }
    if let Err(error) = fs::rename(&staged, &output) {
        if output_now && let Err(recovery_error) = fs::rename(&previous, &output) {
            let recovery = temporary.keep();
            return Err(format!(
                "构建提交失败: {error}；恢复旧结果失败: {recovery_error}；旧结果保存在 {}",
                recovery.join("previous").display()
            )
            .into());
        }
        return Err(error.into());
    }
    Ok(output)
}

/// The marker must be a regular file written by this tool; do not follow links or treat any
/// same-named file as overwrite authorization.
fn verify_owner(owner: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(owner)?;
    if !metadata.is_file() || is_link(&metadata) || fs::read(owner)? != OWNER_MARKER {
        return Err("构建目录的所有权标记无效，拒绝覆盖".into());
    }
    Ok(())
}

/// Commit the marker before replacing the result, so even if marker creation fails on the first
/// build no unrecognizable new result is left behind.
fn ensure_owner(owner: &Path) -> Result<()> {
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(owner)
    {
        Ok(mut file) => {
            if let Err(error) = file.write_all(OWNER_MARKER).and_then(|_| file.sync_all()) {
                drop(file);
                let _ = fs::remove_file(owner);
                return Err(error.into());
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => verify_owner(owner),
        Err(error) => Err(error.into()),
    }
}

/// Recursively copy a resource tree of regular files only, avoiding pulling symlinks outside the
/// project into the plugin.
fn copy_resources(source: &Path, destination: &Path) -> Result<()> {
    if !ordinary_directory(source)? {
        return Err("resources 必须是普通目录".into());
    }
    for result in fs::read_dir(source)? {
        let entry = result?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if is_link(&metadata) {
            return Err("resources 不允许链接或重解析点".into());
        }
        let target = destination.join(entry.file_name());
        if metadata.is_dir() {
            fs::create_dir(&target)?;
            copy_resources(&path, &target)?;
        } else if metadata.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.nlink() != 1 {
                    return Err("resources 不允许硬链接".into());
                }
            }
            fs::copy(path, target)?;
        } else {
            return Err("resources 只允许普通文件和目录".into());
        }
    }
    Ok(())
}

/// Windows directory junctions also redirect resources and must be rejected along with ordinary
/// symlinks.
fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_type().is_symlink() || metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

/// Check the directory itself rather than following links, avoiding overwriting user data outside
/// the tool directory.
fn ordinary_directory(path: &Path) -> Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    Ok(metadata.is_dir() && !is_link(&metadata))
}

/// Locate the Rust artifact path: Oneshot prefers `kerminal-plugin-oneshot`, with compatibility
/// for the `kerminal-plugin-sidecar` binary name.
///
/// @author kongweiguang
fn resolve_runtime_artifact(release_dir: &Path, platform: Platform, is_oneshot: bool) -> PathBuf {
    let suffix = if matches!(platform, Platform::WindowsX86_64 | Platform::WindowsAarch64) {
        ".exe"
    } else {
        ""
    };
    let sidecar_path = release_dir.join(format!("kerminal-plugin-sidecar{suffix}"));
    if is_oneshot {
        let oneshot_path = release_dir.join(format!("kerminal-plugin-oneshot{suffix}"));
        if oneshot_path.is_file() {
            return oneshot_path;
        }
    }
    sidecar_path
}

/// The four targets of the release matrix use an explicit mapping; other platforms cannot
/// mistakenly reuse an adjacent architecture.
fn rust_target(platform: Platform) -> Result<&'static str> {
    match platform {
        Platform::WindowsX86_64 => Ok("x86_64-pc-windows-msvc"),
        Platform::LinuxX86_64 => Ok("x86_64-unknown-linux-gnu"),
        Platform::MacosX86_64 => Ok("x86_64-apple-darwin"),
        Platform::MacosAarch64 => Ok("aarch64-apple-darwin"),
        _ => Err(format!("当前构建矩阵未提供 {}", platform_name(platform)?).into()),
    }
}
