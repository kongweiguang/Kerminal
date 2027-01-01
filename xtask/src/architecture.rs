//! Workspace dependency direction checks, preventing the modular monolith from degrading into mutually referencing service layers.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use regex::Regex;
use serde_json::Value;

type CheckResult<T> = Result<T, Box<dyn Error>>;

const KERNEL_PACKAGES: &[&str] = &[
    "kerminal-domain",
    "kerminal-application",
    "kerminal-terminal",
];

const SUBSYSTEM_PACKAGES: &[&str] = &[
    "kerminal-agent",
    "kerminal-files",
    "kerminal-ops",
    "kerminal-platform",
    "kerminal-plugin-host",
    "kerminal-rdp",
    "kerminal-session",
    "kerminal-storage",
];

const SHELL_PACKAGES: &[&str] = &["kerminal-ui", "kerminal-mcp"];

const COMPOSITION_PACKAGES: &[&str] = &["kerminal-desktop", "kerminal-mcp-bin"];

const XTASK_PACKAGE: &str = "xtask";

const EXPECTED_WORKSPACE_PACKAGES: [&str; 16] = [
    "kerminal-domain",
    "kerminal-application",
    "kerminal-terminal",
    "kerminal-agent",
    "kerminal-files",
    "kerminal-ops",
    "kerminal-platform",
    "kerminal-plugin-host",
    "kerminal-rdp",
    "kerminal-session",
    "kerminal-storage",
    "kerminal-ui",
    "kerminal-mcp",
    "kerminal-mcp-bin",
    "kerminal-desktop",
    "xtask",
];

/// Returns whether a package belongs to the backend vertical subsystem role.
///
/// @author kongweiguang
fn is_subsystem_package(name: &str) -> bool {
    SUBSYSTEM_PACKAGES.contains(&name)
}

/// Returns whether a package belongs to the product workspace set (excluding SDK crates).
///
/// @author kongweiguang
fn is_product_package(name: &str) -> bool {
    KERNEL_PACKAGES.contains(&name)
        || SUBSYSTEM_PACKAGES.contains(&name)
        || SHELL_PACKAGES.contains(&name)
        || COMPOSITION_PACKAGES.contains(&name)
        || name == XTASK_PACKAGE
}

const SDK_WORKSPACE_PACKAGES: &[&str] = &[
    "kerminal-plugin-protocol",
    "kerminal-plugin-sdk",
    "kerminal-plugin-cli",
];

const UI_FORBIDDEN_RESOURCE_DEPENDENCIES: &[&str] = &[
    "arboard",
    "axum",
    "clipboard-rs",
    "copypasta",
    "diesel",
    "directories",
    "dirs",
    "fast-socks5",
    "hyper",
    "keyring",
    "libc",
    "mio",
    "monaco-editor",
    "notify-debouncer-full",
    "notify",
    "notify-rust",
    "open",
    "portable-pty",
    "process-wrap",
    "react",
    "react-dom",
    "reqwest",
    "rmcp",
    "rusqlite",
    "russh",
    "russh_sftp",
    "rfd",
    "serialport",
    "single-application",
    "sqlx",
    "telnet",
    "tokio",
    "toml",
    "toml_edit",
    "ureq",
    "xterm",
    "xterm-addon-fit",
    "xterm-addon-web-links",
];

const COMPOSITION_ROOT_ALLOWED_DEPENDENCIES: &[(&str, &str)] = &[("kerminal-desktop", "rfd")];

const LEGACY_WEB_SOURCE_EXTENSIONS: &[&str] = &[
    "cjs", "css", "html", "js", "jsx", "mjs", "svelte", "ts", "tsx", "vue",
];

const LEGACY_WEB_FILENAMES: &[&str] = &[
    "angular.json",
    "bun.lock",
    "bun.lockb",
    "index.html",
    "package-lock.json",
    "package.json",
    "pnpm-lock.yaml",
    "yarn.lock",
];

/// Reads Cargo metadata and verifies the fixed DDD package boundaries and toolchain contract.
pub fn check(root: &Path) -> CheckResult<()> {
    let output = Command::new("cargo")
        .current_dir(root)
        .args(["metadata", "--locked", "--format-version", "1", "--no-deps"])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    let metadata: Value = serde_json::from_slice(&output.stdout)?;
    let packages = index_packages(&metadata)?;
    let violations = validate_packages(root, &packages);
    let mut violations = violations;
    validate_lock_graph(root, &mut violations);
    if violations.is_empty() {
        println!(
            "architecture boundaries: OK ({} workspace packages)",
            packages.len()
        );
        Ok(())
    } else {
        Err(violations.join("\n").into())
    }
}

