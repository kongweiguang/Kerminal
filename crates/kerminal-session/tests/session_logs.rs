//! Integrated testing of the real files, cancels, masking, and truncation of SessionLogStore.
//!
//! All records are generated using artificially synthesized text, with a randomly assigned root directory. User directories are not used for storing any data.
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use kerminal_application::{
    AppError,
    sessions::logging::{
        OutputRecordResult, SessionLogFailureReason, SessionLogFormat, SessionLogService,
        SessionLogStartRequest, SessionLogState, SessionOutputRecorder,
    },
};
use kerminal_domain::{identity::SessionId, sessions::TerminalSize};
use kerminal_session::session_logs::{SessionLogStore, read_asciicast};
use kerminal_storage::storage::StorageCoordinator;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Each test uses a random data root to prevent accidental access to the official `~/.kerminal/logs` parameter.
struct TestRoot(PathBuf);

impl TestRoot {
    /// Create a temporary directory for testing purposes. The name of this directory should not contain any words related to secrets or user data.
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "kerminal-session-log-test-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&path).expect("创建隔离测试根目录");
        Self(path)
    }

    /// Returns the root path of the unique data for the current test.
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestRoot {
    /// Only the current temporary directory and its log files are cleaned up.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Create a session log service, ensuring that the recorder can inject hooks into the SessionManager.
fn test_service(root: &TestRoot) -> (SessionLogService, Arc<SessionLogStore>) {
    let storage = StorageCoordinator::new(root.path().to_path_buf());
    let store = Arc::new(SessionLogStore::open(storage).expect("打开临时日志 adapter"));
    (SessionLogService::new(store.clone()), store)
}

/// Poll the status changes of writers, to avoid blocking the thread scheduling process due to fixed sleep periods used for testing purposes.
async fn wait_for_log_state(
    service: &SessionLogService,
    session_id: &SessionId,
    matches: impl Fn(&SessionLogState) -> bool,
) -> SessionLogState {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let state = service
            .state(CancellationToken::new(), session_id.clone())
            .await
            .expect("query writer state");
        if matches(&state) {
            return state;
        }
        assert!(
            Instant::now() < deadline,
            "writer state transition timed out"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Create log startup requests that contain only artificial shell metadata, while maintaining the default behavior of treating old calls as plain text.
fn start_request(session_id: SessionId) -> SessionLogStartRequest {
    SessionLogStartRequest {
        session_id,
        title: None,
        shell: "powershell.exe".to_owned(),
        cwd: Some("C:\\fixture\\workspace".to_owned()),
        format: Default::default(),
        initial_size: None,
    }
}

/// The verification process only records the original bytes after the “start” command, ensures compatibility with older header formats and file names, and retains the “stop” acknowledgment. Paths are sorted based on their components, ensuring compatibility with Windows file system conventions.
///
/// @author kongweiguang
#[tokio::test]
async fn records_new_raw_output_with_legacy_header_and_redaction() {
    let root = TestRoot::new();
    let (service, store) = test_service(&root);
    let session_id = SessionId::parse("session-1234567890").expect("parse test id");
    let request = start_request(session_id.clone());
    let started = service
        .start(CancellationToken::new(), request.clone())
        .await
        .expect("start recording");
    assert!(started.active);
    let log_path = Path::new(started.path.as_deref().expect("started log path"));
    assert_eq!(
        log_path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str()),
        Some("sessions")
    );
    assert_eq!(
        log_path
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .and_then(|name| name.to_str()),
        Some("logs")
    );
    assert!(
        log_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("session-"))
    );
    assert!(
        started
            .path
            .as_deref()
            .unwrap()
            .ends_with("-session12345.log")
    );
    assert_eq!(
        service
            .start(CancellationToken::new(), request)
            .await
            .expect("idempotent start")
            .path,
        started.path
    );

    assert_eq!(
        store.try_record_output(&session_id, 41, b"TOKEN=split-"),
        OutputRecordResult::Queued
    );
    assert_eq!(
        store.try_record_output(
            &session_id,
            42,
            b"secret-value\nBearer abcdefghijklmnopqrstuvwxyz\n"
        ),
        OutputRecordResult::Queued
    );
    assert_eq!(
        store.try_record_output(
            &session_id,
            43,
            b"sk-abcdefghijklmnopqrstuv\npassword='second-secret'\n"
        ),
        OutputRecordResult::Queued
    );

    let stopped = service
        .stop(CancellationToken::new(), session_id.clone())
        .await
        .expect("flush and stop");
    assert!(!stopped.active);
    assert!(!stopped.truncated);
    assert!(stopped.bytes_written > 0);
    let path = PathBuf::from(stopped.path.clone().expect("final file path"));
    let contents = fs::read_to_string(path).expect("read final log");
    assert!(contents.starts_with("Kerminal session log\nsession_id: session-1234567890\n"));
    assert!(contents.contains("TOKEN=[已脱敏]"));
    assert!(contents.contains("Bearer [已脱敏]"));
    assert!(contents.contains("[已脱敏:api-key]"));
    assert!(contents.contains("password=[已脱敏]"));
    for secret in [
        "split-secret-value",
        "abcdefghijklmnopqrstuvwxyz",
        "abcdefghijklmnopqrstuv",
        "second-secret",
    ] {
        assert!(!contents.contains(secret), "log must not contain {secret}");
    }

    let inactive = service
        .state(CancellationToken::new(), session_id)
        .await
        .expect("state after successful stop");
    assert_eq!(inactive, stopped);
    let json = serde_json::to_value(inactive).expect("serialize old state shape");
    assert_eq!(
        json,
        serde_json::json!({
            "active": false,
            "path": stopped.path,
            "startedAt": stopped.started_at,
            "bytesWritten": stopped.bytes_written
        })
    );
}

/// After verifying that the terminal’s lifecycle is automatically terminated upon recording, the state still returns a complete confirmation message indicating successful flushing.
#[tokio::test]
async fn automatic_session_finish_retains_completed_receipt() {
    let root = TestRoot::new();
    let (service, store) = test_service(&root);
    let session_id = SessionId::parse("session-auto-finish").expect("parse session id");
    service
        .start(CancellationToken::new(), start_request(session_id.clone()))
        .await
        .expect("start recording");
    assert_eq!(
        store.try_record_output(&session_id, 1, b"finished output\n"),
        OutputRecordResult::Queued
    );

    let finished = store
        .finish_session(&session_id, Instant::now() + Duration::from_secs(3))
        .await
        .expect("session close flushes recording");
    assert!(!finished.active);
    assert!(!finished.truncated);
    assert!(finished.path.is_some());
    assert!(finished.started_at.is_some());
    assert!(finished.bytes_written > 0);

    let queried = service
        .state(CancellationToken::new(), session_id)
        .await
        .expect("query completed receipt after automatic close");
    assert_eq!(queried, finished);
    let log = fs::read_to_string(finished.path.expect("completed path"))
        .expect("read flushed terminal log");
    assert!(log.contains("finished output"));
}

/// After the new recording is released, it should be prioritized to return to the active state. Additionally, it should replace the old completion receipts from the same session.
#[tokio::test]
async fn successful_new_start_replaces_completed_receipt() {
    let root = TestRoot::new();
    let (service, _store) = test_service(&root);
    let session_id = SessionId::parse("session-restart-log").expect("parse session id");
    let first_start = service
        .start(CancellationToken::new(), start_request(session_id.clone()))
        .await
        .expect("start first recording");
    let first_finished = service
        .stop(CancellationToken::new(), session_id.clone())
        .await
        .expect("finish first recording");
    assert_eq!(first_start.path, first_finished.path);
    assert_eq!(
        service
            .state(CancellationToken::new(), session_id.clone())
            .await
            .expect("read first completion")
            .path,
        first_finished.path
    );

    let second_start = service
        .start(CancellationToken::new(), start_request(session_id.clone()))
        .await
        .expect("start replacement recording");
    assert!(second_start.active);
    assert_ne!(second_start.path, first_finished.path);
    assert_eq!(
        service
            .state(CancellationToken::new(), session_id.clone())
            .await
            .expect("active state takes precedence over old completion"),
        second_start
    );

    let second_finished = service
        .stop(CancellationToken::new(), session_id.clone())
        .await
        .expect("finish replacement recording");
    assert_eq!(
        service
            .state(CancellationToken::new(), session_id)
            .await
            .expect("read replacement completion")
            .path,
        second_finished.path
    );
}

/// When verifying that Chinese UTF-8 characters are split into two chunks by the PTY reader, it is necessary to merge the original bytes before decoding. The state fields are covered by the lifecycle use cases. In this example, it is sufficient for the recorder to be successfully started.
///
/// @author kongweiguang
#[tokio::test]
async fn preserves_utf8_characters_fragmented_across_reader_chunks() {
    let root = TestRoot::new();
    let (service, store) = test_service(&root);
    let session_id = SessionId::parse("session-utf8-fragment").expect("parse test id");
    service
        .start(CancellationToken::new(), start_request(session_id.clone()))
        .await
        .expect("start recording");
    let output = "中文输出 TOKEN=utf8-fragment-fixture\n";
    let bytes = output.as_bytes();
    let split_at = 4;

    assert_eq!(
        store.try_record_output(&session_id, 51, &bytes[..split_at]),
        OutputRecordResult::Queued
    );
    assert_eq!(
        store.try_record_output(&session_id, 52, &bytes[split_at..]),
        OutputRecordResult::Queued
    );
    let stopped = service
        .stop(CancellationToken::new(), session_id)
        .await
        .expect("flush fragmented UTF-8 output");

    let contents =
        fs::read_to_string(stopped.path.expect("final log path")).expect("read final log");
    assert!(contents.contains("中文输出"));
    assert!(!contents.contains('�'));
    assert!(!contents.contains("utf8-fragment-fixture"));
}

/// Keep the individual byte boundaries of each PTY sequence intact, to avoid issues with merging data from different lines, which could lead to incorrect sequence numbers being reported.
#[tokio::test]
async fn reports_first_unwritten_sequence_after_prior_line_prefixes_are_flushed() {
    let root = TestRoot::new();
    let (service, store) = test_service(&root);
    let session_id = SessionId::parse("session-sequence-boundary").expect("parse test id");
    let started = service
        .start(CancellationToken::new(), start_request(session_id.clone()))
        .await
        .expect("start recording");

    assert_eq!(
        store.try_record_output(&session_id, 10, b"first line\npartial-from-first"),
        OutputRecordResult::Queued
    );
    let first_flush = wait_for_log_state(&service, &session_id, |state| {
        state.bytes_written > started.bytes_written
    })
    .await;
    assert_eq!(
        store.try_record_output(&session_id, 11, b"completes-tail\npartial-from-second"),
        OutputRecordResult::Queued
    );
    wait_for_log_state(&service, &session_id, |state| {
        state.bytes_written > first_flush.bytes_written
    })
    .await;

    assert_eq!(
        store.try_record_output(&session_id, 12, &vec![b'a'; 40 * 1024]),
        OutputRecordResult::Queued
    );
    assert_eq!(
        store.try_record_output(&session_id, 13, &vec![b'b'; 30 * 1024]),
        OutputRecordResult::Queued
    );
    let failed = wait_for_log_state(&service, &session_id, |state| state.truncated).await;

    assert_eq!(failed.first_missing_sequence, Some(11));
    assert_eq!(
        failed.failure_reason,
        Some(SessionLogFailureReason::RedactionSafetyLimit)
    );
    assert!(
        service
            .stop(CancellationToken::new(), session_id)
            .await
            .is_err()
    );
}

/// If the serial number of the raw reader is invalid, the logging process will be interrupted, and the system will explicitly report the first invalid serial number during status verification.
#[tokio::test]
async fn sequence_gap_is_reported_as_truncated_and_never_silently_skipped() {
    let root = TestRoot::new();
    let (service, store) = test_service(&root);
    let session_id = SessionId::parse("session-gap").expect("parse test id");
    service
        .start(CancellationToken::new(), start_request(session_id.clone()))
        .await
        .expect("start recording");
    assert_eq!(
        store.try_record_output(&session_id, 1, b"first\n"),
        OutputRecordResult::Queued
    );
    assert_eq!(
        store.try_record_output(&session_id, 3, b"missing second\n"),
        OutputRecordResult::Failed {
            first_missing_sequence: 2,
            reason: SessionLogFailureReason::SequenceGap,
        }
    );
    let stop_error = service
        .stop(CancellationToken::new(), session_id.clone())
        .await
        .expect_err("truncated writer must report IO failure");
    assert!(matches!(stop_error, AppError::Infrastructure { .. }));
    let state = service
        .state(CancellationToken::new(), session_id)
        .await
        .expect("read failed-state diagnostic");
    assert!(!state.active);
    assert!(state.truncated);
    assert_eq!(state.first_missing_sequence, Some(2));
    assert_eq!(
        state.failure_reason,
        Some(SessionLogFailureReason::SequenceGap)
    );
}

/// The cancellation takes effect before the log files are released. No empty files will be created, and no active recorders will remain.
#[tokio::test]
async fn cancelled_start_does_not_publish_a_log_file() {
    let root = TestRoot::new();
    let (service, _store) = test_service(&root);
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let result = service
        .start(
            cancellation,
            start_request(SessionId::parse("session-cancelled").expect("parse test id")),
        )
        .await;
    assert!(matches!(result, Err(AppError::Cancelled { .. })));
    let files = fs::read_dir(root.path().join("logs/sessions"))
        .expect("read isolated session logs")
        .count();
    assert_eq!(files, 0);
}

/// The verification application uses a hook to close the writer within the specified deadline. It also masks any unprocessed data at the end of the output, before flushing it out.
#[tokio::test]
async fn shutdown_flushes_partial_output_before_deadline() {
    let root = TestRoot::new();
    let (service, store) = test_service(&root);
    let session_id = SessionId::parse("session-shutdown").expect("parse test id");
    let started = service
        .start(CancellationToken::new(), start_request(session_id.clone()))
        .await
        .expect("start recording");
    assert_eq!(
        store.try_record_output(&session_id, 7, b"TOKEN=shutdown-secret"),
        OutputRecordResult::Queued
    );
    store
        .shutdown_until(Instant::now() + Duration::from_secs(5))
        .await
        .expect("shutdown recorder before deadline");
    let path = PathBuf::from(started.path.expect("started file path"));
    let contents = fs::read_to_string(path).expect("read shutdown log");
    assert!(contents.contains("TOKEN=[已脱敏]"));
    assert!(!contents.contains("shutdown-secret"));
}

/// Verified that the Unix log directory and individual files are not affected by the umask setting.
#[cfg(unix)]
#[test]
fn log_directory_and_files_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let root = TestRoot::new();
    let storage = StorageCoordinator::new(root.path().to_path_buf());
    let store = SessionLogStore::open(storage).expect("open isolated store");
    let session_id = SessionId::parse("session-permissions").expect("parse id");
    let request = start_request(session_id);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("create runtime");
    let state = runtime
        .block_on(
            SessionLogService::new(Arc::new(store.clone()))
                .start(CancellationToken::new(), request),
        )
        .expect("start log");
    let directory = root.path().join("logs/sessions");
    assert_eq!(
        fs::metadata(&directory)
            .expect("directory metadata")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(state.path.unwrap())
            .expect("file metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

/// The serialization of verification failure logs only includes a clear diagnostic field for troubleshooting purposes, while retaining the default text format.
#[test]
fn failed_state_serializes_reason_in_camel_case() {
    let state = SessionLogState {
        active: false,
        path: Some("synthetic-log-path".to_owned()),
        started_at: Some("1700000000".to_owned()),
        bytes_written: 42,
        format: Default::default(),
        truncated: true,
        first_missing_sequence: Some(9),
        failure_reason: Some(SessionLogFailureReason::RedactionSafetyLimit),
    };
    let value: Value = serde_json::to_value(state).expect("serialize failure state");
    assert_eq!(value["failureReason"], "redactionSafetyLimit");
}

/// Verified that the v2 files use actual dimensions and timestamps when being added to the queue. Additionally, all data is masked across blocks, complete rows, and the end of the file.
#[tokio::test]
async fn asciicast_records_sanitized_output_with_monotonic_capture_times() {
    let root = TestRoot::new();
    let (service, store) = test_service(&root);
    let session_id = SessionId::parse("session-cast-output").expect("parse session id");
    let mut request = start_request(session_id.clone());
    request.format = SessionLogFormat::AsciicastV2;
    request.initial_size = Some(TerminalSize::new(132, 43, 0, 0).expect("valid size"));
    request.shell = "TOKEN=private-shell".to_owned();
    let before_start = Instant::now();
    let started = service
        .start(CancellationToken::new(), request)
        .await
        .expect("start cast recording");
    assert_eq!(started.format, SessionLogFormat::AsciicastV2);
    assert_eq!(
        serde_json::to_value(&started).expect("serialize cast state")["format"],
        "asciicastV2"
    );
    let path = PathBuf::from(started.path.clone().expect("cast path"));
    assert_eq!(
        path.extension().and_then(|value| value.to_str()),
        Some("cast")
    );

    let first = "\u{1b}[32m中文 TOKEN=split-secret\n".as_bytes();
    assert_eq!(
        store.try_record_output(&session_id, 10, &first[..7]),
        OutputRecordResult::Queued
    );
    assert_eq!(
        store.try_record_output(&session_id, 11, &first[7..]),
        OutputRecordResult::Queued
    );
    wait_for_log_state(&service, &session_id, |state| {
        state.bytes_written > started.bytes_written
    })
    .await;
    assert_eq!(
        store.try_record_output(&session_id, 12, b"Bearer abcdefghijklmnopqrstuvwxyz\n"),
        OutputRecordResult::Queued
    );
    assert_eq!(
        store.try_record_output(&session_id, 13, b"password=tail-secret"),
        OutputRecordResult::Queued
    );
    let after_last_output = before_start.elapsed();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let stopped = service
        .stop(CancellationToken::new(), session_id)
        .await
        .expect("flush cast output");
    assert_eq!(stopped.format, SessionLogFormat::AsciicastV2);
    assert!(!stopped.truncated);
    let raw = fs::read_to_string(&path).expect("read cast file");
    assert_eq!(stopped.bytes_written, raw.len() as u64);
    for secret in [
        "private-shell",
        "split-secret",
        "abcdefghijklmnopqrstuvwxyz",
        "tail-secret",
    ] {
        assert!(!raw.contains(secret), "cast must not contain {secret}");
    }
    let lines: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).expect("each cast line is JSON"))
        .collect();
    assert_eq!(lines[0]["version"], 2);
    assert_eq!(lines[0]["width"], 132);
    assert_eq!(lines[0]["height"], 43);
    assert_eq!(
        lines[0]["timestamp"].as_i64(),
        started
            .started_at
            .as_deref()
            .and_then(|value| value.parse().ok())
    );
    assert!(lines[1..].iter().all(|line| line[1] == "o"));
    let recording = read_asciicast(&path, raw.len(), 10).expect("read recorded cast");
    assert!(!recording.truncated);
    assert_eq!(recording.events.len(), 3);
    assert!(
        recording.events[0]
            .text
            .contains("\u{1b}[32m中文 TOKEN=[已脱敏]")
    );
    assert!(recording.events[1].text.contains("Bearer [已脱敏]"));
    assert!(recording.events[2].text.contains("password=[已脱敏]"));
    assert!(
        recording
            .events
            .windows(2)
            .all(|pair| { pair[0].elapsed_seconds <= pair[1].elapsed_seconds })
    );
    assert!(
        recording.events[2].elapsed_seconds <= after_last_output.as_secs_f64(),
        "tail timestamp must describe output arrival, not the later stop"
    );
}

/// When the progress involves multiple reader segments, each segment’s collection time is retained. When credentials are transferred between different segments, only masked frames are generated.
///
/// @author kongweiguang
#[tokio::test]
async fn asciicast_progress_retains_fragment_timing_and_redaction_closure() {
    let root = TestRoot::new();
    let (service, store) = test_service(&root);
    let session_id = SessionId::parse("session-cast-progress").expect("session id");
    let mut request = start_request(session_id.clone());
    request.format = SessionLogFormat::AsciicastV2;
    let started = service
        .start(CancellationToken::new(), request)
        .await
        .expect("start cast");
    assert_eq!(
        store.try_record_output(&session_id, 1, b"10%"),
        OutputRecordResult::Queued
    );
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        store.try_record_output(&session_id, 2, b"\r20%"),
        OutputRecordResult::Queued
    );
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        store.try_record_output(&session_id, 3, b"\r30%\r"),
        OutputRecordResult::Queued
    );
    assert_eq!(
        store.try_record_output(&session_id, 4, b"TOKEN=split-"),
        OutputRecordResult::Queued
    );
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        store.try_record_output(&session_id, 5, b"secret-value\n"),
        OutputRecordResult::Queued
    );
    let stopped = service
        .stop(CancellationToken::new(), session_id)
        .await
        .expect("stop cast");
    assert!(!stopped.truncated);
    let path = PathBuf::from(started.path.expect("cast path"));
    let raw = fs::read_to_string(&path).expect("read cast");
    assert!(!raw.contains("split-secret-value"));
    let recording = read_asciicast(&path, raw.len(), 10).expect("parse cast");
    let frames = &recording.events;
    assert_eq!(frames.len(), 5);
    assert_eq!(
        (
            &frames[0].text,
            &frames[1].text,
            &frames[2].text,
            &frames[3].text
        ),
        (
            &"10%".to_owned(),
            &"\r".to_owned(),
            &"20%".to_owned(),
            &"\r30%\r".to_owned()
        )
    );
    assert!(frames[1].elapsed_seconds - frames[0].elapsed_seconds >= 0.01);
    assert!(frames[3].elapsed_seconds - frames[2].elapsed_seconds >= 0.01);
    assert_eq!(frames[4].text, "TOKEN=[已脱敏]\n");
    assert!(frames[4].elapsed_seconds - frames[3].elapsed_seconds >= 0.01);
}

