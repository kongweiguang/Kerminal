//! Architecture-gate regression cases for renamed dependencies and duplicate lock entries.
//!
//! @author kongweiguang

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde_json::json;

use super::{
    EXPECTED_WORKSPACE_PACKAGES, dependency_names, is_external_test_path,
    is_legacy_runtime_package, validate_forbidden_lock_packages, validate_internal_edges,
    validate_legacy_web_inputs, validate_locked_version, validate_source_test_policy,
    validate_ui_resource_sources, validate_workspace_package_set,
};

static NEXT_FIXTURE_ID: AtomicU64 = AtomicU64::new(0);

/// After completely removing WebView, `kerminal-ui` must not directly depend on cross-platform WebView or native child window APIs,
/// while keeping the `futures` executor utility dependency needed for Windows drag-and-drop.
#[test]
fn ui_rejects_webview_and_native_window_dependencies_but_allows_windows_futures() {
    let allowed = json!({
        "dependencies": [
            {"name": "futures", "target": "cfg(windows)", "features": ["executor"]},
            {"name": "windows-sys", "kind": "dev"}
        ]
    });
    let mut violations = Vec::new();
    super::validate_ui_webview_and_window_dependencies(&allowed, &mut violations);
    assert!(violations.is_empty());

    let forbidden = json!({
        "dependencies": [
            {"name": "wry"},
            {"name": "webview2-com", "target": "cfg(windows)"},
            {"name": "webkit2gtk"},
            {"name": "gtk"},
            {"name": "x11-dl"},
            {"name": "cairo-rs"},
            {"name": "objc2-web-kit"},
            {"name": "windows", "target": "cfg(windows)", "features": ["Win32_System_Com"]},
            {"name": "windows-sys", "target": "cfg(windows)", "features": ["Win32_Graphics_Gdi"]}
        ]
    });
    super::validate_ui_webview_and_window_dependencies(&forbidden, &mut violations);
    assert_eq!(violations.len(), 9);
}

/// Plugin protocols and dev tools must not link product implementations, and the host may only consume standalone protocols.
#[test]
fn plugin_sdk_and_product_dependency_directions_remain_separate() {
    for sdk in [
        "kerminal-plugin-protocol",
        "kerminal-plugin-sdk",
        "kerminal-plugin-cli",
    ] {
        let mut violations = Vec::new();
        validate_internal_edges(
            sdk,
            &BTreeSet::from(["kerminal-core".into()]),
            &mut violations,
        );
        assert!(!violations.is_empty(), "{sdk}");
    }
    let mut violations = Vec::new();
    validate_internal_edges(
        "kerminal-ui",
        &BTreeSet::from(["kerminal-plugin-cli".into()]),
        &mut violations,
    );
    assert!(!violations.is_empty());
    let mut violations = Vec::new();
    validate_internal_edges(
        "kerminal-core",
        &BTreeSet::from(["kerminal-plugin-protocol".into()]),
        &mut violations,
    );
    assert!(violations.is_empty());
}

/// Creates a parallel-safe temp sample directory for filesystem architecture rules, without extra test crates.
fn fixture_root(label: &str) -> PathBuf {
    let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "kerminal-architecture-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("fixture root should be created");
    path
}

/// Creates real files for path ownership and recursive scanning rule verification, avoiding testing string decisions only.
fn write_fixture(root: &Path, relative: &str, contents: &str) -> PathBuf {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().expect("fixture path should have a parent"))
        .expect("fixture parents should be created");
    fs::write(&path, contents).expect("fixture file should be written");
    path
}

/// Cargo package renames must preserve both the real package name and the local dependency key.
#[test]
fn dependency_names_include_package_and_rename_but_skip_dev_dependencies() {
    let package = json!({
        "dependencies": [
            { "name": "bssh-russh-sftp", "rename": "russh_sftp", "kind": "normal" },
            { "name": "justelnet-core", "rename": "telnet", "kind": null },
            { "name": "test-only-crate", "kind": "dev" }
        ]
    });

    let names = dependency_names(&package);

    assert_eq!(
        names,
        BTreeSet::from([
            "bssh-russh-sftp".to_owned(),
            "justelnet-core".to_owned(),
            "russh_sftp".to_owned(),
            "telnet".to_owned(),
        ])
    );
}