/// Converts Cargo metadata into a view indexed by package name, so later boundary rules do not depend on package array order.
fn index_packages(metadata: &Value) -> CheckResult<BTreeMap<String, Value>> {
    let packages = metadata
        .get("packages")
        .and_then(Value::as_array)
        .ok_or("cargo metadata did not return a package array")?;
    let mut indexed = BTreeMap::new();
    for package in packages {
        let name = package
            .get("name")
            .and_then(Value::as_str)
            .ok_or("cargo metadata package has no name")?;
        indexed.insert(name.to_owned(), package.clone());
    }
    Ok(indexed)
}

/// Pins layering boundaries with an exact workspace set, avoiding new packages bypassing existing dependency rules.
fn validate_packages(root: &Path, packages: &BTreeMap<String, Value>) -> Vec<String> {
    let mut violations = Vec::new();
    let package_names = packages.keys().cloned().collect::<BTreeSet<_>>();
    validate_workspace_package_set(&package_names, &mut violations);

    for package in packages.values() {
        let Some(name) = package.get("name").and_then(Value::as_str) else {
            continue;
        };
        if package.get("edition").and_then(Value::as_str) != Some("2024") {
            violations.push(format!("{name} must use Rust edition 2024"));
        }
        if package.get("rust_version").and_then(Value::as_str) != Some("1.100") {
            violations.push(format!("{name} must declare rust-version = 1.100"));
        }

        let deps = dependency_names(package);
        if deps
            .iter()
            .any(|dependency| dependency.starts_with("tauri"))
        {
            violations.push(format!("{name} must not depend on Tauri: {deps:?}"));
        }
        validate_internal_edges(name, &deps, &mut violations);
        validate_version_pins(name, package, &mut violations);
        validate_external_tests(name, package, &mut violations);
        if name == "kerminal-ui" {
            validate_ui_webview_and_window_dependencies(package, &mut violations);
            validate_ui_resource_sources(package, &mut violations);
        }
    }

    validate_legacy_web_inputs(root, &mut violations);
    violations
}

const UI_FORBIDDEN_WEBVIEW_WINDOW_DEPENDENCIES: &[&str] = &[
    "wry",
    "webview2-com",
    "webkit2gtk",
    "gtk",
    "x11-dl",
    "cairo-rs",
    "objc2-web-kit",
    "windows",
    "windows-sys",
];

/// The GPUI native UI no longer embeds a WebView; forbid `kerminal-ui` from directly pulling in cross-platform WebView or native child window APIs;
/// Windows drag-and-drop still relies on futures' local executor feature, so pure async utility dependencies stay allowed.
fn validate_ui_webview_and_window_dependencies(package: &Value, violations: &mut Vec<String>) {
    for dependency in package
        .get("dependencies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if dependency.get("kind").and_then(Value::as_str) == Some("dev") {
            continue;
        }
        let names = [
            dependency.get("name").and_then(Value::as_str),
            dependency.get("rename").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten();
        for dep_name in names {
            if UI_FORBIDDEN_WEBVIEW_WINDOW_DEPENDENCIES.contains(&dep_name) {
                violations.push(format!(
                    "kerminal-ui has forbidden WebView or native window dependency {dep_name}"
                ));
                break;
            }
        }
    }
}

/// The product set stays fixed via role groups; the SDK joins by stage but may only use reviewed standalone utility package names.
fn validate_workspace_package_set(names: &BTreeSet<String>, violations: &mut Vec<String>) {
    let expected = EXPECTED_WORKSPACE_PACKAGES
        .iter()
        .copied()
        .filter(|name| is_product_package(name))
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    for missing in expected.difference(names) {
        violations.push(format!("missing workspace package: {missing}"));
    }
    for unexpected in names.difference(&expected) {
        if !SDK_WORKSPACE_PACKAGES.contains(&unexpected.as_str()) {
            violations.push(format!("unexpected workspace package: {unexpected}"));
        }
    }
}

