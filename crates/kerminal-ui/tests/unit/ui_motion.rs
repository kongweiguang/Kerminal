//! Regression tests for the right-rail target data-area entry animation: first settle, late results, rapid switching, and stop conditions.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use super::{DATA_ENTRANCE_OPACITY, TRANSITION_DURATION, TargetDataEntrance};

/// Float samples are compared at fixed precision, avoiding meaningless jitter of the ease-out curve near endpoints.
fn assert_close(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 1e-5,
        "expected {expected}, got {actual}"
    );
}

/// Establishes the initial-mount baseline: the first target renders fully at once, producing no entry animation.
fn baseline(motion: &mut TargetDataEntrance, now: Instant) -> u64 {
    let epoch = motion.target_changed(true, true, now);
    assert!(!motion.ready(epoch, now, true));
    assert_close(motion.opacity(now), 1.0);
    assert!(!motion.is_running(now));
    epoch
}

#[test]
/// Initial mount and same-target refresh both reuse the full frame, avoiding repeated flicker when opening the panel or refreshing manually.
fn initial_mount_and_same_target_refresh_do_not_animate() {
    let start = Instant::now();
    let mut motion = TargetDataEntrance::default();
    let epoch = baseline(&mut motion, start);

    // A same-target refresh only reloads data and does not produce a new target generation.
    let refreshed_at = start + Duration::from_millis(40);
    assert!(!motion.ready(epoch, refreshed_at, true));
    assert_close(motion.opacity(refreshed_at), 1.0);
    assert!(!motion.is_running(refreshed_at));
}

#[test]
/// The first valid result after a target change plays only once; when done it settles into a static frame and stops requesting frames.
fn first_ready_result_after_target_change_enters_once() {
    let start = Instant::now();
    let mut motion = TargetDataEntrance::default();
    let _initial = baseline(&mut motion, start);
    let target_epoch = motion.target_changed(true, true, start);

    // The animation must not start before data is ready; the old frame stays intact.
    assert!(!motion.is_running(start));
    assert_close(motion.opacity(start), 1.0);

    assert!(motion.ready(target_epoch, start, true));
    assert_close(motion.opacity(start), DATA_ENTRANCE_OPACITY);
    assert!(motion.is_running(start));

    let halfway = start + TRANSITION_DURATION / 2;
    let interpolated = motion.opacity(halfway);
    assert!(interpolated > DATA_ENTRANCE_OPACITY && interpolated < 1.0);

    let finished = start + TRANSITION_DURATION;
    assert_close(motion.opacity(finished), 1.0);
    assert!(!motion.is_running(finished));

    // Later results of the same target generation must not reset or replay the animation.
    assert!(!motion.ready(target_epoch, finished + Duration::from_millis(1), true));
    assert_close(motion.opacity(finished + Duration::from_millis(1)), 1.0);
}

#[test]
/// A late result from the old target must not consume the new target's entry chance; the new generation's result can still play.
fn late_result_for_a_previous_target_is_ignored() {
    let start = Instant::now();
    let mut motion = TargetDataEntrance::default();
    let initial_epoch = baseline(&mut motion, start);
    let current_epoch = motion.target_changed(true, true, start);

    assert!(!motion.ready(initial_epoch, start, true));
    assert_close(motion.opacity(start), 1.0);
    assert!(!motion.is_running(start));

    assert!(motion.ready(current_epoch, start, true));
    assert!(motion.is_running(start));
}

#[test]
/// On rapid switching the new result converges from the current sampled value instead of jumping from a fixed start.
fn fast_target_switch_continues_from_the_current_sample() {
    let start = Instant::now();
    let mut motion = TargetDataEntrance::default();
    let _initial = baseline(&mut motion, start);
    let first_epoch = motion.target_changed(true, true, start);
    assert!(motion.ready(first_epoch, start, true));

    let switched_at = start + Duration::from_millis(70);
    let sampled_at_switch = motion.opacity(switched_at);
    assert!(sampled_at_switch > DATA_ENTRANCE_OPACITY && sampled_at_switch < 1.0);

    let second_epoch = motion.target_changed(true, true, switched_at);
    // Loading placeholders are not data entry: switching targets stops the old animation immediately, keeping the full frame.
    assert_close(motion.opacity(switched_at), 1.0);
    assert!(!motion.is_running(switched_at));

    let ready_at = switched_at + Duration::from_millis(10);
    assert!(motion.ready(second_epoch, ready_at, true));
    assert_close(motion.opacity(ready_at), sampled_at_switch);
    assert_close(motion.opacity(ready_at + TRANSITION_DURATION), 1.0);
    assert!(!motion.is_running(ready_at + TRANSITION_DURATION));
}

