//! SQLite adapter for the command history application port.
//!
//! Queries and cleanup assemble parameterized predicates dynamically per non-empty filter, so SQLite can hit composite indexes;
//! writes uniformly record `created_at_unix_ms` and prune by row limit, avoiding unbounded database growth.
//!
//! @author kongweiguang

use std::{io, sync::Arc};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    commands::{
        CommandHistoryAvailability, CommandHistoryClearRequest, CommandHistoryDraft,
        CommandHistoryRepository, CommandHistoryUnavailableReason,
    },
};
use kerminal_domain::{
    commands::{
        CommandHistoryEntry, CommandHistoryListRequest, CommandHistorySource, CommandHistoryTarget,
        NormalizedCommandHistory, validate_history_context,
    },
    identity::{HostId, PaneId, SessionId, TabId},
};
use rusqlite::{
    Connection, OptionalExtension, Row, params, params_from_iter,
    types::{Type, Value as SqlValue},
};
use tokio::task;
use uuid::Uuid;

use kerminal_storage::storage::StorageCoordinator;

use super::{
    CommandHistoryInitError, SqliteCommandHistoryInner, open_inner, should_check_row_cap,
    target_as_str, unix_timestamp_millis,
};

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;
/// Maximum number of newest records kept in a single command-history database; over-limit rows are pruned oldest-first by time and rowid descending.
const MAX_COMMAND_HISTORY_ROWS: i64 = 50_000;

/// Multiple async use cases share one serialized SQLite connection; transaction boundaries are managed explicitly by the repository.
#[derive(Clone)]
pub struct SqliteCommandHistoryRepository {
    pub(super) inner: Option<Arc<SqliteCommandHistoryInner>>,
    pub(super) availability: CommandHistoryAvailability,
}

#[async_trait]
impl CommandHistoryRepository for SqliteCommandHistoryRepository {
    /// Return the feature state locked at startup, letting the UI distinguish an empty database from unavailable history.
    fn availability(&self) -> CommandHistoryAvailability {
        self.availability
    }

    /// Query at most 500 entries per filter, ordered stably by millisecond timestamp and rowid descending.
    async fn list(
        &self,
        request: CommandHistoryListRequest,
    ) -> AppResult<Vec<CommandHistoryEntry>> {
        let repository = self.clone();
        task::spawn_blocking(move || repository.list_sync(request, None))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("查询命令历史任务失败", source)
            })?
    }

    /// Prefix comparison uses UTF-8 byte-order range predicates before result truncation, avoiding BLOB truncation that would block index usage.
    async fn list_prefix(
        &self,
        mut request: CommandHistoryListRequest,
        prefix: String,
    ) -> AppResult<Vec<CommandHistoryEntry>> {
        request.query = None;
        let repository = self.clone();
        task::spawn_blocking(move || repository.list_sync(request, Some(prefix)))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("查询命令历史前缀任务失败", source)
            })?
    }

    /// Normalize and filter sensitive commands again before persisting, so direct port calls cannot bypass security rules.
    async fn append(&self, draft: CommandHistoryDraft) -> AppResult<CommandHistoryEntry> {
        let repository = self.clone();
        task::spawn_blocking(move || repository.append_sync(draft))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("写入命令历史任务失败", source)
            })?
    }

    /// Idempotently delete one record by stable id.
    async fn delete(&self, entry_id: String) -> AppResult<bool> {
        let repository = self.clone();
        task::spawn_blocking(move || repository.delete_sync(&entry_id))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("删除命令历史任务失败", source)
            })?
    }

    /// Clean up explicit session/pane/host scopes; an empty filter keeps the existing clear-all semantics.
    async fn clear(&self, request: CommandHistoryClearRequest) -> AppResult<u64> {
        let repository = self.clone();
        task::spawn_blocking(move || repository.clear_sync(request))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("清理命令历史任务失败", source)
            })?
    }
}

impl SqliteCommandHistoryRepository {
    /// Receive the shared config store coordinator, ensuring backups share the file lock with other persistence transactions.
    pub fn open(storage: StorageCoordinator) -> Result<Self, CommandHistoryInitError> {
        let inner = open_inner(storage)?;
        Ok(Self {
            inner: Some(inner),
            availability: CommandHistoryAvailability::Available,
        })
    }

