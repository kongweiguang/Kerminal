//! Pure logic regressions for the 100k-row external plugin list acceptance: target planning, range changes, and type fail-closed.
//! @author kongweiguang

use serde_json::json;

use super::*;

/// Build minimal parseable evidence; tests cover only parsing and judgment, creating no renderer or window.
fn ready_evidence(range: (usize, usize), rows: Vec<(usize, String)>) -> ListEvidence {
    ListEvidence {
        instance: "instance-a".to_owned(),
        generation: 7,
        window_visible: true,
        total: 100_000,
        range: VisibleRange {
            start: range.0,
            end: range.1,
        },
        rows,
        fetch_requests: 10,
        fetch_successes: 5,
        fetch_errors: 0,
    }
}

/// Continuous targets must lead the previous target by at least one full page, never moving back or repeating in place.
#[test]
fn continuous_target_advances_by_one_visible_page() {
    let baseline = VisibleRange {
        start: 100,
        end: 130,
    };
    assert_eq!(
        continuous_target(baseline, Some(90), 100_000).expect("forward target"),
        160
    );
}

/// Empty ranges, not exceeding the previous target, or nearing the data end must fail explicitly; fixed small steps cannot fake movement.
#[test]
fn continuous_target_fails_closed_without_progress() {
    let baseline = VisibleRange {
        start: 100,
        end: 130,
    };
    assert!(continuous_target(baseline, Some(160), 100_000).is_err());
    assert!(continuous_target(VisibleRange { start: 7, end: 7 }, None, 100_000).is_err());
    assert!(
        continuous_target(
            VisibleRange {
                start: 99_990,
                end: 99_999
            },
            None,
            100_000
        )
        .is_err()
    );
}

/// Pre-request target checks reject only already-visible and out-of-range values; round trips back outside the range are still allowed.
#[test]
fn request_target_rejects_in_place_and_out_of_range() {
    let baseline = VisibleRange {
        start: 100,
        end: 130,
    };
    assert!(validate_request_target(baseline, 130, 100_000).is_ok());
    assert!(validate_request_target(baseline, 50, 100_000).is_ok());
    assert!(validate_request_target(baseline, 129, 100_000).is_err());
    assert!(validate_request_target(baseline, 100_000, 100_000).is_err());
}

/// The 15 round-trip targets must cover first/middle/last with distinct adjacent targets, avoiding counting same-index in-place scrolls.
#[test]
fn roundtrip_sequence_visits_anchors_without_adjacent_repeats() {
    assert_eq!(ROUNDTRIP_TARGETS.len(), 15);
    assert!(ROUNDTRIP_TARGETS.contains(&0));
    assert!(ROUNDTRIP_TARGETS.contains(&49_999));
    assert!(ROUNDTRIP_TARGETS.contains(&99_999));
    assert!(ROUNDTRIP_TARGETS.windows(2).all(|pair| pair[0] != pair[1]));
}