#[test]
/// When the new target's data only becomes ready after the previous animation ended, the fixed subtle starting point is used again.
fn late_ready_after_completed_entrance_restarts_from_the_fixed_opacity() {
    let start = Instant::now();
    let mut motion = TargetDataEntrance::default();
    let _initial = baseline(&mut motion, start);
    let first_epoch = motion.target_changed(true, true, start);
    assert!(motion.ready(first_epoch, start, true));

    let finished = start + TRANSITION_DURATION;
    let second_epoch = motion.target_changed(true, true, finished);
    let ready_at = finished + Duration::from_millis(5);
    assert!(motion.ready(second_epoch, ready_at, true));
    assert_close(motion.opacity(ready_at), DATA_ENTRANCE_OPACITY);
}

#[test]
/// If the target is rebound before the first result during startup, it still counts as initial mount, so the first visible data must not flash in.
fn target_rebind_before_first_result_stays_on_the_initial_mount() {
    let start = Instant::now();
    let mut motion = TargetDataEntrance::default();
    let first_epoch = motion.target_changed(true, true, start);
    let rebound_epoch = motion.target_changed(true, true, start);

    assert!(!motion.ready(first_epoch, start, true));
    assert!(!motion.ready(rebound_epoch, start, true));
    assert_close(motion.opacity(start), 1.0);
    assert!(!motion.is_running(start));

    // Only after the first valid result establishes the baseline does switching targets enter the entry animation.
    let later_epoch = motion.target_changed(true, true, start);
    assert!(motion.ready(later_epoch, start, true));
    assert!(motion.is_running(start));
}

#[test]
/// Reduced motion and the system preference being off both settle immediately; an in-flight transition must end at once too.
fn reduced_motion_finishes_immediately() {
    let start = Instant::now();
    let mut motion = TargetDataEntrance::default();
    let _initial = baseline(&mut motion, start);

    // If the system preference is cached as off at target-change time, the animation must not play even if the caller wrongly passes animate=true.
    let reduced_epoch = motion.target_changed(true, false, start);
    assert!(!motion.ready(reduced_epoch, start, true));
    assert_close(motion.opacity(start), 1.0);
    assert!(!motion.is_running(start));

    // When reduce_motion is turned on mid-flight, settle completes the current frame directly and stops frame requests.
    let animated_epoch = motion.target_changed(true, true, start);
    assert!(motion.ready(animated_epoch, start, true));
    let halfway = start + TRANSITION_DURATION / 2;
    assert!(motion.is_running(halfway));
    motion.settle();
    assert_close(motion.opacity(halfway), 1.0);
    assert!(!motion.is_running(halfway));
}

#[test]
/// Hiding stops in-flight frame requests but preserves the unconsumed target wait, so re-showing can still play the entry once.
fn hiding_stops_frames_and_preserves_a_pending_entrance() {
    let start = Instant::now();
    let mut motion = TargetDataEntrance::default();
    let _initial = baseline(&mut motion, start);

    let pending_epoch = motion.target_changed(true, true, start);
    motion.settle();
    assert!(!motion.is_running(start));
    assert_close(motion.opacity(start), 1.0);

    // `ready` was not called while hidden; the first valid result after re-showing can still play.
    assert!(motion.ready(pending_epoch, start, true));
    assert!(motion.is_running(start));

    let halfway = start + TRANSITION_DURATION / 2;
    motion.settle();
    assert_close(motion.opacity(halfway), 1.0);
    assert!(!motion.is_running(halfway));
}

