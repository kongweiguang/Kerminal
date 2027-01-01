//! CF_HDROP path table encoding/decoding mechanism that does not rely on structure alignment.
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_application::{AppError, AppResult};

const HEADER_BYTES: usize = 20;
const MAX_DROP_BYTES: usize = 2 * 1024 * 1024;

/// The absolute path is encoded as Unicode DROPFILEs. The existence of the file system is determined by the caller during the blocking thread check.
pub fn encode_dropfiles(paths: &[PathBuf]) -> AppResult<Vec<u8>> {
    if paths.is_empty() {
        return Err(invalid());
    }
    let mut bytes = vec![0; HEADER_BYTES];
    bytes[..4].copy_from_slice(&(HEADER_BYTES as u32).to_le_bytes());
    bytes[16..20].copy_from_slice(&1u32.to_le_bytes());
    for path in paths {
        if !path.is_absolute() {
            return Err(invalid());
        }
        let units = path_units(path)?;
        if units.is_empty() || units.contains(&0) {
            return Err(invalid());
        }
        let add = units
            .len()
            .checked_add(1)
            .and_then(|n| n.checked_mul(2))
            .ok_or_else(invalid)?;
        if bytes
            .len()
            .checked_add(add + 2)
            .is_none_or(|n| n > MAX_DROP_BYTES)
        {
            return Err(invalid());
        }
        for unit in units.into_iter().chain(std::iter::once(0)) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
    }
    bytes.extend_from_slice(&[0, 0]);
    Ok(bytes)
}

/// Check the complete double NUL path table based on pFiles and fWide, to avoid out-of-bounds access or silent truncation.
pub fn decode_dropfiles(bytes: &[u8]) -> AppResult<Vec<PathBuf>> {
    if bytes.len() < HEADER_BYTES || bytes.len() > MAX_DROP_BYTES {
        return Err(invalid());
    }
    let offset = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let wide = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) != 0;
    if offset < HEADER_BYTES || offset >= bytes.len() {
        return Err(invalid());
    }
    let mut paths = Vec::new();
    if wide {
        let data = &bytes[offset..];
        if data.len() < 4 || !data.len().is_multiple_of(2) {
            return Err(invalid());
        }
        let mut start = 0;
        let units = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect::<Vec<_>>();
        let mut terminated = false;
        for (index, unit) in units.iter().enumerate() {
            if *unit != 0 {
                continue;
            }
            if index == start {
                terminated = !paths.is_empty();
                break;
            }
            paths.push(path_from_units(&units[start..index])?);
            start = index + 1;
        }
        if !terminated {
            return Err(invalid());
        }
    } else {
        let data = &bytes[offset..];
        let mut start = 0;
        let mut terminated = false;
        for (index, byte) in data.iter().enumerate() {
            if *byte != 0 {
                continue;
            }
            if index == start {
                terminated = !paths.is_empty();
                break;
            }
            paths.push(ansi_path(&data[start..index])?);
            start = index + 1;
        }
        if !terminated {
            return Err(invalid());
        }
    }
    if paths.iter().any(|path| !path.is_absolute()) {
        return Err(invalid());
    }
    Ok(paths)
}

/// Windows paths are kept in their original UTF-16 format to avoid replacing legitimate but unpaired system path components.
#[cfg(windows)]
fn path_units(path: &std::path::Path) -> AppResult<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    Ok(path.as_os_str().encode_wide().collect())
}

/// For non-Windows environments, valid Unicode paths are used in testing scenarios. However, production system adapters still report that these paths are not supported.
#[cfg(not(windows))]
fn path_units(path: &std::path::Path) -> AppResult<Vec<u16>> {
    Ok(path.to_str().ok_or_else(invalid)?.encode_utf16().collect())
}

/// Restores the Windows wide-character paths intact, avoiding any potential damage caused by conversion processes.
#[cfg(windows)]
fn path_from_units(units: &[u16]) -> AppResult<PathBuf> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    Ok(PathBuf::from(OsString::from_wide(units)))
}

/// Unicode is not supported in non-Windows testing environments.
#[cfg(not(windows))]
fn path_from_units(units: &[u16]) -> AppResult<PathBuf> {
    Ok(PathBuf::from(
        String::from_utf16(units).map_err(|_| invalid())?,
    ))
}

/// CF_HDROP ANSI uses the current ANSI code page of Windows, rather than assuming UTF-8.
#[cfg(windows)]
fn ansi_path(bytes: &[u8]) -> AppResult<PathBuf> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    #[link(name = "kernel32")]
    // SECURITY: The function signature is strictly consistent with the system ABI used by Windows SDK kernel32!MultiByteToWideChar.
    unsafe extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            input: *const u8,
            input_len: i32,
            output: *mut u16,
            output_len: i32,
        ) -> i32;
    }
    let len = i32::try_from(bytes.len()).map_err(|_| invalid())?;
    // SECURITY: bytes.as_ptr() is effective for up to len bytes; if the output pointer is empty or has a length of 0, only the number of UTF-16 units required will be calculated.
    let needed = unsafe { MultiByteToWideChar(0, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return Err(invalid());
    }
    let mut units = vec![0; needed as usize];
    // SECURITY: The units contain the necessary number of writable UTF-16 characters, and their count must match exactly with the provided output_len value.
    if unsafe { MultiByteToWideChar(0, 0, bytes.as_ptr(), len, units.as_mut_ptr(), needed) }
        != needed
    {
        return Err(invalid());
    }
    Ok(PathBuf::from(OsString::from_wide(&units)))
}

/// When there is no system-defined ANSI code page available, only UTF-8 is supported for formatting tests.
#[cfg(not(windows))]
fn ansi_path(bytes: &[u8]) -> AppResult<PathBuf> {
    Ok(PathBuf::from(
        std::str::from_utf8(bytes).map_err(|_| invalid())?,
    ))
}

/// Fixed error messages do not include the user’s path.
fn invalid() -> AppError {
    AppError::invalid("系统剪贴板文件列表无效或过大")
}
