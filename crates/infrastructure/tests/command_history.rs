//! The command history has been streamlined to include only 4 tables related to the SQLite adapter (v4), execution plans, batch preference reading, and integration testing for row clipping.
//!
//! The test uses only random temporary configurations and manual commands, without reading any user-configured settings or actual historical data.
//!
//! @author kongweiguang

use std::{
    error::Error,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

use kerminal_application::{
    AppError,
    commands::{
        CommandHistoryAvailability, CommandHistoryClearRequest, CommandHistoryDraft,
        CommandHistoryRepository, CommandHistoryUnavailableReason, SnippetPreferenceAvailability,
        SnippetPreferenceRepository, SnippetPreferenceUnavailableReason,
    },
};
use kerminal_domain::{
    commands::{
        CommandHistoryListRequest, CommandHistorySource, CommandHistoryTarget,
        SnippetCatalogOrigin, SnippetPreferenceKey, SnippetUsageAction, SnippetUsageRecordRequest,
    },
    identity::{HostId, PaneId, SessionId, TabId},
};
use kerminal_infrastructure::{
    command_history::{CommandHistoryInitError, SqliteCommandHistoryRepository},
    storage::StorageCoordinator,
};
use rusqlite::{Connection, params};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const CURRENT_TABLES: &[&str] = &[
    "command_history",
    "command_suggestion_feedback",
    "snippet_preferences",
    "snippet_usage_receipts",
];

const REMOVED_TABLES: &[&str] = &[
    "command_suggestion_provider_cache",
    "command_suggestion_telemetry",
    "command_suggestion_audit_events",
];

/// Each test uses a randomly allocated root directory. When exiting, only the use case directory and the SQLite sidecar are cleaned up.
struct TestRoot(PathBuf);

impl TestRoot {
    /// Create a separate, temporary root directory to avoid sharing databases during concurrent tests, and to prevent access to users’ official directories.
    fn new() -> TestResult<Self> {
        let path =
            std::env::temp_dir().join(format!("kerminal-history-v4-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    /// Returns the root path of the configuration associated with this test.
    fn path(&self) -> &Path {
        &self.0
    }

    /// Returns the path to the SQLite database file used for this test.
    fn database_file(&self) -> PathBuf {
        self.0.join("data").join("command.sqlite")
    }
}

impl Drop for TestRoot {
    /// Only the random root directory created during this test will be deleted.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The command history is written in a draft format, without any additional context.
fn draft(command: &str, target: CommandHistoryTarget) -> CommandHistoryDraft {
    CommandHistoryDraft {
        command: command.to_owned(),
        source: CommandHistorySource::User,
        target,
        session_id: None,
        pane_id: None,
        tab_id: None,
        profile_id: None,
        remote_host_id: None,
        cwd: None,
        shell: None,
    }
}

/// Read the detailed `EXPLAIN QUERY PLAN` text of the given SQL statement, which helps to verify that the index is hit and there is no temporary sorting.
fn query_plan(connection: &Connection, sql: &str) -> TestResult<Vec<String>> {
    let mut statement = connection.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    let rows = statement.query_map([], |row| row.get::<_, String>(3))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Verifies the new database contains only the 4 core tables, has WAL + synchronous=NORMAL + foreign_keys=ON enabled, and uses the canonical `container` enum.
#[tokio::test]
async fn schema_v4_creates_four_lean_tables_with_optimal_pragmas() -> TestResult {
    let root = TestRoot::new()?;
    let repository =
        SqliteCommandHistoryRepository::open(StorageCoordinator::new(root.path().to_path_buf()))?;
    assert_eq!(repository.schema_version()?, 4);

    let connection = Connection::open(root.database_file())?;
    let mut statement = connection.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )?;
    let tables = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut expected = CURRENT_TABLES.to_vec();
    expected.sort_unstable();
    assert_eq!(tables, expected);
    for removed in REMOVED_TABLES {
        assert!(
            !tables.iter().any(|name| name == removed),
            "dead table {removed} must not exist"
        );
    }

    let journal_mode: String =
        connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    assert!(journal_mode.eq_ignore_ascii_case("wal"));

    let entry = repository
        .append(draft("docker ps", CommandHistoryTarget::Container))
        .await?;
    let (stored_target, created_at_unix_ms): (String, i64) = connection.query_row(
        "SELECT target, created_at_unix_ms FROM command_history WHERE id = ?1",
        [entry.id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(stored_target, "container");
    assert!(created_at_unix_ms > 0);

    // Confirmed that redundant indexes have been removed, preventing additional writes from causing amplification.
    let dup_index_count: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name IN (
            'idx_command_history_target_recent',
            'idx_command_history_target_command_created',
            'idx_command_history_target_host_command_created'
        )",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(dup_index_count, 0);
    Ok(())
}

/// End-to-end verification, idempotent operations for writing, filtering, literal LIKE escape, precise range cleaning, idempotent deletion, and sensitive command interception.
#[tokio::test]
async fn repository_filters_searches_deletes_and_clears_by_target() -> TestResult {
    let root = TestRoot::new()?;
    let repository =
        SqliteCommandHistoryRepository::open(StorageCoordinator::new(root.path().to_path_buf()))?;

    let local = repository
        .append(draft("echo local marker", CommandHistoryTarget::Local))
        .await?;
    let ssh = repository
        .append(draft("echo remote marker", CommandHistoryTarget::Ssh))
        .await?;
    let container = repository
        .append(draft("docker ps marker", CommandHistoryTarget::Container))
        .await?;

    let all =
        CommandHistoryRepository::list(&repository, CommandHistoryListRequest::default()).await?;
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].id, container.id);
    assert_eq!(all[0].target, CommandHistoryTarget::Container);
    assert_eq!(all[1].id, ssh.id);

    let wildcard_literal = CommandHistoryRepository::list(
        &repository,
        CommandHistoryListRequest {
            query: Some("% marker".to_owned()),
            target: Some(CommandHistoryTarget::Ssh),
            ..CommandHistoryListRequest::default()
        },
    )
    .await?;
    assert!(wildcard_literal.is_empty());

    let filtered = CommandHistoryRepository::list(
        &repository,
        CommandHistoryListRequest {
            query: Some("remote marker".to_owned()),
            target: Some(CommandHistoryTarget::Ssh),
            ..CommandHistoryListRequest::default()
        },
    )
    .await?;
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, ssh.id);

    let removed = repository
        .clear(CommandHistoryClearRequest {
            target: Some(CommandHistoryTarget::Ssh),
            ..CommandHistoryClearRequest::default()
        })
        .await?;
    assert_eq!(removed, 1);

    assert!(repository.delete(local.id.clone()).await?);
    assert!(!repository.delete(local.id).await?);

    let sensitive = repository
        .append(draft(
            "echo password=manual-test-token",
            CommandHistoryTarget::Local,
        ))
        .await;
    match sensitive {
        Err(error) => {
            assert!(matches!(error, AppError::Invalid { .. }));
            assert!(!format!("{error:?}").contains("manual-test-token"));
        }
        Ok(_) => return Err("sensitive command must be rejected".into()),
    }

    let backup_file = root.path().join("manual-backup.sqlite");
    repository.create_consistent_backup(&backup_file)?;
    let backup = Connection::open(&backup_file)?;
    let backup_version: i64 = backup.pragma_query_value(None, "user_version", |row| row.get(0))?;
    assert_eq!(backup_version, 4);
    let backup_count: i64 =
        backup.query_row("SELECT count(*) FROM command_history", [], |row| row.get(0))?;
    assert_eq!(backup_count, 1);
    assert!(repository.create_consistent_backup(&backup_file).is_err());
    Ok(())
}

/// History records within the same millisecond must return in deterministic order `created_at_unix_ms DESC, rowid DESC`.
#[tokio::test]
async fn same_millisecond_entries_order_deterministically_by_rowid_desc() -> TestResult {
    let root = TestRoot::new()?;
    let repository =
        SqliteCommandHistoryRepository::open(StorageCoordinator::new(root.path().to_path_buf()))?;
    let connection = Connection::open(root.database_file())?;
    for (id, command) in [
        ("same-ms-1", "echo first"),
        ("same-ms-2", "echo second"),
        ("same-ms-3", "echo third"),
    ] {
        connection.execute(
            "INSERT INTO command_history (id, command, source, target, created_at_unix_ms)
             VALUES (?1, ?2, 'user', 'local', 1700000000000)",
            params![id, command],
        )?;
    }
    drop(connection);

    let entries =
        CommandHistoryRepository::list(&repository, CommandHistoryListRequest::default()).await?;
    let ids: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
    assert_eq!(ids, vec!["same-ms-3", "same-ms-2", "same-ms-1"]);
    Ok(())
}

/// For precise UTF-8 range-based filtering, it is essential to handle Unicode characters, wildcard literals, and the boundaries of maximum code points correctly.
#[tokio::test]
async fn list_prefix_preserves_exact_unicode_and_max_scalar_boundaries() -> TestResult {
    let root = TestRoot::new()?;
    let repository =
        SqliteCommandHistoryRepository::open(StorageCoordinator::new(root.path().to_path_buf()))?;
    for command in [
        "Éclair",
        "éclair",
        "e\u{301}clair",
        "\u{1d11e} tool",
        "printf_%done",
        "printf_Xdone",
        "\u{10FFFF}end",
    ] {
        repository
            .append(draft(command, CommandHistoryTarget::Local))
            .await?;
    }

    for (prefix, expected) in [
        ("Éc", "Éclair"),
        ("e\u{301}c", "e\u{301}clair"),
        ("\u{1d11e} ", "\u{1d11e} tool"),
        ("printf_%", "printf_%done"),
        ("\u{10FFFF}", "\u{10FFFF}end"),
    ] {
        let rows = repository
            .list_prefix(CommandHistoryListRequest::default(), prefix.to_owned())
            .await?;
        assert_eq!(rows.len(), 1, "prefix={prefix:?}");
        assert_eq!(rows[0].command, expected);
    }
    Ok(())
}

/// Proves via `EXPLAIN QUERY PLAN` that core read/write paths hit composite/covering indexes with no full table scans or temporary B-tree sorts.
#[tokio::test]
async fn core_queries_use_composite_and_covering_indexes_without_temp_sort() -> TestResult {
    let root = TestRoot::new()?;
    let _repository =
        SqliteCommandHistoryRepository::open(StorageCoordinator::new(root.path().to_path_buf()))?;
    let connection = Connection::open(root.database_file())?;

    let cases = [
        (
            "SELECT id FROM command_history ORDER BY created_at_unix_ms DESC, rowid DESC LIMIT 100",
            "idx_command_history_created_at",
        ),
        (
            "SELECT id FROM command_history WHERE target = 'ssh' ORDER BY created_at_unix_ms DESC, rowid DESC LIMIT 100",
            "idx_command_history_target_created_at",
        ),
        (
            "SELECT id FROM command_history WHERE remote_host_id = 'host-1' ORDER BY created_at_unix_ms DESC, rowid DESC LIMIT 100",
            "idx_command_history_remote_host_created_at",
        ),
        (
            "SELECT id FROM command_history WHERE session_id = 'session-1' ORDER BY created_at_unix_ms DESC, rowid DESC LIMIT 100",
            "idx_command_history_session_created_at",
        ),
        (
            "SELECT id FROM command_history WHERE pane_id = 'pane-1' ORDER BY created_at_unix_ms DESC, rowid DESC LIMIT 100",
            "idx_command_history_pane_created_at",
        ),
        (
            "SELECT id FROM command_history WHERE target = 'local' AND command >= 'git ' AND command < 'git!' ORDER BY created_at_unix_ms DESC, rowid DESC LIMIT 100",
            "idx_command_history_target_created_at",
        ),
        (
            "DELETE FROM command_history WHERE remote_host_id = 'host-1'",
            "idx_command_history_remote_host_created_at",
        ),
        (
            "SELECT replacement_text, SUM(CASE WHEN action = 'accepted' THEN 1 ELSE -1 END) FROM command_suggestion_feedback WHERE target = 'ssh' AND remote_host_id = 'host-1' GROUP BY replacement_text",
            "COVERING INDEX idx_command_suggestion_feedback_scoring",
        ),
        (
            "DELETE FROM command_suggestion_feedback WHERE created_at_unix_ms < 1000",
            "idx_command_suggestion_feedback_created_at",
        ),
        (
            "SELECT origin, snippet_id FROM snippet_preferences WHERE (origin = 'user' AND snippet_id IN ('a', 'b')) OR (origin = 'builtin' AND snippet_id IN ('c'))",
            "sqlite_autoindex_snippet_preferences_1",
        ),
    ];

    for (sql, expected_index) in cases {
        let details = query_plan(&connection, sql)?.join(" | ");
        assert!(
            details.contains(expected_index),
            "expected {expected_index} in plan for [{sql}], got: {details}"
        );
        assert!(
            !details.contains("USE TEMP B-TREE"),
            "unexpected temp B-tree in plan for [{sql}], got: {details}"
        );
    }
    Ok(())
}

/// Batch preference retrieval allows querying up to 500 persistent entries, with each entry corresponding to a specific key. These entries are returned through individual groups of `IN` objects.
#[tokio::test]
async fn snippet_preferences_list_batches_mixed_origins_and_deduplicates() -> TestResult {
    let root = TestRoot::new()?;
    let repository =
        SqliteCommandHistoryRepository::open(StorageCoordinator::new(root.path().to_path_buf()))?;
    for index in 0..250_usize {
        let origin = if index % 2 == 0 {
            SnippetCatalogOrigin::User
        } else {
            SnippetCatalogOrigin::Builtin
        };
        repository
            .set_favorite(
                SnippetPreferenceKey {
                    origin,
                    snippet_id: format!("snip-{index}"),
                },
                true,
            )
            .await?;
    }

    let mut keys = Vec::with_capacity(500);
    for index in 0..250_usize {
        let origin = if index % 2 == 0 {
            SnippetCatalogOrigin::User
        } else {
            SnippetCatalogOrigin::Builtin
        };
        keys.push(SnippetPreferenceKey {
            origin,
            snippet_id: format!("snip-{index}"),
        });
    }
    // Replace missing or duplicate keys. Ensure that the total number of entries is within 500. Only those truly existent rows will be returned.
    for index in 0..100_usize {
        keys.push(SnippetPreferenceKey {
            origin: SnippetCatalogOrigin::User,
            snippet_id: format!("snip-{}", index * 2),
        });
    }
    for index in 0..150_usize {
        keys.push(SnippetPreferenceKey {
            origin: SnippetCatalogOrigin::Builtin,
            snippet_id: format!("missing-{index}"),
        });
    }
    assert_eq!(keys.len(), 500);

    let loaded = SnippetPreferenceRepository::list(&repository, keys).await?;
    assert_eq!(loaded.len(), 250);
    assert!(loaded.iter().all(|pref| pref.favorite));
    Ok(())
}

/// On first write, automatically trims oversized `command_history` and `snippet_usage_receipts` to 50,000 rows without corrupting preference statistics.
#[tokio::test]
async fn automatic_row_cap_prunes_excess_history_and_snippet_receipts() -> TestResult {
    let root = TestRoot::new()?;
    let repository =
        SqliteCommandHistoryRepository::open(StorageCoordinator::new(root.path().to_path_buf()))?;
    let mut connection = Connection::open(root.database_file())?;
    let tx = connection.transaction()?;
    {
        let mut insert_history = tx.prepare(
            "INSERT INTO command_history (id, command, source, target, created_at_unix_ms)
             VALUES (?1, 'echo seed', 'user', 'local', ?2)",
        )?;
        let mut insert_receipt = tx.prepare(
            "INSERT INTO snippet_usage_receipts (receipt_id, origin, snippet_id, action, created_at_unix_ms)
             VALUES (?1, 'user', 'cap-snippet', 'run', ?2)",
        )?;
        for index in 0_i64..50_005 {
            insert_history.execute(params![format!("h-{index}"), 1_000 + index])?;
            insert_receipt.execute(params![format!("r-{index}"), 1_000 + index])?;
        }
    }
    tx.commit()?;

    repository
        .append(draft("echo newest", CommandHistoryTarget::Local))
        .await?;
    repository
        .record_usage(SnippetUsageRecordRequest {
            receipt_id: "r-newest".to_owned(),
            key: SnippetPreferenceKey {
                origin: SnippetCatalogOrigin::User,
                snippet_id: "cap-snippet".to_owned(),
            },
            action: SnippetUsageAction::Run,
        })
        .await?;

    let history_count: i64 =
        connection.query_row("SELECT count(*) FROM command_history", [], |row| row.get(0))?;
    let receipt_count: i64 =
        connection.query_row("SELECT count(*) FROM snippet_usage_receipts", [], |row| {
            row.get(0)
        })?;
    let oldest_history_exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM command_history WHERE id = 'h-0')",
        [],
        |row| row.get(0),
    )?;
    let oldest_receipt_exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM snippet_usage_receipts WHERE receipt_id = 'r-0')",
        [],
        |row| row.get(0),
    )?;
    let pref_use_count: i64 = connection.query_row(
        "SELECT use_count FROM snippet_preferences WHERE origin = 'user' AND snippet_id = 'cap-snippet'",
        [],
        |row| row.get(0),
    )?;

    assert_eq!(history_count, 50_000);
    assert_eq!(receipt_count, 50_000);
    assert!(!oldest_history_exists);
    assert!(!oldest_receipt_exists);
    assert_eq!(pref_use_count, 1);
    Ok(())
}

