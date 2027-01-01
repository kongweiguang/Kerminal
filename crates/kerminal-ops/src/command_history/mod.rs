//! Command history SQLite repository and consistent backup.
//!
//! @author kongweiguang

mod backup;
mod error;
mod repository;
mod schema;
mod snippet_preferences;
mod suggestions;

pub use error::CommandHistoryInitError;
pub use repository::SqliteCommandHistoryRepository;

use std::{
    fs,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use kerminal_core::model::commands::CommandHistoryTarget;
use kerminal_core::{AppError, AppResult, commands::CommandHistoryUnavailableReason};
use rusqlite::{Connection, OpenFlags};

use kerminal_storage::storage::StorageCoordinator;

/// Write-check interval: the first write validates and prunes over-limit history immediately, then re-checks every 256 writes to amortize cost.
const PRUNE_CHECK_INTERVAL: u64 = 256;
/// Prepared statement cache capacity, covering all fixed SQL hot paths and common filter combinations.
const PREPARED_CACHE_CAPACITY: usize = 32;

/// Shared SQLite connection, config root coordinator and row-count pruning counter inside the repository.
pub(super) struct SqliteCommandHistoryInner {
    pub connection: Mutex<Connection>,
    pub storage: StorageCoordinator,
    pub history_inserts_since_prune: AtomicU64,
    pub receipt_inserts_since_prune: AtomicU64,
    pub feedback_inserts_since_prune: AtomicU64,
}

/// Before opening an existing database, read-only preflight the version and structure; mismatched databases are rejected before any write or WAL initialization; new databases create tables directly.
///
/// @author kongweiguang
pub(super) fn open_inner(
    storage: StorageCoordinator,
) -> Result<Arc<SqliteCommandHistoryInner>, CommandHistoryInitError> {
    let database_file = storage.root().join("data").join("command.sqlite");
    let _storage_guard = storage
        .lock()
        .map_err(|_| CommandHistoryInitError::StorageLockUnavailable)?;
    fs::create_dir_all(storage.root().join("data"))?;
    let connection = if database_file.try_exists()? {
        let preflight =
            Connection::open_with_flags(&database_file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        // Set busy_timeout before preflight schema reads so concurrent WAL writers do not fail startup with transient SQLITE_BUSY.
        preflight.busy_timeout(Duration::from_secs(5))?;
        schema::require_current(&preflight)?;
        drop(preflight);
        let connection =
            Connection::open_with_flags(&database_file, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        schema::require_current(&connection)?;
        connection
    } else {
        // Exclusive creation avoids treating a file appearing after concurrent preflight as a fresh database; failure preserves the scene for recovery.
        drop(
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&database_file)?,
        );
        let mut connection =
            Connection::open_with_flags(&database_file, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        schema::initialize_current(&mut connection)?;
        connection
    };
    configure_connection(&connection)?;
    drop(_storage_guard);
    Ok(Arc::new(SqliteCommandHistoryInner {
        connection: Mutex::new(connection),
        storage,
        history_inserts_since_prune: AtomicU64::new(0),
        receipt_inserts_since_prune: AtomicU64::new(0),
        feedback_inserts_since_prune: AtomicU64::new(0),
    }))
}

/// Initialization failures only map to a stable feature state without paths, SQL or command content.
///
/// @author kongweiguang
pub(super) fn unavailable_reason(
    error: &CommandHistoryInitError,
) -> CommandHistoryUnavailableReason {
    match error {
        CommandHistoryInitError::UnsupportedSchemaVersion(version) => {
            CommandHistoryUnavailableReason::UnsupportedSchemaVersion(*version)
        }
        CommandHistoryInitError::InvalidSchemaVersion
        | CommandHistoryInitError::InvalidSchemaStructure => {
            CommandHistoryUnavailableReason::CorruptDatabase
        }
        CommandHistoryInitError::InvalidBackupPath => CommandHistoryUnavailableReason::BackupFailed,
        CommandHistoryInitError::StorageLockUnavailable => {
            CommandHistoryUnavailableReason::StorageLockUnavailable
        }
        CommandHistoryInitError::Sqlite(rusqlite::Error::SqliteFailure(failure, _))
            if matches!(
                failure.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            ) =>
        {
            CommandHistoryUnavailableReason::CorruptDatabase
        }
        CommandHistoryInitError::Io(_) | CommandHistoryInitError::Sqlite(_) => {
            CommandHistoryUnavailableReason::StorageUnavailable
        }
    }
}

/// Map domain target enums to canonical database text; all three core tables use `container`.
///
/// @author kongweiguang
pub(super) const fn target_as_str(target: CommandHistoryTarget) -> &'static str {
    match target {
        CommandHistoryTarget::Local => "local",
        CommandHistoryTarget::Ssh => "ssh",
        CommandHistoryTarget::Telnet => "telnet",
        CommandHistoryTarget::Serial => "serial",
        CommandHistoryTarget::Container => "container",
    }
}

/// Read UTC Unix milliseconds representable as a SQLite INTEGER; clock rollback or overflow fails explicitly.
///
/// @author kongweiguang
pub(super) fn unix_timestamp_millis() -> AppResult<i64> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|source| {
            AppError::infrastructure_with_source("系统时间早于 Unix epoch", source)
        })?;
    i64::try_from(duration.as_millis())
        .map_err(|_| AppError::infrastructure("系统时间超出命令数据库范围"))
}

/// Decide whether this write must run row-limit pruning; the first write always checks so an already over-limit history converges immediately.
///
/// @author kongweiguang
pub(super) fn should_check_row_cap(counter: &AtomicU64) -> bool {
    counter
        .fetch_add(1, Ordering::Relaxed)
        .is_multiple_of(PRUNE_CHECK_INTERVAL)
}

/// Configure WAL, `synchronous = NORMAL`, foreign keys, busy timeout and statement cache capacity.
fn configure_connection(connection: &Connection) -> Result<(), rusqlite::Error> {
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "NORMAL")?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    connection.set_prepared_statement_cache_capacity(PREPARED_CACHE_CAPACITY);
    Ok(())
}

impl SqliteCommandHistoryRepository {
    /// Return the current schema version; mismatched databases are still refused service at open time.
    pub fn schema_version(&self) -> Result<u32, CommandHistoryInitError> {
        let Some(inner) = self.inner.as_ref() else {
            return Err(CommandHistoryInitError::InvalidSchemaVersion);
        };
        let connection = inner
            .connection
            .lock()
            .map_err(|_| CommandHistoryInitError::InvalidSchemaVersion)?;
        schema::schema_version(&connection)
    }

    /// Use SQLite online backup to produce a consistent snapshot including WAL state; the target must not already exist.
    pub fn create_consistent_backup(
        &self,
        destination: impl AsRef<Path>,
    ) -> kerminal_core::AppResult<()> {
        let inner = self.require_inner()?;
        let _storage_guard = inner
            .storage
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库存储锁不可用"))?;
        let connection = inner
            .connection
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库连接状态异常"))?;
        backup::create_backup(&connection, destination.as_ref()).map_err(|source| {
            AppError::infrastructure_with_source("创建命令数据库一致性备份失败", source)
        })
    }
}
