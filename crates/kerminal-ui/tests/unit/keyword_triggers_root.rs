//! 关键词触发器异步时序、备用屏隔离、后台标签与重连迟到结果回归。
//!
//! @author kongweiguang

use super::{
    KeywordResultContext, KeywordScreenWatermark, KeywordSession, KeywordSnapshotDisposition,
    snapshot_binding_is_stale,
};
use kerminal_application::{
    preferences::{
        TerminalKeywordHighlightRule, TerminalKeywordHighlightSettings,
        settings::TerminalKeywordTriggerAction,
    },
    sessions::UiSessionBinding,
};
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::{SessionOwner, TerminalSize},
};
use kerminal_terminal::{
    TerminalEngine, TerminalLimits,
    snapshot::{RenderSnapshot, RenderSnapshotRequest},
};

/// 构造同一 owner 的 binding，测试只改变重连代次。
fn binding(generation: u64) -> UiSessionBinding {
    UiSessionBinding {
        session_id: SessionId::parse("keyword-root-session").expect("fixture session"),
        owner: SessionOwner::Ui {
            tab_id: TabId::parse("keyword-root-tab").expect("fixture tab"),
            pane_id: PaneId::parse("keyword-root-pane").expect("fixture pane"),
        },
        session_generation: generation,
    }
}

/// 构造带通知动作的最小关键词规则。
fn settings() -> TerminalKeywordHighlightSettings {
    let mut rule = TerminalKeywordHighlightRule::new("error", "");
    rule.trigger_action = TerminalKeywordTriggerAction::Notify;
    TerminalKeywordHighlightSettings {
        enabled: true,
        rules: vec![rule],
    }
}

/// 创建可生成真实普通屏/备用屏快照的终端引擎。
fn engine() -> TerminalEngine {
    TerminalEngine::new(
        SessionId::parse("keyword-root-session").expect("fixture session"),
        TerminalSize::new(80, 6, 0, 0).expect("positive terminal size"),
        TerminalLimits::default(),
    )
    .expect("bounded terminal engine")
}

/// 读取当前真实引擎快照，按异步时序测试冻结后延迟到达的结果。
fn snapshot(engine: &mut TerminalEngine) -> RenderSnapshot {
    engine.render_snapshot(RenderSnapshotRequest::default())
}

/// 组装一次异步回调冻结时的权威上下文；测试通过不同输入覆盖各项守卫。
fn context(
    observed_newer_output: bool,
    installed: Option<&UiSessionBinding>,
    latest: Option<&RenderSnapshot>,
) -> KeywordResultContext {
    KeywordResultContext {
        settings_changed: false,
        session_current: true,
        observed_newer_output,
        installed_binding: installed.cloned(),
        latest_observed: latest.map(KeywordScreenWatermark::from_snapshot),
    }
}

/// 新代基线已接受时，旧代迟到快照必须被判为过期；从旧代进入新代仍可建立基线。
///
/// @author kongweiguang
#[test]
fn stale_binding_is_rejected_but_new_generation_is_accepted() {
    let older = binding(1);
    let newer = binding(2);
    assert!(snapshot_binding_is_stale(Some(&newer), &older));
    assert!(!snapshot_binding_is_stale(Some(&older), &newer));
    assert!(!snapshot_binding_is_stale(Some(&newer), &newer));
    assert!(!snapshot_binding_is_stale(None, &older));
}

/// 异步时序：普通屏延迟快照到达前已切备用屏并标记 dirty，旧结果必须重取且不得通知。
///
/// 覆盖普通屏基线 → 新命中请求在途 → 备用屏输出标记 dirty → 旧普通屏快照到达 →
/// 重取备用屏快照 → 退出重建基线 → 后续普通屏新命中恢复通知。
///
/// @author kongweiguang
#[test]
fn late_ordinary_snapshot_after_alternate_screen_dirty_is_retried_without_notification() {
    let settings = settings();
    let mut engine = engine();
    let mut session = KeywordSession::default();
    let binding = binding(1);

    engine.process_output(b"old error");
    let baseline = snapshot(&mut engine);
    let baseline_context = context(false, Some(&binding), Some(&baseline));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &baseline_context, &binding, &baseline)
        .expect("baseline observation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Accept);
    assert!(events.is_empty());

    // T1 普通屏输出启动异步读取；T2 快照生成完毕但尚未回到 UI。
    assert!(session.begin_request(1));
    engine.process_output(b"\r\nnew error");
    let delayed_ordinary = snapshot(&mut engine);
    assert!(!delayed_ordinary.modes.alternate_screen);

    // T3 终端切进备用屏，输出 watcher 在请求在途时标记 dirty。
    engine.process_output(b"\x1b[?1049h\r\nalt error");
    let alternate_snapshot = snapshot(&mut engine);
    assert!(alternate_snapshot.modes.alternate_screen);
    session.observe_new_output();

    // T4 旧普通屏快照到达：即使 binding/session_generation 未变也必须重取且不通知。
    let observed_newer_output = session
        .complete_request(1)
        .expect("request ticket is still current");
    assert!(observed_newer_output);
    let stale_context = context(true, Some(&binding), Some(&alternate_snapshot));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &stale_context, &binding, &delayed_ordinary)
        .expect("stale result evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Retry);
    assert!(events.is_empty());

    // 新票据读取到备用屏快照：接受但只使基线失效，不产生事件。
    assert!(session.begin_request(2));
    let observed_newer_output = session.complete_request(2).expect("fresh ticket");
    assert!(!observed_newer_output);
    let alt_context = context(false, Some(&binding), Some(&alternate_snapshot));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &alt_context, &binding, &alternate_snapshot)
        .expect("alternate snapshot evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Accept);
    assert!(events.is_empty());

    // 退出备用屏后的首个普通屏快照只重建基线，不补发历史新命中。
    engine.process_output(b"\x1b[?1049l");
    let exited = snapshot(&mut engine);
    assert!(!exited.modes.alternate_screen);
    assert!(session.begin_request(3));
    assert!(!session.complete_request(3).expect("exit ticket"));
    let exit_context = context(false, Some(&binding), Some(&exited));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &exit_context, &binding, &exited)
        .expect("exit baseline evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Accept);
    assert!(events.is_empty());

    // 后续普通屏新增命中恢复正常通知。
    engine.process_output(b"\r\nprimary error");
    let fresh = snapshot(&mut engine);
    assert!(session.begin_request(4));
    assert!(!session.complete_request(4).expect("fresh primary ticket"));
    let fresh_context = context(false, Some(&binding), Some(&fresh));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &fresh_context, &binding, &fresh)
        .expect("fresh primary evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Accept);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].action, TerminalKeywordTriggerAction::Notify);
}

