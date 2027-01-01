//! Agent workspace journal has been restored and tested. Temporary directories are isolated from the user configuration root directory.
//!
//! @author kongweiguang

use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use kerminal_application::agents::{AgentWorkspaceDocumentKind, AgentWorkspaceRevision};
use kerminal_domain::{
    agents::{AgentProvider, AgentSession, AgentSessionLaunch, AgentSessionScope},
    identity::AgentSessionId,
};
use uuid::Uuid;

use super::*;

struct TestRoot(PathBuf);

impl TestRoot {
    /// Use a unique temporary path to store fault recovery samples, avoiding the need to share test results or delete user data.
    fn new() -> Self {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time follows the Unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "kerminal-agent-journal-{timestamp}-{}",
            Uuid::new_v4()
        ));
        fs::create_dir_all(&path).expect("temporary root is created");
        Self(path)
    }
}

impl Drop for TestRoot {
    /// Only the temporary root directory created during this test, which was assigned a random name, will be deleted.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The new sessions now have explicit fields for storing permissions. In the case of old sessions where such fields are missing, the same format can be restored from the CLI argv parameter.
///
/// @author kongweiguang
#[test]
fn permission_mode_round_trips_and_legacy_files_infer_from_launch_args() {
    use kerminal_domain::agents::AgentLaunchPermissionMode;

    let session = AgentSession::new(
        AgentSessionId::new(),
        AgentProvider::Codex,
        None,
        "Codex".to_owned(),
        "2026-10-27T00:00:00Z".to_owned(),
        "C:\\Users\\test\\.kerminal".to_owned(),
        "C:\\Users\\test\\.kerminal\\agents\\session".to_owned(),
        AgentSessionLaunch {
            command_label: "Codex".to_owned(),
            shell: "codex".to_owned(),
            args: vec!["--dangerously-bypass-approvals-and-sandbox".to_owned()],
            cwd: "C:\\Users\\test\\.kerminal\\agents\\session".to_owned(),
        },
        Some(AgentSessionScope::Global),
        None,
    )
    .expect("session launch snapshot is valid");
    let encoded = encode_agent_session_document(&session).expect("session encodes");
    let encoded_text = String::from_utf8(encoded).expect("TOML is UTF-8");
    assert!(encoded_text.contains("permission_mode = \"skipPermissions\""));

    let old_text = encoded_text.replace("permission_mode = \"skipPermissions\"\n", "");
    let restored = toml::from_str::<AgentSessionFile>(&old_text)
        .expect("legacy session without compatibility field decodes")
        .restore()
        .expect("legacy session restores from launch argv");
    assert_eq!(
        restored.permission_mode,
        AgentLaunchPermissionMode::SkipPermissions
    );
}

/// Create store and session directories, and return to the canonical root. The journal path will still be generated dynamically by the implementation.
async fn prepare_store() -> (
    TestRoot,
    AgentSessionStore,
    AgentSessionId,
    PathBuf,
    PathBuf,
) {
    let root = TestRoot::new();
    let store = AgentSessionStore::new(root.0.clone());
    let id = AgentSessionId::new();
    let session_root = store
        .create_session_root(&id)
        .await
        .expect("session directory is created");
    let canonical_root = fs::canonicalize(&root.0).expect("root canonicalizes");
    (root, store, id, canonical_root, session_root)
}

/// Write legitimate session data to the created isolated directory, providing realistic domain-specific input for testing purposes.
///
/// @author kongweiguang
fn write_valid_session(
    store: &AgentSessionStore,
    id: &AgentSessionId,
    session_root: &Path,
) -> (AgentSession, AgentWorkspaceRevision) {
    let session_root_text = session_root.to_string_lossy().into_owned();
    let session = AgentSession::new(
        id.clone(),
        AgentProvider::Codex,
        None,
        "Store classification test".to_owned(),
        "2026-10-27T00:00:00Z".to_owned(),
        store.workspace_root().to_string_lossy().into_owned(),
        session_root_text.clone(),
        AgentSessionLaunch {
            command_label: "Codex".to_owned(),
            shell: "codex".to_owned(),
            args: Vec::new(),
            cwd: session_root_text,
        },
        Some(AgentSessionScope::Global),
        None,
    )
    .expect("test session satisfies domain invariants");
    let contents = encode_agent_session_document(&session).expect("session encodes");
    let revision = revision_for_bytes(&contents);
    fs::write(session_root.join("session.toml"), contents).expect("valid session is written");
    (session, revision)
}

/// Create a sub-directory called "staging" for files of fixed types. After synchronizing the text and directory entries, then create the journal file again.
fn staged_entry(
    session_root: &std::path::Path,
    kind: AgentWorkspaceDocumentKind,
    before: Option<&[u8]>,
    after: &[u8],
) -> (WorkspaceTransactionEntry, PathBuf, PathBuf) {
    let target = session_root.join(relative_document_path(kind).iter().collect::<PathBuf>());
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).expect("target parent is created");
    }
    if let Some(before) = before {
        fs::write(&target, before).expect("before document is written");
    }
    let stage = stage_path_for(&target, &Uuid::new_v4()).expect("stage path is generated");
    write_new_synced_file(&stage, after).expect("stage content is synced");
    sync_directory(stage.parent().expect("stage has a parent")).expect("stage entry is synced");
    let entry = WorkspaceTransactionEntry {
        kind: document_kind_id(kind).to_owned(),
        target: relative_document_path_string(kind),
        staging: relative_to_session(session_root, &stage).expect("stage is in session root"),
        before_sha256: before.map(sha256_hex),
        after_sha256: sha256_hex(after),
    };
    (entry, target, stage)
}

