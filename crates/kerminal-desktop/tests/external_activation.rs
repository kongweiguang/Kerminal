//! Single-instance protocol and CLI argument boundary tests.
//!
//! @author kongweiguang

#[path = "../src/external_activation.rs"]
mod external_activation;

use std::ffi::OsString;

use external_activation::{
    ActivationRequest, activation_from_os, activation_queue, decode_message, encode_message,
};
use kerminal_application::platform::ExternalActivation;

/// Confirm versioned envelope round trip preserves Unicode arguments and working directory; debug output does not expand raw arguments.
#[test]
fn versioned_external_payload_round_trips_without_debugging_arguments() {
    let request = ActivationRequest::External(ExternalActivation {
        arguments: vec![
            "kerminal.exe".to_owned(),
            "kerminal://ssh/用户@example.com".to_owned(),
        ],
        working_directory: Some("C:\\work\\项目".to_owned()),
    });
    let wire = encode_message(&request).expect("encode request");
    assert_eq!(decode_message(&wire).expect("decode request"), request);
    assert!(!format!("{request:?}").contains("用户@example.com"));
}

/// First launch and single-instance forwarding use the same argv contract; JSON and third-party arguments cannot be rewritten in transit.
///
/// @author kongweiguang
#[test]
fn real_executable_external_arguments_survive_cold_and_forwarded_activation() {
    for arguments in [
        vec!["kerminal.exe", "-ssh", "alice@host.example", "-P", "2222"],
        vec![
            "kerminal.exe",
            "--external-ssh-json",
            r#"{"host":"host.example","port":2222,"user":"alice"}"#,
        ],
        vec![
            "kerminal.exe",
            "kerminal://ssh?host=host.example&user=alice&openSftp=true",
        ],
    ] {
        let cold = activation_from_os(arguments.iter().map(|value| OsString::from(*value)), None)
            .expect("valid platform argv")
            .expect("external request");
        let forwarded = decode_message(
            &encode_message(&ActivationRequest::External(cold.clone())).expect("encode request"),
        )
        .expect("decode request");
        assert_eq!(forwarded, ActivationRequest::External(cold));
    }
}

/// Keep existing simple second-launch messages while rejecting unknown versions, unknown fields, and incomplete external requests.
#[test]
fn decoder_accepts_legacy_focus_but_fails_closed_on_unknown_contracts() {
    assert_eq!(
        decode_message("activate").expect("legacy focus"),
        ActivationRequest::FocusWindow
    );
    assert_eq!(
        decode_message(&encode_message(&ActivationRequest::FocusWindow).expect("encode focus"))
            .expect("decode focus"),
        ActivationRequest::FocusWindow
    );

    for malformed in [
        r#"{"version":2,"kind":"activate"}"#,
        r#"{"version":1,"kind":"unknown"}"#,
        r#"{"version":1,"kind":"activate","extra":true}"#,
        r#"{"version":1,"kind":"external","arguments":[],"workingDirectory":null}"#,
    ] {
        assert!(decode_message(malformed).is_err());
    }
}

/// Prove the outer serde JSON string frame is also limited, avoiding internal JSON escaping exceeding the IPC outbound limit.
#[test]
fn encoder_rejects_payloads_larger_than_transport_frame_limit() {
    let request = ActivationRequest::External(ExternalActivation {
        arguments: vec![
            "kerminal.exe".to_owned(),
            "\"".repeat(15 * 1024),
            "\"".repeat(15 * 1024),
            "\"".repeat(15 * 1024),
            "\"".repeat(15 * 1024),
        ],
        working_directory: None,
    });
    assert!(encode_message(&request).is_err());
}

/// OS arguments of both first and second processes reject lossy UTF-8 conversion, avoiding changing target identity.
#[test]
fn native_non_unicode_arguments_and_working_directory_are_rejected() {
    let invalid = non_unicode_os_string();
    assert!(
        activation_from_os(
            [OsString::from("kerminal.exe"), invalid.clone()],
            Some(OsString::from("C:\\work")),
        )
        .is_err()
    );
    assert!(
        activation_from_os(
            [OsString::from("kerminal.exe"), OsString::from("ssh://host")],
            Some(invalid),
        )
        .is_err()
    );
}

/// Return None without external arguments so the primary starts normally while secondary encodes a focus request separately.
#[test]
fn ordinary_process_start_has_no_external_activation() {
    assert!(
        activation_from_os([OsString::from("kerminal.exe")], None)
            .expect("ordinary launch")
            .is_none()
    );
    assert!(
        activation_from_os([non_unicode_os_string()], None)
            .expect("ordinary launch does not need argv0 conversion")
            .is_none()
    );
}

/// The request queue is fixed at 16 items; when full, reject extra sync submissions without silently dropping old requests.
#[test]
fn activation_queue_has_a_hard_capacity() {
    let (sender, mut receiver) = activation_queue();
    for _ in 0..16 {
        sender
            .try_submit(ActivationRequest::FocusWindow)
            .expect("submit within capacity");
    }
    assert!(sender.try_submit(ActivationRequest::FocusWindow).is_err());
    for _ in 0..16 {
        assert_eq!(
            receiver.try_recv().expect("queued request"),
            ActivationRequest::FocusWindow
        );
    }
}

/// Confirm async IPC forwarding waits for a slot when full and keeps the original request after capacity frees.
#[tokio::test]
async fn async_submit_waits_for_capacity_without_losing_request() {
    let (sender, mut receiver) = activation_queue();
    for _ in 0..16 {
        sender
            .try_submit(ActivationRequest::FocusWindow)
            .expect("fill activation queue");
    }

    let expected = ActivationRequest::External(ExternalActivation {
        arguments: vec!["kerminal.exe".to_owned(), "ssh://example.test".to_owned()],
        working_directory: None,
    });
    let pending_sender = sender.clone();
    let pending_request = expected.clone();
    let (started, started_rx) = tokio::sync::oneshot::channel();
    let pending = tokio::spawn(async move {
        let _ = started.send(());
        pending_sender
            .submit(pending_request.clone())
            .await
            .map(|()| pending_request)
    });
    started_rx.await.expect("sender reached bounded queue");
    tokio::task::yield_now().await;
    assert!(
        !pending.is_finished(),
        "full queue must keep async send pending"
    );

    for _ in 0..16 {
        assert_eq!(
            receiver.recv().await.expect("queued focus request"),
            ActivationRequest::FocusWindow
        );
    }
    assert_eq!(
        pending.await.expect("submit task").expect("submit result"),
        expected
    );
    assert_eq!(receiver.recv().await, Some(expected));
}

/// Build an OsString not representable as UTF-8 on the platform-native extension, not replacing characters into a wrong host name.
fn non_unicode_os_string() -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(vec![0xff])
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        OsString::from_wide(&[0xd800])
    }
    #[cfg(not(any(unix, windows)))]
    {
        OsString::from("fallback")
    }
}
