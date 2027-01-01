//! Key words are processed using stable matching and witness techniques to reduce duplication. Instead of notifying again after each redrawing, this approach ensures efficient handling of data.
//!
//! @author kongweiguang

use super::{CellMapping, KeywordTriggerTracker, LogicalLine, compile_rules};
use kerminal_core::preferences::{
    TerminalKeywordHighlightRule, TerminalKeywordHighlightSettings,
    settings::TerminalKeywordTriggerAction,
};

/// The first frame serves as a baseline. Any new hits that occur during the actual VT output are notified only once.
///
/// @author kongweiguang
#[test]
fn initial_snapshot_is_baseline_and_new_output_emits_once() {
    use kerminal_core::model::{identity::SessionId, sessions::TerminalSize};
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

/// Observations at the same location can only be performed once. New lines, new content, and different rules can still trigger observations independently.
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

/// Complete six-step state machine: baseline for normal screens, notification for new hits, isolation of alternative screens, exit to rebuild the baseline, and notification upon recovery.
///
/// @author kongweiguang
#[test]
fn alternate_screen_isolates_triggers_and_rebuilds_primary_baseline() {
    use kerminal_core::model::{identity::SessionId, sessions::TerminalSize};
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

    // 1. The initial regular screen only establishes a baseline.
    engine.process_output(b"old error");
    assert!(
        tracker
            .observe(&settings, &snapshot(&mut engine))
            .expect("首帧基线")
            .is_empty()
    );
    // 2. Additional hit notifications will be displayed on the regular screen, along with those related to screen_epoch.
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
    // 3. When entering the standby screen, no scanning or notifications are performed, and the original baseline becomes invalid.
    engine.process_output(b"\x1b[?1049h\r\nalt error");
    let alternate = snapshot(&mut engine);
    assert!(alternate.modes.alternate_screen);
    assert!(
        tracker
            .observe(&settings, &alternate)
            .expect("备用屏首帧")
            .is_empty()
    );
    // 4. The standby screen continues to display messages indicating that no scans have been performed, and no notifications have been sent.
    engine.process_output(b"\r\nalt again error");
    assert!(
        tracker
            .observe(&settings, &snapshot(&mut engine))
            .expect("备用屏持续输出")
            .is_empty()
    );
    // 5. After exiting, the first snapshot of the normal screen will be used to reconstruct the baseline. No historical notifications for the normal screen will be sent again.
    engine.process_output(b"\x1b[?1049l");
    let exited = snapshot(&mut engine);
    assert!(!exited.modes.alternate_screen);
    assert!(
        tracker
            .observe(&settings, &exited)
            .expect("退出重建基线")
            .is_empty()
    );
    // 6. In the subsequent version of the regular screen, there will be additional notifications for successful recoveries.
    engine.process_output(b"\r\nprimary error");
    assert_eq!(
        tracker
            .observe(&settings, &snapshot(&mut engine))
            .expect("恢复通知")
            .len(),
        1
    );
}

/// In asynchronous sampling, intermediate frames are skipped. However, even when only changes in screen_epoch are observed, the baseline still needs to be re-established.
///
/// @author kongweiguang
#[test]
fn skipped_alternate_frame_rebuilds_baseline_from_screen_epoch_only() {
    use kerminal_core::model::{identity::SessionId, sessions::TerminalSize};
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

    // Skip the backup screen frames: Only the screen_epoch changes, while the grid_epoch and revision remain unchanged (simulating playback of the same generation of data).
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

/// A snapshot of an outdated revision that has been delayed cannot overwrite the new baseline, nor should it trigger a ghost notification during subsequent playback.
///
/// @author kongweiguang
#[test]
fn older_revision_snapshot_cannot_replace_newer_baseline() {
    use kerminal_core::model::{identity::SessionId, sessions::TerminalSize};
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

    // Snapshot from the old revision is delayed: No notification is given, and the established deduplication window cannot be cleared.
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
