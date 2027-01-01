//! Fragment rendering performs variable validation and target shell escaping before the splicing command.
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use kerminal_core::commands::{
    SnippetRenderDialect, direct_snippet_catalog_command, direct_snippet_command,
    render_snippet_definition,
};
use kerminal_core::model::commands::{
    SnippetCatalogItem, SnippetCatalogOrigin, SnippetContextBinding, SnippetContextBindingKind,
    SnippetDefaultAction, SnippetDefinition, SnippetRisk, SnippetScope, SnippetVariable,
    SnippetVariableKind, SnippetVariableRenderStrategy,
};
use kerminal_core::model::connections::RemoteShellDialect;

/// POSIX pathnames are always referred to as parameters, and spaces are not used as command separators.
#[test]
fn render_quotes_shell_argument() {
    let definition = snippet(SnippetVariableRenderStrategy::ShellArg);
    let values = BTreeMap::from([("path".to_owned(), "folder with spaces".to_owned())]);

    let result = render_snippet_definition(&definition, &values, SnippetRenderDialect::Posix)
        .expect("valid path should render");

    assert_eq!(result.command, "echo 'folder with spaces'");
    assert!(!result.sensitive);
}

/// `ValidatedRaw` Rejects command delimiters. Even if additional regular expression rules are defined, the injection text will not be executed.
#[test]
fn validated_raw_rejects_shell_metacharacters() {
    let definition = snippet(SnippetVariableRenderStrategy::ValidatedRaw);
    let values = BTreeMap::from([("path".to_owned(), "value; touch marker".to_owned())]);

    assert!(render_snippet_definition(&definition, &values, SnippetRenderDialect::Posix).is_err());
}

/// If the required variables are missing, the generation of executable commands will be rejected to prevent template placeholders from being expanded by the shell.
#[test]
fn render_rejects_missing_required_variable() {
    let definition = snippet(SnippetVariableRenderStrategy::ShellArg);

    assert!(
        render_snippet_definition(&definition, &BTreeMap::new(), SnippetRenderDialect::Posix)
            .is_err()
    );
}

/// In the Fish syntax, the backslash and single quotes are treated according to the local dialect. The command substitution syntax remains literal as before.
///
/// @author kongweiguang
#[test]
fn fish_argument_quotes_backslash_quote_and_substitution() {
    let definition = snippet(SnippetVariableRenderStrategy::ShellArg);
    let values = BTreeMap::from([("path".to_owned(), "目录\\子项'$(touch marker)".to_owned())]);

    let rendered = render_snippet_definition(&definition, &values, SnippetRenderDialect::Fish)
        .expect("Fish path argument should be rendered");

    assert_eq!(rendered.command, r"echo '目录\\子项\'$(touch marker)'");
}

/// Path is a value type, while ShellArg is a rendering strategy. Neither of them relaxes the old contract's restrictions on line separators and NUL characters.
///
/// @author kongweiguang
#[test]
fn shell_argument_path_rejects_line_and_nul_controls() {
    let definition = snippet(SnippetVariableRenderStrategy::ShellArg);

    for (label, control) in [("LF", "\n"), ("CR", "\r"), ("NUL", "\0")] {
        let values = BTreeMap::from([("path".to_owned(), format!("目录{control}子项"))]);
        let result = render_snippet_definition(&definition, &values, SnippetRenderDialect::Fish);

        assert!(
            result.is_err(),
            "{label} must remain invalid for a path argument"
        );
    }
}

/// Unconfirmed shell dialects cannot be returned to POSIX quoting, to prevent erroneous escape sequences from becoming executable exploits.
///
/// @author kongweiguang
#[test]
fn unknown_shell_dialect_is_rejected() {
    assert!(SnippetRenderDialect::from_trusted_shell(RemoteShellDialect::Unknown).is_err());
}

