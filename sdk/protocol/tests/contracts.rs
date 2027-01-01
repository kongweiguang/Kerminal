//! Cover standalone plugin contract boundaries without starting the desktop or a real plugin process.
//! @author kongweiguang

use std::{fs, path::Path};

use kerminal_plugin_protocol::*;
use serde_json::{Value, json};

const VALID: &[u8] = include_bytes!("../../../tests/fixtures/plugins/manifests/valid.json");
const UNKNOWN: &[u8] =
    include_bytes!("../../../tests/fixtures/plugins/manifests/unknown-field.json");
const RESERVED: &[u8] =
    include_bytes!("../../../tests/fixtures/plugins/manifests/reserved-namespace.json");
const TRAVERSAL: &[u8] =
    include_bytes!("../../../tests/fixtures/plugins/manifests/path-traversal.json");
const DEEP_VIEW: &[u8] =
    include_bytes!("../../../tests/fixtures/plugins/manifests/view-too-deep.json");

/// Each mutation starts from the real sample, avoiding an invalid sample failing early due to other
/// fields.
fn valid_manifest() -> Value {
    serde_json::from_slice(VALID).unwrap()
}

/// Call the public entry from bytes uniformly, covering the same parse path as the installer.
fn parse(value: &Value) -> Result<PluginManifest, ProtocolError> {
    parse_manifest(
        &serde_json::to_vec(value).unwrap(),
        ManifestPolicy::ThirdParty,
    )
}

/// Simulate an ordinary in-package file without depending on the host config directory.
fn write_file(root: &Path, path: &str, bytes: &[u8]) {
    let target = root.join(path);
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(target, bytes).unwrap();
}

#[test]
/// The reserved namespace is decided by the validated source; an ordinary local package cannot claim
/// to be official.
fn manifest_fixtures_enforce_identity_and_unknown_fields() {
    assert!(parse_manifest(VALID, ManifestPolicy::ThirdParty).is_ok());
    assert!(parse_manifest(UNKNOWN, ManifestPolicy::ThirdParty).is_err());
    assert!(parse_manifest(RESERVED, ManifestPolicy::ThirdParty).is_err());
    assert!(parse_manifest(RESERVED, ManifestPolicy::Official).is_ok());
    assert!(parse_manifest(TRAVERSAL, ManifestPolicy::ThirdParty).is_err());
    let mut value = valid_manifest();
    value["x-acme"] = json!({"kept": true});
    value["runtime"]["x-note"] = json!(1);
    let parsed = parse(&value).unwrap();
    assert_eq!(parsed.extensions["x-acme"], json!({"kept":true}));
    value["runtime"]["surprise"] = json!(1);
    assert!(parse(&value).is_err());
}

#[test]
/// Identity, English fallback, SemVer, and npm ranges each reject invalid values at the boundary.
fn manifest_fields_validate_independently() {
    for (field, invalid_value) in [
        ("schema", json!(2)),
        ("id", json!("a.notes")),
        ("id", json!("Acme.notes")),
        ("id", json!("acme.notes.extra")),
        ("publisher", json!("another")),
        ("name", json!({"zh-CN":"笔记"})),
        ("description", json!({"en":""})),
        ("version", json!("1.2")),
        ("version", json!("01.2.3")),
        ("api", json!("not a range")),
        ("categories", json!(["bad/category"])),
    ] {
        let mut value = valid_manifest();
        value[field] = invalid_value;
        assert!(parse(&value).is_err(), "field {field}");
    }
    let mut value = valid_manifest();
    value["api"] = json!("^1.0 || >=2.1 <3");
    let parsed = parse(&value).unwrap();
    assert!(parsed.supports_host_api("1.9.0").unwrap());
    assert!(parsed.supports_host_api("2.2.0").unwrap());
    assert!(!parsed.supports_host_api("2.0.0").unwrap());
    assert!(!parsed.supports_host_api("3.0.0").unwrap());
}

#[test]
/// Legacy permission strings remain parseable but no longer determine the runtime form or grant any
/// network capability.
fn legacy_permission_strings_parse_without_grants() {
    let mut value = valid_manifest();
    value["runtime"] = json!({"kind":"script","main":"dist/main.js","activation":"startup"});
    assert!(parse(&value).is_err());
    value["runtime"] = json!({"kind":"none"});
    value["permissions"] = json!([
        "events.subscribe",
        "network:*.example.com",
        "network:*",
        "unknown",
        "unknown"
    ]);
    let parsed = parse(&value).expect("descriptive permissions");
    assert_eq!(
        parsed.permissions,
        [
            "events.subscribe",
            "network:*.example.com",
            "network:*",
            "unknown",
            "unknown"
        ]
    );
    // Full access is no longer limited to Sidecar: it can be declared without a runtime and grants
    // no authorization.
    value["permissions"] = json!(["full-access"]);
    assert!(parse(&value).is_ok());
    value["runtime"] =
        json!({"kind":"sidecar","main":{"windows-x86_64":"bin/app.exe"},"activation":"startup"});
    value["permissions"] = json!([]);
    assert!(parse(&value).is_ok());
    value["runtime"]["main"] = json!({"any":"bin/app"});
    assert!(parse(&value).is_err());
}

#[test]
/// Protocol v1 recognizes only none and sidecar; legacy script manifests must be rejected at the
/// parse boundary and must not quietly run as a process-less plugin.
fn script_runtime_is_rejected() {
    let mut value = valid_manifest();
    value["runtime"] = json!({"kind":"script","main":"dist/main.js"});
    assert!(parse(&value).is_err());
    let schema = schema::manifest_json_schema();
    assert!(!jsonschema::validator_for(&schema).unwrap().is_valid(&value));
}

#[test]
/// Descriptive permissions in legacy manifests remain parseable without granting authorization; the
/// removed webview view must be rejected at both the parse and Schema boundaries.
fn legacy_permissions_parse_without_effect_and_webview_views_are_rejected() {
    let mut value = valid_manifest();
    value["permissions"] = json!(["ui.notify", "network:example.com"]);
    value["views"] = json!({
        "page": {"kind":"native","file":"views/page.json"}
    });
    value["contributes"] = json!({
        "commands": [{"id":"refresh","title":"Refresh","keybinding":"ctrl+r"}],
        "settings": {"schema":"schemas/settings.json"},
        "tools": [{"id":"panel","title":"Panel","view":"page","scope":"tab"}]
    });
    let parsed = parse(&value).expect("native manifest");
    assert_eq!(parsed.permissions, ["ui.notify", "network:example.com"]);
    assert!(matches!(
        parsed.views.get("page"),
        Some(ViewDefinition::Native { .. })
    ));

    value["views"] = json!({
        "page": {"kind":"webview","entry":"web/index.html","csp":"https://example.com"}
    });
    assert!(parse(&value).is_err());
    let schema = schema::manifest_json_schema();
    assert!(!jsonschema::validator_for(&schema).unwrap().is_valid(&value));
}

#[test]
/// Duplicate keys must not let different implementations pick different IDs or permissions.
fn duplicate_json_keys_are_rejected() {
    let duplicate = br#"{"schema":1,"id":"acme.notes","id":"evil.notes","name":{"en":"Notes"},"description":{"en":"Notes"},"version":"1.2.0","api":"^1.0","publisher":"acme","runtime":{"kind":"none"}}"#;
    assert!(parse_manifest(duplicate, ManifestPolicy::ThirdParty).is_err());
}

