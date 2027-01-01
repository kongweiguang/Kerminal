//! 命令历史 SQLite repository 与一致性备份。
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

use kerminal_application::{AppError, AppResult, commands::CommandHistoryUnavailableReason};
use kerminal_domain::commands::CommandHistoryTarget;
use rusqlite::{Connection, OpenFlags};

use crate::storage::StorageCoordinator;

/// 写入检查间隔：首次写入立即校验并清理超限历史，此后每 256 次写入复检一次以摊薄开销。
const PRUNE_CHECK_INTERVAL: u64 = 256;
/// 预编译语句缓存容量，覆盖所有固定 SQL 热路径与常见筛选组合。
const PREPARED_CACHE_CAPACITY: usize = 32;

/// Repository 内部共享 SQLite connection、配置根 coordinator 与行数裁剪计数器。
pub(super) struct SqliteCommandHistoryInner {
    pub connection: Mutex<Connection>,
    pub storage: StorageCoordinator,
    pub history_inserts_since_prune: AtomicU64,
    pub receipt_inserts_since_prune: AtomicU64,
}

/// 打开已有库前先只读预检版本与结构，不匹配的库在任何写操作或 WAL 初始化前直接拒绝；新库直接建表。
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
        schema::require_current(&preflight)?;
        drop(preflight);
        let connection =
            Connection::open_with_flags(&database_file, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        schema::require_current(&connection)?;
        connection
    } else {
        // 独占创建避免并发预检后出现的文件被误当新库初始化；失败保留现场供恢复。
        drop(
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&database_file)?,
        );
        let mut connection =
            Connection::open_with_flags(&database_file, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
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
    }))
}

/// 初始化失败只映射为不含路径、SQL 或命令内容的稳定 feature 状态。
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

/// 将领域目标枚举映射为规范数据库文本，三张核心表统一使用 `container`。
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

/// 读取可表示为 SQLite INTEGER 的 UTC Unix 毫秒，时钟回拨或溢出均显式失败。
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

/// 判断本次写入是否需要执行行数上限裁剪；首次写入必检以立即收敛已超限的历史库。
///
/// @author kongweiguang
pub(super) fn should_check_row_cap(counter: &AtomicU64) -> bool {
    counter
        .fetch_add(1, Ordering::Relaxed)
        .is_multiple_of(PRUNE_CHECK_INTERVAL)
}

/// 配置 WAL、`synchronous = NORMAL`、外键约束、busy timeout 与语句缓存容量。
fn configure_connection(connection: &Connection) -> Result<(), rusqlite::Error> {
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "NORMAL")?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    connection.set_prepared_statement_cache_capacity(PREPARED_CACHE_CAPACITY);
    Ok(())
}

impl SqliteCommandHistoryRepository {
    /// 返回当前 schema 版本，不匹配的库仍会在 open 阶段拒绝服务。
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

    /// 用 SQLite online backup 生成包含 WAL 状态的一致性快照，目标不得已存在。
    pub fn create_consistent_backup(
        &self,
        destination: impl AsRef<Path>,
    ) -> kerminal_application::AppResult<()> {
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
