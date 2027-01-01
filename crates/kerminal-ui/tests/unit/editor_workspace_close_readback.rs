//! The editor closes, reads back the cancel message, and reverts to the states of failure and normal retrying.
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_core::model::files::FileEndpoint;
use tokio_util::sync::CancellationToken;

use super::{
    EditorConfirmation, EditorQuitGate, FileEditorWorkspaceEvent, PendingEditorSave,
    PendingWorkspaceClose, ReadbackCloseIntent, can_replace, confirmation_endpoint,
    evaluate_editor_quit_gate, take_workspace_close_cancellation, take_workspace_close_resolution,
};

/// Construct a stable local file identity, ensuring that the receipt testing focuses on the endpoint and the generation to which it belongs.
fn test_endpoint() -> FileEndpoint {
    FileEndpoint::Local {
        path: PathBuf::from("C:/workspace/readback.txt"),
    }
}

/// Canceling the current confirmation will result in a failure receipt. Normal retries cannot inherit the closed action.
#[test]
fn cancelled_readback_resolves_close_false_and_retry_keeps_editor_tab() {
    let endpoint = test_endpoint();
    let mut pending_close = Some(PendingWorkspaceClose {
        operation_id: "close-1".to_owned(),
        endpoint: endpoint.clone(),
        load_generation: Some(11),
    });
    let mut close_intent = ReadbackCloseIntent::AwaitingConfirmation;
    assert!(close_intent.bind_to_load(11));

    let close_tab = close_intent.cancel_load(11);
    let receipt = take_workspace_close_resolution(&mut pending_close, &endpoint, Some(11), false);

    assert!(!close_tab);
    assert_eq!(close_intent, ReadbackCloseIntent::None);
    assert_eq!(
        receipt,
        Some(FileEditorWorkspaceEvent::WorkspaceTabCloseResolved {
            operation_id: "close-1".to_owned(),
            endpoint: endpoint.clone(),
            closed: false,
        })
    );
    assert!(pending_close.is_none());

    assert!(!close_intent.bind_to_load(12));
    assert!(!close_intent.finish_load(12, true));
    assert!(pending_close.is_none());
}

/// If the read operation fails, the previously closed documents will be cleared, while the documents that were successfully read in previous operations will remain intact. In subsequent normal reads, no editor tabs will be deleted.
#[test]
fn failed_readback_resolves_close_false_and_retry_is_not_close_authorized() {
    let endpoint = test_endpoint();
    let mut pending_close = Some(PendingWorkspaceClose {
        operation_id: "close-2".to_owned(),
        endpoint: endpoint.clone(),
        load_generation: Some(21),
    });
    let mut close_intent = ReadbackCloseIntent::AwaitingConfirmation;
    assert!(close_intent.bind_to_load(21));

    let close_tab = close_intent.finish_load(21, false);
    let receipt = take_workspace_close_resolution(&mut pending_close, &endpoint, Some(21), false);

    assert!(!close_tab);
    assert_eq!(close_intent, ReadbackCloseIntent::None);
    assert!(matches!(
        receipt,
        Some(FileEditorWorkspaceEvent::WorkspaceTabCloseResolved { closed: false, .. })
    ));
    assert!(pending_close.is_none());

    assert!(!close_intent.bind_to_load(22));
    assert!(!close_intent.finish_load(22, true));
}

/// The closure receipts from late-generated files or other documents cannot be used to consume the current workspace’s close owner information.
#[test]
fn close_receipt_requires_same_endpoint_and_load_generation() {
    let endpoint = test_endpoint();
    let mut pending_close = Some(PendingWorkspaceClose {
        operation_id: "close-3".to_owned(),
        endpoint: endpoint.clone(),
        load_generation: Some(31),
    });
    let different_endpoint = FileEndpoint::Local {
        path: PathBuf::from("C:/workspace/other.txt"),
    };

    assert!(
        take_workspace_close_resolution(&mut pending_close, &endpoint, Some(30), false,).is_none()
    );
    assert!(
        take_workspace_close_resolution(&mut pending_close, &different_endpoint, Some(31), false,)
            .is_none()
    );
    assert!(pending_close.is_some());
    assert!(
        take_workspace_close_resolution(&mut pending_close, &endpoint, Some(31), false,).is_some()
    );
}