/// Save both initial build targets and the context state. This ensures that any failures encountered during testing cover the entire directory structure as well as the CAS baseline.
///
/// @author kongweiguang
fn stage_first_creation(session_root: &Path, id: &AgentSessionId) -> WorkspaceTransactionJournal {
    let entries = [
        (AgentWorkspaceDocumentKind::Session, b"session".as_slice()),
        (AgentWorkspaceDocumentKind::Provider, b"provider".as_slice()),
        (
            AgentWorkspaceDocumentKind::McpEndpointContext,
            b"endpoint".as_slice(),
        ),
    ]
    .map(|(kind, contents)| staged_entry(session_root, kind, None, contents).0);
    let mut journal = WorkspaceTransactionJournal {
        schema_version: JOURNAL_SCHEMA_VERSION,
        agent_session_id: id.clone(),
        phase: WorkspaceTransactionPhase::Preparing,
        resume_attempt_id: None,
        entries: entries.into(),
    };
    write_journal(session_root, &journal, CommitMode::CreateNew).expect("publish Preparing");
    journal.phase = WorkspaceTransactionPhase::Prepared;
    journal
}

/// Simulate the situation where 1175 leaves two pre-release states: Prepared and Reclaimed. Verify that both reclaiming and application-level rollback are idempotent.
///
/// @author kongweiguang
#[tokio::test]
async fn first_creation_unknown_journal_replacement_releases_uncommitted_reservation() {
    for destination_disappears in [false, true] {
        let (_root, store, id, root, session_root) = prepare_store().await;
        let journal = stage_first_creation(&session_root, &id);
        let lock = store.storage.lock().expect("hold storage lock");
        let result =
            publish_prepared_journal(&root, &session_root, &id, &journal, |_, path, mode| {
                assert_eq!(mode, CommitMode::ReplaceExisting);
                if destination_disappears {
                    fs::remove_file(path).expect("simulate missing journal destination");
                }
                Err(AtomicCommitError::CommitUnknown(
                    std::io::Error::from_raw_os_error(1175),
                ))
            });
        drop(lock);
        assert_eq!(
            result.expect_err("creation did not commit").public_code(),
            PublicErrorCode::Infrastructure
        );
        assert!(!session_root.exists());
        assert!(
            store
                .list_sessions()
                .await
                .expect("list after cleanup")
                .is_empty()
        );
        store
            .remove_created_session_root(&id)
            .await
            .expect("application rollback is idempotent");
        assert_eq!(fs::read_dir(root.join("temp")).unwrap().count(), 0);
    }
}

/// When the atomic replacement is actually completed, even if an unknown result is returned, it is necessary to keep the Prepared state until a normal read-back or roll-back can be performed.
///
/// @author kongweiguang
#[tokio::test]
async fn first_creation_unknown_after_publication_retains_prepared_journal() {
    let (_test_root, store, id, root, session_root) = prepare_store().await;
    let journal = stage_first_creation(&session_root, &id);
    let _lock = store.storage.lock().expect("hold storage lock");
    let result =
        publish_prepared_journal(&root, &session_root, &id, &journal, |stage, path, mode| {
            let contents = fs::read(stage).unwrap();
            commit_staged_file(stage, path, mode)?;
            write_new_synced_file(stage, &contents).unwrap();
            Err(AtomicCommitError::CommitUnknown(
                std::io::Error::from_raw_os_error(1175),
            ))
        });
    assert_eq!(
        result
            .expect_err("the publication outcome is still unknown")
            .public_code(),
        PublicErrorCode::OutcomeUnknown
    );
    recover_workspace_transaction(&root, &session_root, &id).expect("Prepared rolls forward");
    assert_eq!(
        fs::read(session_root.join("session.toml")).unwrap(),
        b"session"
    );
    assert_eq!(
        fs::read(session_root.join("provider.toml")).unwrap(),
        b"provider"
    );
}

