//! Regression testing for the pure state projection of the SOCKS application panel in an empty state.
//!
//! @author kongweiguang

use super::super::{ProxyCurrentApplication, ProxyCurrentAvailability};
use super::{ProxyFutureProjection, current_recovery_actions, should_suppress_compact_empty_hint};
use kerminal_core::model::identity::HostId;

/// In the clean state, only the panel placeholder is retained. The running state and recovery state are handled by the detailed view.
///
/// @author kongweiguang
#[test]
fn clean_unapplied_empty_panel_suppresses_redundant_idle_hint() {
    assert!(should_suppress_compact_empty_hint(
        false,
        None,
        None,
        &ProxyFutureProjection::Unavailable { host_id: None },
        false,
    ));
    assert!(should_suppress_compact_empty_hint(
        false,
        Some(&host("host-a")),
        Some(ProxyCurrentApplication::NotApplied),
        &ProxyFutureProjection::Ready {
            host_id: host("host-a"),
            forward_id: None,
            revision: 2,
        },
        false,
    ));
    assert!(!should_suppress_compact_empty_hint(
        true,
        None,
        None,
        &ProxyFutureProjection::Unavailable { host_id: None },
        false,
    ));
}

/// Both current/future applications, asynchronous tasks, operation receipts, historical results, and scripts that can be reviewed must all be preserved in a fully restored state.
///
/// @author kongweiguang
#[test]
fn empty_forward_list_keeps_recovery_and_in_flight_states_visible() {
    let unresolved_futures = [
        ProxyFutureProjection::Loading {
            host_id: host("host-a"),
        },
        ProxyFutureProjection::OutcomeUnknown {
            host_id: host("host-a"),
        },
        ProxyFutureProjection::Unavailable {
            host_id: Some(host("host-a")),
        },
        ProxyFutureProjection::Ready {
            host_id: host("host-a"),
            forward_id: Some("forward-a".to_owned()),
            revision: 3,
        },
    ];
    for future in unresolved_futures {
        assert!(!should_suppress_compact_empty_hint(
            false, None, None, &future, false,
        ));
    }

    assert!(!should_suppress_compact_empty_hint(
        false,
        Some(&host("host-a")),
        None,
        &ProxyFutureProjection::Unavailable { host_id: None },
        false,
    ));
    assert!(!should_suppress_compact_empty_hint(
        false,
        None,
        None,
        &ProxyFutureProjection::Ready {
            host_id: host("host-a"),
            forward_id: None,
            revision: 3,
        },
        false,
    ));

    for current in [
        ProxyCurrentApplication::Applied,
        ProxyCurrentApplication::OutcomeUnknown,
    ] {
        assert!(!should_suppress_compact_empty_hint(
            false,
            None,
            Some(current),
            &ProxyFutureProjection::Unavailable { host_id: None },
            false,
        ));
    }

    assert!(!should_suppress_compact_empty_hint(
        false,
        None,
        None,
        &ProxyFutureProjection::Unavailable { host_id: None },
        true,
    ));
}

/// After the original “forward” operation is stopped, the verified applications can still be restored. For unknown results, only the verification interface is displayed; no actual restoration occurs directly.
///
/// @author kongweiguang
#[test]
fn stopped_forward_keeps_restore_or_reconciliation_entry_reachable() {
    let future = ProxyFutureProjection::Unavailable {
        host_id: Some(host("host-a")),
    };
    for (application, restore, reconcile) in [
        (ProxyCurrentApplication::Applied, true, false),
        (ProxyCurrentApplication::OutcomeUnknown, false, true),
    ] {
        assert!(!should_suppress_compact_empty_hint(
            false,
            Some(&host("host-a")),
            Some(application),
            &future,
            true,
        ));
        assert_eq!(
            current_recovery_actions(
                Some(application),
                true,
                Some(ProxyCurrentAvailability::Ready),
                false,
            ),
            super::CurrentRecoveryActions { restore, reconcile },
        );
    }
}

/// If there is a lack of a unique original record, the prompt is not ready, or there are any errors in the request, the recovery action must be canceled.
///
/// @author kongweiguang
#[test]
fn recovery_actions_fail_closed_without_unique_record_or_ready_prompt() {
    assert_eq!(
        current_recovery_actions(
            Some(ProxyCurrentApplication::Applied),
            false,
            Some(ProxyCurrentAvailability::Ready),
            false,
        ),
        Default::default(),
    );
    assert_eq!(
        current_recovery_actions(
            Some(ProxyCurrentApplication::OutcomeUnknown),
            true,
            Some(ProxyCurrentAvailability::PromptNotReady),
            false,
        ),
        Default::default(),
    );
    assert_eq!(
        current_recovery_actions(
            Some(ProxyCurrentApplication::Applied),
            true,
            Some(ProxyCurrentAvailability::Ready),
            true,
        ),
        Default::default(),
    );
}

/// Used to create isolation mechanisms using HostId. The test does not actually read the real configuration or the target during runtime.
///
/// @author kongweiguang
fn host(value: &str) -> HostId {
    HostId::parse(value).expect("test host id is valid")
}
