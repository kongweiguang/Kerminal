//! GPUI sets the projection of navigation and the main search directory for regression.
//!
//! @author kongweiguang

use super::{
    PreferencesSection, matches_navigation_query, matching_navigation_targets, navigation_targets,
    resolve_navigation_search_selection,
};

/// Key word searches can match Chinese and English tags as well as multi-word configurations. Empty queries will not affect the page's appearance.
/// @author kongweiguang
#[test]
fn navigation_search_matches_bilingual_and_multiword_queries() {
    let keywords = "终端 terminal font 字体 size 字号";

    assert!(matches_navigation_query(keywords, "终端"));
    assert!(matches_navigation_query(keywords, "terminal"));
    assert!(matches_navigation_query(keywords, "font size"));
    assert!(!matches_navigation_query(keywords, "vault"));
}

/// By default, the navigation order remains unchanged, but a unique profile management entry is added to the system.
/// @author kongweiguang
#[test]
fn navigation_exposes_profile_and_existing_pages_in_order() {
    let pages = navigation_targets(None, false)
        .into_iter()
        .filter(|target| target.category)
        .map(|target| target.id)
        .collect::<Vec<_>>();

    assert_eq!(
        pages,
        [
            "appearance",
            "toolbar",
            "terminal",
            "profiles",
            "keywords",
            "suggestions",
            "extensions",
            "sftp",
            "external-launch",
            "mcp",
            "sync",
            "desktop",
            "shortcuts",
            "about",
        ]
    );
}

/// The search directory follows the existing settings panel; the removed rendering options are no longer exposed, and the basic appearance and toolbar settings can still be located.
/// @author kongweiguang
#[test]
fn main_search_targets_cover_each_settings_page() {
    let targets = navigation_targets(None, false);
    let entries = targets
        .iter()
        .filter(|target| !target.category)
        .collect::<Vec<_>>();

    assert_eq!(entries.len(), 21);
    for (id, section) in [
        (
            "settings-interface-appearance-panel",
            PreferencesSection::Appearance,
        ),
        (
            "settings-interface-basics-panel",
            PreferencesSection::Appearance,
        ),
        ("settings-background-panel", PreferencesSection::Appearance),
        ("settings-toolbar-panel", PreferencesSection::Toolbar),
        (
            "settings-terminal-theme-panel",
            PreferencesSection::Terminal,
        ),
        ("settings-terminal-font-panel", PreferencesSection::Terminal),
        (
            "settings-terminal-interaction-panel",
            PreferencesSection::Terminal,
        ),
        (
            "settings-terminal-cursor-panel",
            PreferencesSection::Terminal,
        ),
        ("settings-profiles-panel", PreferencesSection::Profiles),
        (
            "settings-keyword-highlights-panel",
            PreferencesSection::KeywordHighlights,
        ),
        (
            "settings-command-suggestions-policy-panel",
            PreferencesSection::CommandSuggestions,
        ),
        (
            "settings-command-suggestions-providers-panel",
            PreferencesSection::CommandSuggestions,
        ),
        ("settings-sftp-panel", PreferencesSection::Sftp),
        ("settings-extensions-panel", PreferencesSection::Extensions),
        (
            "settings-external-launch-compatibility",
            PreferencesSection::ExternalLaunch,
        ),
        ("settings-mcp-stdio", PreferencesSection::Mcp),
        ("settings-mcp-connection-info", PreferencesSection::Mcp),
        ("settings-sync-panel", PreferencesSection::ConfigurationSync),
        ("settings-desktop-panel", PreferencesSection::Desktop),
        ("settings-keybindings-panel", PreferencesSection::Shortcuts),
        ("settings-about-panel", PreferencesSection::About),
    ] {
        let target = entries
            .iter()
            .find(|target| target.id == id)
            .unwrap_or_else(|| panic!("missing main search target {id}"));
        assert_eq!(target.section, section, "{id}");
        assert!(!target.description.is_empty(), "{id}");
    }
}

/// For specific field searches, up to eight items can be displayed. However, precise results will not be prioritized over those that result from empty queries.
/// @author kongweiguang
#[test]
fn search_filters_pages_and_caps_results_at_eight() {
    let results = matching_navigation_targets(None, false, "a");

    assert!(results.len() <= 8);
    assert!(!results.is_empty());
    assert!(results.iter().all(|target| !target.category));

    let sftp = matching_navigation_targets(None, false, "SFTP");
    assert_eq!(sftp.len(), 1);
    assert_eq!(sftp[0].id, "settings-sftp-panel");
    assert_eq!(sftp[0].section, PreferencesSection::Sftp);
}

/// Application-specific color settings and terminal-level color configurations are two separate sections where settings can be configured independently.
///
/// @author kongweiguang
#[test]
fn app_palette_search_finds_the_application_appearance() {
    for query in [
        "应用配色",
        "JetBrains",
        "Fleet",
        "VS Code",
        "vscode",
        "app color scheme",
    ] {
        let results = matching_navigation_targets(None, false, query);
        assert!(
            results.iter().any(|target| {
                target.id == "settings-interface-appearance-panel"
                    && target.section == PreferencesSection::Appearance
            }),
            "{query}"
        );
    }
}

