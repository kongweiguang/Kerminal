//! RDP 图片内容的有界转换与像素摘要。
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_application::AppResult;
use sha2::{Digest, Sha256};

use crate::platform::rdp_clipboard::image::{decode_png, dib_to_png, png_to_dib};

/// 缓存两种协议格式及像素摘要，使 DIB 转码后的回声仍可被识别。
#[derive(Clone)]
pub struct ClipboardImage {
    pub png: Arc<[u8]>,
    pub dib: Arc<[u8]>,
    pub hash: [u8; 32],
}

impl ClipboardImage {
    /// 在阻塞线程预先验证图片，网络回调只复制已准备好的有界载荷。
    pub fn from_png(png: Arc<[u8]>) -> AppResult<Self> {
        let image = decode_png(&png)?;
        let mut digest = Sha256::new();
        digest.update(image.width().to_le_bytes());
        digest.update(image.height().to_le_bytes());
        digest.update(image.as_raw());
        let hash = digest.finalize().into();
        let dib = Arc::from(png_to_dib(&png)?);
        Ok(Self { png, dib, hash })
    }

    /// 将远端 DIB 转为 PNG 后使用相同像素摘要，避免编码差异导致循环回写。
    pub fn from_dib(dib: &[u8]) -> AppResult<Self> {
        Self::from_png(Arc::from(dib_to_png(dib)?))
    }
}
