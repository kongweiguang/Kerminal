//! RDP drag-and-drop format confirmation, timeout, and input order testing.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use kerminal_application::connections::rdp_session::{
    RdpInputCommand, RdpMouseButton, RdpScancodeKind,
};
use kerminal_infrastructure::connections::rdp_embedded::cliprdr_drop::{
    ClipboardDropTracker, DropAcknowledgement,
};

/// Earlier general notifications cannot trigger drag-and-drop operations. Only after matching the notification do mouse movement and the use of Ctrl+V become possible.
#[test]
fn rdp_cliprdr_drop_waits_for_matching_ack_and_clicks_target() {
    let now = Instant::now();
    let mut tracker = ClipboardDropTracker::default();
    tracker.announced(1, None, now).expect("initial");
    tracker.announced(2, Some((123, 456)), now).expect("drop");
    assert!(matches!(
        tracker.acknowledge(true, 2, now),
        DropAcknowledgement::None
    ));
    let DropAcknowledgement::Paste(commands) = tracker.acknowledge(true, 2, now) else {
        panic!("paste")
    };
    assert_eq!(
        commands,
        vec![
            RdpInputCommand::MouseMove { x: 123, y: 456 },
            RdpInputCommand::MouseButton {
                button: RdpMouseButton::Left,
                pressed: true,
                x: 123,
                y: 456
            },
            RdpInputCommand::MouseButton {
                button: RdpMouseButton::Left,
                pressed: false,
                x: 123,
                y: 456
            },
            RdpInputCommand::KeyScancode {
                scancode: 0x1d,
                kind: RdpScancodeKind::Normal,
                pressed: true
            },
            RdpInputCommand::KeyScancode {
                scancode: 0x2f,
                kind: RdpScancodeKind::Normal,
                pressed: true
            },
            RdpInputCommand::KeyScancode {
                scancode: 0x2f,
                kind: RdpScancodeKind::Normal,
                pressed: false
            },
            RdpInputCommand::KeyScancode {
                scancode: 0x1d,
                kind: RdpScancodeKind::Normal,
                pressed: false
            },
        ]
    );
}

/// Rejection, timeout, cancellation, and ACKs from older generations cannot trigger the paste action.
#[test]
fn rdp_cliprdr_drop_rejection_timeout_and_stale_ack_are_safe() {
    let now = Instant::now();
    let mut tracker = ClipboardDropTracker::default();
    tracker.announced(1, Some((1, 2)), now).expect("drop");
    assert!(matches!(
        tracker.acknowledge(false, 1, now),
        DropAcknowledgement::Rejected
    ));
    tracker.announced(2, Some((3, 4)), now).expect("drop");
    assert!(tracker.expire(now + Duration::from_secs(6)));
    assert!(matches!(
        tracker.acknowledge(true, 2, now + Duration::from_secs(6)),
        DropAcknowledgement::None
    ));
    tracker.announced(3, Some((5, 6)), now).expect("drop");
    tracker.cancel();
    tracker.announced(4, Some((7, 8)), now).expect("new drop");
    assert!(matches!(
        tracker.acknowledge(true, 4, now),
        DropAcknowledgement::None
    ));
    assert!(matches!(
        tracker.acknowledge(true, 4, now),
        DropAcknowledgement::Paste(_)
    ));
}