/// Verifies the package set gate rejects both missing packages and new unclassified packages.
#[test]
fn workspace_package_set_rejects_missing_and_unexpected_crates() {
    let exact = EXPECTED_WORKSPACE_PACKAGES
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<BTreeSet<_>>();
    let mut violations = Vec::new();
    validate_workspace_package_set(&exact, &mut violations);
    assert!(violations.is_empty());

    let mut expanded = exact.clone();
    expanded.insert("kerminal-unowned-addon".to_owned());
    validate_workspace_package_set(&expanded, &mut violations);
    assert!(
        violations.contains(&"unexpected workspace package: kerminal-unowned-addon".to_owned())
    );

    let mut reduced = exact;
    reduced.remove("xtask");
    let mut missing = Vec::new();
    validate_workspace_package_set(&reduced, &mut missing);
    assert!(missing.contains(&"missing workspace package: xtask".to_owned()));
}

/// UI may depend on CancellationToken's pure utility crate while Tokio runtime remains forbidden.
#[test]
fn ui_allows_tokio_util_but_rejects_tokio_runtime_dependency() {
    let mut violations = Vec::new();
    validate_internal_edges(
        "kerminal-ui",
        &BTreeSet::from(["tokio-util".to_owned()]),
        &mut violations,
    );
    assert!(violations.is_empty());

    validate_internal_edges(
        "kerminal-ui",
        &BTreeSet::from(["tokio".to_owned()]),
        &mut violations,
    );
    assert_eq!(
        violations,
        vec!["kerminal-ui has forbidden dependency tokio".to_owned()]
    );
}

/// Real package names remain blocked even when Cargo metadata reports a renamed dependency key.
#[test]
fn ui_rejects_actual_sftp_telnet_and_serial_package_names() {
    let deps = BTreeSet::from([
        "bssh-russh-sftp".to_owned(),
        "justelnet-core".to_owned(),
        "tokio-serial".to_owned(),
    ]);
    let mut violations = Vec::new();

    validate_internal_edges("kerminal-ui", &deps, &mut violations);

    assert_eq!(violations.len(), 3);
}

/// Verifies GPUI utility dependencies are allowed while blocking UI from directly pulling in resource SDKs.
#[test]
fn ui_rejects_direct_resource_sdks_but_keeps_gpui_and_pure_utilities() {
    let allowed = BTreeSet::from([
        "gpui-kit".to_owned(),
        "gpui".to_owned(),
        "tokio-util".to_owned(),
        "url".to_owned(),
    ]);
    let mut violations = Vec::new();
    validate_internal_edges("kerminal-ui", &allowed, &mut violations);
    assert!(violations.is_empty());

    let forbidden = BTreeSet::from([
        "dirs".to_owned(),
        "reqwest".to_owned(),
        "arboard".to_owned(),
    ]);
    validate_internal_edges("kerminal-ui", &forbidden, &mut violations);
    assert_eq!(violations.len(), forbidden.len());
}

/// Verifies only the desktop composition root may use the early-startup fatal error dialog, keeping the UI resource SDK ban effective.
#[test]
fn desktop_allows_only_the_startup_fatal_dialog_dependency() {
    let mut violations = Vec::new();
    validate_internal_edges(
        "kerminal-desktop",
        &BTreeSet::from(["rfd".to_owned()]),
        &mut violations,
    );
    assert!(violations.is_empty());

    validate_internal_edges(
        "kerminal-desktop",
        &BTreeSet::from(["rfd".to_owned(), "rusqlite".to_owned()]),
        &mut violations,
    );
    assert_eq!(
        violations,
        vec!["kerminal-desktop has forbidden dependency rusqlite".to_owned()]
    );

    let mut ui_violations = Vec::new();
    validate_internal_edges(
        "kerminal-ui",
        &BTreeSet::from(["rfd".to_owned()]),
        &mut ui_violations,
    );
    assert_eq!(
        ui_violations,
        vec!["kerminal-ui has forbidden dependency rfd".to_owned()]
    );
}

