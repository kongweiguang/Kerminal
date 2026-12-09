//! 统一子进程执行边界；参数以数组传递，避免 shell 引号和路径空格歧义。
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
/// macOS runner 上 create-dmg 调用 hdiutil 偶发遭遇卷/索引占用（Resource busy），
/// 最多尝试 3 次（含 2 次退避重试），每次重试前由 prepare 清理残留 DMG/App。
const MACOS_PACKAGER_MAX_ATTEMPTS: usize = 3;
const MACOS_PACKAGER_RETRY_BASE_DELAY_SECS: u64 = 5;

/// 性能探针复用私有桌面启动器；显式候选与输出目录使原始数据对应可核对的构建。
/// 不在此入口隐式构建或占用当前桌面，便于主任务统一排队重型工作。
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

/// 显式 `--config` 会改变 cargo-packager 的相对路径基准，因此临时配置中的输入路径必须绝对化。
pub(super) struct TemporaryPackagerConfig {
    pub(super) path: PathBuf,
}

impl TemporaryPackagerConfig {
    /// 正常返回时显式删除临时文件；Drop 仍负责覆盖异常退出路径。
    fn remove(self) -> io::Result<()> {
        fs::remove_file(&self.path)
    }
}

impl Drop for TemporaryPackagerConfig {
    /// 打包器异常或进程 panic 时尽力清理配置副本，不影响静态源配置。
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// 从 xtask crate 的 manifest 位置反推 workspace 根，避免依赖调用者当前目录。
pub fn workspace_root() -> Result<PathBuf, Box<dyn Error>> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "xtask is not located under the workspace root".into())
}

/// macOS 默认软文件描述符上限仅 256，并行跑 `cargo test --workspace` 会触发 EMFILE；
/// 在启动 cargo 子命令前按系统硬上限夹紧提升到 8192，子进程自动继承该软上限。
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
    // SAFETY: `getrlimit`/`setrlimit` 为 POSIX 系统调用，`limit` 在调用期间有效对齐。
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

/// 通过 cargo 子命令执行门禁，并在失败时保留原始退出码。
pub fn cargo(root: &Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
    #[cfg(target_os = "macos")]
    ensure_macos_file_descriptor_limit();
    let status = Command::new("cargo")
        .current_dir(root)
        .args(arguments)
        .status()?;
    require_success("cargo", status)
}

/// 普通启动沿用桌面的用户配置根；smoke 默认隔离，并行验收仍可显式指定绝对 dev 根。
/// 不设置覆盖时保留调用者的 KERMINAL_CONFIG_ROOT，让两种普通启动入口遵守相同规则。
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

/// 在独立示例中运行真实 PTY 压测；参数以 argv 转发，不经 shell 或 UI 假会话。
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

/// 从固定目标清单选择平台配置，防止调用者拼出任意路径或将另一平台产物误打包。
pub(super) fn packaging_config(target: &str) -> Result<&'static str, Box<dyn Error>> {
    match target {
        "x86_64-pc-windows-msvc" => Ok("Packager.windows.toml"),
        "x86_64-unknown-linux-gnu" => Ok("Packager.linux.toml"),
        "x86_64-apple-darwin" | "aarch64-apple-darwin" => Ok("Packager.macos.toml"),
        _ => Err(format!("unsupported packaging target: {target}").into()),
    }
}

/// 为所选平台构造迁移 helper 的锁定 release 构建参数。
/// package 必须先完成此构建，避免把 target 目录中残留的旧 helper 当作本次产物。
///
/// @author kongweiguang
pub(super) fn migration_helper_build_arguments(target: &str) -> Result<Vec<&str>, Box<dyn Error>> {
    packaging_config(target)?;
    Ok(vec![
        "--locked",
        "build",
        "--release",
        "--package",
        "kerminal-desktop",
        "--bin",
        "kerminal-migrate",
        "--target",
        target,
    ])
}

/// 插件作者工具随应用分发，但保持 SDK 自己的版本；每次打包重建，拒绝旧缓存产物。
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

/// 本地 stdio MCP 二进制随主程序同目录分发；打包前按目标重新构建，防止混入旧产物。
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