/// Directly send the remaining placeholders, and skip checks for scope, context, variable types, and regex.
///
/// @author kongweiguang
#[test]
fn direct_render_sends_unknown_shell_and_unvalidated_values() {
    let mut definition = snippet(SnippetVariableRenderStrategy::ValidatedRaw);
    definition.scope = SnippetScope::Local;
    definition.context_bindings = vec![SnippetContextBinding {
        kind: SnippetContextBindingKind::Host,
        target_id: Some("different-host".to_owned()),
    }];
    definition.variables[0].kind = SnippetVariableKind::Port;
    definition.variables[0].validation = Some("[invalid regex".to_owned());
    definition.command.push_str(" {{missing}}\n");
    let values = BTreeMap::from([("path".to_owned(), "not-a-port; run anyway".to_owned())]);

    let rendered = direct_snippet_command(&definition, &values);

    assert_eq!(
        rendered.command,
        "echo not-a-port; run anyway {{missing}}\n"
    );
    assert!(!rendered.sensitive);
}

/// The built-in directory uses placeholder blanks; the name of the main file is reused for normalization, ensuring that the replacement values are not interpreted a second time.
///
/// @author kongweiguang
#[test]
fn direct_render_accepts_spaced_placeholders_without_recursive_expansion() {
    let mut definition = snippet(SnippetVariableRenderStrategy::ShellArg);
    definition.command = "echo {{ path }} {{path}} {{\tpath\t}} {{ missing }}".to_owned();
    definition.variables[0].sensitive = true;
    let values = BTreeMap::from([("path".to_owned(), "127.0.0.1 {{missing}}".to_owned())]);

    let rendered = direct_snippet_command(&definition, &values);

    assert_eq!(
        rendered.command,
        "echo 127.0.0.1 {{missing}} 127.0.0.1 {{missing}} 127.0.0.1 {{missing}} {{ missing }}"
    );
    assert!(rendered.sensitive);
}

/// Directory item descriptions and shell statements are only for display purposes. Directory sensitivity markers still prevent certain actions from being performed.
///
/// @author kongweiguang
#[test]
fn direct_catalog_render_ignores_platform_shell_metadata_and_preserves_sensitive() {
    let definition = snippet(SnippetVariableRenderStrategy::ShellArg);
    let item = SnippetCatalogItem {
        id: definition.id.clone(),
        origin: SnippetCatalogOrigin::Builtin,
        title: definition.title.clone(),
        description: String::new(),
        template: "echo {{path}}".to_owned(),
        category: String::new(),
        pack: String::new(),
        tags: Vec::new(),
        scope: SnippetScope::Ssh,
        platforms: vec!["windows".to_owned()],
        shells: vec!["powershell".to_owned()],
        capabilities: Vec::new(),
        risk: SnippetRisk::Inspect,
        sensitive: true,
        duration: String::new(),
        default_action: SnippetDefaultAction::Run,
        variables: definition.variables,
        context_bindings: vec![SnippetContextBinding {
            kind: SnippetContextBindingKind::HostGroup,
            target_id: Some("unmatched-group".to_owned()),
        }],
        derived_from: None,
        catalog_version: None,
        command_spec: None,
        owner: None,
        tested_version: None,
        source_name: None,
        source_url: None,
        deprecated: false,
        favorite: false,
        use_count: 0,
        last_used_at_unix_ms: None,
        sort_order: 0,
        updated_at: String::new(),
    };
    let values = BTreeMap::from([("path".to_owned(), "unquoted value".to_owned())]);

    let rendered = direct_snippet_catalog_command(&item, &values);

    assert_eq!(rendered.command, "echo unquoted value");
    assert!(rendered.sensitive);
}

/// Construct the smallest valid segment with a path parameter. The test target only needs to change the render strategy to achieve the desired results.
fn snippet(render_strategy: SnippetVariableRenderStrategy) -> SnippetDefinition {
    SnippetDefinition {
        id: "echo-path".to_owned(),
        title: "输出路径".to_owned(),
        command: "echo {{path}}".to_owned(),
        description: None,
        tags: Vec::new(),
        sort_order: 0,
        scope: SnippetScope::Any,
        category: None,
        risk: SnippetRisk::Inspect,
        default_action: SnippetDefaultAction::Insert,
        variables: vec![SnippetVariable {
            name: "path".to_owned(),
            label: "路径".to_owned(),
            description: String::new(),
            kind: SnippetVariableKind::Path,
            required: true,
            default_value: None,
            suggestions: Vec::new(),
            validation: None,
            render_strategy,
            sensitive: false,
        }],
        context_bindings: Vec::new(),
        derived_from: None,
    }
}
