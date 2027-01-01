use super::*;
use crate::features::files::{
    DirectoryPathError, create_directory_destination, file_list_row_height,
};
use crate::features::files::{
    FileSort, FileSortColumn, bookmark_response_is_current, bookmark_target,
    permissions::{PermissionEditor, supports_posix_mode_endpoint},
    transfer_queue::TransferQueueUi,
    view_mode::{FileEntryFilter, FilesViewMode},
};
use gpui_kit::WindowAppearance;
use kerminal_application::preferences::{AppColorScheme, InterfaceDensity, ThemeMode};
use kerminal_domain::{
    files::{
        BookmarkTarget, ConflictPolicy, ContainerRuntime, FileBookmark, FileEntryKind, RemotePath,
    },
    identity::HostId,
};
use std::path::PathBuf;

/// The file browser always displays paths and operations on two separate lines. In SSH, everything is organized in a compact format, right in the remote section.
///
/// @author kongweiguang
#[test]
fn browser_toolbar_projects_two_rows_and_compact_ssh_follow() {
    let remote = FileEndpoint::remote(HostId::new(), "/srv/app").unwrap();
    let local = FileEndpoint::Local {
        path: PathBuf::from("C:\\work"),
    };
    let compact_remote = FileBrowserToolbarProjection::for_endpoint(true, &remote);
    let wide_remote = FileBrowserToolbarProjection::for_endpoint(false, &remote);
    let compact_local = FileBrowserToolbarProjection::for_endpoint(true, &local);

    for projection in [compact_remote, wide_remote, compact_local] {
        assert_eq!(
            projection.rows,
            [FileBrowserToolbarRow::Path, FileBrowserToolbarRow::Actions]
        );
    }
    assert!(compact_remote.show_terminal_follow);
    assert!(!wide_remote.show_terminal_follow);
    assert!(!compact_local.show_terminal_follow);
}

/// For regular file rows, the content of the row is displayed at the top. When a row is hovered over, a small overlay is shown. The selected row still retains its highlighted state when hovered over.
///
/// @author kongweiguang
#[test]
fn file_entry_surfaces_keep_selection_above_hover() {
    let theme = ThemeTokens::for_scheme(
        WindowAppearance::Dark,
        ThemeMode::Dark,
        AppColorScheme::ALL[0],
    );
    let selected_surface = file_entry_surface(theme, true, false);

    assert_eq!(
        file_entry_surface(theme, false, false),
        theme.panel.opacity(0.)
    );
    assert_eq!(
        file_entry_surface(theme, false, true),
        theme.surface_hover()
    );
    assert_eq!(selected_surface, theme.surface_selected());
    assert_eq!(file_entry_surface(theme, true, true), selected_surface);
}

/// The toolbar displays the total number of items in the list mode, as well as the total number of
/// items in the directory. The tree view only shows the nodes that are currently expanded. Hovering
/// over certain items provides additional information about the total number of items and the
/// number of items that have been selected. Filtering mechanisms prevent the system from mistakenly
/// treating subsets as a whole category.
///
/// @author kongweiguang
#[test]
fn file_toolbar_counts_keep_total_and_tree_scope() {
    assert_eq!(
        file_toolbar_count_label(FilesViewMode::List, 12, 31, false),
        crate::locale::text("12 / 31 项", "12 / 31 items")
    );
    assert_eq!(
        file_toolbar_count_label(FilesViewMode::List, 31, 31, false),
        crate::locale::text("31 项", "31 items")
    );
    assert_eq!(
        file_toolbar_count_label(FilesViewMode::List, 5, 31, false),
        crate::locale::text("5 / 31 项", "5 / 31 items")
    );
    assert_eq!(
        file_toolbar_count_label(FilesViewMode::Tree, 8, 31, false),
        crate::locale::text("8 项", "8 items")
    );
    assert_eq!(
        file_toolbar_selection_label(5, false),
        crate::locale::text("已选 5", "Selected 5")
    );
    assert_eq!(
        file_toolbar_count_label(FilesViewMode::List, 21, 21, true),
        crate::locale::text("21项", "21 items")
    );
    assert_eq!(
        file_toolbar_count_label(FilesViewMode::List, 5, 31, true),
        crate::locale::text("5/31项", "5 / 31 items")
    );
    assert_eq!(
        file_toolbar_selection_label(5, true),
        crate::locale::text("已选5", "Selected 5")
    );

    let unfiltered_tooltip =
        file_toolbar_count_tooltip(FilesViewMode::List, FileEntryFilter::All, 31, 31, 0);
    assert_eq!(
        unfiltered_tooltip.to_string(),
        format!(
            "{}{}",
            crate::locale::text("当前显示项数：", "Visible items: "),
            31
        )
    );

    let list_tooltip =
        file_toolbar_count_tooltip(FilesViewMode::List, FileEntryFilter::Files, 5, 31, 2);
    let expected_list_tooltip = format!(
        "{}{}{}{}{}",
        crate::locale::text("显示文件数：", "Visible files: "),
        5,
        crate::locale::text(" · 目录项目：31", " · Directory items: 31"),
        crate::locale::text(" · 已选项数：", " · Selected items: "),
        2
    );
    assert_eq!(list_tooltip.to_string(), expected_list_tooltip);

    let tree_tooltip =
        file_toolbar_count_tooltip(FilesViewMode::Tree, FileEntryFilter::All, 8, 31, 0);
    assert_eq!(
        tree_tooltip.to_string(),
        format!(
            "{}{}",
            crate::locale::text("展开项数：", "Expanded items: "),
            8
        )
    );
}