#[test]
/// Package paths allow UTF-8 file names but cannot escape the root or form Windows device aliases.
fn package_paths_are_portable() {
    for valid in ["views/面板.json", "assets/icon.svg", "bin/console.exe"] {
        assert!(validate_package_path(valid).is_ok(), "{valid}");
    }
    for bad in [
        "",
        "/absolute",
        "../secret",
        "a/../b",
        "a//b",
        "a\\b",
        "C:/test",
        "bin/CON.txt",
        "aux",
        "COM¹.txt",
        "folder/file.",
        "folder/file ",
    ] {
        assert!(validate_package_path(bad).is_err(), "{bad}");
    }
}

#[test]
/// Contributions share the local namespace; all view contributions accept only declared native views.
fn contribution_references_and_ids_are_checked() {
    let mut value = valid_manifest();
    value["views"] = json!({"panel":{"kind":"native","file":"views/panel.json"}, "editor":{"kind":"native","file":"views/editor.json"}});
    value["contributes"]["tools"] =
        json!([{"id":"panel","title":"Panel","view":"panel","scope":"tab"}]);
    value["contributes"]["tabs"] =
        json!([{"id":"panel","title":"Tab","view":"editor","state_version":1}]);
    assert!(parse(&value).is_err());
    value["contributes"]["tabs"][0]["id"] = json!("editor");
    assert!(parse(&value).is_ok());
    value["contributes"]["settings"] = json!({"schema":"schemas/settings.json","view":"missing"});
    assert!(parse(&value).is_err());
    value["contributes"]["settings"]["view"] = json!("panel");
    assert!(parse(&value).is_ok());
    value["contributes"]["tabs"][0]["view"] = json!("missing");
    assert!(parse(&value).is_err());
    value["contributes"]["tabs"][0]["view"] = json!("editor");
    value["contributes"]["tabs"][0]["id"] = json!("a".repeat(64));
    assert!(parse(&value).is_err());
}

#[test]
/// The example's toolbar, read-only bindings, menus, and empty state parse as written.
fn documented_native_view_is_accepted() {
    let view = json!({"schema":1,"data":{"query":"","items":[],"busy":false},"root":{"type":"stack","gap":"md","children":[
        {"type":"toolbar","children":[{"type":"input","bind":"query","placeholder":"%search%","on_submit":"search"},
        {"type":"button","icon":"refresh","action":"refresh","busy":"$busy"}]},
        {"type":"list","items":"$items","key":"id","title":"title","subtitle":"path","on_activate":"open",
        "menu":[{"label":"%delete%","action":"delete","danger":true}],"empty":{"icon":"file","title":"%empty%"}}
    ]}});
    assert!(parse_native_view(&serde_json::to_vec(&view).unwrap()).is_ok());
}

#[test]
/// All v1 components each accept a valid declaration, avoiding missing a UI category.
fn all_native_node_kinds_parse() {
    let nodes = vec![
        json!({"type":"stack","children":[]}),
        json!({"type":"row","children":[]}),
        json!({"type":"section","title":"Group","children":[]}),
        json!({"type":"scroll","child":{"type":"text","text":"x"}}),
        json!({"type":"split","children":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}),
        json!({"type":"tabs","tabs":[{"id":"one","title":"One","content":{"type":"text","text":"x"}}]}),
        json!({"type":"text","text":"x","tone":"muted"}),
        json!({"type":"markdown","text":"x"}),
        json!({"type":"badge","text":"x"}),
        json!({"type":"icon","icon":"file"}),
        json!({"type":"keyvalue","label":"Host","value":"$host","copyable":true,"monospace":true,"tone":"muted"}),
        json!({"type":"code","code":"x"}),
        json!({"type":"progress","value":1}),
        json!({"type":"qrcode","matrix":"$qr","label":"%scan%"}),
        json!({"type":"empty","title":"None"}),
        json!({"type":"notice","text":"x"}),
        json!({"type":"input","bind":"form.name"}),
        json!({"type":"textarea","bind":"form.name"}),
        json!({"type":"number","bind":"form.number"}),
        json!({"type":"select","bind":"form.option","options":[{"label":"A","value":"a"}]}),
        json!({"type":"switch","bind":"form.flag"}),
        json!({"type":"checkbox","bind":"form.flag"}),
        json!({"type":"path","bind":"form.path"}),
        json!({"type":"path","bind":"form.directory","mode":"directory"}),
        json!({"type":"secret","bind":"form.secret"}),
        json!({"type":"button","label":"Run","action":"run","variant":"primary"}),
        json!({"type":"toolbar","children":[]}),
        json!({"type":"menu","items":[{"label":"Run","action":"run"}]}),
        json!({"type":"list","items":"$rows","key":"id","title":"name"}),
        json!({"type":"table","items":"$rows","key":"id","columns":[{"key":"name","title":"Name"}]}),
        json!({"type":"tree","id":"tree","source":"rpc","key":"id","title":"name"}),
        json!({"type":"form","schema":"schemas/settings.json"}),
    ];
    for node in nodes {
        let kind = node["type"].clone();
        let view = json!({"schema":1,"root":node});
        assert!(
            parse_native_view(&serde_json::to_vec(&view).unwrap()).is_ok(),
            "node {kind}"
        );
    }
}

