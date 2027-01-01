//! Key triggers involve asynchronous timing, isolation of backup screens, and regression of backend tags along with delayed reconnection results.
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

/// Construct a binding for the same owner. The test only involves changing the generation of reconnections.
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

/// The minimum set of keywords required to trigger the construction zone notification action.
fn settings() -> TerminalKeywordHighlightSettings {
    let mut rule = TerminalKeywordHighlightRule::new("error", "");
    rule.trigger_action = TerminalKeywordTriggerAction::Notify;
    TerminalKeywordHighlightSettings {
        enabled: true,
        rules: vec![rule],
    }
}

/// Create a terminal engine that can generate snapshots of the actual main screen/alternate screen.
fn engine() -> TerminalEngine {
    TerminalEngine::new(
        SessionId::parse("keyword-root-session").expect("fixture session"),
        TerminalSize::new(80, 6, 0, 0).expect("positive terminal size"),
        TerminalLimits::default(),
    )
    .expect("bounded terminal engine")
}

/// Read the current real engine snapshot, and test the delay in arrival after freezing according to an asynchronous timing scheme.
fn snapshot(engine: &mut TerminalEngine) -> RenderSnapshot {
    engine.render_snapshot(RenderSnapshotRequest::default())
}

/// Assembled the authoritative context used during asynchronous callback freezing. Tests were conducted to ensure that various guards are properly covered by different inputs.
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

/// Construct the runtime context using the real snapshot mode; notify the final reviewer to ensure that the screen_epoch read is consistent with the engine output.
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

/// It checks whether the visible text of the snapshot still contains the specified markers, to ensure that historical hits have indeed been removed from the viewport.
fn snapshot_contains(snapshot: &RenderSnapshot, marker: &str) -> bool {
    snapshot
        .rows
        .iter()
        .any(|row| row.runs.iter().any(|run| run.text.contains(marker)))
}

/// When the new generation baseline is accepted, the old generation’s delayed snapshots must be considered expired. However, it is still possible to create a baseline from the old generation to the new generation.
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

/// Asynchronous timing: Before the snapshot from the regular screen arrives, the backup screen is switched to and marked as “dirty”. The old results must be re-obtained without any notification.
///
/// The regular screen baseline is overwritten → New hit requests are in transit → The backup screen
/// output is marked as dirty → The old regular screen snapshot has arrived → The backup screen
/// snapshot is re-obtained → The baseline is rebuilt again → Notifications for new hits on the
/// regular screens will be sent later.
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

    // T1: The normal screen output starts with asynchronous reading; T2: The snapshot has been generated, but the UI has not yet returned.
    assert!(session.begin_request(1));
    engine.process_output(b"\r\nnew error");
    let delayed_ordinary = snapshot(&mut engine);
    assert!(!delayed_ordinary.modes.alternate_screen);

    // The T3 terminal switches to the standby screen. The watcher is marked as “dirty” while the request is in process.
    engine.process_output(b"\x1b[?1049h\r\nalt error");
    let alternate_snapshot = snapshot(&mut engine);
    assert!(alternate_snapshot.modes.alternate_screen);
    session.observe_new_output();

    // Snapshot of the old normal screen on T4 has been reached: Even if the binding/session_generation remains unchanged, it must be re-recorded without notification.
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

    // Snapshot of the new ticket displayed on the backup screen: Accepted, but only the baseline is invalidated; no event is generated.
    assert!(session.begin_request(2));
    let observed_newer_output = session.complete_request(2).expect("fresh ticket");
    assert!(!observed_newer_output);
    let alt_context = context(false, Some(&binding), Some(&alternate_snapshot));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &alt_context, &binding, &alternate_snapshot)
        .expect("alternate snapshot evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Accept);
    assert!(events.is_empty());

    // The first snapshot of the regular screen after exiting the standby screen only reconstructs the baseline, without re-emitting any historical hits.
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

    // For subsequent sessions, notifications when regular screens encounter such issues will be displayed again.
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

/// Even if the dirty flag does not reach in time, the authoritative backup screen status observed must still reject any old regular screen snapshots.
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

/// When the backend tag does not have any installed views associated with it, the dirty state during the request still prevents the backend from sending notifications for old normal screen snapshots.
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

    // The backend tag does not have a visible snapshot or has installed bindings. It can only rely on the output status observed during the request process.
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

/// Disconnect, reconnect, or discard the results when old tickets arrive; if the new generation view is installed, immediately retrieve a new snapshot.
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

    // Session that has been closed/reconnected must discard late results.
    engine.process_output(b"\r\nnew error");
    let new_error = snapshot(&mut engine);
    let mut closed_context = context(false, Some(&current), Some(&new_error));
    closed_context.session_current = false;
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &closed_context, &current, &new_error)
        .expect("closed session evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Drop);
    assert!(events.is_empty());

    // Old tickets cannot hit new session tickets after their status becomes invalid and they are recreated.
    assert!(session.begin_request(5));
    let mut recreated = KeywordSession::default();
    assert!(recreated.begin_request(6));
    assert_eq!(recreated.complete_request(5), None);
    assert_eq!(recreated.complete_request(6), Some(false));

    // For old backend bindings that are delayed in execution, the results will be discarded instead of overwriting the new baseline. This applies to cases where no bindings were installed at all.
    let older = binding(1);
    let no_install_context = context(false, None, Some(&new_error));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &no_install_context, &older, &new_error)
        .expect("old binding evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Drop);
    assert!(events.is_empty());

    // After the generation-related updates for view binding are installed, the old results need to be re-obtained immediately instead of being discarded until the next output.
    let installed_newer = binding(3);
    let installed_context = context(false, Some(&installed_newer), None);
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &installed_context, &current, &new_error)
        .expect("newer installed binding evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Retry);
    assert!(events.is_empty());
}

