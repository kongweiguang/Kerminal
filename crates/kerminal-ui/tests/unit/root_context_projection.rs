//! The read-only context projection of the file host, which does not depend on windows, terminals, or the actual user directory.
//!
//! @author kongweiguang

use kerminal_application::workspace::{
    FileWorkspaceItem, FileWorkspaceState, WorkspaceFileAccess, WorkspaceFileSource,
    WorkspaceSessionTab, WorkspaceTargetRef,
};
use kerminal_domain::identity::{HostId, TabId};

use super::{active_tab_location, tab_kind, tab_machine_id, tab_target_summary};
use crate::features::context::{
    ContextConnectionKind, ContextLocationConfidence, ContextLocationSource,
};

/// Keep directories and documents within the same owner, to ensure that location projections are not misused by other terminals or the first document.
/// @author kongweiguang
fn workspace() -> WorkspaceSessionTab {
    WorkspaceSessionTab::FileWorkspace {
        id: TabId::parse("context-file-owner").expect("valid owner ID"),
        tab_group_id: None,
        title: "Files".into(),
        machine_id: "file-machine".into(),
        target: WorkspaceTargetRef::Ssh {
            host_id: HostId::parse("context-file-host").expect("valid host ID"),
        },
        state: FileWorkspaceState {
            items: vec![
                FileWorkspaceItem::Document {
                    id: TabId::parse("context-document").expect("valid document ID"),
                    title: "config.toml".into(),
                    path: "/srv/config.toml".into(),
                    root_path: Some("/srv".into()),
                    access: WorkspaceFileAccess::Readonly,
                    source: WorkspaceFileSource::Sftp,
                },
                FileWorkspaceItem::Directory {
                    id: TabId::parse("context-directory").expect("valid directory ID"),
                    path: "/srv/project".into(),
                },
            ],
            active_item_id: Some(TabId::parse("context-document").expect("valid document ID")),
            source_tab_ids: Vec::new(),
        },
    }
}

/// The document path comes from explicit active items; after selection is canceled, only the root directory can be used as a fallback, and the backend documents will not be activated.
/// @author kongweiguang
#[test]
fn file_workspace_location_uses_active_item_then_first_directory() {
    let mut tab = workspace();
    let location = active_tab_location(Some(&tab));
    assert_eq!(location.path.as_deref(), Some("/srv/config.toml"));
    assert_eq!(location.source, ContextLocationSource::WorkspaceFile);
    assert_eq!(location.confidence, ContextLocationConfidence::High);

    let WorkspaceSessionTab::FileWorkspace { state, .. } = &mut tab else {
        panic!("fixture is a file workspace");
    };
    state.active_item_id = None;
    assert_eq!(
        active_tab_location(Some(&tab)).path.as_deref(),
        Some("/srv/project"),
    );

    let WorkspaceSessionTab::FileWorkspace { state, .. } = &mut tab else {
        panic!("fixture is a file workspace");
    };
    state
        .items
        .retain(|item| matches!(item, FileWorkspaceItem::Document { .. }));
    let location = active_tab_location(Some(&tab));
    assert_eq!(location.path, None);
    assert_eq!(location.source, ContextLocationSource::Unavailable);
}

/// The classification and origin of hosts are not affected by internal activities, nor do they generate any terminal targets or panes.
/// @author kongweiguang
#[test]
fn file_workspace_context_retains_owner_machine_and_explicit_host() {
    let tab = workspace();
    assert_eq!(tab_kind(&tab), ContextConnectionKind::FileWorkspace);
    assert_eq!(tab_machine_id(&tab), Some("file-machine"));
    let target = tab_target_summary(&tab).expect("explicit SSH file host");
    assert_eq!(target.kind, ContextConnectionKind::Ssh);
    assert_eq!(
        target.host_id,
        Some(HostId::parse("context-file-host").expect("valid host ID")),
    );
    assert!(tab.terminal_layout().is_none());
}