/// Both MCP and related settings can always be searched from the settings page. The absence of a service only affects the status, and it does not result in a redirection to another workspace.
/// @author kongweiguang
#[test]
fn mcp_and_about_search_stay_inside_the_settings_pages() {
    for (query, expected_id, section) in [
        ("MCP", "settings-mcp-stdio", PreferencesSection::Mcp),
        (
            "MCP HTTP",
            "settings-mcp-connection-info",
            PreferencesSection::Mcp,
        ),
        ("about", "settings-about-panel", PreferencesSection::About),
        ("更新", "settings-about-panel", PreferencesSection::About),
    ] {
        let results = matching_navigation_targets(None, false, query);
        assert!(
            results.iter().any(|target| target.id == expected_id),
            "{query}"
        );

        let selection = resolve_navigation_search_selection(
            query,
            PreferencesSection::Appearance,
            None,
            None,
            false,
        );
        assert!(selection.has_matches, "{query}");
        assert_eq!(selection.section, section, "{query}");
        assert_eq!(
            selection.selected_target.as_deref(),
            Some(expected_id),
            "{query}"
        );
    }
}

/// If the search function is turned off, make sure that the relevant Chinese and English keywords are directly located in the “Operations and Connections” section. This will help users easily find the appropriate switches without any confusion.
///
/// @author kongweiguang
#[test]
fn terminal_close_confirmation_search_locates_interaction_panel() {
    for query in [
        "关闭",
        "确认",
        "弹框",
        "弹窗",
        "关闭确认",
        "关闭弹框",
        "关闭弹窗",
        "close",
        "confirm",
        "dialog",
    ] {
        let selection = resolve_navigation_search_selection(
            query,
            PreferencesSection::Appearance,
            None,
            None,
            false,
        );
        assert!(selection.has_matches, "{query}");
        assert_eq!(selection.section, PreferencesSection::Terminal, "{query}");
        assert_eq!(
            selection.selected_target.as_deref(),
            Some("settings-terminal-interaction-panel"),
            "{query}"
        );
        assert_eq!(selection.scroll_index, Some(1), "{query}");
    }
}

/// After the extension classification and retrieval settings are configured, both common Chinese and English keywords should be redirected to the same embedded page.
/// @author kongweiguang
#[test]
fn extension_search_locates_the_settings_page() {
    for query in [
        "扩展",
        "extensions",
        "plugins",
        "market",
        "插件",
        "市场",
        "插件 安装",
        "插件 更新",
        "启用",
        "禁用",
        "卸载",
    ] {
        let selection = resolve_navigation_search_selection(
            query,
            PreferencesSection::Appearance,
            None,
            None,
            false,
        );
        assert!(selection.has_matches, "{query}");
        assert_eq!(selection.section, PreferencesSection::Extensions, "{query}");
        assert_eq!(
            selection.selected_target.as_deref(),
            Some("settings-extensions-panel"),
            "{query}"
        );
    }
}

/// The page search returns a list of accessible cards. After the search results are cleared, the UI is responsible for handling pagination and scrolling operations.
/// @author kongweiguang
#[test]
fn field_search_projects_the_selected_page_and_scroll_target() {
    let selection = resolve_navigation_search_selection(
        "background",
        PreferencesSection::Terminal,
        None,
        None,
        false,
    );

    assert!(selection.has_matches);
    assert_eq!(selection.section, PreferencesSection::Appearance);
    assert_eq!(
        selection.selected_target.as_deref(),
        Some("settings-background-panel")
    );
    assert_eq!(selection.scroll_index, Some(1));
}

/// After clearing the search results, the page navigation that includes the “Profile” option will be restored.
/// @author kongweiguang
#[test]
fn clearing_search_restores_page_navigation_with_profiles() {
    let categories = matching_navigation_targets(None, false, "")
        .into_iter()
        .filter(|target| target.category)
        .collect::<Vec<_>>();
    assert_eq!(categories.len(), 14);
    assert_eq!(
        categories
            .iter()
            .filter(|target| target.id == "profiles")
            .count(),
        1
    );
    assert_eq!(
        categories
            .iter()
            .filter(|target| target.id == "toolbar")
            .count(),
        1
    );

    let cleared = resolve_navigation_search_selection(
        "",
        PreferencesSection::Terminal,
        Some("settings-terminal-font-panel"),
        None,
        false,
    );
    assert!(cleared.has_matches);
    assert_eq!(cleared.section, PreferencesSection::Terminal);
    assert_eq!(cleared.selected_target, None);
}

/// The toolbar configuration page can be easily found using keywords in both Chinese and English.
///
/// @author kongweiguang
#[test]
fn toolbar_search_locates_the_toolbar_settings_page() {
    for query in ["工具栏", "toolbar", "上边", "悬浮框", "隐藏"] {
        let selection = resolve_navigation_search_selection(
            query,
            PreferencesSection::Appearance,
            None,
            None,
            false,
        );
        assert!(selection.has_matches, "{query}");
        assert_eq!(selection.section, PreferencesSection::Toolbar, "{query}");
        assert_eq!(
            selection.selected_target.as_deref(),
            Some("settings-toolbar-panel"),
            "{query}"
        );
    }
}