/// When the process terminates before it has been prepared, the “Preparing” phase should be sufficient to restore the availability of the list.
///
/// @author kongweiguang
#[tokio::test]
async fn list_recovers_first_creation_interrupted_during_preparing() {
    let (_test_root, store, id, root, session_root) = prepare_store().await;
    let _journal = stage_first_creation(&session_root, &id);
    assert!(
        store
            .list_sessions()
            .await
            .expect("recover Preparing")
            .is_empty()
    );
    assert!(!session_root.exists());
    assert_eq!(fs::read_dir(root.join("temp")).unwrap().count(), 0);
}

/// After the old list is cleared, any remaining isolated instances of the problem site need to be identified. It’s also necessary to ensure that any truly damaged components and external data are still visible.
///
/// @author kongweiguang
#[tokio::test]
async fn list_reclaims_only_proven_unpublished_creation() {
    for external_file in [None, Some("context/unrelated.txt"), Some("provider.toml")] {
        let (_test_root, store, id, root, session_root) = prepare_store().await;
        let journal = stage_first_creation(&session_root, &id);
        let stage = journal_stage_path(&session_root, &Uuid::new_v4());
        write_new_synced_file(&stage, &serde_json::to_vec(&journal).unwrap()).unwrap();
        recover_workspace_transaction(&root, &session_root, &id)
            .expect("simulate old Preparing cleanup");
        if let Some(file) = external_file {
            let path = session_root.join(file);
            fs::write(&path, b"external contents").unwrap();
            assert_eq!(
                store
                    .list_sessions()
                    .await
                    .expect_err("missing session is corruption")
                    .public_code(),
                PublicErrorCode::ConfigurationCorrupt
            );
            assert_eq!(fs::read(path).unwrap(), b"external contents");
            assert!(stage.exists());
        } else {
            assert!(
                store
                    .list_sessions()
                    .await
                    .expect("list recovers legacy residue")
                    .is_empty()
            );
            assert!(!session_root.exists());
            store
                .create_session_root(&id)
                .await
                .expect("bare directory simulates missing metadata");
            assert!(
                store
                    .list_sessions()
                    .await
                    .expect("a confirmed empty directory is skipped")
                    .is_empty()
            );
        }
    }
}

/// When a legitimate session is mixed with an empty directory without metadata or a journal, the empty directory cannot overwhelm the entire list.
///
/// @author kongweiguang
#[tokio::test]
async fn list_skips_empty_directory_and_preserves_valid_sessions() {
    let (_root, store, valid_id, _canonical_root, valid_root) = prepare_store().await;
    write_valid_session(&store, &valid_id, &valid_root);
    let empty_id = AgentSessionId::new();
    let empty_root = store
        .create_session_root(&empty_id)
        .await
        .expect("empty session directory is created");

    let sessions = store
        .list_sessions()
        .await
        .expect("an empty directory does not poison the valid session list");

    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].0.agent_session_id, valid_id);
    assert!(
        empty_root.exists(),
        "classification must not delete user data"
    );
}

/// A corrupted session.toml only isolates the current session. Valid sessions are still returned intact, and the corrupted file is not overwritten.
///
/// @author kongweiguang
#[tokio::test]
async fn list_skips_corrupt_metadata_and_preserves_valid_sessions() {
    let (_root, store, valid_id, _canonical_root, valid_root) = prepare_store().await;
    write_valid_session(&store, &valid_id, &valid_root);
    let corrupt_id = AgentSessionId::new();
    let corrupt_root = store
        .create_session_root(&corrupt_id)
        .await
        .expect("corrupt session directory is created");
    let corrupt_path = corrupt_root.join("session.toml");
    fs::write(&corrupt_path, b"this is not valid TOML = [").expect("bad TOML is written");

    let sessions = store
        .list_sessions()
        .await
        .expect("bad metadata is isolated to its own session");

    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].0.agent_session_id, valid_id);
    assert_eq!(
        fs::read(corrupt_path).expect("corrupt metadata remains readable"),
        b"this is not valid TOML = ["
    );
}

