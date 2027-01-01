//! Set category and synchronization backend icons for regression: verify that visible category icons are unique, the Profile is consistent with the local host, and SVG resources are accessible.
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use gpui_kit::{
    AssetSource as _,
    assets::{AllAssets, IconName},
};
use kerminal_application::configuration_sync::SyncBackendKind;

use super::super::render_sync::sync_backend_icon;
use super::{PreferencesSection, navigation_targets, preferences_section_icon};

#[test]
fn settings_navigation_categories_have_distinct_semantic_icons_and_bundled_svg_assets() {
    let categories: Vec<_> = navigation_targets(None, true)
        .into_iter()
        .filter(|target| target.category)
        .collect();
    assert!(!categories.is_empty());

    let mut seen = BTreeSet::new();
    for target in &categories {
        assert_eq!(
            target.icon,
            preferences_section_icon(target.section),
            "navigation target icon drifted for {:?}",
            target.section
        );
        assert!(
            seen.insert(target.icon.path().to_string()),
            "duplicate settings category icon for {:?}: {}",
            target.section,
            target.icon.path()
        );
        let loaded = AllAssets
            .load(&target.icon.path())
            .expect("asset source should load bundled lucide icon");
        assert!(
            loaded.is_some_and(|bytes| !bytes.is_empty()),
            "bundled SVG missing for {:?}: {}",
            target.section,
            target.icon.path()
        );
    }

    assert_eq!(
        preferences_section_icon(PreferencesSection::Profiles),
        crate::features::connections::host_icons::local_host_icon_name()
    );
    assert_eq!(
        preferences_section_icon(PreferencesSection::Appearance),
        IconName::Palette
    );
    assert_eq!(
        preferences_section_icon(PreferencesSection::CommandSuggestions),
        IconName::Sparkles
    );
    assert_eq!(
        preferences_section_icon(PreferencesSection::Sftp),
        IconName::FolderSync
    );
    assert_eq!(
        preferences_section_icon(PreferencesSection::Mcp),
        IconName::Plug
    );
    assert_eq!(
        preferences_section_icon(PreferencesSection::ConfigurationSync),
        IconName::CloudSync
    );
}

#[test]
fn sync_backend_icons_are_distinct_and_bundled() {
    let mut seen = BTreeSet::new();
    for (kind, expected) in [
        (SyncBackendKind::WebDav, IconName::Globe),
        (SyncBackendKind::S3, IconName::HardDrive),
        (SyncBackendKind::Folder, IconName::FolderOpen),
    ] {
        let icon = sync_backend_icon(kind);
        assert_eq!(icon, expected);
        assert!(seen.insert(icon.path().to_string()));
        let loaded = AllAssets
            .load(&icon.path())
            .expect("asset source should load sync backend icon");
        assert!(loaded.is_some_and(|bytes| !bytes.is_empty()));
    }
}
