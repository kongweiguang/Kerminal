//! Windows 原生剪贴板访问，内存所有权在 SetClipboardData 成功时转移。
//!
//! @author kongweiguang

use std::{io, path::PathBuf, sync::Arc};

use kerminal_application::{AppError, AppResult, connections::rdp_session::RdpClipboardContent};
use windows_sys::Win32::{
    Foundation::{GlobalFree, HGLOBAL},
    System::{
        DataExchange::{
            EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, RegisterClipboardFormatW,
            SetClipboardData,
        },
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
    },
};

use super::{
    dropfiles::decode_dropfiles,
    image::{MAX_IMAGE_BYTES, decode_png, dib_to_png, png_to_dib},
};
use crate::platform::file_clipboard::{OpenClipboardGuard, write_windows_file_clipboard};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;

/// 在同一次剪贴板锁内按文件、图片、文本优先级读取并复制系统内存。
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

/// 拒绝内嵌 NUL 和超长 UTF-16，避免接收方粘贴截断文本。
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

/// 同时发布 PNG 和 DIB，让支持透明度和传统位图的应用都能粘贴。
pub(super) fn write_image(png: &[u8]) -> AppResult<()> {
    let dib = png_to_dib(png)?;
    let format = png_format()?;
    write_formats(vec![(format, png.to_vec()), (CF_DIB, dib)])
}

/// 只允许已存在的绝对路径，并复用既有 CF_HDROP 系统所有权转移。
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

/// 已注册格式是系统级名称，必须检查注册是否失败。
fn png_format() -> AppResult<u32> {
    const NAME: [u16; 4] = [80, 78, 71, 0];
    let format = unsafe { RegisterClipboardFormatW(NAME.as_ptr()) };
    if format == 0 {
        Err(last_error("注册 PNG 剪贴板格式失败"))
    } else {
        Ok(format)
    }
}

/// 先检查格式是否存在，以区分未提供和读取失败。
fn available(format: u32) -> bool {
    unsafe { IsClipboardFormatAvailable(format) != 0 }
}

/// 使用 GlobalSize 限定 GlobalLock 返回区域，复制后立即解锁。
fn read_data(format: u32, maximum: usize) -> AppResult<Vec<u8>> {
    let memory = unsafe { GetClipboardData(format) };
    if memory.is_null() {
        return Err(last_error("读取系统剪贴板失败"));
    }
    let size = unsafe { GlobalSize(memory) };
    if size == 0 || size > maximum {
        return Err(AppError::invalid("系统剪贴板数据无效或过大"));
    }
    let ptr = unsafe { GlobalLock(memory) };
    if ptr.is_null() {
        return Err(last_error("锁定系统剪贴板内存失败"));
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec() };
    unsafe {
        GlobalUnlock(memory);
    }
    Ok(bytes)
}

/// 分配和填充全部格式后才清空剪贴板，失败时释放尚未交给系统的内存。
fn write_formats(formats: Vec<(u32, Vec<u8>)>) -> AppResult<()> {
    let mut prepared = Vec::with_capacity(formats.len());
    for (format, bytes) in formats {
        prepared.push((format, OwnedGlobal::new(&bytes)?));
    }
    let _clipboard = OpenClipboardGuard::open()?;
    if unsafe { EmptyClipboard() } == 0 {
        return Err(last_error("清空系统剪贴板失败"));
    }
    for (format, mut memory) in prepared {
        if unsafe { SetClipboardData(format, memory.0) }.is_null() {
            return Err(last_error("写入系统剪贴板失败"));
        }
        memory.0 = std::ptr::null_mut();
    }
    Ok(())
}

struct OwnedGlobal(HGLOBAL);

impl OwnedGlobal {
    /// 使用可移动全局内存，使 Windows 可在粘贴时取得所有权。
    fn new(bytes: &[u8]) -> AppResult<Self> {
        let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) };
        if memory.is_null() {
            return Err(last_error("分配系统剪贴板内存失败"));
        }
        let owned = Self(memory);
        let ptr = unsafe { GlobalLock(memory) };
        if ptr.is_null() {
            return Err(last_error("锁定系统剪贴板内存失败"));
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            GlobalUnlock(memory);
        }
        Ok(owned)
    }
}

impl Drop for OwnedGlobal {
    /// 只有未移交系统的全局内存由本地释放。
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                GlobalFree(self.0);
            }
        }
    }
}

/// 固定错误上下文避免输出剪贴板内容，系统错误保留在错误链。
fn last_error(context: &'static str) -> AppError {
    AppError::infrastructure_with_source(context, io::Error::last_os_error())
}
