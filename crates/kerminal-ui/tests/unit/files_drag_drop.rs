//! Pure rule-based testing of file copy via drag-and-drop, as well as import from external paths on the platform.
//!
//! @author kongweiguang

use std::{path::PathBuf, sync::Arc};

use kerminal_core::model::{
    files::{ConflictPolicy, FileEndpoint, FileEntry, FileEntryKind, TransferKind},
    identity::HostId,
};

use super::{
    DropDirectorySnapshot, DropRejection, FileTransferDrag, InternalDropCheck,
    copy_target_rejection, drop_directory_is_current, drop_targets_are_current,
    external_drop_directory_ready, external_paths_drop_is_allowed, internal_drop_is_allowed,
    plan_copy_entries, plan_internal_drop, validate_drop_entry,
};
use crate::features::files::action_test_support as support;

/// Construct a POSIX endpoint that binds to a stable host identity, covering path semantics without relying on the test host system.
///
/// @author kongweiguang
fn remote(host_id: &HostId, path: &str) -> FileEndpoint {
    FileEndpoint::remote(host_id.clone(), path).expect("valid remote fixture path")
}

/// The shared replication entry must retain a POSIX name. It is disabled only when it cannot be assigned to the target file system. Remote replication cannot be rejected based on the host's settings.
///
/// @author kongweiguang
#[test]
fn posix_backslash_copy_obeys_destination_platform() {
    let host = HostId::new();
    let source_root = remote(&host, "/source");
    let name = r"backup\2026.txt";
    let source = entry(
        remote(&host, &format!("/source/{name}")),
        name,
        FileEntryKind::File,
    );
    let target = remote(&HostId::new(), "/target");
    let (items, issues) = plan_copy_entries(
        std::slice::from_ref(&source),
        &source_root,
        &target,
        ConflictPolicy::Overwrite,
    );
    assert!(issues.is_empty());
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].1.destination, target.join_name(name).unwrap());
    assert_eq!(
        copy_target_rejection([&source], &source_root, &target),
        None
    );

    let local = FileEndpoint::Local {
        path: PathBuf::from("downloads"),
    };
    let (items, issues) = plan_copy_entries(
        std::slice::from_ref(&source),
        &source_root,
        &local,
        ConflictPolicy::Overwrite,
    );
    if cfg!(windows) {
        assert!(items.is_empty());
        assert_eq!(issues.len(), 1);
        assert_eq!(
            copy_target_rejection([&source], &source_root, &local),
            Some(DropRejection::InvalidDestination)
        );
    } else {
        assert!(issues.is_empty());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].1.destination, local.join_name(name).unwrap());
    }
}

/// Legal POSIX characters are not allowed to be relaxed in entry restrictions. Spoofed display names still cannot be used in transmission requests.
///
/// @author kongweiguang
#[test]
fn posix_copy_still_rejects_mismatched_entry_names() {
    let host = HostId::new();
    let source_root = remote(&host, "/source");
    let source = entry(
        remote(&host, r"/source/backup\2026.txt"),
        "2026.txt",
        FileEntryKind::File,
    );
    assert_eq!(
        validate_drop_entry(&source, &source_root, &remote(&HostId::new(), "/target")),
        Err(DropRejection::InvalidName)
    );
}

/// Construct a snapshot of the smallest file rows, so that testing can focus on verifying the drag-and-drop boundaries rather than the details of list projections.
///
/// @author kongweiguang
fn entry(endpoint: FileEndpoint, name: &str, kind: FileEntryKind) -> FileEntry {
    FileEntry {
        endpoint,
        name: name.to_owned(),
        kind,
        size: None,
        modified: None,
        permissions: None,
        is_hidden: false,
        raw: None,
    }
}

/// Explicitly bind the common lifecycle of directory endpoints and list endpoints, to avoid issues where testing closures cannot accurately reflect the borrowing relationship.
///
/// @author kongweiguang
fn directory_snapshot<'a>(
    endpoint: &'a FileEndpoint,
    generation: u64,
    listing_directory: &'a FileEndpoint,
    loading: bool,
) -> DropDirectorySnapshot<'a> {
    DropDirectorySnapshot {
        endpoint,
        generation,
        loading,
        listing_directory: Some(listing_directory),
    }
}

