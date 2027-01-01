//! 命令历史 application port 的 SQLite adapter。
//!
//! 查询与清理按非空过滤条件动态拼装参数化谓词，使 SQLite 能命中复合索引；
//! 写入统一记录 `created_at_unix_ms` 并按行数上限自动裁剪，避免数据库无限膨胀。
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

use crate::storage::StorageCoordinator;

use super::{
    CommandHistoryInitError, SqliteCommandHistoryInner, open_inner, should_check_row_cap,
    target_as_str, unix_timestamp_millis,
};

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;
/// 命令历史单库最多保留的最新记录数，超限后按时间与 rowid 倒序裁剪最旧条目。
const MAX_COMMAND_HISTORY_ROWS: i64 = 50_000;

/// 多 async 用例共享一条串行化 SQLite connection，事务边界由 repository 显式管理。
#[derive(Clone)]
pub struct SqliteCommandHistoryRepository {
    pub(super) inner: Option<Arc<SqliteCommandHistoryInner>>,
    pub(super) availability: CommandHistoryAvailability,
}

#[async_trait]
impl CommandHistoryRepository for SqliteCommandHistoryRepository {
    /// 返回启动时锁定的 feature 状态，让 UI 区分空数据库与不可用历史。
    fn availability(&self) -> CommandHistoryAvailability {
        self.availability
    }

    /// 按过滤条件查询最多 500 项，稳定按毫秒时间戳和 rowid 倒序。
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

    /// 前缀比较采用 UTF-8 字节序范围谓词且先于结果截断，避免 BLOB 截取阻断索引利用。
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

    /// 持久化前再次规范化并过滤敏感命令，保证直接调用 port 也不会绕过安全规则。
    async fn append(&self, draft: CommandHistoryDraft) -> AppResult<CommandHistoryEntry> {
        let repository = self.clone();
        task::spawn_blocking(move || repository.append_sync(draft))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("写入命令历史任务失败", source)
            })?
    }

    /// 按稳定 id 幂等删除一条记录。
    async fn delete(&self, entry_id: String) -> AppResult<bool> {
        let repository = self.clone();
        task::spawn_blocking(move || repository.delete_sync(&entry_id))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("删除命令历史任务失败", source)
            })?
    }

    /// 清理明确会话/pane/host 范围；空筛选保留既有全部清空语义。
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
    /// 接收共享配置存储协调器，确保备份与其它持久化事务共用文件锁。
    pub fn open(storage: StorageCoordinator) -> Result<Self, CommandHistoryInitError> {
        let inner = open_inner(storage)?;
        Ok(Self {
            inner: Some(inner),
            availability: CommandHistoryAvailability::Available,
        })
    }

    /// 初始化失败时保留 typed unavailable 状态，使终端与其它桌面能力仍可运行。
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

    /// 将不可用状态映射为稳定错误，任何历史操作都不能把失败伪装为空结果。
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

    /// 按实际提供的非空条件动态构造 WHERE 谓词，消除 `(? IS NULL OR col = ?)` 对索引优化器的阻断。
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

    /// 在同一事务内写入毫秒时间戳、回读数据库生成字段，并按间隔执行行数上限裁剪。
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

    /// 删除单行时使用共享存储锁和缓存语句，防止工作区同步读取到事务中间状态。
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

    /// 仅针对非空上下文动态构造参数化 WHERE，使范围清理直接命中对应复合索引。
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

    /// 统一处理 mutex poison，避免直接 panic 破坏桌面应用其它会话。
    fn lock_connection(&self) -> AppResult<std::sync::MutexGuard<'_, Connection>> {
        self.require_inner()?
            .connection
            .lock()
            .map_err(|_| AppError::infrastructure("命令数据库连接状态异常"))
    }
}

/// 根据非空过滤项构造查询语句与绑定值，所有用户值均走参数绑定，杜绝拼接 SQL 注入。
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

/// 根据非空范围条件构造 DELETE 语句；全部为空时直接清空表以保持原有语义。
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

/// 按时间与 rowid 倒序保留最新 `max_rows` 条命令历史，依靠升序覆盖索引反向扫描完成裁剪。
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

/// 计算 UTF-8 字典序下 `prefix` 的最小严格上界，以纯文本范围比较替代 BLOB 截取。
/// SQLite TEXT 默认使用 BINARY（无符号 UTF-8 字节序），与 Unicode 标量值顺序严格等价。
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

/// 返回紧随给定 Unicode 标量值的下一个有效标量值，跳过 UTF-16 代理项空洞。
fn next_unicode_scalar(value: char) -> Option<char> {
    let code = value as u32;
    if code == char::MAX as u32 {
        return None;
    }
    let next = if code == 0xD7FF { 0xE000 } else { code + 1 };
    char::from_u32(next)
}

/// 根据历史 id 查询已提交或当前事务中的完整领域 entry。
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

/// 将 SQLite row 中的稳定枚举字符串转换为领域新类型。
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

/// 构造不包含数据库原始字段值的 SQLite 转换错误。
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

/// 将命令来源映射为数据库保存的稳定枚举文本。
const fn source_as_str(source: CommandHistorySource) -> &'static str {
    match source {
        CommandHistorySource::User => "user",
        CommandHistorySource::Snippet => "snippet",
        CommandHistorySource::Workflow => "workflow",
        CommandHistorySource::Broadcast => "broadcast",
        CommandHistorySource::Tool => "tool",
    }
}

/// 解析 SQLite 中的 source 值，未知值不能强行归入 user。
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

/// 解析 SQLite target 值，仅接受规范名称 `container`。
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

/// 按 contains 语义构建 SQL LIKE 模式并转义用户输入的通配符。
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

/// 将 SQLite 错误映射为不回显 SQL 参数或命令正文的公开错误。
fn map_sqlite_error(context: &'static str, error: rusqlite::Error) -> AppError {
    AppError::infrastructure_with_source(context, error)
}
