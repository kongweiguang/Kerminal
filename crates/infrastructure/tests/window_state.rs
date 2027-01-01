//! Current-format, read-only recovery, and CAS contract tests for native window state.
//!
//! @author kongweiguang

use std::fs;

use kerminal_application::platform::window_state::{
    HostNavigationWindowState, WindowRect, WindowStateLoad, WindowStateRepository,
    WindowStateSnapshot, WindowStateSource, WindowStateUnavailableReason,
};
use kerminal_infrastructure::{
    platform::window_state::WindowStateStore, storage::StorageCoordinator,
};
use tempfile::TempDir;

/// Uses synthetic geometry spanning primary display boundaries to cover negative coordinates and maximized restore state.
fn snapshot() -> WindowStateSnapshot {
    WindowStateSnapshot {
        normal_bounds: WindowRect {
            x: -1280,
            y: 96,
            width: 1440,
            height: 900,
        },
        maximized: true,
        fullscreen: false,
        host_navigation: None,
    }
}

/// The adapter is bound only to the current temporary root; legacy Tauri paths are no longer input to the normal reader.
///
/// @author kongweiguang
fn store(root: &TempDir) -> WindowStateStore {
    WindowStateStore::new(StorageCoordinator::new(root.path()))
}

/// Writes the current format and reads it back at the same revision, verifying the seam between the file adapter and application CAS is closed.
///
/// @author kongweiguang
#[tokio::test]
async fn current_file_round_trips_through_atomic_store() {
    let root = tempfile::tempdir().expect("temporary window state root");
    let store = store(&root);

    let first_revision = store
        .compare_and_swap(None, snapshot())
        .await
        .expect("first state write");
    let loaded = store.load().await.expect("state load");

    assert_eq!(first_revision, 1);
    assert_eq!(
        loaded,
        WindowStateLoad::Restored {
            snapshot: snapshot(),
            revision: Some(1),
            source: WindowStateSource::Current,
        }
    );
}

/// Sidebar state shares a revision with window geometry so expanded identities and scroll offset are fully restored after restart.
/// @author kongweiguang
#[tokio::test]
async fn host_navigation_round_trips_with_window_geometry() {
    let root = tempfile::tempdir().expect("temporary window state root");
    let store = store(&root);
    let mut state = snapshot();
    state.host_navigation = Some(HostNavigationWindowState {
        expanded_group_ids: (0..1000)
            .map(|number| format!("00000000-0000-0000-0000-{number:012}"))
            .collect(),
        scroll_offset: -240,
    });
    store
        .compare_and_swap(None, state.clone())
        .await
        .expect("save state");
    assert_eq!(
        store.load().await.expect("reload state"),
        WindowStateLoad::Restored {
            snapshot: state,
            revision: Some(1),
            source: WindowStateSource::Current,
        }
    );
}

/// Oversized sidebar data is rejected, keeping already-saved window state readable by the bounded reader.
/// @author kongweiguang
#[tokio::test]
async fn oversized_navigation_preserves_the_previous_file() {
    let root = tempfile::tempdir().expect("temporary window state root");
    let store = store(&root);
    store
        .compare_and_swap(None, snapshot())
        .await
        .expect("initial state");
    let mut oversized = snapshot();
    oversized.host_navigation = Some(HostNavigationWindowState {
        expanded_group_ids: vec!["a".repeat(16 * 1024 * 1024)],
        scroll_offset: 0,
    });
    assert!(store.compare_and_swap(Some(1), oversized).await.is_err());
    assert_eq!(
        store.load().await.expect("previous state remains readable"),
        WindowStateLoad::Restored {
            snapshot: snapshot(),
            revision: Some(1),
            source: WindowStateSource::Current,
        }
    );
}

/// A missing current file never falls back to legacy state; even with complete legacy content it stays Missing and leaves original bytes untouched.
///
/// @author kongweiguang
#[tokio::test]
async fn missing_current_state_does_not_import_legacy_data() {
    let root = tempfile::tempdir().expect("temporary window state root");
    let legacy_path = root.path().join("legacy-window-state.json");
    let legacy_bytes = br#"{"main":{"width":1440,"height":900,"x":0,"y":0,"prev_x":-1280,"prev_y":96,"maximized":true,"visible":true,"decorated":true,"fullscreen":false}}"#;
    fs::write(&legacy_path, legacy_bytes).expect("write synthetic legacy state");
    let store = store(&root);

    let loaded = store.load().await.expect("current state load");

    assert_eq!(loaded, WindowStateLoad::Missing);
    assert_eq!(
        fs::read(legacy_path).expect("read legacy state"),
        legacy_bytes
    );
    assert!(!store.state_file().exists());
}

/// A corrupt current file keeps its original bytes; legacy data cannot bypass recovery failure to overwrite it.
///
/// @author kongweiguang
#[tokio::test]
async fn corrupt_current_state_is_readonly_and_does_not_fall_back() {
    let root = tempfile::tempdir().expect("temporary window state root");
    let legacy_path = root.path().join("legacy-window-state.json");
    fs::write(
        &legacy_path,
        br#"{"main":{"width":1440,"height":900,"x":0,"y":0,"maximized":false}}"#,
    )
    .expect("write synthetic legacy state");
    let current_path = root.path().join("window-state.json");
    let original = b"{broken window state";
    fs::write(&current_path, original).expect("write corrupt current state");
    let store = store(&root);

    let loaded = store
        .load()
        .await
        .expect("unavailable state is not startup failure");
    let write = store.compare_and_swap(None, snapshot()).await;

    assert_eq!(
        loaded,
        WindowStateLoad::Unavailable {
            reason: WindowStateUnavailableReason::Corrupt,
        }
    );
    assert!(write.is_err());
    assert_eq!(
        fs::read(current_path).expect("read preserved state"),
        original
    );
}

/// Future versions are rejected by minimal envelope first; extra fields must not be misclassified as current-format corruption or overwritten.
///
/// @author kongweiguang
#[tokio::test]
async fn future_schema_with_extra_fields_is_preserved() {
    let root = tempfile::tempdir().expect("temporary window state root");
    let current_path = root.path().join("window-state.json");
    let original = br#"{"schema_version":9,"revision":4,"state":{"normal_bounds":{"x":0,"y":0,"width":1200,"height":800},"maximized":false,"fullscreen":false,"future_field":true},"next":true}"#;
    fs::write(&current_path, original).expect("write future state");
    let store = store(&root);

    let loaded = store
        .load()
        .await
        .expect("future version is a visible state");
    let write = store.compare_and_swap(Some(4), snapshot()).await;

    assert_eq!(
        loaded,
        WindowStateLoad::Unavailable {
            reason: WindowStateUnavailableReason::UnsupportedSchemaVersion(9),
        }
    );
    assert!(write.is_err());
    assert_eq!(
        fs::read(current_path).expect("read preserved state"),
        original
    );
}

/// An existing revision must match the caller's snapshot, rejecting stale window positions after another instance commits first.
///
/// @author kongweiguang
#[tokio::test]
async fn compare_and_swap_rejects_stale_revision() {
    let root = tempfile::tempdir().expect("temporary window state root");
    let store = store(&root);
    store
        .compare_and_swap(None, snapshot())
        .await
        .expect("initial state write");

    let stale_write = store.compare_and_swap(None, snapshot()).await;

    assert!(stale_write.is_err());
    assert!(matches!(
        store.load().await.expect("state load"),
        WindowStateLoad::Restored {
            revision: Some(1),
            ..
        }
    ));
}
