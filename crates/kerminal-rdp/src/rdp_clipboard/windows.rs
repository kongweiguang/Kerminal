//! Native clipboard access in Windows. The ownership of the data is transferred upon successful execution of SetClipboardData.
//!
//! @author kongweiguang

use std::{io, path::PathBuf, sync::Arc};

use kerminal_core::{AppError, AppResult, connections::rdp_session::RdpClipboardContent};
use windows_sys::Win32::System::{
    DataExchange::{
        EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, RegisterClipboardFormatW,
        SetClipboardData,
    },
    Memory::GlobalSize,
};

use super::image::{MAX_IMAGE_BYTES, decode_png, dib_to_png, png_to_dib};
use kerminal_platform::dropfiles::decode_dropfiles;
use kerminal_platform::file_clipboard::{
    GlobalLockGuard, OpenClipboardGuard, OwnedGlobal, write_windows_file_clipboard,
};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;

/// Within the same clipboard lock, you can select files, images, or text items based on their priority, and then copy them from the system memory.
pub(super) fn read() -> AppResult<Option<RdpClipboardContent>> {
    let _clipboard = OpenClipboardGuard::open()?;
    if available(CF_HDROP) {
        let bytes = read_data(CF_HDROP, MAX_TEXT_BYTES)?;
        return Ok(Some(RdpClipboardContent::Files(decode_dropfiles(&bytes)?)));
    }
    let png_format = png_format()?;
    let png_error = if available(png_format) {
        match read_data(png_format, MAX_IMAGE_BYTES).and_then(|png| {
            decode_png(&png)?;
            Ok(png)
        }) {
            Ok(png) => return Ok(Some(RdpClipboardContent::ImagePng(Arc::from(png)))),
            Err(error) => Some(error),
        }
    } else {
        None
    };
    if available(CF_DIB) {
        let dib = read_data(CF_DIB, MAX_IMAGE_BYTES)?;
        return Ok(Some(RdpClipboardContent::ImagePng(Arc::from(dib_to_png(
            &dib,
        )?))));
    }
    if let Some(error) = png_error {
        return Err(error);
    }
    if available(CF_UNICODETEXT) {
        let bytes = read_data(CF_UNICODETEXT, MAX_TEXT_BYTES)?;
        if bytes.len() < 2 || !bytes.len().is_multiple_of(2) {
            return Err(AppError::invalid("系统剪贴板文本无效"));
        }
        let units = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect::<Vec<_>>();
        let end = units
            .iter()
            .position(|unit| *unit == 0)
            .ok_or_else(|| AppError::invalid("系统剪贴板文本未终止"))?;
        let text = String::from_utf16(&units[..end])
            .map_err(|_| AppError::invalid("系统剪贴板文本编码无效"))?;
        return Ok(Some(RdpClipboardContent::Text(text)));
    }
    Ok(None)
}

/// Reject the embedding of NUL characters and extremely long UTF-16 sequences. This helps prevent the recipient from having to paste truncated text.
pub(super) fn write_text(text: String) -> AppResult<()> {
    if text.contains('\0') {
        return Err(AppError::invalid("系统剪贴板文本包含 NUL"));
    }
    if text.len() > MAX_TEXT_BYTES
        || text
            .encode_utf16()
            .count()
            .checked_add(1)
            .and_then(|n| n.checked_mul(2))
            .is_none_or(|n| n > MAX_TEXT_BYTES)
    {
        return Err(AppError::invalid("系统剪贴板文本过大"));
    }
    let units = text
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let bytes = units
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    write_formats(vec![(CF_UNICODETEXT, bytes)])
}

/// By publishing both PNG and DIB formats, it becomes possible for applications that support transparency as well as traditional bitmaps to be used in the process of pasting images.
pub(super) fn write_image(png: &[u8]) -> AppResult<()> {
    let dib = png_to_dib(png)?;
    let format = png_format()?;
    write_formats(vec![(format, png.to_vec()), (CF_DIB, dib)])
}