#[test]
/// Re-showing the same target only reuses the consumed entry without flickering again; only a new target generation waits anew.
fn re_showing_the_same_target_does_not_replay_a_consumed_entrance() {
    let start = Instant::now();
    let mut motion = TargetDataEntrance::default();
    let _initial = baseline(&mut motion, start);
    let target_epoch = motion.target_changed(true, true, start);
    assert!(motion.ready(target_epoch, start, true));

    let hidden_at = start + Duration::from_millis(40);
    motion.settle();
    assert_close(motion.opacity(hidden_at), 1.0);
    assert!(!motion.is_running(hidden_at));

    // A same-target refresh after re-showing must not replay the consumed entry.
    let shown_at = start + Duration::from_millis(80);
    assert!(!motion.ready(target_epoch, shown_at, true));
    assert_close(motion.opacity(shown_at), 1.0);
    assert!(!motion.is_running(shown_at));

    let next_epoch = motion.target_changed(true, true, shown_at);
    assert!(motion.ready(next_epoch, shown_at, true));
    assert!(motion.is_running(shown_at));
}

#[test]
/// A failed first read does not consume the entry; a successful retry still counts as the first valid result of that target.
fn failed_first_read_keeps_the_entrance_for_a_retry() {
    let start = Instant::now();
    let mut motion = TargetDataEntrance::default();
    let _initial = baseline(&mut motion, start);
    let target_epoch = motion.target_changed(true, true, start);

    // The failure path does not call `ready`; the frame stays complete with no in-flight frames.
    assert!(!motion.is_running(start));
    assert_close(motion.opacity(start), 1.0);

    let retry_at = start + Duration::from_millis(30);
    assert!(motion.ready(target_epoch, retry_at, true));
    assert_close(motion.opacity(retry_at), DATA_ENTRANCE_OPACITY);
    assert_close(motion.opacity(retry_at + TRANSITION_DURATION), 1.0);
}

#[test]
/// Only the window in which "the first valid result has not been accepted since the target changed" requires the caller to re-read the system preference;
/// hiding preserves the wait, but once the first result is accepted or the target invalidated there is no re-read, so ordinary refreshes never trigger SPI.
fn awaiting_result_tracks_only_unconsumed_target_changes() {
    let start = Instant::now();
    let mut motion = TargetDataEntrance::default();

    // Initial mount does not enter the wait: first visible data must not be treated as a target switch.
    let initial_epoch = motion.target_changed(true, true, start);
    assert!(!motion.awaiting_result());

    motion.ready(initial_epoch, start, true);
    let target_epoch = motion.target_changed(true, true, start);
    assert!(motion.awaiting_result());

    // Hiding only stops frame requests and preserves the wait; the first result after re-showing still re-checks the preference.
    motion.settle();
    assert!(motion.awaiting_result());

    motion.ready(target_epoch, start, true);
    assert!(!motion.awaiting_result());

    motion.target_changed(false, true, start);
    assert!(!motion.awaiting_result());
}

#[test]
/// Once the current system check at readiness vetoes the animation, this entry is consumed; even if the preference relaxes later it must not replay.
fn a_current_preference_denial_at_ready_does_not_replay_later() {
    let start = Instant::now();
    let mut motion = TargetDataEntrance::default();
    let _initial = baseline(&mut motion, start);

    let target_epoch = motion.target_changed(true, true, start);
    assert!(motion.awaiting_result());

    // At readiness the caller finds the current SPI/GPUI preference disallows animation: settle only, never start.
    assert!(!motion.ready(target_epoch, start, false));
    assert_close(motion.opacity(start), 1.0);
    assert!(!motion.is_running(start));
    assert!(!motion.awaiting_result());

    // Relaxing the preference after data is already visible must not replay a late entry for the same target.
    let later = start + Duration::from_millis(10);
    assert!(!motion.ready(target_epoch, later, true));
    assert_close(motion.opacity(later), 1.0);
    assert!(!motion.is_running(later));
}

#[test]
/// When the target becomes unavailable, settle immediately and invalidate the old generation; no stale result may trigger the data-area animation again.
fn unavailable_target_settles_and_rejects_stale_epochs() {
    let start = Instant::now();
    let mut motion = TargetDataEntrance::default();
    let _initial = baseline(&mut motion, start);
    let animated_epoch = motion.target_changed(true, true, start);
    assert!(motion.ready(animated_epoch, start, true));

    let unavailable_at = start + Duration::from_millis(20);
    let unavailable_epoch = motion.target_changed(false, true, unavailable_at);
    assert_close(motion.opacity(unavailable_at), 1.0);
    assert!(!motion.is_running(unavailable_at));
    assert!(!motion.ready(unavailable_epoch, unavailable_at, true));
    assert!(!motion.ready(animated_epoch, unavailable_at, true));
    assert_close(motion.opacity(unavailable_at), 1.0);
}
