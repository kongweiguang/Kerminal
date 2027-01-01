//! RDP allows for bounded transformations of image content, as well as pixel summarization.
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_application::AppResult;
use sha2::{Digest, Sha256};

use crate::platform::rdp_clipboard::image::{decode_png, dib_to_png, png_to_dib};

/// Caches both protocol formats and pixel summaries, ensuring that the Echo image after transcoding as a DIB format can still be recognized.
#[derive(Clone)]
pub struct ClipboardImage {
    pub png: Arc<[u8]>,
    pub dib: Arc<[u8]>,
    pub hash: [u8; 32],
}

impl ClipboardImage {
    /// The blocking thread performs pre-validation on images. The network callback only copies the bounded payloads that have been prepared.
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

    /// Convert the remote DIB files to PNG format. Use the same pixel description for both formats, to avoid any issues caused by differences in encoding methods, which could lead to unnecessary re-writes.
    pub fn from_dib(dib: &[u8]) -> AppResult<Self> {
        Self::from_png(Arc::from(dib_to_png(dib)?))
    }
}
