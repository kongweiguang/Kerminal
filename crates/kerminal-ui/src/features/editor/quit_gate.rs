//! The file editor closes the process of sharing pure gate decisions.
//!
//! @author kongweiguang

/// Indicates the only reason for exiting the process, or the next action that the user should take.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditorQuitGate {
    Ready,
    WaitingForLoad,
    WaitingForSave,
    ReadbackRequired,
    ConfirmUnsaved,
}

/// After the saving process is completed, it ensures that the text that is still being edited will not be discarded along with the saved file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditorSaveSuccessAction {
    KeepOpen,
    ConfirmClose,
    ConfirmQuit,
    Close,
    CloseAndQuit,
    ContinueQuit,
}

/// If saving fails, it indicates whether the application should continue running or terminate with unfinished tasks still to be completed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditorSaveFailureAction {
    PreserveWorkspace,
    CancelQuitIntent,
    ConfirmOverwrite,
}

/// First, wait for the data to be read and saved. Then, complete any necessary commits. Finally, confirm that all unsaved content has been properly saved.
pub fn evaluate_editor_quit_gate(
    loading: bool,
    saving: bool,
    readback_required: bool,
    dirty: bool,
) -> EditorQuitGate {
    if loading {
        EditorQuitGate::WaitingForLoad
    } else if saving {
        EditorQuitGate::WaitingForSave
    } else if readback_required {
        EditorQuitGate::ReadbackRequired
    } else if dirty {
        EditorQuitGate::ConfirmUnsaved
    } else {
        EditorQuitGate::Ready
    }
}

/// The saved and submitted file is the snapshot at the time of saving. If anything changes during the waiting period, the user must be notified before closing the window.
pub fn editor_save_success_action(
    close_after_success: bool,
    quit_after_success: bool,
    quit_flow: bool,
    dirty_after_success: bool,
) -> EditorSaveSuccessAction {
    let should_quit = quit_after_success || quit_flow;
    if dirty_after_success {
        if should_quit {
            EditorSaveSuccessAction::ConfirmQuit
        } else if close_after_success {
            EditorSaveSuccessAction::ConfirmClose
        } else {
            EditorSaveSuccessAction::KeepOpen
        }
    } else if close_after_success && should_quit {
        EditorSaveSuccessAction::CloseAndQuit
    } else if close_after_success {
        EditorSaveSuccessAction::Close
    } else if should_quit {
        EditorSaveSuccessAction::ContinueQuit
    } else {
        EditorSaveSuccessAction::KeepOpen
    }
}

/// Normal failures will cancel unfinished exit requests; conflicts that can be explicitly resolved will retain the intention to close and proceed with the override confirmation.
pub fn editor_save_failure_action(
    conflict: bool,
    close_after_success: bool,
    quit_after_success: bool,
    quit_flow: bool,
) -> EditorSaveFailureAction {
    if conflict && (close_after_success || quit_after_success || quit_flow) {
        EditorSaveFailureAction::ConfirmOverwrite
    } else if quit_flow || quit_after_success {
        EditorSaveFailureAction::CancelQuitIntent
    } else {
        EditorSaveFailureAction::PreserveWorkspace
    }
}
