//! Convert the decoded images produced by IronRDP into reusable BGRA tiles.
//!
//! @author kongweiguang

use std::sync::Arc;

use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::geometry::{ExclusiveRectangle, InclusiveRectangle};
use ironrdp_session::image::DecodedImage;
use kerminal_application::{AppError, AppResult, connections::rdp_session::RdpDirtyTile};

/// The side length of the tiles used for sharing with the subsequent UI image caches; edge tiles are cut to the correct size.
pub const TILE_SIZE: u16 = 256;
const MAX_DIMENSION: u16 = 8192;

/// A single session holds the complete image, while dirty bits indicate tiles that need to be republished during this session.
pub struct TileFramebuffer {
    width: u16,
    height: u16,
    cols: u16,
    rows: u16,
    pixels: Vec<u8>,
    dirty: Vec<bool>,
}

impl TileFramebuffer {
    /// The startup screen also needs to be published in its entirety. Any restrictions on the screen size can affect the memory allocation required by the server.
    pub fn new(width: u16, height: u16) -> AppResult<Self> {
        let mut framebuffer = Self {
            width: 0,
            height: 0,
            cols: 0,
            rows: 0,
            pixels: Vec::new(),
            dirty: Vec::new(),
        };
        framebuffer.resize(width, height)?;
        Ok(framebuffer)
    }

