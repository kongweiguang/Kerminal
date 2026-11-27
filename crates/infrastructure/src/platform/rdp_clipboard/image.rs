//! RDP 剪贴板中的 PNG 与 Windows DIB 转换。
//!
//! @author kongweiguang

use std::io::Cursor;

use image::{DynamicImage, ImageFormat, ImageReader, Limits, RgbaImage};
use kerminal_application::{AppError, AppResult};

/// 限制压缩和解压后的图片，防止剪贴板数据触发无界分配。
pub const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;

/// 先限制解码器分配和像素尺寸，再解码外部 PNG。
pub fn decode_png(bytes: &[u8]) -> AppResult<RgbaImage> {
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return Err(AppError::invalid("RDP 剪贴板图片无效或过大"));
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_alloc = Some((MAX_IMAGE_BYTES as u64) * 2);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|error| AppError::infrastructure_with_source("解码 RDP 剪贴板 PNG 失败", error))?;
    checked_pixels(image.width(), image.height())?;
    Ok(image.into_rgba8())
}

/// 以有界 RGBA 图像编码 PNG，避免向系统发布空或损坏的数据。
pub fn encode_png(image: RgbaImage) -> AppResult<Vec<u8>> {
    checked_pixels(image.width(), image.height())?;
    let mut output = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(image)
        .write_to(&mut output, ImageFormat::Png)
        .map_err(|error| AppError::infrastructure_with_source("编码 RDP 剪贴板 PNG 失败", error))?;
    let bytes = output.into_inner();
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(AppError::invalid("RDP 剪贴板 PNG 过大"));
    }
    Ok(bytes)
}

/// 为 Windows 应用输出底向上 32 位 BGRA DIB，保留 PNG 的透明度。
pub fn png_to_dib(png: &[u8]) -> AppResult<Vec<u8>> {
    let image = decode_png(png)?;
    let (width, height) = image.dimensions();
    let pixel_bytes = checked_pixels(width, height)?;
    let total = 40usize.checked_add(pixel_bytes).ok_or_else(invalid_dib)?;
    if total > MAX_IMAGE_BYTES {
        return Err(invalid_dib());
    }
    let mut dib = vec![0; total];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&(width as i32).to_le_bytes());
    dib[8..12].copy_from_slice(&(height as i32).to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    dib[20..24].copy_from_slice(&(pixel_bytes as u32).to_le_bytes());
    let row_bytes = width as usize * 4;
    for row in 0..height as usize {
        let source = &image.as_raw()[row * row_bytes..(row + 1) * row_bytes];
        let target_start = 40 + (height as usize - 1 - row) * row_bytes;
        for (src, dst) in source.as_chunks::<4>().0.iter().zip(
            dib[target_start..target_start + row_bytes]
                .as_chunks_mut::<4>()
                .0
                .iter_mut(),
        ) {
            dst.copy_from_slice(&[src[2], src[1], src[0], src[3]]);
        }
    }
    Ok(dib)
}

