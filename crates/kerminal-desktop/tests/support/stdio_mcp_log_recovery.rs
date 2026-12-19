//! 真实 stdio 入口的可选录制目录故障回归。
//!
//! @author kongweiguang

use std::fs;

use serde_json::json;
use tempfile::TempDir;

use super::StdioMcpProcess;

/// 已初始化根上遇到日志路径故障时，仍可完成握手和核心查询。
///
/// @author kongweiguang
#[test]
fn stdio_binary_survives_session_log_path_obstructions() {
    for obstruct_sessions_directory in [false, true] {
        let root = TempDir::new().expect("create isolated log root");
        let mut initial = StdioMcpProcess::spawn(root.path());
        initial.initialize();
        assert!(initial.close_and_wait().success());

        if obstruct_sessions_directory {
            fs::remove_dir_all(root.path().join("logs/sessions"))
                .expect("remove sessions directory before obstruction");
            fs::write(root.path().join("logs/sessions"), b"not a directory")
                .expect("obstruct sessions directory");
        } else {
            fs::remove_dir_all(root.path().join("logs"))
                .expect("remove logs directory before obstruction");
            fs::write(root.path().join("logs"), b"not a directory")
                .expect("obstruct logs directory");
        }

        let mut restarted = StdioMcpProcess::spawn(root.path());
        restarted.initialize();
        let snapshot = restarted.call_tool("kerminal_runtime_snapshot", json!({}));
        assert_eq!(
            snapshot["structuredContent"]["data"]["runtime"]["transport"],
            "stdio"
        );
        let created = restarted.call_tool("terminal_create", json!({ "target": "local" }));
        assert_eq!(created["isError"], false);
        let session_id = created["structuredContent"]["data"]["session"]["id"]
            .as_str()
            .expect("created session id")
            .to_owned();
        let closed = restarted.call_tool("terminal_close", json!({ "sessionId": session_id }));
        assert_eq!(closed["isError"], false);
        assert!(restarted.close_and_wait().success());
    }
}