    /// First, complete the new buffer allocation, then replace the old image. If the operation fails, retain the original state for the caller to handle later.
    pub fn resize(&mut self, width: u16, height: u16) -> AppResult<()> {
        if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
            return Err(AppError::invalid("RDP 帧缓冲尺寸无效"));
        }
        let len = usize::from(width) * usize::from(height) * 4;
        let cols = width.div_ceil(TILE_SIZE);
        let rows = height.div_ceil(TILE_SIZE);
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(len)
            .map_err(|_| AppError::infrastructure("RDP 帧缓冲分配失败"))?;
        pixels.resize(len, 0);
        let mut dirty = Vec::new();
        dirty
            .try_reserve_exact(usize::from(cols) * usize::from(rows))
            .map_err(|_| AppError::infrastructure("RDP 脏块分配失败"))?;
        dirty.resize(usize::from(cols) * usize::from(rows), true);
        self.width = width;
        self.height = height;
        self.cols = cols;
        self.rows = rows;
        self.pixels = pixels;
        self.dirty = dirty;
        Ok(())
    }

    /// Read the actual pixel format described in the IronRDP declaration. Do not treat the configurable DecodedImage as a fixed RGBA format.
    pub fn update_decoded(
        &mut self,
        image: &DecodedImage,
        rect: InclusiveRectangle,
    ) -> AppResult<()> {
        if image.width() != self.width || image.height() != self.height {
            return Err(AppError::invalid("RDP 解码画面尺寸不一致"));
        }
        self.update_pixels(image.data(), image.pixel_format(), rect)
    }

    /// Only the rectangular regions are copied and updated. For RGBA formats, the red and blue channels are swapped. BGRA formats are copied as is. Other formats are explicitly rejected.
    pub fn update_pixels(
        &mut self,
        source: &[u8],
        format: PixelFormat,
        rect: InclusiveRectangle,
    ) -> AppResult<()> {
        if !matches!(format, PixelFormat::RgbA32 | PixelFormat::BgrA32) {
            return Err(AppError::invalid("RDP 解码画面的像素格式不受支持"));
        }
        if source.len() != self.pixels.len() {
            return Err(AppError::invalid("RDP 解码画面的字节长度不一致"));
        }
        if rect.left > rect.right
            || rect.top > rect.bottom
            || rect.left >= self.width
            || rect.top >= self.height
        {
            return Err(AppError::invalid("RDP 画面更新区域无效"));
        }
        let right = rect.right.min(self.width - 1);
        let bottom = rect.bottom.min(self.height - 1);
        let stride = usize::from(self.width) * 4;
        let x = usize::from(rect.left) * 4;
        let bytes = (usize::from(right) - usize::from(rect.left) + 1) * 4;
        for y in rect.top..=bottom {
            let start = usize::from(y) * stride + x;
            let from = &source[start..start + bytes];
            let to = &mut self.pixels[start..start + bytes];
            if format == PixelFormat::BgrA32 {
                to.copy_from_slice(from);
            } else {
                for (src, dst) in from
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(to.as_chunks_mut::<4>().0.iter_mut())
                {
                    dst.copy_from_slice(&[src[2], src[1], src[0], src[3]]);
                }
            }
        }
        for row in rect.top / TILE_SIZE..=bottom / TILE_SIZE {
            for col in rect.left / TILE_SIZE..=right / TILE_SIZE {
                self.dirty[usize::from(row) * usize::from(self.cols) + usize::from(col)] = true;
            }
        }
        Ok(())
    }

    /// The EGFX output is in the form of a compact RGBA rectangle, rather than covering the entire screen. The source text’s line spacing is preserved, and the boundaries of the canvas are trimmed accordingly before being converted to BGRA format.
    pub fn update_rgba_region(&mut self, source: &[u8], rect: ExclusiveRectangle) -> AppResult<()> {
        if rect.left >= rect.right || rect.top >= rect.bottom {
            return Err(AppError::invalid("RDP 图形输出区域无效"));
        }
        let source_stride = usize::from(rect.right - rect.left) * 4;
        let height = usize::from(rect.bottom - rect.top);
        if source.len() != source_stride * height {
            return Err(AppError::invalid("RDP 图形输出字节长度无效"));
        }
        let right = rect.right.min(self.width);
        let bottom = rect.bottom.min(self.height);
        if rect.left >= right || rect.top >= bottom {
            return Ok(());
        }
        let destination_stride = usize::from(self.width) * 4;
        let bytes = usize::from(right - rect.left) * 4;
        for y in rect.top..bottom {
            let from_start = usize::from(y - rect.top) * source_stride;
            let to_start = usize::from(y) * destination_stride + usize::from(rect.left) * 4;
            let from = &source[from_start..from_start + bytes];
            let to = &mut self.pixels[to_start..to_start + bytes];
            for (src, dst) in from
                .as_chunks::<4>()
                .0
                .iter()
                .zip(to.as_chunks_mut::<4>().0.iter_mut())
            {
                dst.copy_from_slice(&[src[2], src[1], src[0], src[3]]);
            }
        }
        for row in rect.top / TILE_SIZE..=(bottom - 1) / TILE_SIZE {
            for col in rect.left / TILE_SIZE..=(right - 1) / TILE_SIZE {
                self.dirty[usize::from(row) * usize::from(self.cols) + usize::from(col)] = true;
            }
        }
        Ok(())
    }

    /// Cut out each individual tile along the boundary, and convert them into shared bytes. After successful extraction, clear any corrupted entries in those tiles.
    pub fn take_dirty_tiles(&mut self) -> Vec<RdpDirtyTile> {
        let mut result = Vec::new();
        let stride = usize::from(self.width) * 4;
        for row in 0..self.rows {
            for col in 0..self.cols {
                let dirty =
                    &mut self.dirty[usize::from(row) * usize::from(self.cols) + usize::from(col)];
                if !*dirty {
                    continue;
                }
                let left = col * TILE_SIZE;
                let top = row * TILE_SIZE;
                let width = TILE_SIZE.min(self.width - left);
                let height = TILE_SIZE.min(self.height - top);
                let line_bytes = usize::from(width) * 4;
                let mut tile = Vec::with_capacity(line_bytes * usize::from(height));
                for y in top..top + height {
                    let start = usize::from(y) * stride + usize::from(left) * 4;
                    tile.extend_from_slice(&self.pixels[start..start + line_bytes]);
                }
                result.push(RdpDirtyTile {
                    col,
                    row,
                    width,
                    height,
                    bgra_bytes: Arc::from(tile),
                });
                *dirty = false;
            }
        }
        result
    }
}
