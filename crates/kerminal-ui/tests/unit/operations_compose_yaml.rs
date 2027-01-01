//! Preview the request headers and text boundaries in the YAML configuration page.
//!
//! @author kongweiguang

use super::*;
use kerminal_core::model::{
    files::{FileRevision, RemotePath},
    identity::HostId,
    operations::ContainerRuntime,
};

/// This configuration includes two YAML files, which are used to handle path switching and project identity reset operations.
///
/// @author kongweiguang
fn project(name: &str, working_dir: &str) -> ComposeProjectTarget {
    ComposeProjectTarget {
        host_id: Some(HostId::new()),
        runtime: ContainerRuntime::Docker,
        project: name.to_owned(),
        working_dir: working_dir.to_owned(),
        config_files: vec![
            format!("{working_dir}/compose.yaml"),
            format!("{working_dir}/compose.override.yaml"),
        ],
    }
}

/// Create a ticket for the pure state test, without any bound terminals involved.
///
/// @author kongweiguang
fn action_ticket(generation: u64) -> ContainerPanelActionTicket {
    ContainerPanelActionTicket {
        context: None,
        runtime: ContainerRuntime::Docker,
        generation,
        target: None,
    }
}

/// The compose endpoint uses the remote HostId and absolute RemotePath to avoid relying on OS-specific path rules during testing.
///
/// @author kongweiguang
fn endpoint(host_id: &HostId, path: &str) -> FileEndpoint {
    FileEndpoint::Remote {
        host_id: host_id.clone(),
        path: RemotePath::parse(path).expect("absolute remote path"),
    }
}

/// The file sample only exposes the valid metadata within the request response, without requiring access to the actual host or file service information.
///
/// @author kongweiguang
fn file_preview(endpoint: FileEndpoint, bytes: &[u8], binary: bool) -> FilePreview {
    FilePreview {
        endpoint,
        bytes: bytes.to_vec(),
        total_size: Some(bytes.len() as u64),
        truncated: false,
        binary,
        revision: Some(FileRevision {
            size: bytes.len() as u64,
            modified: Some("2026-10-27T00:00:00Z".to_owned()),
            permissions: Some(0o644),
            content_digest: None,
        }),
    }
}

/// Each request has a unique request ID. Late-generated IDs or those from different paths cannot match the current request.
///
/// @author kongweiguang
#[test]
fn request_identity_rejects_stale_id_and_endpoint() {
    let project = project("web", "/srv/web");
    let first_path = project.config_files[0].clone();
    let first_endpoint = endpoint(project.host_id.as_ref().unwrap(), &first_path);
    let other_endpoint = endpoint(
        project.host_id.as_ref().unwrap(),
        "/srv/web/compose.override.yaml",
    );
    let mut state = ComposeYamlPreviewState::default();
    state.select_project(&project);

    let request_id = state
        .begin_request(
            &project,
            &first_path,
            first_endpoint.clone(),
            action_ticket(1),
        )
        .expect("request id");

    assert!(state.is_loading());
    assert!(state.response_matches(request_id, &first_endpoint));
    assert!(!state.response_matches(request_id + 1, &first_endpoint));
    assert!(!state.response_matches(request_id, &other_endpoint));
}

/// Switching between projects and explicitly invalidating objects will clear the old preview data. However, the previously issued request IDs will not be reused.
///
/// @author kongweiguang
#[test]
fn project_change_and_invalidation_drop_old_preview_tickets() {
    let first = project("web", "/srv/web");
    let first_path = first.config_files[0].clone();
    let first_endpoint = endpoint(first.host_id.as_ref().unwrap(), &first_path);
    let mut state = ComposeYamlPreviewState::default();
    state.select_project(&first);
    let old_id = state
        .begin_request(
            &first,
            &first_path,
            first_endpoint.clone(),
            action_ticket(1),
        )
        .expect("first request id");

    let second = project("api", "/srv/api");
    assert!(state.select_project(&second));
    assert!(!state.response_matches(old_id, &first_endpoint));
    assert_eq!(
        state.selected_path(),
        second.config_files.first().map(String::as_str)
    );

    let second_path = second.config_files[0].clone();
    let second_endpoint = endpoint(second.host_id.as_ref().unwrap(), &second_path);
    let new_id = state
        .begin_request(
            &second,
            &second_path,
            second_endpoint.clone(),
            action_ticket(2),
        )
        .expect("second request id");
    state.invalidate();

    assert!(new_id > old_id);
    assert!(!state.response_matches(new_id, &second_endpoint));
    assert!(!state.is_loading());
    assert!(state.preview().is_none());
}

/// Updating the selected paths for the same project will cause all previous requests to become invalid. Now, the new request ID will be used to determine which path will be used for the new operation.
///
/// @author kongweiguang
#[test]
fn selecting_another_config_path_replaces_the_pending_request() {
    let project = project("web", "/srv/web");
    let first_path = project.config_files[0].clone();
    let second_path = project.config_files[1].clone();
    let first_endpoint = endpoint(project.host_id.as_ref().unwrap(), &first_path);
    let second_endpoint = endpoint(project.host_id.as_ref().unwrap(), &second_path);
    let mut state = ComposeYamlPreviewState::default();
    state.select_project(&project);
    let first_id = state
        .begin_request(
            &project,
            &first_path,
            first_endpoint.clone(),
            action_ticket(1),
        )
        .expect("first request id");
    let second_id = state
        .begin_request(
            &project,
            &second_path,
            second_endpoint.clone(),
            action_ticket(1),
        )
        .expect("second request id");

    assert!(second_id > first_id);
    assert!(!state.response_matches(first_id, &first_endpoint));
    assert!(state.response_matches(second_id, &second_endpoint));
    assert_eq!(state.selected_path(), Some(second_path.as_str()));
}

