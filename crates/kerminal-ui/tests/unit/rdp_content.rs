//! RDP 标签持久状态只包含可恢复的非秘密偏好。
//!
//! @author kongweiguang

use super::*;

/// 首次打开的瞬时标记可读取，但无论取值如何都不能写回工作区快照。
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

/// 旧恢复快照没有瞬时标记时必须保持空闲，并保持原生缩放偏好。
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
