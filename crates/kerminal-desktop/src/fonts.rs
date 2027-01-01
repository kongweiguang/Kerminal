//! CJK fonts distributed and registered with the Linux desktop app.
//!
//! @author kongweiguang

use std::borrow::Cow;

use gpui::{Result, TextSystem};

const NOTO_SANS_CJK_SC_REGULAR: &[u8] =
    include_bytes!("../../../resources/fonts/NotoSansCJKsc-Regular.otf");
const NOTO_SANS_CJK_SC_FAMILY: &str = "Noto Sans CJK SC";

/// Add fonts to GPUI's single TextSystem before the first frame and confirm Cosmic Text sees the fallback families.
///
/// @author kongweiguang
pub(crate) fn register_noto_sans_cjk_sc(text_system: &TextSystem) -> Result<()> {
    text_system.add_fonts(vec![Cow::Borrowed(NOTO_SANS_CJK_SC_REGULAR)])?;

    if !text_system
        .all_font_names()
        .iter()
        .any(|family| family == NOTO_SANS_CJK_SC_FAMILY)
    {
        return Err(
            std::io::Error::other("注册字体后 GPUI TextSystem 中未发现 Noto Sans CJK SC").into(),
        );
    }

    Ok(())
}
