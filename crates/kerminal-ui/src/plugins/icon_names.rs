//! Sole lookup entry for built-in Lucide icon names; shared by plugin manifests, tool icons and extension pages.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, sync::OnceLock};

use gpui_kit::assets::IconName;

/// Accepts both kebab-case file names and Rust variant names, compatible with both spellings in plugin manifests and protocol examples.
///
/// Matches exact names only: no case folding or fuzzy search. Plugin manifests are external input, and lenient mapping
/// would make `arrow-left` and `ArrowLeft` resolve differently across host versions. Unknown names
/// return `None`; the caller uniformly falls back to a placeholder icon instead of guessing adjacent icons.
///
/// @author kongweiguang
pub(crate) fn builtin_icon_name(name: &str) -> Option<IconName> {
    static BUILTIN: OnceLock<BTreeMap<String, IconName>> = OnceLock::new();
    let icons = BUILTIN.get_or_init(|| {
        let mut names = BTreeMap::new();
        for icon in IconName::ALL.iter().copied() {
            let path = icon.path();
            if let Some(stem) = path
                .strip_prefix("icons/")
                .and_then(|path| path.strip_suffix(".svg"))
            {
                names.insert(stem.to_owned(), icon);
            }
            names.insert(format!("{icon:?}"), icon);
        }
        names
    });
    icons.get(name).copied()
}