/// Dragging into the source directory itself should be rejected, to prevent the creation of invalid queue tasks that overwrite existing files.
///
/// @author kongweiguang
#[test]
fn rejects_same_parent_copy() {
    let host = HostId::new();
    let source_root = remote(&host, "/source");
    let source = entry(
        remote(&host, "/source/report.txt"),
        "report.txt",
        FileEntryKind::File,
    );

    assert_eq!(
        validate_drop_entry(&source, &source_root, &source_root),
        Err(DropRejection::SameParent)
    );
}

/// The directory cannot be copied to itself or its descendants. This prevents the queue from continuously reading from and writing to the same tree.
///
/// @author kongweiguang
#[test]
fn rejects_directory_drop_into_own_descendant() {
    let host = HostId::new();
    let source_root = remote(&host, "/workspace");
    let source = entry(
        remote(&host, "/workspace/archive"),
        "archive",
        FileEntryKind::Directory,
    );
    let destination = remote(&host, "/workspace/archive/current");

    assert_eq!(
        validate_drop_entry(&source, &source_root, &destination),
        Err(DropRejection::TargetInsideSourceDirectory)
    );
}

/// Remote cross-host replication retains both parties’ HostIDs. It prevents the mistake of treating “different connections” as belonging to the same directory.
///
/// @author kongweiguang
#[test]
fn accepts_copy_between_distinct_hosts() {
    let source_host = HostId::new();
    let target_host = HostId::new();
    let source_root = remote(&source_host, "/logs");
    let source = entry(
        remote(&source_host, "/logs/app.log"),
        "app.log",
        FileEntryKind::File,
    );
    let destination = remote(&target_host, "/archive");

    assert_eq!(
        validate_drop_entry(&source, &source_root, &destination),
        Ok(("app.log".to_owned(), TransferKind::File))
    );
}

/// To be eligible for dragging and dropping, it is necessary that the panel is cross-panel compatible, the directory has been loaded into memory, and there are no tasks pending submission at the moment.
///
/// @author kongweiguang
#[test]
fn rejects_same_side_busy_and_unloaded_internal_drop() {
    let source_host = HostId::new();
    let target_host = HostId::new();
    let source_root = remote(&source_host, "/source");
    let source = entry(
        remote(&source_host, "/source/data.bin"),
        "data.bin",
        FileEntryKind::File,
    );
    let drag = FileTransferDrag::new(17, 0, source_root.clone(), 3, Arc::new(vec![source]), 0);
    let target = remote(&target_host, "/target");
    let source_snapshot = DropDirectorySnapshot {
        endpoint: &source_root,
        generation: 3,
        loading: false,
        listing_directory: Some(&source_root),
    };

    let check = |current_pane_id, current_source, destination_side, destination_ready, busy| {
        InternalDropCheck {
            current_pane_id,
            current_source_side: 0,
            current_source,
            destination_side,
            destination_directory: &target,
            destination_ready,
            busy,
        }
    };
    assert!(!internal_drop_is_allowed(
        &drag,
        check(17, source_snapshot, 0, true, false)
    ));
    assert!(!internal_drop_is_allowed(
        &drag,
        check(17, source_snapshot, 1, false, false)
    ));
    assert!(!internal_drop_is_allowed(
        &drag,
        check(17, source_snapshot, 1, true, true)
    ));
    assert!(internal_drop_is_allowed(
        &drag,
        check(17, source_snapshot, 1, true, false)
    ));
    assert!(!internal_drop_is_allowed(
        &drag,
        check(18, source_snapshot, 1, true, false)
    ));
    assert!(!internal_drop_is_allowed(
        &drag,
        check(
            17,
            DropDirectorySnapshot {
                generation: 4,
                ..source_snapshot
            },
            1,
            true,
            false,
        )
    ));
    assert!(!internal_drop_is_allowed(
        &drag,
        check(
            17,
            DropDirectorySnapshot {
                loading: true,
                ..source_snapshot
            },
            1,
            true,
            false,
        )
    ));
    assert!(!internal_drop_is_allowed(
        &drag,
        check(
            17,
            DropDirectorySnapshot {
                listing_directory: None,
                ..source_snapshot
            },
            1,
            true,
            false,
        )
    ));
}