#[test]
/// The QR matrix accepts only a 21+4n square without a quiet zone; directory picker mode does not
/// change the existing open/save contract.
fn qrcode_matrix_and_directory_picker_follow_contract() {
    let matrix = |side: usize| {
        (0..side)
            .map(|row| {
                (0..side)
                    .map(|column| if (row + column) % 3 == 0 { '1' } else { '0' })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    for side in [21, 25, 177] {
        assert!(validate_qr_matrix(&matrix(side)).is_ok(), "side {side}");
    }
    for side in [19, 20, 22, 23, 178, 181] {
        assert!(validate_qr_matrix(&matrix(side)).is_err(), "side {side}");
    }
    let valid = matrix(21);
    assert!(validate_qr_matrix(&valid.replace("1", "2")).is_err());
    assert!(validate_qr_matrix(&(valid.clone() + "\n" + &valid)).is_err());
    assert!(validate_qr_matrix(&format!("{valid}\n{}", "0".repeat(20))).is_err());
    assert!(validate_qr_matrix("").is_err());

    let view = json!({"schema":1,"data":{"qr":valid},"root":{"type":"qrcode","matrix":"$qr"}});
    assert!(parse_native_view(&serde_json::to_vec(&view).unwrap()).is_ok());
    for matrix in ["qr", "$"] {
        let view = json!({"schema":1,"root":{"type":"qrcode","matrix":matrix}});
        assert!(parse_native_view(&serde_json::to_vec(&view).unwrap()).is_err());
    }
    for mode in ["open", "save", "directory"] {
        let view = json!({"schema":1,"root":{"type":"path","bind":"form.path","mode":mode}});
        assert!(
            parse_native_view(&serde_json::to_vec(&view).unwrap()).is_ok(),
            "mode {mode}"
        );
    }
    let view = json!({"schema":1,"root":{"type":"path","bind":"form.path","mode":"folder"}});
    assert!(parse_native_view(&serde_json::to_vec(&view).unwrap()).is_err());
}

#[test]
/// Tree limits, unknown styles, and invalid bindings are rejected before rendering.
fn native_view_rejects_unsafe_or_oversized_structures() {
    assert!(parse_native_view(DEEP_VIEW).is_err());
    let children = (0..512)
        .map(|_| json!({"type":"text","text":"x"}))
        .collect::<Vec<_>>();
    let view = json!({"schema":1,"root":{"type":"stack","children":children}});
    assert!(parse_native_view(&serde_json::to_vec(&view).unwrap()).is_err());
    for node in [
        json!({"type":"text","text":"x","color":"red"}),
        json!({"type":"text","text":"x","tone":"bright"}),
        json!({"type":"input","bind":"$form.name"}),
        json!({"type":"text","text":"x","visible":"form.visible"}),
        json!({"type":"list","source":"rpc","key":"id","title":"name"}),
    ] {
        let view = json!({"schema":1,"root":node});
        assert!(parse_native_view(&serde_json::to_vec(&view).unwrap()).is_err());
    }
    let view = json!({"schema":1,"data":{"rows":vec![json!({});501]},"root":{"type":"list","items":"$rows","key":"id","title":"name"}});
    assert!(parse_native_view(&serde_json::to_vec(&view).unwrap()).is_err());
}

#[test]
/// Configuration validation uses standard JSON Schema and forbids reading remote or local references.
fn configuration_schema_is_offline_and_checks_values() {
    let schema = ConfigurationSchema::parse(br#"{"type":"object","properties":{"port":{"type":"integer","minimum":1,"maximum":65535},"token":{"type":"string","x-secret":true}},"required":["port"]}"#).unwrap();
    assert!(schema.validate(&json!({"port":22})).is_ok());
    assert!(schema.validate(&json!({"port":0})).is_err());
    assert!(ConfigurationSchema::parse(br#"{"$ref":"https://example.com/schema"}"#).is_err());
    assert!(ConfigurationSchema::parse(br#"{"properties":{"x":{"x-secret":"yes"}}}"#).is_err());
}

#[test]
/// Package inventory and reference checks share actual files; missing resources cannot be hidden by
/// a descriptive manifest.
fn package_checks_real_files_and_platform() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let mut manifest = valid_manifest();
    manifest["runtime"] = json!({"kind":"sidecar","main":{"windows-x86_64":"bin/app.exe"}});
    write_file(
        root,
        MANIFEST_FILE_NAME,
        &serde_json::to_vec(&manifest).unwrap(),
    );
    assert!(validate_package(root, ManifestPolicy::ThirdParty).is_err());
    write_file(root, "bin/app.exe", b"sidecar");
    let package = validate_package(root, ManifestPolicy::ThirdParty).unwrap();
    assert!(
        package
            .validate_for_platform(Platform::WindowsX86_64)
            .is_ok()
    );
    assert!(package.validate_for_platform(Platform::Any).is_err());
}

#[test]
/// Hard links can bypass the directory boundary, so even valid file content must be rejected.
fn package_rejects_hard_links() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write_file(root, MANIFEST_FILE_NAME, VALID);
    write_file(root, "asset.txt", b"asset");
    fs::hard_link(root.join("asset.txt"), root.join("alias.txt")).unwrap();
    assert!(validate_package(root, ManifestPolicy::ThirdParty).is_err());
}

#[test]
/// JSON-RPC bidirectional request IDs are separated; a null success result does not become a missing
/// result.
fn rpc_envelopes_handshake_and_permission_mapping() {
    let request = RpcRequest::new("h:1", "initialize", json!({}));
    assert!(request.validate(RpcPeer::Host).is_ok());
    assert!(request.validate(RpcPeer::Plugin).is_err());
    let response: RpcResponse =
        serde_json::from_value(json!({"jsonrpc":"2.0","id":"h:1","result":null})).unwrap();
    assert!(response.validate().is_ok());
    assert_eq!(
        serde_json::to_value(&response).unwrap()["result"],
        Value::Null
    );
    assert!(
        serde_json::from_value::<RpcResponse>(
            json!({"jsonrpc":"2.0","error":{"code":-32700,"message":"bad"}})
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<RpcResponse>(
            json!({"jsonrpc":"2.0","id":"h:1","result":null,"error":null})
        )
        .is_err()
    );
    for supported in [
        "ui.pickFile",
        "workspace.context",
        "terminal.create",
        "terminal.write",
        "terminal.snapshot",
        "terminal.resize",
        "terminal.close",
        "ssh.exec",
        "sftp.list",
        "sftp.read",
        "sftp.write",
        "port_forward.list",
        "port_forward.start",
        "port_forward.stop",
        "shell.openExternal",
    ] {
        assert!(host_method_supported(supported).is_ok(), "{supported}");
    }
    assert!(host_method_supported("unexpected.method").is_err());
    let request = InitializeParams {
        protocol: 1,
        host_api: "1.0".into(),
        plugin: PluginIdentity {
            id: "acme.notes".into(),
            version: "1.2.0".into(),
        },
        locale: "en".into(),
        theme: "dark".into(),
        data_dir: "data".into(),
        generation: 1,
    };
    assert!(
        InitializeResult {
            protocol: 1,
            plugin: request.plugin.clone()
        }
        .validate_for(&request)
        .is_ok()
    );
    assert!(
        InitializeResult {
            protocol: 2,
            plugin: request.plugin.clone()
        }
        .validate_for(&request)
        .is_err()
    );
}

#[test]
/// The editor schema must accept x- extensions and reject unknown fields just like the installer.
fn generated_manifest_schema_matches_parser_extensions() {
    let schema = schema::manifest_json_schema();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let mut manifest = valid_manifest();
    manifest["x-test"] = json!(true);
    assert!(validator.is_valid(&manifest));
    manifest["mystery"] = json!(true);
    assert!(!validator.is_valid(&manifest));
}

#[test]
/// View shared fields take effect with each node branch; the schema must not falsely reject valid ID
/// and visibility.
fn generated_view_schema_matches_flattened_node_fields() {
    let schema = schema::native_view_json_schema();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let mut view = json!({"schema":1,"root":{"type":"text","id":"label","visible":"$shown","text":"Label","x-note":true}});
    assert!(parse_native_view(&serde_json::to_vec(&view).unwrap()).is_ok());
    assert!(validator.is_valid(&view));
    view["root"]["color"] = json!("red");
    assert!(!validator.is_valid(&view));
}

#[test]
/// The SDK can find handshake and view messages from the same RPC schema; the envelope cannot
/// contain two outcomes.
fn generated_rpc_schema_includes_payload_types_and_exact_outcomes() {
    let schema = schema::rpc_json_schema();
    assert!(schema.pointer("/$defs/InitializeParams").is_some());
    assert!(schema.pointer("/$defs/ViewActionParams").is_some());
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(validator.is_valid(&json!({"jsonrpc":"2.0","id":"h:1","result":null})));
    assert!(!validator.is_valid(
        &json!({"jsonrpc":"2.0","id":"h:1","result":null,"error":{"code":1,"message":"bad"}})
    ));
    assert!(!validator.is_valid(&json!({"jsonrpc":"1.0","id":"h:1","result":null})));
}

#[test]
/// Checked-in schemas must match Rust type generation, avoiding the SDK using a stale contract.
fn checked_in_schemas_match_generated_contracts() {
    for (bytes, generated) in [
        (
            include_bytes!("../schema/manifest.schema.json").as_slice(),
            schema::manifest_json_schema(),
        ),
        (
            include_bytes!("../schema/view.schema.json").as_slice(),
            schema::native_view_json_schema(),
        ),
        (
            include_bytes!("../schema/rpc.schema.json").as_slice(),
            schema::rpc_json_schema(),
        ),
    ] {
        assert_eq!(serde_json::from_slice::<Value>(bytes).unwrap(), generated);
    }
}

#[test]
/// Built-in icon names require no package file; package paths keep the original existence check.
fn icons_accept_builtin_names_without_package_files() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let mut manifest = valid_manifest();
    manifest["icon"] = json!("share-2");
    manifest["contributes"] = json!({"tools":[{
        "id": "tool",
        "title": "Tool",
        "view": "main",
        "scope": "window",
        "icon": "arrow-left-right"
    }]});
    manifest["views"] = json!({"main":{"kind":"native","file":"views/main.json"}});
    write_file(
        root,
        MANIFEST_FILE_NAME,
        &serde_json::to_vec(&manifest).unwrap(),
    );
    write_file(
        root,
        "views/main.json",
        br#"{"schema":1,"root":{"type":"stack","children":[]}}"#,
    );
    validate_package(root, ManifestPolicy::ThirdParty).expect("内置图标名不应要求包内存在同名文件");
    assert!(
        jsonschema::validator_for(&schema::manifest_json_schema())
            .unwrap()
            .is_valid(&manifest),
        "静态 schema 必须与运行时接受同一份内置图标声明"
    );

    // Existing `.svg` declarations still go through package path validation; a missing file still fails.
    manifest["icon"] = json!("assets/icon.svg");
    write_file(
        root,
        MANIFEST_FILE_NAME,
        &serde_json::to_vec(&manifest).unwrap(),
    );
    assert!(validate_package(root, ManifestPolicy::ThirdParty).is_err());
    write_file(root, "assets/icon.svg", b"<svg/>");
    validate_package(root, ManifestPolicy::ThirdParty).expect("包内 SVG 存在时应保持原兼容行为");
}

#[test]
/// References come only from resources and display text in the node contract; plugin-private data
/// must not be interpreted as a reference.
fn package_references_ignore_extension_and_option_payloads() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let mut manifest = valid_manifest();
    manifest["views"] = json!({"main":{"kind":"native","file":"views/main.json"}});
    manifest["l10n"] = json!("l10n");
    write_file(
        root,
        MANIFEST_FILE_NAME,
        &serde_json::to_vec(&manifest).unwrap(),
    );
    write_file(root, "icons/real.svg", b"<svg/>");
    write_file(root, "icons/empty.svg", b"<svg/>");
    write_file(root, "schemas/form.json", br#"{"type":"object"}"#);
    let translations = json!({"tab":"Tab", "label":"Label", "option":"Option", "menu":"Menu", "empty":"Empty", "column":"Column", "text":"Text", "placeholder":"Placeholder"});
    write_file(
        root,
        "l10n/en.json",
        &serde_json::to_vec(&translations).unwrap(),
    );
    let view = json!({"schema":1,"root":{"type":"stack", "x-meta":{"type":"form","schema":"ghost.json","icon":"ghost.svg","text":"%literal%"},"children":[
        {"type":"tabs","tabs":[{"id":"main","title":"%tab%","content":{"type":"scroll","child":{"type":"icon","icon":"icons/real.svg"}}}]},
        {"type":"form","schema":"schemas/form.json"},
        {"type":"select","bind":"choice","label":"%label%","options":[{"label":"%option%","value":{"type":"form","schema":"ghost.json","icon":"ghost.svg","text":"%literal%"},"x-meta":{"icon":"ghost.svg","text":"%literal%"}}]},
        {"type":"list","items":"$rows","key":"id","title":"name","menu":[{"label":"%menu%","action":"open"}],"empty":{"title":"%empty%","icon":"icons/empty.svg"}},
        {"type":"table","items":"$rows","key":"id","columns":[{"key":"name","title":"%column%"}]},
        {"type":"text","text":"%text%"},
        {"type":"input","bind":"query","placeholder":"%placeholder%"},
        {"type":"code","code":"%literal%"}
    ]}});
    write_file(root, "views/main.json", &serde_json::to_vec(&view).unwrap());
    validate_package(root, ManifestPolicy::ThirdParty).unwrap();

    for blank in ["", " \t "] {
        let mut empty_translation = translations.clone();
        empty_translation["tab"] = json!(blank);
        write_file(
            root,
            "l10n/en.json",
            &serde_json::to_vec(&empty_translation).unwrap(),
        );
        assert!(validate_package(root, ManifestPolicy::ThirdParty).is_err());
    }
    write_file(
        root,
        "l10n/en.json",
        &serde_json::to_vec(&translations).unwrap(),
    );

    let mut missing = view.clone();
    missing["root"]["children"][0]["tabs"][0]["content"]["child"]["icon"] =
        json!("icons/missing.svg");
    write_file(
        root,
        "views/main.json",
        &serde_json::to_vec(&missing).unwrap(),
    );
    assert!(validate_package(root, ManifestPolicy::ThirdParty).is_err());

    missing = view.clone();
    missing["root"]["children"][1]["schema"] = json!("schemas/missing.json");
    write_file(
        root,
        "views/main.json",
        &serde_json::to_vec(&missing).unwrap(),
    );
    assert!(validate_package(root, ManifestPolicy::ThirdParty).is_err());

    write_file(root, "views/main.json", &serde_json::to_vec(&view).unwrap());
    let mut incomplete = translations;
    incomplete.as_object_mut().unwrap().remove("column");
    write_file(
        root,
        "l10n/en.json",
        &serde_json::to_vec(&incomplete).unwrap(),
    );
    assert!(validate_package(root, ManifestPolicy::ThirdParty).is_err());
}

#[test]
/// All user-triggered actions use the same identity rules, forbidding inputs or collections from
/// bypassing the button constraints.
fn all_native_action_fields_reject_invalid_identifiers() {
    for node in [
        json!({"type":"input","bind":"query","on_submit":"bad action"}),
        json!({"type":"list","items":"$rows","key":"id","title":"name","on_activate":"bad action"}),
        json!({"type":"tree","items":"$rows","key":"id","title":"name","on_activate":"bad action"}),
        json!({"type":"table","items":"$rows","key":"id","columns":[{"key":"name","title":"Name"}],"on_activate":"bad action"}),
        json!({"type":"button","label":"Run","action":"bad action"}),
        json!({"type":"menu","items":[{"label":"Run","action":"bad action"}]}),
    ] {
        let view = json!({"schema":1,"root":node});
        assert!(
            parse_native_view(&serde_json::to_vec(&view).unwrap()).is_err(),
            "{view}"
        );
    }
}

#[test]
/// Sub-schemas in legacy dependencies forbid external references and illegal private markers just
/// like modern dependentSchemas.
fn configuration_validates_legacy_schema_dependencies() {
    let valid = json!({"$schema":"http://json-schema.org/draft-07/schema#","type":"object","dependencies":{"flag":["secret"],"secret":{"properties":{"secret":{"type":"string","x-secret":true}}}}});
    assert!(ConfigurationSchema::parse(&serde_json::to_vec(&valid).unwrap()).is_ok());
    let mut invalid = valid.clone();
    invalid["dependencies"]["secret"]["properties"]["secret"]["x-secret"] = json!("yes");
    assert!(ConfigurationSchema::parse(&serde_json::to_vec(&invalid).unwrap()).is_err());
    invalid = valid;
    invalid["dependencies"]["secret"] = json!({"$ref":"https://example.com/schema.json"});
    assert!(ConfigurationSchema::parse(&serde_json::to_vec(&invalid).unwrap()).is_err());
}

#[test]
/// The same pagination message supports both the original call and the tree parent key and table
/// sort, while rejecting unknown directions.
fn view_fetch_supports_tree_parent_and_table_sort() {
    let plain = json!({"instance":"i1","node":"items","range":[0,50]});
    let parsed: ViewFetchParams = serde_json::from_value(plain.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), plain);
    let extended = json!({"instance":"i1","node":"items","range":[0,50],"parent_key":"parent-1","sort":{"column":"name","direction":"asc"}});
    let parsed: ViewFetchParams = serde_json::from_value(extended.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), extended);
    let mut invalid = extended.clone();
    invalid["sort"]["direction"] = json!("random");
    assert!(serde_json::from_value::<ViewFetchParams>(invalid.clone()).is_err());
    let mut descending = extended.clone();
    descending["sort"]["direction"] = json!("desc");
    assert!(serde_json::from_value::<ViewFetchParams>(descending.clone()).is_ok());
    let schema = schema::rpc_json_schema();
    let validator = jsonschema::validator_for(
        &json!({"$defs":schema["$defs"],"$ref":"#/$defs/ViewFetchParams"}),
    )
    .unwrap();
    assert!(validator.is_valid(&plain));
    assert!(validator.is_valid(&extended));
    assert!(validator.is_valid(&descending));
    assert!(!validator.is_valid(&invalid));
}

#[test]
/// The generated response contract must match parsing and validation: error cannot be null, and all
/// responses need an id.
fn generated_rpc_response_schema_matches_runtime_null_and_id_rules() {
    let schema = schema::rpc_json_schema();
    let validator = jsonschema::validator_for(&schema).unwrap();
    for (response, expected) in [
        (json!({"jsonrpc":"2.0","id":"p:1","result":null}), true),
        (
            json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"bad"}}),
            true,
        ),
        (json!({"jsonrpc":"2.0","id":null,"error":null}), false),
        (
            json!({"jsonrpc":"2.0","error":{"code":-32600,"message":"bad"}}),
            false,
        ),
        (json!({"jsonrpc":"2.0","id":null,"result":null}), false),
    ] {
        let runtime_valid = serde_json::from_value::<RpcResponse>(response.clone())
            .ok()
            .is_some_and(|response| response.validate().is_ok());
        assert_eq!(runtime_valid, expected, "runtime: {response}");
        assert_eq!(
            validator.is_valid(&response),
            expected,
            "schema: {response}"
        );
    }
}

#[test]
/// The envelope Schema and the actual send/receive directions share ID, method, and parameter
/// boundaries.
fn rpc_envelope_schema_matches_runtime_header_validation() {
    let schema = schema::rpc_json_schema();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let cases = [
        (
            json!({"jsonrpc":"2.0","id":"h:1","method":"initialize"}),
            true,
        ),
        (
            json!({"jsonrpc":"2.0","id":"p:1","method":"initialize","params":{}}),
            true,
        ),
        (
            json!({"jsonrpc":"2.0","id":"h:1","method":"initialize","params":[]}),
            true,
        ),
        (
            json!({"jsonrpc":"2.0","id":"q:1","method":"initialize","params":1}),
            false,
        ),
        (
            json!({"jsonrpc":"2.0","id":"q:1","method":"initialize"}),
            false,
        ),
        (
            json!({"jsonrpc":"2.0","id":"h:","method":"initialize"}),
            false,
        ),
        (
            json!({"jsonrpc":"2.0","id":format!("h:{}", "x".repeat(127)),"method":"initialize"}),
            false,
        ),
        (
            json!({"jsonrpc":"2.0","id":"h:1\n","method":"initialize"}),
            false,
        ),
        (json!({"jsonrpc":"2.0","id":"h:1","method":""}), false),
        (
            json!({"jsonrpc":"2.0","id":"h:1","method":"x".repeat(129)}),
            false,
        ),
        (
            json!({"jsonrpc":"2.0","id":"h:1","method":"hello\u{85}"}),
            false,
        ),
        (
            json!({"jsonrpc":"2.0","id":"h:1","method":"initialize","params":1}),
            false,
        ),
        (
            json!({"jsonrpc":"2.0","id":"h:1","method":"initialize","params":null}),
            false,
        ),
    ];
    for (value, expected) in cases {
        let runtime_valid = serde_json::from_value::<RpcRequest>(value.clone())
            .ok()
            .is_some_and(|request| {
                request.validate(RpcPeer::Host).is_ok() || request.validate(RpcPeer::Plugin).is_ok()
            });
        assert_eq!(runtime_valid, expected, "runtime: {value}");
        assert_eq!(validator.is_valid(&value), expected, "schema: {value}");
    }
    for (value, expected) in [
        (
            json!({"jsonrpc":"2.0","method":"$/progress","params":{}}),
            true,
        ),
        (json!({"jsonrpc":"2.0","method":"$/progress"}), true),
        (json!({"jsonrpc":"2.0","method":""}), false),
        (
            json!({"jsonrpc":"2.0","method":"event","params":null}),
            false,
        ),
        (
            json!({"jsonrpc":"2.0","method":"event","params":"text"}),
            false,
        ),
    ] {
        let runtime_valid = serde_json::from_value::<RpcNotification>(value.clone())
            .ok()
            .is_some_and(|notification| notification.validate().is_ok());
        assert_eq!(runtime_valid, expected, "runtime: {value}");
        assert_eq!(validator.is_valid(&value), expected, "schema: {value}");
    }
    for (value, expected) in [
        (json!({"jsonrpc":"2.0","id":"p:1","result":null}), true),
        (
            json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"bad"}}),
            true,
        ),
        (json!({"jsonrpc":"2.0","id":"q:1","result":null}), false),
        (json!({"jsonrpc":"2.0","id":"h:","result":null}), false),
        (
            json!({"jsonrpc":"2.0","id":"p:1\n","error":{"code":-32600,"message":"bad"}}),
            false,
        ),
    ] {
        let runtime_valid = serde_json::from_value::<RpcResponse>(value.clone())
            .ok()
            .is_some_and(|response| response.validate().is_ok());
        assert_eq!(runtime_valid, expected, "runtime: {value}");
        assert_eq!(validator.is_valid(&value), expected, "schema: {value}");
    }
}

