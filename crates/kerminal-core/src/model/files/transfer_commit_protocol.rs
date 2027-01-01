//! Per-item commit state for multi-item transfers; receipts, cancellable windows, and the final result barrier are constrained by domain rules.
//!
//! @author kongweiguang

use crate::model::files::transfer_outcome::{TransferCommitSummary, TransferCommitSummaryOverflow};

/// A single atomic commit receipt or final result has not yet formed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitPhase {
    Ready,
    ItemInProgress,
    BetweenItems,
    Finalized,
    OutcomeUnknown,
}

/// State transitions violating commit boundaries must be rejected; ordering conventions must not be used to fake results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferCommitTransitionError {
    ItemAlreadyInProgress,
    NoItemInProgress,
    CancellationRequested,
    NoConfirmedReceipt,
    NoChangesNotAllowed,
    AlreadyFinalized,
    OutcomeUnknown,
    SummaryOverflow,
}

/// Directory merge keeps a confirmation count item by item; unknown items are not counted and cannot be safely auto-retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferCommitProtocol {
    phase: CommitPhase,
    summary: TransferCommitSummary,
    cancel_requested: bool,
}

impl Default for TransferCommitProtocol {
    /// A new task starts from the phase where no target commit has begun.
    fn default() -> Self {
        Self {
            phase: CommitPhase::Ready,
            summary: TransferCommitSummary::empty(),
            cancel_requested: false,
        }
    }
}

impl TransferCommitProtocol {
    /// Only an unfinished multi-item task can begin the next commit, preventing writes to the target after the final barrier.
    pub fn begin_item(&mut self) -> Result<(), TransferCommitTransitionError> {
        if self.cancel_requested {
            return Err(TransferCommitTransitionError::CancellationRequested);
        }
        match self.phase {
            CommitPhase::Ready | CommitPhase::BetweenItems => {
                self.phase = CommitPhase::ItemInProgress;
                Ok(())
            }
            CommitPhase::ItemInProgress => {
                Err(TransferCommitTransitionError::ItemAlreadyInProgress)
            }
            CommitPhase::Finalized => Err(TransferCommitTransitionError::AlreadyFinalized),
            CommitPhase::OutcomeUnknown => Err(TransferCommitTransitionError::OutcomeUnknown),
        }
    }

    /// Records the user cancellation intent; the current atomic item awaits an explicit receipt, and between items subsequent target modifications are blocked.
    pub fn request_cancel(&mut self) {
        if !matches!(
            self.phase,
            CommitPhase::Finalized | CommitPhase::OutcomeUnknown
        ) {
            self.cancel_requested = true;
        }
    }

    /// After receiving an explicit receipt for a single target commit, updates the summary and opens the between-item cancellation window.
    pub fn record_confirmed_receipt(
        &mut self,
        committed_bytes: u64,
    ) -> Result<TransferCommitSummary, TransferCommitTransitionError> {
        if self.phase != CommitPhase::ItemInProgress {
            return Err(TransferCommitTransitionError::NoItemInProgress);
        }
        let mut next = self.summary;
        next.record_confirmed_entry(committed_bytes)
            .map_err(|TransferCommitSummaryOverflow| {
                TransferCommitTransitionError::SummaryOverflow
            })?;
        self.summary = next;
        self.phase = CommitPhase::BetweenItems;
        Ok(self.summary)
    }

    /// Releases the permission when the server explicitly rejects the current item with no side effects, not disguising an existing target as a commit receipt.
    pub fn confirm_item_unchanged(
        &mut self,
    ) -> Result<TransferCommitSummary, TransferCommitTransitionError> {
        if self.phase != CommitPhase::ItemInProgress {
            return Err(TransferCommitTransitionError::NoItemInProgress);
        }
        self.phase = if self.summary.is_empty() {
            CommitPhase::Ready
        } else {
            CommitPhase::BetweenItems
        };
        Ok(self.summary)
    }

    /// Revokes a commit permission not yet delivered to the backend; callable only when the control channel can prove the caller did not receive the permission.
    pub fn abort_unacknowledged_item(
        &mut self,
    ) -> Result<TransferCommitSummary, TransferCommitTransitionError> {
        if self.phase != CommitPhase::ItemInProgress {
            return Err(TransferCommitTransitionError::NoItemInProgress);
        }
        self.phase = if self.summary.is_empty() {
            CommitPhase::Ready
        } else {
            CommitPhase::BetweenItems
        };
        Ok(self.summary)
    }

