//! Verify the secret drafts and duplicate operations during Vault writing, as well as the input rules for dropdown options during runtime.
//! @author kongweiguang

use serde_json::json;

use super::SecretWriteState;

/// If the confirmation message is successful, only those entries that have not yet been edited need to be cleared. Subsequent saves will be allowed again.
#[test]
fn secret_write_preserves_edits_and_rejects_overlapping_writes() {
    let state = SecretWriteState::default();
    assert!(state.begin());
    assert!(state.is_pending());
    assert!(!state.begin());
    state.edited();
    assert!(!state.finish());
    assert!(!state.is_pending());
    assert!(state.begin());
    assert!(state.finish());
    assert!(!state.is_pending());
}

/// After the secret is successfully saved, a “Saved” notification will be displayed. Any subsequent edits or attempts to write data to it will immediately result in the secret being cleared.
///
/// @author kongweiguang
#[test]
fn secret_write_tracks_saved_feedback_until_reedit() {
    let state = SecretWriteState::default();
    assert!(!state.is_saved());
    assert!(state.begin());
    assert!(state.finish());
    state.mark_saved();
    assert!(state.is_saved());

    state.edited();
    assert!(!state.is_saved());

    assert!(state.begin());
    assert!(state.finish());
    state.mark_saved();
    assert!(state.is_saved());
    assert!(state.begin());
    assert!(!state.is_saved());
    assert!(state.finish());
}

/// During runtime, dropdown binding only accepts valid read-only bindings with `$` as the prefix. Any bindings that lack the prefix, have an empty path, or are invalid are treated as normal inputs.
/// @author kongweiguang
#[test]
fn runtime_select_binding_requires_a_read_only_binding() {
    assert_eq!(
        super::runtime_select_binding(Some("$address_options")).as_deref(),
        Some("address_options")
    );

    for invalid in [
        "address_options",
        "$",
        "$address..options",
        "$address.options!",
    ] {
        assert!(super::runtime_select_binding(Some(invalid)).is_none());
    }

    assert!(super::runtime_select_binding(None).is_none());
}

/// During execution, only those tags and values that are not empty strings should be accepted. Duplicate values should retain their first occurrence to avoid ambiguity in position assignments.
#[test]
fn runtime_choices_skip_invalid_and_duplicate_rows() {
    let value = json!([
        {"label":"Ethernet","value":"192.168.1.10"},
        {"label":"duplicate","value":"192.168.1.10"},
        {"label":"Wi-Fi","value":"10.0.0.2"},
        {"label":"","value":"empty-label"},
        {"label":"empty-value","value":""},
        {"label":"wrong-value-type","value":7},
        {"label":"wrong-label-type","value":["192.168.1.11"]},
        {"label":"array-row"},
        7
    ]);
    let choices = super::runtime_select_choices(Some(&value));
    assert_eq!(choices.len(), 2);
    assert_eq!(choices[0].index, "192.168.1.10");
    assert_eq!(choices[0].label.as_ref(), "Ethernet");
    assert_eq!(choices[1].index, "10.0.0.2");
    assert!(super::runtime_select_choices(None).is_empty());
    assert!(super::runtime_select_choices(Some(&json!({}))).is_empty());
}

/// Patches that exceed the maximum size will only include the first 500 items, thereby avoiding the creation of an infinite dropdown list.
#[test]
fn runtime_choices_are_bounded() {
    let rows = (0..super::MAX_RUNTIME_SELECT_OPTIONS + 10)
        .map(|index| json!({"label": format!("address-{index}"), "value": format!("10.0.0.{index}")}))
        .collect::<Vec<_>>();
    let choices = super::runtime_select_choices(Some(&json!(rows)));
    assert_eq!(choices.len(), super::MAX_RUNTIME_SELECT_OPTIONS);
}

/// During runtime, the dropdown menu allows searching for names, IP addresses, groups, and protocols based on whitespace-separated values. The static options do not affect the numerical indexing mechanism.
///
/// @author kongweiguang
#[test]
fn native_choice_matches_multi_term_queries_without_static_index_leak() {
    use gpui_kit::component::searchable_list::SearchableListItem as _;

    let runtime_choice = super::NativeChoice {
        index: "ssh:prod-gw-01".into(),
        label: "生产网关 · root@10.0.1.5:22 [生产]".into(),
        match_value: true,
    };
    assert!(runtime_choice.matches(""));
    assert!(runtime_choice.matches("prod-gw"));
    assert!(runtime_choice.matches("生产 10.0.1.5"));
    assert!(runtime_choice.matches("ROOT 22"));
    assert!(!runtime_choice.matches("生产 192.168"));

    let static_choice = super::NativeChoice {
        index: "0".into(),
        label: "Ed25519（推荐）".into(),
        match_value: false,
    };
    assert!(static_choice.matches("ed25519"));
    assert!(!static_choice.matches("0"));
}