/// Scans product inputs, rejecting any legacy Tauri/React or old web frontend build entry from flowing back.
fn validate_legacy_web_inputs(root: &Path, violations: &mut Vec<String>) {
    for legacy_path in [
        "src",
        "src-tauri",
        ".github/workflows/quality.yml",
        ".github/workflows/release.yml",
    ] {
        if root.join(legacy_path).exists() {
            violations.push(format!(
                "legacy Tauri/React build input remains: {legacy_path}"
            ));
        }
    }

    let mut candidates = Vec::new();
    if let Err(error) = collect_legacy_web_inputs(root, &mut candidates) {
        violations.push(format!("cannot inspect legacy web inputs: {error}"));
        return;
    }
    for candidate in candidates {
        violations.push(format!(
            "legacy web build input remains: {}",
            candidate.strip_prefix(root).unwrap_or(&candidate).display()
        ));
    }
}

/// Legacy web frontends remain forbidden from flowing back; standalone SDK scripts and pages are out-of-process plugin resources.
fn collect_legacy_web_inputs(directory: &Path, found: &mut Vec<PathBuf>) -> std::io::Result<()> {
    const EXCLUDED_DIRECTORIES: &[&str] = &[
        ".agents",
        ".codegraph",
        ".git",
        // .local is ignored by .gitignore's *.local and is a local temp directory absent from CI checkouts;
        // the scanner should only check product inputs that enter the repository.
        ".local",
        ".updeng",
        ".next",
        "__tests__",
        "coverage",
        "dist",
        "docs",
        "documentation",
        "fixtures",
        "license",
        "licenses",
        "node_modules",
        "resources",
        "target",
        "test",
        "tests",
        "third-party",
        "third_party",
        "thirdparty",
        "vendor",
        "sdk",
    ];

    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            let directory_name = entry.file_name();
            if directory_name.to_str().is_some_and(|name| {
                EXCLUDED_DIRECTORIES
                    .iter()
                    .any(|excluded| name.eq_ignore_ascii_case(excluded))
            }) {
                continue;
            }
            collect_legacy_web_inputs(&path, found)?;
        } else if kind.is_file() && is_legacy_web_input(&path) {
            found.push(path);
        }
    }
    Ok(())
}

/// Uses explicit legacy frontend entry names and language extensions, avoiding fragile whole-repository word searches.
fn is_legacy_web_input(path: &Path) -> bool {
    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let file_name = file_name.to_ascii_lowercase();
    if LEGACY_WEB_FILENAMES.contains(&file_name.as_str())
        || [
            "next.config.",
            "postcss.config.",
            "tailwind.config.",
            "vite.config.",
            "webpack.config.",
        ]
        .iter()
        .any(|prefix| file_name.starts_with(prefix))
        || file_name.starts_with("tsconfig") && file_name.ends_with(".json")
    {
        return true;
    }
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            LEGACY_WEB_SOURCE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
        })
}

/// Checks that sources only reference crate external test files, avoiding test implementations entering product module trees.
fn validate_external_tests(name: &str, package: &Value, violations: &mut Vec<String>) {
    let Some(manifest) = package.get("manifest_path").and_then(Value::as_str) else {
        return;
    };
    let Some(package_root) = Path::new(manifest).parent() else {
        return;
    };
    let source_root = package_root.join("src");
    if !source_root.is_dir() {
        return;
    }

    let mut sources = Vec::new();
    if let Err(error) = collect_rust_sources(&source_root, &mut sources) {
        violations.push(format!("cannot inspect {name} source tree: {error}"));
        return;
    }

    for source in sources {
        match fs::read_to_string(&source) {
            Ok(contents) => {
                validate_source_test_policy(name, package_root, &source, &contents, violations)
            }
            Err(error) => violations.push(format!("cannot read {}: {error}", source.display())),
        }
    }
}

