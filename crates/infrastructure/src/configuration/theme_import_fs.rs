//! 主题导入文件的有界读取；解析和 UI 决策留给调用方。
//!
//! @author kongweiguang

use std::{fs::File, io::Read, path::Path};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    preferences::{MAX_THEME_IMPORT_BYTES, ThemeImportFileLoader},
};

/// 把用户选定路径的磁盘访问放到 Tokio blocking pool，避免占用 UI 或异步 worker。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalThemeImportFileLoader;

#[async_trait]
impl ThemeImportFileLoader for LocalThemeImportFileLoader {
    /// 实际读取至多预算加一字节，不能只依赖 metadata 检查并发增长的文件。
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