/// Verifies resource APIs are rejected while GPUI clipboard and plain address types still work normally.
#[test]
fn ui_source_gate_rejects_resource_apis_and_allows_framework_calls() {
    let root = fixture_root("ui-api");
    let manifest = write_fixture(&root, "Cargo.toml", "[package]\nname='kerminal-ui'\n");
    write_fixture(
        &root,
        "src/framework.rs",
        "// std::fs::write is only mentioned in this comment\nuse std::net::IpAddr;\nfn copy(window: &mut Window) { window.write_to_clipboard(item); }\n",
    );
    let package = json!({"manifest_path": manifest});
    let mut violations = Vec::new();
    validate_ui_resource_sources(&package, &mut violations);
    assert!(violations.is_empty());

    write_fixture(
        &root,
        "src/io.rs",
        "use tokio::process::Command;\nfn connect() { let _ = std::net::TcpStream::connect(\"localhost:1\"); }\n",
    );
    validate_ui_resource_sources(&package, &mut violations);
    assert_eq!(violations.len(), 2);
    assert!(
        violations
            .iter()
            .any(|line| line.contains("filesystem/process"))
    );
    assert!(
        violations
            .iter()
            .any(|line| line.contains("network socket"))
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies Cargo.lock no longer contains the old runtime stack while keeping the standalone Windows notification backend.
#[test]
fn legacy_runtime_lock_packages_are_rejected_with_one_platform_exception() {
    let lock: toml::Value = toml::from_str(
        r#"
[[package]]
name = "tauri"
version = "2.0.0"

[[package]]
name = "tauri-plugin-dialog"
version = "2.0.0"

[[package]]
name = "tauri-winrt-notification"
version = "0.8.1"

[[package]]
name = "react-dom"
version = "18.0.0"

[[package]]
name = "xterm-addon-fit"
version = "0.8.0"

[[package]]
name = "monaco-editor"
version = "0.50.0"
"#,
    )
    .expect("synthetic lockfile should be valid TOML");
    let packages = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .expect("synthetic lockfile should have package entries");
    let mut violations = Vec::new();

    validate_forbidden_lock_packages(packages, &mut violations);

    assert_eq!(violations.len(), 5);
    assert!(!is_legacy_runtime_package("tauri-winrt-notification"));
    assert!(is_legacy_runtime_package("tauri-plugin-dialog"));
}

/// Verifies the recursive product scan finds nested entries and excludes samples, supply chain and documentation resources.
#[test]
fn legacy_web_scan_is_recursive_and_keeps_non_product_assets() {
    let root = fixture_root("legacy-web");
    write_fixture(&root, "crates/kerminal-ui/src/nested/old.tsx", "export {};");
    write_fixture(&root, "tests/fixtures/package.json", "{}");
    write_fixture(&root, "vendor/gpui/src/example.ts", "export {};");
    write_fixture(&root, "docs/assets/example.html", "<main />");
    write_fixture(&root, "licenses/THIRD_PARTY_DEPENDENCIES.html", "<main />");
    write_fixture(&root, "target/old/index.html", "<main />");
    let mut violations = Vec::new();

    validate_legacy_web_inputs(&root, &mut violations);

    assert_eq!(violations.len(), 1);
    assert!(violations[0].contains("crates"));
    assert!(violations[0].contains("old.tsx"));
    let _ = fs::remove_dir_all(root);
}

/// After removing the legacy readback exemption, `.mjs` files in script directories must all be rejected by the legacy web entry check.
#[test]
fn legacy_web_scan_rejects_script_mjs_files() {
    let root = fixture_root("legacy-readback-decoder");
    write_fixture(
        &root,
        "scripts/acceptance/legacy-readback/legacy_workspace_readback.mjs",
        "export {};\n",
    );
    write_fixture(
        &root,
        "scripts/acceptance/legacy-readback/ordinary_entry.mjs",
        "export {};\n",
    );

    let mut violations = Vec::new();
    validate_legacy_web_inputs(&root, &mut violations);

    assert_eq!(violations.len(), 2);
    assert!(
        violations
            .iter()
            .any(|line| line.contains("ordinary_entry.mjs"))
    );
    assert!(
        violations
            .iter()
            .any(|line| line.contains("legacy_workspace_readback.mjs"))
    );

    let _ = fs::remove_dir_all(root);
}

/// Verifies plain imports and restricted re-exports of external tests work, while function and platform-gated test macros are still rejected.
#[test]
fn source_test_gate_rejects_inline_helpers_and_tokio_tests() {
    let root = fixture_root("test-policy");
    let source = write_fixture(&root, "src/lib.rs", "");
    write_fixture(&root, "tests/unit/cases.rs", "");
    assert!(is_external_test_path(
        &root,
        &source,
        "../tests/unit/cases.rs"
    ));
    assert!(!is_external_test_path(&root, &source, "../src/lib.rs"));

    let valid_module = "#[cfg(test)]\n#[path = \"../tests/unit/cases.rs\"]\nmod tests;\n#[cfg(not(test))]\nfn product_code() {}\n#[cfg(test)]\nuse crate::PrivateType;\n#[cfg(test)]\npub(crate) use crate::PrivateType as TestType;\n#[cfg(test)]\npub(super) use crate::OtherType;\n";
    let mut violations = Vec::new();
    validate_source_test_policy("fixture", &root, &source, valid_module, &mut violations);
    assert!(violations.is_empty());

    let invalid_items = "#[cfg(test)]\npub(crate) fn helper() {}\n#[cfg(windows)]\n#[tokio::test]\nasync fn async_case() {}\n#[cfg(test)]\nmod inline { fn body() {} }\n";
    validate_source_test_policy("fixture", &root, &source, invalid_items, &mut violations);
    assert_eq!(violations.len(), 3);
    assert!(
        violations
            .iter()
            .any(|line| line.contains("test-only source item"))
    );
    assert!(
        violations
            .iter()
            .any(|line| line.contains("inline test function"))
    );
    assert!(
        violations
            .iter()
            .any(|line| line.contains("src may keep only"))
    );
    let _ = fs::remove_dir_all(root);
}

/// Distinguishes test-only items from cross-platform parsers still usable for target platform production builds.
#[test]
fn source_test_gate_allows_platform_items_also_built_for_tests() {
    let root = fixture_root("test-platform-cfg");
    let source = write_fixture(&root, "src/lib.rs", "");
    let production_items = "#[cfg(any(target_os = \"windows\", test))]\nfn windows_parser() {}\n#[cfg(all(any(test, target_os = \"linux\"), not(target_os = \"windows\")))]\nfn linux_parser() {}\n#[cfg(not(test))]\nfn product_code() {}\n";
    let mut violations = Vec::new();

    validate_source_test_policy("fixture", &root, &source, production_items, &mut violations);

    assert!(violations.is_empty());
    let _ = fs::remove_dir_all(root);
}

/// Continues rejecting implementation items in composite attributes that can only be enabled in test builds.
#[test]
fn source_test_gate_rejects_nested_test_only_cfg_items() {
    let root = fixture_root("test-nested-cfg");
    let source = write_fixture(&root, "src/lib.rs", "");
    let test_only_items = "#[cfg(test)]\nfn unit_helper() {}\n#[cfg(all(test, target_os = \"windows\"))]\nfn windows_test_helper() {}\n#[cfg(any(all(test, target_os = \"windows\"), all(test, target_os = \"linux\")))]\nfn portable_test_helper() {}\n#[cfg(not(any(not(test), target_os = \"windows\")))]\nfn nested_not_test_helper() {}\n";
    let mut violations = Vec::new();

    validate_source_test_policy("fixture", &root, &source, test_only_items, &mut violations);

    assert_eq!(violations.len(), 4);
    assert!(
        violations
            .iter()
            .all(|line| line.contains("test-only source item"))
    );
    let _ = fs::remove_dir_all(root);
}

/// Verifies external module paths must really fall inside the current crate's tests subtree.
#[test]
fn source_test_gate_rejects_external_module_paths_outside_tests() {
    let root = fixture_root("test-path");
    let source = write_fixture(&root, "src/lib.rs", "");
    write_fixture(&root, "src/test_impl.rs", "");
    let mut violations = Vec::new();

    validate_source_test_policy(
        "fixture",
        &root,
        &source,
        "#[cfg(test)]\n#[path = \"test_impl.rs\"]\nmod tests;\n",
        &mut violations,
    );

    assert_eq!(violations.len(), 1);
    let _ = fs::remove_dir_all(root);
}

/// Ensures role-grouped subsystem crates remain isolated from UI/MCP/desktop and cannot be imported by UI, MCP, or kernel layers.
///
/// @author kongweiguang
#[test]
fn role_based_subsystem_boundaries_isolate_ui_mcp_and_kernel() {
    for subsystem in super::SUBSYSTEM_PACKAGES {
        let mut violations = Vec::new();
        validate_internal_edges(
            subsystem,
            &BTreeSet::from(["kerminal-ui".into(), "gpui".into(), "rmcp".into()]),
            &mut violations,
        );
        assert_eq!(violations.len(), 3, "{subsystem}: {violations:?}");

        let mut ui_violations = Vec::new();
        validate_internal_edges(
            "kerminal-ui",
            &BTreeSet::from([(*subsystem).into()]),
            &mut ui_violations,
        );
        assert!(
            ui_violations.contains(&format!("kerminal-ui has forbidden dependency {subsystem}")),
            "{ui_violations:?}"
        );

        let mut core_violations = Vec::new();
        validate_internal_edges(
            "kerminal-core",
            &BTreeSet::from([(*subsystem).into()]),
            &mut core_violations,
        );
        assert!(
            core_violations.contains(&format!(
                "kerminal-core has forbidden dependency {subsystem}"
            )),
            "{core_violations:?}"
        );
    }

    let mut terminal_violations = Vec::new();
    validate_internal_edges(
        "kerminal-terminal",
        &BTreeSet::from(["kerminal-core".into()]),
        &mut terminal_violations,
    );
    assert_eq!(
        terminal_violations,
        vec!["kerminal-terminal has forbidden dependency kerminal-core".to_owned()]
    );

    let mut storage_violations = Vec::new();
    validate_internal_edges(
        "kerminal-storage",
        &BTreeSet::from(["kerminal-session".into(), "kerminal-plugin-host".into()]),
        &mut storage_violations,
    );
    assert_eq!(
        storage_violations,
        vec![
            "kerminal-storage has forbidden dependency kerminal-plugin-host".to_owned(),
            "kerminal-storage has forbidden dependency kerminal-session".to_owned(),
        ]
    );

    let mut session_violations = Vec::new();
    validate_internal_edges(
        "kerminal-session",
        &BTreeSet::from(["kerminal-platform".into(), "kerminal-rdp".into()]),
        &mut session_violations,
    );
    assert_eq!(
        session_violations,
        vec![
            "kerminal-session has forbidden dependency kerminal-platform".to_owned(),
            "kerminal-session has forbidden dependency kerminal-rdp".to_owned(),
        ]
    );

    let mut mcp_bin_allowed = Vec::new();
    validate_internal_edges(
        "kerminal-mcp-bin",
        &BTreeSet::from([
            "kerminal-storage".into(),
            "kerminal-session".into(),
            "kerminal-files".into(),
            "kerminal-ops".into(),
            "kerminal-plugin-host".into(),
            "kerminal-mcp".into(),
        ]),
        &mut mcp_bin_allowed,
    );
    assert!(mcp_bin_allowed.is_empty());

    let mut mcp_bin_forbidden = Vec::new();
    validate_internal_edges(
        "kerminal-mcp-bin",
        &BTreeSet::from([
            "gpui".into(),
            "kerminal-ui".into(),
            "kerminal-desktop".into(),
            "kerminal-rdp".into(),
            "kerminal-agent".into(),
            "kerminal-platform".into(),
            "rfd".into(),
        ]),
        &mut mcp_bin_forbidden,
    );
    assert_eq!(mcp_bin_forbidden.len(), 7);
}

/// Ensures role arrays stay aligned with EXPECTED_WORKSPACE_PACKAGES without omitting any product package.
///
/// @author kongweiguang
#[test]
fn workspace_role_groups_match_expected_packages() {
    for name in EXPECTED_WORKSPACE_PACKAGES {
        assert!(
            super::is_product_package(name),
            "{name} must belong to a declared role group"
        );
    }
}

/// Version equality alone is insufficient when Cargo resolves a package from two distinct sources.
#[test]
fn duplicate_same_version_lock_entries_are_rejected() {
    let lock: toml::Value = toml::from_str(
        r#"
[[package]]
name = "gpui-kit"
version = "1.2.0"
source = "registry+one"

[[package]]
name = "gpui-kit"
version = "1.2.0"
source = "git+two"
"#,
    )
    .expect("synthetic lockfile should be valid TOML");
    let packages = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .expect("synthetic lockfile should have package entries");
    let mut violations = Vec::new();

    validate_locked_version(packages, "gpui-kit", "1.2.0", &mut violations);

    assert_eq!(violations.len(), 1);
}
