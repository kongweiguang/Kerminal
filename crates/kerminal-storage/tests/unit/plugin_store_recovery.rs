//! Verify the persistent records submitted by unknown parties, handle readbacks conservatively, and explicitly manage gate operations (v3 TOML status).
//! @author kongweiguang

use kerminal_core::model::plugins::PluginId;

use super::*;

/// By using independently configured roots and new coordinators, we can simulate the process of reopening the same plugin state in subsequent steps.
fn recovery_store(root: &Path) -> PluginStore {
    PluginStore::new(StorageCoordinator::new(root)).unwrap()
}

/// Define the unique v3 candidate state that is only activated in certain construction zones. This helps to avoid confusion with empty states or baseline states.
fn candidate_state(tag: &str) -> PluginStoreState {
    let mut state = PluginStoreState::default();
    state
        .enabled
        .insert(PluginId::parse(format!("acme.{tag}")).unwrap(), true);
    state
}

/// Serializes the v3 state into `state.toml` bytes.
fn toml_bytes(state: &PluginStoreState) -> Vec<u8> {
    toml::to_string_pretty(state).unwrap().into_bytes()
}

/// Insert the same unknown result before and after the atomic operation is performed. This ensures that the decision is based on readbacks, rather than any errors that may occur during the operation.
fn inject_unknown(store: &PluginStore, apply: bool) -> (PathBuf, PluginStoreState) {
    let current = store.load().unwrap();
    let mut candidate = current.state.clone();
    candidate
        .enabled
        .insert(PluginId::parse("acme.candidate").unwrap(), true);
    let directory = store.root().join("plugins");
    fs::create_dir_all(&directory).unwrap();
    let staged = directory.join("test-state-staged.toml");
    fs::write(&staged, toml_bytes(&candidate)).unwrap();
    let mode = if current.fingerprint.is_some() {
        CommitMode::ReplaceExisting
    } else {
        CommitMode::CreateNew
    };
    let result = commit_with_recovery(
        &directory,
        &staged,
        mode,
        current.fingerprint,
        &candidate,
        |source, destination, mode| {
            if apply {
                commit_staged_file(source, destination, mode)?;
            }
            Err(AtomicCommitError::CommitUnknown(io::Error::other(
                "injected",
            )))
        },
    );
    let Err(PluginStoreError::OutcomeUnknown {
        recovery_path,
        recovery_persisted: true,
    }) = result
    else {
        panic!("expected unknown outcome and persistent recovery record");
    };
    (recovery_path, candidate)
}

#[test]
/// Any effective unknown commits can be identified after a restart. No versions should be written to or cleared before processing these commits.
fn applied_unknown_survives_restart_and_blocks_writes_and_cleanup() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let (path, candidate) = inject_unknown(&store, true);
    drop(store);

    let reopened = recovery_store(root.path());
    assert_eq!(reopened.list_recoveries().unwrap(), vec![path.clone()]);
    let current = reopened.load().unwrap();
    assert_eq!(current.state, candidate);
    assert!(matches!(
        reopened.compare_and_swap(&current, current.state.clone()),
        Err(PluginStoreError::RecoveryRequired { .. })
    ));
    let called = std::cell::Cell::new(false);
    assert!(matches!(
        reopened.with_write_lock(|_| {
            called.set(true);
            Ok(())
        }),
        Err(PluginStoreError::RecoveryRequired { .. })
    ));
    assert!(!called.get());

    let inspection = reopened.inspect_recovery(&path).unwrap();
    assert_eq!(inspection.path(), path);
    assert_eq!(inspection.disposition(), PluginRecoveryDisposition::Applied);
    assert_eq!(inspection.candidate(), &candidate);
    assert_eq!(inspection.current().state, candidate);
    let accepted = reopened.resolve_recovery(&inspection).unwrap();
    assert_eq!(accepted.state, candidate);
    assert!(reopened.list_recoveries().unwrap().is_empty());

    let mut next = accepted.state.clone();
    let after_id = PluginId::parse("acme.after").unwrap();
    next.enabled.insert(after_id.clone(), true);
    let committed = reopened.compare_and_swap(&accepted, next).unwrap();
    assert_eq!(committed.state.enabled.get(&after_id), Some(&true));
}