    /// After the backend confirms all target items are receipted, enters the final protection zone, allowing the final receipt and a late cancellation race to converge.
    pub fn finish_receipts(
        &mut self,
    ) -> Result<TransferCommitSummary, TransferCommitTransitionError> {
        match self.phase {
            CommitPhase::BetweenItems if !self.summary.is_empty() => {
                self.phase = CommitPhase::Finalized;
                Ok(self.summary)
            }
            CommitPhase::Ready | CommitPhase::BetweenItems => {
                Err(TransferCommitTransitionError::NoConfirmedReceipt)
            }
            CommitPhase::ItemInProgress => {
                Err(TransferCommitTransitionError::ItemAlreadyInProgress)
            }
            CommitPhase::Finalized => Err(TransferCommitTransitionError::AlreadyFinalized),
            CommitPhase::OutcomeUnknown => Err(TransferCommitTransitionError::OutcomeUnknown),
        }
    }

    /// Ends the task when a full directory traversal produced no target changes, without faking a receipt or modifying extra target attributes.
    pub fn finish_no_changes(
        &mut self,
    ) -> Result<TransferCommitSummary, TransferCommitTransitionError> {
        if self.cancel_requested {
            return Err(TransferCommitTransitionError::CancellationRequested);
        }
        match self.phase {
            CommitPhase::Ready if self.summary.is_empty() => {
                self.phase = CommitPhase::Finalized;
                Ok(self.summary)
            }
            CommitPhase::ItemInProgress => {
                Err(TransferCommitTransitionError::ItemAlreadyInProgress)
            }
            CommitPhase::Finalized => Err(TransferCommitTransitionError::AlreadyFinalized),
            CommitPhase::OutcomeUnknown => Err(TransferCommitTransitionError::OutcomeUnknown),
            CommitPhase::Ready | CommitPhase::BetweenItems => {
                Err(TransferCommitTransitionError::NoChangesNotAllowed)
            }
        }
    }

    /// Ends retry eligibility when no receipt can be obtained during commit, preserving statistics of previously explicitly completed items.
    pub fn mark_outcome_unknown(
        &mut self,
    ) -> Result<TransferCommitSummary, TransferCommitTransitionError> {
        if self.phase != CommitPhase::ItemInProgress {
            return Err(TransferCommitTransitionError::NoItemInProgress);
        }
        self.phase = CommitPhase::OutcomeUnknown;
        Ok(self.summary)
    }

    /// Cancellation is allowed between items; a pending commit receipt, final-result wait, and unknown result cannot be overridden by cancellation.
    pub const fn cancellation_is_deferred(self) -> bool {
        matches!(
            self.phase,
            CommitPhase::ItemInProgress | CommitPhase::Finalized | CommitPhase::OutcomeUnknown
        )
    }

    /// Queries whether cancellation has been requested; the backend ends between items accordingly without discarding the current atomic commit.
    pub const fn cancellation_requested(self) -> bool {
        self.cancel_requested
    }

    /// Returns true only when the target operation has not yet received an explicit receipt, for the application queue to arbitrate cancellation timing.
    pub const fn item_in_progress(self) -> bool {
        matches!(self.phase, CommitPhase::ItemInProgress)
    }

    /// Cancellable or able to start the next item once the previous item receipt is received and no final barrier is present.
    pub const fn between_items(self) -> bool {
        matches!(self.phase, CommitPhase::BetweenItems)
    }

    /// Safe auto-retry is possible only when there are no committed items and the current result uncertainty has been ruled out.
    pub const fn can_retry_safely(self) -> bool {
        !self.cancel_requested
            && !matches!(
                self.phase,
                CommitPhase::ItemInProgress | CommitPhase::Finalized | CommitPhase::OutcomeUnknown
            )
            && self.summary.is_empty()
    }

    /// Reads the confirmed target result; failure or cancelled states can also continue to project this summary.
    pub const fn summary(self) -> TransferCommitSummary {
        self.summary
    }

    /// After the result barrier completes, no further commit is allowed, ensuring success and late cancellation have a single verdict.
    pub const fn is_finalized(self) -> bool {
        matches!(self.phase, CommitPhase::Finalized)
    }

    /// When an unconfirmed item result is unknown, the state machine rejects auto-retry and requires a target readback or manual inspection.
    pub const fn is_outcome_unknown(self) -> bool {
        matches!(self.phase, CommitPhase::OutcomeUnknown)
    }
}
