//! The Terminal Log View tests the projection of active, saved, and failed receipts in their respective states.
//!
//! @author kongweiguang

use super::{
    LogStatusSummary, TerminalLogControls, log_status_label, log_status_summary,
    resolve_state_log_format,
};
use gpui_kit::{AppContext as _, TestAppContext};
use kerminal_application::sessions::logging::{
    SessionLogFailureReason, SessionLogFormat, SessionLogState,
};
use kerminal_domain::identity::SessionId;

/// The activity recording continues to display the byte count, and will not be mistakenly perceived as completed based on existing file paths.
#[test]
fn active_recording_keeps_the_live_byte_count() {
    assert_eq!(
        log_status_summary(&state(true, Some("private/path.log"), 42, false, None)),
        LogStatusSummary::Recording { bytes_written: 42 }
    );
}

/// After the system automatically shuts down or manually stops the process, a summary of the saved files is displayed based on the file receipts. The full path of the files is not disclosed.
#[test]
fn completed_recording_projects_saved_summary() {
    assert_eq!(
        log_status_summary(&state(false, Some("private/path.log"), 128, false, None)),
        LogStatusSummary::Saved { bytes_written: 128 }
    );
}

/// The success was determined based on the path of the recorded file, rather than the number of bytes processed. In this case, even if the recording is empty, it will still be considered a successful operation.
#[test]
fn completed_empty_recording_projects_saved_summary() {
    assert_eq!(
        log_status_summary(&state(false, Some("private/path.log"), 0, false, None)),
        LogStatusSummary::Saved { bytes_written: 0 }
    );
}

/// When there are missing outputs, the truncated results will be displayed first. At the same time, the view will continue to display information regarding the reasons for the failure.
#[test]
fn truncated_recording_keeps_partial_byte_count() {
    assert_eq!(
        log_status_summary(&state(
            false,
            Some("private/path.log"),
            64,
            true,
            Some(SessionLogFailureReason::SequenceGap),
        )),
        LogStatusSummary::Truncated { bytes_written: 64 }
    );
}

/// Keep showing recording as active after redaction or queue safety limits trigger truncation, so users do not misread the stop button state.
#[test]
fn active_truncated_recording_remains_distinct_from_stopped_truncation() {
    assert_eq!(
        log_status_summary(&state(
            true,
            Some("private/path.log"),
            64,
            true,
            Some(SessionLogFailureReason::QueueFull),
        )),
        LogStatusSummary::RecordingTruncated { bytes_written: 64 }
    );
}

/// Even if the failure is unsuccessful and not marked as a critical issue, it will still be clearly indicated as such, without any attempt to conceal the failure.
#[test]
fn non_truncated_failure_does_not_look_saved() {
    assert_eq!(
        log_status_summary(&state(
            false,
            Some("private/path.log"),
            12,
            false,
            Some(SessionLogFailureReason::WriterIo),
        )),
        LogStatusSummary::Failed { bytes_written: 12 }
    );
}

/// The unrecorded state retains the meaning of legacy inactive snapshots, preventing empty data from being considered successfully saved.
#[test]
fn inactive_without_a_log_file_stays_not_recording() {
    assert_eq!(
        log_status_summary(&SessionLogState::inactive()),
        LogStatusSummary::NotRecording
    );
}

/// For format recognition, explicit `SessionLogState.format` is preferred, while it is also compatible with historical path snapshots that only end with `.cast`.
///
/// @author kongweiguang
#[test]
fn state_log_format_prefers_explicit_format_and_falls_back_to_cast_suffix() {
    let mut explicit_cast = state(true, Some("private/session.bin"), 128, false, None);
    explicit_cast.format = SessionLogFormat::AsciicastV2;
    assert_eq!(
        resolve_state_log_format(&explicit_cast),
        SessionLogFormat::AsciicastV2
    );

    let suffix_cast = state(true, Some("private/session.cast"), 256, false, None);
    assert_eq!(
        resolve_state_log_format(&suffix_cast),
        SessionLogFormat::AsciicastV2
    );

    let plain = state(true, Some("private/session.log"), 512, false, None);
    assert_eq!(
        resolve_state_log_format(&plain),
        SessionLogFormat::PlainText
    );
}

/// The recording status description explicitly marks the suffix for `.cast` during playback. The plain text remains concise and uncluttered to avoid unnecessary placeholders.
///
/// @author kongweiguang
#[test]
fn status_label_distinguishes_asciicast_from_plain_text() {
    let cast_recording = log_status_label(
        LogStatusSummary::Recording {
            bytes_written: 1024,
        },
        SessionLogFormat::AsciicastV2,
    );
    let plain_recording = log_status_label(
        LogStatusSummary::Recording {
            bytes_written: 1024,
        },
        SessionLogFormat::PlainText,
    );
    assert!(cast_recording.contains("(.cast)"));
    assert!(cast_recording.contains("1024 B"));
    assert!(!plain_recording.contains("(.cast)"));
    assert!(plain_recording.contains("1024 B"));

    let cast_saved = log_status_label(
        LogStatusSummary::Saved { bytes_written: 64 },
        SessionLogFormat::AsciicastV2,
    );
    assert!(cast_saved.contains("(.cast)"));
    assert!(cast_saved.contains("64 B"));

    let not_recording = log_status_label(
        LogStatusSummary::NotRecording,
        SessionLogFormat::AsciicastV2,
    );
    assert!(!not_recording.contains("(.cast)"));
}

/// When switching the session bound to the shared log control, it is necessary to reset the format draft to plain text. Modifying the format is not allowed when there is no session associated with the control.
///
/// @author kongweiguang
#[gpui_kit::test]
fn set_session_resets_selected_format_to_plain_text(app: &mut TestAppContext) {
    let session_a = SessionId::parse("session-a").expect("valid fixture session id");
    let session_b = SessionId::parse("session-b").expect("valid fixture session id");
    let controls = app.new(|_| TerminalLogControls::new(Some(session_a)));

    app.update_entity(&controls, |controls, cx| {
        controls.set_selected_format(SessionLogFormat::AsciicastV2, cx);
        assert_eq!(controls.selected_format, SessionLogFormat::AsciicastV2);
        controls.set_session(Some(session_b), cx);
        assert_eq!(controls.selected_format, SessionLogFormat::PlainText);
    });

    app.update_entity(&controls, |controls, cx| {
        controls.set_session(None, cx);
        controls.set_selected_format(SessionLogFormat::AsciicastV2, cx);
        assert_eq!(controls.selected_format, SessionLogFormat::PlainText);
    });
}

/// Create a snapshot of the controlled state. The test only verifies the state boundaries, without relying on locale, GPUI, or the actual disk path.
fn state(
    active: bool,
    path: Option<&str>,
    bytes_written: u64,
    truncated: bool,
    failure_reason: Option<SessionLogFailureReason>,
) -> SessionLogState {
    SessionLogState {
        active,
        path: path.map(str::to_owned),
        started_at: Some("2026-01-01T00:00:00Z".to_owned()),
        bytes_written,
        format: Default::default(),
        truncated,
        first_missing_sequence: None,
        failure_reason,
    }
}
