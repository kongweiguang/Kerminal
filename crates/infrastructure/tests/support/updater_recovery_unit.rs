//! The cross-process state of the restored storage is updated; all files are only written to separate temporary directories.
//!
//! @author kongweiguang

use std::{error::Error, fs, io, path::Path};

use kerminal_application::AppResult;
use kerminal_application::updates::{UpdateRecoveryId, UpdateRecoveryState};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

use super::{ReceiptState, RecoveryStore};

const MAX_ARTIFACT_BYTES: u64 = 1024 * 1024;
const VERIFIED_ARTIFACT: &[u8] = b"verified package bytes";

/// Retain the old version’s successful receipt files, ensuring that the new version can still read the persisted historical formats.
fn mark_awaiting_confirmation(
    store: &RecoveryStore,
    id: UpdateRecoveryId,
    installed_target_sha256: String,
) -> AppResult<()> {
    store.transition_receipt(
        id,
        ReceiptState::AwaitingConfirmation,
        Some(installed_target_sha256),
    )
}

/// In case of failure, the source code and I/O details will be displayed in a limited format. This helps in identifying Windows OS errors, without necessitating the display of detailed path information or package contents.
fn expect_recovery<T>(result: AppResult<T>, operation: &str) -> T {
    result.unwrap_or_else(|error| {
        panic!("{operation}: {}", bounded_error_chain(&error));
    })
}

/// Retains error chain location information, but only prints the kind/raw code related to I/O operations. This helps prevent the leakage of dynamic data from test logs.
fn bounded_error_chain(error: &(dyn Error + 'static)) -> String {
    const MAX_CHAIN_DEPTH: usize = 8;
    const MAX_DETAIL_CHARS: usize = 160;

    let mut entries = Vec::new();
    let mut current = Some(error);
    for depth in 0..MAX_CHAIN_DEPTH {
        let Some(cause) = current else {
            break;
        };
        let detail = if let Some(io_error) = cause.downcast_ref::<io::Error>() {
            format!(
                "io(kind={:?}, raw_os_error={:?})",
                io_error.kind(),
                io_error.raw_os_error()
            )
        } else {
            cause.to_string()
        };
        let bounded = detail.chars().take(MAX_DETAIL_CHARS).collect::<String>();
        entries.push(format!("{depth}:{bounded}"));
        current = cause.source();
    }
    if current.is_some() {
        entries.push("source chain truncated".to_owned());
    }
    entries.join(" -> ")
}

/// Create a recovery repository using a temporary root directory, to avoid accessing real user configurations or installation paths during testing.
fn store_at(root: &Path) -> RecoveryStore {
    expect_recovery(
        RecoveryStore::new(root.to_path_buf(), MAX_ARTIFACT_BYTES),
        "create isolated updater recovery store",
    )
}

/// The digest is calculated using the same lowercase encoding as used in generating the production recovery receipts. The value of this encoding is fixed, and corresponds to the expected value of the fixture.
fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
/// Before installation, submit an atomic release with the directory renamed. The receipt and signed artifacts will always be available together.
fn pending_artifact_and_receipt_are_committed_together() {
    let root = tempdir().expect("create temporary recovery root");
    let store = store_at(root.path());
    let id = UpdateRecoveryId::new();

    let record_dir = expect_recovery(
        store.persist_pending_bytes(id, "0.4.2", "windows-x86_64", VERIFIED_ARTIFACT),
        "persist verified package and receipt",
    );
    let visible = expect_recovery(
        store.list("0.4.1", "windows-x86_64", None),
        "list pending recovery",
    );

    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, id);
    assert_eq!(visible[0].state, UpdateRecoveryState::PendingConfirmation);
    assert_eq!(
        visible[0].artifact_sha256,
        digest(b"verified package bytes")
    );
    assert!(record_dir.join("verified-update.bin").is_file());
    assert!(record_dir.join("receipt.pending.json").is_file());
    assert_eq!(
        fs::read_dir(root.path())
            .expect("read recovery root")
            .count(),
        1
    );
}

#[test]
/// The production download path is directly sent from the signed memory bytes, thereby avoiding the presence of intermediate update packets without a durable owner.
fn verified_bytes_commit_as_a_readable_recovery_record() {
    let root = tempdir().expect("create temporary recovery root");
    let store = store_at(root.path());
    let id = UpdateRecoveryId::new();
    let bytes = b"signature-verified bytes";

    let directory = expect_recovery(
        store.persist_pending_bytes(id, "0.4.2", "windows-x86_64", bytes),
        "persist verified bytes",
    );
    let recovered = expect_recovery(store.read_verified_artifact(id), "verify artifact receipt");

    assert_eq!(recovered, bytes);
    assert_eq!(
        expect_recovery(
            store.list("0.4.1", "windows-x86_64", None),
            "list durable record",
        )[0]
        .artifact_sha256,
        digest(bytes)
    );
    assert!(directory.join("verified-update.bin").is_file());
}