/// The session.toml file exists, but it cannot cover up errors during the transaction phase. Both list operations and read/write/delete operations for a single session must be protected with proper boundaries.
///
/// @author kongweiguang
#[tokio::test]
async fn protected_transaction_errors_are_not_classified_as_metadata_corruption() {
    #[derive(Clone, Copy)]
    enum Scenario {
        Conflict,
        OutcomeUnknown,
        CorruptJournal,
    }

    let scenarios = [
        (Scenario::Conflict, PublicErrorCode::Conflict),
        (Scenario::OutcomeUnknown, PublicErrorCode::OutcomeUnknown),
        (
            Scenario::CorruptJournal,
            PublicErrorCode::ConfigurationCorrupt,
        ),
    ];
    for (scenario, expected_code) in scenarios {
        let (_root, store, id, _canonical_root, session_root) = prepare_store().await;
        let (session, revision) = write_valid_session(&store, &id, &session_root);
        let session_path = session_root.join("session.toml");
        let original_session = fs::read(&session_path).expect("original session is readable");
        let (entry, target, stage) = staged_entry(
            &session_root,
            AgentWorkspaceDocumentKind::AgentInstructions,
            Some(b"before instructions"),
            b"prepared instructions",
        );
        let journal = WorkspaceTransactionJournal {
            schema_version: JOURNAL_SCHEMA_VERSION,
            agent_session_id: id.clone(),
            phase: WorkspaceTransactionPhase::Prepared,
            resume_attempt_id: None,
            entries: vec![entry],
        };
        let journal_path = session_root.join(JOURNAL_FILE);
        match scenario {
            Scenario::Conflict => {
                write_journal(&session_root, &journal, CommitMode::CreateNew)
                    .expect("prepared journal is durable");
                fs::write(&target, b"external instructions").expect("third hash causes conflict");
            }
            Scenario::OutcomeUnknown => {
                write_journal(&session_root, &journal, CommitMode::CreateNew)
                    .expect("prepared journal is durable");
                fs::remove_file(&stage).expect("missing stage makes commit outcome unknown");
            }
            Scenario::CorruptJournal => {
                fs::write(&journal_path, b"{ not valid JSON").expect("journal is corrupted");
            }
        }
        let original_journal = fs::read(&journal_path).expect("protected journal is readable");

        let list_error = store
            .list_sessions()
            .await
            .expect_err("list must fail closed for a protected transaction");
        assert_eq!(list_error.public_code(), expected_code);
        let read_error = store
            .read_session(&id)
            .await
            .expect_err("single-session read must return the transaction error");
        assert_eq!(read_error.public_code(), expected_code);

        let mut updated = session;
        updated.title = "must not overwrite protected session".to_owned();
        let write_error = store
            .write_files(
                id.clone(),
                vec![AgentWorkspaceFile {
                    kind: AgentWorkspaceFileKind::Document(AgentWorkspaceDocumentKind::Session),
                    path: session_path.clone(),
                    contents: encode_agent_session_document(&updated).expect("update encodes"),
                    expected_revision: revision,
                }],
            )
            .await
            .expect_err("write must not overwrite a protected session");
        assert_eq!(write_error.public_code(), expected_code);
        let delete_error = store
            .remove_created_session_root(&id)
            .await
            .expect_err("delete must not remove a protected session");
        assert_eq!(delete_error.public_code(), expected_code);

        assert_eq!(
            fs::read(&session_path).expect("session remains readable"),
            original_session
        );
        assert_eq!(
            fs::read(&journal_path).expect("journal remains readable"),
            original_journal
        );
        assert!(session_root.exists());
        match scenario {
            Scenario::Conflict => assert_eq!(
                fs::read(target).expect("external edit remains readable"),
                b"external instructions"
            ),
            Scenario::OutcomeUnknown => assert!(!stage.exists()),
            Scenario::CorruptJournal => assert!(stage.exists()),
        }
    }
}

/// When a process exits after a submission, the next read operation will involve rolling back the remaining files based on the journal file, and clearing any recovery materials associated with that process.
#[tokio::test]
async fn prepared_journal_rolls_forward_partial_commit() {
    let (_root, _store, id, canonical_root, session_root) = prepare_store().await;
    let (first, first_target, first_stage) = staged_entry(
        &session_root,
        AgentWorkspaceDocumentKind::AgentInstructions,
        Some(b"old instructions"),
        b"new instructions",
    );
    let (second, second_target, second_stage) = staged_entry(
        &session_root,
        AgentWorkspaceDocumentKind::ClaudeInstructions,
        Some(b"old Claude rules"),
        b"new Claude rules",
    );
    let journal = WorkspaceTransactionJournal {
        schema_version: JOURNAL_SCHEMA_VERSION,
        agent_session_id: id.clone(),
        phase: WorkspaceTransactionPhase::Prepared,
        resume_attempt_id: None,
        entries: vec![first, second],
    };
    write_journal(&session_root, &journal, CommitMode::CreateNew)
        .expect("prepared journal is durable");
    commit_staged_file(&first_stage, &first_target, CommitMode::ReplaceExisting)
        .expect("first document simulates the completed prefix");

    recover_workspace_transaction(&canonical_root, &session_root, &id)
        .expect("next access completes the transaction");

    assert_eq!(
        fs::read(&first_target).expect("first file remains"),
        b"new instructions"
    );
    assert_eq!(
        fs::read(&second_target).expect("second file is recovered"),
        b"new Claude rules"
    );
    assert!(!first_stage.exists());
    assert!(!second_stage.exists());
    assert!(!session_root.join(JOURNAL_FILE).exists());
}