    /// On initialization failure keep the typed unavailable state, so the terminal and other desktop capabilities still run.
    pub fn open_or_unavailable(storage: StorageCoordinator) -> Self {
        match Self::open(storage) {
            Ok(repository) => repository,
            Err(error) => Self {
                inner: None,
                availability: CommandHistoryAvailability::Unavailable {
                    reason: super::unavailable_reason(&error),
                },
            },
        }
    }

    /// Map unavailable state into a stable error; no history operation may disguise failure as an empty result.
    pub(super) fn require_inner(&self) -> AppResult<&Arc<SqliteCommandHistoryInner>> {
        match (self.availability, self.inner.as_ref()) {
            (CommandHistoryAvailability::Available, Some(inner)) => Ok(inner),
            (
                CommandHistoryAvailability::Unavailable {
                    reason:
                        CommandHistoryUnavailableReason::CorruptDatabase
                        | CommandHistoryUnavailableReason::UnsupportedSchemaVersion(_),
                },
                _,
            ) => Err(AppError::configuration_corrupt(
                "命令历史不可用，需要检查或恢复",
            )),
            _ => Err(AppError::infrastructure("命令历史当前不可用")),
        }
    }

    /// Build WHERE predicates dynamically from actually provided non-empty conditions, removing the `(? IS NULL OR col = ?)` blocker for the index optimizer.
    ///
    /// @author kongweiguang
    fn list_sync(
        &self,
        request: CommandHistoryListRequest,
        prefix: Option<String>,
    ) -> AppResult<Vec<CommandHistoryEntry>> {
        let query = request
            .query
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_lowercase)
            .map(|value| like_contains_pattern(&value));
        let limit = request.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as i64;
        let (sql, values) = build_list_query(&request, query, prefix, limit);
        let connection = self.lock_connection()?;
        let mut statement = connection
            .prepare_cached(&sql)
            .map_err(|source| map_sqlite_error("准备命令历史查询失败", source))?;
        let rows = statement
            .query_map(params_from_iter(values), history_from_row)
            .map_err(|source| map_sqlite_error("查询命令历史失败", source))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|source| map_sqlite_error("读取命令历史结果失败", source))
    }

    /// Within one transaction, write the millisecond timestamp, read back database-generated fields, and run row-limit pruning at the configured interval.
    ///
    /// @author kongweiguang
    fn append_sync(&self, draft: CommandHistoryDraft) -> AppResult<CommandHistoryEntry> {
        let normalized = NormalizedCommandHistory::new(&draft.command)
            .map_err(|_| AppError::invalid("历史命令为空或超过长度限制"))?;
        if normalized.sensitive_skip_reason().is_some() {
            return Err(AppError::invalid("敏感命令不会写入历史"));
        }
        validate_history_context(
            draft.cwd.as_deref(),
            draft.shell.as_deref(),
            &[
                draft.session_id.as_ref().map(SessionId::as_str),
                draft.pane_id.as_ref().map(PaneId::as_str),
                draft.tab_id.as_ref().map(TabId::as_str),
                draft.profile_id.as_deref(),
                draft.remote_host_id.as_ref().map(HostId::as_str),
            ],
        )
        .map_err(|_| AppError::invalid("历史上下文超过长度限制"))?;

        let now_unix_ms = unix_timestamp_millis()?;
        let inner = self.require_inner()?;
        let _storage_guard = inner
            .storage
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库存储锁不可用"))?;
        let mut connection = inner
            .connection
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库连接状态异常"))?;
        let entry_id = Uuid::new_v4().to_string();
        let transaction = connection
            .transaction()
            .map_err(|source| map_sqlite_error("开始命令历史事务失败", source))?;
        {
            let mut insert = transaction
                .prepare_cached(
                    "INSERT INTO command_history (
                        id, command, source, target, session_id, pane_id, tab_id,
                        profile_id, remote_host_id, cwd, shell, created_at_unix_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                )
                .map_err(|source| map_sqlite_error("准备命令历史写入失败", source))?;
            insert
                .execute(params![
                    entry_id,
                    normalized.command,
                    source_as_str(draft.source),
                    target_as_str(draft.target),
                    draft.session_id.as_ref().map(SessionId::as_str),
                    draft.pane_id.as_ref().map(PaneId::as_str),
                    draft.tab_id.as_ref().map(TabId::as_str),
                    draft.profile_id,
                    draft.remote_host_id.as_ref().map(HostId::as_str),
                    draft.cwd,
                    draft.shell,
                    now_unix_ms,
                ])
                .map_err(|source| map_sqlite_error("写入命令历史失败", source))?;
        }
        let entry = query_history_by_id(&transaction, &entry_id)
            .map_err(|source| map_sqlite_error("读取新命令历史失败", source))?
            .ok_or_else(|| AppError::infrastructure("新建命令历史记录丢失"))?;
        if should_check_row_cap(&inner.history_inserts_since_prune) {
            prune_excess_history_rows(&transaction, MAX_COMMAND_HISTORY_ROWS)
                .map_err(|source| map_sqlite_error("裁剪超限命令历史失败", source))?;
        }
        transaction
            .commit()
            .map_err(|source| map_sqlite_error("提交命令历史事务失败", source))?;
        Ok(entry)
    }

    /// Single-row deletion uses the shared store lock and cached statements, preventing workspace sync from reading intermediate transaction state.
    fn delete_sync(&self, entry_id: &str) -> AppResult<bool> {
        if entry_id.is_empty()
            || entry_id.chars().count() > 160
            || entry_id.chars().any(char::is_control)
        {
            return Err(AppError::invalid("命令历史 id 无效"));
        }
        let inner = self.require_inner()?;
        let _storage_guard = inner
            .storage
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库存储锁不可用"))?;
        let connection = inner
            .connection
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库连接状态异常"))?;
        let mut statement = connection
            .prepare_cached("DELETE FROM command_history WHERE id = ?1")
            .map_err(|source| map_sqlite_error("准备命令历史删除失败", source))?;
        statement
            .execute([entry_id])
            .map(|affected| affected > 0)
            .map_err(|source| map_sqlite_error("删除命令历史失败", source))
    }

    /// Build parameterized WHERE clauses only for non-empty contexts, so scoped cleanup hits the matching composite index directly.
    ///
    /// @author kongweiguang
    fn clear_sync(&self, request: CommandHistoryClearRequest) -> AppResult<u64> {
        let (sql, values) = build_clear_query(&request);
        let inner = self.require_inner()?;
        let _storage_guard = inner
            .storage
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库存储锁不可用"))?;
        let connection = inner
            .connection
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库连接状态异常"))?;
        let mut statement = connection
            .prepare_cached(&sql)
            .map_err(|source| map_sqlite_error("准备命令历史清理失败", source))?;
        let affected = statement
            .execute(params_from_iter(values))
            .map_err(|source| map_sqlite_error("清理命令历史失败", source))?;
        u64::try_from(affected).map_err(|_| AppError::infrastructure("命令历史删除计数溢出"))
    }

    /// Unify mutex poison handling, avoiding a direct panic that would break other sessions of the desktop app.
    fn lock_connection(&self) -> AppResult<std::sync::MutexGuard<'_, Connection>> {
        self.require_inner()?
            .connection
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库连接状态异常"))
    }
}