/// Table columns will switch according to the actual width; the action bars remain fixed as a group of buttons, and no more switching between groups based on width.
///
/// @author kongweiguang
#[test]
fn browser_columns_respect_width_boundary() {
    assert!(!FileBrowserLayout::for_width(px(319.)).columns.modified);
    assert!(FileBrowserLayout::for_width(px(320.)).columns.modified);
    assert!(!FileBrowserLayout::for_width(px(399.)).columns.size);
    assert!(FileBrowserLayout::for_width(px(400.)).columns.size);
    assert!(!FileBrowserLayout::for_width(px(539.)).columns.permissions);
    assert!(FileBrowserLayout::for_width(px(540.)).columns.permissions);
}

/// The results of the current request, including success, failure, empty list, and already loaded items, must correspond to mutually exclusive menu options.
///
/// @author kongweiguang
#[test]
fn bookmark_menu_projects_loading_error_empty_and_items() {
    let bookmark = FileBookmark {
        created_at_unix_ms: 0,
        target: BookmarkTarget::Remote {
            host_id: HostId::new(),
        },
        path: "/srv/app".to_owned(),
        label: None,
    };
    let bookmarks = vec![bookmark];

    assert_eq!(
        bookmark_menu_state(true, Some("stale error"), bookmarks.as_slice()),
        BookmarkMenuState::Loading
    );
    assert_eq!(
        bookmark_menu_state(false, Some("read failed"), &[]),
        BookmarkMenuState::Error("read failed")
    );
    assert_eq!(
        bookmark_menu_state(false, None, &[]),
        BookmarkMenuState::Empty
    );
    assert_eq!(
        bookmark_menu_state(false, None, bookmarks.as_slice()),
        BookmarkMenuState::Items(bookmarks.as_slice())
    );
}

/// In the dialog box for creating a new directory, you can enter a relative or absolute path. However, remote root paths and paths that cannot be resolved are not accepted.
///
/// @author kongweiguang
#[test]
fn directory_creation_resolves_full_paths_and_rejects_roots() {
    let host = HostId::new();
    let current = FileEndpoint::remote(host.clone(), "/srv/app").unwrap();
    let relative = create_directory_destination(&current, "nested/new-folder").unwrap();
    let absolute = create_directory_destination(&current, "/var/tmp/new-folder").unwrap();

    assert_eq!(
        relative.remote_path().unwrap().as_str(),
        "/srv/app/nested/new-folder"
    );
    assert_eq!(
        absolute.remote_path().unwrap().as_str(),
        "/var/tmp/new-folder"
    );
    assert_eq!(
        create_directory_destination(&current, "/"),
        Err(DirectoryPathError::Root)
    );
    assert_eq!(
        create_directory_destination(&current, "  "),
        Err(DirectoryPathError::Empty)
    );
    let relative_current = FileEndpoint::Remote {
        host_id: host,
        path: RemotePath::parse(".").unwrap(),
    };
    assert_eq!(
        create_directory_destination(&relative_current, "new-folder"),
        Err(DirectoryPathError::NotAbsolute)
    );
}

/// The row height of the files should be consistent with the default value: UiMetrics::row_height (Compact: 32, Comfortable: 36, Spacious: 40).
///
/// @author kongweiguang
#[test]
fn file_rows_follow_interface_density() {
    assert_eq!(file_list_row_height(InterfaceDensity::Compact), 32.0);
    assert_eq!(file_list_row_height(InterfaceDensity::Comfortable), 36.0);
    assert_eq!(file_list_row_height(InterfaceDensity::Spacious), 40.0);
}