/// Every “Prepared Entry” that encounters the third target hash must be stopped, and any unfinished transactions along with their associated external data should be retained.
#[tokio::test]
async fn third_hash_conflict_preserves_recovery_material() {
    for conflict_index in 0..2 {
        let (_root, _store, id, canonical_root, session_root) = prepare_store().await;
        let (first, first_target, first_stage) = staged_entry(
            &session_root,
            AgentWorkspaceDocumentKind::AgentInstructions,
            Some(b"before first"),
            b"prepared first",
        );
        let (second, second_target, second_stage) = staged_entry(
            &session_root,
            AgentWorkspaceDocumentKind::ClaudeInstructions,
            Some(b"before second"),
            b"prepared second",
        );
        let journal = WorkspaceTransactionJournal {
            schema_version: JOURNAL_SCHEMA_VERSION,
            agent_session_id: id.clone(),
            phase: WorkspaceTransactionPhase::Prepared,
            resume_attempt_id: None,
            entries: vec![first, second],
        };
        write_journal(&session_root, &journal, CommitMode::CreateNew)
            .expect("prepared journal is durable");
        let journal_path = session_root.join(JOURNAL_FILE);
        let journal_bytes = fs::read(&journal_path).expect("journal bytes are readable");

        // During the second conflict, the first item refers to the prefixes that have been submitted, but whose names have been renamed and removed from the staging area.
        if conflict_index == 1 {
            commit_staged_file(&first_stage, &first_target, CommitMode::ReplaceExisting)
                .expect("first document simulates the committed prefix");
        }
        let (conflict_target, external_contents) = if conflict_index == 0 {
            (&first_target, b"external first edit".as_slice())
        } else {
            (&second_target, b"external second edit".as_slice())
        };
        fs::write(conflict_target, external_contents).expect("external edit is simulated");

        let result = recover_workspace_transaction(&canonical_root, &session_root, &id);

        assert_eq!(
            result
                .expect_err("conflicting content blocks automatic recovery")
                .public_code(),
            kerminal_application::PublicErrorCode::Conflict
        );
        assert_eq!(
            fs::read(&journal_path).expect("conflict retains original journal"),
            journal_bytes
        );

        let targets = [&first_target, &second_target];
        let stages = [&first_stage, &second_stage];
        let before = [b"before first".as_slice(), b"before second".as_slice()];
        let after = [b"prepared first".as_slice(), b"prepared second".as_slice()];
        for index in 0..2 {
            if index < conflict_index {
                assert_eq!(
                    fs::read(targets[index])
                        .expect("committed target is readable")
                        .as_slice(),
                    after[index]
                );
                assert!(!stages[index].exists(), "committed stage was renamed away");
            } else if index == conflict_index {
                assert_eq!(
                    fs::read(targets[index])
                        .expect("external target remains readable")
                        .as_slice(),
                    external_contents
                );
                assert!(stages[index].is_file(), "conflicting stage is preserved");
            } else {
                assert_eq!(
                    fs::read(targets[index])
                        .expect("uncommitted target remains")
                        .as_slice(),
                    before[index]
                );
                assert!(stages[index].is_file(), "later stage is preserved");
            }
        }
    }
}

/// The crash occurs before the Prepared phase, resulting in only the staging files registered in the journal being cleared. The target documents remain unchanged.
#[tokio::test]
async fn preparing_journal_removes_only_its_partial_staging() {
    let (_root, _store, id, canonical_root, session_root) = prepare_store().await;
    let (entry, target, stage) = staged_entry(
        &session_root,
        AgentWorkspaceDocumentKind::AgentInstructions,
        Some(b"user content"),
        b"incomplete prepared output",
    );
    let journal = WorkspaceTransactionJournal {
        schema_version: JOURNAL_SCHEMA_VERSION,
        agent_session_id: id.clone(),
        phase: WorkspaceTransactionPhase::Preparing,
        resume_attempt_id: None,
        entries: vec![entry],
    };
    write_journal(&session_root, &journal, CommitMode::CreateNew)
        .expect("preparing journal is durable");

    recover_workspace_transaction(&canonical_root, &session_root, &id)
        .expect("preparing transaction is safely discarded");

    assert_eq!(
        fs::read(&target).expect("user document remains"),
        b"user content"
    );
    assert!(!stage.exists());
    assert!(!session_root.join(JOURNAL_FILE).exists());
}

