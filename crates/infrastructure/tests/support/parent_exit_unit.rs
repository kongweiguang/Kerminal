//! `parent_exit` 时间戳拼接与 PID 复用判定单元测试。
//!
//! @author kongweiguang

use super::{filetime_parts_to_u64, parent_pid_was_reused};

/// 验证 64 位 FILETIME 拼接保持高位与低位精度，避免截断或符号扩展。
///
/// @author kongweiguang
#[test]
fn filetime_parts_combine_without_truncation() {
    assert_eq!(
        filetime_parts_to_u64(0x89ab_cdef, 0x0123_4567),
        0x0123_4567_89ab_cdef
    );
    assert_eq!(filetime_parts_to_u64(0, 0), 0);
    assert_eq!(filetime_parts_to_u64(u32::MAX, u32::MAX), u64::MAX);
}

/// 父进程创建时间必须早于或等于当前进程；晚于当前进程说明 PID 已被新进程复用。
///
/// @author kongweiguang
#[test]
fn parent_pid_reuse_is_detected_when_parent_is_newer() {
    assert!(!parent_pid_was_reused(100, 200));
    assert!(!parent_pid_was_reused(200, 200));
    assert!(parent_pid_was_reused(201, 200));
}