/// Only existing absolute paths are allowed. The existing CF_HDROP system ownership transfer mechanism is also utilized.
pub(super) fn write_files(paths: Vec<PathBuf>) -> AppResult<()> {
    if paths.is_empty() {
        return Err(AppError::invalid("系统剪贴板文件列表为空"));
    }
    for path in &paths {
        if !path.is_absolute() {
            return Err(AppError::invalid("系统剪贴板路径必须为绝对路径"));
        }
        let metadata = std::fs::metadata(path).map_err(|error| {
            AppError::infrastructure_with_source("读取系统剪贴板文件失败", error)
        })?;
        if !metadata.is_file() && !metadata.is_dir() {
            return Err(AppError::invalid("系统剪贴板只支持文件或目录"));
        }
    }
    write_windows_file_clipboard(&paths)
}

/// The registered format involves system-level names; it’s necessary to check whether the registration failed.
fn png_format() -> AppResult<u32> {
    // UTF-16 "PNG\0"
    const NAME: [u16; 4] = [80, 78, 71, 0];
    // SECURITY: THE NAME is a static UTF-16 string that ends with NUL characters.
    let format = unsafe { RegisterClipboardFormatW(NAME.as_ptr()) };
    if format == 0 {
        Err(last_error("注册 PNG 剪贴板格式失败"))
    } else {
        Ok(format)
    }
}

/// First, check whether the format is valid. This helps to distinguish between cases where the format is not provided at all, and those where the format is valid but the data cannot be read.
fn available(format: u32) -> bool {
    // SECURITY: IsClipboardFormatAvailable is a Win32 format detection API that operates without any prerequisites.
    unsafe { IsClipboardFormatAvailable(format) != 0 }
}

/// Use GlobalSize to define the range of values returned by GlobalLock. Additionally, use `GlobalLockGuard` to ensure that even abnormal paths are unlocked.
fn read_data(format: u32, maximum: usize) -> AppResult<Vec<u8>> {
    // SAFETY: The caller already holds an OpenClipboardGuard. The returned handle is only borrowed within this clipboard session.
    let memory = unsafe { GetClipboardData(format) };
    if memory.is_null() {
        return Err(last_error("读取系统剪贴板失败"));
    }
    // SAFETY: The memory contains the currently active clipboard, which is a valid and non-empty handle.
    let size = unsafe { GlobalSize(memory) };
    if size == 0 || size > maximum {
        return Err(AppError::invalid("系统剪贴板数据无效或过大"));
    }
    // SAFETY: `memory` was obtained from `GetClipboardData` on the currently open clipboard and checked non-null.
    let guard = unsafe { GlobalLockGuard::lock(memory) }
        .map_err(|source| AppError::infrastructure_with_source("锁定系统剪贴板内存失败", source))?;
    // SECURITY: The memory has been locked, and GlobalSize is confirmed to be non-zero and does not exceed the maximum value allowed. The alignment requirement for u8 data is 1.
    let bytes = unsafe { std::slice::from_raw_parts(guard.as_ptr().cast::<u8>(), size).to_vec() };
    Ok(bytes)
}

/// The clipboard will be cleared only after all formats have been allocated and filled. If the operation fails, the memory that has not yet been assigned to the system will be released.
fn write_formats(formats: Vec<(u32, Vec<u8>)>) -> AppResult<()> {
    let mut prepared = Vec::with_capacity(formats.len());
    for (format, bytes) in formats {
        prepared.push((format, OwnedGlobal::from_bytes(&bytes)?));
    }
    let _clipboard = OpenClipboardGuard::open()?;
    // SAFETY: _clipboard currently holds the clipboard content that is accessible through the current thread.
    if unsafe { EmptyClipboard() } == 0 {
        return Err(last_error("清空系统剪贴板失败"));
    }
    for (format, mut memory) in prepared {
        // SAFETY: The memory is a allocated and filled with a GMEM_MOVEABLE handle; ownership is transferred to the system only after successful completion.
        if unsafe { SetClipboardData(format, memory.as_raw()) }.is_null() {
            return Err(last_error("写入系统剪贴板失败"));
        }
        memory.release_ownership();
    }
    Ok(())
}

/// Fixed error contexts are used to avoid displaying clipboard contents. System errors are retained in the error chain.
fn last_error(context: &'static str) -> AppError {
    AppError::infrastructure_with_source(context, io::Error::last_os_error())
}