/// Snapshot parsing must distinguish not-ready from type errors; string generations, string states, and error row indices cannot pass.
#[test]
fn evidence_parser_reports_waiting_missing_and_wrong_types() {
    let ready = json!({
        "list": {
            "instance": "instance-a",
            "generation": 1,
            "visible": true,
            "status": "Ready",
            "error": null,
            "collection": {
                "total": 100000,
                "visible_start": 10,
                "visible_end": 40,
                "visible_rows": [{"index": 10, "key": "record-10"}],
                "error": null,
                "fetch_requests": 2,
                "fetch_successes": 1,
                "fetch_errors": 0
            }
        }
    });
    let ListSnapshot::Ready(evidence) = inspect_list(&ready).expect("ready evidence") else {
        panic!("就绪列表必须解析为证据");
    };
    assert_eq!(evidence.range, VisibleRange { start: 10, end: 40 });
    assert_eq!(evidence.rows, vec![(10, "record-10".to_owned())]);

    assert!(matches!(
        inspect_list(&json!({"list": null})).expect("null list"),
        ListSnapshot::Waiting
    ));
    assert!(matches!(
        inspect_list(&json!({"list": {"status": "Opening"}})).expect("opening list"),
        ListSnapshot::Waiting
    ));

    let mut wrong_generation = ready.clone();
    wrong_generation["list"]["generation"] = json!("1");
    assert!(inspect_list(&wrong_generation).is_err());

    let mut wrong_status = ready.clone();
    wrong_status["list"]["status"] = json!(1);
    assert!(inspect_list(&wrong_status).is_err());

    let mut wrong_visible = ready.clone();
    wrong_visible["list"]["visible"] = json!("true");
    assert!(inspect_list(&wrong_visible).is_err());

    let mut wrong_row = ready.clone();
    wrong_row["list"]["collection"]["visible_rows"][0]["index"] = json!("10");
    assert!(inspect_list(&wrong_row).is_err());

    let mut missing_rows = ready;
    let _ = missing_rows["list"]["collection"]
        .as_object_mut()
        .expect("collection object")
        .remove("visible_rows");
    assert!(inspect_list(&missing_rows).is_err());
}

/// The plugin digest must cover all package files concatenated by path byte order with length prefixes; this vector is shared with the PowerShell gate,
/// so drift on either side yields different digests rather than each producing an independently "plausible" result.
#[test]
fn plugin_content_digest_matches_shared_known_vector() {
    let mut files = std::collections::BTreeMap::new();
    files.insert("views/v.json".to_owned(), b"{}".to_vec());
    files.insert("a.js".to_owned(), b"abc".to_vec());
    assert_eq!(
        plugin_content_digest(&files),
        "b58ce47fdb58840d6acd856e0607cadbb6e5cb26d4542cb5a18de43c5c2cdd5f"
    );

    // Empty files must also participate in the digest; hashing only non-empty content would make newly added empty entry scripts invisible.
    files.insert("main.js".to_owned(), Vec::new());
    assert_eq!(
        plugin_content_digest(&files),
        "3a5353342fad7f85b81165915f1fd68216a1a3d833fda0f6cf08564a40064fde"
    );
}

/// Content changes at the same path must change the digest, and content boundaries cannot "borrow" another file's length via concatenation.
#[test]
fn plugin_content_digest_changes_with_content_and_path_boundaries() {
    let mut original = std::collections::BTreeMap::new();
    original.insert("main.js".to_owned(), b"render()".to_vec());
    let mut changed = original.clone();
    changed.insert("main.js".to_owned(), b"render(0)".to_vec());
    assert_ne!(
        plugin_content_digest(&original),
        plugin_content_digest(&changed)
    );

    let mut split = std::collections::BTreeMap::new();
    split.insert("a".to_owned(), b"bc".to_vec());
    let mut joined = std::collections::BTreeMap::new();
    joined.insert("ab".to_owned(), b"c".to_vec());
    assert_ne!(
        plugin_content_digest(&split),
        plugin_content_digest(&joined)
    );
}

/// The evidence chain accepts only a pre-request range exactly equal to the previous observation; any unrecorded intermediate scroll must fail closed.
#[test]
fn contiguous_baseline_rejects_unrecorded_scroll() {
    let previous = VisibleRange {
        start: 100,
        end: 140,
    };
    assert!(require_contiguous_baseline(previous, previous).is_ok());
    let jumped = VisibleRange {
        start: 200,
        end: 240,
    };
    let error = require_contiguous_baseline(jumped, previous).expect_err("跳步必须失败");
    assert!(error.to_string().contains("不连续"));
}

/// The renderer's real failure state carries diagnostic text; parsing must recognize it by prefix and keep the reason verbatim.
#[test]
fn failed_status_preserves_renderer_diagnostic() {
    let snapshot = json!({"list": {"status": "Failed(\"rpc timeout\")"}});
    let error = inspect_list(&snapshot).expect_err("Failed状态必须报错");
    assert!(error.to_string().contains("Failed(\"rpc timeout\")"));
    assert!(error.to_string().contains("rpc timeout"));
}