/// Under continuous output pressure, the dirty state and revision advancement of the same ordinary screen must continue to consume snapshots, with only one hit being triggered.
///
/// The error is captured by the early in-transit snapshot, and then the output continues to roll
/// out of the viewport. Notifications and markers are triggered once each. In-transit requests
/// always proceed independently. After the output stops, the next ticket converges and no further
/// retries occur.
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
            // During the transit period, no new requests will be processed for invoicing. All pending requests will be merged together, and processing will continue until all tasks are completed.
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

    // After the output stops, the merging process no longer considers any “dirty” states. After consuming the current baseline, the system converges and no further scheduling occurs.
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

/// When switching to the backup screen during continuous operation, the old normal screen must be rejected, and no notifications or highlights should be displayed.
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

    // During the process of requesting access, the system continuously displays information on the standby screen. The latest visible water level has been displayed on the standby screen generation.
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

    // Re-reading the backup screen only updates the water level and invalidates the baseline. It does not restore any historical data from the regular screen.
    assert!(session.begin_request(2));
    assert_eq!(session.complete_request(2), Some(false));
    let alt_context = context(false, Some(&binding), Some(&alternate));
    let (disposition, events) = session
        .evaluate_snapshot(&settings, &alt_context, &binding, &alternate)
        .expect("alternate baseline evaluation");
    assert_eq!(disposition, KeywordSnapshotDisposition::Accept);
    assert!(events.is_empty());
}

/// Asynchronous notifications must reject the fast-back-and-forth ABA screen generation during final review. At the same time, maintaining the same-screen output and the 47/1047 locking behavior is essential.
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

    // Continuing to output data on the regular screen will only advance the revision process. It is still possible to submit the notification.
    engine.process_output(b"\r\nordinary log after event");
    let same_screen = snapshot(&mut engine);
    assert_eq!(same_screen.modes.screen_epoch, primary.modes.screen_epoch);
    assert!(same_screen.revision > primary.revision);
    let same_context = command_context(&binding, &same_screen);
    assert!(keyword_notification_screen_is_current(
        &target,
        &same_context
    ));

    // 47/1047 in the locking engine were ignored: no screen replacement, no advancement of the screen generation, but the notification for the target remains valid.
    engine.process_output(b"\x1b[?47h\x1b[?1047h\x1b[?47l\x1b[?1047l");
    let after_ignored = snapshot(&mut engine);
    assert!(!after_ignored.modes.alternate_screen);
    assert_eq!(after_ignored.modes.screen_epoch, primary.modes.screen_epoch);
    assert!(keyword_notification_screen_is_current(
        &target,
        &command_context(&binding, &after_ignored)
    ));

    // Normal screen -> Backup screen -> Normal screen: The real engine screen advances two generations. No intermediate state can be used to deliver old notifications.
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

    // The value of epoch should be precisely adjusted to 10, then 11, and finally 12. In ABA, any old notifications displayed on the regular screen still need to be intercepted by screen_epoch.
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

    // The RIS promotes the generation of reconnects, and changes in the owner also cause old notifications to be intercepted.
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

/// Even if the grid_epoch changes while the screen_epoch remains the same, it still constitutes a change in screen identity. The old snapshot must be re-obtained.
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