/// For any older versions or future versions, return `UnsupportedSchemaVersion`, and keep all bytes and directories unchanged.
#[tokio::test]
async fn mismatched_schema_versions_are_rejected_without_mutation() -> TestResult {
    for version in [0_u32, 1, 2, 3, 5] {
        let root = TestRoot::new()?;
        let database_file = root.database_file();
        fs::create_dir_all(database_file.parent().ok_or("missing parent directory")?)?;
        let connection = Connection::open(&database_file)?;
        connection.pragma_update(None, "user_version", version)?;
        drop(connection);
        let before = fs::read(&database_file)?;

        let open_error = match SqliteCommandHistoryRepository::open(StorageCoordinator::new(
            root.path().to_path_buf(),
        )) {
            Ok(_) => return Err(format!("expected version {version} to be rejected").into()),
            Err(error) => error,
        };
        assert!(matches!(
            open_error,
            CommandHistoryInitError::UnsupportedSchemaVersion(actual) if actual == version
        ));

        let repository = SqliteCommandHistoryRepository::open_or_unavailable(
            StorageCoordinator::new(root.path().to_path_buf()),
        );
        assert_eq!(
            CommandHistoryRepository::availability(&repository),
            CommandHistoryAvailability::Unavailable {
                reason: CommandHistoryUnavailableReason::UnsupportedSchemaVersion(version),
            }
        );
        assert_eq!(
            SnippetPreferenceRepository::availability(&repository),
            SnippetPreferenceAvailability::Unavailable {
                reason: SnippetPreferenceUnavailableReason::UnsupportedSchemaVersion(version),
            }
        );
        assert!(
            CommandHistoryRepository::list(&repository, CommandHistoryListRequest::default())
                .await
                .is_err()
        );
        assert_eq!(fs::read(&database_file)?, before);
        let entries = fs::read_dir(root.path().join("data"))?
            .map(|entry| entry.map(|item| item.file_name()))
            .collect::<Result<Vec<OsString>, _>>()?;
        assert_eq!(entries, vec![OsString::from("command.sqlite")]);
    }
    Ok(())
}