/// 即使输出 dirty 标记未及时到达，已观察到的权威备用屏水位也必须拒绝旧普通屏快照。
///
/// @author kongweiguang
#[test]
fn authoritative_alternate_watermark_rejects_older_ordinary_snapshot() {
    let settings = settings();
    let mut engine = engine();
    let mut session = KeywordSession::default();
    let binding = binding(1);

    engine.process_output(b"old error");
    let baseline = snapshot(&mut engine);
    let baseline_context = context(false, Some(&binding), Some(&baseline));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &baseline_context, &binding, &baseline)
        .expect("baseline observation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Accept);
    assert!(events.is_empty());

    assert!(session.begin_request(1));
    engine.process_output(b"\r\nnew error");
    let delayed_ordinary = snapshot(&mut engine);
    engine.process_output(b"\x1b[?1049h\r\nalt error");
    let alternate_snapshot = snapshot(&mut engine);
    assert_eq!(
        session.complete_request(1),
        Some(false),
        "模拟 watcher dirty 尚未回落，仅权威水位已前进"
    );

    let watermark_context = context(false, Some(&binding), Some(&alternate_snapshot));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &watermark_context, &binding, &delayed_ordinary)
        .expect("watermark evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Retry);
    assert!(events.is_empty());
}

/// 后台标签没有已安装视图绑定时，请求期间 dirty 仍阻止旧普通屏快照发出后台通知。
///
/// @author kongweiguang
#[test]
fn background_tab_dirty_flag_rejects_stale_snapshot_without_installed_binding() {
    let settings = settings();
    let mut engine = engine();
    let mut session = KeywordSession::default();
    let binding = binding(1);

    engine.process_output(b"old error");
    let baseline = snapshot(&mut engine);
    let baseline_context = context(false, None, None);
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &baseline_context, &binding, &baseline)
        .expect("background baseline");
    assert_eq!(disposition, KeywordSnapshotDisposition::Accept);
    assert!(events.is_empty());

    assert!(session.begin_request(1));
    engine.process_output(b"\r\nnew error");
    let delayed_ordinary = snapshot(&mut engine);
    engine.process_output(b"\x1b[?1049h\r\nalt error");
    let alternate_snapshot = snapshot(&mut engine);
    session.observe_new_output();
    assert_eq!(session.complete_request(1), Some(true));

    // 后台标签没有可见视图快照或已安装 binding，只能依赖请求期间观察到的输出水位。
    let stale_context = context(true, None, None);
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &stale_context, &binding, &delayed_ordinary)
        .expect("background stale evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Retry);
    assert!(events.is_empty());

    assert!(session.begin_request(2));
    assert_eq!(session.complete_request(2), Some(false));
    let alt_context = context(false, None, None);
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &alt_context, &binding, &alternate_snapshot)
        .expect("background alternate evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Accept);
    assert!(events.is_empty());
}

/// 关闭、重连或旧票据到达时必须丢弃结果；新代视图已安装时则立即重取新快照。
///
/// @author kongweiguang
#[test]
fn closed_reconnected_and_old_ticket_results_cannot_notify() {
    let settings = settings();
    let mut engine = engine();
    let mut session = KeywordSession::default();
    let current = binding(2);

    engine.process_output(b"old error");
    let baseline = snapshot(&mut engine);
    let baseline_context = context(false, Some(&current), Some(&baseline));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &baseline_context, &current, &baseline)
        .expect("current binding baseline");
    assert_eq!(disposition, KeywordSnapshotDisposition::Accept);
    assert!(events.is_empty());

    // 已关闭/重连中的会话必须丢弃迟到结果。
    engine.process_output(b"\r\nnew error");
    let new_error = snapshot(&mut engine);
    let mut closed_context = context(false, Some(&current), Some(&new_error));
    closed_context.session_current = false;
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &closed_context, &current, &new_error)
        .expect("closed session evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Drop);
    assert!(events.is_empty());

    // 旧票据在状态失效并重建后不能命中新会话票据。
    assert!(session.begin_request(5));
    let mut recreated = KeywordSession::default();
    assert!(recreated.begin_request(6));
    assert_eq!(recreated.complete_request(5), None);
    assert_eq!(recreated.complete_request(6), Some(false));

    // 后台旧 binding 迟到结果在无安装绑定时直接丢弃，不覆盖新基线。
    let older = binding(1);
    let no_install_context = context(false, None, Some(&new_error));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &no_install_context, &older, &new_error)
        .expect("old binding evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Drop);
    assert!(events.is_empty());

    // 已安装视图绑定代次更新后，旧代结果要求立即重取而非丢到下一次输出。
    let installed_newer = binding(3);
    let installed_context = context(false, Some(&installed_newer), None);
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &installed_context, &current, &new_error)
        .expect("newer installed binding evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Retry);
    assert!(events.is_empty());
}
