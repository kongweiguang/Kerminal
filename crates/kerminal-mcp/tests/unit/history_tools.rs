//! Input compatibility and safe summary tests for `history_search`.
//!
//! @author kongweiguang

use kerminal_core::model::commands::{
    CommandHistoryEntry, CommandHistorySource, CommandHistoryTarget,
};

use crate::history_tools::{HistorySearchArgs, build_history_request, summarize_history};

/// Fill only the required fields of the history value object; the test focuses on query mapping
/// rather than SQLite adapter details.
fn history_entry(command: String, target: CommandHistoryTarget) -> CommandHistoryEntry {
    CommandHistoryEntry {
        id: String::new(),
        command,
        source: CommandHistorySource::User,
        target,
        session_id: None,
        pane_id: None,
        tab_id: None,
        profile_id: None,
        remote_host_id: None,
        cwd: None,
        shell: None,
        created_at: String::new(),
    }
}

/// MCP arguments preserve case for the frozen enums and value fields and do not expose the
/// non-history Workflow source to external hosts.
#[test]
fn maps_frozen_history_filters_and_rejects_unpublished_sources() {
    let request = build_history_request(HistorySearchArgs {
        query: Some(" git ".to_owned()),
        target: Some("ssh".to_owned()),
        source: Some("snippet".to_owned()),
        pane_id: None,
        remote_host_id: None,
        session_id: None,
        limit: Some(900),
    })
    .expect("frozen filter values should parse");
    assert_eq!(request.query.as_deref(), Some(" git "));
    assert_eq!(request.target, Some(CommandHistoryTarget::Ssh));
    assert_eq!(request.source, Some(CommandHistorySource::Snippet));
    assert_eq!(request.limit, Some(900));

    let unsupported = build_history_request(HistorySearchArgs {
        query: None,
        target: None,
        source: Some("workflow".to_owned()),
        pane_id: None,
        remote_host_id: None,
        session_id: None,
        limit: None,
    });
    assert!(unsupported.is_err());
}

/// The empty-result hint and latest-five sample keep the existing MCP text contract and do not
/// output the entire history collection.
#[test]
fn summarizes_empty_history_and_only_five_recent_entries() {
    assert_eq!(summarize_history(&[]), "没有匹配的命令历史。");
    let entries = (0..6)
        .map(|index| history_entry(format!("命令 {index}"), CommandHistoryTarget::Local))
        .collect::<Vec<_>>();
    let summary = summarize_history(&entries);
    assert!(summary.starts_with("找到 6 条命令历史。最近记录："));
    assert!(summary.contains("本地: 命令 4"));
    assert!(!summary.contains("命令 5"));
}

/// Summary character truncation does not split multi-byte UTF-8 characters.
#[test]
fn truncates_unicode_summary_on_character_boundaries() {
    let entry = history_entry("界".repeat(200), CommandHistoryTarget::Ssh);
    let summary = summarize_history(&[entry]);
    assert!(summary.contains(&format!("SSH: {}...", "界".repeat(160))));
}
