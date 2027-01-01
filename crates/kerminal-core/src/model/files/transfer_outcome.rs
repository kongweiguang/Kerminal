//! Confirmed result summary for directory transfers with multiple independent commits; staging bytes are not mistaken for changed targets.
//!
//! @author kongweiguang

/// Counts only target items that received an explicit commit receipt; uncertain receipts must be reported separately by the caller as CommitUnknown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransferCommitSummary {
    committed_entries: u64,
    committed_bytes: u64,
}

/// Count overflow indicates an abnormal caller lifecycle or count source; must not saturate and fake a precise summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferCommitSummaryOverflow;

impl TransferCommitSummary {
    /// Creates an empty summary, suitable for a task that has not entered any target commit.
    pub const fn empty() -> Self {
        Self {
            committed_entries: 0,
            committed_bytes: 0,
        }
    }

    /// Increments the count after a single commit is explicitly completed; directory items pass zero bytes, file items pass their confirmed size.
    pub fn record_confirmed_entry(
        &mut self,
        committed_bytes: u64,
    ) -> Result<(), TransferCommitSummaryOverflow> {
        let entries = self
            .committed_entries
            .checked_add(1)
            .ok_or(TransferCommitSummaryOverflow)?;
        let bytes = self
            .committed_bytes
            .checked_add(committed_bytes)
            .ok_or(TransferCommitSummaryOverflow)?;
        self.committed_entries = entries;
        self.committed_bytes = bytes;
        Ok(())
    }

    /// Merges another confirmed summary, to uniformly project terminal information across multiple transfer phases.
    pub fn merge(&mut self, other: Self) -> Result<(), TransferCommitSummaryOverflow> {
        let entries = self
            .committed_entries
            .checked_add(other.committed_entries)
            .ok_or(TransferCommitSummaryOverflow)?;
        let bytes = self
            .committed_bytes
            .checked_add(other.committed_bytes)
            .ok_or(TransferCommitSummaryOverflow)?;
        self.committed_entries = entries;
        self.committed_bytes = bytes;
        Ok(())
    }

    /// Returns the number of files and directory items explicitly committed, excluding staging files or unknown receipts.
    pub const fn committed_entries(self) -> u64 {
        self.committed_entries
    }

    /// Returns the byte count of the above committed files; directory items themselves add no byte statistics.
    pub const fn committed_bytes(self) -> u64 {
        self.committed_bytes
    }

    /// An empty summary maps safely to no confirmed target changes yet.
    pub const fn is_empty(self) -> bool {
        self.committed_entries == 0 && self.committed_bytes == 0
    }
}