/// The output indicating a long duration of processing should not be misinterpreted as being truncated simply because the total time exceeds the single-line budget limit.
///
/// @author kongweiguang
#[tokio::test]
async fn asciicast_carriage_return_progress_can_exceed_line_buffer() {
    let root = TestRoot::new();
    let (service, store) = test_service(&root);
    let session_id = SessionId::parse("session-cast-long-progress").expect("session id");
    let mut request = start_request(session_id.clone());
    request.format = SessionLogFormat::AsciicastV2;
    let started = service
        .start(CancellationToken::new(), request)
        .await
        .expect("start cast");
    let chunk = b"progress\r".repeat(4_444);
    assert_eq!(
        store.try_record_output(&session_id, 1, &chunk),
        OutputRecordResult::Queued
    );
    assert_eq!(
        store.try_record_output(&session_id, 2, &chunk),
        OutputRecordResult::Queued
    );
    let stopped = service
        .stop(CancellationToken::new(), session_id)
        .await
        .expect("stop cast");
    assert!(!stopped.truncated);
    let path = PathBuf::from(started.path.expect("cast path"));
    let raw = fs::read(&path).expect("read cast");
    let recording = read_asciicast(&path, raw.len(), 10).expect("parse cast");
    assert_eq!(
        recording
            .events
            .iter()
            .map(|event| event.text.len())
            .sum::<usize>(),
        chunk.len() * 2
    );
    assert!(chunk.len() * 2 > 64 * 1024);
}

