//! 不依赖结构体对齐的 CF_HDROP 路径表编解码。
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_application::{AppError, AppResult};

const HEADER_BYTES: usize = 20;
const MAX_DROP_BYTES: usize = 2 * 1024 * 1024;

/// 将绝对路径编码为 Unicode DROPFILES，文件系统存在性由调用方在阻塞线程检查。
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

/// 根据 pFiles 和 fWide 检查完整双 NUL 路径表，避免越界或静默截断。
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

/// Windows 路径保留原始 UTF-16，避免替换合法但未配对的系统路径单元。
#[cfg(windows)]
fn path_units(path: &std::path::Path) -> AppResult<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    Ok(path.as_os_str().encode_wide().collect())
}

/// 非 Windows 测试使用有效 Unicode 路径，生产系统适配器仍报告不支持。
#[cfg(not(windows))]
fn path_units(path: &std::path::Path) -> AppResult<Vec<u16>> {
    Ok(path.to_str().ok_or_else(invalid)?.encode_utf16().collect())
}

/// 原样恢复 Windows 的宽字符路径，避免有损转换。
#[cfg(windows)]
fn path_from_units(units: &[u16]) -> AppResult<PathBuf> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    Ok(PathBuf::from(OsString::from_wide(units)))
}

/// 在非 Windows 测试环境拒绝无效 Unicode。
#[cfg(not(windows))]
fn path_from_units(units: &[u16]) -> AppResult<PathBuf> {
    Ok(PathBuf::from(
        String::from_utf16(units).map_err(|_| invalid())?,
    ))
}

/// CF_HDROP ANSI 使用 Windows 当前 ANSI 代码页，而不是假定 UTF-8。
#[cfg(windows)]
fn ansi_path(bytes: &[u8]) -> AppResult<PathBuf> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    #[link(name = "kernel32")]
    // SAFETY: 函数签名与 Windows SDK kernel32!MultiByteToWideChar 的 system ABI 严格一致。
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
    // SAFETY: bytes.as_ptr() 在 len 字节内有效；输出指针为空且长度为 0 仅计算所需 UTF-16 单元数。
    let needed = unsafe { MultiByteToWideChar(0, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return Err(invalid());
    }
    let mut units = vec![0; needed as usize];
    // SAFETY: units 具有 needed 个可写 UTF-16 单元，与传入 output_len 严格匹配。
    if unsafe { MultiByteToWideChar(0, 0, bytes.as_ptr(), len, units.as_mut_ptr(), needed) }
        != needed
    {
        return Err(invalid());
    }
    Ok(PathBuf::from(OsString::from_wide(&units)))
}

/// 无系统 ANSI 代码页时只接受 UTF-8，供纯格式测试使用。
#[cfg(not(windows))]
fn ansi_path(bytes: &[u8]) -> AppResult<PathBuf> {
    Ok(PathBuf::from(
        std::str::from_utf8(bytes).map_err(|_| invalid())?,
    ))
}

/// 固定错误文案不包含用户路径。
fn invalid() -> AppError {
    AppError::invalid("系统剪贴板文件列表无效或过大")
}