#[test]
/// If the read-back before installation reveals that the package content has been replaced, it must be rejected and not passed to the SDK.
fn modified_verified_artifact_is_rejected_before_install() {
    let root = tempdir().expect("create temporary recovery root");
    let store = store_at(root.path());
    let id = UpdateRecoveryId::new();
    let directory = expect_recovery(
        store.persist_pending_bytes(id, "0.4.2", "windows-x86_64", b"original bytes"),
        "persist verified bytes",
    );
    fs::write(directory.join("verified-update.bin"), b"modified bytes")
        .expect("replace recovery artifact fixture");

    assert!(store.read_verified_artifact(id).is_err());
    assert!(directory.join("verified-update.bin").is_file());
}

#[test]
/// For both Windows versions and SDK targets, manual confirmation is still required. The artifact summary cannot be used as a substitute for the actual executable file’s summary.
fn installing_receipt_never_claims_windows_install_from_archive_digest() {
    let root = tempdir().expect("create temporary recovery root");
    let store = store_at(root.path());
    let id = UpdateRecoveryId::new();
    let record_dir = expect_recovery(
        store.persist_pending_bytes(id, "0.4.2", "windows-x86_64", VERIFIED_ARTIFACT),
        "persist pending recovery",
    );
    expect_recovery(store.mark_installing(id), "persist install boundary");

    let visible = expect_recovery(
        store.list("0.4.2", "windows-x86_64", None),
        "list version-matched recovery",
    );

    assert_eq!(visible.len(), 1);
    assert_eq!(
        visible[0].state,
        UpdateRecoveryState::VersionMatchedAwaitingConfirmation
    );
    assert!(record_dir.join("verified-update.bin").is_file());
    assert!(record_dir.join("receipt.installing.json").is_file());
}

#[test]
/// Failures that have been proven to be without side effects must be restored to a state where they can be read persistently, and can be re-entered into the “Pending” phase during the “Installing” process.
fn failed_no_effect_restores_pending_receipt_for_safe_retry() {
    let root = tempdir().expect("create temporary recovery root");
    let store = store_at(root.path());
    let id = UpdateRecoveryId::new();
    let record_dir = expect_recovery(
        store.persist_pending_bytes(id, "0.4.2", "windows-x86_64", VERIFIED_ARTIFACT),
        "persist pending recovery",
    );

    fs::write(
        record_dir.join("receipt.next.tmp"),
        b"interrupted transition",
    )
    .expect("seed stale legacy transition temp");
    expect_recovery(store.mark_installing(id), "persist install boundary");
    expect_recovery(store.restore_pending(id), "restore safe retry receipt");
    let visible = expect_recovery(
        store.list("0.4.1", "windows-x86_64", None),
        "list pending recovery",
    );

    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].state, UpdateRecoveryState::PendingConfirmation);
    assert!(record_dir.join("receipt.pending.json").is_file());
    assert!(!record_dir.join("receipt.installing.json").exists());
    expect_recovery(
        store.mark_installing(id),
        "persist second safe install attempt",
    );
    assert!(record_dir.join("receipt.installing.json").is_file());
}

#[test]
/// When the new process version or target does not match, the “Unknown” materials will be retained. These materials will not be automatically cleared, even if the SDK calls have already been initiated.
fn unknown_install_material_survives_restart_listing() {
    let root = tempdir().expect("create temporary recovery root");
    let store = store_at(root.path());
    let id = UpdateRecoveryId::new();
    let record_dir = expect_recovery(
        store.persist_pending_bytes(id, "0.4.2", "windows-x86_64", VERIFIED_ARTIFACT),
        "persist pending recovery",
    );
    expect_recovery(store.mark_installing(id), "persist install boundary");

    let visible = expect_recovery(
        store.list("0.4.1", "windows-x86_64", None),
        "list unresolved recovery",
    );

    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].state, UpdateRecoveryState::OutcomeUnknown);
    assert!(record_dir.join("verified-update.bin").is_file());
    assert!(record_dir.exists());
}

