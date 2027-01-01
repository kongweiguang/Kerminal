//! Pure state regressions for extension page acceptance; creates no windows, processes, or real plugin directories.
//! @author kongweiguang

use std::io;

use kerminal_application::extensions::{ExtensionsOverview, PendingPluginOperation};
use kerminal_domain::plugins::{PluginId, PluginStoreState, PluginVersion};
use serde_json::json;

use super::{
    ACCEPTANCE_MODE, AcceptanceFailures, EXPECTED_PENDING, FRAME_VALIDATION, builtin_collapsed,
    combine_acceptance_results, frame_evidence, group_count, validate_pending_install,
    validate_source_urls,
};

/// Build authoritative state from a complete pending-install overview so missing and extra items are judged by the real application overview struct.
fn state_with_pending(ids: &[&str]) -> ExtensionsOverview {
    let mut overview = ExtensionsOverview {
        state: PluginStoreState::default(),
        ..ExtensionsOverview::default()
    };
    for id in ids {
        overview.pending.insert(
            PluginId::parse(*id).expect("合成插件身份必须有效"),
            PendingPluginOperation::Install {
                version: Some(PluginVersion::parse("1.0.0").expect("合成版本")),
            },
        );
    }
    overview
}

/// Return sorted authoritative identities only when exactly two expected installs appear once each, for reports and launcher recheck.
#[test]
fn pending_install_requires_exact_identity_set() {
    let ids = validate_pending_install(
        &state_with_pending(&["acme.file-search", "acme.market-two"]),
        &EXPECTED_PENDING,
    )
    .expect("完整 pending 集合必须通过");
    assert_eq!(
        ids,
        vec!["acme.file-search".to_owned(), "acme.market-two".to_owned()]
    );

    for (case, pending) in [
        ("missing", vec!["acme.market-two"]),
        (
            "extra",
            vec!["acme.market-two", "acme.file-search", "acme.extra"],
        ),
        ("empty", vec![]),
    ] {
        assert!(
            validate_pending_install(&state_with_pending(&pending), &EXPECTED_PENDING).is_err(),
            "{case} pending 集合不能通过"
        );
    }
}

/// UI, composition root shutdown, and authoritative state must resolve separately; when both fail, every real cause stays in one error.
#[test]
fn simultaneous_acceptance_failures_are_all_preserved() {
    let result = combine_acceptance_results::<u8>(
        Ok(7),
        Err(Box::new(io::Error::other("synthetic-shutdown"))),
        Ok(vec!["acme.market-two".to_owned()]),
    );
    assert!(result.is_err(), "关闭失败不能被界面成功掩盖");

    let error = combine_acceptance_results::<u8>(
        Err(Box::new(io::Error::other("synthetic-ui"))),
        Err(Box::new(io::Error::other("synthetic-shutdown"))),
        Err(Box::new(io::Error::other("synthetic-pending"))),
    )
    .expect_err("三个阶段同时失败不能返回成功");
    let text = error.to_string();
    for expected in ["synthetic-ui", "synthetic-shutdown", "synthetic-pending"] {
        assert!(text.contains(expected), "多错误文本缺少 {expected}: {text}");
    }
    let failures = error
        .downcast_ref::<AcceptanceFailures>()
        .expect("必须保留类型化的多错误");
    assert_eq!(failures.failures.len(), 3);
    assert!(
        error
            .source()
            .is_some_and(|source| source.to_string().contains("synthetic-ui")),
        "主错误链必须保留最先发生的界面失败"
    );
}

/// Any single failure must return an error, while both results on the success path return as-is.
#[test]
fn acceptance_results_resolve_each_stage_independently() {
    assert_eq!(
        combine_acceptance_results::<u8>(Ok(3), Ok(()), Ok(vec!["id".to_owned()]))
            .expect("全部成功必须返回值"),
        (3, vec!["id".to_owned()])
    );
    assert!(
        combine_acceptance_results::<u8>(
            Err(Box::new(io::Error::other("ui-only"))),
            Ok(()),
            Ok(vec![])
        )
        .is_err()
    );
    assert!(
        combine_acceptance_results::<u8>(
            Ok(1),
            Err(Box::new(io::Error::other("close-only"))),
            Ok(vec![])
        )
        .is_err()
    );
    assert!(
        combine_acceptance_results::<u8>(
            Ok(1),
            Ok(()),
            Err(Box::new(io::Error::other("state-only")))
        )
        .is_err()
    );
}

/// Source save must hit config read-back, runtime source, and launcher-injected address together; any empty or mismatched one cannot pass.
#[test]
fn source_urls_require_config_runtime_and_fixture_to_agree() {
    let url = "http://127.0.0.1:41873/catalog.json";
    assert!(
        validate_source_urls(url, url, url).is_ok(),
        "三者一致时必须通过"
    );
    for (config, runtime, expected) in [
        ("", url, url),
        (url, "", url),
        (url, url, ""),
        ("http://127.0.0.1:41874/catalog.json", url, url),
        (url, "http://127.0.0.1:41874/catalog.json", url),
        (url, url, "http://127.0.0.1:41874/catalog.json"),
    ] {
        assert!(
            validate_source_urls(config, runtime, expected).is_err(),
            "来源不一致不能通过：config={config}, runtime={runtime}, expected={expected}"
        );
    }
}

/// Frame evidence must explicitly keep "structure validated, feature pixels and system composition not observed" and not upgrade to visual pass on exit.
#[test]
fn frame_evidence_keeps_unobserved_scope() {
    let evidence = frame_evidence();
    assert_eq!(evidence["source"], "gpui-render-to-image");
    assert_eq!(evidence["validation"], FRAME_VALIDATION);
    assert_eq!(evidence["featurePixelsChecked"], false);
    assert_eq!(evidence["systemComposition"], "not-observed");
    assert_eq!(ACCEPTANCE_MODE, "private-desktop-composition");
}

/// Unified list wait conditions accept only real booleans and integers; missing, mistyped, or unknown groups must return None,
/// avoiding treating unrendered group facts as default collapsed or default counts.
#[test]
fn unified_group_projection_rejects_missing_and_wrong_types() {
    let snapshot = json!({
        "page": {
            "groups": [
                {"kind": "builtin", "count": 4, "collapsed": true},
                {"kind": "pending", "count": 2, "collapsed": false},
                {"kind": "market", "count": 1, "collapsed": false},
            ]
        }
    });
    assert_eq!(group_count(&snapshot, "builtin"), Some(4));
    assert_eq!(group_count(&snapshot, "pending"), Some(2));
    assert_eq!(group_count(&snapshot, "market"), Some(1));
    assert_eq!(group_count(&snapshot, "installed"), None);
    assert_eq!(builtin_collapsed(&snapshot), Some(true));

    let wrong_types = json!({
        "page": {
            "groups": [
                {"kind": "builtin", "count": "4", "collapsed": "true"},
            ]
        }
    });
    assert_eq!(group_count(&wrong_types, "builtin"), None);
    assert_eq!(builtin_collapsed(&wrong_types), None);
    assert_eq!(builtin_collapsed(&json!({"page": {"groups": []}})), None);
    assert_eq!(builtin_collapsed(&json!({})), None);
}
