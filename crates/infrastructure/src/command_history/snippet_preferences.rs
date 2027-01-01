//! Adapts snippet favorites and usage receipts onto the minimal command.sqlite v4 tables.
//!
//! Batch reads are merged into a single `IN` query grouped by origin to eliminate N+1;
//! the usage receipt table is auto-pruned by row limit, while cumulative statistics and favorites stay in `snippet_preferences`.
//!
//! @author kongweiguang

use std::{collections::HashSet, io};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    commands::{
        CommandHistoryAvailability, CommandHistoryRepository, CommandHistoryUnavailableReason,
        SnippetPreferenceAvailability, SnippetPreferenceRepository,
        SnippetPreferenceUnavailableReason,
    },
};
use kerminal_domain::commands::{
    SnippetCatalogOrigin, SnippetPreference, SnippetPreferenceKey, SnippetUsageAction,
    SnippetUsageClearResult, SnippetUsageReceipt, SnippetUsageRecordRequest,
};
use rusqlite::{
    Connection, OptionalExtension, Row, TransactionBehavior, params, params_from_iter,
    types::{Type, Value as SqlValue},
};

use super::{SqliteCommandHistoryRepository, should_check_row_cap, unix_timestamp_millis};

const MAX_PREFERENCE_KEYS: usize = 500;
/// Maximum number of newest idempotent usage receipts kept per database; over-limit pruning only affects receipts, not preference-table statistics.
const MAX_SNIPPET_USAGE_RECEIPTS: i64 = 50_000;

#[async_trait]
impl SnippetPreferenceRepository for SqliteCommandHistoryRepository {
    /// Preference queries use the same database connection and run on the thread pool, so synchronous SQLite never blocks the UI executor.
    async fn list(&self, keys: Vec<SnippetPreferenceKey>) -> AppResult<Vec<SnippetPreference>> {
        let repository = self.clone();
        tokio::task::spawn_blocking(move || repository.list_snippet_preferences_sync(keys))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("片段偏好查询任务未完成", source)
            })?
    }

    /// Favoriting only updates the favorite column, preserves concurrent usage statistics, and returns the real database projection after commit.
    async fn set_favorite(
        &self,
        key: SnippetPreferenceKey,
        favorite: bool,
    ) -> AppResult<SnippetPreference> {
        let repository = self.clone();
        tokio::task::spawn_blocking(move || repository.set_snippet_favorite_sync(key, favorite))
            .await
            .map_err(|source| AppError::infrastructure_with_source("片段收藏任务未完成", source))?
    }

    /// Write the receipt and statistics in one transaction with a stable receipt ID; a retry with the same ID after cancellation never double-counts.
    async fn record_usage(
        &self,
        request: SnippetUsageRecordRequest,
    ) -> AppResult<SnippetUsageReceipt> {
        let repository = self.clone();
        tokio::task::spawn_blocking(move || repository.record_snippet_usage_sync(request))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("片段使用记录任务未完成", source)
            })?
    }

    /// The same immediate transaction clears all usage receipts and resets statistics; the favorite column is excluded from the UPDATE.
    async fn clear_usage(&self) -> AppResult<SnippetUsageClearResult> {
        let repository = self.clone();
        tokio::task::spawn_blocking(move || repository.clear_snippet_usage_sync())
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("片段使用清理任务未完成", source)
            })?
    }

    /// Preference state reuses command.sqlite startup diagnostics, never degrading mismatched schemas or corrupt databases into an empty list.
    fn availability(&self) -> SnippetPreferenceAvailability {
        let availability = CommandHistoryRepository::availability(self);
        match availability {
            CommandHistoryAvailability::Available => SnippetPreferenceAvailability::Available,
            CommandHistoryAvailability::Unavailable { reason } => {
                SnippetPreferenceAvailability::Unavailable {
                    reason: map_unavailable_reason(reason),
                }
            }
        }
    }
}

