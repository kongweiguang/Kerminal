//! Save, conflict, and close state contract of the file edit aggregate.
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_core::model::files::editor::{
    CloseDecision, EditorPhase, EditorTransitionError, FileEditorSession, MAX_EDITOR_BYTES,
    SaveResolution,
};
use kerminal_core::model::files::{
    FileEndpoint, FileRevision, LineEnding, TextDocument, WriteTextResult, WriteTextStrategy,
};

/// Builds a text document with a no-I/O local endpoint, so domain state tests do not touch the user filesystem.
fn document(content: &str, readonly: bool, truncated: bool, revision: u64) -> TextDocument {
    document_with_line_ending(content, LineEnding::Lf, readonly, truncated, revision)
}

/// Injects a real file line ending for newline contract tests, not relying on the host OS default format.
fn document_with_line_ending(
    content: &str,
    line_ending: LineEnding,
    readonly: bool,
    truncated: bool,
    revision: u64,
) -> TextDocument {
    TextDocument {
        endpoint: FileEndpoint::Local {
            path: PathBuf::from("editor-contract.txt"),
        },
        content: content.to_owned(),
        line_ending,
        revision: FileRevision {
            size: revision,
            modified: Some(format!("revision-{revision}")),
            permissions: Some(0o644),
            content_digest: Some(format!("digest-{revision}")),
        },
        readonly,
        truncated,
    }
}

/// Generates a confirmation result suitable for the current save, simulating the new revision returned by the application adapter.
fn write_result(revision: u64) -> WriteTextResult {
    WriteTextResult {
        bytes_written: revision,
        revision: FileRevision {
            size: revision,
            modified: Some(format!("revision-{revision}")),
            permissions: Some(0o644),
            content_digest: Some(format!("digest-{revision}")),
        },
    }
}

/// After a successful CompareRevision save, the baseline advances; later edits still compute dirty from the current buffer.
#[test]
fn confirmed_save_advances_baseline_and_keeps_later_edits_dirty() {
    let mut session = FileEditorSession::open(document("before", false, false, 6));

    let command = session
        .begin_save("saved snapshot", SaveResolution::CompareRevision)
        .expect("修改过的文档可按 revision 保存");
    assert!(matches!(
        command.strategy,
        WriteTextStrategy::CompareRevision(FileRevision { size: 6, .. })
    ));

    session
        .save_succeeded(write_result(14))
        .expect("有效保存结果应完成迁移");

    assert_eq!(session.phase(), EditorPhase::Ready);
    assert_eq!(session.saved_content(), "saved snapshot");
    assert!(!session.is_dirty("saved snapshot"));
    assert!(session.is_dirty("new text typed while saving"));
}

/// When saving a CRLF file, newly inserted LF from the GPUI is converted back to CRLF; BOM and editor dirty baseline stay unchanged.
#[test]
fn crlf_save_preserves_bom_and_resets_dirty_to_the_editor_snapshot() {
    let initial = "\u{feff}first\r\nsecond";
    let edited = "\u{feff}first\r\nsecond\nthird";
    let mut session = FileEditorSession::open(document_with_line_ending(
        initial,
        LineEnding::Crlf,
        false,
        false,
        8,
    ));
    assert_eq!(session.saved_content(), initial);
    assert_eq!(session.line_ending(), LineEnding::Crlf);

    let command = session
        .begin_save(edited, SaveResolution::CompareRevision)
        .expect("用户新增行后应能保存编辑器正文");
    assert_eq!(command.content, "\u{feff}first\r\nsecond\r\nthird");
    session
        .save_succeeded(write_result(12))
        .expect("适配器确认写入后应推进编辑器基线");

    assert_eq!(session.saved_content(), edited);
    assert!(!session.is_dirty(edited));
    assert!(session.is_dirty("\u{feff}first\r\nsecond\nthird!"));
}

/// A Mixed file preserves its existing CRLF/LF separators, not silently rewriting the whole file format for new text.
#[test]
fn mixed_line_endings_are_not_globally_normalized() {
    let initial = "first\r\nsecond\nthird";
    let edited = "first\r\ninserted\nsecond\nthird";
    let mut session = FileEditorSession::open(document_with_line_ending(
        initial,
        LineEnding::Mixed,
        false,
        false,
        8,
    ));
    assert_eq!(session.line_ending(), LineEnding::Mixed);

    let command = session
        .begin_save(edited, SaveResolution::CompareRevision)
        .expect("混合行尾文档的编辑可保存");
    assert_eq!(command.content, edited);
    session
        .save_succeeded(write_result(12))
        .expect("混合行尾的提交回执应推进编辑器基线");

    assert_eq!(session.saved_content(), edited);
    assert!(!session.is_dirty(edited));
}

/// LF is the default style for empty files and LF documents; a CRLF pasted into the editor should not change its save format.
#[test]
fn lf_documents_keep_lf_as_the_default_saved_style() {
    let mut session = FileEditorSession::open(document_with_line_ending(
        "",
        LineEnding::Lf,
        false,
        false,
        8,
    ));

    let command = session
        .begin_save("first\r\nsecond", SaveResolution::CompareRevision)
        .expect("新建空正文可按 LF 默认格式保存");

    assert_eq!(command.content, "first\nsecond");
}