/// When released, the identity of FilesPane is verified again. Even if the path and generation of other entities are exactly the same, they cannot be dragged.
///
/// @author kongweiguang
#[gpui_kit::test]
fn release_rejects_a_different_pane_with_identical_directories(app: &mut gpui_kit::TestAppContext) {
    let source = remote(&HostId::new(), "/source");
    let target = remote(&HostId::new(), "/target");
    let file = entry(
        super::child_endpoint(&source, "file.txt").expect("valid child"),
        "file.txt",
        FileEntryKind::File,
    );
    let seeded_file = file.clone();
    let seeded_target = target.clone();
    let fixture = support::entity_fixture(app, source.clone(), move |pane| {
        pane.panels[0].endpoint = seeded_target;
        support::seed_listing(pane, 0, 4, Vec::new());
        support::seed_listing(pane, 1, 3, vec![seeded_file]);
    });
    let _runtime = fixture.runtime;
    let pane_id = fixture.pane.entity_id().as_u64();
    let drag = FileTransferDrag::new(pane_id, 1, source, 3, Arc::new(vec![file]), 0);
    app.update(|cx| {
        fixture.pane.update(cx, |pane, _| {
            assert!(drop_targets_are_current(
                pane, pane_id, &drag, 0, &target, 4
            ));
            assert!(!drop_targets_are_current(
                pane,
                pane_id.wrapping_add(1),
                &drag,
                0,
                &target,
                4,
            ));
        });
    });
}

/// Symbolic links cannot be dragged around. This prevents the link from being followed simply due to a seemingly ordinary drag operation.
///
/// @author kongweiguang
#[test]
fn rejects_symbolic_link_transfer() {
    let host = HostId::new();
    let source_root = remote(&host, "/source");
    let link = entry(
        remote(&host, "/source/shortcut"),
        "shortcut",
        FileEntryKind::Symlink,
    );
    let destination = remote(&HostId::new(), "/target");

    assert_eq!(
        validate_drop_entry(&link, &source_root, &destination),
        Err(DropRejection::UnsupportedKind)
    );
}

/// The external system path can only be used to access already loaded remote or container directories. It is not possible to drag ordinary local directories into the queue for processing.
///
/// @author kongweiguang
#[test]
fn allows_external_paths_only_for_ready_remote_targets() {
    let host = HostId::new();
    let remote_target = remote(&host, "/uploads");
    let local_target = FileEndpoint::Local {
        path: PathBuf::from("uploads"),
    };

    assert!(external_drop_directory_ready(
        &remote_target,
        Some(&remote_target),
        false
    ));
    assert!(!external_drop_directory_ready(
        &remote_target,
        Some(&remote_target),
        true
    ));
    assert!(external_paths_drop_is_allowed(
        &remote_target,
        true,
        false,
        true
    ));
    assert!(!external_paths_drop_is_allowed(
        &remote_target,
        false,
        false,
        true
    ));
    assert!(!external_paths_drop_is_allowed(
        &remote_target,
        true,
        true,
        true
    ));
    assert!(!external_paths_drop_is_allowed(
        &local_target,
        true,
        false,
        true
    ));
}

/// Files on this device can be dragged between two different directories, and the transfer process is then carried out by the TransferService.
///
/// @author kongweiguang
#[test]
fn accepts_local_copy_between_distinct_directories() {
    let source_path = PathBuf::from("source");
    let source_root = FileEndpoint::Local {
        path: source_path.clone(),
    };
    let source = entry(
        FileEndpoint::Local {
            path: source_path.join("note.txt"),
        },
        "note.txt",
        FileEntryKind::File,
    );
    let target_root = FileEndpoint::Local {
        path: PathBuf::from("target"),
    };

    assert_eq!(
        validate_drop_entry(&source, &source_root, &target_root),
        Ok(("note.txt".to_owned(), TransferKind::File))
    );
}