#[test]
/// Authoritative documents still only indicate that certain settings are not currently active. No processing actions will be carried out on those settings secretly.
fn unchanged_baseline_is_not_applied_and_resolution_never_replays() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let initial = store.load().unwrap();
    let baseline = store
        .compare_and_swap(&initial, candidate_state("baseline"))
        .unwrap();
    let (path, candidate) = inject_unknown(&store, false);
    drop(store);
    let reopened = recovery_store(root.path());
    let inspection = reopened.inspect_recovery(&path).unwrap();
    assert_eq!(
        inspection.disposition(),
        PluginRecoveryDisposition::NotApplied
    );
    assert_eq!(inspection.current().state, baseline.state);
    assert_eq!(inspection.candidate(), &candidate);
    assert_eq!(
        reopened.resolve_recovery(&inspection).unwrap().state,
        baseline.state
    );
    assert_eq!(reopened.load().unwrap().state, baseline.state);
}

#[test]
/// For the first baseline created, it is necessary to separately evaluate whether it belongs to the old format or not.
fn absent_known_baseline_differs_from_legacy_unknown() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let (path, candidate) = inject_unknown(&store, false);
    let inspection = store.inspect_recovery(&path).unwrap();
    assert_eq!(
        inspection.disposition(),
        PluginRecoveryDisposition::NotApplied
    );
    store.resolve_recovery(&inspection).unwrap();

    let legacy = root.path().join("plugins/state-recovery-legacy.json");
    fs::write(&legacy, serde_json::to_vec_pretty(&candidate).unwrap()).unwrap();
    let inspection = store.inspect_recovery(&legacy).unwrap();
    assert_eq!(
        inspection.disposition(),
        PluginRecoveryDisposition::Indeterminate
    );
    fs::write(
        root.path().join("plugins/state.toml"),
        toml_bytes(&candidate),
    )
    .unwrap();
    let inspection = store.inspect_recovery(&legacy).unwrap();
    assert_eq!(inspection.disposition(), PluginRecoveryDisposition::Applied);
}

#[test]
/// When both ends are not equal, it’s necessary to retain the bifurcation evidence. Explicitly accepting the current state will not overwrite the existing file.
fn diverged_authoritative_state_is_preserved() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let (path, candidate) = inject_unknown(&store, false);
    let mut changed = candidate.clone();
    changed
        .enabled
        .insert(PluginId::parse("acme.diverged").unwrap(), false);
    let state_path = root.path().join("plugins/state.toml");
    fs::write(&state_path, toml_bytes(&changed)).unwrap();
    let inspection = store.inspect_recovery(&path).unwrap();
    assert_eq!(
        inspection.disposition(),
        PluginRecoveryDisposition::Diverged
    );
    assert_eq!(inspection.candidate(), &candidate);
    store.resolve_recovery(&inspection).unwrap();
    assert_eq!(store.load().unwrap().state, changed);
}

#[test]
/// After the check, any changes to the authoritative content will render the processed credentials ineffective. Therefore, it is necessary to retain the original materials for future use.
fn changed_authoritative_state_rejects_stale_inspection() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let (path, mut candidate) = inject_unknown(&store, false);
    let inspection = store.inspect_recovery(&path).unwrap();
    candidate
        .enabled
        .insert(PluginId::parse("acme.changed").unwrap(), true);
    fs::write(
        root.path().join("plugins/state.toml"),
        toml_bytes(&candidate),
    )
    .unwrap();
    assert!(matches!(
        store.resolve_recovery(&inspection),
        Err(PluginStoreError::Conflict)
    ));
    assert!(path.exists());
}

