//! Session log private lifecycle boundary testing; detailed information can be found in the `tests/support` directory.
//!
//! @author kongweiguang

use std::{
    fs,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use kerminal_application::sessions::logging::SessionLogState;
use kerminal_domain::identity::SessionId;
use uuid::Uuid;

use super::{
    COMPLETED_STATE_LIMIT, CompletedStates, Recording, RecordingControl, SessionLogStore,
    WriterFinishGuard,
};
use kerminal_storage::storage::StorageCoordinator;

/// Each use case uses a randomly configured root, without touching the user's official log directory.
struct TestRoot(PathBuf);

impl TestRoot {
    /// Create a directory that is only accessible by the current use case, ensuring that the writer does not access real user data.
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "kerminal-session-log-unit-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&path).expect("create isolated test root");
        Self(path)
    }

    /// Returns the root path of the configuration specific to the current use case.
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TestRoot {
    /// Only the directories generated randomly during testing and the synthetic logs will be deleted.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Construct a writer that can be released by tests, ensuring stable coverage of deadline timeouts without relying on disk latency.
fn blocked_recording(recording_id: u64) -> (Arc<Recording>, mpsc::Sender<()>) {
    let (release_sender, release_receiver) = mpsc::channel();
    let (sender, _receiver) = mpsc::sync_channel(1);
    let mut state = SessionLogState::inactive();
    state.active = true;
    state.path = Some("synthetic-log-path".to_owned());
    let recording = Arc::new(Recording {
        recording_id,
        clock: None,
        control: Mutex::new(RecordingControl {
            state,
            next_sequence: Some(8),
            sender: Some(sender),
        }),
        worker: Mutex::new(None),
        finished: (Mutex::new(false), Condvar::new()),
    });
    let worker_recording = Arc::clone(&recording);
    let worker = thread::spawn(move || {
        let _finish_guard = WriterFinishGuard(worker_recording);
        let _ = release_receiver.recv_timeout(Duration::from_secs(10));
    });
    *recording.worker.lock().expect("worker lock") = Some(worker);
    (recording, release_sender)
}

/// Create a synthetic recording that does not start background threads, to overwrite the completion of the previous generation’s race condition.
fn synthetic_recording(recording_id: u64, state: SessionLogState) -> Arc<Recording> {
    Arc::new(Recording {
        recording_id,
        clock: None,
        control: Mutex::new(RecordingControl {
            state,
            next_sequence: None,
            sender: None,
        }),
        worker: Mutex::new(None),
        finished: (Mutex::new(false), Condvar::new()),
    })
}

/// Construct the minimum possible final state DTO. Avoid using any real user data or credentials during testing.
fn terminal_state(path: String) -> SessionLogState {
    SessionLogState {
        active: false,
        path: Some(path),
        started_at: Some("2026-10-16T00:00:00Z".to_owned()),
        bytes_written: 64,
        format: Default::default(),
        truncated: false,
        first_missing_sequence: None,
        failure_reason: None,
    }
}

/// After the timeout, keep the active table records and JoinHandle. The cleanup must be performed only after a real join is completed during the second cleanup step.
#[test]
fn timeout_keeps_recording_for_retry_and_join() {
    let root = TestRoot::new();
    let store = SessionLogStore::open(StorageCoordinator::new(root.path().to_path_buf()))
        .expect("open isolated store");
    let session_id = SessionId::parse("session-finish-retry").expect("parse session id");
    let (recording, release_worker) = blocked_recording(1);
    store
        .inner
        .recordings
        .lock()
        .expect("recording lock")
        .insert(session_id.clone(), recording.clone());

    let first_finish =
        store.remove_and_finish(&session_id, Instant::now() + Duration::from_millis(10));
    assert!(first_finish.is_err());
    let retained = store
        .recording(&session_id)
        .expect("lookup after timeout")
        .expect("timeout must keep the recording");
    assert!(retained.worker.lock().expect("worker lock").is_some());
    assert!(
        retained
            .control
            .lock()
            .expect("control lock")
            .sender
            .is_none()
    );

    release_worker.send(()).expect("release blocked writer");
    let final_state = store
        .remove_and_finish(&session_id, Instant::now() + Duration::from_secs(1))
        .expect("retry writer join")
        .expect("recording is still registered");
    assert!(!final_state.active);
    assert!(
        store
            .recording(&session_id)
            .expect("lookup after join")
            .is_none()
    );
    assert_eq!(
        store
            .completed_state(&session_id)
            .expect("completed-state lock")
            .expect("completed receipt after join")
            .path
            .as_deref(),
        Some("synthetic-log-path")
    );
}

/// When the application closes, all senders should be closed first. If the first writer still times out, it should continue to attempt and retain all pending join handles.
#[test]
fn shutdown_closes_every_sender_and_retries_remaining_workers() {
    let root = TestRoot::new();
    let store = SessionLogStore::open(StorageCoordinator::new(root.path().to_path_buf()))
        .expect("open isolated store");
    let first_id = SessionId::parse("session-shutdown-a").expect("parse first session id");
    let second_id = SessionId::parse("session-shutdown-b").expect("parse second session id");
    let (first, release_first) = blocked_recording(1);
    let (second, release_second) = blocked_recording(2);
    {
        let mut recordings = store.inner.recordings.lock().expect("recording lock");
        recordings.insert(first_id.clone(), first.clone());
        recordings.insert(second_id.clone(), second.clone());
    }

    let first_shutdown = store.shutdown_sync(Instant::now() + Duration::from_millis(10));
    assert!(first_shutdown.is_err());
    for recording in [&first, &second] {
        assert!(
            recording
                .control
                .lock()
                .expect("control lock")
                .sender
                .is_none(),
            "shutdown must close all output senders before waiting"
        );
        assert!(
            recording.worker.lock().expect("worker lock").is_some(),
            "timed out workers must remain joinable"
        );
    }

    release_first.send(()).expect("release first writer");
    release_second.send(()).expect("release second writer");
    store
        .shutdown_sync(Instant::now() + Duration::from_secs(1))
        .expect("retry and join every writer");
    assert!(
        store
            .recording(&first_id)
            .expect("lookup first session")
            .is_none()
    );
    assert!(
        store
            .recording(&second_id)
            .expect("lookup second session")
            .is_none()
    );
    assert!(
        store
            .completed_state(&first_id)
            .expect("first completion lock")
            .is_some()
    );
    assert!(
        store
            .completed_state(&second_id)
            .expect("second completion lock")
            .is_some()
    );
}

/// The cache only retains the last 128 sessions. Sessions from older generations are not allowed to overwrite those same sessions with new states.
#[test]
fn completed_state_cache_is_bounded_and_rejects_stale_generation() {
    let mut completed = CompletedStates::default();
    let mut oldest = None;
    let mut newest = None;
    for index in 0..=COMPLETED_STATE_LIMIT {
        let session_id = SessionId::parse(&format!("session-cache-{index}"))
            .expect("parse synthetic session id");
        if index == 0 {
            oldest = Some(session_id.clone());
        }
        if index == COMPLETED_STATE_LIMIT {
            newest = Some(session_id.clone());
        }
        completed.remember(
            session_id,
            index as u64 + 1,
            terminal_state(format!("synthetic-path-{index}")),
        );
    }

    assert_eq!(completed.states.len(), COMPLETED_STATE_LIMIT);
    assert!(completed.get(&oldest.expect("oldest session")).is_none());
    let newest = newest.expect("newest session");
    let latest_path = completed
        .get(&newest)
        .expect("newest completion remains cached")
        .path;
    completed.remember(
        newest.clone(),
        1,
        terminal_state("stale-generation-path".to_owned()),
    );
    assert_eq!(
        completed.get(&newest).and_then(|state| state.path),
        latest_path
    );
    assert_eq!(completed.order.len(), COMPLETED_STATE_LIMIT);
}

/// When the old recorder is still active, it becomes impossible to remove newly recorded sessions or publish notifications related to old sessions.
#[test]
fn stale_completion_cannot_replace_new_active_recording() {
    let root = TestRoot::new();
    let store = SessionLogStore::open(StorageCoordinator::new(root.path().to_path_buf()))
        .expect("open isolated store");
    let session_id = SessionId::parse("session-stale-generation").expect("parse session id");
    let mut active_state = terminal_state("new-active-path".to_owned());
    active_state.active = true;
    let current = synthetic_recording(2, active_state);
    let stale = synthetic_recording(1, terminal_state("old-completed-path".to_owned()));
    store
        .inner
        .recordings
        .lock()
        .expect("recording lock")
        .insert(session_id.clone(), current.clone());

    store
        .publish_completed_state(
            &session_id,
            &stale,
            terminal_state("old-completed-path".to_owned()),
        )
        .expect("ignore stale completion");

    let registered = store
        .recording(&session_id)
        .expect("recording lookup")
        .expect("new recording remains registered");
    assert_eq!(registered.recording_id, current.recording_id);
    assert!(
        store
            .completed_state(&session_id)
            .expect("completed-state lookup")
            .is_none()
    );
}

/// The output from the export terminal must be masked, persisted to disk, and displayed in the recording list. Active recordings cannot be deleted, and any attempts to bypass the designated paths are prohibited.
///
/// @author kongweiguang
#[test]
fn export_list_and_delete_records_enforce_active_and_path_guards() {
    use kerminal_application::sessions::logging::{
        SessionLogExportRequest, SessionLogFormat, SessionLogStartRequest,
    };
    use tokio_util::sync::CancellationToken;

    let root = TestRoot::new();
    let store = SessionLogStore::open(StorageCoordinator::new(root.path().to_path_buf()))
        .expect("open isolated store");
    let session_id = SessionId::parse("session-export-list").expect("parse session id");

    let exported = store
        .export_snapshot_sync(
            CancellationToken::new(),
            SessionLogExportRequest {
                session_id: session_id.clone(),
                title: "prod-web".to_owned(),
                shell: "ssh".to_owned(),
                cwd: Some("/srv/app".to_owned()),
                content: "Authorization: Bearer super-secret-token\ndf -h\n".to_owned(),
            },
        )
        .expect("export snapshot");
    assert!(exported.exported);
    assert_eq!(exported.title.as_deref(), Some("prod-web"));
    assert_eq!(exported.format, SessionLogFormat::PlainText);
    let body = fs::read_to_string(&exported.path).expect("read exported file");
    assert!(!body.contains("super-secret-token"));
    assert!(body.contains("df -h"));

    let active_state = store
        .start_sync(
            CancellationToken::new(),
            SessionLogStartRequest {
                session_id: session_id.clone(),
                title: Some("172.16.40.21 (root)".to_owned()),
                shell: "bash".to_owned(),
                cwd: None,
                format: SessionLogFormat::AsciicastV2,
                initial_size: None,
            },
        )
        .expect("start active recording");
    let active_file_name = PathBuf::from(active_state.path.expect("active path"))
        .file_name()
        .expect("active filename")
        .to_string_lossy()
        .into_owned();

    let records = store
        .list_records_sync(CancellationToken::new())
        .expect("list records");
    assert_eq!(records.len(), 2);
    assert!(records[0].active);
    assert_eq!(records[0].file_name, active_file_name);
    assert_eq!(records[0].title.as_deref(), Some("172.16.40.21 (root)"));
    assert_eq!(records[0].active_session_id, Some(session_id.clone()));
    assert!(!records[1].active);
    assert_eq!(records[1].file_name, exported.file_name);
    assert_eq!(records[1].title.as_deref(), Some("prod-web"));

    // The files that are currently being recorded must be stopped before they are deleted. Additionally, any attempts to access these files via certain paths will be rejected.
    assert!(
        store
            .delete_record_sync(CancellationToken::new(), active_file_name.clone())
            .is_err()
    );
    assert!(
        store
            .delete_record_sync(CancellationToken::new(), "../escape.log".to_owned())
            .is_err()
    );

    store
        .delete_record_sync(CancellationToken::new(), exported.file_name.clone())
        .expect("delete exported snapshot");
    assert!(!PathBuf::from(&exported.path).exists());

    let _ = store
        .stop_sync(
            CancellationToken::new(),
            session_id,
            Instant::now() + Duration::from_secs(5),
            true,
        )
        .expect("stop active recording");
    store
        .delete_record_sync(CancellationToken::new(), active_file_name)
        .expect("delete stopped recording");
    assert!(
        store
            .list_records_sync(CancellationToken::new())
            .expect("list empty records")
            .is_empty()
    );
}