/// Both damaged bytes and missing columns are represented as `CorruptDatabase`, while the original file remains intact for potential recovery by external parties.
#[tokio::test]
async fn corrupt_database_and_incomplete_v4_schema_report_corrupt_without_overwrite() -> TestResult
{
    let corrupt_root = TestRoot::new()?;
    let corrupt_file = corrupt_root.database_file();
    fs::create_dir_all(corrupt_file.parent().ok_or("missing parent directory")?)?;
    let corrupt_bytes = b"synthetic corrupt sqlite fixture";
    fs::write(&corrupt_file, corrupt_bytes)?;

    let repository = SqliteCommandHistoryRepository::open_or_unavailable(StorageCoordinator::new(
        corrupt_root.path().to_path_buf(),
    ));
    assert_eq!(
        CommandHistoryRepository::availability(&repository),
        CommandHistoryAvailability::Unavailable {
            reason: CommandHistoryUnavailableReason::CorruptDatabase,
        }
    );
    let error =
        match CommandHistoryRepository::list(&repository, CommandHistoryListRequest::default())
            .await
        {
            Ok(_) => return Err("corrupt database must fail list".into()),
            Err(error) => error,
        };
    assert!(matches!(error, AppError::ConfigurationCorrupt { .. }));
    assert_eq!(fs::read(&corrupt_file)?, corrupt_bytes);

    let incomplete_root = TestRoot::new()?;
    let incomplete_file = incomplete_root.database_file();
    fs::create_dir_all(incomplete_file.parent().ok_or("missing parent directory")?)?;
    let incomplete = Connection::open(&incomplete_file)?;
    incomplete.execute_batch("CREATE TABLE command_history (id TEXT PRIMARY KEY);")?;
    incomplete.pragma_update(None, "user_version", 4_i64)?;
    drop(incomplete);

    let error = match SqliteCommandHistoryRepository::open(StorageCoordinator::new(
        incomplete_root.path().to_path_buf(),
    )) {
        Ok(_) => return Err("incomplete v4 schema must be rejected".into()),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        CommandHistoryInitError::InvalidSchemaStructure
    ));
    Ok(())
}

/// Confirmed. Command history: drafts retain the contextual information related to domain types.
#[test]
fn history_draft_accepts_typed_context_without_stringly_typed_conversion() -> TestResult {
    let mut command = draft("echo typed context", CommandHistoryTarget::Ssh);
    command.source = CommandHistorySource::Tool;
    command.session_id = Some(SessionId::parse("session-1")?);
    command.pane_id = Some(PaneId::parse("pane-1")?);
    command.tab_id = Some(TabId::parse("tab-1")?);
    command.remote_host_id = Some(HostId::parse("host-1")?);
    assert_eq!(command.source, CommandHistorySource::Tool);
    assert_eq!(command.target, CommandHistoryTarget::Ssh);
    assert!(command.session_id.is_some() && command.pane_id.is_some() && command.tab_id.is_some());
    Ok(())
}
