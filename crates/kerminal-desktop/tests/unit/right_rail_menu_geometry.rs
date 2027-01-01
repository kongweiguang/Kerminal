//! Regressions for actual receipts at fractional DPI menu bounds.
//!
//! @author kongweiguang

use super::*;
use gpui::{point, px, size};

/// Real 150% DPI receipts include one-third logical pixel and must not wait forever because intersect rounding fails.
#[test]
fn fractional_popup_inside_viewport_is_accepted_without_allowing_visible_overflow() {
    let viewport = Bounds {
        origin: point(px(0.), px(0.)),
        size: size(px(1020.), px(720.)),
    };
    let popup = Bounds {
        origin: point(px(694.), px(357.33334)),
        size: size(px(240.), px(208.)),
    };
    assert!(bounds_inside_viewport(popup, viewport));
    let outside = Bounds {
        origin: point(px(780.5), px(357.33334)),
        ..popup
    };
    assert!(!bounds_inside_viewport(outside, viewport));
}
