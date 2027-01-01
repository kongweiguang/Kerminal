//! The encoding boundaries and summaries of the text clipboard.
//!
//! @author kongweiguang

use kerminal_application::{AppError, AppResult};
use sha2::{Digest, Sha256};

use super::MAX_CLIPBOARD_BYTES;

/// Both encoding methods are limited to prevent short UTF-8 strings from exceeding the maximum message size allowed.
pub(crate) fn validate_text(text: &str) -> AppResult<()> {
    if text.contains('\0') || text.len() > MAX_CLIPBOARD_BYTES {
        return Err(AppError::invalid("RDP 剪贴板文本无效或过大"));
    }
    let wire_bytes = text
        .encode_utf16()
        .count()
        .checked_add(1)
        .and_then(|count| count.checked_mul(2));
    if wire_bytes.is_none_or(|size| size > MAX_CLIPBOARD_BYTES) {
        return Err(AppError::invalid("RDP 剪贴板文本无效或过大"));
    }
    Ok(())
}

/// The validation terminator is paired with UTF-16. It is not possible to silently replace corrupted remote bytes with other text.
pub(super) fn decode_unicode_text(bytes: &[u8]) -> AppResult<String> {
    if bytes.len() < 2 || bytes.len() > MAX_CLIPBOARD_BYTES || !bytes.len().is_multiple_of(2) {
        return Err(AppError::invalid("RDP 剪贴板 UTF-16 数据无效"));
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    if units.last() != Some(&0) || units[..units.len() - 1].contains(&0) {
        return Err(AppError::invalid("RDP 剪贴板 UTF-16 终止符无效"));
    }
    let text = String::from_utf16(&units[..units.len() - 1])
        .map_err(|_| AppError::invalid("RDP 剪贴板 UTF-16 数据无效"))?;
    validate_text(&text)?;
    Ok(text)
}

/// Only the content summary is saved, thereby avoiding the need to retain additional copies of the plaintext for long periods of time. This helps to reduce cross-end echoes.
pub(super) fn text_hash(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}