/// 解码常见 24/32 位 BI_RGB 或 BI_BITFIELDS，并严格检查偏移和行跨度。
pub fn dib_to_png(dib: &[u8]) -> AppResult<Vec<u8>> {
    if dib.len() < 40 || dib.len() > MAX_IMAGE_BYTES {
        return Err(invalid_dib());
    }
    let header = read_u32(dib, 0)? as usize;
    let width = read_i32(dib, 4)?;
    let height = read_i32(dib, 8)?;
    let planes = read_u16(dib, 12)?;
    let depth = read_u16(dib, 14)?;
    let compression = read_u32(dib, 16)?;
    if header < 40
        || header > dib.len()
        || width <= 0
        || height == 0
        || height == i32::MIN
        || planes != 1
        || !matches!(depth, 24 | 32)
        || !matches!(compression, 0 | 3)
    {
        return Err(invalid_dib());
    }
    let w = width as u32;
    let h = height.unsigned_abs();
    checked_pixels(w, h)?;
    let (masks, offset) = if compression == 3 {
        let mask_start = 40;
        let mask_end = mask_start + 12;
        if header > 40 && header < mask_end || mask_end > dib.len() {
            return Err(invalid_dib());
        }
        let alpha = if header >= 56 { read_u32(dib, 52)? } else { 0 };
        let masks = [
            read_u32(dib, 40)?,
            read_u32(dib, 44)?,
            read_u32(dib, 48)?,
            alpha,
        ];
        validate_masks(masks, depth)?;
        (masks, if header == 40 { 52 } else { header })
    } else {
        (
            [
                0x00ff0000,
                0x0000ff00,
                0x000000ff,
                if depth == 32 { 0xff000000 } else { 0 },
            ],
            header,
        )
    };
    // 高色深 DIB 仍可带 biClrUsed 色表，像素从色表之后开始。
    let colors = read_u32(dib, 32)? as usize;
    let offset = offset
        .checked_add(colors.checked_mul(4).ok_or_else(invalid_dib)?)
        .ok_or_else(invalid_dib)?;
    let stride = (w as usize)
        .checked_mul(depth as usize)
        .ok_or_else(invalid_dib)?
        .div_ceil(32)
        .checked_mul(4)
        .ok_or_else(invalid_dib)?;
    let end = offset
        .checked_add(stride.checked_mul(h as usize).ok_or_else(invalid_dib)?)
        .ok_or_else(invalid_dib)?;
    if end > dib.len() {
        return Err(invalid_dib());
    }
    let mut image = RgbaImage::new(w, h);
    let bytes_per_pixel = usize::from(depth / 8);
    for y in 0..h as usize {
        let source_y = if height > 0 { h as usize - 1 - y } else { y };
        let row = offset + source_y * stride;
        for x in 0..w as usize {
            let pos = row + x * bytes_per_pixel;
            let raw = u32::from_le_bytes([
                dib[pos],
                dib[pos + 1],
                dib[pos + 2],
                if depth == 32 { dib[pos + 3] } else { 0 },
            ]);
            image.put_pixel(
                x as u32,
                y as u32,
                image::Rgba([
                    channel(raw, masks[0]),
                    channel(raw, masks[1]),
                    channel(raw, masks[2]),
                    if masks[3] == 0 {
                        255
                    } else {
                        channel(raw, masks[3])
                    },
                ]),
            );
        }
    }
    encode_png(image)
}

/// 统一限制像素内存，并防止算术溢出及空尺寸。
fn checked_pixels(width: u32, height: u32) -> AppResult<usize> {
    let size = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(invalid_dib)?;
    if width == 0 || height == 0 || size > MAX_IMAGE_BYTES {
        Err(invalid_dib())
    } else {
        Ok(size)
    }
}

/// 色彩掩码必须连续且互不重叠，避免把损坏的位域误当作图片。
fn validate_masks(masks: [u32; 4], depth: u16) -> AppResult<()> {
    let mut used = 0u32;
    for (index, mask) in masks.into_iter().enumerate() {
        if mask == 0 {
            if index < 3 {
                return Err(invalid_dib());
            }
            continue;
        }
        let bits = mask >> mask.trailing_zeros();
        if bits & bits.wrapping_add(1) != 0
            || used & mask != 0
            || (depth == 24 && mask & 0xff000000 != 0)
        {
            return Err(invalid_dib());
        }
        used |= mask;
    }
    Ok(())
}

/// 按位域宽度缩放到 8 位，兼容非标准通道顺序。
fn channel(raw: u32, mask: u32) -> u8 {
    let shift = mask.trailing_zeros();
    let maximum = u64::from(mask >> shift);
    (((u64::from((raw & mask) >> shift) * 255) + maximum / 2) / maximum) as u8
}

/// 使用切片边界读取字段，拒绝被截断的外部数据。
fn read_u16(bytes: &[u8], offset: usize) -> AppResult<u16> {
    let value = bytes.get(offset..offset + 2).ok_or_else(invalid_dib)?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

/// 使用小端解码而不依赖宿主结构体对齐。
fn read_u32(bytes: &[u8], offset: usize) -> AppResult<u32> {
    let value = bytes.get(offset..offset + 4).ok_or_else(invalid_dib)?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

/// 高度为负数时表示顶部优先，不能按无符号值解释。
fn read_i32(bytes: &[u8], offset: usize) -> AppResult<i32> {
    Ok(read_u32(bytes, offset)? as i32)
}

/// 统一固定错误文案，避免向诊断信息写入外部载荷。
fn invalid_dib() -> AppError {
    AppError::invalid("RDP 剪贴板 DIB 无效或过大")
}
