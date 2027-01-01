//! The bounded reading of the theme import file is handled by the caller. Parsing and UI-related decisions are left to the caller to handle.
//!
//! @author kongweiguang

use std::{fs::File, io::Read, path::Path};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    preferences::{MAX_THEME_IMPORT_BYTES, ThemeImportFileLoader},
};

/// Move the disk access related to the selected user path to the Tokio blocking pool, thereby avoiding interference with the UI or asynchronous workers.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalThemeImportFileLoader;

#[async_trait]
impl ThemeImportFileLoader for LocalThemeImportFileLoader {
    /// The actual amount of data read is at most one byte more than the budgeted amount. We cannot rely solely on metadata to detect files that are growing in size due to concurrency issues.
    ///
    /// @author kongweiguang
    async fn load_theme_file(&self, path: &Path, max_bytes: usize) -> AppResult<Vec<u8>> {
        if max_bytes > MAX_THEME_IMPORT_BYTES {
            return Err(AppError::invalid("主题文件读取预算超过允许大小"));
        }
        let limit = max_bytes
            .checked_add(1)
            .and_then(|value| u64::try_from(value).ok())
            .ok_or_else(|| AppError::invalid("主题文件读取预算无效"))?;
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let file = File::open(path)
                .map_err(|error| AppError::infrastructure_with_source("无法读取主题文件", error))?;
            let mut bytes = Vec::new();
            file.take(limit)
                .read_to_end(&mut bytes)
                .map_err(|error| AppError::infrastructure_with_source("无法读取主题文件", error))?;
            if bytes.len() > max_bytes {
                return Err(AppError::invalid("主题文件超过允许大小"));
            }
            Ok(bytes)
        })
        .await
        .map_err(|error| AppError::infrastructure_with_source("主题文件读取任务失败", error))?
    }
}

#[cfg(test)]
#[path = "../../tests/unit/theme_import_fs.rs"]
mod tests;