/// Warmup observations must record both pre-request range and real visible range so reports can replay warmup independently of verbal claims.
#[test]
fn warmup_observation_records_both_ranges() {
    let snapshot = json!({"list": {"status": "Ready"}});
    let value = warmup_observation(
        1,
        20_000,
        VisibleRange {
            start: 50_000,
            end: 50_040,
        },
        VisibleRange {
            start: 19_980,
            end: 20_020,
        },
        &snapshot,
    );
    assert_eq!(value["phase"], "warmup");
    assert_eq!(value["step"], 1);
    assert_eq!(value["index"], 20_000);
    assert_eq!(value["baselineVisibleStart"], 50_000);
    assert_eq!(value["baselineVisibleEnd"], 50_040);
    assert_eq!(value["visibleStart"], 19_980);
    assert_eq!(value["visibleEnd"], 20_020);
    assert_eq!(value["list"]["status"], "Ready");
}

/// The frame sample floor matches the PowerShell gate's value, each half needs half, avoiding scripts checking only a single frame.
#[test]
fn frame_sample_floor_is_one_hundred_with_each_half_checked() {
    assert_eq!(MIN_FRAME_SAMPLES, 100);
    assert_eq!(MIN_FRAME_SAMPLES_PER_HALF, 50);
}

/// Viewport height and font size jointly set the observation span floor, and not below the eight-row absolute floor.
#[test]
fn minimum_observed_span_uses_half_of_estimated_rows_and_never_below_eight() {
    let metadata = json!({"viewport": [1024.0, 720.0], "fontSize": 14.5});
    // 720 / (14.5 * 2.5) = 19.86 -> 19 rows, half is 9.
    assert_eq!(minimum_observed_span(&metadata).expect("span floor"), 9);
    let small = json!({"viewport": [800.0, 300.0], "fontSize": 20.0});
    // 300 / 50 = 6 rows, half is 3, still the eight-row absolute floor.
    assert_eq!(minimum_observed_span(&small).expect("span floor"), 8);
    assert!(minimum_observed_span(&json!({"viewport": [800.0, 600.0], "fontSize": 0.0})).is_err());
}

/// Completion requires new range, target containment, real business key, and same instance generation together; any old frame is incomplete.
#[test]
fn observation_requires_changed_range_real_key_and_same_identity() {
    let baseline = VisibleRange {
        start: 100,
        end: 130,
    };
    let evidence = ready_evidence((130, 160), vec![(130, "record-130".to_owned())]);
    let expected = ExpectedInstance {
        instance: "instance-a".to_owned(),
        generation: 7,
    };
    assert!(same_instance(&expected, &evidence));
    assert!(target_observed(&evidence, 130, baseline));

    let mut stale = evidence.clone();
    stale.range = baseline;
    assert!(!target_observed(&stale, 130, baseline));

    let mut missing_row = evidence.clone();
    missing_row.rows.clear();
    assert!(!target_observed(&missing_row, 130, baseline));

    let mut wrong_key = evidence.clone();
    wrong_key.rows = vec![(130, "record-999".to_owned())];
    assert!(!target_observed(&wrong_key, 130, baseline));

    let mut target_outside = evidence.clone();
    target_outside.range = VisibleRange {
        start: 131,
        end: 161,
    };
    assert!(!target_observed(&target_outside, 130, baseline));

    let mut other_instance = evidence.clone();
    other_instance.instance = "instance-b".to_owned();
    assert!(!same_instance(&expected, &other_instance));

    let mut other_generation = evidence;
    other_generation.generation = 8;
    assert!(!same_instance(&expected, &other_generation));
}