/// The credential values assigned after pressing Enter remain within the same masking boundary. The split UTF-8 characters are only written out when they are fully processed.
///
/// @author kongweiguang
#[tokio::test]
async fn asciicast_retains_secret_boundary_and_split_utf8_across_fragments() {
    let root = TestRoot::new();
    let (service, store) = test_service(&root);
    let session_id = SessionId::parse("session-cast-boundaries").expect("session id");
    let mut request = start_request(session_id.clone());
    request.format = SessionLogFormat::AsciicastV2;
    let started = service
        .start(CancellationToken::new(), request)
        .await
        .expect("start cast");
    for (sequence, bytes) in [
        (1, b"password\r".as_slice()),
        (2, b"=private-value\r".as_slice()),
        (3, b"finish\n".as_slice()),
        (4, b"token\n=second-private\n".as_slice()),
        (5, "paſſword\r".as_bytes()),
        (6, b"=third-private\r".as_slice()),
        (7, b"end\n".as_slice()),
        (8, b"ok \xe4\xb8".as_slice()),
        (9, b"\xad\n".as_slice()),
    ] {
        assert_eq!(
            store.try_record_output(&session_id, sequence, bytes),
            OutputRecordResult::Queued
        );
    }
    let stopped = service
        .stop(CancellationToken::new(), session_id)
        .await
        .expect("stop cast");
    assert!(!stopped.truncated);
    let path = PathBuf::from(started.path.expect("cast path"));
    let raw = fs::read_to_string(&path).expect("read cast");
    assert!(!raw.contains("private-value"));
    assert!(!raw.contains("second-private"));
    assert!(!raw.contains("third-private"));
    let recording = read_asciicast(&path, raw.len(), 10).expect("parse cast");
    assert_eq!(recording.events.len(), 5);
    assert_eq!(recording.events[0].text, "password=[已脱敏]\rfinish\n");
    assert_eq!(recording.events[1].text, "token=[已脱敏]\n");
    assert_eq!(recording.events[2].text, "paſſword=[已脱敏]\rend\n");
    assert_eq!(recording.events[3].text, "ok ");
    assert_eq!(recording.events[4].text, "中\n");
}

