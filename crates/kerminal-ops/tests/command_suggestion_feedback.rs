//! Command suggestion feedback, score aggregation end-to-end, and retention period cleanup. SQLite integration testing.
//!
//! Only use randomly generated temporary configurations and manual data to verify the effectiveness of the simplified single-feedback table design, as well as the coverage of index scoring.
//!
//! @author kongweiguang

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use kerminal_core::commands::CommandSuggestionFeedbackRepository;
use kerminal_core::model::{
    commands::{
        CommandHistoryTarget, CommandSuggestionFeedbackAction, CommandSuggestionFeedbackRequest,
        SuggestionProviderKind,
    },
    identity::HostId,
};
use kerminal_ops::command_history::SqliteCommandHistoryRepository;
use kerminal_storage::storage::StorageCoordinator;
use rusqlite::{Connection, params};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const DAY_MS: i64 = 86_400_000;

/// Each use case has its own temporary configuration root. When exiting, only the directories created by this use case will be deleted.
struct TestRoot(PathBuf);

impl TestRoot {
    /// The command.sqlite, WAL, and storage lock are isolated using a random directory structure.
    fn new() -> TestResult<Self> {
        let path = std::env::temp_dir().join(format!(
            "kerminal-suggestion-feedback-v4-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    /// Returns the temporary configuration root path used for adapter initialization.
    fn path(&self) -> &Path {
        &self.0
    }

    /// Returns the path to the current test database file.
    fn database_file(&self) -> PathBuf {
        self.0.join("data").join("command.sqlite")
    }
}

impl Drop for TestRoot {
    /// Cleans the current random root directory.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Generate artificial candidate feedback requests. By default, these requests are associated with the SSH host `host-01`.
fn request(
    action: CommandSuggestionFeedbackAction,
    provider: SuggestionProviderKind,
    input: &str,
    replacement_text: &str,
) -> CommandSuggestionFeedbackRequest {
    CommandSuggestionFeedbackRequest {
        action,
        provider,
        replacement_text: replacement_text.to_owned(),
        input: input.to_owned(),
        target: CommandHistoryTarget::Ssh,
        source_id: Some("candidate-01".to_owned()),
        session_id: Some("session-01".to_owned()),
        pane_id: Some("pane-01".to_owned()),
        profile_id: Some("profile-01".to_owned()),
        remote_host_id: Some("host-01".to_owned()),
        cwd: Some("/srv/app".to_owned()),
        shell: Some("bash".to_owned()),
    }
}

/// Read the UTC Unix millisecond timestamp to verify the retention period boundaries.
fn now_unix_millis() -> TestResult<i64> {
    let duration = SystemTime::now().duration_since(UNIX_EPOCH)?;
    Ok(i64::try_from(duration.as_millis())?)
}

/// All 8 specified sources have been verified to exist in the database, and `container` is also listed as a valid target. There are no outdated mappings or dependencies related to any audit tables.
#[tokio::test]
async fn canonical_providers_and_container_target_persist_verbatim() -> TestResult {
    let root = TestRoot::new()?;
    let repository =
        SqliteCommandHistoryRepository::open(StorageCoordinator::new(root.path().to_path_buf()))?;

    let providers = [
        (SuggestionProviderKind::History, "history"),
        (SuggestionProviderKind::LocalPath, "localPath"),
        (SuggestionProviderKind::LocalCommand, "localCommand"),
        (SuggestionProviderKind::RemotePath, "remotePath"),
        (SuggestionProviderKind::RemoteCommand, "remoteCommand"),
        (SuggestionProviderKind::Git, "git"),
        (SuggestionProviderKind::Spec, "spec"),
        (SuggestionProviderKind::Snippet, "snippet"),
    ];
    for (provider, expected_name) in providers {
        let mut feedback = request(
            CommandSuggestionFeedbackAction::Accepted,
            provider,
            "git",
            "git status",
        );
        feedback.target = CommandHistoryTarget::Container;
        feedback.remote_host_id = None;
        feedback.source_id = Some(format!("src-{expected_name}"));
        repository.record_feedback(feedback).await?;
    }

    let connection = Connection::open(root.database_file())?;
    let mut statement = connection
        .prepare("SELECT provider, target FROM command_suggestion_feedback ORDER BY rowid")?;
    let persisted = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let expected: Vec<(String, String)> = providers
        .iter()
        .map(|(_, name)| ((*name).to_owned(), "container".to_owned()))
        .collect();
    assert_eq!(persisted, expected);
    Ok(())
}

/// Verifies `candidate_scores` are strictly isolated by target and remote_host_id, and accurately aggregate net accept/reject scores.
#[tokio::test]
async fn candidate_scores_aggregate_net_feedback_with_strict_scope_isolation() -> TestResult {
    let root = TestRoot::new()?;
    let repository =
        SqliteCommandHistoryRepository::open(StorageCoordinator::new(root.path().to_path_buf()))?;

    // SSH host-01: "git status" => +2, "git reset" => -1, "ls" => 0 (omitted)
    for (action, text) in [
        (CommandSuggestionFeedbackAction::Accepted, "git status"),
        (CommandSuggestionFeedbackAction::Accepted, "git status"),
        (CommandSuggestionFeedbackAction::Dismissed, "git reset"),
        (CommandSuggestionFeedbackAction::Accepted, "ls"),
        (CommandSuggestionFeedbackAction::Dismissed, "ls"),
    ] {
        repository
            .record_feedback(request(action, SuggestionProviderKind::History, "g", text))
            .await?;
    }

    // Different hosts and the local scope do not interfere with each other.
    let mut other_host = request(
        CommandSuggestionFeedbackAction::Dismissed,
        SuggestionProviderKind::History,
        "g",
        "git status",
    );
    other_host.remote_host_id = Some("host-02".to_owned());
    repository.record_feedback(other_host).await?;

    let mut local = request(
        CommandSuggestionFeedbackAction::Accepted,
        SuggestionProviderKind::LocalCommand,
        "rg",
        "rg --files",
    );
    local.target = CommandHistoryTarget::Local;
    local.remote_host_id = None;
    repository.record_feedback(local).await?;

    let ssh_host_1 = repository
        .candidate_scores(CommandHistoryTarget::Ssh, Some(HostId::parse("host-01")?))
        .await?;
    assert_eq!(ssh_host_1.get("git status").copied(), Some(2));
    assert_eq!(ssh_host_1.get("git reset").copied(), Some(-1));
    assert!(!ssh_host_1.contains_key("ls"));
    assert!(!ssh_host_1.contains_key("rg --files"));

    let ssh_host_2 = repository
        .candidate_scores(CommandHistoryTarget::Ssh, Some(HostId::parse("host-02")?))
        .await?;
    assert_eq!(ssh_host_2.get("git status").copied(), Some(-1));
    assert_eq!(ssh_host_2.len(), 1);

    let local_scores = repository
        .candidate_scores(CommandHistoryTarget::Local, None)
        .await?;
    assert_eq!(local_scores.get("rg --files").copied(), Some(1));
    assert_eq!(local_scores.len(), 1);
    Ok(())
}

/// The verification fragment only retains the `@snippet:<id>` masking key, and does not persist to disk the expanded command text or sensitive content.
#[tokio::test]
async fn snippet_feedback_discards_expanded_command_text() -> TestResult {
    let root = TestRoot::new()?;
    let repository =
        SqliteCommandHistoryRepository::open(StorageCoordinator::new(root.path().to_path_buf()))?;
    let mut feedback = request(
        CommandSuggestionFeedbackAction::Accepted,
        SuggestionProviderKind::Snippet,
        "echo api_key=manual-secret",
        "echo api_key=manual-secret",
    );
    feedback.source_id = Some("snippet-01".to_owned());
    repository.record_feedback(feedback).await?;

    let connection = Connection::open(root.database_file())?;
    let (replacement_text, input, source_id): (String, String, Option<String>) = connection
        .query_row(
            "SELECT replacement_text, input, source_id FROM command_suggestion_feedback",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
    assert_eq!(replacement_text, "@snippet:snippet-01");
    assert_eq!(input, "@snippet");
    assert_eq!(source_id.as_deref(), Some("snippet-01"));

    let scores = repository
        .candidate_scores(CommandHistoryTarget::Ssh, Some(HostId::parse("host-01")?))
        .await?;
    assert_eq!(scores.get("@snippet:snippet-01").copied(), Some(1));
    Ok(())
}

/// The verification adapter once again rejected all sensitive, non-segmented candidates. No records were persisted during this process.
#[tokio::test]
async fn sensitive_non_snippet_feedback_is_rejected_without_persistence() -> TestResult {
    let root = TestRoot::new()?;
    let repository =
        SqliteCommandHistoryRepository::open(StorageCoordinator::new(root.path().to_path_buf()))?;
    let secret = "manual-api_key-marker";
    let error = match repository
        .record_feedback(request(
            CommandSuggestionFeedbackAction::Accepted,
            SuggestionProviderKind::History,
            "echo ordinary",
            &format!("echo api_key={secret}"),
        ))
        .await
    {
        Ok(_) => return Err("sensitive candidate must be rejected".into()),
        Err(error) => error,
    };
    assert!(!format!("{error:?}").contains(secret));

    let connection = Connection::open(root.database_file())?;
    let count: i64 = connection.query_row(
        "SELECT count(*) FROM command_suggestion_feedback",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(count, 0);
    Ok(())
}

/// Verified that concurrent, asynchronous data writes are processed serially over the shared connection, ensuring that all operations are completed successfully.
#[tokio::test]
async fn concurrent_feedback_writes_preserve_net_scores() -> TestResult {
    let root = TestRoot::new()?;
    let repository =
        SqliteCommandHistoryRepository::open(StorageCoordinator::new(root.path().to_path_buf()))?;
    let (left, right) = tokio::join!(
        repository.record_feedback(request(
            CommandSuggestionFeedbackAction::Accepted,
            SuggestionProviderKind::History,
            "git st",
            "git status",
        )),
        repository.record_feedback(request(
            CommandSuggestionFeedbackAction::Dismissed,
            SuggestionProviderKind::RemoteCommand,
            "cargo t",
            "cargo test",
        )),
    );
    left?;
    right?;

    let scores = repository
        .candidate_scores(CommandHistoryTarget::Ssh, Some(HostId::parse("host-01")?))
        .await?;
    assert_eq!(scores.get("git status").copied(), Some(1));
    assert_eq!(scores.get("cargo test").copied(), Some(-1));
    Ok(())
}

/// It is ensured that expired feedback is deleted within one day after the retention period expires, and `audit_deleted` remains constant at 0 throughout this process.
#[tokio::test]
async fn retention_prunes_expired_feedback_with_clamped_days() -> TestResult {
    let root = TestRoot::new()?;
    let repository =
        SqliteCommandHistoryRepository::open(StorageCoordinator::new(root.path().to_path_buf()))?;
    let now = now_unix_millis()?;
    let connection = Connection::open(root.database_file())?;
    for (id, created_at) in [
        ("feedback-old", now - 2 * DAY_MS),
        ("feedback-new", now - 3_600_000),
    ] {
        connection.execute(
            "INSERT INTO command_suggestion_feedback (
                id, action, provider, target, replacement_text, input, created_at_unix_ms
             ) VALUES (?1, 'accepted', 'history', 'local', 'echo safe', 'echo', ?2)",
            params![id, created_at],
        )?;
    }
    drop(connection);

    let result = repository.prune_expired(0, 30).await?;
    assert_eq!(result.feedback_deleted, 1);
    assert_eq!(result.audit_deleted, 0);

    let connection = Connection::open(root.database_file())?;
    let remaining: i64 = connection.query_row(
        "SELECT count(*) FROM command_suggestion_feedback",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(remaining, 1);
    Ok(())
}

/// Verified that future versions of the repository will not be falsely reported as having been successfully written to, scored, or cleared for retention.
#[tokio::test]
async fn unavailable_future_schema_rejects_feedback_operations() -> TestResult {
    let root = TestRoot::new()?;
    let database_file = root.database_file();
    fs::create_dir_all(database_file.parent().ok_or("missing parent directory")?)?;
    let future = Connection::open(&database_file)?;
    future.pragma_update(None, "user_version", 5_i64)?;
    drop(future);

    let repository = SqliteCommandHistoryRepository::open_or_unavailable(StorageCoordinator::new(
        root.path().to_path_buf(),
    ));
    assert!(
        repository
            .record_feedback(request(
                CommandSuggestionFeedbackAction::Accepted,
                SuggestionProviderKind::History,
                "git st",
                "git status",
            ))
            .await
            .is_err()
    );
    assert!(
        repository
            .candidate_scores(CommandHistoryTarget::Ssh, Some(HostId::parse("host-01")?))
            .await
            .is_err()
    );
    assert!(repository.prune_expired(30, 365).await.is_err());

    let connection = Connection::open(database_file)?;
    let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    assert_eq!(version, 5);
    Ok(())
}

/// Verifies feedback writes enforce the 50,000-row cap on the first write so long-lived desktop/MCP sessions cannot grow unbounded.
///
/// @author kongweiguang
#[tokio::test]
async fn record_feedback_enforces_row_cap_on_first_write() -> TestResult {
    let root = TestRoot::new()?;
    let repository =
        SqliteCommandHistoryRepository::open(StorageCoordinator::new(root.path().to_path_buf()))?;
    let connection = Connection::open(root.database_file())?;
    let now = now_unix_millis()?;
    connection.execute_batch("BEGIN IMMEDIATE")?;
    {
        let mut stmt = connection.prepare(
            "INSERT INTO command_suggestion_feedback (
                id, action, provider, target, replacement_text, input, created_at_unix_ms
             ) VALUES (?1, 'accepted', 'history', 'local', 'echo ok', 'echo', ?2)",
        )?;
        for index in 0..50_005_i64 {
            stmt.execute(params![format!("seed-{index:06}"), now - (50_010 - index),])?;
        }
    }
    connection.execute_batch("COMMIT")?;
    drop(connection);

    repository
        .record_feedback(request(
            CommandSuggestionFeedbackAction::Accepted,
            SuggestionProviderKind::History,
            "git st",
            "git status",
        ))
        .await?;

    let connection = Connection::open(root.database_file())?;
    let count: i64 = connection.query_row(
        "SELECT count(*) FROM command_suggestion_feedback",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(count, 50_000);
    let oldest_kept: i64 = connection.query_row(
        "SELECT count(*) FROM command_suggestion_feedback WHERE id = 'seed-000000'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(oldest_kept, 0);
    Ok(())
}
