//! The Windows current user uses NSIS for installation validation, and only reads registry information during this process.
//!
//! @author kongweiguang

use std::{
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    ptr,
};

use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};

/// The installer is only allowed to modify the user’s Kerminal environment if the current EXE file’s registration directory matches the NSIS registration directory.
pub(super) fn is_current_install() -> bool {
    let Some(directory) = install_directory() else {
        return false;
    };
    let Ok(executable) = std::env::current_exe() else {
        return false;
    };
    installed_binary_matches(&executable, &directory)
}

/// Read the bounded REG_SZ from the unmount item of the HKCU product, instead of guessing the installation location based on external environment variables.
fn install_directory() -> Option<PathBuf> {
    let key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Kerminal\0"
        .encode_utf16()
        .collect();
    let name: Vec<u16> = "InstallLocation\0".encode_utf16().collect();
    let mut byte_length = 0u32;
    // SAFETY: All pointers point to UTF-16 text ending with NUL characters. The first invocation only queries the amount of memory required by the target.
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
    // SAFETY: The length of the data is determined by the number of bytes returned in the first call; the second call is also subject to the same maximum limit.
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
    // Only the range of bytes actually written during the second call is decoded, thereby preventing concurrent reductions in the size of the remaining units between two queries.
    decode_install_directory(&data[..(byte_length as usize / 2)])
}

/// NSIS treats the installation directory as a REG_SZ value enclosed in quotes. It refuses to accept damaged single quotes or empty values.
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

/// By parsing the real directory through the file system, it is possible to prevent development programs with the same file names from borrowing the registration items of already installed products.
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

/// Cleaned up the `.stale/*.old` files that are currently stored in the NSIS hot replacement cache
/// directory. These files have been released, including `kerminal.exe.*.old`,
/// `kerminal-mcp.exe.*.old`, and `kerminal-plugin.exe.*.old`.
///
/// It only executes when the current executable file is indeed located in the registered
/// installation directory. It does not touch the development directory, does not follow symbolic
/// links, and silently skips files that are still occupied by active main programs, MCPs, or plugin
/// processes. The files will be reclaimed during the next startup or system restart.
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

/// Only those `.old` regular files that are not symbolic links within `<install_dir>/.stale` will
/// be deleted. This includes `kerminal.exe.*.old`, `kerminal-mcp.exe.*.old`, and
/// `kerminal-plugin.exe.*.old`. If the deletion of a single locked file fails, it does not prevent
/// the cleanup of other files. All directories will be deleted along with their contents.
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
            // Files that are still occupied by old auxiliary processes will not be deleted. They will be skipped in future cleanups.
            let _ = std::fs::remove_file(&path);
        }
    }
    let _ = std::fs::remove_dir(&stale_dir);
}

#[cfg(test)]
#[path = "../../../tests/support/updater_windows_install_unit.rs"]
mod tests;