/// The default dimensions and the ability to deserialize data from the old format must be stable. Empty recordings should still be valid and complete V2 files.
#[tokio::test]
async fn asciicast_defaults_and_legacy_state_are_compatible() {
    let root = TestRoot::new();
    let (service, _store) = test_service(&root);
    let session_id = SessionId::parse("session-cast-default").expect("parse session id");
    let mut request = start_request(session_id.clone());
    request.format = SessionLogFormat::AsciicastV2;
    let started = service
        .start(CancellationToken::new(), request)
        .await
        .expect("start cast recording");
    let stopped = service
        .stop(CancellationToken::new(), session_id)
        .await
        .expect("stop empty cast recording");
    assert_eq!(started.path, stopped.path);
    let path = PathBuf::from(stopped.path.expect("cast path"));
    let size = fs::metadata(&path).expect("cast metadata").len() as usize;
    let recording = read_asciicast(&path, size, 0).expect("read empty cast");
    assert_eq!((recording.header.width, recording.header.height), (80, 24));
    assert!(recording.header.timestamp.is_some());
    assert!(recording.events.is_empty());
    assert!(!recording.truncated);

    let legacy = serde_json::json!({
        "active": false, "path": null, "startedAt": null, "bytesWritten": 0
    });
    let state: SessionLogState = serde_json::from_value(legacy.clone()).expect("read old state");
    assert_eq!(state.format, SessionLogFormat::PlainText);
    assert_eq!(
        serde_json::to_value(state).expect("write old state"),
        legacy
    );
}

