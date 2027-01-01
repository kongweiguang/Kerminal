//! Derive JSON Schema from the Rust contract for use by the SDK and editors.
//! @author kongweiguang

use serde_json::{Value, json};

use crate::{
    CancelParams, CommandContext, CommandRunParams, EventParams, HostOpenResult, HostOpenTabResult,
    HostOpenTerminalResult, HostOperationParams, HostTestResult, InitializeParams,
    InitializeResult, MAX_MCP_TOOLS_PER_PLUGIN, MAX_ONESHOT_TIMEOUT_MS,
    MAX_PLUGIN_MCP_LOCAL_TOOL_NAME_LEN, MAX_TERMINAL_OPEN_ARG_BYTES, MAX_TERMINAL_OPEN_ARGS,
    MAX_TERMINAL_OPEN_CWD_BYTES, MAX_TERMINAL_OPEN_ENV_ENTRIES, MAX_TERMINAL_OPEN_ENV_KEY_BYTES,
    MAX_TERMINAL_OPEN_ENV_VALUE_BYTES, MAX_TERMINAL_OPEN_PROGRAM_BYTES, MIN_ONESHOT_TIMEOUT_MS,
    McpCallParams, McpCallResult, NativeView, PluginIdentity, PluginManifest, ProgressParams,
    RpcMessage, ViewActionParams, ViewActionResult, ViewFetchParams, ViewFetchResult,
    ViewInstanceParams, ViewOpenParams, ViewOpenResult, ViewStateResult, ViewUpdateParams,
    ViewVisibilityParams,
};

#[derive(schemars::JsonSchema)]
#[allow(dead_code)]
struct RpcTypeCatalog {
    initialize: InitializeParams,
    initialize_result: InitializeResult,
    plugin_identity: PluginIdentity,
    view_open: ViewOpenParams,
    view_open_result: ViewOpenResult,
    view_visibility: ViewVisibilityParams,
    view_action: ViewActionParams,
    view_action_result: ViewActionResult,
    view_fetch: ViewFetchParams,
    view_fetch_result: ViewFetchResult,
    view_instance: ViewInstanceParams,
    view_state_result: ViewStateResult,
    view_update: ViewUpdateParams,
    command_run: CommandRunParams,
    command_context: CommandContext,
    host_operation: HostOperationParams,
    host_test_result: HostTestResult,
    host_open_result: HostOpenResult,
    host_open_tab_result: HostOpenTabResult,
    host_open_terminal_result: HostOpenTerminalResult,
    mcp_call: McpCallParams,
    mcp_call_result: McpCallResult,
    event: EventParams,
    cancel: CancelParams,
    progress: ProgressParams,
}

/// The manifest schema and runtime parsing share Rust types and extension field rules.
pub fn manifest_json_schema() -> Value {
    let mut schema: Value = schemars::schema_for!(PluginManifest).into();
    constrain_manifest_schema(&mut schema);
    strict_extensions(schema)
}

/// The native component schema is produced from the same node enum.
pub fn native_view_json_schema() -> Value {
    let mut schema: Value = schemars::schema_for!(NativeView).into();
    merge_native_node_properties(&mut schema);
    constrain_native_view_schema(&mut schema);
    strict_extensions(schema)
}

