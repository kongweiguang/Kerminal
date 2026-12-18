//! 关键词触发器异步时序、备用屏隔离、后台标签与重连迟到结果回归。
//!
//! @author kongweiguang

use super::{
    KeywordResultContext, KeywordScreenIdentity, KeywordScreenWatermark, KeywordSession,
    KeywordSnapshotDisposition, keyword_notification_screen_is_current, snapshot_binding_is_stale,
};
use kerminal_application::{
    preferences::{
        TerminalKeywordHighlightRule, TerminalKeywordHighlightSettings,
        settings::TerminalKeywordTriggerAction,
    },
    sessions::{TerminalCommandAvailability, TerminalCommandContext, UiSessionBinding},
};
use kerminal_domain::{
    connections::RemoteShellDialect,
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

/// 用真实快照模式构造运行时上下文；通知最终复核读取的 screen_epoch 与引擎输出同源。
fn command_context(
    binding: &UiSessionBinding,
    snapshot: &RenderSnapshot,
) -> TerminalCommandContext {
    TerminalCommandContext {
        session_id: binding.session_id.clone(),
        owner: binding.owner.clone(),
        session_generation: binding.session_generation,
        prompt_epoch: 0,
        input_generation: 0,
        shell_dialect: RemoteShellDialect::Posix,
        prompt_ready: true,
        prompt_line_empty: true,
        alternate_screen: snapshot.modes.alternate_screen,
        screen_epoch: snapshot.modes.screen_epoch,
        availability: TerminalCommandAvailability::Available,
    }
}

/// 快照的可见行文本是否仍包含指定标记，用于确认历史命中确已滚出视口。
fn snapshot_contains(snapshot: &RenderSnapshot, marker: &str) -> bool {
    snapshot
        .rows
        .iter()
        .any(|row| row.runs.iter().any(|run| run.text.contains(marker)))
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

/// 持续输出压力下，同一普通屏的 dirty 与 revision 前进必须继续消费快照并只触发一次命中。
///
/// 覆盖 ERROR 被早期在途快照捕获后继续输出滚出视口、通知与角标各触发一次、
/// 在途请求始终单飞，以及停止输出后下一票据收敛不再重试。
///
/// @author kongweiguang
#[test]
fn sustained_output_same_screen_snapshot_consumes_dirty_and_converges() {
    let mut notify_rule = TerminalKeywordHighlightRule::new("ERROR", "");
    notify_rule.trigger_action = TerminalKeywordTriggerAction::Notify;
    let mut badge_rule = TerminalKeywordHighlightRule::new("ERROR", "");
    badge_rule.trigger_action = TerminalKeywordTriggerAction::TabBadge;
    let settings = TerminalKeywordHighlightSettings {
        enabled: true,
        rules: vec![notify_rule, badge_rule],
    };
    let mut engine = engine();
    let mut session = KeywordSession::default();
    let binding = binding(1);

    engine.process_output(b"old log");
    let baseline = snapshot(&mut engine);
    let baseline_context = context(false, Some(&binding), Some(&baseline));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &baseline_context, &binding, &baseline)
        .expect("baseline observation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Accept);
    assert!(events.is_empty());

    let mut ticket = 0_u64;
    let mut inflight: Option<(u64, RenderSnapshot)> = None;
    let mut requests_started = 0_usize;
    let mut scheduled_followups = 0_usize;
    let mut notify_count = 0_usize;
    let mut badge_count = 0_usize;
    for iteration in 0..80_u32 {
        if inflight.is_none() {
            ticket += 1;
            assert!(session.begin_request(ticket));
            requests_started += 1;
            inflight = Some((ticket, snapshot(&mut engine)));
            // 在途期间新请求不并发开票，只合并 dirty 等待本次消费完成。
            assert!(!session.begin_request(ticket + 1_000));
            assert_eq!(session.request, Some(ticket));
        }
        if iteration == 20 {
            engine.process_output(b"\r\nERROR storm hit");
        } else {
            engine.process_output(format!("\r\nlog line {iteration}").as_bytes());
        }
        if inflight.is_some() {
            session.observe_new_output();
        }
        if iteration % 8 == 7 {
            let (ticket, delayed) = inflight.take().expect("in-flight snapshot");
            let observed = session.complete_request(ticket).expect("current ticket");
            assert!(observed, "请求在途期间的持续输出必须保留 dirty");
            scheduled_followups += usize::from(observed);
            let latest = snapshot(&mut engine);
            assert!(latest.revision > delayed.revision);
            assert!(
                !KeywordScreenWatermark::from_snapshot(&latest)
                    .supersedes_watermark(&KeywordScreenWatermark::from_snapshot(&delayed)),
                "同一普通屏仅 revision 前进不得作废旧快照"
            );
            if iteration == 31 {
                assert!(snapshot_contains(&delayed, "ERROR"));
                assert!(!snapshot_contains(&latest, "ERROR"));
            }
            let delayed_context = context(true, Some(&binding), Some(&latest));
            let (disposition, events) = session
                .evaluate_snapshot(&settings, &delayed_context, &binding, &delayed)
                .expect("same-screen delayed snapshot");
            assert_eq!(disposition, KeywordSnapshotDisposition::Accept);
            for event in events {
                match event.action {
                    TerminalKeywordTriggerAction::Notify => notify_count += 1,
                    TerminalKeywordTriggerAction::TabBadge => badge_count += 1,
                    TerminalKeywordTriggerAction::None => {}
                }
            }
        }
    }
    assert_eq!(notify_count, 1, "持久输出中 ERROR 只通知一次");
    assert_eq!(badge_count, 1, "持久输出中 ERROR 角标只触发一次");
    assert_eq!(requests_started, 10);
    assert_eq!(scheduled_followups, 10);

    // 停止输出后的合并刷新不再观察 dirty，消费当前基线后收敛且不继续调度。
    ticket += 1;
    assert!(session.begin_request(ticket));
    assert_eq!(session.complete_request(ticket), Some(false));
    let converged = snapshot(&mut engine);
    let converged_context = context(false, Some(&binding), Some(&converged));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &converged_context, &binding, &converged)
        .expect("converged snapshot");
    assert_eq!(disposition, KeywordSnapshotDisposition::Accept);
    assert!(events.is_empty());
    assert_eq!(session.request, None);
}

/// 持续输出期间切入备用屏时，旧普通屏在途命中必须被拒绝且不得触发通知或角标。
///
/// @author kongweiguang
#[test]
fn sustained_output_alternate_screen_switch_rejects_old_ordinary_hit() {
    let settings = settings();
    let mut engine = engine();
    let mut session = KeywordSession::default();
    let binding = binding(1);

    engine.process_output(b"old error");
    let baseline = snapshot(&mut engine);
    let baseline_context = context(false, Some(&binding), Some(&baseline));
    assert_eq!(
        session
            .evaluate_snapshot(&settings, &baseline_context, &binding, &baseline)
            .expect("baseline")
            .0,
        KeywordSnapshotDisposition::Accept
    );

    assert!(session.begin_request(1));
    engine.process_output(b"\r\nprimary ERROR");
    let delayed_ordinary = snapshot(&mut engine);
    assert!(snapshot_contains(&delayed_ordinary, "ERROR"));

    // 请求在途期间连续进入备用屏并输出，最新可见水位已切到备用屏代次。
    engine.process_output(b"\x1b[?1049h\r\nalt log");
    for index in 0..12 {
        engine.process_output(format!("\r\nalt line {index}").as_bytes());
        session.observe_new_output();
    }
    let alternate = snapshot(&mut engine);
    assert!(alternate.modes.alternate_screen);
    assert_eq!(session.complete_request(1), Some(true));

    let stale_context = context(true, Some(&binding), Some(&alternate));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &stale_context, &binding, &delayed_ordinary)
        .expect("old ordinary snapshot evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Retry);
    assert!(events.is_empty());

    // 重新读取备用屏只更新水位并失效基线，不补发普通屏历史命中。
    assert!(session.begin_request(2));
    assert_eq!(session.complete_request(2), Some(false));
    let alt_context = context(false, Some(&binding), Some(&alternate));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &alt_context, &binding, &alternate)
        .expect("alternate baseline evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Accept);
    assert!(events.is_empty());
}

/// 异步通知最终复核必须拒绝快速往返的 ABA 屏幕代次，同时保留同屏输出与 47/1047 锁定行为。
///
/// @author kongweiguang
#[test]
fn async_notification_rejects_aba_screen_epoch_and_preserves_locked_modes() {
    let binding = binding(1);
    let mut engine = engine();
    engine.process_output(b"primary error");
    let primary = snapshot(&mut engine);
    assert!(!primary.modes.alternate_screen);

    let target = KeywordScreenIdentity::from_binding_snapshot(&binding, &primary);

    // 同普通屏继续输出仅推进 revision，通知仍可投递。
    engine.process_output(b"\r\nordinary log after event");
    let same_screen = snapshot(&mut engine);
    assert_eq!(same_screen.modes.screen_epoch, primary.modes.screen_epoch);
    assert!(same_screen.revision > primary.revision);
    let same_context = command_context(&binding, &same_screen);
    assert!(keyword_notification_screen_is_current(
        &target,
        &same_context
    ));

    // 锁定引擎中 47/1047 被忽略：不换屏、不推进屏幕代次，通知目标仍有效。
    engine.process_output(b"\x1b[?47h\x1b[?1047h\x1b[?47l\x1b[?1047l");
    let after_ignored = snapshot(&mut engine);
    assert!(!after_ignored.modes.alternate_screen);
    assert_eq!(after_ignored.modes.screen_epoch, primary.modes.screen_epoch);
    assert!(keyword_notification_screen_is_current(
        &target,
        &command_context(&binding, &after_ignored)
    ));

    // 普通屏 -> 备用屏 -> 普通屏：真实引擎屏幕代次推进两次，任何中间状态都不能投递旧通知。
    engine.process_output(b"\x1b[?1049h\r\nalt error");
    let alternate = snapshot(&mut engine);
    assert!(alternate.modes.alternate_screen);
    assert_eq!(
        alternate.modes.screen_epoch,
        primary.modes.screen_epoch.wrapping_add(1)
    );
    assert!(!keyword_notification_screen_is_current(
        &target,
        &command_context(&binding, &alternate)
    ));

    engine.process_output(b"\x1b[?1049l");
    let restored = snapshot(&mut engine);
    assert!(!restored.modes.alternate_screen);
    assert_eq!(
        restored.modes.screen_epoch,
        primary.modes.screen_epoch.wrapping_add(2)
    );
    let restored_context = command_context(&binding, &restored);
    assert!(!keyword_notification_screen_is_current(
        &target,
        &restored_context
    ));
    assert!(
        !target.matches(&KeywordScreenIdentity::from_terminal_context(
            &restored_context
        ))
    );

    // 精确对照 epoch=10 -> 11 -> 12：ABA 返回普通屏后旧通知仍必须被 screen_epoch 拦截。
    let mut primary_epoch_10 = primary.clone();
    primary_epoch_10.modes.screen_epoch = 10;
    let target_epoch_10 = KeywordScreenIdentity::from_binding_snapshot(&binding, &primary_epoch_10);
    assert!(keyword_notification_screen_is_current(
        &target_epoch_10,
        &command_context(&binding, &primary_epoch_10)
    ));
    let mut alternate_epoch_11 = alternate.clone();
    alternate_epoch_11.modes.screen_epoch = 11;
    assert!(!keyword_notification_screen_is_current(
        &target_epoch_10,
        &command_context(&binding, &alternate_epoch_11)
    ));
    let mut restored_epoch_12 = restored.clone();
    restored_epoch_12.modes.screen_epoch = 12;
    assert!(!keyword_notification_screen_is_current(
        &target_epoch_10,
        &command_context(&binding, &restored_epoch_12)
    ));

    // RIS 推进屏幕代次，重连换代与 owner 变化同样拦截旧通知。
    engine.process_output(b"\x1bc");
    let after_ris = snapshot(&mut engine);
    assert_ne!(after_ris.modes.screen_epoch, restored.modes.screen_epoch);
    assert!(!keyword_notification_screen_is_current(
        &target,
        &command_context(&binding, &after_ris)
    ));

    let mut reconnected = restored_context;
    reconnected.session_generation += 1;
    assert!(!keyword_notification_screen_is_current(
        &target,
        &reconnected
    ));

    let mut transferred = same_context;
    transferred.owner = SessionOwner::Mcp;
    assert!(!keyword_notification_screen_is_current(
        &target,
        &transferred
    ));
}

/// grid_epoch 变化即使 screen_epoch 相同也属于屏幕身份变化，旧快照必须重取。
///
/// @author kongweiguang
#[test]
fn grid_epoch_switch_rejects_snapshot_with_same_screen_epoch() {
    let settings = settings();
    let mut engine = engine();
    let mut session = KeywordSession::default();
    let binding = binding(1);

    engine.process_output(b"old error");
    let baseline = snapshot(&mut engine);
    let baseline_context = context(false, Some(&binding), Some(&baseline));
    assert_eq!(
        session
            .evaluate_snapshot(&settings, &baseline_context, &binding, &baseline)
            .expect("baseline")
            .0,
        KeywordSnapshotDisposition::Accept
    );

    assert!(session.begin_request(1));
    engine.process_output(b"\r\nnew error");
    let delayed = snapshot(&mut engine);
    engine.process_output(b"\x1b[2;2H\x1b[0J");
    let resized = snapshot(&mut engine);
    assert_eq!(resized.modes.screen_epoch, delayed.modes.screen_epoch);
    assert_ne!(resized.grid_epoch, delayed.grid_epoch);
    session.observe_new_output();
    assert_eq!(session.complete_request(1), Some(true));

    let context = context(true, Some(&binding), Some(&resized));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &context, &binding, &delayed)
        .expect("grid epoch changed evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Retry);
    assert!(events.is_empty());
}