/// Build the query statement and bound values from non-empty filters; all user values go through parameter binding, eliminating SQL injection.
fn build_list_query(
    request: &CommandHistoryListRequest,
    query: Option<String>,
    prefix: Option<String>,
    limit: i64,
) -> (String, Vec<SqlValue>) {
    let mut clauses = Vec::new();
    let mut values = Vec::new();
    if let Some(source) = request.source {
        values.push(SqlValue::Text(source_as_str(source).to_owned()));
        clauses.push(format!("source = ?{}", values.len()));
    }
    if let Some(target) = request.target {
        values.push(SqlValue::Text(target_as_str(target).to_owned()));
        clauses.push(format!("target = ?{}", values.len()));
    }
    if let Some(pane_id) = request.pane_id.as_ref() {
        values.push(SqlValue::Text(pane_id.as_str().to_owned()));
        clauses.push(format!("pane_id = ?{}", values.len()));
    }
    if let Some(remote_host_id) = request.remote_host_id.as_ref() {
        values.push(SqlValue::Text(remote_host_id.as_str().to_owned()));
        clauses.push(format!("remote_host_id = ?{}", values.len()));
    }
    if let Some(session_id) = request.session_id.as_ref() {
        values.push(SqlValue::Text(session_id.as_str().to_owned()));
        clauses.push(format!("session_id = ?{}", values.len()));
    }
    if let Some(pattern) = query {
        values.push(SqlValue::Text(pattern));
        let idx = values.len();
        clauses.push(format!(
            "(lower(command) LIKE ?{idx} ESCAPE '\\' \
             OR lower(coalesce(cwd, '')) LIKE ?{idx} ESCAPE '\\' \
             OR lower(coalesce(shell, '')) LIKE ?{idx} ESCAPE '\\' \
             OR lower(coalesce(remote_host_id, '')) LIKE ?{idx} ESCAPE '\\' \
             OR lower(coalesce(pane_id, '')) LIKE ?{idx} ESCAPE '\\')"
        ));
    }
    if let Some(prefix) = prefix.filter(|value| !value.is_empty()) {
        let upper = next_utf8_prefix(&prefix);
        values.push(SqlValue::Text(prefix));
        clauses.push(format!("command >= ?{}", values.len()));
        if let Some(upper_bound) = upper {
            values.push(SqlValue::Text(upper_bound));
            clauses.push(format!("command < ?{}", values.len()));
        }
    }
    let mut sql = String::from(
        "SELECT id, command, source, target, session_id, pane_id, tab_id, profile_id, remote_host_id, cwd, shell, created_at \
         FROM command_history",
    );
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    values.push(SqlValue::Integer(limit));
    sql.push_str(&format!(
        " ORDER BY created_at_unix_ms DESC, rowid DESC LIMIT ?{}",
        values.len()
    ));
    (sql, values)
}

