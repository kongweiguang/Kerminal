//! Domain state and save invariants for a file edit session.
//!
//! @author kongweiguang

use super::{
    FileEndpoint, FileRevision, LineEnding, TextDocument, WriteTextResult, WriteTextStrategy,
};

/// The maximum editor byte count matches the frozen strict text-read limit, avoiding silently shrinking existing capability.
pub const MAX_EDITOR_BYTES: usize = 10 * 1024 * 1024;

/// A file edit session clearly distinguishes saveable, saving, conflict, unknown-commit, and ordinary-failure states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorPhase {
    Ready,
    Saving,
    Conflict,
    OutcomeUnknown,
    Failed,
}

/// Overwrite is only allowed after one revision comparison has already conflicted, preventing ordinary save from bypassing concurrency protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveResolution {
    CompareRevision,
    OverwriteAfterConflict,
}

/// The write intent the editor delivers to the application; the body is already encoded per the line-ending policy and contains no protocol or storage objects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorSaveCommand {
    pub endpoint: FileEndpoint,
    pub content: String,
    pub strategy: WriteTextStrategy,
}

/// Domain state transition failure reasons are mapped by the UI to actionable explanations, avoiding exposing underlying adapter errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorTransitionError {
    ReadOnly,
    ContentTooLarge,
    SaveInProgress,
    NothingToSave,
    ConflictResolutionRequired,
    OutcomeUnknownRequiresReload,
    OverwriteRequiresConflict,
    MissingPendingSave,
    ReloadWhileSaving,
}

/// An edit aggregate for an open file holds a baseline revision and save state; the text buffer is managed by the GPUI Rope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEditorSession {
    endpoint: FileEndpoint,
    saved_content: String,
    revision: FileRevision,
    line_ending: LineEnding,
    readonly: bool,
    truncated: bool,
    phase: EditorPhase,
    pending_editor_content: Option<String>,
}

impl FileEditorSession {
    /// Establishes the edit buffer baseline from the file read contract and remembers the original line-ending policy; truncated content stays read-only.
    pub fn open(document: TextDocument) -> Self {
        Self {
            endpoint: document.endpoint,
            saved_content: document.content,
            revision: document.revision,
            line_ending: document.line_ending,
            readonly: document.readonly,
            truncated: document.truncated,
            phase: EditorPhase::Ready,
            pending_editor_content: None,
        }
    }

    /// Compares the full text rather than just the length, avoiding an equal-length replacement being mistaken as saved.
    pub fn is_dirty(&self, current_content: &str) -> bool {
        current_content != self.saved_content
    }

    /// Returns the saved snapshot of the GPUI edit buffer; on-disk line-ending encoding is handled separately by the save command.
    pub fn saved_content(&self) -> &str {
        &self.saved_content
    }

    /// Returns the current file revision; CompareRevision must use the value returned when opening or most recently saving.
    pub fn revision(&self) -> &FileRevision {
        &self.revision
    }

    /// Returns the original line-ending policy; uniform line endings are continued on save, and mixed line endings are preserved segment by segment.
    pub fn line_ending(&self) -> LineEnding {
        self.line_ending
    }

    /// Returns the file identity; the endpoint value distinguishes local, SSH host, and container filesystems.
    pub fn endpoint(&self) -> &FileEndpoint {
        &self.endpoint
    }

    /// Read-only or truncated files can still be selected and copied, but editor writes are forbidden.
    pub fn is_readonly(&self) -> bool {
        self.readonly || self.truncated
    }

    /// Returns whether the opened file is incomplete due to the read limit, for the UI to show an actionable reopen hint.
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// Exposes a read-only snapshot of the state machine, for the save button, conflict hints, and close confirmation.
    pub fn phase(&self) -> EditorPhase {
        self.phase
    }

