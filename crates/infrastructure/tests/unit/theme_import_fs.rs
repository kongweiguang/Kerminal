//! 主题文件读取端口的预算、错误和不改写文件回归。
//!
//! @author kongweiguang

use super::LocalThemeImportFileLoader;
use kerminal_application::{
    PublicErrorCode,
    preferences::{MAX_THEME_IMPORT_BYTES, ThemeImportFileLoader},
};

/// 精确字节边界应保留原始内容，超限和不存在路径必须明确失败。
///
/// @author kongweiguang
#[tokio::test]
async fn theme_import_reads_exact_budget_and_rejects_oversize() {
    let root = tempfile::tempdir().expect("isolated directory");
    let path = root.path().join("theme.toml");
    let source = "中文\n".as_bytes();
    std::fs::write(&path, source).expect("write fixture");
    let loader = LocalThemeImportFileLoader;
    assert_eq!(
        loader
            .load_theme_file(&path, source.len())
            .await
            .expect("exact budget"),
        source
    );
    assert_eq!(
        loader
            .load_theme_file(&path, source.len() - 1)
            .await
            .expect_err("oversize")
            .public_code(),
        PublicErrorCode::Invalid
    );
    assert_eq!(std::fs::read(&path).expect("unchanged file"), source);
    assert!(
        loader
            .load_theme_file(&root.path().join("missing"), 32)
            .await
            .is_err()
    );
    assert_eq!(
        loader
            .load_theme_file(&path, MAX_THEME_IMPORT_BYTES + 1)
            .await
            .expect_err("hard limit")
            .public_code(),
        PublicErrorCode::Invalid
    );
    assert_eq!(
        loader
            .load_theme_file(&path, usize::MAX)
            .await
            .expect_err("overflow budget")
            .public_code(),
        PublicErrorCode::Invalid
    );
}
