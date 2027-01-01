//! The native editor is responsible for finding glyph decorations during regression.
//!
//! @author kongweiguang

use gpui_kit::WindowAppearance;

use super::{SearchDecorationStyles, search_decorations};
use crate::theme::ThemeTokens;

/// CJK still uses the UTF-8 half-open byte range for character encoding. The active items also have a different theme color compared to other matching applications.
#[test]
fn decorations_keep_utf8_ranges_and_distinguish_active_match() {
    let content = "终端终端";
    let ranges = vec![0..6, 6..content.len()];
    let styles =
        SearchDecorationStyles::from_theme(ThemeTokens::for_appearance(WindowAppearance::Dark));
    let decorations = search_decorations(&ranges, Some(&ranges[1]), styles);

    assert_eq!(content.len(), 12);
    assert_eq!(decorations.len(), 2);
    assert_eq!(decorations[0].range, ranges[0]);
    assert_eq!(decorations[1].range, ranges[1]);
    assert_ne!(decorations[0].style, decorations[1].style);
    assert!(decorations[0].style.background_color.is_some());
    assert!(decorations[1].style.background_color.is_some());
}

/// For both ordinary and dynamic elements, the use of ThemeTokens’ system of light/dark pairing is maintained. This approach avoids the problem caused by using a single fixed theme color, which can lead to unreadable text.
#[test]
fn paired_themes_keep_search_styles_distinct_and_theme_aware() {
    let light =
        SearchDecorationStyles::from_theme(ThemeTokens::for_appearance(WindowAppearance::Light));
    let dark =
        SearchDecorationStyles::from_theme(ThemeTokens::for_appearance(WindowAppearance::Dark));

    assert_ne!(light.normal.background_color, light.active.background_color);
    assert_ne!(dark.normal.background_color, dark.active.background_color);
    assert_ne!(light.normal.background_color, dark.normal.background_color);
    assert_ne!(light.active.background_color, dark.active.background_color);
}
