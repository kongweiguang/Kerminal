//! Static source trimming of exit diagnostics and same-poll identity regressions; create no windows or background sampling.
//!
//! @author kongweiguang

use super::{ActiveTiming, is_same_poll, source_basename};

/// Build machine paths may come from Windows or Unix; diagnostic projection must always keep only the compile-time file name.
///
/// @author kongweiguang
#[test]
fn source_basename_drops_both_build_path_families() {
    assert_eq!(
        source_basename("C:\\private-build\\src\\actions.rs"),
        "actions.rs"
    );
    assert_eq!(
        source_basename("/private-build/src/actions.rs"),
        "actions.rs"
    );
    assert_eq!(source_basename("actions.rs"), "actions.rs");
}

/// Same spawn location is insufficient to prove a busy loop; only the same active poll start staying unchanged marks consecutive samples.
///
/// @author kongweiguang
#[test]
fn same_poll_requires_the_original_poll_start() {
    let timing = gpui::profiler::TaskTiming::placeholder();
    let current = ActiveTiming {
        location: timing.location,
        spawned: timing.spawned,
        start: timing.start,
    };
    assert!(!is_same_poll(None, &current));
    assert!(is_same_poll(Some(current), &current));
    let later_poll = ActiveTiming {
        start: current.start + std::time::Duration::from_millis(1),
        ..current
    };
    assert!(!is_same_poll(Some(current), &later_poll));
}