impl SqliteCommandHistoryRepository {
    /// Merge up to 500 deduplicated keys into one parameterized `IN` query grouped by origin, eliminating N+1 round trips.
    ///
    /// @author kongweiguang
    fn list_snippet_preferences_sync(
        &self,
        keys: Vec<SnippetPreferenceKey>,
    ) -> AppResult<Vec<SnippetPreference>> {
        if keys.len() > MAX_PREFERENCE_KEYS {
            return Err(AppError::invalid("单次片段偏好查询数量超限"));
        }
        let mut user_ids = Vec::new();
        let mut builtin_ids = Vec::new();
        let mut seen = HashSet::with_capacity(keys.len());
        for key in keys {
            validate_key(&key)?;
            if !seen.insert((key.origin, key.snippet_id.clone())) {
                continue;
            }
            match key.origin {
                SnippetCatalogOrigin::User => user_ids.push(key.snippet_id),
                SnippetCatalogOrigin::Builtin => builtin_ids.push(key.snippet_id),
            }
        }
        let inner = self.require_inner()?;
        if user_ids.is_empty() && builtin_ids.is_empty() {
            return Ok(Vec::new());
        }

        let (sql, values) = build_batch_preferences_query(&user_ids, &builtin_ids);
        let _storage_guard = inner
            .storage
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库存储锁不可用"))?;
        let connection = inner
            .connection
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库连接状态异常"))?;
        // The number of IN placeholders varies per call, so prepare_cached is not used to avoid flushing the fixed hot-statement cache.
        let mut statement = connection
            .prepare(&sql)
            .map_err(|source| sqlite_error("准备片段偏好批量查询失败", source))?;
        let rows = statement
            .query_map(params_from_iter(values), preference_from_row)
            .map_err(|source| sqlite_error("执行片段偏好批量查询失败", source))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|source| sqlite_error("读取片段偏好结果失败", source))
    }

    /// Favorite writes serialize through an immediate transaction, and only on commit error confirm the semantic result by re-reading the target favorite.
    fn set_snippet_favorite_sync(
        &self,
        key: SnippetPreferenceKey,
        favorite: bool,
    ) -> AppResult<SnippetPreference> {
        validate_key(&key)?;
        let inner = self.require_inner()?;
        let _storage_guard = inner
            .storage
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库存储锁不可用"))?;
        let mut connection = inner
            .connection
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库连接状态异常"))?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| sqlite_error("开始片段收藏事务失败", source))?;
        {
            let mut statement = transaction
                .prepare_cached(
                    "INSERT INTO snippet_preferences (origin, snippet_id, favorite) \
                     VALUES (?1, ?2, ?3) \
                     ON CONFLICT(origin, snippet_id) DO UPDATE SET \
                        favorite = excluded.favorite, \
                        updated_at = datetime('now')",
                )
                .map_err(|source| sqlite_error("准备片段收藏写入失败", source))?;
            statement
                .execute(params![
                    origin_as_str(key.origin),
                    key.snippet_id,
                    favorite as i64
                ])
                .map_err(|source| sqlite_error("保存片段收藏失败", source))?;
        }
        let preference = query_preference(&transaction, &key)
            .map_err(|source| sqlite_error("读取片段收藏结果失败", source))?
            .ok_or_else(|| AppError::infrastructure("片段收藏写入后未找到偏好行"))?;

        if let Err(commit_error) = transaction.commit() {
            return match query_preference(&connection, &key) {
                Ok(Some(current)) if current.favorite == favorite => Ok(current),
                Ok(_) => Err(sqlite_error("提交片段收藏失败", commit_error)),
                Err(read_error) => Err(AppError::outcome_unknown_with_source(
                    "片段收藏提交结果未知，请重新读取目录确认",
                    read_error,
                )),
            };
        }
        Ok(preference)
    }

    /// Receipt and counter use one immediate transaction; a duplicate ID only returns idempotently when source, snippet and action all match exactly.
    ///
    /// @author kongweiguang
    fn record_snippet_usage_sync(
        &self,
        request: SnippetUsageRecordRequest,
    ) -> AppResult<SnippetUsageReceipt> {
        validate_key(&request.key)?;
        validate_receipt_id(&request.receipt_id)?;
        let now = unix_timestamp_millis()?;
        let inner = self.require_inner()?;
        let _storage_guard = inner
            .storage
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库存储锁不可用"))?;
        let mut connection = inner
            .connection
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库连接状态异常"))?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| sqlite_error("开始片段使用事务失败", source))?;

        let inserted = {
            let mut statement = transaction
                .prepare_cached(
                    "INSERT INTO snippet_usage_receipts ( \
                        receipt_id, origin, snippet_id, action, created_at_unix_ms \
                     ) VALUES (?1, ?2, ?3, ?4, ?5) \
                     ON CONFLICT(receipt_id) DO NOTHING",
                )
                .map_err(|source| sqlite_error("准备片段使用回执写入失败", source))?;
            statement
                .execute(params![
                    request.receipt_id,
                    origin_as_str(request.key.origin),
                    request.key.snippet_id,
                    action_as_str(request.action),
                    now,
                ])
                .map_err(|source| sqlite_error("写入片段使用回执失败", source))?
        };

        if inserted == 0 {
            let existing = query_receipt(&transaction, &request.receipt_id)
                .map_err(|source| sqlite_error("读取已有片段使用回执失败", source))?
                .ok_or_else(|| AppError::infrastructure("重复片段回执在事务中消失"))?;
            if existing.key == request.key && existing.action == request.action {
                return Ok(existing);
            }
            return Err(AppError::conflict(
                "片段使用回执标识已用于另一项操作，原统计未改变",
            ));
        }

        {
            let mut statement = transaction
                .prepare_cached(
                    "INSERT INTO snippet_preferences ( \
                        origin, snippet_id, use_count, last_action, last_used_at_unix_ms \
                     ) VALUES (?1, ?2, 1, ?3, ?4) \
                     ON CONFLICT(origin, snippet_id) DO UPDATE SET \
                        use_count = snippet_preferences.use_count + 1, \
                        last_action = excluded.last_action, \
                        last_used_at_unix_ms = excluded.last_used_at_unix_ms, \
                        updated_at = datetime('now')",
                )
                .map_err(|source| sqlite_error("准备片段使用统计更新失败", source))?;
            statement
                .execute(params![
                    origin_as_str(request.key.origin),
                    request.key.snippet_id,
                    action_as_str(request.action),
                    now,
                ])
                .map_err(|source| sqlite_error("更新片段使用统计失败", source))?;
        }

        if should_check_row_cap(&inner.receipt_inserts_since_prune) {
            prune_excess_receipt_rows(&transaction, MAX_SNIPPET_USAGE_RECEIPTS)
                .map_err(|source| sqlite_error("裁剪超限片段回执失败", source))?;
        }

        let receipt = SnippetUsageReceipt {
            receipt_id: request.receipt_id.clone(),
            key: request.key.clone(),
            action: request.action,
            occurred_at_unix_ms: now,
        };
        if let Err(commit_error) = transaction.commit() {
            return match query_receipt(&connection, &request.receipt_id) {
                Ok(Some(current))
                    if current.key == request.key && current.action == request.action =>
                {
                    Ok(current)
                }
                Ok(Some(_)) => Err(AppError::conflict(
                    "片段使用回执标识已用于另一项操作，原统计未改变",
                )),
                Ok(None) => Err(sqlite_error("提交片段使用事务失败", commit_error)),
                Err(read_error) => Err(AppError::outcome_unknown_with_source(
                    "片段使用事务提交结果未知，请用相同回执标识重新读取",
                    read_error,
                )),
            };
        }
        Ok(receipt)
    }

    /// Usage-statistics cleanup atomically deletes receipts and resets active fields, preserving all preference rows and favorite values.
    fn clear_snippet_usage_sync(&self) -> AppResult<SnippetUsageClearResult> {
        let inner = self.require_inner()?;
        let _storage_guard = inner
            .storage
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库存储锁不可用"))?;
        let mut connection = inner
            .connection
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库连接状态异常"))?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| sqlite_error("开始片段统计清理事务失败", source))?;
        let receipts_removed = {
            let mut statement = transaction
                .prepare_cached("DELETE FROM snippet_usage_receipts")
                .map_err(|source| sqlite_error("准备片段使用回执清理失败", source))?;
            statement
                .execute([])
                .map_err(|source| sqlite_error("清理片段使用回执失败", source))?
        };
        let preferences_reset = {
            let mut statement = transaction
                .prepare_cached(
                    "UPDATE snippet_preferences SET use_count = 0, last_action = NULL, \
                        last_used_at_unix_ms = NULL, updated_at = datetime('now') \
                     WHERE use_count <> 0 OR last_action IS NOT NULL OR last_used_at_unix_ms IS NOT NULL",
                )
                .map_err(|source| sqlite_error("准备片段使用统计重置失败", source))?;
            statement
                .execute([])
                .map_err(|source| sqlite_error("重置片段使用统计失败", source))?
        };
        let result = SnippetUsageClearResult {
            receipts_removed: u64::try_from(receipts_removed)
                .map_err(|_| AppError::infrastructure("片段回执删除计数超出范围"))?,
            preferences_reset: u64::try_from(preferences_reset)
                .map_err(|_| AppError::infrastructure("片段偏好重置计数超出范围"))?,
        };

        if let Err(commit_error) = transaction.commit() {
            return match usage_state_is_clear(&connection) {
                Ok(true) => Ok(result),
                Ok(false) => Err(sqlite_error("提交片段统计清理事务失败", commit_error)),
                Err(read_error) => Err(AppError::outcome_unknown_with_source(
                    "片段统计清理结果未知，请重新读取后再操作",
                    read_error,
                )),
            };
        }
        Ok(result)
    }
}