/// The byte budget includes the header and newline character. It should not trigger false alarms if it reaches the end of the file or the maximum frame size limit.
#[test]
fn asciicast_reader_obeys_exact_byte_and_output_event_limits() {
    let root = TestRoot::new();
    let path = root.path().join("limits.cast");
    let header = "{\"version\":2,\"width\":80,\"height\":24}\n";
    let first = "[0.1,\"o\",\"中文\\n\"]\n";
    let second = "[1.2,\"o\",\"tail\"]";
    let content = format!("{header}{first}{second}");
    fs::write(&path, content.as_bytes()).expect("write cast fixture");

    for limit in [0, header.len() - 1] {
        assert!(matches!(
            read_asciicast(&path, limit, 10),
            Err(AppError::Invalid { .. })
        ));
    }
    for limit in [header.len(), header.len() + 2] {
        let recording = read_asciicast(&path, limit, 10).expect("bounded read");
        assert!(recording.truncated);
        assert!(recording.events.is_empty());
    }
    let one = read_asciicast(&path, header.len() + first.len(), 10).expect("read one frame");
    assert!(one.truncated);
    assert_eq!(one.events.len(), 1);
    assert_eq!(one.events[0].text, "中文\n");
    let all = read_asciicast(&path, content.len(), 2).expect("read exact limits");
    assert!(!all.truncated);
    assert_eq!(all.events.len(), 2);
    let event_limited = read_asciicast(&path, content.len(), 1).expect("limit events");
    assert!(event_limited.truncated);
    assert_eq!(event_limited.events.len(), 1);
    let no_events = read_asciicast(&path, content.len(), 0).expect("zero event limit");
    assert!(no_events.truncated);
    assert!(no_events.events.is_empty());
}