/// Uses syntax-anchored attribute checks to distinguish imports from implementations of external tests; restricted re-exports likewise carry no test behavior.
/// Also verifies path really falls under tests/, without relaxing test function and state boundaries for import visibility.
fn validate_source_test_policy(
    package_name: &str,
    package_root: &Path,
    source: &Path,
    contents: &str,
    violations: &mut Vec<String>,
) {
    let test_attribute =
        Regex::new(r#"^\s*#\s*\[\s*(?:test\s*\]|tokio\s*::\s*test(?:\s*\(|\s*\]))"#)
            .expect("static test attribute expression is valid");
    let cfg_attribute = Regex::new(r#"^\s*#\s*\[\s*cfg\s*\((?P<expr>[^]]*)\)\s*\]\s*$"#)
        .expect("static cfg attribute expression is valid");
    let path_attribute = Regex::new(r##"^\s*#\s*\[\s*path\s*=\s*"([^"]+)"\s*\]\s*$"##)
        .expect("static path attribute expression is valid");
    let module_declaration =
        Regex::new(r"^(?:pub(?:\([^)]*\))?\s+)?mod\s+[A-Za-z_][A-Za-z0-9_]*\s*;")
            .expect("static external module expression is valid");
    let import_declaration =
        Regex::new(r"^(?:pub(?:\([^)]*\))?\s+)?use\s+").expect("static import expression is valid");
    let lines = contents.lines().collect::<Vec<_>>();

    for (index, line) in lines.iter().enumerate() {
        if test_attribute.is_match(line) {
            violations.push(format!(
                "{package_name} contains inline test function in {}:{}; move the implementation under tests/",
                source.display(),
                index + 1
            ));
        }

        let Some(captures) = cfg_attribute.captures(line) else {
            continue;
        };
        let expression = captures.name("expr").map_or("", |value| value.as_str());
        if !cfg_expression_is_test_only(expression) {
            continue;
        }

        if next_test_module_path(&lines, index, &path_attribute, &module_declaration).is_some_and(
            |path| {
                path.as_deref().is_some_and(|relative_path| {
                    is_external_test_path(package_root, source, relative_path)
                })
            },
        ) {
            continue;
        }

        // cfg(test) use only prepares the external test build environment and contains no test behavior or product state.
        if next_attribute_item(&lines, index).is_some_and(|item| import_declaration.is_match(item))
        {
            continue;
        }

        violations.push(format!(
            "{package_name} contains test-only source item in {}:{}; src may keep only a #[cfg(test)] module path under tests/",
            source.display(),
            index + 1
        ));
    }
}

/// Rejects only items that cannot be enabled when `test = false`, avoiding false positives for test builds of cross-platform production parsers.
fn cfg_expression_is_test_only(expression: &str) -> bool {
    cfg_expression_without_test(expression) == Some(false)
}

/// Pins `test` to false and keeps other cfg conditions unknown to decide whether a production build path remains.
/// Returns `None` on incomplete parsing, letting the scanner treat it as possibly having a production path without misjudgment.
///
/// @author kongweiguang
fn cfg_expression_without_test(expression: &str) -> Option<bool> {
    let expression = expression.trim();
    if expression == "test" {
        return Some(false);
    }
    let open = expression.find('(')?;
    if !expression.ends_with(')') {
        return None;
    }
    let operator = expression[..open].trim();
    let inner = &expression[open + 1..expression.len() - 1];
    let values = split_cfg_arguments(inner)
        .into_iter()
        .map(cfg_expression_without_test)
        .collect::<Vec<_>>();
    match operator {
        "all" if values.contains(&Some(false)) => Some(false),
        "all" if values.iter().all(|value| *value == Some(true)) => Some(true),
        "all" => None,
        "any" if values.contains(&Some(true)) => Some(true),
        "any" if values.iter().all(|value| *value == Some(false)) => Some(false),
        "any" => None,
        "not" if values.len() == 1 => values[0].map(|value| !value),
        // Unknown combinations are treated as possibly containing production paths, preventing the scanner from misjudging content as test-only implementation.
        _ => None,
    }
}

/// Splits the top-level arguments of a Rust cfg expression, only to recognize the test predicate, without interpreting other platform conditions.
fn split_cfg_arguments(expression: &str) -> Vec<&str> {
    let mut arguments = Vec::new();
    let mut depth = 0_u32;
    let mut start = 0;
    for (index, character) in expression.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                arguments.push(expression[start..index].trim());
                start = index + character.len_utf8();
            }
            _ => {}
        }
    }
    let tail = expression[start..].trim();
    if !tail.is_empty() {
        arguments.push(tail);
    }
    arguments
}

/// Reads the external module declaration and its path immediately following cfg(test); a default src submodule without a literal path is non-compliant.
fn next_test_module_path(
    lines: &[&str],
    cfg_index: usize,
    path_attribute: &Regex,
    module_declaration: &Regex,
) -> Option<Option<String>> {
    let mut path = None;
    for line in lines.iter().skip(cfg_index + 1) {
        let item = line.trim();
        if item.is_empty() || item.starts_with("//") || item.starts_with("///") {
            continue;
        }
        if item.starts_with("#[") {
            if let Some(captures) = path_attribute.captures(item) {
                path = captures.get(1).map(|value| value.as_str().to_owned());
            }
            continue;
        }
        return module_declaration.is_match(item).then_some(path);
    }
    None
}