#[test]
/// Even if the new material is legal, if there are any changes to the content summary, the old material cannot be used to delete it.
fn changed_recovery_record_rejects_stale_inspection() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let (path, mut candidate) = inject_unknown(&store, false);
    let inspection = store.inspect_recovery(&path).unwrap();
    candidate
        .enabled
        .insert(PluginId::parse("acme.updated").unwrap(), true);
    fs::write(&path, serde_json::to_vec_pretty(&candidate).unwrap()).unwrap();
    assert!(matches!(
        store.resolve_recovery(&inspection),
        Err(PluginStoreError::Conflict)
    ));
    assert!(path.exists());
}

#[test]
/// Damaged files, directories, and files with the same name but larger sizes cannot be written to, and also cannot be deleted through the recovery interface.
fn invalid_recovery_entries_are_preserved_and_block_writes() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let directory = root.path().join("plugins");
    fs::create_dir_all(&directory).unwrap();
    let corrupt = directory.join("state-recovery-corrupt.json");
    let unsafe_directory = directory.join("STATE-RECOVERY-directory.JSON");
    let oversized = directory.join("state-recovery-large.json");
    fs::write(&corrupt, b"{broken").unwrap();
    fs::create_dir(&unsafe_directory).unwrap();
    File::create(&oversized)
        .unwrap()
        .set_len(MAX_RECOVERY_BYTES + 1)
        .unwrap();
    let discovered = store.list_recoveries().unwrap();
    assert_eq!(discovered.len(), 3);
    for path in [&corrupt, &unsafe_directory, &oversized] {
        assert!(discovered.contains(path));
        assert!(matches!(
            store.inspect_recovery(path),
            Err(PluginStoreError::InvalidRecovery { .. })
        ));
        assert!(path.exists());
    }
    let current = store.load().unwrap();
    assert!(matches!(
        store.compare_and_swap(&current, current.state.clone()),
        Err(PluginStoreError::RecoveryRequired { .. })
    ));
    assert_eq!(fs::read(&corrupt).unwrap(), b"{broken");
}

