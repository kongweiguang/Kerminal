//! The editor’s tags are capable of displaying sufficient path information between files with the same name. This is confirmed through boundary testing.
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_core::model::{files::FileEndpoint, identity::HostId};

use super::{
    disambiguated_tab_titles_with_names, editor_visible_context_label, endpoint_target_label,
};
use crate::features::files::FileTargetNameState;

/// Create an SSH file endpoint using the production path resolver. Do not copy the remote path splitting rules during testing.
///
/// @author kongweiguang
fn remote(host: &str, path: &str) -> FileEndpoint {
    FileEndpoint::remote(HostId::parse(host).expect("host id is valid"), path)
        .expect("remote path is valid")
}

/// Input the endpoint/title into the production tag projection to verify that the actual render uses purely auxiliary logic.
///
/// @author kongweiguang
fn titles(endpoints: &[FileEndpoint]) -> Vec<String> {
    let input = endpoints
        .iter()
        .map(|endpoint| (endpoint, "同名.txt"))
        .collect::<Vec<_>>();
    disambiguated_tab_titles_with_names(&input, &FileTargetNameState::default())
}

#[test]
/// If there are no conflicts regarding the basename, the original short title will continue to be displayed.
///
/// @author kongweiguang
fn unique_basename_stays_concise() {
    let endpoints = [
        FileEndpoint::Local {
            path: PathBuf::from("workspace/README.md"),
        },
        FileEndpoint::Local {
            path: PathBuf::from("workspace/notes.txt"),
        },
    ];
    let input = endpoints
        .iter()
        .map(|endpoint| {
            (
                endpoint,
                match endpoint {
                    FileEndpoint::Local { path } => path.file_name().unwrap().to_str().unwrap(),
                    _ => unreachable!(),
                },
            )
        })
        .collect::<Vec<_>>();

    assert_eq!(
        disambiguated_tab_titles_with_names(&input, &FileTargetNameState::default()),
        ["README.md", "notes.txt"]
    );
}

#[test]
/// For files with the same name, those in a shorter parent directory will be selected for attachment. Remote paths are always represented using POSIX separators.
///
/// @author kongweiguang
fn same_basename_uses_distinct_parent_paths() {
    let endpoints = [
        remote("host-a", "/srv/project/目录甲/同名.txt"),
        remote("host-a", "/srv/project/目录乙/同名.txt"),
    ];

    assert_eq!(titles(&endpoints), ["目录甲/同名.txt", "目录乙/同名.txt"]);
}

#[test]
/// If the parent directory has the same name, the search will continue upward until a unique segment is found that can distinguish between the two documents.
///
/// @author kongweiguang
fn duplicate_parent_names_climb_until_paths_differ() {
    let endpoints = [
        remote("host-a", "/srv/one/甲/同名.txt"),
        remote("host-a", "/srv/two/甲/同名.txt"),
    ];

    assert_eq!(titles(&endpoints), ["one/甲/同名.txt", "two/甲/同名.txt"]);
}

#[test]
/// When the same remote path exists on different hosts, it will use the stable host identifier as a supplement to ensure that the correct target is reached. File paths will not be used as the sole criterion for determining the target.
///
/// @author kongweiguang
fn identical_remote_paths_include_host_identity() {
    let endpoints = [
        remote("host-a", "/srv/shared/同名.txt"),
        remote("host-b", "/srv/shared/同名.txt"),
    ];
    let labels = titles(&endpoints);

    assert!(labels[0].contains("host-a"));
    assert!(labels[1].contains("host-b"));
    assert!(!labels[0].contains("host-b"));
    assert!(!labels[1].contains("host-a"));
    assert_ne!(labels[0], labels[1]);
}

#[test]
/// Barrier-free target names retain both precise host identities and complete remote paths.
///
/// @author kongweiguang
fn target_accessibility_label_contains_host_and_full_path() {
    let endpoint = remote("prod-west", "/srv/project/甲/同名.txt");
    let label = endpoint_target_label(&endpoint, &FileTargetNameState::default());

    assert!(label.contains("prod-west"));
    assert!(label.contains("/srv/project/甲/同名.txt"));
}

#[test]
/// The editor’s interface only displays the connection name and file name. The SSH prefix added by the user is removed, but the file name remains unchanged.
///
/// @author kongweiguang
fn remote_editor_context_keeps_saved_name_and_shows_basename() {
    let endpoint = remote("prod-west", "/srv/project/甲/同名.txt");
    let label = editor_visible_context_label(&endpoint, "SSH · SSH · r41（隔离）");

    assert_eq!(label, "SSH · r41（隔离） · 同名.txt");
    assert!(!label.contains("/srv/project/甲"));
    assert!(!label.contains("prod-west"));

    let root_file = remote("prod-west", "/同名.txt");
    assert_eq!(
        editor_visible_context_label(&root_file, "SSH · SSH · r41（隔离）"),
        "SSH · r41（隔离） · 同名.txt"
    );
}

#[cfg(windows)]
#[test]
/// For Windows local paths, if it is necessary to maintain the original drive letter for full uniqueness, then the original drive letter should be retained. No guessing or changes to the root directory are allowed.
///
/// @author kongweiguang
fn windows_paths_keep_their_drive_when_required() {
    let endpoints = [
        FileEndpoint::Local {
            path: PathBuf::from(r"C:\work\同名.txt"),
        },
        FileEndpoint::Local {
            path: PathBuf::from(r"D:\work\同名.txt"),
        },
    ];
    let labels = titles(&endpoints);

    assert!(labels[0].contains(r"C:\work\同名.txt"));
    assert!(labels[1].contains(r"D:\work\同名.txt"));
}