/// The path input must include the endpoint identifier, and the relative segments should be resolved according to the native path rules of the current host.
///
/// This test uses the absolute temporary paths provided by the platform, to avoid confusing the Windows drive paths with the absolute local paths in Linux.
///
/// @author kongweiguang
#[test]
fn path_draft_preserves_endpoint_and_resolves_relative_segments() {
    let host_id = HostId::new();
    let remote = FileEndpoint::remote(host_id.clone(), "/srv/app/config").unwrap();
    let resolved = endpoint_for_path(&remote, "../logs/./today").unwrap();
    assert_eq!(
        resolved,
        FileEndpoint::remote(host_id, "/srv/app/logs/today").unwrap()
    );

    let local_root = std::env::temp_dir().join("kerminal-files-path-test");
    assert!(local_root.is_absolute());
    let local = FileEndpoint::Local {
        path: local_root.clone(),
    };
    assert_eq!(
        endpoint_for_path(&local, "assets").unwrap(),
        FileEndpoint::Local {
            path: local_root.join("assets"),
        }
    );
}

/// The container path is bounded by the container root directory. Any input that goes beyond this boundary will be rejected.
#[test]
fn container_path_draft_is_anchored_and_cannot_escape_root() {
    let endpoint = FileEndpoint::Container {
        host_id: None,
        runtime: ContainerRuntime::Podman,
        container_id: "web".to_owned(),
        path: RemotePath::parse_container("/app/config").unwrap(),
    };

    assert_eq!(
        endpoint_for_path(&endpoint, "../logs").unwrap(),
        FileEndpoint::Container {
            host_id: None,
            runtime: ContainerRuntime::Podman,
            container_id: "web".to_owned(),
            path: RemotePath::parse_container("/app/logs").unwrap(),
        }
    );
    assert!(endpoint_for_path(&endpoint, "../../../../etc").is_err());
}

/// Empty path and point file classification are handled explicitly at the UI level, without relying on any default directories or guessing backend permissions.
#[test]
fn path_draft_rejects_empty_input_and_hidden_filter_uses_dot_names() {
    let endpoint = FileEndpoint::Local {
        path: PathBuf::from("C:\\work"),
    };
    assert!(endpoint_for_path(&endpoint, "  ").is_err());

    let entry = FileEntry {
        endpoint: endpoint.clone(),
        name: ".env".to_owned(),
        kind: FileEntryKind::File,
        size: Some(5),
        modified: None,
        permissions: None,
        is_hidden: false,
        raw: None,
    };
    assert!(is_hidden_entry(&entry));
}

/// The hiding of attributes is based on the source metadata. It does not rely on the UI to infer permission information or the original list entries.
///
/// @author kongweiguang
#[test]
fn source_hidden_attribute_is_respected_for_non_dot_names() {
    let entry = FileEntry {
        endpoint: FileEndpoint::Local {
            path: PathBuf::from("C:\\work\\.hidden-attributes"),
        },
        name: "system-file".to_owned(),
        kind: FileEntryKind::File,
        size: Some(5),
        modified: None,
        permissions: None,
        is_hidden: true,
        raw: None,
    };

    assert!(is_hidden_entry(&entry));
}

/// The bookmark response from Host A is delayed, and it must become invalid when the active side switches to Host B. The old generation cannot cover new requests either.
///
/// @author kongweiguang
#[test]
fn late_bookmark_response_for_old_host_is_rejected() {
    let host_a = HostId::new();
    let host_b = HostId::new();
    let endpoint_a = FileEndpoint::remote(host_a, "/srv/a").unwrap();
    let endpoint_b = FileEndpoint::remote(host_b, "/srv/b").unwrap();
    let target_a = bookmark_target(&endpoint_a).unwrap().0;

    assert!(!bookmark_response_is_current(4, 4, &target_a, &endpoint_b));
    assert!(!bookmark_response_is_current(3, 4, &target_a, &endpoint_a));
    assert!(bookmark_response_is_current(4, 4, &target_a, &endpoint_a));
}

/// The mode mapping from the local Windows system cannot be used as input for the ACL editor. However, the chmod operation remains available when remote POSIX metadata is supported.
///
/// @author kongweiguang
#[test]
fn permission_editor_requires_posix_semantics_and_real_metadata() {
    let local = FileEntry {
        endpoint: FileEndpoint::Local {
            path: PathBuf::from("C:\\work\\README.md"),
        },
        name: "README.md".to_owned(),
        kind: FileEntryKind::File,
        size: Some(20),
        modified: None,
        permissions: Some(0o666),
        is_hidden: false,
        raw: None,
    };
    let editor = PermissionEditor::default();
    assert_eq!(
        supports_posix_mode_endpoint(&local.endpoint),
        cfg!(target_family = "unix")
    );
    assert_eq!(
        editor.can_show_editor(Some(&local)),
        cfg!(target_family = "unix")
    );
    #[cfg(windows)]
    assert!(editor.explanation(Some(&local)).contains("ACL"));

    let remote = FileEntry {
        endpoint: FileEndpoint::remote(HostId::new(), "/srv/README.md").unwrap(),
        name: "README.md".to_owned(),
        kind: FileEntryKind::File,
        size: Some(20),
        modified: None,
        permissions: Some(0o644),
        is_hidden: false,
        raw: None,
    };
    assert!(editor.can_show_editor(Some(&remote)));

    let mut unsupported = PermissionEditor::default();
    unsupported.mark_unsupported(remote.endpoint.clone());
    assert!(!unsupported.can_show_editor(Some(&remote)));
}