#[test]
/// The target summary is based on the actual values obtained from the target file after the SDK successfully returns the data. Only when these values match the expected values will an automatic confirmation occur, and the receipt will be cleared.
fn matching_returned_target_digest_confirms_and_removes_record() {
    let root = tempdir().expect("create temporary recovery root");
    let store = store_at(root.path());
    let id = UpdateRecoveryId::new();
    let record_dir = expect_recovery(
        store.persist_pending_bytes(id, "0.4.2", "macos-aarch64", VERIFIED_ARTIFACT),
        "persist pending recovery",
    );
    expect_recovery(store.mark_installing(id), "persist install boundary");
    expect_recovery(
        mark_awaiting_confirmation(&store, id, digest(b"installed executable bytes")),
        "persist SDK returned target digest",
    );

    assert!(record_dir.join("verified-update.bin").is_file());
    assert_eq!(
        expect_recovery(
            store.list(
                "0.4.2",
                "macos-aarch64",
                Some(&digest(b"installed executable bytes")),
            ),
            "reconcile installed target",
        ),
        Vec::new()
    );
    assert!(!record_dir.exists());
}

#[test]
/// When the returned result does not match the target summary, only the “Unknown” status will be retained. The packet summary will not be considered as the target file summary.
fn mismatched_returned_target_digest_stays_unknown() {
    let root = tempdir().expect("create temporary recovery root");
    let store = store_at(root.path());
    let id = UpdateRecoveryId::new();
    let record_dir = expect_recovery(
        store.persist_pending_bytes(id, "0.4.2", "linux-x86_64", VERIFIED_ARTIFACT),
        "persist pending recovery",
    );
    expect_recovery(store.mark_installing(id), "persist install boundary");
    expect_recovery(
        mark_awaiting_confirmation(&store, id, digest(b"new AppImage bytes")),
        "persist target digest",
    );

    let visible = expect_recovery(
        store.list("0.4.2", "linux-x86_64", Some(&digest(b"different file"))),
        "list target mismatch",
    );

    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].state, UpdateRecoveryState::OutcomeUnknown);
    assert!(
        record_dir
            .join("receipt.awaiting-confirmation.json")
            .is_file()
    );
}

#[test]
/// Only when the user explicitly confirms it will unknown records be deleted. The confirmation process does not trigger any installation logic.
fn explicit_acknowledgement_removes_only_the_selected_record() {
    let root = tempdir().expect("create temporary recovery root");
    let store = store_at(root.path());
    let id = UpdateRecoveryId::new();
    let record_dir = expect_recovery(
        store.persist_pending_bytes(id, "0.4.2", "windows-x86_64", VERIFIED_ARTIFACT),
        "persist pending recovery",
    );
    expect_recovery(store.mark_installing(id), "persist install boundary");

    expect_recovery(store.remove(id), "explicit user acknowledgement cleanup");

    assert!(!record_dir.exists());
    assert!(
        expect_recovery(
            store.list("0.4.2", "windows-x86_64", None),
            "refresh recovery list",
        )
        .is_empty()
    );
}

#[test]
/// When the receipt field is damaged, the original directory should be retained. Attempts to guess the status or automatically delete the installation package should be prevented.
fn corrupt_receipt_fails_closed_without_removing_artifact() {
    let root = tempdir().expect("create temporary recovery root");
    let store = store_at(root.path());
    let id = UpdateRecoveryId::new();
    let record_dir = expect_recovery(
        store.persist_pending_bytes(id, "0.4.2", "windows-x86_64", VERIFIED_ARTIFACT),
        "persist pending recovery",
    );
    fs::write(record_dir.join("receipt.pending.json"), b"{broken").expect("corrupt test receipt");

    assert!(store.list("0.4.2", "windows-x86_64", None).is_err());
    assert!(record_dir.join("verified-update.bin").is_file());
    assert!(record_dir.exists());
}

#[test]
/// Anchoring the package beyond the allowed limits will result in no visible recovery directories, thereby preventing incomplete data from being falsely identified as verified candidates.
fn oversized_artifact_is_not_committed() {
    let root = tempdir().expect("create temporary recovery root");
    let store = store_at(root.path());

    assert!(
        store
            .persist_pending_bytes(
                UpdateRecoveryId::new(),
                "0.4.2",
                "windows-x86_64",
                &vec![b'x'; MAX_ARTIFACT_BYTES as usize + 1],
            )
            .is_err()
    );
    assert_eq!(
        fs::read_dir(root.path())
            .expect("read recovery root")
            .count(),
        0
    );
}
