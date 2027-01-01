//! Quick Open has bounded retrieval and workspace target projection testing.
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use kerminal_application::workspace::{
    WorkspaceLocalMachineScope, WorkspaceMachineStatus, WorkspacePaneMode, WorkspaceSessionPane,
    WorkspaceSessionSnapshot, WorkspaceSessionTab,
};
use kerminal_domain::{
    identity::{PaneId, TabId},
    workspace::TerminalLayoutNode,
};

use crate::features::quick_open::model::workspace_entries;
use crate::features::quick_open::{QuickOpenEntry, QuickOpenSelection};

/// Both narrow window options and enlarged font sizes require leaving enough margin around the overlay layer. The search results should not overlap with the feedback sections that need to be read before closing the application.
///
/// @author kongweiguang
#[test]
fn quick_open_layout_stays_in_viewport_when_text_is_enlarged() {
    use crate::features::quick_open::view::quick_open_layout;
    use gpui_kit::{px, size};

    for (width, height) in [(800., 600.), (1020., 760.), (1440., 900.)] {
        for rem in [16., 20., 24.] {
            let layout = quick_open_layout(size(px(width), px(height)), px(rem));
            assert!(layout.width <= px(width - rem * 2.));
            assert!(layout.top + layout.height <= px(height - rem));
            assert!(layout.list_height <= layout.height - px(rem * 7.5));
            assert!(layout.list_height > px(0.));
        }
    }
}

/// Command history can only be entered as a single, secure draft. Both the number of characters and the number of UTF-8 bytes are limited.
#[test]
fn history_insertability_rejects_controls_and_unbounded_text() {
    assert!(QuickOpenEntry::history_command_is_insertable(
        "git status --short"
    ));
    assert!(QuickOpenEntry::history_command_is_insertable(
        &"界".repeat(8_000)
    ));
    assert!(!QuickOpenEntry::history_command_is_insertable("  \t  "));
    assert!(!QuickOpenEntry::history_command_is_insertable(
        "echo first\necho second"
    ));
    assert!(!QuickOpenEntry::history_command_is_insertable(
        "echo \u{1b}[31mred"
    ));
    assert!(!QuickOpenEntry::history_command_is_insertable(
        &"x".repeat(8_001)
    ));
    assert!(!QuickOpenEntry::history_command_is_insertable(
        &"界".repeat(8_001)
    ));
}

/// The workspace retrieval only generates results based on actual snapshots. It is recommended to use the original TabId instead of displaying row numbers.
#[test]
fn workspace_search_returns_the_exact_open_tab_identity() {
    let tab_id = TabId::new();
    let snapshot = WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id: Some(tab_id.clone()),
        focused_pane_id: None,
        selected_machine_id: Some("host-1".to_owned()),
        terminal_tabs: vec![WorkspaceSessionTab::SftpTransfer {
            id: tab_id.clone(),
            tab_group_id: None,
            title: "Staging files".to_owned(),
            machine_id: "host-1".to_owned(),
            left_host_id: None,
            locked_left_host_id: None,
            right_host_id: None,
            external_launch_id: None,
            initial_left_path: None,
            initial_right_path: None,
            initial_right_selection: None,
        }],
        terminal_panes: Vec::new(),
        tab_groups: BTreeMap::new(),
    };

    let entries = workspace_entries(&snapshot, "STAGING");

    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].label, "Staging files");
    assert!(!entries[0].detail.contains("host-1"));
    assert!(!entries[0].detail.contains('·'));
    assert!(
        entries[0]
            .keywords
            .iter()
            .any(|keyword| keyword == "host-1")
    );
    assert_eq!(entries[0].selection, Some(QuickOpenSelection::Tab(tab_id)));
}