/// Build the batch primary-key query grouped by `origin`, so SQLite uses primary-key index lookup on both branches.
fn build_batch_preferences_query(
    user_ids: &[String],
    builtin_ids: &[String],
) -> (String, Vec<SqlValue>) {
    let mut values = Vec::with_capacity(user_ids.len() + builtin_ids.len());
    let mut branches = Vec::with_capacity(2);
    for (origin, ids) in [("user", user_ids), ("builtin", builtin_ids)] {
        if ids.is_empty() {
            continue;
        }
        let placeholders = ids
            .iter()
            .map(|id| {
                values.push(SqlValue::Text(id.clone()));
                format!("?{}", values.len())
            })
            .collect::<Vec<_>>()
            .join(", ");
        branches.push(format!(
            "(origin = '{origin}' AND snippet_id IN ({placeholders}))"
        ));
    }
    let sql = format!(
        "SELECT origin, snippet_id, favorite, use_count, last_action, last_used_at_unix_ms \
         FROM snippet_preferences WHERE {}",
        branches.join(" OR ")
    );
    (sql, values)
}

/// Keep only the newest `max_rows` usage receipts, relying on reverse scan over the ascending covering index to avoid a temporary sort.
fn prune_excess_receipt_rows(
    connection: &Connection,
    max_rows: i64,
) -> Result<usize, rusqlite::Error> {
    let mut statement = connection.prepare_cached(
        "DELETE FROM snippet_usage_receipts \
         WHERE rowid IN ( \
             SELECT rowid FROM snippet_usage_receipts \
             ORDER BY created_at_unix_ms DESC, rowid DESC \
             LIMIT -1 OFFSET ?1 \
         )",
    )?;
    statement.execute([max_rows])
}