/// Windows uses real handles to restore committed targets, and then confirms that normal read and write operations can continue to progress the transaction.
#[cfg(windows)]
#[tokio::test]
async fn committed_target_with_leftover_journal_recovers_for_next_read_and_write() {
    let (_root, store, id, _canonical_root, session_root) = prepare_store().await;
    let kind = AgentWorkspaceDocumentKind::McpEndpointContext;
    let before = br#"{"schemaVersion":1,"endpoint":null}"#;
    let after = br#"{"schemaVersion":1,"endpoint":"http://127.0.0.1:40137/mcp"}"#;
    let (entry, target, stage) = staged_entry(&session_root, kind, Some(before), after);
    let journal = WorkspaceTransactionJournal {
        schema_version: JOURNAL_SCHEMA_VERSION,
        agent_session_id: id.clone(),
        phase: WorkspaceTransactionPhase::Prepared,
        resume_attempt_id: None,
        entries: vec![entry],
    };
    write_journal(&session_root, &journal, CommitMode::CreateNew)
        .expect("prepared journal is durable");
    commit_staged_file(&stage, &target, CommitMode::ReplaceExisting)
        .expect("the target commit is complete but cleanup has not run");
    assert!(!stage.exists(), "rename consumed the staging file");

    let (contents, revision) = store
        .read_document_blocking(&id, kind, &target)
        .expect("the next read completes recovery");
    assert_eq!(
        contents.as_deref(),
        Some(std::str::from_utf8(after).unwrap())
    );
    assert!(!session_root.join(JOURNAL_FILE).exists());

    let updated = br#"{"schemaVersion":1,"endpoint":"http://127.0.0.1:40138/mcp"}"#;
    store
        .write_files_blocking(
            &id,
            vec![AgentWorkspaceFile {
                kind: AgentWorkspaceFileKind::Document(kind),
                path: target.clone(),
                contents: updated.to_vec(),
                expected_revision: revision,
            }],
        )
        .expect("a CAS write succeeds after recovery");
    assert_eq!(
        fs::read(&target).expect("updated document is readable"),
        updated
    );
    assert!(!session_root.join(JOURNAL_FILE).exists());
}

/// When writing permissions are not available, continue to report the issue as unknown and retain the journal record. Once the resource is released, the same transaction can be retried to restore the situation.
#[cfg(windows)]
#[tokio::test]
async fn committed_target_flush_failure_retains_journal_for_retry() {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_SHARE_READ: u32 = 0x0000_0001;

    let (_root, _store, id, canonical_root, session_root) = prepare_store().await;
    let kind = AgentWorkspaceDocumentKind::McpEndpointContext;
    let before = br#"{"schemaVersion":1,"endpoint":null}"#;
    let after = br#"{"schemaVersion":1,"endpoint":"http://127.0.0.1:40137/mcp"}"#;
    let (entry, target, stage) = staged_entry(&session_root, kind, Some(before), after);
    let journal = WorkspaceTransactionJournal {
        schema_version: JOURNAL_SCHEMA_VERSION,
        agent_session_id: id.clone(),
        phase: WorkspaceTransactionPhase::Prepared,
        resume_attempt_id: None,
        entries: vec![entry],
    };
    write_journal(&session_root, &journal, CommitMode::CreateNew)
        .expect("prepared journal is durable");
    commit_staged_file(&stage, &target, CommitMode::ReplaceExisting)
        .expect("the target commit is complete but cleanup has not run");
    let journal_path = session_root.join(JOURNAL_FILE);
    let journal_bytes = fs::read(&journal_path).expect("journal bytes are readable");
    let target_was_readonly = fs::metadata(&target)
        .expect("committed target metadata is readable")
        .permissions()
        .readonly();
    let read_handle = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&target)
        .expect("test handle allows reads while denying concurrent writes");

    let error = recover_workspace_transaction(&canonical_root, &session_root, &id)
        .expect_err("write-handle flush failure must leave recovery pending");
    let target_remains_readonly = fs::metadata(&target)
        .expect("failed recovery leaves target metadata readable")
        .permissions()
        .readonly();
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::OutcomeUnknown
    );
    assert_eq!(
        fs::read(&journal_path).expect("failed recovery retains journal"),
        journal_bytes
    );
    assert_eq!(fs::read(&target).expect("committed target remains"), after);
    assert_eq!(target_remains_readonly, target_was_readonly);

    drop(read_handle);
    recover_workspace_transaction(&canonical_root, &session_root, &id)
        .expect("the same journal is recoverable after write access returns");
    assert!(!journal_path.exists());
    assert_eq!(fs::read(&target).expect("committed target remains"), after);
}