/// A CRLF extension increases on-disk bytes and must still enforce the 10 MiB limit before generating a write command.
#[test]
fn serialized_crlf_expansion_cannot_exceed_editor_byte_limit() {
    let mut session = FileEditorSession::open(document_with_line_ending(
        "",
        LineEnding::Crlf,
        false,
        false,
        8,
    ));
    let many_newlines = "\n".repeat(MAX_EDITOR_BYTES / 2 + 1);

    assert_eq!(
        session.begin_save(&many_newlines, SaveResolution::CompareRevision),
        Err(EditorTransitionError::ContentTooLarge)
    );
    assert_eq!(session.phase(), EditorPhase::Ready);
}

/// After a conflict, the explicit overwrite branch must be used, avoiding silently retrying the same old revision.
#[test]
fn conflict_requires_explicit_overwrite_or_reload() {
    let mut session = FileEditorSession::open(document("before", false, false, 6));
    session
        .begin_save("mine", SaveResolution::CompareRevision)
        .expect("第一次保存应比较 revision");
    session.save_failed(true).expect("冲突结果应进入冲突态");

    assert_eq!(session.phase(), EditorPhase::Conflict);
    assert_eq!(
        session.begin_save("mine", SaveResolution::CompareRevision),
        Err(EditorTransitionError::ConflictResolutionRequired)
    );

    let overwrite = session
        .begin_save("mine", SaveResolution::OverwriteAfterConflict)
        .expect("用户确认后可显式覆盖");
    assert_eq!(overwrite.strategy, WriteTextStrategy::ExplicitOverwrite);
}

/// An unknown commit stays dirty and forbids further compare or overwrite; only reload can sync the real revision.
#[test]
fn unknown_save_result_requires_readback_before_any_new_write() {
    let mut session = FileEditorSession::open(document("before", false, false, 6));
    session
        .begin_save("possibly committed", SaveResolution::CompareRevision)
        .expect("dirty document should start its first save");
    session
        .save_outcome_unknown()
        .expect("unknown adapter result should enter a dedicated state");

    assert_eq!(session.phase(), EditorPhase::OutcomeUnknown);
    assert!(session.is_dirty("possibly committed"));
    assert_eq!(
        session.begin_save("possibly committed", SaveResolution::CompareRevision),
        Err(EditorTransitionError::OutcomeUnknownRequiresReload)
    );
    assert_eq!(
        session.begin_save("possibly committed", SaveResolution::OverwriteAfterConflict),
        Err(EditorTransitionError::OutcomeUnknownRequiresReload)
    );

    session
        .reload(document("possibly committed", false, false, 14))
        .expect("explicit readback should replace the uncertain baseline");
    assert_eq!(session.phase(), EditorPhase::Ready);
    assert!(!session.is_dirty("possibly committed"));
}

/// Read-only and truncated documents cannot enter the save state; the length limit is enforced before creating a write command.
#[test]
fn readonly_truncated_and_oversized_documents_cannot_be_saved() {
    let mut readonly = FileEditorSession::open(document("before", true, false, 6));
    assert_eq!(
        readonly.begin_save("changed", SaveResolution::CompareRevision),
        Err(EditorTransitionError::ReadOnly)
    );

    let mut truncated = FileEditorSession::open(document("prefix", false, true, 6));
    assert_eq!(
        truncated.begin_save("changed", SaveResolution::CompareRevision),
        Err(EditorTransitionError::ReadOnly)
    );

    let mut editable = FileEditorSession::open(document("before", false, false, 6));
    let oversized = "x".repeat(MAX_EDITOR_BYTES + 1);
    assert_eq!(
        editable.begin_save(&oversized, SaveResolution::CompareRevision),
        Err(EditorTransitionError::ContentTooLarge)
    );
    assert_eq!(editable.phase(), EditorPhase::Ready);
}

/// Dirty state is driven by body comparison; a parallel save is rejected while saving, and close waits for the async transaction to finish.
#[test]
fn dirty_close_and_save_in_progress_have_explicit_decisions() {
    let mut session = FileEditorSession::open(document("before", false, false, 6));
    assert_eq!(session.close_decision("before"), CloseDecision::CloseNow);
    assert_eq!(
        session.close_decision("changed"),
        CloseDecision::ConfirmUnsavedChanges
    );

    session
        .begin_save("changed", SaveResolution::CompareRevision)
        .expect("首次修改可以开始保存");
    assert_eq!(
        session.close_decision("changed"),
        CloseDecision::WaitForSave
    );
    assert_eq!(
        session.begin_save("changed again", SaveResolution::CompareRevision),
        Err(EditorTransitionError::SaveInProgress)
    );
}

/// Explicit reload replaces the baseline with the newly read document and clears the conflict, without automatically carrying dirty content into a new revision.
#[test]
fn reload_replaces_conflicted_baseline_and_clears_dirty_state() {
    let mut session = FileEditorSession::open(document("before", false, false, 6));
    session
        .begin_save("mine", SaveResolution::CompareRevision)
        .expect("保存应进入 revision 比较");
    session.save_failed(true).expect("模拟远端 revision 冲突");
    session
        .reload(document("theirs", false, false, 9))
        .expect("冲突后允许用户主动重新加载");

    assert_eq!(session.phase(), EditorPhase::Ready);
    assert_eq!(session.saved_content(), "theirs");
    assert!(!session.is_dirty("theirs"));
    assert!(matches!(
        session.begin_save("mine", SaveResolution::OverwriteAfterConflict),
        Err(EditorTransitionError::OverwriteRequiresConflict)
    ));
}