#[test]
/// Formats that are unknown, missing baselines, duplicate fields, and invalid summary data cannot be considered acceptable recovery evidence.
fn malformed_or_future_recovery_envelopes_remain_blocking() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let directory = root.path().join("plugins");
    fs::create_dir_all(&directory).unwrap();
    let candidate = serde_json::to_string(&candidate_state("malformed")).unwrap();
    let cases = [
        format!(r#"{{"recovery_schema":2,"base_fingerprint":null,"candidate":{candidate}}}"#),
        format!(r#"{{"recovery_schema":1,"candidate":{candidate}}}"#),
        format!(
            r#"{{"recovery_schema":1,"base_fingerprint":null,"base_fingerprint":null,"candidate":{candidate}}}"#
        ),
        format!(r#"{{"recovery_schema":1,"base_fingerprint":[1],"candidate":{candidate}}}"#),
        format!(
            r#"{{"recovery_schema":1,"base_fingerprint":null,"candidate":{candidate},"extra":0}}"#
        ),
    ];
    for (index, body) in cases.iter().enumerate() {
        let path = directory.join(format!("state-recovery-format-{index}.json"));
        fs::write(&path, body).unwrap();
        assert!(matches!(
            store.inspect_recovery(&path),
            Err(PluginStoreError::InvalidRecovery { .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), body.as_bytes());
    }
    let current = store.load().unwrap();
    assert!(matches!(
        store.compare_and_swap(&current, current.state.clone()),
        Err(PluginStoreError::RecoveryRequired { .. })
    ));
}

#[test]
/// When the authoritative state is damaged, no candidates can be verified or removed. It’s necessary to keep two copies of the original files in order to facilitate recovery.
fn corrupt_authoritative_state_preserves_recovery_record() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let (path, _) = inject_unknown(&store, false);
    let state_path = root.path().join("plugins/state.toml");
    fs::write(&state_path, b"not valid toml [").unwrap();
    assert!(matches!(
        store.inspect_recovery(&path),
        Err(PluginStoreError::InvalidState)
    ));
    assert!(path.exists());
    assert_eq!(fs::read(state_path).unwrap(), b"not valid toml [");
}

#[test]
/// Multiple records must be explicitly processed one by one to avoid the situation where the writing of one record prevents the gate from being unlocked for other records.
fn multiple_records_keep_gate_until_each_is_resolved() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let (first, candidate) = inject_unknown(&store, false);
    let second = root.path().join("plugins/state-recovery-legacy.json");
    fs::write(&second, serde_json::to_vec_pretty(&candidate).unwrap()).unwrap();
    assert_eq!(store.list_recoveries().unwrap().len(), 2);
    store
        .resolve_recovery(&store.inspect_recovery(&first).unwrap())
        .unwrap();
    let current = store.load().unwrap();
    assert!(matches!(
        store.compare_and_swap(&current, current.state.clone()),
        Err(PluginStoreError::RecoveryRequired { .. })
    ));
    store
        .resolve_recovery(&store.inspect_recovery(&second).unwrap())
        .unwrap();
    assert!(store.list_recoveries().unwrap().is_empty());
    store
        .compare_and_swap(&current, current.state.clone())
        .unwrap();
}

#[test]
/// It has been determined that both cases of failure to submit the data and those where the submission was successful are properly recorded for recovery. Any attempts to misrepresent failed attempts as unknown results will be prevented.
fn known_outcomes_clear_recovery_records() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let directory = root.path().join("plugins");
    fs::create_dir_all(&directory).unwrap();
    let staged = directory.join("test-state-staged.toml");
    let candidate = candidate_state("known");
    fs::write(&staged, toml_bytes(&candidate)).unwrap();
    let result = commit_with_recovery(
        &directory,
        &staged,
        CommitMode::CreateNew,
        None,
        &candidate,
        |_, _, _| {
            Err(AtomicCommitError::NotCommitted(io::Error::other(
                "injected",
            )))
        },
    );
    assert!(matches!(result, Err(PluginStoreError::Io(_))));
    assert!(store.list_recoveries().unwrap().is_empty());
    let current = store.load().unwrap();
    store
        .compare_and_swap(&current, current.state.clone())
        .unwrap();
    assert!(store.list_recoveries().unwrap().is_empty());
}

#[test]
/// The recovery of the record has not been completed yet; the status is still unknown. Any existing materials still need to be explicitly read back into the system.
fn unknown_recovery_publication_does_not_commit_state() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let directory = root.path().join("plugins");
    fs::create_dir_all(&directory).unwrap();
    let candidate = candidate_state("unknown-pub");
    let result = prepare_recovery(&directory, None, &candidate, |source, target, mode| {
        commit_staged_file(source, target, mode)?;
        Err(AtomicCommitError::CommitUnknown(io::Error::other(
            "injected",
        )))
    });
    let Err(PluginStoreError::RecoveryPreparationUnknown { recovery_path }) = result else {
        panic!("expected unknown preparation");
    };
    assert!(!directory.join("state.toml").exists());
    assert_eq!(
        store.list_recoveries().unwrap(),
        vec![recovery_path.clone()]
    );
    let inspection = store.inspect_recovery(&recovery_path).unwrap();
    assert_eq!(
        inspection.disposition(),
        PluginRecoveryDisposition::NotApplied
    );
    store.resolve_recovery(&inspection).unwrap();
    assert_eq!(store.load().unwrap().state, PluginStoreState::default());
}