/// Internal connection IDs can still be searched, but they do not take up any space in the readable subtitles of the terminal candidates. Empty CWDs will not produce any details related to empty directories.
///
/// @author kongweiguang
#[test]
fn workspace_subtitles_hide_machine_ids_and_omit_blank_cwd() {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let snapshot = WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id: Some(tab_id.clone()),
        focused_pane_id: Some(pane_id.clone()),
        selected_machine_id: Some("machine-local".to_owned()),
        terminal_tabs: vec![WorkspaceSessionTab::Terminal {
            id: tab_id.clone(),
            tab_group_id: None,
            title: "开发示例".to_owned(),
            machine_id: "machine-local".to_owned(),
            layout: TerminalLayoutNode::pane(pane_id.clone()),
        }],
        terminal_panes: vec![WorkspaceSessionPane {
            id: pane_id,
            title: "PowerShell".to_owned(),
            machine_id: "machine-local".to_owned(),
            mode: WorkspacePaneMode::Local,
            target: None,
            remote_host_id: None,
            container_id: None,
            profile_id: None,
            shell: None,
            args: None,
            cwd: None,
            current_cwd: Some("  \t".to_owned()),
            env: None,
            remote_command: None,
            tmux_binding: None,
            prompt: String::new(),
            status: WorkspaceMachineStatus::Online,
            latency_ms: None,
            local_machine_scope: Some(WorkspaceLocalMachineScope::Workspace),
            output_history: None,
        }],
        tab_groups: BTreeMap::new(),
    };

    let entries = workspace_entries(&snapshot, "");
    let terminal = entries
        .iter()
        .find(|entry| matches!(entry.selection.as_ref(), Some(QuickOpenSelection::Tab(_))))
        .expect("terminal tab appears in search");
    let pane = entries
        .iter()
        .find(|entry| {
            matches!(
                entry.selection.as_ref(),
                Some(QuickOpenSelection::Pane { .. })
            )
        })
        .expect("terminal pane appears in search");

    assert!(!terminal.detail.contains("machine-local"));
    assert!(
        terminal
            .keywords
            .iter()
            .any(|keyword| keyword == "machine-local")
    );
    assert!(matches!(pane.detail.as_str(), "终端分屏" | "Terminal pane"));
    assert!(!pane.detail.ends_with('·'));
    assert!(
        pane.keywords
            .iter()
            .any(|keyword| keyword == "machine-local")
    );

    let id_search = workspace_entries(&snapshot, "machine-local");
    assert_eq!(id_search.len(), 2);
}

/// Even when the internal path is matched, the actual owner is still returned. This prevents the menu from mistakenly treating directories and documents as multiple top-level tags.
/// @author kongweiguang
#[test]
fn file_workspace_search_resolves_internal_paths_to_the_owner() {
    use kerminal_application::workspace::{
        FileWorkspaceItem, FileWorkspaceState, WorkspaceFileAccess, WorkspaceFileSource,
        WorkspaceTargetRef,
    };

    let owner_id = TabId::new();
    let directory_id = TabId::new();
    let document_id = TabId::new();
    let mut snapshot = WorkspaceSessionSnapshot {
        pinned_containers: Vec::new(),
        active_tab_id: Some(owner_id.clone()),
        focused_pane_id: None,
        selected_machine_id: Some("file-machine".into()),
        terminal_tabs: vec![WorkspaceSessionTab::FileWorkspace {
            id: owner_id.clone(),
            tab_group_id: None,
            title: "Project files".into(),
            machine_id: "file-machine".into(),
            target: WorkspaceTargetRef::Local { profile_id: None },
            state: FileWorkspaceState {
                items: vec![
                    FileWorkspaceItem::Directory {
                        id: directory_id,
                        path: "C:/project".into(),
                    },
                    FileWorkspaceItem::Document {
                        id: document_id.clone(),
                        title: "notes.txt".into(),
                        path: "C:/project/notes.txt".into(),
                        root_path: Some("C:/project".into()),
                        access: WorkspaceFileAccess::Editable,
                        source: WorkspaceFileSource::Local,
                    },
                ],
                active_item_id: Some(document_id),
                source_tab_ids: Vec::new(),
            },
        }],
        terminal_panes: Vec::new(),
        tab_groups: BTreeMap::new(),
    };

    let entries = workspace_entries(&snapshot, "notes.txt");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].label, "Project files");
    assert_eq!(entries[0].detail, "C:/project/notes.txt");
    assert_eq!(
        entries[0].selection,
        Some(QuickOpenSelection::WorkspaceFile(owner_id.clone())),
    );

    let WorkspaceSessionTab::FileWorkspace { state, .. } = &mut snapshot.terminal_tabs[0] else {
        panic!("fixture retains file workspace");
    };
    state.active_item_id = None;
    let entries = workspace_entries(&snapshot, "notes.txt");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].detail, "C:/project");
    assert_eq!(
        entries[0].selection,
        Some(QuickOpenSelection::WorkspaceFile(owner_id)),
    );
}