/// When the first screen is Ready but pagination has not arrived, the collection is still the placeholder shape total=0, 0..40; it must keep waiting,
/// not misjudged as hard failure by end>total, and not allowed when business rows already exist.
#[test]
fn ready_with_zero_total_and_empty_rows_is_waiting() {
    let pending = json!({
        "list": {
            "status": "Ready",
            "error": null,
            "instance": "instance-a",
            "generation": 1,
            "visible": true,
            "collection": {
                "total": 0,
                "visible_start": 0,
                "visible_end": 40,
                "visible_rows": [],
                "error": null,
                "fetch_requests": 1,
                "fetch_successes": 0,
                "fetch_errors": 0
            }
        }
    });
    assert!(matches!(
        inspect_list(&pending).expect("零总数占位必须继续等待"),
        ListSnapshot::Waiting
    ));

    let mut contradictory = pending.clone();
    contradictory["list"]["collection"]["visible_rows"] = json!([{"index": 0, "key": "record-0"}]);
    let error = inspect_list(&contradictory).expect_err("零总数却已有行必须失败");
    assert!(error.to_string().contains("零"));
}

/// Pagination errors must enter fail-closed from the collection snapshot and keep original text; sampling cannot continue just because the renderer is Ready.
#[test]
fn collection_error_fails_and_preserves_diagnostic() {
    let snapshot = json!({
        "list": {
            "status": "Ready",
            "error": null,
            "instance": "instance-a",
            "generation": 1,
            "visible": true,
            "collection": {
                "total": 100000,
                "visible_start": 0,
                "visible_end": 40,
                "visible_rows": [{"index": 0, "key": "record-0"}],
                "error": "rpc timeout",
                "fetch_requests": 2,
                "fetch_successes": 1,
                "fetch_errors": 1
            }
        }
    });
    let error = inspect_list(&snapshot).expect_err("集合错误必须失败");
    assert!(error.to_string().contains("rpc timeout"));

    let mut missing = snapshot;
    missing["list"]["collection"]
        .as_object_mut()
        .expect("collection object")
        .remove("error");
    assert!(inspect_list(&missing).is_err());

    let mut wrong_type = json!({
        "list": {
            "status": "Ready",
            "error": null,
            "instance": "instance-a",
            "generation": 1,
            "visible": true,
            "collection": {
                "total": 100000,
                "visible_start": 0,
                "visible_end": 40,
                "visible_rows": [{"index": 0, "key": "record-0"}],
                "error": true,
                "fetch_requests": 2,
                "fetch_successes": 1,
                "fetch_errors": 0
            }
        }
    });
    assert!(inspect_list(&wrong_type).is_err());
    wrong_type["list"]["collection"]["error"] = json!("");
    assert!(inspect_list(&wrong_type).is_err());
}

/// A success page clears visible error text; the cumulative error count must still fail, not washing old errors into error-free samples.
#[test]
fn cleared_error_still_fails_via_cumulative_counter() {
    let snapshot = json!({
        "list": {
            "status": "Ready",
            "error": null,
            "instance": "instance-a",
            "generation": 1,
            "visible": true,
            "collection": {
                "total": 100000,
                "visible_start": 0,
                "visible_end": 40,
                "visible_rows": [{"index": 0, "key": "record-0"}],
                "error": null,
                "fetch_requests": 3,
                "fetch_successes": 2,
                "fetch_errors": 1
            }
        }
    });
    let error = inspect_list(&snapshot).expect_err("累计错误必须失败");
    assert!(error.to_string().contains("1次分页错误"));
}