#[test]
/// Permissions in the schema are just a string array; legacy network forms, unknown values, and
/// duplicates are no longer rejected.
fn permissions_schema_is_descriptive_string_array() {
    let schema = schema::manifest_json_schema();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let mut value = valid_manifest();
    for permissions in [
        json!([]),
        json!(["ui.notify"]),
        json!(["network:api.example.com", "network:*"]),
        json!(["unknown"]),
        json!(["ui.notify", "ui.notify"]),
        json!(["full-access"]),
    ] {
        value["permissions"] = permissions.clone();
        assert!(parse(&value).is_ok(), "runtime: {permissions}");
        assert!(validator.is_valid(&value), "schema: {permissions}");
    }
    value["permissions"] = json!([1]);
    assert!(parse(&value).is_err());
    assert!(!validator.is_valid(&value));
}

#[test]
/// Node shapes and binding rules judgeable in the Schema stay consistent with host parsing.
fn native_view_schema_matches_local_runtime_constraints() {
    let schema = schema::native_view_json_schema();
    let validator = jsonschema::validator_for(&schema).unwrap();
    for (view, expected) in [
        (
            json!({"schema":1,"root":{"type":"button","label":"Run","action":"run"}}),
            true,
        ),
        (json!({"schema":2,"root":{"type":"text","text":"x"}}), false),
        (
            json!({"schema":1,"root":{"type":"button","action":"run"}}),
            false,
        ),
        (
            json!({"schema":1,"root":{"type":"button","label":null,"icon":null,"action":"run"}}),
            false,
        ),
        (
            json!({"schema":1,"root":{"type":"button","icon":"run","action":"bad action"}}),
            false,
        ),
        (
            json!({"schema":1,"root":{"type":"input","bind":"bad[0]"}}),
            false,
        ),
        (
            json!({"schema":1,"root":{"type":"input","bind":"name","on_submit":null}}),
            true,
        ),
        (
            json!({"schema":1,"root":{"type":"input","bind":"name","on_submit":"bad action"}}),
            false,
        ),
        (
            json!({"schema":1,"root":{"type":"text","text":"x","id":"bad id"}}),
            false,
        ),
        (
            json!({"schema":1,"root":{"type":"text","text":"x","visible":"shown"}}),
            false,
        ),
        (
            json!({"schema":1,"root":{"type":"split","children":[{"type":"text","text":"x"}]}}),
            false,
        ),
        (
            json!({"schema":1,"root":{"type":"split","children":[{"type":"text","text":"x"},{"type":"text","text":"y"}]}}),
            true,
        ),
        (
            json!({"schema":1,"root":{"type":"table","key":"id","items":"$rows","columns":[]}}),
            false,
        ),
        (
            json!({"schema":1,"root":{"type":"list","key":"id","title":"name","source":"rpc"}}),
            false,
        ),
        (
            json!({"schema":1,"root":{"type":"list","id":"items","key":"id","title":"name","source":"rpc"}}),
            true,
        ),
        (
            json!({"schema":1,"root":{"type":"list","key":"id","title":"name","items":null}}),
            false,
        ),
        (
            json!({"schema":1,"root":{"type":"list","key":"id","title":"name","items":"$rows"}}),
            true,
        ),
        (
            json!({"schema":1,"root":{"type":"form","schema":"../evil.json"}}),
            false,
        ),
        (
            json!({"schema":1,"root":{"type":"keyvalue","label":"Address","value":"$addr","copyable":true,"monospace":true,"tone":"success"}}),
            true,
        ),
        (
            json!({"schema":1,"root":{"type":"keyvalue","label":" ","value":"ok"}}),
            false,
        ),
        (
            json!({"schema":1,"root":{"type":"scroll","appearance":"inset","action_error":"$feedback.error","child":{"type":"text","text":"x","appearance":"title"}}}),
            true,
        ),
        (
            json!({"schema":1,"root":{"type":"text","text":"x","appearance":"grouped"}}),
            false,
        ),
        (
            json!({"schema":1,"root":{"type":"input","bind":"addr","select_options":"$options","on_change":"changed"}}),
            true,
        ),
        (
            json!({"schema":1,"root":{"type":"input","bind":"addr","select_options":"options"}}),
            false,
        ),
        (
            json!({"schema":1,"root":{"type":"button","label":"Start","action":"start","requires_text":"$addr"}}),
            true,
        ),
        (
            json!({"schema":1,"root":{"type":"list","items":"$rows","key":"id","title":"name","appearance":"flat-copy-list","selected_binding":"$sel","copied_binding":"$copied","row_action":"copy"}}),
            true,
        ),
        (
            json!({"schema":1,"root":{"type":"list","items":"$rows","key":"id","title":"name","row_action":"bad action"}}),
            false,
        ),
    ] {
        let runtime_valid = parse_native_view(&serde_json::to_vec(&view).unwrap()).is_ok();
        assert_eq!(runtime_valid, expected, "runtime: {view}");
        assert_eq!(validator.is_valid(&view), expected, "schema: {view}");
    }
}