    /// Validates the save intent and freezes the editor snapshot, then produces the on-disk body per the original file line endings to preserve the dirty baseline.
    pub fn begin_save(
        &mut self,
        current_content: &str,
        resolution: SaveResolution,
    ) -> Result<EditorSaveCommand, EditorTransitionError> {
        if self.phase == EditorPhase::Saving {
            return Err(EditorTransitionError::SaveInProgress);
        }
        if self.phase == EditorPhase::OutcomeUnknown {
            return Err(EditorTransitionError::OutcomeUnknownRequiresReload);
        }
        if self.is_readonly() {
            return Err(EditorTransitionError::ReadOnly);
        }
        match resolution {
            SaveResolution::CompareRevision if self.phase == EditorPhase::Conflict => {
                return Err(EditorTransitionError::ConflictResolutionRequired);
            }
            SaveResolution::OverwriteAfterConflict if self.phase != EditorPhase::Conflict => {
                return Err(EditorTransitionError::OverwriteRequiresConflict);
            }
            SaveResolution::CompareRevision if !self.is_dirty(current_content) => {
                return Err(EditorTransitionError::NothingToSave);
            }
            _ => {}
        }

        let strategy = match resolution {
            SaveResolution::CompareRevision => {
                WriteTextStrategy::CompareRevision(self.revision.clone())
            }
            SaveResolution::OverwriteAfterConflict => WriteTextStrategy::ExplicitOverwrite,
        };
        let serialized_content = encode_line_endings(current_content, self.line_ending);
        if serialized_content.len() > MAX_EDITOR_BYTES {
            return Err(EditorTransitionError::ContentTooLarge);
        }
        let command = EditorSaveCommand {
            endpoint: self.endpoint.clone(),
            content: serialized_content,
            strategy,
        };
        self.pending_editor_content = Some(current_content.to_owned());
        self.phase = EditorPhase::Saving;
        Ok(command)
    }

    /// The save result advances the revision and editor snapshot baseline; subsequent input during async still stays dirty.
    pub fn save_succeeded(&mut self, result: WriteTextResult) -> Result<(), EditorTransitionError> {
        if self.phase != EditorPhase::Saving {
            return Err(EditorTransitionError::MissingPendingSave);
        }
        let content = self
            .pending_editor_content
            .take()
            .ok_or(EditorTransitionError::MissingPendingSave)?;
        self.saved_content = content;
        self.revision = result.revision;
        self.phase = EditorPhase::Ready;
        Ok(())
    }

    /// A failed save preserves the user body and promotes a revision conflict to a state requiring explicit reload or overwrite.
    pub fn save_failed(&mut self, conflict: bool) -> Result<(), EditorTransitionError> {
        if self.phase != EditorPhase::Saving || self.pending_editor_content.take().is_none() {
            return Err(EditorTransitionError::MissingPendingSave);
        }
        self.phase = if conflict {
            EditorPhase::Conflict
        } else {
            EditorPhase::Failed
        };
        Ok(())
    }

    /// An unknown commit result keeps the original revision and forbids saving again; the user must read back the file to confirm the real state first.
    pub fn save_outcome_unknown(&mut self) -> Result<(), EditorTransitionError> {
        if self.phase != EditorPhase::Saving || self.pending_editor_content.take().is_none() {
            return Err(EditorTransitionError::MissingPendingSave);
        }
        self.phase = EditorPhase::OutcomeUnknown;
        Ok(())
    }

    /// Reload is only allowed to replace the baseline when no save is in flight; the UI first confirms discarding dirty content as close protection.
    pub fn reload(&mut self, document: TextDocument) -> Result<(), EditorTransitionError> {
        if self.phase == EditorPhase::Saving {
            return Err(EditorTransitionError::ReloadWhileSaving);
        }
        *self = Self::open(document);
        Ok(())
    }
}

/// Converts editor input back to the original style for uniform-line-ending files; mixed line endings keep each existing separator directly.
fn encode_line_endings(content: &str, line_ending: LineEnding) -> String {
    match line_ending {
        LineEnding::Mixed => content.to_owned(),
        LineEnding::Lf => content.replace("\r\n", "\n"),
        LineEnding::Crlf => {
            let mut encoded = String::with_capacity(content.len());
            let mut characters = content.chars().peekable();
            while let Some(character) = characters.next() {
                match character {
                    '\r' if characters.peek() == Some(&'\n') => {
                        characters.next();
                        encoded.push_str("\r\n");
                    }
                    '\n' => encoded.push_str("\r\n"),
                    other => encoded.push(other),
                }
            }
            encoded
        }
    }
}

/// Closing a dirty tab must explicitly choose save, discard, or cancel; a tab being saved waits for completion before closing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseDecision {
    CloseNow,
    ConfirmUnsavedChanges,
    WaitForSave,
}

impl FileEditorSession {
    /// The close decision reuses the aggregate dirty flag and phase, ensuring tab close and window exit follow the same rule.
    pub fn close_decision(&self, current_content: &str) -> CloseDecision {
        if self.phase == EditorPhase::Saving {
            CloseDecision::WaitForSave
        } else if self.is_dirty(current_content) {
            CloseDecision::ConfirmUnsavedChanges
        } else {
            CloseDecision::CloseNow
        }
    }
}