/// Build the DELETE statement from non-empty scope conditions; when all are empty, clear the whole table to preserve original semantics.
fn build_clear_query(request: &CommandHistoryClearRequest) -> (String, Vec<SqlValue>) {
    let mut clauses = Vec::new();
    let mut values = Vec::new();
    if let Some(target) = request.target {
        values.push(SqlValue::Text(target_as_str(target).to_owned()));
        clauses.push(format!("target = ?{}", values.len()));
    }
    if let Some(session_id) = request.session_id.as_ref() {
        values.push(SqlValue::Text(session_id.as_str().to_owned()));
        clauses.push(format!("session_id = ?{}", values.len()));
    }
    if let Some(pane_id) = request.pane_id.as_ref() {
        values.push(SqlValue::Text(pane_id.as_str().to_owned()));
        clauses.push(format!("pane_id = ?{}", values.len()));
    }
    if let Some(remote_host_id) = request.remote_host_id.as_ref() {
        values.push(SqlValue::Text(remote_host_id.as_str().to_owned()));
        clauses.push(format!("remote_host_id = ?{}", values.len()));
    }
    let mut sql = String::from("DELETE FROM command_history");
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    (sql, values)
}

/// Keep the newest `max_rows` command-history entries by time and rowid descending, pruning via reverse scan over the ascending covering index.
fn prune_excess_history_rows(
    connection: &Connection,
    max_rows: i64,
) -> Result<usize, rusqlite::Error> {
    let mut statement = connection.prepare_cached(
        "DELETE FROM command_history \
         WHERE rowid IN ( \
             SELECT rowid FROM command_history \
             ORDER BY created_at_unix_ms DESC, rowid DESC \
             LIMIT -1 OFFSET ?1 \
         )",
    )?;
    statement.execute([max_rows])
}

