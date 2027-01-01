//! Contract tests for local shell candidate applications.
//!
//! @author kongweiguang

use std::{ffi::OsString, path::PathBuf};

use super::*;

/// Candidates may only carry a stable identity and absolute program path, preventing the UI from accidentally accepting commands whose relative working directory can change.
/// @author kongweiguang
#[test]
fn local_shell_candidate_requires_stable_id_and_absolute_program() {
    let candidate = LocalShellCandidate::new(
        "pwsh",
        "PowerShell 7",
        std::env::current_exe()
            .expect("测试可执行文件路径")
            .into_os_string(),
        vec![OsString::from("-NoLogo")],
    )
    .expect("有效候选应被接受");

    assert_eq!(candidate.id(), "pwsh");
    assert_eq!(candidate.display_name(), "PowerShell 7");
    assert!(PathBuf::from(candidate.program()).is_absolute());

    assert!(
        LocalShellCandidate::new(
            "invalid id",
            "Shell",
            std::env::current_exe()
                .expect("测试可执行文件路径")
                .into_os_string(),
            Vec::new(),
        )
        .is_err()
    );
    assert!(
        LocalShellCandidate::new(
            "relative",
            "Shell",
            PathBuf::from("shell").into_os_string(),
            Vec::new(),
        )
        .is_err()
    );
}