/// For new tasks, both parties’ data will be retained by default using the “Rename” option. Users can still change these settings through the transmission preferences menu.
///
/// @author kongweiguang
#[test]
fn transfer_conflict_preference_keeps_safe_rename_default() {
    assert_eq!(
        TransferQueueUi::default().conflict_policy,
        ConflictPolicy::Rename
    );
}

/// Single sorting only affects items of the same type. The priority of directories remains unchanged, and folder names are case-insensitive.
///
/// @author kongweiguang
#[test]
fn file_sort_keeps_directories_first_and_orders_names_case_insensitively() {
    let endpoint = FileEndpoint::Local {
        path: PathBuf::from("C:\\work"),
    };
    let mut entries = [
        FileEntry {
            endpoint: endpoint.clone(),
            name: "beta".to_owned(),
            kind: FileEntryKind::File,
            size: Some(1),
            modified: None,
            permissions: None,
            is_hidden: false,
            raw: None,
        },
        FileEntry {
            endpoint: endpoint.clone(),
            name: "Alpha".to_owned(),
            kind: FileEntryKind::File,
            size: Some(1),
            modified: None,
            permissions: None,
            is_hidden: false,
            raw: None,
        },
        FileEntry {
            endpoint,
            name: "z-dir".to_owned(),
            kind: FileEntryKind::Directory,
            size: Some(999),
            modified: None,
            permissions: None,
            is_hidden: false,
            raw: None,
        },
    ];

    entries.sort_by(|left, right| compare_entries(left, right, FileSort::default()));

    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["z-dir", "Alpha", "beta"]
    );
}

/// The columns for size and time are sorted in ascending order. Reversing the order only changes the order within groups of the same type.
///
/// @author kongweiguang
#[test]
fn file_sort_uses_numeric_metadata_and_reverses_selected_column() {
    let endpoint = FileEndpoint::Local {
        path: PathBuf::from("C:\\work"),
    };
    let mut entries = [
        FileEntry {
            endpoint: endpoint.clone(),
            name: "large".to_owned(),
            kind: FileEntryKind::File,
            size: Some(20),
            modified: Some("200".to_owned()),
            permissions: None,
            is_hidden: false,
            raw: None,
        },
        FileEntry {
            endpoint: endpoint.clone(),
            name: "small".to_owned(),
            kind: FileEntryKind::File,
            size: Some(2),
            modified: Some("100".to_owned()),
            permissions: None,
            is_hidden: false,
            raw: None,
        },
    ];

    entries.sort_by(|left, right| {
        compare_entries(
            left,
            right,
            FileSort {
                column: FileSortColumn::Size,
                descending: false,
            },
        )
    });
    assert_eq!(entries[0].name, "small");
    entries.sort_by(|left, right| {
        compare_entries(
            left,
            right,
            FileSort {
                column: FileSortColumn::Modified,
                descending: true,
            },
        )
    });
    assert_eq!(entries[0].name, "large");
}

/// Click on the column to reverse the sorting order, or switch between columns to revert to ascending order. This helps prevent unexpected descending order from being displayed when each column is activated for the first time.
///
/// @author kongweiguang
#[test]
fn sort_toggle_starts_a_new_column_in_ascending_order() {
    let mut sort = FileSort::default();
    sort.toggle(FileSortColumn::Name);
    assert!(sort.descending);
    sort.toggle(FileSortColumn::Size);
    assert_eq!(sort.column, FileSortColumn::Size);
    assert!(!sort.descending);
}

/// The filtering is performed only based on the type of directory items. Special files are kept in the “All” category, and will not be incorrectly identified as either files or directories.
///
/// @author kongweiguang
#[test]
fn file_entry_filter_keeps_special_items_in_all_only() {
    assert!(FileEntryFilter::All.matches(FileEntryKind::File));
    assert!(FileEntryFilter::All.matches(FileEntryKind::Directory));
    assert!(FileEntryFilter::All.matches(FileEntryKind::Other));
    assert!(FileEntryFilter::Files.matches(FileEntryKind::File));
    assert!(!FileEntryFilter::Files.matches(FileEntryKind::Directory));
    assert!(!FileEntryFilter::Files.matches(FileEntryKind::Other));
    assert!(FileEntryFilter::Directories.matches(FileEntryKind::Directory));
    assert!(!FileEntryFilter::Directories.matches(FileEntryKind::File));
    assert!(!FileEntryFilter::Directories.matches(FileEntryKind::Other));
}
