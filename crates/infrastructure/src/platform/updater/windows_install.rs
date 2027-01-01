//! Windows 当前用户 NSIS 安装身份检查，只读取注册信息。
//!
//! @author kongweiguang

use std::{
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    ptr,
};

use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};

/// 只有当前 EXE 与 NSIS 登记目录一致时才允许安装器改写该用户的 Kerminal。
pub(super) fn is_current_install() -> bool {
    let Some(directory) = install_directory() else {
        return false;
    };
    let Ok(executable) = std::env::current_exe() else {
        return false;
    };
    installed_binary_matches(&executable, &directory)
}

/// 从 HKCU 的产品卸载项读取有界 REG_SZ，不根据外部环境变量猜测安装位置。
fn install_directory() -> Option<PathBuf> {
    let key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Kerminal\0"
        .encode_utf16()
        .collect();
    let name: Vec<u16> = "InstallLocation\0".encode_utf16().collect();
    let mut byte_length = 0u32;
    // SAFETY: 所有指针指向以 NUL 结尾的 UTF-16 文本；首次调用只查询目标所需大小。
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut byte_length,
        )
    };
    if status != 0 || byte_length == 0 || byte_length > 64 * 1024 || !byte_length.is_multiple_of(2)
    {
        return None;
    }
    let mut data = vec![0u16; (byte_length / 2) as usize];
    // SAFETY: data 的长度由第一次调用返回的字节数确定；第二次调用受同一上限约束。
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            data.as_mut_ptr().cast(),
            &mut byte_length,
        )
    };
    if status != 0
        || byte_length == 0
        || byte_length as usize > data.len() * 2
        || !byte_length.is_multiple_of(2)
    {
        return None;
    }
    // 仅解码二次调用实际写入的字节范围，防止两次查询间并发收缩读入残留单元。
    decode_install_directory(&data[..(byte_length as usize / 2)])
}

/// NSIS 将安装目录写成带引号的 REG_SZ；拒绝损坏的单侧引号和空值。
fn decode_install_directory(data: &[u16]) -> Option<PathBuf> {
    let end = data
        .iter()
        .position(|item| *item == 0)
        .unwrap_or(data.len());
    let mut value = &data[..end];
    if value.first() == Some(&u16::from(b'"')) || value.last() == Some(&u16::from(b'"')) {
        if value.len() < 2
            || value.first() != Some(&u16::from(b'"'))
            || value.last() != Some(&u16::from(b'"'))
        {
            return None;
        }
        value = &value[1..value.len() - 1];
    }
    (!value.is_empty()).then(|| PathBuf::from(OsString::from_wide(value)))
}

/// 通过文件系统解析比较真实目录，防止相同文件名的开发程序借用已安装产品的注册项。
fn installed_binary_matches(executable: &Path, registered_directory: &Path) -> bool {
    if !executable
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("kerminal.exe"))
    {
        return false;
    }
    let Some(parent) = executable.parent() else {
        return false;
    };
    let Ok(actual_directory) = std::fs::canonicalize(parent) else {
        return false;
    };
    let Ok(expected_directory) = std::fs::canonicalize(registered_directory) else {
        return false;
    };
    actual_directory == expected_directory
}

/// 清理当前正式安装目录下 NSIS 热替换暂存且已释放锁的 `.stale/*.old` 文件，包括
/// `kerminal.exe.*.old`、`kerminal-mcp.exe.*.old` 和 `kerminal-plugin.exe.*.old`。
///
/// 只在当前可执行文件确实位于已登记安装目录时执行，不触碰开发目录，不跟随符号链接，
/// 仍被活跃主程序、MCP 或插件进程占用的文件静默跳过，待下次启动或系统重启后回收。
///
/// @author kongweiguang
pub(super) fn cleanup_stale_helper_binaries() {
    let Some(directory) = install_directory() else {
        return;
    };
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    if !installed_binary_matches(&executable, &directory) {
        return;
    }
    cleanup_stale_directory(&directory);
}

/// 仅删除 `<install_dir>/.stale` 内非符号链接的 `.old` 常规文件，包括
/// `kerminal.exe.*.old`、`kerminal-mcp.exe.*.old` 和 `kerminal-plugin.exe.*.old`；
/// 单个锁定文件删除失败不阻止其他文件清理，目录清空后一并移除。
///
/// @author kongweiguang
fn cleanup_stale_directory(install_dir: &Path) {
    let stale_dir = install_dir.join(".stale");
    let Ok(stale_meta) = std::fs::symlink_metadata(&stale_dir) else {
        return;
    };
    if stale_meta.file_type().is_symlink() || !stale_meta.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&stale_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let is_old_binary = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("old"));
        if is_old_binary {
            // 仍被运行中的旧版辅助进程占用的文件会删除失败，静默跳过等下次清理。
            let _ = std::fs::remove_file(&path);
        }
    }
    let _ = std::fs::remove_dir(&stale_dir);
}

#[cfg(test)]
#[path = "../../../tests/support/updater_windows_install_unit.rs"]
mod tests;
