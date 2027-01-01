use super::{EditorTabProjection, EditorWorkspaceProjection, workspace_projection_content_changed};
use kerminal_core::model::files::FileEndpoint;
use std::path::PathBuf;

/// Construct the identity using the stable local path to avoid testing the snapshot dependent on the actual file system state.
///
/// @author kongweiguang
fn local_endpoint(path: &str) -> FileEndpoint {
    FileEndpoint::Local {
        path: PathBuf::from(path),
    }
}

/// Only the tag fields that are visible to the Files will be created, ensuring that the regression focuses on projection changes rather than copying the editor state.
///
/// @author kongweiguang
fn tab(endpoint: FileEndpoint, active: bool) -> EditorTabProjection {
    EditorTabProjection {
        title: "file".to_owned(),
        dirty: false,
        readonly: false,
        loading: false,
        active,
        endpoint,
    }
}

/// If the version number changes independently, there is no need to notify FilesPane. This also helps prevent unnecessary broadcasts caused by the editor’s automatic redrawing process.
///
/// @author kongweiguang
#[test]
fn unchanged_projection_content_does_not_trigger_an_event() {
    let endpoint = local_endpoint("C:/workspace/a.txt");
    let previous = EditorWorkspaceProjection {
        revision: 3,
        tabs: vec![tab(endpoint.clone(), true)],
        active_endpoint: Some(endpoint.clone()),
    };
    let current = EditorWorkspaceProjection {
        revision: 4,
        tabs: vec![tab(endpoint.clone(), true)],
        active_endpoint: Some(endpoint),
    };

    assert!(!workspace_projection_content_changed(&previous, &current));
}

/// Both file closure and activity tag switching will change the visible list of FilesPane, requiring the latest snapshot to be pushed.
///
/// @author kongweiguang
#[test]
fn close_and_active_endpoint_changes_trigger_projection_updates() {
    let first = local_endpoint("C:/workspace/a.txt");
    let second = local_endpoint("C:/workspace/b.txt");
    let previous = EditorWorkspaceProjection {
        revision: 8,
        tabs: vec![tab(first.clone(), true), tab(second.clone(), false)],
        active_endpoint: Some(first.clone()),
    };
    let after_close = EditorWorkspaceProjection {
        revision: 9,
        tabs: vec![tab(first.clone(), true)],
        active_endpoint: Some(first.clone()),
    };
    let after_activate = EditorWorkspaceProjection {
        revision: 9,
        tabs: vec![tab(first.clone(), false), tab(second.clone(), true)],
        active_endpoint: Some(second),
    };

    assert!(workspace_projection_content_changed(
        &previous,
        &after_close
    ));
    assert!(workspace_projection_content_changed(
        &previous,
        &after_activate
    ));
}
