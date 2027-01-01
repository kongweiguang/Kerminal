//! The read-back within the session of the old shallow themes is not affected by any changes in the appearance or background read-back.
//!
//! @author kongweiguang

use super::*;

/// Information from the same source remains consistent across different systems, with both visible and hidden data being preserved. Any changes made to old fields by external parties will be reflected in the new selections.
///
/// @author kongweiguang
#[test]
fn legacy_resolution_is_stable_until_source_changes() {
    let mut cache = LegacyTerminalThemeCache::default();
    let source = LegacyThemeSource {
        light: TerminalColorScheme::Github,
        dark: TerminalColorScheme::TokyoNight,
    };
    assert_eq!(cache.resolve(source, false), TerminalColorScheme::Github);
    assert_eq!(cache.resolve(source, true), TerminalColorScheme::Github);

    let externally_edited = LegacyThemeSource {
        dark: TerminalColorScheme::Solarized,
        ..source
    };
    assert_eq!(
        cache.resolve(externally_edited, true),
        TerminalColorScheme::Solarized
    );
    assert_eq!(
        cache.resolve(externally_edited, false),
        TerminalColorScheme::Solarized
    );
}