/// When reading standard non-output frames, only the actual content of the frame is returned. Mixed types of frames and frames with equal timestamps are allowed.
#[test]
fn asciicast_reader_ignores_non_output_events() {
    let root = TestRoot::new();
    let path = root.path().join("mixed.cast");
    let content = concat!(
        "{\"version\":2,\"width\":80,\"height\":24,\"title\":\"fixture\"}\n",
        "[0.1,\"i\",\"private input\"]\n",
        "[0.1,\"r\",\"100x30\"]\n",
        "[0.2,\"o\",\"hello\"]\n"
    );
    fs::write(&path, content).expect("write mixed cast");
    let recording = read_asciicast(&path, content.len(), 1).expect("read mixed cast");
    assert_eq!(recording.header.title.as_deref(), Some("fixture"));
    assert_eq!(recording.events.len(), 1);
    assert_eq!(recording.events[0].text, "hello");
    assert!(!recording.truncated);
}

/// Invalid JSON formats, incorrect dimensions, and incorrect return timestamps can all lead to stable parameter errors. Any corrupted content will never be considered valid recording.
#[test]
fn asciicast_reader_rejects_corrupt_headers_and_events() {
    let root = TestRoot::new();
    let path = root.path().join("invalid.cast");
    for content in [
        "",
        "{invalid}\n",
        "{\"version\":1,\"width\":80,\"height\":24}\n",
        "{\"version\":2,\"width\":0,\"height\":24}\n",
        "{\"version\":2,\"width\":80,\"height\":0}\n",
        "{\"version\":2,\"width\":80,\"height\":24}\n[broken]\n",
        "{\"version\":2,\"width\":80,\"height\":24}\n[-1,\"o\",\"x\"]\n",
        "{\"version\":2,\"width\":80,\"height\":24}\n[2,\"o\",\"x\"]\n[1,\"o\",\"y\"]\n",
        "{\"version\":2,\"width\":80,\"height\":24}\n[1,\"o\"]\n",
    ] {
        fs::write(&path, content).expect("write invalid cast fixture");
        assert!(
            matches!(
                read_asciicast(&path, content.len() + 1, 10),
                Err(AppError::Invalid { .. })
            ),
            "fixture should be rejected: {content}"
        );
    }
}