/// Parses the external test path and requires the file to really exist inside the current crate's tests/ subtree.
fn is_external_test_path(package_root: &Path, source: &Path, relative_path: &str) -> bool {
    let Some(tests_root) = package_root.join("tests").canonicalize().ok() else {
        return false;
    };
    let Some(target) = source
        .parent()
        .map(|parent| parent.join(relative_path))
        .and_then(|path| path.canonicalize().ok())
    else {
        return false;
    };
    target.is_file() && target.starts_with(tests_root)
}

/// Finds the next item to judge whether cfg(test) is a pure import or actual test-only implementation.
fn next_attribute_item<'a>(lines: &'a [&'a str], cfg_index: usize) -> Option<&'a str> {
    lines.iter().skip(cfg_index + 1).find_map(|line| {
        let item = line.trim();
        (!item.is_empty() && !item.starts_with('#') && !item.starts_with("//")).then_some(item)
    })
}

/// Collects the crate's Rust source files, recursively handling module directories split by business responsibility.
fn collect_rust_sources(directory: &Path, sources: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_rust_sources(&path, sources)?;
        } else if kind.is_file() && path.extension().is_some_and(|extension| extension == "rs") {
            sources.push(path);
        }
    }
    Ok(())
}

/// UI obtains resources through application interfaces; framework window, focus, clipboard and plain address values are still used normally by UI.
fn validate_ui_resource_sources(package: &Value, violations: &mut Vec<String>) {
    let Some(manifest) = package.get("manifest_path").and_then(Value::as_str) else {
        return;
    };
    let Some(package_root) = Path::new(manifest).parent() else {
        return;
    };
    let source_root = package_root.join("src");
    if !source_root.is_dir() {
        return;
    }

    let patterns = [
        (
            Regex::new(r"\b(?:std|tokio)::(?:fs|process)(?:::|\b)")
                .expect("static filesystem/process API expression is valid"),
            "filesystem/process",
        ),
        (
            Regex::new(
                r"\b(?:std|tokio)::net::(?:TcpStream|TcpListener|UdpSocket|UnixStream|UnixListener)\b",
            )
            .expect("static socket API expression is valid"),
            "network socket",
        ),
        (
            Regex::new(
                r"\buse\s+(?:std|tokio)::net::\s*\{[^}]*\b(?:TcpStream|TcpListener|UdpSocket|UnixStream|UnixListener)\b",
            )
            .expect("static grouped socket import expression is valid"),
            "network socket",
        ),
        (
            Regex::new(r"(?s)\buse\s+(?:std|tokio)::\s*\{[^;]*\b(?:fs|process)\b[^;]*;")
                .expect("static grouped resource import expression is valid"),
            "filesystem/process",
        ),
        (
            Regex::new(
                r"(?s)\buse\s+(?:std|tokio)::\s*\{[^;]*\bnet\s*::\s*\{[^}]*\b(?:TcpStream|TcpListener|UdpSocket|UnixStream|UnixListener)\b[^}]*\}[^;]*;",
            )
            .expect("static nested socket import expression is valid"),
            "network socket",
        ),
    ];
    let mut sources = Vec::new();
    if let Err(error) = collect_rust_sources(&source_root, &mut sources) {
        violations.push(format!("cannot inspect UI source tree: {error}"));
        return;
    }

    for source in sources {
        let contents = match fs::read_to_string(&source) {
            Ok(contents) => contents,
            Err(error) => {
                violations.push(format!("cannot read {}: {error}", source.display()));
                continue;
            }
        };
        let code = contents
            .lines()
            .map(|line| {
                let line = line.trim_start();
                if line.starts_with("//") || line.starts_with('*') {
                    ""
                } else {
                    line.split_once("//").map_or(line, |(code, _)| code)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        for (pattern, category) in &patterns {
            if let Some(found) = pattern.find(&code) {
                let line_number = code[..found.start()]
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count()
                    + 1;
                violations.push(format!(
                    "kerminal-ui source directly uses {category} API in {}:{}; route resource access through application",
                    source.display(),
                    line_number
                ));
            }
        }
    }
}

/// Records both the Cargo actual package name and dependency key, avoiding package rename bypassing layering bans.
fn dependency_names(package: &Value) -> BTreeSet<String> {
    package
        .get("dependencies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|dependency| {
            dependency.get("kind").is_none_or(Value::is_null)
                || dependency.get("kind").and_then(Value::as_str) == Some("normal")
        })
        .flat_map(|dependency| {
            [
                dependency.get("name").and_then(Value::as_str),
                dependency.get("rename").and_then(Value::as_str),
            ]
            .into_iter()
            .flatten()
            .map(str::to_owned)
        })
        .collect()
}

/// Recognizes both the repository's current alias and the real third-party package names in Cargo metadata.
fn contains_forbidden_dependency(deps: &BTreeSet<String>, dependency: &str) -> bool {
    match dependency {
        "russh_sftp" => deps.contains("russh_sftp") || deps.contains("bssh-russh-sftp"),
        "telnet" => deps.contains("telnet") || deps.contains("justelnet-core"),
        "serialport" => deps.contains("serialport") || deps.contains("tokio-serial"),
        _ => deps.contains(dependency),
    }
}

/// Keeps the fatal error dialog dependency before launching GPUI only for the desktop composition root, without relaxing UI resource boundaries.
fn is_explicit_composition_root_dependency_allowed(package: &str, dependency: &str) -> bool {
    COMPOSITION_ROOT_ALLOWED_DEPENDENCIES.contains(&(package, dependency))
}

/// SDK and products share only protocol contracts, preventing tool implementations from coupling back into host services or UI.
/// Existing DDD boundaries still cover product dependencies; the SDK cannot bypass product package-name checks by renaming.
fn validate_internal_edges(name: &str, deps: &BTreeSet<String>, violations: &mut Vec<String>) {
    if SDK_WORKSPACE_PACKAGES.contains(&name) {
        for dependency in EXPECTED_WORKSPACE_PACKAGES {
            if deps.contains(dependency) {
                violations.push(format!(
                    "{name} must not depend on product package {dependency}"
                ));
            }
        }
    } else {
        for dependency in SDK_WORKSPACE_PACKAGES {
            if *dependency != "kerminal-plugin-protocol" && deps.contains(*dependency) {
                violations.push(format!(
                    "{name} may only depend on sdk/protocol, not {dependency}"
                ));
            }
        }
    }
    if is_subsystem_package(name) {
        let mut forbidden = vec![
            "kerminal-ui",
            "kerminal-mcp",
            "kerminal-desktop",
            "gpui",
            "gpui_platform",
            "gpui-kit",
            "gpui-pre",
            "gpui-pre-platform",
            "rmcp",
            "axum",
        ];
        // The storage foundation sits at the bottom of Layer 1 and must not pull in higher vertical subsystems.
        if name == "kerminal-storage" {
            forbidden.extend_from_slice(&[
                "kerminal-agent",
                "kerminal-files",
                "kerminal-ops",
                "kerminal-platform",
                "kerminal-plugin-host",
                "kerminal-rdp",
                "kerminal-session",
            ]);
        }
        // Session, files, ops, and plugin-host are shared with headless MCP and must never pull in desktop-only platform/rdp/agent crates.
        if matches!(
            name,
            "kerminal-session" | "kerminal-files" | "kerminal-ops" | "kerminal-plugin-host"
        ) {
            forbidden.extend_from_slice(&["kerminal-platform", "kerminal-rdp", "kerminal-agent"]);
        }
        for dependency in forbidden {
            if contains_forbidden_dependency(deps, dependency)
                && !is_explicit_composition_root_dependency_allowed(name, dependency)
            {
                violations.push(format!("{name} has forbidden dependency {dependency}"));
            }
        }
        return;
    }

    let mut dynamic_forbidden: Vec<&str> = Vec::new();
    let forbidden = match name {
        "kerminal-domain" => {
            dynamic_forbidden.extend_from_slice(SUBSYSTEM_PACKAGES);
            dynamic_forbidden.extend_from_slice(&[
                "kerminal-application",
                "kerminal-terminal",
                "kerminal-ui",
                "kerminal-mcp",
                "kerminal-desktop",
                "async-trait",
                "tokio",
                "tokio-util",
                "gpui",
                "gpui_platform",
                "gpui-kit",
                "gpui-pre",
                "gpui-pre-platform",
                "portable-pty",
                "russh",
                "russh_sftp",
                "rusqlite",
                "keyring",
                "serialport",
                "telnet",
                "axum",
                "rfd",
                "single-application",
            ]);
            dynamic_forbidden.as_slice()
        }
        "kerminal-application" => {
            dynamic_forbidden.extend_from_slice(SUBSYSTEM_PACKAGES);
            dynamic_forbidden.extend_from_slice(&[
                "kerminal-ui",
                "kerminal-mcp",
                "kerminal-desktop",
                "gpui",
                "gpui_platform",
                "gpui-kit",
                "gpui-pre",
                "gpui-pre-platform",
                "portable-pty",
                "russh",
                "russh_sftp",
                "rusqlite",
                "keyring",
                "serialport",
                "telnet",
                "axum",
                "rfd",
                "single-application",
            ]);
            dynamic_forbidden.as_slice()
        }
        "kerminal-terminal" => {
            dynamic_forbidden.extend_from_slice(SUBSYSTEM_PACKAGES);
            dynamic_forbidden.extend_from_slice(&[
                "kerminal-application",
                "kerminal-ui",
                "kerminal-mcp",
                "kerminal-desktop",
                "portable-pty",
                "tokio",
                "tokio-util",
                "gpui",
                "gpui_platform",
                "gpui-kit",
                "gpui-pre",
                "gpui-pre-platform",
                "russh",
                "russh_sftp",
                "rusqlite",
                "keyring",
                "serialport",
                "telnet",
                "axum",
                "rfd",
                "single-application",
            ]);
            dynamic_forbidden.as_slice()
        }
        "kerminal-ui" => {
            dynamic_forbidden.extend_from_slice(SUBSYSTEM_PACKAGES);
            dynamic_forbidden.extend_from_slice(&[
                "kerminal-mcp",
                "kerminal-desktop",
                "russh",
                "russh_sftp",
                "rusqlite",
                "keyring",
                "serialport",
                "portable-pty",
                "telnet",
                "tokio",
                "rmcp",
                "axum",
                "rfd",
                "single-application",
            ]);
            dynamic_forbidden.as_slice()
        }
        "kerminal-mcp" => {
            dynamic_forbidden.extend_from_slice(SUBSYSTEM_PACKAGES);
            dynamic_forbidden.extend_from_slice(&[
                "kerminal-ui",
                "kerminal-desktop",
                "kerminal-terminal",
                "gpui",
                "gpui_platform",
                "gpui-kit",
                "gpui-pre",
                "gpui-pre-platform",
                "portable-pty",
                "russh",
                "russh_sftp",
                "rusqlite",
                "keyring",
                "serialport",
                "telnet",
                "rfd",
                "single-application",
            ]);
            dynamic_forbidden.as_slice()
        }
        "kerminal-mcp-bin" => &[
            "kerminal-ui",
            "kerminal-desktop",
            "kerminal-rdp",
            "kerminal-agent",
            "kerminal-platform",
            "gpui",
            "gpui_platform",
            "gpui-kit",
            "gpui-pre",
            "gpui-pre-platform",
            "portable-pty",
            "russh",
            "russh_sftp",
            "rusqlite",
            "keyring",
            "serialport",
            "telnet",
            "axum",
            "rmcp",
            "rfd",
            "single-application",
        ][..],
        "kerminal-desktop" => &[
            "portable-pty",
            "russh",
            "russh_sftp",
            "rusqlite",
            "keyring",
            "serialport",
            "telnet",
            "axum",
            "rmcp",
            "rfd",
        ][..],
        "xtask" => {
            dynamic_forbidden.extend_from_slice(KERNEL_PACKAGES);
            dynamic_forbidden.extend_from_slice(SUBSYSTEM_PACKAGES);
            dynamic_forbidden.extend_from_slice(SHELL_PACKAGES);
            dynamic_forbidden.extend_from_slice(COMPOSITION_PACKAGES);
            dynamic_forbidden.as_slice()
        }
        _ => &[],
    };

    for dependency in forbidden {
        if contains_forbidden_dependency(deps, dependency)
            && !is_explicit_composition_root_dependency_allowed(name, dependency)
        {
            violations.push(format!("{name} has forbidden dependency {dependency}"));
        }
    }

    if name == "kerminal-ui" {
        for dependency in UI_FORBIDDEN_RESOURCE_DEPENDENCIES {
            if !forbidden.contains(dependency) && contains_forbidden_dependency(deps, dependency) {
                violations.push(format!(
                    "{name} has forbidden direct resource dependency {dependency}"
                ));
            }
        }
    }
}

/// Rejects retired runtimes and pins a compatible GPUI release line per actual Cargo.lock resolution.
fn validate_lock_graph(root: &Path, violations: &mut Vec<String>) {
    let path = root.join("Cargo.lock");
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) => {
            violations.push(format!("cannot read Cargo.lock: {error}"));
            return;
        }
    };
    let document: toml::Value = match toml::from_str(&contents) {
        Ok(document) => document,
        Err(error) => {
            violations.push(format!("cannot parse Cargo.lock: {error}"));
            return;
        }
    };
    let Some(packages) = document.get("package").and_then(toml::Value::as_array) else {
        violations.push("Cargo.lock does not contain a package array".to_owned());
        return;
    };

    validate_forbidden_lock_packages(packages, violations);
    for (name, expected) in [
        ("gpui-kit", "1.2.0"),
        ("gpui-kit-assets", "1.2.0"),
        ("gpui-base", "1.2.0"),
        ("gpui-component", "1.2.0"),
        ("gpui", "0.3.0"),
        ("gpui_platform", "0.3.0"),
        ("gpui-macros", "0.3.0"),
    ] {
        validate_locked_version(packages, name, expected, violations);
    }
    for package in packages {
        let Some(name) = package.get("name").and_then(toml::Value::as_str) else {
            continue;
        };
        if name == "gpui-pre" || (name.starts_with("gpui-pre-") && name != "gpui-pre-macros") {
            violations.push(format!(
                "Cargo.lock must not resolve retired gpui-pre package {name}"
            ));
        }
        if name.starts_with("gpui_") {
            let version = package.get("version").and_then(toml::Value::as_str);
            if version != Some("0.3.0") {
                violations.push(format!(
                    "Cargo.lock resolves {name} to {version:?}, expected official GPUI 0.3.0"
                ));
            }
        }
    }
}