/// Drag-and-drop within the same directory does not result in any valid copies. Avoid submitting such operations, as this can lead to conflicts or empty results.
///
/// @author kongweiguang
#[test]
fn rejects_local_copy_into_same_parent() {
    let source_root = FileEndpoint::Local {
        path: PathBuf::from("workspace"),
    };
    let source = entry(
        FileEndpoint::Local {
            path: PathBuf::from("workspace/note.txt"),
        },
        "note.txt",
        FileEntryKind::File,
    );

    assert_eq!(
        validate_drop_entry(&source, &source_root, &source_root),
        Err(DropRejection::SameParent)
    );
}

/// The local directory cannot be dragged into its own descendants. This prevents recursive copying of newly generated data as if it were source data.
///
/// @author kongweiguang
#[test]
fn rejects_local_directory_copy_into_own_descendant() {
    let source_root = FileEndpoint::Local {
        path: PathBuf::from("workspace"),
    };
    let source = entry(
        FileEndpoint::Local {
            path: PathBuf::from("workspace/archive"),
        },
        "archive",
        FileEntryKind::Directory,
    );
    let destination = FileEndpoint::Local {
        path: PathBuf::from("workspace/archive/nested"),
    };

    assert_eq!(
        validate_drop_entry(&source, &source_root, &destination),
        Err(DropRejection::TargetInsideSourceDirectory)
    );
}

/// When releasing a resource, if the source or target directory has been replaced, is still being loaded, or the list points to an old path, re-draging the resource is necessary.
///
/// @author kongweiguang
#[test]
fn rejects_stale_source_and_target_directory_snapshots() {
    let source_host = HostId::new();
    let target_host = HostId::new();
    let source = remote(&source_host, "/source");
    let target = remote(&target_host, "/target");

    assert!(drop_directory_is_current(
        &source,
        7,
        directory_snapshot(&source, 7, &source, false)
    ));
    assert!(!drop_directory_is_current(
        &source,
        7,
        directory_snapshot(&source, 8, &source, false)
    ));
    assert!(!drop_directory_is_current(
        &target,
        3,
        directory_snapshot(&target, 4, &target, false)
    ));
    assert!(!drop_directory_is_current(
        &target,
        3,
        directory_snapshot(&target, 3, &source, false)
    ));
    assert!(!drop_directory_is_current(
        &source,
        7,
        directory_snapshot(&target, 7, &target, false)
    ));
    assert!(!drop_directory_is_current(
        &target,
        3,
        directory_snapshot(&target, 3, &target, true)
    ));
}

/// Drag to retain the multiple-selected snapshots when you press the button; subsequently, switching between selections or browsing the target will not overwrite the already issued payloads.
///
/// @author kongweiguang
#[test]
fn keeps_selected_entries_frozen_while_panel_selection_changes() {
    let host = HostId::new();
    let source_root = remote(&host, "/source");
    let first = entry(
        remote(&host, "/source/first.txt"),
        "first.txt",
        FileEntryKind::File,
    );
    let second = entry(
        remote(&host, "/source/second.txt"),
        "second.txt",
        FileEntryKind::File,
    );
    let drag = FileTransferDrag::new(
        17,
        0,
        source_root,
        12,
        Arc::new(vec![first.clone(), second.clone()]),
        0,
    );
    let later_selection = Arc::new(vec![entry(
        remote(&host, "/source/later.txt"),
        "later.txt",
        FileEntryKind::File,
    )]);

    assert_eq!(drag.entries(), &[first, second]);
    assert_eq!(later_selection[0].name, "later.txt");
    assert_eq!(drag.selected_count(), 2);
}

