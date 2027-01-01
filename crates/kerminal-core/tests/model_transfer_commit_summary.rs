//! The confirmed commit summary reflects only target-item receipts, counted separately from transfer/staging progress.
//!
//! @author kongweiguang

#[path = "../src/model/files/transfer_outcome.rs"]
mod transfer_outcome;

use transfer_outcome::{TransferCommitSummary, TransferCommitSummaryOverflow};

/// Directory creation and empty files both count as committed items; only file content increases bytes.
#[test]
fn confirmed_entries_and_bytes_are_distinct() {
    let mut summary = TransferCommitSummary::empty();
    summary
        .record_confirmed_entry(0)
        .expect("directory receipt");
    summary
        .record_confirmed_entry(0)
        .expect("empty-file receipt");
    summary
        .record_confirmed_entry(8192)
        .expect("file commit receipt");

    assert_eq!(summary.committed_entries(), 3);
    assert_eq!(summary.committed_bytes(), 8192);
    assert!(!summary.is_empty());
}

/// Summary merging only increases the count of explicitly receipted items.
#[test]
fn merge_adds_only_confirmed_summaries() {
    let mut previous = TransferCommitSummary::empty();
    previous.record_confirmed_entry(5).expect("first file");
    let mut current = TransferCommitSummary::empty();
    current.record_confirmed_entry(7).expect("second file");

    previous.merge(current).expect("counts fit");
    assert_eq!(previous.committed_entries(), 2);
    assert_eq!(previous.committed_bytes(), 12);
}

/// Overflow must not saturate and masquerade as an exact partial commit result.
#[test]
fn overflow_is_reported_without_saturating() {
    let mut summary = TransferCommitSummary::empty();
    summary
        .record_confirmed_entry(u64::MAX)
        .expect("maximum byte count");
    assert_eq!(
        summary.record_confirmed_entry(1),
        Err(TransferCommitSummaryOverflow),
    );
    assert_eq!(summary.committed_entries(), 1);
    assert_eq!(summary.committed_bytes(), u64::MAX);
}
