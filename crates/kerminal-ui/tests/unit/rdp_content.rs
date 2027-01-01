//! The RDP tag’s persistent state only includes non-secret preferences that can be restored.
//!
//! @author kongweiguang

use super::*;

/// The instant markers created when the workspace is opened can be read, but no matter what the value is, they cannot be written back to the workspace snapshot.
#[test]
fn rdp_saved_state_never_serializes_auto_connect_or_unknown_secrets() {
    let state: RdpSavedState = serde_json::from_value(serde_json::json!({
        "host_id": "test-host", "auto_connect": true,
        "password": "do-not-persist", "framebuffer": [1, 2, 3]
    }))
    .expect("valid state");
    assert!(state.auto_connect);
    assert_eq!(state.scale_mode, RdpScaleMode::Fit);
    assert!(!state.capture_keyboard);
    assert!(!state.toolbar_hidden);
    assert_eq!(
        serde_json::to_value(state).expect("snapshot"),
        serde_json::json!({
            "host_id": "test-host", "scale_mode": "fit", "capture_keyboard": false,
            "toolbar_hidden": false
        })
    );
}

/// The old recovery snapshot must remain idle without any instant markers, and should maintain its native scaling preferences.
#[test]
fn rdp_saved_state_cold_restore_defaults_to_no_auto_connect() {
    let state: RdpSavedState = serde_json::from_value(serde_json::json!({
        "host_id": "test-host", "scale_mode": "native", "capture_keyboard": true
    }))
    .expect("valid state");
    assert!(!state.auto_connect);
    assert_eq!(state.scale_mode, RdpScaleMode::Native);
    assert!(state.capture_keyboard);
}