/// If the multi-selection drag-and-drop operation fails for certain items, only the valid items will be submitted. The reason for rejection is left to the user to decide. In the case of all tasks failing, no tasks will be generated.
///
/// @author kongweiguang
#[test]
fn mixed_selection_queues_valid_items_and_preserves_failure_feedback() {
    let source_host = HostId::new();
    let target_host = HostId::new();
    let source_root = remote(&source_host, "/source");
    let valid = entry(
        remote(&source_host, "/source/report.txt"),
        "report.txt",
        FileEntryKind::File,
    );
    let rejected = entry(
        remote(&source_host, "/source/shortcut"),
        "shortcut",
        FileEntryKind::Symlink,
    );
    let drag = FileTransferDrag::new(17, 0, source_root, 1, Arc::new(vec![valid, rejected]), 0);
    let target = remote(&target_host, "/archive");

    let plan = plan_internal_drop(&drag, &target, ConflictPolicy::Rename);
    assert_eq!(plan.items.len(), 1);
    assert_eq!(plan.items[0].0, "report.txt");
    assert_eq!(plan.items[0].1.conflict_policy, ConflictPolicy::Rename);
    assert_eq!(plan.issues.len(), 1);
    assert!(plan.issues[0].contains("shortcut"));

    let rejected_only = FileTransferDrag::new(
        17,
        0,
        remote(&source_host, "/source"),
        1,
        Arc::new(vec![entry(
            remote(&source_host, "/source/shortcut"),
            "shortcut",
            FileEntryKind::Symlink,
        )]),
        0,
    );
    let failed_plan = plan_internal_drop(&rejected_only, &target, ConflictPolicy::Rename);
    assert!(failed_plan.items.is_empty());
    assert_eq!(failed_plan.issues.len(), 1);
}

/// The menu and toolbar use the same rules. Invalid entries are rejected from being added to the queue. Mixed selection modes allow retaining items that can be copied, while rejecting those with invalid reasons.
///
/// @author kongweiguang
#[test]
fn copy_plan_rejects_same_directory_and_keeps_safe_mixed_selection() {
    let host = HostId::new();
    let root = remote(&host, "/source");
    let folder = entry(
        remote(&host, "/source/folder"),
        "folder",
        FileEntryKind::Directory,
    );
    let file = entry(
        remote(&host, "/source/report.txt"),
        "report.txt",
        FileEntryKind::File,
    );
    let items = vec![folder.clone(), file.clone()];

    assert_eq!(
        copy_target_rejection(items.iter(), &root, &root),
        Some(DropRejection::SameParent)
    );
    let (same_items, same_issues) = plan_copy_entries(&items, &root, &root, ConflictPolicy::Rename);
    assert!(same_items.is_empty());
    assert_eq!(same_issues.len(), 2);

    let target = remote(&host, "/source/folder/child");
    assert_eq!(copy_target_rejection(items.iter(), &root, &target), None);
    let (valid, issues) = plan_copy_entries(&items, &root, &target, ConflictPolicy::Rename);
    assert_eq!(valid.len(), 1);
    assert_eq!(valid[0].0, "report.txt");
    assert_eq!(valid[0].1.source, file.endpoint);
    assert_eq!(issues.len(), 1);
    assert!(issues[0].contains("folder"));
}

/// When the parent directory selected for copying cannot be copied, the internal drag-and-drop operation still creates a secure sub-item. The original folded root item remains intact after being dragged out.
///
/// @author kongweiguang
#[test]
fn tree_drag_preserves_safe_child_when_selected_parent_is_rejected() {
    let host = HostId::new();
    let root = remote(&host, "/source");
    let folder = entry(
        remote(&host, "/source/folder"),
        "folder",
        FileEntryKind::Directory,
    );
    let file = entry(
        remote(&host, "/source/folder/file.txt"),
        "file.txt",
        FileEntryKind::File,
    );
    let drag = FileTransferDrag::new(17, 0, root.clone(), 1, Arc::new(vec![folder.clone()]), 1)
        .with_tree_selection(Arc::new(vec![file.clone(), folder.clone()]));
    let nested_target = remote(&host, "/source/folder/target");
    let plan = plan_internal_drop(&drag, &nested_target, ConflictPolicy::Rename);
    assert_eq!(plan.items.len(), 1);
    assert_eq!(plan.items[0].1.source, file.endpoint);
    assert_eq!(plan.issues.len(), 1);
    assert_eq!(plan.included_descendants, 0);
    assert_eq!(drag.entries(), &[folder]);
    assert_eq!(drag.selected_count(), 2);

    let other_target = remote(&HostId::new(), "/target");
    let covered_plan = plan_internal_drop(&drag, &other_target, ConflictPolicy::Rename);
    assert_eq!(covered_plan.items.len(), 1);
    assert_eq!(covered_plan.included_descendants, 1);
    assert!(covered_plan.issues.is_empty());
}
