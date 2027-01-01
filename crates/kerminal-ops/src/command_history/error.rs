//! Initialization and backup errors for the SQLite command history.
//!
//! @author kongweiguang

use std::{error::Error, fmt, io};

/// Initialization errors expose the schema version but never command bodies, paths or SQL parameters.
#[derive(Debug)]
pub enum CommandHistoryInitError {
    Io(io::Error),
    Sqlite(rusqlite::Error),
    UnsupportedSchemaVersion(u32),
    InvalidSchemaVersion,
    InvalidSchemaStructure,
    InvalidBackupPath,
    StorageLockUnavailable,
}

impl fmt::Display for CommandHistoryInitError {
    /// Provide a stable summary for the startup recovery UI; the underlying database cause is kept in the source chain.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(_) => formatter.write_str("command history storage I/O failed"),
            Self::Sqlite(_) => formatter.write_str("command history database failed"),
            Self::UnsupportedSchemaVersion(version) => {
                write!(
                    formatter,
                    "unsupported command history schema version {version}"
                )
            }
            Self::InvalidSchemaVersion => {
                formatter.write_str("command history schema version is invalid")
            }
            Self::InvalidSchemaStructure => {
                formatter.write_str("command history schema structure is invalid")
            }
            Self::InvalidBackupPath => {
                formatter.write_str("command history backup path is invalid")
            }
            Self::StorageLockUnavailable => {
                formatter.write_str("command history storage lock is unavailable")
            }
        }
    }
}

impl Error for CommandHistoryInitError {
    /// Keep the SQLite/IO source for local diagnostics; the public summary contains no database row content.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Sqlite(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for CommandHistoryInitError {
    /// Unify file system failures into an initialization error that never exposes actual command data.
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for CommandHistoryInitError {
    /// Normalize rusqlite initialization errors, so callers can trace the failure type through the source chain.
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}