/// RPC envelope and request types stay consistent with the Rust protocol model.
pub fn rpc_json_schema() -> Value {
    let mut schema: Value = schemars::schema_for!(RpcMessage).into();
    let catalog: Value = schemars::schema_for!(RpcTypeCatalog).into();
    if let (Some(definitions), Some(extra)) = (
        schema.get_mut("$defs").and_then(Value::as_object_mut),
        catalog.get("$defs").and_then(Value::as_object),
    ) {
        definitions.extend(extra.clone());
        for name in ["RpcRequest", "RpcNotification", "RpcResponse"] {
            if let Some(properties) = definitions
                .get_mut(name)
                .and_then(|entry| entry.get_mut("properties"))
                .and_then(Value::as_object_mut)
            {
                properties.insert("jsonrpc".into(), json!({"type":"string", "const":"2.0"}));
            }
        }
        for name in ["RpcRequest", "RpcNotification"] {
            if let Some(message) = definitions.get_mut(name) {
                set_property_schema(message, "method", rpc_method_schema());
                set_property_schema(
                    message,
                    "params",
                    json!({"anyOf":[
                        {"type":"object","additionalProperties":true},
                        {"type":"array","items":true}
                    ]}),
                );
            }
        }
        if let Some(request) = definitions.get_mut("RpcRequest") {
            set_property_schema(request, "id", rpc_id_schema());
        }
        if let Some(response) = definitions
            .get_mut("RpcResponse")
            .and_then(Value::as_object_mut)
        {
            // Custom deserialization requires id to be explicitly present, and error must be an
            // object when present.
            if let Some(properties) = response
                .get_mut("properties")
                .and_then(Value::as_object_mut)
            {
                properties.insert("error".into(), json!({"$ref":"#/$defs/RpcError"}));
                properties.insert("id".into(), nullable(rpc_id_schema()));
            }
            let required = response.entry("required").or_insert_with(|| json!([]));
            if let Some(required) = required.as_array_mut()
                && !required.iter().any(|field| field == "id")
            {
                required.push(json!("id"));
            }
            response.insert(
                "oneOf".into(),
                json!([
                    {"required":["result"], "not":{"required":["error"]}, "properties":{"id":{"type":"string"}}},
                    {"required":["error"], "not":{"required":["result"]}}
                ]),
            );
        }
        if let Some(terminal) = definitions.get_mut("HostOpenTerminalResult") {
            set_property_schema(
                terminal,
                "program",
                text_schema(MAX_TERMINAL_OPEN_PROGRAM_BYTES),
            );
            set_property_schema(
                terminal,
                "args",
                json!({
                    "type": "array",
                    "maxItems": MAX_TERMINAL_OPEN_ARGS,
                    "items": text_schema(MAX_TERMINAL_OPEN_ARG_BYTES),
                }),
            );
            set_property_schema(
                terminal,
                "cwd",
                nullable(text_schema(MAX_TERMINAL_OPEN_CWD_BYTES)),
            );
            set_property_schema(
                terminal,
                "env",
                json!({
                    "type": "object",
                    "maxProperties": MAX_TERMINAL_OPEN_ENV_ENTRIES,
                    "propertyNames": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_TERMINAL_OPEN_ENV_KEY_BYTES,
                        "pattern": r"^[^\u0000-\u0020\u007F=]+$"
                    },
                    "additionalProperties": {
                        "type": "string",
                        "maxLength": MAX_TERMINAL_OPEN_ENV_VALUE_BYTES,
                        "not": {"pattern": r"[\u0000-\u001F\u007F-\u009F]"}
                    }
                }),
            );
        }
    }
    schema
}

/// The runtime accepts a null option, but null must not bypass specific field rules when present.
fn nullable(schema: Value) -> Value {
    json!({"anyOf":[schema, {"type":"null"}]})
}

/// Local IDs use only ASCII, so the schema character count matches the runtime byte count.
fn local_id_schema(max: usize) -> Value {
    json!({"type":"string", "minLength":1, "maxLength":max,
           "pattern":r"^[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?$",
           "not":{"pattern":r"[^A-Za-z0-9._-]"}})
}

/// MCP tool names forbid dots and are restricted to the cross-host-safe ASCII charset, shared with
/// `is_valid_mcp_tool_name`.
///
/// @author kongweiguang
fn mcp_tool_name_schema(max: usize) -> Value {
    json!({"type":"string", "minLength":1, "maxLength":max,
           "pattern":r"^[A-Za-z0-9](?:[A-Za-z0-9_-]*[A-Za-z0-9])?$",
           "not":{"pattern":r"[^A-Za-z0-9_-]"}})
}

/// Bindings allow only object key chains; the read-only form's length limit does not include the
/// leading $.
fn binding_schema(read_only: bool) -> Value {
    let (pattern, invalid, max) = if read_only {
        (
            r"^\$[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)*$",
            r"[^A-Za-z0-9_.$-]",
            257,
        )
    } else {
        (
            r"^[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)*$",
            r"[^A-Za-z0-9_.-]",
            256,
        )
    };
    json!({"type":"string", "maxLength":max, "pattern":pattern, "not":{"pattern":invalid}})
}