/// Rejects resolved artifacts of the old desktop/Web runtime stack, while keeping the standalone Windows notification backend crate.
fn validate_forbidden_lock_packages(packages: &[toml::Value], violations: &mut Vec<String>) {
    for package in packages {
        let Some(name) = package.get("name").and_then(toml::Value::as_str) else {
            continue;
        };
        if is_legacy_runtime_package(name) {
            violations.push(format!("Cargo.lock resolves legacy runtime package {name}"));
        }
    }
}

/// Matches only the old runtime itself and its components; the winrt notification crate used by notify-rust is unrelated to Tauri itself.
fn is_legacy_runtime_package(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let is_tauri = (name == "tauri" || name.starts_with("tauri-") || name.starts_with("tauri_"))
        && name != "tauri-winrt-notification";
    is_tauri
        || name == "react"
        || name == "react-dom"
        || name.starts_with("react-")
        || name == "xterm"
        || name.starts_with("xterm-")
        || name == "monaco-editor"
        || name == "monaco-editor-core"
        || name.starts_with("monaco-editor-")
}

/// Each GPUI crate must appear exactly once with an exactly matching version, excluding parallel snapshots in the lockfile.
fn validate_locked_version(
    packages: &[toml::Value],
    name: &str,
    expected: &str,
    violations: &mut Vec<String>,
) {
    let matching = packages
        .iter()
        .filter(|package| package.get("name").and_then(toml::Value::as_str) == Some(name))
        .collect::<Vec<_>>();
    let versions = matching
        .iter()
        .filter_map(|package| package.get("version").and_then(toml::Value::as_str))
        .collect::<BTreeSet<_>>();
    if matching.len() != 1 || versions.len() != 1 || !versions.contains(expected) {
        violations.push(format!(
            "Cargo.lock must resolve {name} exactly once at {expected}, found {versions:?}"
        ));
    }
}