/// 在 desktop crate 目录用指定平台配置打包，隔离 workspace 虚拟根的包发现行为。
/// 先构建当前源码和 target 的迁移、插件及 stdio MCP helper，再组装资源，防止打包磁盘旧文件。
/// 许可证报告仍由锁文件生成；本地候选包不读取或传入签名私钥。
///
/// @author kongweiguang
pub fn package(root: &Path, target: &str) -> Result<(), Box<dyn Error>> {
    let config = packaging_config(target)?;
    run_package_candidate_collector(root, target, "prepare")?;
    generate_third_party_report(root)?;
    let helper_build_arguments = migration_helper_build_arguments(target)?;
    cargo(root, &helper_build_arguments)
        .map_err(|error| format!("build migration helper for {target}: {error}"))?;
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

/// 统一执行 cargo-packager；macOS 目标仅在命中瞬时 hdiutil/create-dmg 资源占用时退避重试，
/// 其余平台或非瞬时错误立即失败，避免掩盖真实打包缺陷。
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

/// 判断目标是否为需要创建 DMG 的 macOS 交付 triple。
///
/// @author kongweiguang
fn is_macos_target(target: &str) -> bool {
    matches!(target, "x86_64-apple-darwin" | "aarch64-apple-darwin")
}

/// 识别 macOS CI 上 create-dmg / hdiutil 常见的瞬时挂载与卷锁错误，避免无限重试或吞掉真实失败。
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

/// 让本地 xtask 与手动 CI 使用同一候选收集器，避免打包后漏掉 updater tar 或旧产物。
fn run_package_candidate_collector(
    root: &Path,
    target: &str,
    action: &str,
) -> Result<(), Box<dyn Error>> {
    let mut invocation = package_candidate_collector_command(root, target, action)?;
    let status = invocation.status()?;
    require_success("package candidate collector", status)
}

/// 为收集器显式传递仓库根和 target，避免依赖当前目录或宿主机平台推断。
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

/// 基于平台静态策略生成短命配置，补齐绝对资源路径、精确版本和目标 release 二进制目录。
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

/// 显式写入 Cargo 包名，避免 cargo-packager 从临时配置文件路径探测包名。
/// 迁移 helper 仅从本次 target 的 release 目录加入包资源，缺失时拒绝沿用 PATH 或旧包。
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
    append_migration_helper_resource(table, target, &release_directory)?;
    configure_stable_windows_preflight(
        table,
        target,
        version,
        &release_directory,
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

/// 稳定版 Windows 固定使用本仓库维护的覆盖安装模板，并在替换文件前运行随包 helper 的只读预检。
/// 路径作为 NSIS 编译期常量插入，禁止换行和引号并转义变量标记，避免被解释为脚本。
///
/// @author kongweiguang
pub(super) fn configure_stable_windows_preflight(
    config: &mut toml::map::Map<String, toml::Value>,
    target: &str,
    version: &str,
    release_directory: &Path,
    template: &Path,
) -> Result<(), Box<dyn Error>> {
    let precedence = version.split('+').next().unwrap_or(version);
    if target != "x86_64-pc-windows-msvc" || precedence.contains('-') {
        return Ok(());
    }
    let helper = release_directory.join("kerminal-migrate.exe");
    let helper = path_to_utf8(&helper)?;
    if helper.contains(['\r', '\n', '"']) {
        return Err("migration helper path cannot be embedded in NSIS".into());
    }
    let escaped_helper = helper.replace('$', "$$");
    if escaped_helper.contains("$\\n") {
        return Err("migration helper path conflicts with NSIS template escaping".into());
    }
    let section = include_str!("../../packaging/stable-preinstall.nsi")
        .replace("@MIGRATION_HELPER@", &escaped_helper);
    let nsis = config
        .get_mut("nsis")
        .and_then(toml::Value::as_table_mut)
        .ok_or("stable Windows packaging requires nsis configuration")?;
    if nsis.contains_key("template")
        || nsis.contains_key("preinstallSection")
        || nsis.contains_key("preinstall-section")
        || nsis.contains_key("preinstall_section")
    {
        return Err(
            "stable Windows NSIS template or preinstall section is already configured".into(),
        );
    }
    if !fs::symlink_metadata(template)?.file_type().is_file() {
        return Err("stable Windows NSIS template must be a regular file".into());
    }
    let template = template.canonicalize()?;
    nsis.insert(
        "template".to_owned(),
        toml::Value::String(path_to_utf8(&template)?.to_owned()),
    );
    nsis.insert("preinstallSection".to_owned(), toml::Value::String(section));
    Ok(())
}

/// 将当前 target 的 Rust 迁移可执行文件放在 wrapper 同目录，避免运行时从 PATH 选错程序。
///
/// 迁移器是独立 console binary，资源映射不改变桌面主程序身份；Windows 保留 `.exe` 后缀，
/// 其它受支持平台使用无后缀文件名。release 目录允许位于 workspace 外的 CARGO_TARGET_DIR。
///
/// @author kongweiguang
pub(super) fn append_migration_helper_resource(
    config: &mut toml::map::Map<String, toml::Value>,
    target: &str,
    release_directory: &Path,
) -> Result<(), Box<dyn Error>> {
    let (binary_name, package_path) = match target {
        "x86_64-pc-windows-msvc" => ("kerminal-migrate.exe", "migration/kerminal-migrate.exe"),
        "x86_64-unknown-linux-gnu" | "x86_64-apple-darwin" | "aarch64-apple-darwin" => {
            ("kerminal-migrate", "migration/kerminal-migrate")
        }
        _ => return Err(format!("unsupported migration helper target: {target}").into()),
    };

    let resources = config
        .get_mut("resources")
        .and_then(toml::Value::as_array_mut)
        .ok_or("packager resources must be an array")?;
    if resources
        .iter()
        .any(|resource| resource.get("target").and_then(toml::Value::as_str) == Some(package_path))
    {
        return Err(
            format!("migration helper resource target already exists: {package_path}").into(),
        );
    }
    validate_relative_package_path(package_path)?;

    let source = release_directory.join(binary_name);
    let metadata = fs::symlink_metadata(&source).map_err(|error| {
        format!(
            "migration helper is missing from this target release directory: {} ({error})",
            source.display()
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(format!(
            "migration helper must be a regular file: {}",
            source.display()
        )
        .into());
    }

    let mut resource = toml::map::Map::new();
    resource.insert(
        "src".to_owned(),
        toml::Value::String(path_to_utf8(&source)?.to_owned()),
    );
    resource.insert(
        "target".to_owned(),
        toml::Value::String(package_path.to_owned()),
    );
    resources.push(toml::Value::Table(resource));
    Ok(())
}

/// 将许可证、图标和每个打包资源的源文件转成受 workspace 根约束的绝对路径。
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

/// 只接受 workspace 内已存在的资源，避免 config cwd 改变后意外读取其它目录。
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

/// 检查打包资源在安装包内使用相对路径，拒绝绝对路径和越界组件。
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

/// 固定唯一桌面入口与两个同目录插件程序，拒绝符号链接、遗漏和额外执行文件混入安装包。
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

/// 校验 Windows 发行目录中的全部 4 个可执行文件均未动态链接 VC++ 运行库（如 VCRUNTIME140.dll），
/// 防止未预装 Visual C++ Redistributable 的全新 Windows 电脑在安装或启动时直接报 0xC0000135。
///
/// @author kongweiguang
fn validate_windows_release_binaries_crt(release_directory: &Path) -> Result<(), Box<dyn Error>> {
    for binary in [
        "kerminal.exe",
        "kerminal-mcp.exe",
        "kerminal-plugin.exe",
        "kerminal-migrate.exe",
    ] {
        validate_windows_binary_crt_imports(&release_directory.join(binary))?;
    }
    Ok(())
}

/// 解析 Windows PE/PE32+ 导入表并拒绝任何动态 MSVC 运行库 DLL 依赖。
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

/// 识别全新 Windows 系统默认不自带的动态 Visual C++ / 调试 CRT DLL 前缀。
fn is_forbidden_dynamic_vc_crt_dll(dll_name: &str) -> bool {
    let lower = dll_name.to_ascii_lowercase();
    lower.starts_with("vcruntime")
        || lower.starts_with("msvcp")
        || lower.starts_with("concrt")
        || lower.starts_with("vccorlib")
        || lower.starts_with("vcomp")
        || lower.starts_with("ucrtbased")
}

/// 最小化标准 PE/PE32+ Import Directory 解析器，不引入额外依赖，只提取导入 DLL 名称列表。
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

/// 候选安装包只注册应用自有 kerminal scheme，不抢占通用 ssh 或 sftp URL。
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

/// 把平台配置引用的路径转成 UTF-8 命令参数；不可表示时拒绝打包而非悄悄改路径。
fn path_to_utf8(path: &Path) -> Result<&str, Box<dyn Error>> {
    path.to_str()
        .ok_or_else(|| "packager path is not valid Unicode".into())
}

/// 仅使用仓库私有且固定版本的 cargo-about，避免全局 PATH 工具改变交付许可证集合。
/// 失败时删除临时报告并依赖诊断日志定位原因，不保留未验证的许可证产物。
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

/// 保存 cargo-about 的原始 stdout/stderr，确保许可证失败能在本机复查且不继续打包。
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

/// 给临时报告和原始工具日志生成不易冲突的后缀，避免覆盖前次失败证据。
fn log_run_id() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

/// 固定工具精确版本，因为模板和锁文件处理方式属于打包门禁的一部分。
pub(super) fn is_expected_cargo_about_version(version: &str) -> bool {
    version.trim() == CARGO_ABOUT_VERSION
}

/// 在报告成为安装包资源前拒绝不完整或无关的输出。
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

/// 将失败退出码变成带命令名的错误，防止门禁脚本吞掉子进程失败。
fn require_success(command: &str, status: ExitStatus) -> Result<(), Box<dyn Error>> {
    if status.success() {
        Ok(())
    } else {
        Err(format!("{command} exited with {status}").into())
    }
}
