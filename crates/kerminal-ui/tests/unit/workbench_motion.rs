//! The reverse, interrupted, and animated-free states of the workbench regression.
//!
//! @author kongweiguang

use super::{MotionTargets, TRANSITION_DURATION, WorkbenchMotion};
use std::time::{Duration, Instant};

/// The unified wide-basis window ensures that tests only modify the target panel, without relying on the actual clock or system configurations.
fn expanded() -> MotionTargets {
    MotionTargets {
        sidebar: true,
        dock: true,
        host_drawer: false,
        tool_drawer: false,
        compact_width: false,
        compact_panels: false,
    }
}

#[test]
/// The rapid reverse operation must use the current sampling values, and other panels should not flash in response to the switch’s actions.
fn reversal_continues_from_the_current_visual_value() {
    let start = Instant::now();
    let mut motion = WorkbenchMotion::default();
    let initial = expanded();
    let frame = motion.update_at(initial, start, true);
    assert_eq!((frame.sidebar, frame.dock), (1.0, 1.0));

    let closed = MotionTargets {
        sidebar: false,
        ..initial
    };
    let first = motion.update_at(closed, start, true);
    assert_eq!(first.sidebar, 1.0);
    let halfway = start + TRANSITION_DURATION / 2;
    let before_reverse = motion.update_at(closed, halfway, true);
    assert!(before_reverse.sidebar > 0.0 && before_reverse.sidebar < 1.0);
    let reversed = motion.update_at(initial, halfway, true);
    assert_eq!(reversed.sidebar, before_reverse.sidebar);
    assert_eq!(reversed.dock, 1.0);
    let finished = motion.update_at(initial, halfway + TRANSITION_DURATION, true);
    assert_eq!(finished.sidebar, 1.0);
}

#[test]
/// When animations are turned off, the final image must be submitted immediately. Any ongoing transitions also need to be interrupted.
fn reduced_motion_finishes_an_in_flight_transition_immediately() {
    let start = Instant::now();
    let mut motion = WorkbenchMotion::default();
    let initial = expanded();
    motion.update_at(initial, start, true);
    let closed = MotionTargets {
        dock: false,
        ..initial
    };
    motion.update_at(closed, start, true);
    let snapped = motion.update_at(closed, start + Duration::from_millis(20), false);
    assert_eq!(snapped.dock, 0.0);
    assert!(!motion.transitions.unwrap()[1].is_running(start + Duration::from_millis(20)));
    let reopened = motion.update_at(initial, start + Duration::from_millis(30), false);
    assert_eq!(reopened.dock, 1.0);
}

#[test]
/// When the window is dragged across the compact breakpoint, both the old layout and the new drawer will be positioned immediately, preventing any additional size fluctuations.
fn responsive_breakpoint_changes_do_not_start_panel_transitions() {
    let start = Instant::now();
    let mut motion = WorkbenchMotion::default();
    let initial = expanded();
    motion.update_at(initial, start, true);
    let compact = MotionTargets {
        sidebar: false,
        dock: false,
        host_drawer: true,
        tool_drawer: false,
        compact_width: true,
        compact_panels: true,
    };
    let frame = motion.update_at(compact, start + Duration::from_millis(1), true);
    assert_eq!(
        (
            frame.sidebar,
            frame.dock,
            frame.host_drawer,
            frame.tool_drawer
        ),
        (0.0, 0.0, 1.0, 0.0)
    );
    assert!(
        !motion
            .transitions
            .unwrap()
            .into_iter()
            .any(|state| state.is_running(start + Duration::from_millis(1)))
    );
}

#[test]
/// The drawer switching directions use independent progress indicators. After the old content is unmounted, the new drawer can immediately gain full focus.
fn switching_drawers_does_not_reuse_the_old_drawer_progress() {
    let start = Instant::now();
    let mut motion = WorkbenchMotion::default();
    let host = MotionTargets {
        sidebar: false,
        dock: false,
        host_drawer: true,
        tool_drawer: false,
        compact_width: true,
        compact_panels: true,
    };
    motion.update_at(host, start, true);
    let tool = MotionTargets {
        host_drawer: false,
        tool_drawer: true,
        ..host
    };
    let switching = motion.update_at(tool, start, true);
    assert_eq!((switching.host_drawer, switching.tool_drawer), (1.0, 0.0));
    let finished = motion.update_at(tool, start + TRANSITION_DURATION, true);
    assert_eq!((finished.host_drawer, finished.tool_drawer), (0.0, 1.0));
}
