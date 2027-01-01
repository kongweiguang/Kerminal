//! Private regression tests for the file-removal outcome stages.
//!
//! @author kongweiguang

use std::io;

use super::{AtomicCommitError, remove_file_with_parent_sync_using};

/// A missing path before removal must stay explicitly uncommitted and never enter the parent-directory sync stage.
#[test]
fn missing_delete_target_is_not_committed() {
    let root = tempfile::tempdir().expect("创建隔离目录");
    let target = root.path().join("missing.toml");
    let sync_called = std::cell::Cell::new(false);

    let error = remove_file_with_parent_sync_using(&target, |_| {
        sync_called.set(true);
        Ok(())
    })
    .expect_err("缺失目标不能伪报删除成功");

    assert!(matches!(error, AtomicCommitError::NotCommitted(_)));
    assert!(!sync_called.get(), "未 unlink 时不应执行目录同步");
}

/// When unlink already happened but directory sync fails, the outcome must be marked unknown; callers cannot treat it as a safely retryable failure.
///
/// Uses a generic I/O error to inject the sync failure, without introducing error types that would affect outcome classification.
#[test]
fn parent_sync_failure_after_unlink_is_commit_unknown() {
    let root = tempfile::tempdir().expect("创建隔离目录");
    let target = root.path().join("host.toml");
    std::fs::write(&target, "schema_version = 2\n").expect("写入合成配置");

    let error = remove_file_with_parent_sync_using(&target, |_| {
        Err(io::Error::other("synthetic sync failure"))
    })
    .expect_err("unlink 后同步失败必须保留未知结果分类");

    assert!(matches!(error, AtomicCommitError::CommitUnknown(_)));
    assert!(!target.exists(), "测试应确认 unlink 已发生");
}
