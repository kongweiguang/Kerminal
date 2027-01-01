//! Pure predicate tests for restart acceptance use synthetic snapshots and do not fake real window or plugin runtime evidence.
//! @author kongweiguang

use super::{
    active_renderer, count_result_ready, expected_version, renderer_identity,
    valid_count_before_click, validate_view_semantics,
};
use serde_json::{Value, json};

/// Use complete synthetic control facts, preventing missing disabled markers or invalid layout from being masked by test helpers.
fn button(name: &str) -> Value {
    json!({
        "isButton": true, "layoutVisible": true, "supportsClick": true, "accessibleName": name,
        "accessibilityDisabled": null, "bounds": {"x": 10, "y": 20, "width": 90, "height": 28}
    })
}

/// Base buttons must exist together to interpret missing new-version controls as old behavior rather than a blank UI.
fn controls() -> Value {
    json!({
        "save": button("Save"), "check": button("Check example.com"),
        "copy": null, "count": null
    })
}

/// Read identity from the active tab, avoiding tests comparing only fixed version markers and missing instance or process mix-ups.
fn snapshot() -> Value {
    json!({
        "activeTabId": "active-tab",
        "tabs": [{"tabId": "active-tab", "renderer": {
            "status": "Ready", "error": null, "plugin": "acme.notes", "view": "notes.editor",
            "instance": "instance-1", "instanceGeneration": 2, "processGeneration": 3
        }}]
    })
}

/// Three ordinary processes must be ordered empty root, initial install, update; a fourth generation must error,
/// because the mainline single-version catalog removed rollback and old four-generation scripts cannot keep treating rollback as a success path.
#[test]
fn phases_keep_bootstrap_and_new_version_distinct_and_reject_rollback() {
    assert_eq!(expected_version(0).expect("bootstrap phase"), None);
    assert_eq!(expected_version(1).expect("initial phase"), Some("1.0.0"));
    assert_eq!(expected_version(2).expect("update phase"), Some("1.1.0"));
    assert!(expected_version(3).is_err());
    assert!(expected_version(u8::MAX).is_err());
}

/// Old and new version predicates for initial install and rollback are mutually exclusive and cover false negatives from missing real base controls.
#[test]
fn semantics_require_real_baseline_and_exact_new_controls() {
    let mut observed = controls();
    assert!(validate_view_semantics(&observed, false).is_ok());
    assert!(validate_view_semantics(&observed, true).is_err());
    observed["copy"] = button("Copy note");
    observed["count"] = button("Count code points");
    assert!(validate_view_semantics(&observed, true).is_ok());
    assert!(validate_view_semantics(&observed, false).is_err());
    observed["save"] = Value::Null;
    assert!(validate_view_semantics(&observed, true).is_err());
    observed["copy"] = Value::Null;
    observed["count"] = Value::Null;
    assert!(validate_view_semantics(&observed, false).is_err());
}

/// Element existence or declared name alone cannot prove an interactive GPUI button entered the current drawing.
#[test]
fn semantics_reject_wrong_role_name_visibility_and_click() {
    for (field, value) in [
        ("isButton", json!(false)),
        ("layoutVisible", json!(false)),
        ("supportsClick", json!(false)),
        ("accessibilityDisabled", json!(true)),
        ("accessibilityDisabled", json!("false")),
        ("accessibleName", json!("Unrelated")),
    ] {
        let mut observed = controls();
        observed["copy"] = button("Copy note");
        observed["count"] = button("Count code points");
        observed["count"][field] = value;
        assert!(validate_view_semantics(&observed, true).is_err(), "{field}");
    }
}

/// Accessibility disabled state and Click are independent facts; layout must provide finite positive size, not trusting visible alone.
#[test]
fn semantics_reject_disabled_or_invalid_bounds() {
    let mut observed = controls();
    observed["copy"] = button("Copy note");
    observed["count"] = button("Count code points");
    observed["count"]["accessibilityDisabled"] = json!(false);
    assert!(validate_view_semantics(&observed, true).is_ok());
    observed["count"]["accessibilityDisabled"] = json!(true);
    assert!(validate_view_semantics(&observed, true).is_err());
    observed["count"]
        .as_object_mut()
        .expect("synthetic button object")
        .remove("accessibilityDisabled");
    assert!(validate_view_semantics(&observed, true).is_err());
    observed["count"] = button("Count code points");
    for (field, value) in [
        ("width", json!(0)),
        ("height", json!(-1)),
        ("x", json!("10")),
        ("y", Value::Null),
    ] {
        let mut invalid = observed.clone();
        invalid["count"]["bounds"][field] = value;
        assert!(validate_view_semantics(&invalid, true).is_err(), "{field}");
    }
}

/// The expected result cannot already exist before the click; completion must combine this input, plugin data, and controls redeclaring Click.
#[test]
fn count_completion_rejects_stale_or_busy_results() {
    assert!(valid_count_before_click(&json!(""), &json!(""), 4));
    assert!(valid_count_before_click(&json!(4), &json!(4), 6));
    assert!(!valid_count_before_click(&json!(6), &json!(4), 6));
    assert!(!valid_count_before_click(&json!(6), &json!(6), 6));
    let mut renderer = json!({"data": {"text": "note", "codePointCount": 4}});
    let mut count = button("Count code points");
    assert!(count_result_ready(&renderer, &count, "note", 4));
    assert!(!count_result_ready(&renderer, &count, "notes", 4));
    renderer["data"]["codePointCount"] = json!(5);
    assert!(!count_result_ready(&renderer, &count, "note", 4));
    renderer["data"]["codePointCount"] = json!(4);
    count["supportsClick"] = json!(false);
    assert!(!count_result_ready(&renderer, &count, "note", 4));
    count["supportsClick"] = json!(true);
    count["accessibilityDisabled"] = json!(true);
    assert!(!count_result_ready(&renderer, &count, "note", 4));
    count["accessibilityDisabled"] = Value::Null;
    count["bounds"]["width"] = json!(0);
    assert!(!count_result_ready(&renderer, &count, "note", 4));
}

/// Runtime generation and renderer errors participate in the gate; old instances or fake static renders cannot produce success receipts.
#[test]
fn active_renderer_and_process_identity_are_checked() {
    let mut observed = snapshot();
    let original = renderer_identity(&observed).expect("synthetic identity");
    assert!(active_renderer(&observed).is_ok());
    observed["tabs"][0]["renderer"]["instanceGeneration"] = json!(9);
    assert_ne!(
        renderer_identity(&observed).expect("synthetic identity"),
        original
    );
    observed["tabs"][0]["renderer"]["processGeneration"] = json!(0);
    assert!(renderer_identity(&observed).is_err());
    observed["tabs"][0]["renderer"]["error"] = json!("action failed");
    assert!(active_renderer(&observed).is_err());
    observed["activeTabId"] = json!("other-tab");
    assert!(active_renderer(&observed).is_err());
}