/// Canceling the operation of A does not leave any lingering suspended state from B. Regression
/// only handles confirmation and acknowledgment tasks; it neither removes documents nor
/// misclassifies exits with still dirty content as being in a Ready state.
///
/// @author kongweiguang
#[test]
fn quit_releases_original_workspace_close_when_confirmation_moves_to_another_file() {
    let endpoint_b = test_endpoint();
    let endpoint_a = FileEndpoint::Local {
        path: PathBuf::from("C:/workspace/first-dirty.txt"),
    };
    let confirmation = EditorConfirmation::Quit(endpoint_a);
    let mut pending_close = Some(PendingWorkspaceClose {
        operation_id: "close-b-before-quit".to_owned(),
        endpoint: endpoint_b.clone(),
        load_generation: Some(51),
    });

    assert!(
        take_workspace_close_resolution(
            &mut pending_close,
            confirmation_endpoint(&confirmation),
            Some(51),
            false,
        )
        .is_none(),
        "the current Quit(A) confirmation cannot settle the original Close(B) owner"
    );
    assert!(pending_close.is_some());
    assert_eq!(
        take_workspace_close_cancellation(&mut pending_close),
        Some(FileEditorWorkspaceEvent::WorkspaceTabCloseResolved {
            operation_id: "close-b-before-quit".to_owned(),
            endpoint: endpoint_b.clone(),
            closed: false,
        })
    );
    assert!(pending_close.is_none());
    assert!(take_workspace_close_cancellation(&mut pending_close).is_none());
    assert_eq!(
        evaluate_editor_quit_gate(false, false, false, true),
        EditorQuitGate::ConfirmUnsaved,
        "cancelling a workspace close must not authorize discarding dirty contents"
    );

    let mut next_close = Some(PendingWorkspaceClose {
        operation_id: "close-b-after-quit-cancel".to_owned(),
        endpoint: endpoint_b.clone(),
        load_generation: Some(52),
    });
    assert!(
        take_workspace_close_resolution(
            &mut next_close,
            confirmation_endpoint(&confirmation),
            Some(51),
            false,
        )
        .is_none(),
        "late cancellation for A must not consume the next B close owner"
    );
    assert_eq!(
        take_workspace_close_resolution(&mut next_close, &endpoint_b, Some(52), false),
        Some(FileEditorWorkspaceEvent::WorkspaceTabCloseResolved {
            operation_id: "close-b-after-quit-cancel".to_owned(),
            endpoint: endpoint_b,
            closed: false,
        })
    );
    assert!(next_close.is_none());
}

/// The replacement option is only available after the loading process is complete, when write permissions are granted, and the GPUI editor has been initialized.
#[test]
fn replacement_is_disabled_while_loading_readonly_or_without_editor() {
    assert!(!can_replace(true, false, true));
    assert!(!can_replace(false, true, true));
    assert!(!can_replace(false, false, false));
    assert!(can_replace(false, false, true));
}

/// Canceling only marks requests from the same generation for the same file. The “owner” information is still retained until the actual final state of the receipt is reached.
#[test]
fn save_cancel_request_keeps_endpoint_generation_owner_until_receipt() {
    let endpoint = test_endpoint();
    let cancellation = CancellationToken::new();
    let mut operation = PendingEditorSave::new(endpoint.clone(), 41, cancellation.clone());
    let other_endpoint = FileEndpoint::Local {
        path: PathBuf::from("C:/workspace/other.txt"),
    };

    assert!(operation.matches(&endpoint, 41));
    assert!(operation.request_cancel());
    assert!(cancellation.is_cancelled());
    assert!(operation.cancel_requested());
    assert!(operation.matches(&endpoint, 41));
    assert!(!operation.request_cancel(), "repeated cancel is idempotent");
    assert_eq!(
        evaluate_editor_quit_gate(false, true, false, true),
        EditorQuitGate::WaitingForSave,
        "a cancellation request must not satisfy the save/quit gate"
    );
    assert!(!operation.matches(&other_endpoint, 41));
    assert!(!operation.matches(&endpoint, 42));
}
