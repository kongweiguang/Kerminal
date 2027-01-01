//! When the serial port disconnects or reconnects, it is still necessary to settle the results written by the original device.
//!
//! @author kongweiguang

use super::*;
use kerminal_application::AppError;
use kerminal_domain::sessions::SessionOwner;

/// First disconnect the toolbar, then initiate a request in a new session. The old receipts will only be delivered once for historical warnings.
#[test]
fn delayed_outcome_unknown_survives_disconnect_without_touching_reconnected_toolbar() {
    let mut requests = SerialRequests::default();
    let old = UiSessionBinding {
        session_id: SessionId::new(),
        session_generation: 1,
        owner: SessionOwner::Mcp,
    };
    let new = UiSessionBinding {
        session_generation: 2,
        ..old.clone()
    };
    let first = requests.begin(&old).expect("原设备");
    assert_eq!(requests.begin(&old), None);
    let second = requests.begin(&new).expect("新设备");
    assert_eq!(requests.finish(&old, first, None), Some(false));
    let warning = serial_write_failure(&old, &AppError::outcome_unknown("write interrupted"));
    assert!(warning.contains(old.session_id.as_str()));
    assert!(warning.contains("可能已部分发送") || warning.contains("partially written"));
    assert_eq!(requests.finish(&old, first, None), None);
    assert_eq!(requests.finish(&new, first, Some(second)), None);
    assert_eq!(requests.finish(&new, second, Some(second)), Some(true));
}