/// Text allows Unicode but cannot be only whitespace or contain control characters.
fn text_schema(max: usize) -> Value {
    json!({"type":"string", "minLength":1, "maxLength":max,
           "pattern":r"[^\u0009-\u000D\u0020\u0085\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000]",
           "not":{"pattern":r"[\u0000-\u001F\u007F-\u009F]"}})
}

/// Static constraints for package-relative paths are cross-platform consistent; actual resource
/// existence is still checked by the package validator.
fn package_path_schema() -> Value {
    json!({"type":"string", "minLength":1, "allOf":[
        {"not":{"pattern":r"(^/|/$|//)"}},
        {"not":{"pattern":r#"[\\:<>"|?*\u0000-\u001F\u007F-\u009F]"#}},
        {"not":{"pattern":r"(^|/)(?:\.{1,2}|[^/]*[. ])(?:/|$)"}},
        {"not":{"pattern":r"(^|/)(?:[Cc][Oo][Nn]|[Pp][Rr][Nn]|[Aa][Uu][Xx]|[Nn][Uu][Ll]|[Cc][Oo][Nn][Ii][Nn]\$|[Cc][Oo][Nn][Oo][Uu][Tt]\$|[Cc][Oo][Mm][1-9¹²³]|[Ll][Pp][Tt][1-9¹²³])(?:\.[^/]*)?(?:/|$)"}}
    ]})
}

/// Icon declarations allow two mutually exclusive sources: a package-relative path or a
/// host-built-in icon name.
///
/// The runtime uses the same classifier to decide "whether a package file is needed", and the
/// static schema must relax in sync; otherwise plugin authors validating by schema would reject
/// valid built-in icon names. Built-in names accept only ASCII letters, digits, and hyphens,
/// sharing the same charset as `classify_icon_reference`.
fn icon_schema() -> Value {
    json!({"anyOf": [
        package_path_schema(),
        {
            "type":"string",
            "minLength":1,
            "maxLength":64,
            "pattern": r"^[A-Za-z0-9-]+$"
        }
    ]})
}

/// RPC requests and responses share the bidirectional ID format; the initiator prefix is still
/// verified by the host by direction.
fn rpc_id_schema() -> Value {
    json!({"type":"string", "minLength":3, "maxLength":128,
           "pattern":r"^(?:h:|p:)", "not":{"pattern":r"[\u0000-\u001F\u007F-\u009F]"}})
}

/// Method length and control-character constraints cannot be left only to the runtime, otherwise
/// editors would accept invalid envelopes.
fn rpc_method_schema() -> Value {
    json!({"type":"string", "minLength":1, "maxLength":128,
           "not":{"pattern":r"[\u0000-\u001F\u007F-\u009F]"}})
}

/// Overwrite only the shape of existing fields, avoiding quietly generating undeclared properties
/// when new nodes are added.
fn set_property_schema(object: &mut Value, name: &str, schema: Value) {
    if let Some(property) = object
        .get_mut("properties")
        .and_then(|value| value.get_mut(name))
    {
        *property = schema;
    }
}

/// Put local static constraints into the manifest Schema; cross-field identity and source trust
/// are still checked by the runtime.
fn constrain_manifest_schema(schema: &mut Value) {
    set_property_schema(schema, "schema", json!({"type":"integer", "const":1}));
    set_property_schema(
        schema,
        "id",
        // The double not is wrapped in allOf: beyond syntax rejection, it must mirror the domain
        // PluginId::parse reserved-name rules—Windows reserved device names look only at the segment
        // before the first dot (`conin$` etc. containing $ are actually already rejected by syntax,
        // kept here to correspond one-to-one with the domain list and avoid missing them if syntax
        // is relaxed later), and `state.json` and `state-recovery-*.json` are fixed names of host
        // state files.
        json!({"type":"string", "allOf":[
        {"not":{"pattern":r"[^a-z0-9.-]"}},
        {"not":{"anyOf":[
        {"pattern":r"^(?:con|prn|aux|nul|com[1-9]|lpt[1-9]|conin\$|conout\$)(?:\.[a-z0-9][a-z0-9-]{1,62})?$"},
        {"pattern":r"^state\.json$"},
        {"pattern":r"^state-recovery-[a-z0-9-]*\.json$"}
        ]}}
        ],
        "pattern":r"^[a-z0-9][a-z0-9-]{1,38}\.[a-z0-9][a-z0-9-]{1,62}$"}),
    );
    set_property_schema(
        schema,
        "publisher",
        json!({"type":"string",
        "pattern":r"^[a-z0-9][a-z0-9-]{1,38}$", "not":{"pattern":r"[^a-z0-9-]"}}),
    );
    set_property_schema(schema, "api", json!({"type":"string", "maxLength":256}));
    set_property_schema(schema, "license", nullable(text_schema(256)));
    let mut repository = text_schema(2048);
    repository["pattern"] = json!(r"^https://");
    set_property_schema(schema, "repository", nullable(repository));
    set_property_schema(schema, "icon", nullable(icon_schema()));
    set_property_schema(schema, "l10n", nullable(package_path_schema()));
    for name in ["name", "description"] {
        set_property_schema(
            schema,
            name,
            json!({"type":"object", "required":["en"],
            "maxProperties":128, "propertyNames":text_schema(64), "additionalProperties":text_schema(4096)}),
        );
    }
    if let Some(categories) = schema.pointer_mut("/properties/categories") {
        categories["items"] = local_id_schema(128);
    }
    if let Some(permissions) = schema.pointer_mut("/properties/permissions") {
        // Permissions have degraded to a display description; duplicates are no longer rejected by
        // the installer, and the schema should not tighten either.
        permissions["items"] = json!({"type":"string"});
    }
    if let Some(views) = schema.pointer_mut("/properties/views") {
        views["propertyNames"] = local_id_schema(128);
    }
    let Some(definitions) = schema.get_mut("$defs").and_then(Value::as_object_mut) else {
        return;
    };
    for name in [
        "ToolContribution",
        "TabContribution",
        "HostTypeContribution",
        "CommandContribution",
    ] {
        if let Some(contribution) = definitions.get_mut(name) {
            set_property_schema(contribution, "id", local_id_schema(63));
            set_property_schema(contribution, "title", text_schema(512));
            // Only tool icons may declare a built-in name; other contributions' icons remain limited
            // to package resources, because their render paths are not yet wired to the built-in
            // icon catalog.
            let icon = if name == "ToolContribution" {
                icon_schema()
            } else {
                package_path_schema()
            };
            set_property_schema(contribution, "icon", nullable(icon));
            set_property_schema(contribution, "schema", package_path_schema());
            set_property_schema(contribution, "keybinding", nullable(text_schema(128)));
            if name == "TabContribution" {
                set_property_schema(
                    contribution,
                    "state_version",
                    json!({"type":"integer","minimum":1,"maximum":u32::MAX}),
                );
            }
        }
    }
    if let Some(settings) = definitions.get_mut("SettingsContribution") {
        set_property_schema(settings, "schema", package_path_schema());
    }
    if let Some(contributions) = definitions.get_mut("Contributions")
        && let Some(mcp_tools) = contributions.pointer_mut("/properties/mcp_tools")
    {
        mcp_tools["maxItems"] = json!(MAX_MCP_TOOLS_PER_PLUGIN);
    }
    if let Some(mcp_tool) = definitions.get_mut("McpToolContribution") {
        set_property_schema(
            mcp_tool,
            "name",
            mcp_tool_name_schema(MAX_PLUGIN_MCP_LOCAL_TOOL_NAME_LEN),
        );
        set_property_schema(mcp_tool, "description", text_schema(1024));
        set_property_schema(
            mcp_tool,
            "input_schema",
            json!({"type":"object", "required":["type"], "additionalProperties": true}),
        );
    }
    if let Some(variants) = definitions
        .get_mut("PluginRuntime")
        .and_then(|value| value.get_mut("oneOf"))
        .and_then(Value::as_array_mut)
    {
        for variant in variants {
            let kind = variant
                .pointer("/properties/kind/const")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if matches!(kind.as_deref(), Some("sidecar" | "oneshot"))
                && let Some(main) = variant.pointer_mut("/properties/main")
            {
                main["minProperties"] = json!(1);
                if let Some(platforms) = main.get_mut("properties").and_then(Value::as_object_mut) {
                    platforms.remove("any");
                    for path in platforms.values_mut() {
                        *path = package_path_schema();
                    }
                }
            }
            if kind.as_deref() == Some("oneshot") {
                set_property_schema(
                    variant,
                    "timeout_ms",
                    nullable(json!({
                        "type": "integer",
                        "minimum": MIN_ONESHOT_TIMEOUT_MS,
                        "maximum": MAX_ONESHOT_TIMEOUT_MS
                    })),
                );
            }
        }
    }
    if let Some(variants) = definitions
        .get_mut("ViewDefinition")
        .and_then(|value| value.get_mut("oneOf"))
        .and_then(Value::as_array_mut)
    {
        for variant in variants {
            set_property_schema(variant, "file", package_path_schema());
        }
    }
}

/// Write single-node constraints into the Schema; collection sources are expressed as mutually
/// exclusive branches where null equals omitted; cross-node constraints are checked by the host.
fn constrain_native_view_schema(schema: &mut Value) {
    set_property_schema(schema, "schema", json!({"type":"integer","const":1}));
    let Some(definitions) = schema.get_mut("$defs").and_then(Value::as_object_mut) else {
        return;
    };
    if let Some(variants) = definitions
        .get_mut("NativeNode")
        .and_then(|value| value.get_mut("oneOf"))
        .and_then(Value::as_array_mut)
    {
        for variant in variants {
            set_property_schema(variant, "id", nullable(local_id_schema(128)));
            set_property_schema(variant, "visible", nullable(binding_schema(true)));
            let kind = variant
                .pointer("/properties/type/const")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            match kind.as_str() {
                "scroll" => {
                    set_property_schema(variant, "action_error", nullable(binding_schema(true)));
                    set_property_schema(
                        variant,
                        "appearance",
                        nullable(json!({"type":"string","enum":["inset"]})),
                    );
                }
                "row" => {
                    set_property_schema(
                        variant,
                        "appearance",
                        nullable(
                            json!({"type":"string","enum":["header","stretch-first","between"]}),
                        ),
                    );
                }
                "toolbar" => {
                    set_property_schema(
                        variant,
                        "appearance",
                        nullable(json!({"type":"string","enum":["header"]})),
                    );
                }
                "section" => {
                    set_property_schema(
                        variant,
                        "appearance",
                        nullable(json!({"type":"string","enum":["grouped"]})),
                    );
                }
                "text" | "badge" | "notice" => {
                    set_property_schema(
                        variant,
                        "appearance",
                        nullable(
                            json!({"type":"string","enum":["title","label","caption","centered-caption","value","mono"]}),
                        ),
                    );
                }
                "keyvalue" => {
                    set_property_schema(variant, "label", text_schema(512));
                    set_property_schema(variant, "value", text_schema(4096));
                }
                "input" | "textarea" | "number" | "select" | "switch" | "checkbox" | "path"
                | "secret" => {
                    set_property_schema(variant, "bind", binding_schema(false));
                    set_property_schema(variant, "on_submit", nullable(local_id_schema(128)));
                    set_property_schema(variant, "on_change", nullable(local_id_schema(128)));
                    set_property_schema(variant, "select_options", nullable(binding_schema(true)));
                }
                "split" => {
                    if let Some(children) = variant.pointer_mut("/properties/children") {
                        children["minItems"] = json!(2);
                    }
                }
                "button" => {
                    set_property_schema(variant, "action", local_id_schema(128));
                    set_property_schema(variant, "busy", nullable(binding_schema(true)));
                    set_property_schema(variant, "requires_text", nullable(binding_schema(true)));
                    variant["allOf"] = json!([{"anyOf":[
                        {"required":["label"],"properties":{"label":{"type":"string"}}},
                        {"required":["icon"],"properties":{"icon":{"type":"string"}}}
                    ]}]);
                }
                "list" | "table" | "tree" => {
                    set_property_schema(variant, "items", nullable(binding_schema(true)));
                    set_property_schema(variant, "key", binding_schema(false));
                    set_property_schema(variant, "on_activate", nullable(local_id_schema(128)));
                    if kind != "table" {
                        set_property_schema(variant, "title", binding_schema(false));
                    }
                    if kind == "list" {
                        set_property_schema(
                            variant,
                            "appearance",
                            nullable(json!({"type":"string","enum":["flat-copy-list"]})),
                        );
                        set_property_schema(
                            variant,
                            "selected_binding",
                            nullable(binding_schema(true)),
                        );
                        set_property_schema(
                            variant,
                            "copied_binding",
                            nullable(binding_schema(true)),
                        );
                        set_property_schema(variant, "row_action", nullable(local_id_schema(128)));
                    }
                    if kind == "table"
                        && let Some(columns) = variant.pointer_mut("/properties/columns")
                    {
                        columns["minItems"] = json!(1);
                    }
                    variant["allOf"] = json!([{"oneOf":[
                        {"required":["id","source"],"properties":{
                            "id":{"type":"string"},
                            "source":{"const":"rpc"},
                            "items":{"type":"null"}
                        }},
                        {"required":["items"],"properties":{
                            "items":{"type":"string"},
                            "source":{"type":"null"}
                        }}
                    ]}]);
                }
                "form" => {
                    set_property_schema(variant, "bind", nullable(binding_schema(false)));
                    set_property_schema(variant, "schema", package_path_schema());
                }
                // The matrix can only be a read-only binding in instance data; static literals do
                // not enter the Schema. The concrete matrix content is validated by the host before
                // rendering; the Schema only constrains binding and label shapes.
                "qrcode" => {
                    set_property_schema(variant, "matrix", binding_schema(true));
                    set_property_schema(variant, "label", nullable(text_schema(512)));
                }
                _ => {}
            }
        }
    }
    for name in [
        "TabPane",
        "MenuItem",
        "SelectOption",
        "EmptyState",
        "TableColumn",
    ] {
        if let Some(item) = definitions.get_mut(name) {
            match name {
                "TabPane" => {
                    set_property_schema(item, "id", local_id_schema(128));
                    set_property_schema(item, "title", text_schema(512));
                }
                "MenuItem" => {
                    set_property_schema(item, "action", local_id_schema(128));
                    set_property_schema(item, "label", text_schema(512));
                }
                "SelectOption" => set_property_schema(item, "label", text_schema(512)),
                "EmptyState" => set_property_schema(item, "title", text_schema(512)),
                "TableColumn" => {
                    set_property_schema(item, "key", binding_schema(false));
                    set_property_schema(item, "title", text_schema(512));
                }
                _ => {}
            }
        }
    }
}

/// Flattened shared fields from serde also belong to each node branch; only after merging can
/// extra fields be correctly restricted.
fn merge_native_node_properties(schema: &mut Value) {
    let Some(node) = schema
        .pointer_mut("/$defs/NativeNode")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let Some(shared) = node.get("properties").and_then(Value::as_object).cloned() else {
        return;
    };
    let Some(variants) = node.get_mut("oneOf").and_then(Value::as_array_mut) else {
        return;
    };
    for variant in variants {
        if let Some(properties) = variant.get_mut("properties").and_then(Value::as_object_mut) {
            properties.extend(shared.clone());
        }
    }
}

/// The flat extension map of structural objects allows only x- keys; ordinary data dictionaries
/// are not subject to this restriction.
fn strict_extensions(mut schema: Value) -> Value {
    match &mut schema {
        Value::Object(object) => {
            let object_with_fields =
                object.contains_key("properties") && object.get("type") == Some(&json!("object"));
            if object_with_fields
                && object
                    .get("additionalProperties")
                    .is_some_and(|value| value == &json!(true) || value == &json!({}))
            {
                object.insert("patternProperties".into(), json!({r"^x-[\s\S]+": {}}));
                object.insert("additionalProperties".into(), json!(false));
            }
            for value in object.values_mut() {
                *value = strict_extensions(std::mem::take(value));
            }
        }
        Value::Array(values) => {
            for value in values {
                *value = strict_extensions(std::mem::take(value));
            }
        }
        _ => {}
    }
    schema
}