/// After the recording reaches a safe buffer limit, it is necessary to retain the parseable header information. Additionally, the first unwritten sequence number should be reported using the original status report mechanism.
#[tokio::test]
async fn asciicast_redaction_limit_fails_closed() {
    let root = TestRoot::new();
    let (service, store) = test_service(&root);
    let session_id = SessionId::parse("session-cast-limit").expect("parse session id");
    let mut request = start_request(session_id.clone());
    request.format = SessionLogFormat::AsciicastV2;
    let started = service
        .start(CancellationToken::new(), request)
        .await
        .expect("start cast recording");
    assert_eq!(
        store.try_record_output(&session_id, 40, &vec![b'a'; 40 * 1024]),
        OutputRecordResult::Queued
    );
    assert_eq!(
        store.try_record_output(&session_id, 41, &vec![b'b'; 30 * 1024]),
        OutputRecordResult::Queued
    );
    let failed = wait_for_log_state(&service, &session_id, |state| state.truncated).await;
    assert_eq!(failed.first_missing_sequence, Some(40));
    assert_eq!(
        failed.failure_reason,
        Some(SessionLogFailureReason::RedactionSafetyLimit)
    );
    assert!(
        service
            .stop(CancellationToken::new(), session_id)
            .await
            .is_err()
    );
    let path = PathBuf::from(started.path.expect("cast path"));
    let raw = fs::read(&path).expect("read failed cast");
    let recording = read_asciicast(&path, raw.len(), 10).expect("read retained header");
    assert!(recording.events.is_empty());
    assert!(!String::from_utf8_lossy(&raw).contains("aaaaaaaa"));
}
