//! Prevent native acceptance from mistaking background tabs or projection-only updates for real input success.
//! @author kongweiguang

use super::*;

/// The test constructs observation protocol samples and does not replace production entities used by native acceptance.
fn note_snapshot(model: &str, input: &str) -> Value {
    json!({
        "activeTabId":"active",
        "tabs":[{
            "tabId":"active", "contentId":CONTENT,
            "renderer":{
                "status":"Ready", "data":{"text":model},
                "fields":[{"binding":"text","kind":"textarea","value":input}]
            }
        }]
    })
}

/// Real input entities must confirm model changes; when controls desync, later save steps must not continue.
#[test]
fn text_wait_rejects_stale_input_and_unready_renderer() {
    assert_eq!(active_text(&note_snapshot("new", "old")), None);
    assert_eq!(active_text(&note_snapshot("new", "new")), Some("new"));
    let mut snapshot = note_snapshot("new", "new");
    snapshot["tabs"][0]["renderer"]["status"] = json!("Opening");
    assert_eq!(active_text(&snapshot), None);
}

/// An exactly matching value in a hidden tab cannot satisfy the current visible editor's wait condition.
#[test]
fn text_wait_rejects_background_or_different_content() {
    let mut snapshot = note_snapshot("new", "new");
    snapshot["activeTabId"] = json!("different");
    assert_eq!(active_text(&snapshot), None);
    snapshot["activeTabId"] = json!("active");
    snapshot["tabs"][0]["contentId"] = json!("other/editor");
    assert_eq!(active_text(&snapshot), None);
}

/// CLI isolated root and phase must be explicit; duplicate options or relative paths cannot silently pick the last value.
#[test]
fn options_reject_ambiguous_or_relative_output() {
    let parse = |values: &[&str]| parse_options(values.iter().map(OsString::from));
    assert!(parse(&["--phase", "prepare", "--phase", "verify"]).is_err());
    assert!(
        parse(&[
            "--phase",
            "prepare",
            "--output-dir",
            "relative",
            "--dev-plugin",
            "relative"
        ])
        .is_err()
    );
    assert!(parse(&["--unknown", "value"]).is_err());
    assert!(dimension(Some(OsString::from("799")), 1440, 800, 3840).is_err());
}