#[cfg(test)]
#[path = "../tests/unit/architecture.rs"]
mod tests;

/// The GPUI Kit and paired official GPUI 0.3.0 release line must be pinned exactly, preventing minor version drift.
fn validate_version_pins(name: &str, package: &Value, violations: &mut Vec<String>) {
    if name == "kerminal-ui" || name == "kerminal-desktop" {
        check_requirement(package, "gpui-kit", "=1.2.0", name, violations);
        check_requirement(package, "gpui", "=0.3.0", name, violations);
    }
}

/// Validates workspace-inherited dependency version requirements, preventing minor version drift from mixing in a second GPUI.
fn check_requirement(
    package: &Value,
    dependency_name: &str,
    expected: &str,
    package_name: &str,
    violations: &mut Vec<String>,
) {
    let dependency = package
        .get("dependencies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|dependency| {
            dependency.get("name").and_then(Value::as_str) == Some(dependency_name)
                || dependency.get("rename").and_then(Value::as_str)
                    == Some(dependency_name.replace('-', "_").as_str())
        });
    let found = dependency
        .and_then(|dependency| dependency.get("req"))
        .and_then(Value::as_str);
    if found != Some(expected) {
        violations.push(format!(
            "{package_name} must pin {dependency_name} to {expected}, found {found:?}"
        ));
    }
}
