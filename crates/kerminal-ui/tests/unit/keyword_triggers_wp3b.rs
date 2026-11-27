//! 关键词触发使用稳定匹配见证去重，而非每次重绘都重新通知。
//!
//! @author kongweiguang

use super::{CellMapping, KeywordTriggerTracker, LogicalLine, compile_rules};
use kerminal_application::preferences::{
    TerminalKeywordHighlightRule, TerminalKeywordHighlightSettings,
    settings::TerminalKeywordTriggerAction,
};

/// 首帧作为基线，真实 VT 输出产生的新命中只通知一次。
///
/// @author kongweiguang
#[test]
fn initial_snapshot_is_baseline_and_new_output_emits_once() {
    use kerminal_domain::{identity::SessionId, sessions::TerminalSize};
    use kerminal_terminal::{TerminalEngine, TerminalLimits, snapshot::RenderSnapshotRequest};
    let mut rule = TerminalKeywordHighlightRule::new("error", "");
    rule.trigger_action = TerminalKeywordTriggerAction::Notify;
    let settings = TerminalKeywordHighlightSettings {
        enabled: true,
        rules: vec![rule],
    };
    let mut engine = TerminalEngine::new(
        SessionId::new(),
        TerminalSize::new(80, 4, 0, 0).expect("合法尺寸"),
        TerminalLimits::default(),
    )
    .expect("合法终端");
    engine.process_output(b"old error");
    let mut tracker = KeywordTriggerTracker::default();
    assert!(
        tracker
            .observe(
                &settings,
                &engine.render_snapshot(RenderSnapshotRequest::default())
            )
            .expect("首帧")
            .is_empty()
    );
    engine.process_output(b"\r\nnew error");
    let snapshot = engine.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(
        tracker.observe(&settings, &snapshot).expect("新输出").len(),
        1
    );
    assert!(
        tracker
            .observe(&settings, &snapshot)
            .expect("重复快照")
            .is_empty()
    );
}

/// 同一位置重复观察只发一次；新行、新内容和不同规则仍能独立触发。
///
/// @author kongweiguang
#[test]
fn trigger_deduplicates_redraws_but_accepts_new_matches() {
    let mut rule = TerminalKeywordHighlightRule::new("error", "");
    rule.trigger_action = TerminalKeywordTriggerAction::TabBadge;
    let settings = TerminalKeywordHighlightSettings {
        enabled: true,
        rules: vec![rule],
    };
    let mut tracker = KeywordTriggerTracker {
        rules: compile_rules(&settings, false).expect("合法规则"),
        initialized: true,
        ..Default::default()
    };
    let line = |number| LogicalLine {
        text: "error".into(),
        mappings: vec![CellMapping {
            bytes: 0..5,
            line: number,
            columns: 0..5,
        }],
    };
    let mut events = Vec::new();
    let mut budget = 100;
    tracker.observe_line(&line(1), 0, &mut events, &mut budget);
    tracker.observe_line(&line(1), 0, &mut events, &mut budget);
    assert_eq!(events.len(), 1);
    tracker.observe_line(&line(2), 0, &mut events, &mut budget);
    assert_eq!(events.len(), 2);
    tracker.observe_line(&line(1), 1, &mut events, &mut budget);
    assert_eq!(events.len(), 2, "滚动后的同一逻辑行不重复触发");
}
