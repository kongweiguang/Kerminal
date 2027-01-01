// @author kongweiguang

use std::path::PathBuf;

use kerminal_core::model::preferences::{ConfigDocumentPath, ConfigPathError};

/// The configuration alias uses the agreed directory structure and keeps simple historical file names as-is.
#[test]
fn maps_document_kinds_to_existing_relative_paths() {
    assert_eq!(
        ConfigDocumentPath::Settings.relative_path().unwrap(),
        PathBuf::from("settings.toml")
    );
    assert_eq!(
        ConfigDocumentPath::Profile("default".into())
            .relative_path()
            .unwrap(),
        PathBuf::from("profiles").join("default.toml")
    );
    assert_eq!(
        ConfigDocumentPath::HostGroups.relative_path().unwrap(),
        PathBuf::from("hosts").join("groups.toml")
    );
    assert_eq!(
        ConfigDocumentPath::Host("host-1".into())
            .relative_path()
            .unwrap(),
        PathBuf::from("hosts").join("host-1.toml")
    );
    assert_eq!(
        ConfigDocumentPath::Snippet("snippet_1".into())
            .relative_path()
            .unwrap(),
        PathBuf::from("snippets").join("snippet_1.toml")
    );
    assert_eq!(
        ConfigDocumentPath::Workflow("workflow.1".into())
            .relative_path()
            .unwrap(),
        PathBuf::from("workflows").join("workflow.1.toml")
    );
}

/// The file repository separately rejects path separators and reserved groups; the opaque domain ID itself is not subject to this limit.
#[test]
fn rejects_path_escape_and_reserved_host_file_name() {
    assert_eq!(
        ConfigDocumentPath::Host("../escape".into()).relative_path(),
        Err(ConfigPathError::InvalidId)
    );
    assert_eq!(
        ConfigDocumentPath::Host("groups".into()).relative_path(),
        Err(ConfigPathError::ReservedHostId)
    );
    assert_eq!(
        ConfigDocumentPath::Profile(String::new()).relative_path(),
        Err(ConfigPathError::EmptyId)
    );
}