/// When the Windows target document is in read-only mode, it still retains all historical evidence and original permissions. After the restrictions are lifted, the same transaction can be resumed.
#[cfg(windows)]
#[tokio::test]
async fn committed_readonly_target_retains_journal_and_permissions_for_retry() {
    let (_root, _store, id, canonical_root, session_root) = prepare_store().await;
    let kind = AgentWorkspaceDocumentKind::McpEndpointContext;
    let before = br#"{"schemaVersion":1,"endpoint":null}"#;
    let after = br#"{"schemaVersion":1,"endpoint":"http://127.0.0.1:40137/mcp"}"#;
    let (entry, target, stage) = staged_entry(&session_root, kind, Some(before), after);
    let journal = WorkspaceTransactionJournal {
        schema_version: JOURNAL_SCHEMA_VERSION,
        agent_session_id: id.clone(),
        phase: WorkspaceTransactionPhase::Prepared,
        resume_attempt_id: None,
        entries: vec![entry],
    };
    write_journal(&session_root, &journal, CommitMode::CreateNew)
        .expect("prepared journal is durable");
    commit_staged_file(&stage, &target, CommitMode::ReplaceExisting)
        .expect("the target commit is complete but cleanup has not run");

    let journal_path = session_root.join(JOURNAL_FILE);
    let journal_bytes = fs::read(&journal_path).expect("journal bytes are readable");
    let original_permissions = fs::metadata(&target)
        .expect("committed target metadata is readable")
        .permissions();
    let mut readonly_permissions = original_permissions.clone();
    readonly_permissions.set_readonly(true);
    fs::set_permissions(&target, readonly_permissions).expect("temporary target becomes read-only");

    let recovery = recover_workspace_transaction(&canonical_root, &session_root, &id);
    let readonly_after_recovery =
        fs::metadata(&target).map(|metadata| metadata.permissions().readonly());
    let restore_permissions = fs::set_permissions(&target, original_permissions);

    restore_permissions.expect("restore only the temporary test file permissions");
    let error = recovery.expect_err("read-only target must keep recovery pending");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::OutcomeUnknown
    );
    assert!(
        readonly_after_recovery.expect("target metadata remains readable"),
        "recovery must not change the user's target permissions"
    );
    assert_eq!(
        fs::read(&journal_path).expect("failed recovery retains journal"),
        journal_bytes
    );
    assert_eq!(fs::read(&target).expect("committed target remains"), after);

    recover_workspace_transaction(&canonical_root, &session_root, &id)
        .expect("the same journal is recoverable after write access returns");
    assert!(!journal_path.exists());
    assert_eq!(fs::read(&target).expect("committed target remains"), after);
}

/// When restoring the actual Prepared Checkpoint Journal, it is necessary to verify the data using hashes. Additionally, the final Committed marker should be rolled forward accordingly.
///
/// @author kongweiguang
#[test]
fn resume_checkpoint_journal_recovers_intended_files_and_committed_marker() {
    let root = TestRoot::new();
    let store = AgentSessionStore::new(root.0.clone());
    let id = AgentSessionId::new();
    let session_root = store.session_root(&id).expect("session path is safe");
    fs::create_dir_all(&session_root).expect("isolated session directory is created");
    let canonical_root = fs::canonicalize(&root.0).expect("root canonicalizes");

    let session_before = b"base session bytes";
    let session_after = b"intended session bytes";
    let provider_before = b"base provider bytes";
    let provider_after = b"intended provider bytes";
    let (session_entry, session_target, session_stage) = staged_entry(
        &session_root,
        AgentWorkspaceDocumentKind::Session,
        Some(session_before),
        session_after,
    );
    let (provider_entry, provider_target, _) = staged_entry(
        &session_root,
        AgentWorkspaceDocumentKind::Provider,
        Some(provider_before),
        provider_after,
    );
    let attempt_id = Uuid::new_v4();
    let prepared_checkpoint = AgentResumeCheckpointFile::from_checkpoint(
        &id,
        AgentResumeCheckpoint {
            attempt_id,
            terminal_session_id: kerminal_domain::identity::SessionId::new(),
            base_session_revision: revision_for_bytes(session_before),
            base_provider_revision: revision_for_bytes(provider_before),
            intended_session_revision: revision_for_bytes(session_after),
            intended_provider_revision: revision_for_bytes(provider_after),
            phase: AgentResumeCheckpointPhase::Prepared,
        },
    )
    .expect("typed checkpoint hashes are valid");
    let prepared_bytes = encode_resume_checkpoint_file(&prepared_checkpoint)
        .expect("prepared checkpoint serializes");
    let mut committed_checkpoint = prepared_checkpoint;
    committed_checkpoint.phase = AgentResumeCheckpointFilePhase::Committed;
    let committed_bytes = encode_resume_checkpoint_file(&committed_checkpoint)
        .expect("committed checkpoint serializes");
    let checkpoint_target = session_root.join(RESUME_CHECKPOINT_FILE);
    fs::write(&checkpoint_target, &prepared_bytes).expect("prepared marker is durable");
    let checkpoint_stage = stage_path_for(&checkpoint_target, &Uuid::new_v4())
        .expect("checkpoint staging path is generated");
    write_new_synced_file(&checkpoint_stage, &committed_bytes)
        .expect("committed marker staging is synced");
    let checkpoint_entry = WorkspaceTransactionEntry {
        kind: "resume_checkpoint".to_owned(),
        target: RESUME_CHECKPOINT_FILE.to_owned(),
        staging: relative_to_session(&session_root, &checkpoint_stage)
            .expect("checkpoint stage is contained"),
        before_sha256: Some(sha256_hex(&prepared_bytes)),
        after_sha256: sha256_hex(&committed_bytes),
    };
    let journal = WorkspaceTransactionJournal {
        schema_version: JOURNAL_SCHEMA_VERSION,
        agent_session_id: id.clone(),
        phase: WorkspaceTransactionPhase::Prepared,
        resume_attempt_id: Some(attempt_id),
        entries: vec![session_entry, provider_entry, checkpoint_entry],
    };
    write_journal(&session_root, &journal, CommitMode::CreateNew)
        .expect("resume journal is durable");
    commit_staged_file(&session_stage, &session_target, CommitMode::ReplaceExisting)
        .expect("the transaction has a committed prefix before recovery");

    recover_workspace_transaction(&canonical_root, &session_root, &id)
        .expect("the same journal rolls forward remaining intended files");

    assert_eq!(
        fs::read(&session_target).expect("session is readable"),
        session_after
    );
    assert_eq!(
        fs::read(&provider_target).expect("provider is readable"),
        provider_after
    );
    let snapshot = read_resume_checkpoint_snapshot(&canonical_root, &session_root, &id)
        .expect("committed checkpoint validates")
        .expect("committed checkpoint remains");
    assert_eq!(snapshot.checkpoint.attempt_id, attempt_id);
    assert_eq!(
        snapshot.checkpoint.phase,
        AgentResumeCheckpointPhase::Committed
    );
    assert!(!session_root.join(JOURNAL_FILE).exists());
}

