//! Current minimal 4-table command.sqlite schema (v4); no legacy-format migration path is kept.
//!
//! Only closed-loop core tables are kept: `command_history`, `command_suggestion_feedback`,
//! `snippet_preferences`、`snippet_usage_receipts`。
//! Time indexes of `command_history` and `snippet_usage_receipts` are declared ascending, so
//! `ORDER BY created_at_unix_ms DESC, rowid DESC` can reverse-scan the B-tree without a temporary sort.
//!
//! @author kongweiguang

use rusqlite::Connection;

use super::error::CommandHistoryInitError;

pub(super) const CURRENT_SCHEMA_VERSION: u32 = 4;

/// New databases create the current minimal 4-table structure directly and validate metadata, keeping historical DDL out of the startup path.
///
/// @author kongweiguang
pub(super) fn initialize_current(conn: &mut Connection) -> Result<(), CommandHistoryInitError> {
    let tx = conn.transaction()?;
    tx.execute_batch(CURRENT_SCHEMA)?;
    tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
    validate_current_structure(&tx)?;
    tx.commit()?;
    Ok(())
}

/// Version and actual structure must both match exactly; any older, newer or incomplete structure is safely rejected without overwriting the original file.
///
/// @author kongweiguang
pub(super) fn require_current(conn: &Connection) -> Result<(), CommandHistoryInitError> {
    let version = schema_version(conn)?;
    if version != CURRENT_SCHEMA_VERSION {
        return Err(CommandHistoryInitError::UnsupportedSchemaVersion(version));
    }
    validate_current_structure(conn)
}

/// Verify required columns, primary keys and indexes through SQLite metadata; ordering and pruning depend on rowid, so WITHOUT ROWID is rejected.
/// Unrelated tables and extra columns are allowed; no DDL text-format comparison is relied on.
///
/// @author kongweiguang
pub(super) fn validate_current_structure(conn: &Connection) -> Result<(), CommandHistoryInitError> {
    let mut columns = conn.prepare("SELECT name FROM pragma_table_info(?1)")?;
    for (table, required) in REQUIRED_COLUMNS {
        let is_table: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_list WHERE schema='main' AND type='table'
             AND name=?1 COLLATE NOCASE AND wr=0)",
            [table],
            |row| row.get(0),
        )?;
        let actual = columns
            .query_map([table], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        if !is_table
            || required
                .iter()
                .any(|column| !actual.iter().any(|name| name.eq_ignore_ascii_case(column)))
        {
            return Err(CommandHistoryInitError::InvalidSchemaStructure);
        }
    }
    let indexes_match: bool = conn.query_row(REQUIRED_INDEXES, [], |row| row.get(0))?;
    if !indexes_match {
        return Err(CommandHistoryInitError::InvalidSchemaStructure);
    }
    Ok(())
}

/// Read the file's own version marker; negative values are treated as corruption, not a valid version.
///
/// @author kongweiguang
pub(super) fn schema_version(conn: &Connection) -> Result<u32, CommandHistoryInitError> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    u32::try_from(version).map_err(|_| CommandHistoryInitError::InvalidSchemaVersion)
}

const REQUIRED_COLUMNS: &[(&str, &[&str])] = &[
    (
        "command_history",
        &[
            "id",
            "command",
            "source",
            "target",
            "session_id",
            "pane_id",
            "tab_id",
            "profile_id",
            "remote_host_id",
            "cwd",
            "shell",
            "created_at_unix_ms",
            "created_at",
        ],
    ),
    (
        "command_suggestion_feedback",
        &[
            "id",
            "action",
            "provider",
            "target",
            "replacement_text",
            "input",
            "source_id",
            "session_id",
            "pane_id",
            "profile_id",
            "remote_host_id",
            "cwd",
            "shell",
            "created_at_unix_ms",
            "created_at",
        ],
    ),
    (
        "snippet_preferences",
        &[
            "origin",
            "snippet_id",
            "favorite",
            "use_count",
            "last_action",
            "last_used_at_unix_ms",
            "updated_at",
        ],
    ),
    (
        "snippet_usage_receipts",
        &[
            "receipt_id",
            "origin",
            "snippet_id",
            "action",
            "created_at_unix_ms",
            "created_at",
        ],
    ),
];

