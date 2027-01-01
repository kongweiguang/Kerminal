//! Windows plugin binary static CRT injection and PE import table guard, avoiding a fresh system
//! lacking `VCRUNTIME140.dll`.
//! @author kongweiguang

use std::{collections::BTreeMap, fs, path::Path, process::Command};

use kerminal_plugin_protocol::{Platform, PluginRuntime, ValidatedPackage};

use crate::Result;

const CRT_STATIC_FLAG: &str = "target-feature=+crt-static";
const CRT_STATIC_ARGS: &str = "-C target-feature=+crt-static";

/// Determine whether the given platform is a Windows target requiring static MSVC CRT validation.
///
/// @author kongweiguang
pub fn is_windows_platform(platform: Platform) -> bool {
    matches!(platform, Platform::WindowsX86_64 | Platform::WindowsAarch64)
}

/// Inject `-C target-feature=+crt-static` into `cargo build` for Windows MSVC targets.
///
/// Per Cargo environment variable priority (`CARGO_ENCODED_RUSTFLAGS` > `RUSTFLAGS` >
/// `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`), add the static CRT flag while preserving existing compile
/// arguments, preventing a global `RUSTFLAGS` in the external environment from unexpectedly
/// overriding target-level configuration.
///
/// @author kongweiguang
pub fn apply_windows_crt_static_flags(command: &mut Command, platform: Platform) {
    let env_snapshot: BTreeMap<String, String> = std::env::vars().collect();
    if let Some((key, value)) = resolve_windows_crt_rustflags(platform, &env_snapshot) {
        command.env(key, value);
    }
}

/// Pure function resolving the Rustflags key-value to write into the child process environment,
/// making it easy for unit tests to cover all Cargo priority combinations.
///
/// @author kongweiguang
pub fn resolve_windows_crt_rustflags(
    platform: Platform,
    env: &BTreeMap<String, String>,
) -> Option<(String, String)> {
    let target_key = match platform {
        Platform::WindowsX86_64 => "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS",
        Platform::WindowsAarch64 => "CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUSTFLAGS",
        _ => return None,
    };
    if let Some(encoded) = env
        .get("CARGO_ENCODED_RUSTFLAGS")
        .filter(|value| !value.is_empty())
    {
        if encoded.contains(CRT_STATIC_FLAG) {
            return None;
        }
        return Some((
            "CARGO_ENCODED_RUSTFLAGS".to_owned(),
            format!("{encoded}\x1f-C\x1f{CRT_STATIC_FLAG}"),
        ));
    }
    if let Some(rustflags) = env
        .get("RUSTFLAGS")
        .filter(|value| !value.trim().is_empty())
    {
        if rustflags.contains(CRT_STATIC_FLAG) {
            return None;
        }
        return Some((
            "RUSTFLAGS".to_owned(),
            format!("{rustflags} {CRT_STATIC_ARGS}"),
        ));
    }
    if let Some(existing) = env.get(target_key).filter(|value| !value.trim().is_empty()) {
        if existing.contains(CRT_STATIC_FLAG) {
            return None;
        }
        return Some((
            target_key.to_owned(),
            format!("{existing} {CRT_STATIC_ARGS}"),
        ));
    }
    Some((target_key.to_owned(), CRT_STATIC_ARGS.to_owned()))
}

/// Validate that all on-disk Windows native binaries in the plugin directory do not dynamically link
/// the VC++ runtime.
///
/// With `platform` specified, validate only that platform entry; without a platform, scan all
/// Windows target binaries present in the directory under `runtime.main`, ensuring the commands
/// `kerminal-plugin build/check/package` cannot pass artifacts depending on `VCRUNTIME140.dll`.
///
/// @author kongweiguang
pub fn validate_package_windows_binaries(
    root: &Path,
    package: &ValidatedPackage,
    platform: Option<Platform>,
) -> Result<()> {
    let main = match &package.manifest.runtime {
        PluginRuntime::Sidecar { main, .. } | PluginRuntime::Oneshot { main, .. } => main,
        PluginRuntime::None { .. } => return Ok(()),
    };
    if let Some(target_platform) = platform {
        if !is_windows_platform(target_platform) {
            return Ok(());
        }
        if let Some(relative) = main.get(&target_platform) {
            validate_windows_binary_crt_imports(&root.join(relative))?;
        }
        return Ok(());
    }
    for (declared_platform, relative) in main {
        if is_windows_platform(*declared_platform) && package.files.contains_key(relative) {
            validate_windows_binary_crt_imports(&root.join(relative))?;
        }
    }
    Ok(())
}

/// Parse the Windows PE/PE32+ import table and reject any dynamic MSVC runtime DLL dependency.
///
/// @author kongweiguang
pub fn validate_windows_binary_crt_imports(executable: &Path) -> Result<()> {
    let bytes = fs::read(executable).map_err(|error| {
        format!(
            "读取 Windows 插件二进制 {} 失败: {error}",
            executable.display()
        )
    })?;
    let imports = parse_pe_imported_dlls(&bytes).map_err(|reason| {
        format!(
            "无效的 Windows PE 插件二进制 {}: {reason}",
            executable.display()
        )
    })?;
    let forbidden: Vec<String> = imports
        .into_iter()
        .filter(|dll| is_forbidden_dynamic_vc_crt_dll(dll))
        .collect();
    if !forbidden.is_empty() {
        return Err(format!(
            "Windows 插件二进制 {} 动态依赖了 MSVC 运行库 ({})；请启用 -C target-feature=+crt-static 静态链接 CRT，避免缺少 Visual C++ Redistributable 的新电脑无法启动",
            executable.display(),
            forbidden.join(", ")
        )
        .into());
    }
    Ok(())
}

/// Recognize dynamic Visual C++ / debug CRT DLL prefixes that fresh Windows systems lack by default.
///
/// @author kongweiguang
fn is_forbidden_dynamic_vc_crt_dll(dll_name: &str) -> bool {
    let lower = dll_name.to_ascii_lowercase();
    lower.starts_with("vcruntime")
        || lower.starts_with("msvcp")
        || lower.starts_with("concrt")
        || lower.starts_with("vccorlib")
        || lower.starts_with("vcomp")
        || lower.starts_with("ucrtbased")
}

/// Minimal standard PE/PE32+ Import Directory parser with no extra dependency, extracting only the
/// imported DLL name list.
///
/// @author kongweiguang
pub fn parse_pe_imported_dlls(data: &[u8]) -> std::result::Result<Vec<String>, &'static str> {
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

fn read_u16_le(data: &[u8], offset: usize) -> std::result::Result<u16, &'static str> {
    let slice: [u8; 2] = data
        .get(offset..offset + 2)
        .ok_or("unexpected EOF reading u16")?
        .try_into()
        .map_err(|_| "unexpected EOF reading u16")?;
    Ok(u16::from_le_bytes(slice))
}

fn read_u32_le(data: &[u8], offset: usize) -> std::result::Result<u32, &'static str> {
    let slice: [u8; 4] = data
        .get(offset..offset + 4)
        .ok_or("unexpected EOF reading u32")?
        .try_into()
        .map_err(|_| "unexpected EOF reading u32")?;
    Ok(u32::from_le_bytes(slice))
}
