//! The size boundaries of the popover when the host popover is scaled down to a small window.
//!
//! @author kongweiguang

use super::*;

/// The Chinese label axis can accommodate at least 8 full-width characters. This ensures that the “Default Directory (optional)” field doesn’t need to be split across multiple lines when displayed in a fixed column format.
/// @author kongweiguang
#[test]
fn field_label_lane_fits_longest_localized_label() {
    let text_sm_px = 14.0;
    let full_width_glyphs = 8.0;

    assert!(FORM_FIELD_LABEL_WIDTH_REM * 16.0 >= text_sm_px * full_width_glyphs);
}

/// The normal window retains its designed dimensions. When the window is resized, it will still maintain its margin, and the text size will not become negative.
/// @author kongweiguang
#[test]
fn modal_is_clamped_to_viewport_at_multiple_scales() {
    for scale in [1.0, 1.25, 1.5, 2.0] {
        let base = px(16.0 * scale);
        for viewport in [
            size(px(1920.0), px(1080.0)),
            size(px(640.0), px(480.0)),
            size(px(16.0), px(16.0)),
        ] {
            let actual = host_editor_dimensions(viewport, base);
            assert!(actual.width >= px(0.0) && actual.height >= px(0.0));
            assert!(actual.width <= (viewport.width - base * 2.0).max(px(0.0)));
            assert!(actual.height <= (viewport.height - base * 2.0).max(px(0.0)));
            assert!(actual.width <= base * EDITOR_WIDTH_REM);
            assert!(actual.height <= base * EDITOR_HEIGHT_REM);
        }
    }
}