const REQUIRED_INDEXES: &str = r#"
WITH required_index(table_name, index_name, keys) AS (VALUES
    ('command_history', 'idx_command_history_created_at', 'created_at_unix_ms:0'),
    ('command_history', 'idx_command_history_target_created_at', 'target:0,created_at_unix_ms:0'),
    ('command_history', 'idx_command_history_remote_host_created_at', 'remote_host_id:0,created_at_unix_ms:0'),
    ('command_history', 'idx_command_history_session_created_at', 'session_id:0,created_at_unix_ms:0'),
    ('command_history', 'idx_command_history_pane_created_at', 'pane_id:0,created_at_unix_ms:0'),
    ('command_suggestion_feedback', 'idx_command_suggestion_feedback_scoring', 'target:0,remote_host_id:0,replacement_text:0,action:0'),
    ('command_suggestion_feedback', 'idx_command_suggestion_feedback_created_at', 'created_at_unix_ms:0'),
    ('snippet_preferences', 'idx_snippet_preferences_recent', 'last_used_at_unix_ms:1'),
    ('snippet_preferences', 'idx_snippet_preferences_favorite', 'favorite:1,origin:0,snippet_id:0'),
    ('snippet_usage_receipts', 'idx_snippet_usage_receipts_created', 'created_at_unix_ms:0')
), required_primary_key(table_name, keys) AS (VALUES
    ('command_history', 'id'),
    ('command_suggestion_feedback', 'id'),
    ('snippet_preferences', 'origin,snippet_id'),
    ('snippet_usage_receipts', 'receipt_id')
)
SELECT NOT EXISTS (
    SELECT 1 FROM required_index r
    WHERE NOT EXISTS (
        SELECT 1 FROM pragma_index_list(r.table_name) i
        WHERE i.name=r.index_name COLLATE NOCASE AND i.partial=0 AND i."unique"=0
    ) OR r.keys IS NOT (
        SELECT group_concat(lower(name) || ':' || "desc", ',') FROM (
            SELECT name, "desc" FROM pragma_index_xinfo(r.index_name) WHERE key=1 ORDER BY seqno
        )
    )
) AND NOT EXISTS (
    SELECT 1 FROM required_primary_key r
    WHERE r.keys IS NOT (
        SELECT group_concat(lower(name), ',') FROM (
            SELECT name FROM pragma_table_info(r.table_name) WHERE pk>0 ORDER BY pk
        )
    )
);
"#;

const CURRENT_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS command_history (
    id TEXT PRIMARY KEY NOT NULL,
    command TEXT NOT NULL,
    source TEXT NOT NULL DEFAULT 'user' CHECK (source IN ('user','snippet','workflow','broadcast','tool')),
    target TEXT NOT NULL DEFAULT 'local' CHECK (target IN ('local','ssh','telnet','serial','container')),
    session_id TEXT,
    pane_id TEXT,
    tab_id TEXT,
    profile_id TEXT,
    remote_host_id TEXT,
    cwd TEXT,
    shell TEXT,
    created_at_unix_ms INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
-- 升序键配合隐式 rowid ASC 可被 ORDER BY created_at_unix_ms DESC, rowid DESC 直接反向扫描，零临时 B-tree。
CREATE INDEX IF NOT EXISTS idx_command_history_created_at
    ON command_history(created_at_unix_ms);
CREATE INDEX IF NOT EXISTS idx_command_history_target_created_at
    ON command_history(target, created_at_unix_ms);
CREATE INDEX IF NOT EXISTS idx_command_history_remote_host_created_at
    ON command_history(remote_host_id, created_at_unix_ms);
CREATE INDEX IF NOT EXISTS idx_command_history_session_created_at
    ON command_history(session_id, created_at_unix_ms);
CREATE INDEX IF NOT EXISTS idx_command_history_pane_created_at
    ON command_history(pane_id, created_at_unix_ms);

CREATE TABLE IF NOT EXISTS command_suggestion_feedback (
    id TEXT PRIMARY KEY NOT NULL,
    action TEXT NOT NULL CHECK (action IN ('accepted','dismissed')),
    provider TEXT NOT NULL CHECK (provider IN ('history','localPath','localCommand','remotePath','remoteCommand','git','spec','snippet')),
    target TEXT NOT NULL DEFAULT 'local' CHECK (target IN ('local','ssh','telnet','serial','container')),
    replacement_text TEXT NOT NULL,
    input TEXT NOT NULL,
    source_id TEXT,
    session_id TEXT,
    pane_id TEXT,
    profile_id TEXT,
    remote_host_id TEXT,
    cwd TEXT,
    shell TEXT,
    created_at_unix_ms INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
-- 覆盖索引直接支撑按 target + remote_host_id 聚合净反馈分，零回表且零临时 GROUP BY 排序。
CREATE INDEX IF NOT EXISTS idx_command_suggestion_feedback_scoring
    ON command_suggestion_feedback(target, remote_host_id, replacement_text, action);
CREATE INDEX IF NOT EXISTS idx_command_suggestion_feedback_created_at
    ON command_suggestion_feedback(created_at_unix_ms);

CREATE TABLE IF NOT EXISTS snippet_preferences (
    origin TEXT NOT NULL CHECK (origin IN ('user','builtin')),
    snippet_id TEXT NOT NULL,
    favorite INTEGER NOT NULL DEFAULT 0 CHECK (favorite IN (0,1)),
    use_count INTEGER NOT NULL DEFAULT 0 CHECK (use_count >= 0),
    last_action TEXT CHECK (last_action IN ('insert','run','copyRendered')),
    last_used_at_unix_ms INTEGER,
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (origin, snippet_id)
);
CREATE INDEX IF NOT EXISTS idx_snippet_preferences_recent
    ON snippet_preferences(last_used_at_unix_ms DESC);
CREATE INDEX IF NOT EXISTS idx_snippet_preferences_favorite
    ON snippet_preferences(favorite DESC, origin, snippet_id);

CREATE TABLE IF NOT EXISTS snippet_usage_receipts (
    receipt_id TEXT PRIMARY KEY NOT NULL,
    origin TEXT NOT NULL CHECK (origin IN ('user','builtin')),
    snippet_id TEXT NOT NULL,
    action TEXT NOT NULL CHECK (action IN ('insert','run','copyRendered')),
    created_at_unix_ms INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_snippet_usage_receipts_created
    ON snippet_usage_receipts(created_at_unix_ms);
"#;