/// Continuous phases reject observations returning a whole page back, returning to row 0, lagging the target by over two rows, or clearly drifting span;
/// render oversampling two rows before the target is still the same page forward.
#[test]
fn continuous_forward_rejects_backward_and_unstable_ranges() {
    let baseline = VisibleRange {
        start: 100,
        end: 140,
    };
    let target = 180;
    assert!(
        validate_continuous_forward(
            baseline,
            target,
            VisibleRange {
                start: 180,
                end: 220
            },
            8
        )
        .is_ok()
    );
    assert!(
        validate_continuous_forward(
            baseline,
            target,
            VisibleRange {
                start: 178,
                end: 218
            },
            8
        )
        .is_ok()
    );
    // Returning to an earlier range or row 0 is not forward.
    assert!(
        validate_continuous_forward(
            baseline,
            target,
            VisibleRange {
                start: 100,
                end: 140
            },
            8
        )
        .is_err()
    );
    assert!(
        validate_continuous_forward(baseline, target, VisibleRange { start: 0, end: 40 }, 8)
            .is_err()
    );
    // Normal rendering within one page after the new viewport start is still forward.
    assert!(
        validate_continuous_forward(
            baseline,
            target,
            VisibleRange {
                start: 177,
                end: 217
            },
            8
        )
        .is_ok()
    );
    // A span difference over two rows means another viewport size was sampled.
    assert!(
        validate_continuous_forward(
            baseline,
            target,
            VisibleRange {
                start: 180,
                end: 200
            },
            8
        )
        .is_err()
    );
    // A two-row fragment is below the absolute floor and cannot pass even if the target happens to be in it.
    assert!(
        validate_observed_span(
            VisibleRange {
                start: 180,
                end: 182
            },
            8
        )
        .is_err()
    );
}

/// Source snapshots must bind this round's tab and formal external plugin; host fixtures, other providers, active tab changes, and
/// binding errors must all fail immediately, waiting only while the list has not appeared.
#[test]
fn source_binding_rejects_host_fixture_and_wrong_tab() {
    let tab = TabId::parse("tab-list").expect("tab id");
    let valid = json!({
        "content": {
            "tabId": "tab-list",
            "activeTabId": "tab-list",
            "activeBinding": true,
            "id": LIST_CONTENT_ID,
            "provider": LIST_PLUGIN_ID,
            "plugin": LIST_PLUGIN_ID,
            "view": LIST_VIEW,
            "runtime": LIST_RUNTIME,
            "externalPlugin": true
        },
        "list": {
            "plugin": LIST_PLUGIN_ID,
            "view": LIST_VIEW,
            "runtime": LIST_RUNTIME,
            "external": true
        }
    });
    let source = inspect_source(&valid, &tab)
        .expect("正式外部插件来源")
        .expect("列表已就绪");
    assert_eq!(source["contentId"].as_str(), Some(LIST_CONTENT_ID));
    assert_eq!(source["externalPlugin"].as_bool(), Some(true));

    let pending = json!({
        "content": {
            "tabId": "tab-list",
            "activeTabId": "tab-list",
            "activeBinding": true,
            "id": LIST_CONTENT_ID,
            "provider": LIST_PLUGIN_ID,
            "plugin": null,
            "view": null,
            "runtime": null,
            "externalPlugin": false
        },
        "list": null
    });
    assert!(
        inspect_source(&pending, &tab)
            .expect("待分页来源")
            .is_none()
    );

    let mut host = valid.clone();
    host["content"]["id"] = json!(HOST_LIST_CONTENT_ID);
    host["content"]["provider"] = json!(HOST_LIST_PLUGIN_ID);
    assert!(inspect_source(&host, &tab).is_err());

    let mut other_tab = valid.clone();
    other_tab["content"]["activeTabId"] = json!("tab-other");
    assert!(inspect_source(&other_tab, &tab).is_err());

    let mut other_plugin = valid.clone();
    other_plugin["list"]["plugin"] = json!("acme.notes");
    other_plugin["content"]["provider"] = json!("acme.notes");
    assert!(inspect_source(&other_plugin, &tab).is_err());

    let mut host_runtime = valid.clone();
    host_runtime["list"]["runtime"] = json!("none");
    assert!(inspect_source(&host_runtime, &tab).is_err());

    let mut unbound = valid;
    unbound["bindingError"] = json!("active tab changed");
    assert!(inspect_source(&unbound, &tab).is_err());
}