/// Compute the minimal strict upper bound of `prefix` in UTF-8 lexicographic order, replacing BLOB truncation with plain text range comparison.
/// SQLite TEXT defaults to BINARY collation (unsigned UTF-8 byte order), strictly equivalent to Unicode scalar value order.
fn next_utf8_prefix(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        if let Some(next) = next_unicode_scalar(last) {
            chars.push(next);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

/// Return the next valid scalar value after the given Unicode scalar, skipping the UTF-16 surrogate gap.
fn next_unicode_scalar(value: char) -> Option<char> {
    let code = value as u32;
    if code == char::MAX as u32 {
        return None;
    }
    let next = if code == 0xD7FF { 0xE000 } else { code + 1 };
    char::from_u32(next)
}

/// Query the full domain entry of a committed or in-transaction row by history id.
fn query_history_by_id(
    connection: &Connection,
    entry_id: &str,
) -> Result<Option<CommandHistoryEntry>, rusqlite::Error> {
    let mut statement = connection.prepare_cached(
        "SELECT id, command, source, target, session_id, pane_id, tab_id, profile_id, remote_host_id, cwd, shell, created_at \
         FROM command_history WHERE id = ?1",
    )?;
    statement.query_row([entry_id], history_from_row).optional()
}

/// Convert stable enum strings in a SQLite row into domain newtypes.
fn history_from_row(row: &Row<'_>) -> Result<CommandHistoryEntry, rusqlite::Error> {
    let source_text: String = row.get(2)?;
    let target_text: String = row.get(3)?;
    let source = parse_source(&source_text).ok_or_else(|| invalid_column_value(2))?;
    let target = parse_target(&target_text).ok_or_else(|| invalid_column_value(3))?;
    let session_id = row
        .get::<_, Option<String>>(4)?
        .map(|value| SessionId::parse(&value).map_err(|_| invalid_column_value(4)))
        .transpose()?;
    let pane_id = row
        .get::<_, Option<String>>(5)?
        .map(|value| PaneId::parse(&value).map_err(|_| invalid_column_value(5)))
        .transpose()?;
    let tab_id = row
        .get::<_, Option<String>>(6)?
        .map(|value| TabId::parse(&value).map_err(|_| invalid_column_value(6)))
        .transpose()?;
    let remote_host_id = row
        .get::<_, Option<String>>(8)?
        .map(|value| HostId::parse(&value).map_err(|_| invalid_column_value(8)))
        .transpose()?;
    Ok(CommandHistoryEntry {
        id: row.get(0)?,
        command: row.get(1)?,
        source,
        target,
        session_id,
        pane_id,
        tab_id,
        profile_id: row.get(7)?,
        remote_host_id,
        cwd: row.get(9)?,
        shell: row.get(10)?,
        created_at: row.get(11)?,
    })
}

/// Construct a SQLite conversion error that contains no raw database field values.
fn invalid_column_value(index: usize) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        Type::Text,
        Box::new(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid persisted enum or identity",
        )),
    )
}

/// Map command sources to stable enum text persisted in the database.
const fn source_as_str(source: CommandHistorySource) -> &'static str {
    match source {
        CommandHistorySource::User => "user",
        CommandHistorySource::Snippet => "snippet",
        CommandHistorySource::Workflow => "workflow",
        CommandHistorySource::Broadcast => "broadcast",
        CommandHistorySource::Tool => "tool",
    }
}

/// Parse the SQLite source value; unknown values must not be forced into user.
fn parse_source(source: &str) -> Option<CommandHistorySource> {
    match source {
        "user" => Some(CommandHistorySource::User),
        "snippet" => Some(CommandHistorySource::Snippet),
        "workflow" => Some(CommandHistorySource::Workflow),
        "broadcast" => Some(CommandHistorySource::Broadcast),
        "tool" => Some(CommandHistorySource::Tool),
        _ => None,
    }
}

/// Parse the SQLite target value, accepting only the canonical name `container`.
fn parse_target(target: &str) -> Option<CommandHistoryTarget> {
    match target {
        "local" => Some(CommandHistoryTarget::Local),
        "ssh" => Some(CommandHistoryTarget::Ssh),
        "telnet" => Some(CommandHistoryTarget::Telnet),
        "serial" => Some(CommandHistoryTarget::Serial),
        "container" => Some(CommandHistoryTarget::Container),
        _ => None,
    }
}

/// Build a SQL LIKE pattern for contains semantics, escaping user input wildcards.
fn like_contains_pattern(query: &str) -> String {
    let mut pattern = String::with_capacity(query.len() + 2);
    pattern.push('%');
    for character in query.chars() {
        if matches!(character, '\\' | '%' | '_') {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    pattern.push('%');
    pattern
}

/// Map SQLite errors into public errors that never echo SQL parameters or command bodies.
fn map_sqlite_error(context: &'static str, error: rusqlite::Error) -> AppError {
    AppError::infrastructure_with_source(context, error)
}