/// Map the history database's unavailable categories onto the preference port, keeping the local terminal usable without hiding failure causes.
fn map_unavailable_reason(
    reason: CommandHistoryUnavailableReason,
) -> SnippetPreferenceUnavailableReason {
    match reason {
        CommandHistoryUnavailableReason::UnsupportedSchemaVersion(version) => {
            SnippetPreferenceUnavailableReason::UnsupportedSchemaVersion(version)
        }
        CommandHistoryUnavailableReason::CorruptDatabase => {
            SnippetPreferenceUnavailableReason::CorruptDatabase
        }
        CommandHistoryUnavailableReason::StorageUnavailable => {
            SnippetPreferenceUnavailableReason::StorageUnavailable
        }
        CommandHistoryUnavailableReason::BackupFailed => {
            SnippetPreferenceUnavailableReason::BackupFailed
        }
        CommandHistoryUnavailableReason::StorageLockUnavailable => {
            SnippetPreferenceUnavailableReason::StorageLockUnavailable
        }
    }
}

/// Validate the portable filename subset of directory identities; SQLite and TOML repositories share the same boundary.
fn validate_key(key: &SnippetPreferenceKey) -> AppResult<()> {
    let id = key.snippet_id.as_str();
    if id.is_empty()
        || id.len() > 160
        || matches!(id, "." | "..")
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(AppError::invalid("片段偏好标识无效"));
    }
    Ok(())
}

/// The receipt is assigned by the use case but still re-validated in the adapter, keeping unbounded or control characters out of primary keys.
fn validate_receipt_id(receipt_id: &str) -> AppResult<()> {
    if receipt_id.is_empty()
        || receipt_id.chars().count() > 160
        || receipt_id.chars().any(char::is_control)
    {
        return Err(AppError::invalid("片段使用回执标识无效"));
    }
    Ok(())
}

/// Map preference rows to stable domain DTOs; unknown enums or abnormal values are database corruption, not defaults.
fn preference_from_row(row: &Row<'_>) -> Result<SnippetPreference, rusqlite::Error> {
    let origin_text: String = row.get(0)?;
    let origin = parse_origin(&origin_text).ok_or_else(|| invalid_text_column(0))?;
    let snippet_id: String = row.get(1)?;
    let favorite_value: i64 = row.get(2)?;
    let favorite = match favorite_value {
        0 => false,
        1 => true,
        _ => return Err(invalid_integer_column(2)),
    };
    let use_count: i64 = row.get(3)?;
    let use_count = u64::try_from(use_count).map_err(|_| invalid_integer_column(3))?;
    let action = row
        .get::<_, Option<String>>(4)?
        .map(|value| parse_action(&value).ok_or_else(|| invalid_text_column(4)))
        .transpose()?;
    Ok(SnippetPreference {
        key: SnippetPreferenceKey { origin, snippet_id },
        favorite,
        use_count,
        last_action: action,
        last_used_at_unix_ms: row.get(5)?,
    })
}