/// Old journals that lack the newly added attemptId field must still be deserialized into ordinary workspace transactions.
///
/// @author kongweiguang
#[test]
fn legacy_journal_without_resume_attempt_id_remains_compatible() {
    let id = AgentSessionId::new();
    let bytes = serde_json::json!({
        "schemaVersion": JOURNAL_SCHEMA_VERSION,
        "agentSessionId": id,
        "phase": "prepared",
        "entries": []
    });
    let journal = serde_json::from_value::<WorkspaceTransactionJournal>(bytes)
        .expect("legacy journal without attemptId still parses");
    assert_eq!(journal.resume_attempt_id, None);
}

/// For new journals that include the “attempt” field, it is essential to follow the order of Session, Provider, and Committed Checkpoint strictly.
///
/// @author kongweiguang
#[tokio::test]
async fn resume_journal_requires_committed_checkpoint_last() {
    let (_root, _store, id, _canonical_root, session_root) = prepare_store().await;
    let (session, _, _) = staged_entry(
        &session_root,
        AgentWorkspaceDocumentKind::Session,
        Some(b"old session"),
        b"new session",
    );
    let (provider, _, _) = staged_entry(
        &session_root,
        AgentWorkspaceDocumentKind::Provider,
        Some(b"old provider"),
        b"new provider",
    );
    let checkpoint_target = session_root.join(RESUME_CHECKPOINT_FILE);
    let checkpoint_stage = stage_path_for(&checkpoint_target, &Uuid::new_v4())
        .expect("checkpoint staging path is generated");
    let checkpoint = WorkspaceTransactionEntry {
        kind: "resume_checkpoint".to_owned(),
        target: RESUME_CHECKPOINT_FILE.to_owned(),
        staging: relative_to_session(&session_root, &checkpoint_stage)
            .expect("checkpoint stage stays inside session root"),
        before_sha256: Some(sha256_hex(b"prepared marker")),
        after_sha256: sha256_hex(b"committed marker"),
    };
    let journal = WorkspaceTransactionJournal {
        schema_version: JOURNAL_SCHEMA_VERSION,
        agent_session_id: id.clone(),
        phase: WorkspaceTransactionPhase::Prepared,
        resume_attempt_id: Some(Uuid::new_v4()),
        entries: vec![session.clone(), provider.clone(), checkpoint.clone()],
    };
    validate_journal(&journal, &session_root, &id)
        .expect("committed checkpoint is valid only as final journal entry");

    let reordered = WorkspaceTransactionJournal {
        entries: vec![session, checkpoint, provider],
        ..journal
    };
    assert!(validate_journal(&reordered, &session_root, &id).is_err());
}
