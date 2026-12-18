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

/// 完整六步状态机：普通屏基线、新命中通知、备用屏隔离、退出重建基线并恢复通知。
///
/// @author kongweiguang
#[test]
fn alternate_screen_isolates_triggers_and_rebuilds_primary_baseline() {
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
        TerminalSize::new(80, 6, 0, 0).expect("合法尺寸"),
        TerminalLimits::default(),
    )
    .expect("合法终端");
    let snapshot =
        |engine: &mut TerminalEngine| engine.render_snapshot(RenderSnapshotRequest::default());
    let mut tracker = KeywordTriggerTracker::default();

    // 1. 首次普通屏只建立基线。
    engine.process_output(b"old error");
    assert!(
        tracker
            .observe(&settings, &snapshot(&mut engine))
            .expect("首帧基线")
            .is_empty()
    );
    // 2. 同 screen_epoch 普通屏新增命中通知一次。
    engine.process_output(b"\r\nnew error");
    assert_eq!(
        tracker
            .observe(&settings, &snapshot(&mut engine))
            .expect("普通屏新命中")
            .len(),
        1
    );
    assert!(
        tracker
            .observe(&settings, &snapshot(&mut engine))
            .expect("重复快照")
            .is_empty()
    );
    // 3. 进入备用屏不扫描也不通知，并失效原基线。
    engine.process_output(b"\x1b[?1049h\r\nalt error");
    let alternate = snapshot(&mut engine);
    assert!(alternate.modes.alternate_screen);
    assert!(
        tracker
            .observe(&settings, &alternate)
            .expect("备用屏首帧")
            .is_empty()
    );
    // 4. 备用屏持续输出仍不扫描、不通知。
    engine.process_output(b"\r\nalt again error");
    assert!(
        tracker
            .observe(&settings, &snapshot(&mut engine))
            .expect("备用屏持续输出")
            .is_empty()
    );
    // 5. 退出后首个普通屏快照重建基线，不补发普通屏历史通知。
    engine.process_output(b"\x1b[?1049l");
    let exited = snapshot(&mut engine);
    assert!(!exited.modes.alternate_screen);
    assert!(
        tracker
            .observe(&settings, &exited)
            .expect("退出重建基线")
            .is_empty()
    );
    // 6. 后续普通屏新增命中恢复通知。
    engine.process_output(b"\r\nprimary error");
    assert_eq!(
        tracker
            .observe(&settings, &snapshot(&mut engine))
            .expect("恢复通知")
            .len(),
        1
    );
}

/// 异步采样跳过中间备用屏帧、只观察到 screen_epoch 变化时也必须重建基线。
///
/// @author kongweiguang
#[test]
fn skipped_alternate_frame_rebuilds_baseline_from_screen_epoch_only() {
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
        TerminalSize::new(80, 8, 0, 0).expect("合法尺寸"),
        TerminalLimits::default(),
    )
    .expect("合法终端");
    let mut tracker = KeywordTriggerTracker::default();
    let initial = engine.render_snapshot(RenderSnapshotRequest::default());
    engine.process_output(b"old error");
    assert!(
        tracker
            .observe(
                &settings,
                &engine.render_snapshot(RenderSnapshotRequest::default())
            )
            .expect("首帧基线")
            .is_empty()
    );

    // 跳过备用屏帧：仅 screen_epoch 变化，grid_epoch 与 revision 未变（模拟同代重放）。
    engine.process_output(b"\r\nnew error");
    let mut skipped = engine.render_snapshot(RenderSnapshotRequest::default());
    skipped.revision = initial.revision + 1;
    skipped.modes.screen_epoch = initial.modes.screen_epoch.wrapping_add(1);
    skipped.grid_epoch = initial.grid_epoch;
    assert!(
        tracker
            .observe(&settings, &skipped)
            .expect("跳过备用屏重建基线")
            .is_empty(),
        "screen_epoch 变化后历史普通屏命中不能补发"
    );

    engine.process_output(b"\r\nfresh error");
    let mut next = engine.render_snapshot(RenderSnapshotRequest::default());
    next.modes.screen_epoch = skipped.modes.screen_epoch;
    next.grid_epoch = skipped.grid_epoch;
    let events = tracker.observe(&settings, &next).expect("新命中恢复通知");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].action, TerminalKeywordTriggerAction::Notify);
}

/// 迟到的旧 revision 快照不得覆盖新基线，也不得在后续重放时发出幽灵通知。
///
/// @author kongweiguang
#[test]
fn older_revision_snapshot_cannot_replace_newer_baseline() {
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
        TerminalSize::new(80, 6, 0, 0).expect("合法尺寸"),
        TerminalLimits::default(),
    )
    .expect("合法终端");
    let mut tracker = KeywordTriggerTracker::default();
    engine.process_output(b"old error");
    let older = engine.render_snapshot(RenderSnapshotRequest::default());
    assert!(tracker.observe(&settings, &older).expect("基线").is_empty());

    engine.process_output(b"\r\nnew error");
    let newer = engine.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(tracker.observe(&settings, &newer).expect("新命中").len(), 1);

    // 旧 revision 快照迟到：既不通知，也不得清空已建立的去重窗口。
    assert!(
        tracker
            .observe(&settings, &older)
            .expect("迟到旧快照")
            .is_empty()
    );
    assert!(
        tracker
            .observe(&settings, &newer)
            .expect("当前快照重放")
            .is_empty()
    );
    engine.process_output(b"\r\nnext error");
    assert_eq!(
        tracker
            .observe(
                &settings,
                &engine.render_snapshot(RenderSnapshotRequest::default())
            )
            .expect("后续新命中")
            .len(),
        1
    );
}