#[test]
/// If cleanup fails after it has been submitted, the status must be exposed so that callers can avoid blindly repeating the same errors.
fn failed_recovery_cleanup_reports_committed_state() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let directory = root.path().join("plugins");
    fs::create_dir_all(&directory).unwrap();
    let candidate = candidate_state("cleanup-fail");
    let path = prepare_recovery(&directory, None, &candidate, commit_staged_file).unwrap();
    fs::write(directory.join("state.toml"), toml_bytes(&candidate)).unwrap();
    let result = finish_recovery_cleanup(Ok(()), path.clone(), |_| {
        Err(AtomicCommitError::NotCommitted(io::Error::other(
            "injected",
        )))
    });
    assert!(matches!(
        result,
        Err(PluginStoreError::RecoveryCleanupFailed {
            state_committed: true,
            deletion_unknown: false,
            ..
        })
    ));
    assert_eq!(store.list_recoveries().unwrap(), vec![path.clone()]);
    let current = store.load().unwrap();
    assert!(matches!(
        store.compare_and_swap(&current, current.state.clone()),
        Err(PluginStoreError::RecoveryRequired { .. })
    ));
    assert_eq!(
        store.inspect_recovery(&path).unwrap().disposition(),
        PluginRecoveryDisposition::Applied
    );
}

#[test]
/// After the deletion is completed, it is necessary to report whether the synchronization has been committed or not. Subsequently, the records must be re-identified.
fn unknown_recovery_cleanup_reports_both_outcomes() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let directory = root.path().join("plugins");
    fs::create_dir_all(&directory).unwrap();
    let candidate = candidate_state("unknown-cleanup");
    let path = prepare_recovery(&directory, None, &candidate, commit_staged_file).unwrap();
    let result =
        finish_recovery_cleanup(Err(io::Error::other("state failed")), path.clone(), |p| {
            fs::remove_file(p).unwrap();
            Err(AtomicCommitError::CommitUnknown(io::Error::other(
                "injected",
            )))
        });
    assert!(matches!(
        result,
        Err(PluginStoreError::RecoveryCleanupFailed {
            state_committed: false,
            deletion_unknown: true,
            ..
        })
    ));
    assert!(store.list_recoveries().unwrap().is_empty());
    assert_eq!(store.load().unwrap().state, PluginStoreState::default());
}

#[cfg(windows)]
#[test]
/// Windows Junction files should not be considered as readable recovery files, and their directory structures should also not be accessed.
fn junction_recovery_is_preserved() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let directory = root.path().join("plugins");
    fs::create_dir_all(&directory).unwrap();
    let target = root.path().join("outside");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("keep.txt"), b"keep").unwrap();
    let link = directory.join("state-recovery-junction.json");
    let output = std::process::Command::new("cmd.exe")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(&link)
        .arg(&target)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "junction creation failed: {output:?}"
    );
    assert_eq!(store.list_recoveries().unwrap(), vec![link.clone()]);
    assert!(matches!(
        store.inspect_recovery(&link),
        Err(PluginStoreError::InvalidRecovery { .. })
    ));
    let current = store.load().unwrap();
    assert!(matches!(
        store.compare_and_swap(&current, current.state.clone()),
        Err(PluginStoreError::RecoveryRequired { .. })
    ));
    assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"keep");
}

#[cfg(unix)]
#[test]
/// Static symbolic links must be treated as dangerous elements; their targets cannot be read from or deleted.
fn symbolic_link_recovery_is_preserved() {
    let root = tempfile::tempdir().unwrap();
    let store = recovery_store(root.path());
    let directory = root.path().join("plugins");
    fs::create_dir_all(&directory).unwrap();
    let target = root.path().join("outside.json");
    fs::write(&target, b"keep").unwrap();
    let link = directory.join("state-recovery-link.json");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(matches!(
        store.inspect_recovery(&link),
        Err(PluginStoreError::InvalidRecovery { .. })
    ));
    assert_eq!(fs::read(target).unwrap(), b"keep");
    assert_eq!(store.list_recoveries().unwrap(), vec![link]);
}