/// Refreshing the same file does not erase the visible content; when switching files, the old snapshot is immediately hidden to prevent accidentally displaying it as a new path.
///
/// @author kongweiguang
#[test]
fn refresh_keeps_same_path_preview_but_switching_paths_clears_it() {
    let project = project("web", "/srv/web");
    let first_path = &project.config_files[0];
    let second_path = &project.config_files[1];
    let first_endpoint = endpoint(project.host_id.as_ref().unwrap(), first_path);
    let second_endpoint = endpoint(project.host_id.as_ref().unwrap(), second_path);
    let mut state = ComposeYamlPreviewState::default();
    state.select_project(&project);
    state.preview = Some(file_preview(first_endpoint.clone(), b"services:\n", false));

    let first_id = state
        .begin_request(
            &project,
            first_path,
            first_endpoint.clone(),
            action_ticket(1),
        )
        .expect("refresh request");
    assert_eq!(state.preview().unwrap().endpoint, first_endpoint);

    let second_id = state
        .begin_request(
            &project,
            second_path,
            second_endpoint.clone(),
            action_ticket(1),
        )
        .expect("path change request");
    assert!(state.preview().is_none());
    assert!(!state.response_matches(first_id, &first_endpoint));
    assert!(state.response_matches(second_id, &second_endpoint));
}

/// If the path cannot be located, the selected items and any errors will be retained. The previous preview email confirmation will be invalidated.
///
/// @author kongweiguang
#[test]
fn invalid_selected_path_replaces_pending_preview_with_error() {
    let project = project("web", "/srv/web");
    let first_path = project.config_files[0].clone();
    let second_path = project.config_files[1].clone();
    let endpoint = endpoint(project.host_id.as_ref().unwrap(), &first_path);
    let mut state = ComposeYamlPreviewState::default();
    state.select_project(&project);
    let request_id = state
        .begin_request(&project, &first_path, endpoint.clone(), action_ticket(1))
        .unwrap();

    state.fail_selected_path(&second_path, "unresolvable".to_owned());

    assert_eq!(state.selected_path(), Some(second_path.as_str()));
    assert_eq!(state.error(), Some("unresolvable"));
    assert!(!state.is_loading());
    assert!(!state.response_matches(request_id, &endpoint));
}

/// Neither the binary format nor the illegal UTF-8 encoding can replace bytes with text that is readable in YAML format.
///
/// @author kongweiguang
#[test]
fn preview_text_rejects_binary_and_invalid_utf8() {
    let host_id = HostId::new();
    let yaml_endpoint = endpoint(&host_id, "/srv/web/compose.yaml");
    let text = file_preview(yaml_endpoint.clone(), b"services:\r\n  web:\r\n", false);
    let binary = file_preview(yaml_endpoint.clone(), b"\0\xff", true);
    let invalid_utf8 = file_preview(yaml_endpoint, b"\xff", false);

    assert_eq!(
        compose_yaml_text(&text),
        Ok(Some("services:\r\n  web:\r\n".to_owned()))
    );
    assert_eq!(compose_yaml_text(&binary), Ok(None));
    assert_eq!(
        compose_yaml_text(&invalid_utf8),
        Err(ComposeYamlContentIssue::InvalidUtf8)
    );
}

/// The truncation prompt and the file’s revision metadata remain visible. The preview section is clearly marked as read-only.
///
/// @author kongweiguang
#[test]
fn metadata_keeps_preview_boundary_and_readonly_contract_visible() {
    let host_id = HostId::new();
    let mut preview = file_preview(endpoint(&host_id, "/srv/web/compose.yaml"), b"a\r\n", false);
    preview.total_size = Some(1024);
    preview.truncated = true;

    let metadata = compose_yaml_metadata_items(&preview);

    assert!(metadata.contains(&"3 B/1.0 KB".to_owned()));
    assert!(metadata.contains(&"0644".to_owned()));
    assert!(metadata.contains(&"UTF-8".to_owned()));
    assert!(metadata.contains(&"CRLF".to_owned()));
    assert!(metadata.contains(&"RO".to_owned()));
    assert!(metadata.contains(&"2026-10-27T00:00:00Z".to_owned()));
}

/// If the old YAML receipt cannot be completed after the context becomes temporarily unavailable, cancel the wait and provide an error message indicating that it can be refreshed.
///
/// @author kongweiguang
#[test]
fn interrupted_preview_reenables_refresh_with_a_recoverable_error() {
    let project = project("web", "/srv/web");
    let path = project.config_files[0].clone();
    let endpoint = endpoint(project.host_id.as_ref().unwrap(), &path);
    let mut state = ComposeYamlPreviewState::default();
    state.select_project(&project);
    state
        .begin_request(&project, &path, endpoint, action_ticket(1))
        .expect("request id");

    assert!(state.is_loading());
    state.cancel_pending_preview();

    assert!(!state.is_loading());
    assert!(state.preview().is_none());
    assert!(state.error().is_some());
    assert_eq!(state.selected_path(), Some(path.as_str()));
}

/// The multi-file selector only displays file names. It is compatible with POSIX/Windows pathnames, as well as those with a trailing delimiter.
///
/// @author kongweiguang
#[test]
fn compose_yaml_display_name_extracts_basename_for_posix_and_windows_paths() {
    assert_eq!(
        compose_yaml_display_name("/srv/web/compose.override.yaml"),
        "compose.override.yaml"
    );
    assert_eq!(
        compose_yaml_display_name(r"C:\srv\web\docker-compose.yml"),
        "docker-compose.yml"
    );
    assert_eq!(
        compose_yaml_display_name("/srv/web/compose.yaml/"),
        "compose.yaml"
    );
    assert_eq!(compose_yaml_display_name("compose.yaml"), "compose.yaml");
}