/// Read committed operations from the receipt table, used for stable retries and read-only confirmation after commit errors.
fn query_receipt(
    connection: &Connection,
    receipt_id: &str,
) -> Result<Option<SnippetUsageReceipt>, rusqlite::Error> {
    let mut statement = connection.prepare_cached(
        "SELECT receipt_id, origin, snippet_id, action, created_at_unix_ms \
         FROM snippet_usage_receipts WHERE receipt_id = ?1",
    )?;
    statement
        .query_row([receipt_id], |row| {
            let origin_text: String = row.get(1)?;
            let action_text: String = row.get(3)?;
            Ok(SnippetUsageReceipt {
                receipt_id: row.get(0)?,
                key: SnippetPreferenceKey {
                    origin: parse_origin(&origin_text).ok_or_else(|| invalid_text_column(1))?,
                    snippet_id: row.get(2)?,
                },
                action: parse_action(&action_text).ok_or_else(|| invalid_text_column(3))?,
                occurred_at_unix_ms: row.get(4)?,
            })
        })
        .optional()
}

/// The same query serves both in-transaction favorite results and read-only re-reads after commit failure.
fn query_preference(
    connection: &Connection,
    key: &SnippetPreferenceKey,
) -> Result<Option<SnippetPreference>, rusqlite::Error> {
    let mut statement = connection.prepare_cached(
        "SELECT origin, snippet_id, favorite, use_count, last_action, last_used_at_unix_ms \
         FROM snippet_preferences WHERE origin = ?1 AND snippet_id = ?2",
    )?;
    statement
        .query_row(
            params![origin_as_str(key.origin), key.snippet_id],
            preference_from_row,
        )
        .optional()
}

/// Confirm the observable state after a clear commit; when unprovable, the caller returns OutcomeUnknown.
fn usage_state_is_clear(connection: &Connection) -> Result<bool, rusqlite::Error> {
    let remaining_receipts: i64 =
        connection.query_row("SELECT count(*) FROM snippet_usage_receipts", [], |row| {
            row.get(0)
        })?;
    if remaining_receipts != 0 {
        return Ok(false);
    }
    connection.query_row(
        "SELECT NOT EXISTS ( \
            SELECT 1 FROM snippet_preferences \
            WHERE use_count <> 0 OR last_action IS NOT NULL OR last_used_at_unix_ms IS NOT NULL \
         )",
        [],
        |row| row.get(0),
    )
}

/// Explicitly map database fixed text values, so serde spelling or variant order never becomes the persistence contract.
const fn origin_as_str(origin: SnippetCatalogOrigin) -> &'static str {
    match origin {
        SnippetCatalogOrigin::User => "user",
        SnippetCatalogOrigin::Builtin => "builtin",
    }
}

/// Parse stored values into known sources; unknown values must not be merged into user snippets.
fn parse_origin(value: &str) -> Option<SnippetCatalogOrigin> {
    match value {
        "user" => Some(SnippetCatalogOrigin::User),
        "builtin" => Some(SnippetCatalogOrigin::Builtin),
        _ => None,
    }
}

/// Always use `copyRendered`, never writing the domain enum's serde representation into the database.
const fn action_as_str(action: SnippetUsageAction) -> &'static str {
    match action {
        SnippetUsageAction::Insert => "insert",
        SnippetUsageAction::Run => "run",
        SnippetUsageAction::CopyRendered => "copyRendered",
    }
}

/// Read the database action column, rejecting unknown values to keep visible recovery instead of wrong projections.
fn parse_action(value: &str) -> Option<SnippetUsageAction> {
    match value {
        "insert" => Some(SnippetUsageAction::Insert),
        "run" => Some(SnippetUsageAction::Run),
        "copyRendered" => Some(SnippetUsageAction::CopyRendered),
        _ => None,
    }
}

/// Construct a conversion error for unknown database text values without echoing row content.
fn invalid_text_column(index: usize) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        Type::Text,
        Box::new(io::Error::new(
            io::ErrorKind::InvalidData,
            "unknown snippet preference value",
        )),
    )
}

/// Construct a stable conversion error for SQLite values violating schema constraints.
fn invalid_integer_column(index: usize) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        Type::Integer,
        Box::new(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid snippet preference integer",
        )),
    )
}

/// SQLite error mapping contains no SQL parameters, preventing error text from leaking local directories or other user content.
fn sqlite_error(context: &'static str, source: rusqlite::Error) -> AppError {
    AppError::infrastructure_with_source(context, source)
}