/// Removed `x-kerminal-*` extensions are rejected at the parse entry, and the `keyvalue` label and
/// value participate in in-package translation checks.
/// @author kongweiguang
#[test]
fn removed_kerminal_extensions_are_rejected_and_keyvalue_collects_l10n() {
    for legacy in [
        json!({"schema":1,"root":{"type":"input","bind":"addr","x-kerminal-select-options":"$opts"}}),
        json!({"schema":1,"root":{"type":"select","bind":"addr","options":[{"label":"A","value":"a"}],"x-kerminal-on-change":"changed"}}),
        json!({"schema":1,"root":{"type":"scroll","x-kerminal-action-error":"$err","child":{"type":"text","text":"x"}}}),
        json!({"schema":1,"root":{"type":"button","label":"Run","action":"run","x-kerminal-requires-text":"$addr"}}),
        json!({"schema":1,"root":{"type":"list","items":"$rows","key":"id","title":"name","x-kerminal-selected-binding":"$sel"}}),
        json!({"schema":1,"root":{"type":"list","items":"$rows","key":"id","title":"name","x-kerminal-copied-binding":"$copied"}}),
        json!({"schema":1,"root":{"type":"list","items":"$rows","key":"id","title":"name","x-kerminal-row-action":"copy"}}),
        json!({"schema":1,"root":{"type":"text","text":"x","x-kerminal-appearance":"title"}}),
    ] {
        assert!(
            parse_native_view(&serde_json::to_vec(&legacy).unwrap()).is_err(),
            "legacy extension should be rejected: {legacy}"
        );
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let mut manifest = valid_manifest();
    manifest["views"] = json!({"main":{"kind":"native","file":"views/main.json"}});
    manifest["l10n"] = json!("l10n");
    write_file(
        root,
        MANIFEST_FILE_NAME,
        &serde_json::to_vec(&manifest).unwrap(),
    );
    write_file(
        root,
        "views/main.json",
        &serde_json::to_vec(&json!({
            "schema":1,
            "data":{"endpoint":"127.0.0.1:8080"},
            "root":{"type":"keyvalue","label":"%kv.label%","value":"$endpoint","copyable":true}
        }))
        .unwrap(),
    );
    write_file(
        root,
        "l10n/en.json",
        &serde_json::to_vec(&json!({"kv.label":"Endpoint"})).unwrap(),
    );
    validate_package(root, ManifestPolicy::ThirdParty).unwrap();
}

#[test]
/// Manifest constraints independently judgeable in the Schema (version, identity, translation,
/// runtime form, contributions) are synced to the Schema.
fn manifest_schema_matches_local_runtime_constraints() {
    let schema = schema::manifest_json_schema();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let valid = valid_manifest();
    let mut cases = vec![(valid.clone(), true)];
    for (field, field_value) in [
        ("schema", json!(2)),
        ("id", json!("Bad.name")),
        ("publisher", json!("Bad")),
        ("name", json!({"zh-CN":"笔记"})),
        ("description", json!({"en":" "})),
        ("repository", json!("http://example.com")),
        ("categories", json!(["bad/category"])),
        ("permissions", json!([1])),
        ("runtime", json!({"kind":"sidecar","main":{"any":"app"}})),
        ("runtime", json!({"kind":"sidecar","main":{}})),
        (
            "runtime",
            json!({"kind":"script","main":"dist/main.js","activation":"startup"}),
        ),
        ("runtime", json!({"kind":"script","main":"../evil"})),
        (
            "contributes",
            json!({"commands":[{"id":"bad id","title":"Hi"}]}),
        ),
    ] {
        let mut manifest = valid.clone();
        manifest[field] = field_value;
        cases.push((manifest, false));
    }
    for (manifest, expected) in cases {
        let runtime_valid = parse(&manifest).is_ok();
        assert_eq!(runtime_valid, expected, "runtime: {manifest}");
        assert_eq!(
            validator.is_valid(&manifest),
            expected,
            "schema: {manifest}"
        );
    }
}

#[test]
/// Local IDs must match the registry; separators may appear only between leading/trailing
/// alphanumerics.
fn local_ids_share_registry_boundary_rules() {
    let manifest_schema = schema::manifest_json_schema();
    let manifest_validator = jsonschema::validator_for(&manifest_schema).unwrap();
    let view_schema = schema::native_view_json_schema();
    let view_validator = jsonschema::validator_for(&view_schema).unwrap();
    for (id, expected) in [
        ("a", true),
        ("A9", true),
        ("a._-9", true),
        ("9.x", true),
        ("", false),
        (".", false),
        ("..", false),
        (".name", false),
        ("name.", false),
        ("-name", false),
        ("name-", false),
        ("_name", false),
        ("name_", false),
        ("name/path", false),
    ] {
        let mut manifest = valid_manifest();
        manifest["contributes"] = json!({"commands":[{"id":id,"title":"Run"}]});
        assert_eq!(
            parse(&manifest).is_ok(),
            expected,
            "manifest runtime: {id:?}"
        );
        assert_eq!(
            manifest_validator.is_valid(&manifest),
            expected,
            "manifest schema: {id:?}"
        );
        let view = json!({"schema":1,"root":{"type":"button","id":id,"label":"Run","action":id}});
        assert_eq!(
            parse_native_view(&serde_json::to_vec(&view).unwrap()).is_ok(),
            expected,
            "view runtime: {id:?}"
        );
        assert_eq!(
            view_validator.is_valid(&view),
            expected,
            "view schema: {id:?}"
        );
    }
}

#[test]
/// Common cross-platform path boundaries must stay consistent between the offline Schema and real
/// path validation.
fn package_path_schema_matches_portable_path_validation() {
    let schema = schema::manifest_json_schema();
    let validator = jsonschema::validator_for(&schema).unwrap();
    for path in [
        "file.txt",
        "folder/file.txt",
        "目录/图标.svg",
        ".hidden",
        "a..b/file",
        "",
        "/root",
        "folder/",
        "folder//file",
        "../file",
        "folder/../file",
        r"folder\file",
        "C:/test",
        "bin/CON.txt",
        "aux",
        "COM¹.txt",
        "folder/file.",
        "folder/file ",
        "CONIN$",
        "file\nname",
        "file|name",
    ] {
        let mut manifest = valid_manifest();
        manifest["icon"] = json!(path);
        let runtime_valid = parse(&manifest).is_ok();
        assert_eq!(
            validator.is_valid(&manifest),
            runtime_valid,
            "path: {path:?}"
        );
    }
}

#[test]
/// Extension keys allow newlines consistently with the runtime; the Schema must not additionally
/// restrict plugin-private extension names.
fn extension_keys_use_the_same_prefix_rule_in_schema_and_runtime() {
    let mut manifest = valid_manifest();
    manifest["x-\n"] = json!({"nested":true});
    assert!(parse(&manifest).is_ok());
    let schema = schema::manifest_json_schema();
    assert!(
        jsonschema::validator_for(&schema)
            .unwrap()
            .is_valid(&manifest)
    );
}

#[test]
/// Manifest identity reserved names must match host PluginId::parse so the marketplace can build
/// entries the host can deserialize.
fn manifest_id_reserved_names_match_host_identity_rules() {
    let schema = schema::manifest_json_schema();
    let validator = jsonschema::validator_for(&schema).unwrap();
    // Windows reserved device names look only at the segment before the first dot, so samples where
    // the whole ID conflicts with a host directory name must all be rejected.
    let reserved_publishers = [
        "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
        "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9", "conin$",
        "conout$",
    ];
    for publisher in reserved_publishers {
        let mut manifest = valid_manifest();
        manifest["id"] = json!(format!("{publisher}.notes"));
        manifest["publisher"] = json!(publisher);
        assert!(
            parse(&manifest).is_err(),
            "runtime reserved publisher: {publisher}"
        );
        assert!(
            !validator.is_valid(&manifest),
            "schema reserved publisher: {publisher}"
        );
    }
    for id in [
        "state.json",
        "state-recovery-1.json",
        "state-recovery-.json",
    ] {
        let mut manifest = valid_manifest();
        manifest["id"] = json!(id);
        manifest["publisher"] = json!(id.split('.').next().unwrap());
        assert!(parse(&manifest).is_err(), "runtime state file: {id}");
        assert!(!validator.is_valid(&manifest), "schema state file: {id}");
    }
    // Reserved names look only at the segment before the first dot: a device name in the name slot
    // or with a prefix is still a legal identity; `com0` is not in either side's reserved list and
    // must not be additionally tightened by the Schema.
    for id in [
        "acme.notes",
        "acme.con",
        "acme.com1",
        "acme.lpt9",
        "console.notes",
        "companion.notes",
        "com0.notes",
        "stateless.json",
        "state-recovery.json",
    ] {
        let mut manifest = valid_manifest();
        manifest["id"] = json!(id);
        manifest["publisher"] = json!(id.split('.').next().unwrap());
        assert!(parse(&manifest).is_ok(), "runtime legal id: {id}");
        assert!(validator.is_valid(&manifest), "schema legal id: {id}");
    }
    // `kerminal` is not a device name, and `kerminal.con` does not trigger the reserved-name rule:
    // Official accepts it, while ThirdParty rejects only for the official namespace policy. The
    // reserved-name branch uses the same location manifest.id, so reason must be asserted too,
    // avoiding mistaking an identity-rule rejection for a policy rejection. The Schema constrains
    // only the identity shape and does not participate in source trust.
    let mut official = valid_manifest();
    official["id"] = json!("kerminal.con");
    official["publisher"] = json!("kerminal");
    let official_bytes = serde_json::to_vec(&official).unwrap();
    assert!(parse_manifest(&official_bytes, ManifestPolicy::Official).is_ok());
    match parse_manifest(&official_bytes, ManifestPolicy::ThirdParty) {
        Err(ProtocolError::Invalid { location, reason })
            if location == "manifest.id" && reason.contains("官方命名空间") => {}
        other => panic!("官方命名空间拒绝应来自 manifest.id 策略: {other:?}"),
    }
    assert!(validator.is_valid(&official));
    // Characters between the `state-recovery-` prefix and the `.json` suffix may only come from the
    // identity syntax allowlist; out-of-range samples are rejected on both sides for syntax, not
    // for a reserved name.
    let mut manifest = valid_manifest();
    manifest["id"] = json!("acme.state.json");
    manifest["publisher"] = json!("acme");
    assert!(parse(&manifest).is_err(), "runtime syntax: extra dot");
    assert!(!validator.is_valid(&manifest), "schema syntax: extra dot");
}

#[test]
/// All three collection kinds must choose exactly one data source; null and omitted for optional
/// fields have the same semantics.
fn collection_rpc_and_inline_sources_are_mutually_exclusive() {
    let schema = schema::native_view_json_schema();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let cases = [
        (None, Some(json!("$rows")), Some("items"), true),
        (Some(Value::Null), Some(json!("$rows")), None, true),
        (Some(json!("rpc")), None, Some("items"), true),
        (Some(json!("rpc")), Some(Value::Null), Some("items"), true),
        (
            Some(json!("rpc")),
            Some(json!("$rows")),
            Some("items"),
            false,
        ),
        (Some(json!("rpc")), None, None, false),
        (None, None, Some("items"), false),
        (Some(Value::Null), Some(Value::Null), Some("items"), false),
    ];
    for kind in ["list", "table", "tree"] {
        for (source, items, id, expected) in &cases {
            let mut node = match kind {
                "table" => {
                    json!({"type":kind,"key":"id","columns":[{"key":"name","title":"Name"}]})
                }
                _ => json!({"type":kind,"key":"id","title":"name"}),
            };
            if let Some(source) = source {
                node["source"] = source.clone();
            }
            if let Some(items) = items {
                node["items"] = items.clone();
            }
            if let Some(id) = id {
                node["id"] = json!(id);
            }
            let view = json!({"schema":1,"root":node});
            let runtime_valid = parse_native_view(&serde_json::to_vec(&view).unwrap()).is_ok();
            assert_eq!(runtime_valid, *expected, "runtime: {view}");
            assert_eq!(validator.is_valid(&view), *expected, "schema: {view}");
        }
    }
}

#[test]
/// The Oneshot runtime form shares platform binary validation and symlink protection with Sidecar,
/// and additionally constrains the optional timeout range.
///
/// @author kongweiguang
fn oneshot_runtime_validates_platforms_timeout_and_package_files() {
    let schema = schema::manifest_json_schema();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let mut manifest = valid_manifest();
    manifest["runtime"] = json!({
        "kind": "oneshot",
        "main": {
            "windows-x86_64": "bin/tool.exe",
            "linux-x86_64": "bin/tool"
        },
        "timeout_ms": 5000
    });
    let parsed = parse(&manifest).expect("valid oneshot manifest");
    assert!(parsed.runtime.is_oneshot());
    assert_eq!(parsed.runtime.oneshot_timeout_ms(), Some(5000));
    assert!(validator.is_valid(&manifest));

    for bad_timeout in [json!(0), json!(99), json!(300_001)] {
        let mut invalid = manifest.clone();
        invalid["runtime"]["timeout_ms"] = bad_timeout;
        assert!(parse(&invalid).is_err());
        assert!(!validator.is_valid(&invalid));
    }

    let mut any_platform = manifest.clone();
    any_platform["runtime"]["main"] = json!({"any": "bin/tool"});
    assert!(parse(&any_platform).is_err());
    assert!(!validator.is_valid(&any_platform));

    let temp = tempfile::tempdir().unwrap();
    write_file(
        temp.path(),
        MANIFEST_FILE_NAME,
        &serde_json::to_vec(&manifest).unwrap(),
    );
    assert!(validate_package(temp.path(), ManifestPolicy::ThirdParty).is_err());
    write_file(temp.path(), "bin/tool.exe", b"exe");
    let pkg = validate_package(temp.path(), ManifestPolicy::ThirdParty).expect("oneshot package");
    assert!(pkg.validate_for_platform(Platform::WindowsX86_64).is_ok());
    assert!(pkg.validate_for_platform(Platform::LinuxX86_64).is_err());
}

#[test]
/// `contributes.mcp_tools` validates the count cap, name rule, schema safety, and matches the
/// `mcp.call` contract.
///
/// @author kongweiguang
fn mcp_tools_contribution_and_rpc_contract_are_enforced() {
    let manifest_schema = schema::manifest_json_schema();
    let manifest_validator = jsonschema::validator_for(&manifest_schema).unwrap();
    let mut manifest = valid_manifest();
    manifest["contributes"] = json!({
        "mcp_tools": [{
            "name": "http_probe",
            "description": "Probe an HTTP endpoint",
            "input_schema": {
                "type": "object",
                "properties": {
                    "url": {"type": "string"}
                },
                "required": ["url"]
            }
        }]
    });
    let parsed = parse(&manifest).expect("valid mcp_tools");
    assert!(manifest_validator.is_valid(&manifest));
    let tool = &parsed.contributes.mcp_tools[0];
    assert!(
        tool.validate_arguments(&json!({"url": "https://example.com"}))
            .is_ok()
    );
    assert!(tool.validate_arguments(&json!({})).is_err());

    // Reject dotted names (avoiding downstream LLM/Agent hosts rejecting or silently dropping them),
    // while also validating that the fully exposed name is at most 64 characters.
    let mut dotted = manifest.clone();
    dotted["contributes"]["mcp_tools"][0]["name"] = json!("http.probe");
    assert!(parse(&dotted).is_err());
    assert!(!manifest_validator.is_valid(&dotted));

    let mut too_long = manifest.clone();
    too_long["contributes"]["mcp_tools"][0]["name"] = json!("a".repeat(55));
    assert!(parse(&too_long).is_err());
    assert!(!manifest_validator.is_valid(&too_long));

    // Duplicate names are rejected.
    let mut dup = manifest.clone();
    let entry = dup["contributes"]["mcp_tools"][0].clone();
    dup["contributes"]["mcp_tools"]
        .as_array_mut()
        .unwrap()
        .push(entry);
    assert!(parse(&dup).is_err());

    // Count cap exceeded is rejected.
    let mut too_many = manifest.clone();
    let list = (0..=MAX_MCP_TOOLS_PER_PLUGIN)
        .map(|i| {
            json!({
                "name": format!("tool_{i}"),
                "description": "Tool",
                "input_schema": {"type": "object"}
            })
        })
        .collect::<Vec<_>>();
    too_many["contributes"]["mcp_tools"] = Value::Array(list);
    assert!(parse(&too_many).is_err());
    assert!(!manifest_validator.is_valid(&too_many));

    // External $ref and non-object schemas are rejected.
    for bad_schema in [
        json!({"type": "string"}),
        json!({"type": "object", "$ref": "https://example.com/schema.json"}),
    ] {
        let mut bad = manifest.clone();
        bad["contributes"]["mcp_tools"][0]["input_schema"] = bad_schema;
        assert!(parse(&bad).is_err());
    }

    assert_eq!(PLUGIN_METHOD_MCP_CALL, "mcp.call");
    let rpc_schema = schema::rpc_json_schema();
    let rpc_validator = jsonschema::validator_for(&rpc_schema).unwrap();
    assert!(rpc_validator.is_valid(&json!({
        "jsonrpc": "2.0",
        "id": "h:1",
        "method": PLUGIN_METHOD_MCP_CALL,
        "params": {"tool": "http_probe", "arguments": {"url": "https://example.com"}}
    })));
}

#[test]
/// `HostOpenResult` stays backward compatible with the existing `tab` payload while strictly
/// validating the new `terminal` payload.
///
/// @author kongweiguang
fn host_open_result_supports_tab_and_validates_terminal_payload() {
    let tab: HostOpenResult =
        serde_json::from_value(json!({"tab": "result", "state": {"ok": true}})).expect("tab");
    assert!(matches!(tab, HostOpenResult::Tab(_)));

    let valid_terminal = json!({
        "kind": "terminal",
        "program": "ssh",
        "args": ["-p", "2222", "ops@example.com"],
        "cwd": "/var/tmp/work",
        "env": {"TERM": "xterm-256color"}
    });
    let parsed: HostOpenResult =
        serde_json::from_value(valid_terminal).expect("valid terminal result");
    match parsed {
        HostOpenResult::Terminal(terminal) => terminal.validate().expect("valid terminal"),
        _ => panic!("expected terminal variant"),
    }

    for invalid_payload in [
        json!({"kind": "terminal", "program": "  "}),
        json!({"kind": "terminal", "program": "ssh", "cwd": "relative/dir"}),
        json!({"kind": "terminal", "program": "ssh", "cwd": "/tmp/../etc"}),
        json!({"kind": "terminal", "program": "ssh", "env": {"LD_PRELOAD": "/tmp/evil.so"}}),
        json!({"kind": "terminal", "program": "ssh", "env": {"API_KEY": "secret-value"}}),
        json!({"kind": "terminal", "program": "ssh", "env": {"DATA": "-----BEGIN PRIVATE KEY-----"}}),
        json!({"kind": "terminal", "program": "ssh", "args": ["--key", "-----BEGIN RSA PRIVATE KEY-----"]}),
    ] {
        let parsed: HostOpenResult =
            serde_json::from_value(invalid_payload).expect("deserializes as terminal");
        let HostOpenResult::Terminal(terminal) = parsed else {
            panic!("expected terminal");
        };
        assert!(terminal.validate().is_err());
    }
}
