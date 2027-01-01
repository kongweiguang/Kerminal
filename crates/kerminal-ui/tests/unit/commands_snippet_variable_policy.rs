//! The editing and transformation of fragment variables must adhere to the escape strategies and sensitivity rules specified by the domain.
//!
//! @author kongweiguang

use kerminal_core::model::commands::{
    SnippetVariable, SnippetVariableKind, SnippetVariableRenderStrategy,
};

use super::{
    snippet_template_variable_names, supports_validated_raw, transition_snippet_variable_kind,
};

/// The compact editor synchronizes parameters according to the order in which they appear in the template. Only one definition with the same name will be retained.
///
/// @author kongweiguang
#[test]
fn compact_template_variables_follow_unique_placeholder_names() {
    assert_eq!(
        snippet_template_variable_names("echo {{ host }} {{port}} {{host}}"),
        vec!["host".to_owned(), "port".to_owned()]
    );
}

/// Invalid names do not generate persistent definitions. Additionally, nested curly braces follow the same search and matching rules as those in the main definition.
///
/// @author kongweiguang
#[test]
fn compact_template_variables_skip_invalid_placeholders() {
    assert_eq!(
        snippet_template_variable_names("{{_bad}} {{bad-name}} {{{valid_2}}}"),
        vec!["valid_2".to_owned()]
    );
}

/// The construction mechanism will cover both the fields defined as sensitive and the variables used in the original interpolation. It is important to ensure that the UI transitions follow the same domain rules.
///
/// @author kongweiguang
fn variable(
    kind: SnippetVariableKind,
    render_strategy: SnippetVariableRenderStrategy,
) -> SnippetVariable {
    SnippetVariable {
        name: "target".to_owned(),
        label: "Target".to_owned(),
        description: String::new(),
        kind,
        required: false,
        default_value: Some("persisted value".to_owned()),
        suggestions: vec!["first".to_owned(), "second".to_owned()],
        validation: Some("^[a-z]+$".to_owned()),
        render_strategy,
        sensitive: false,
    }
}

/// When switching to the "Secret" mode, both the default values and recommended settings must be cleared immediately. If you revert back to the normal mode, any previous settings will not be restored.
///
/// @author kongweiguang
#[test]
fn secret_transition_removes_persistable_values_permanently() {
    let initial = variable(
        SnippetVariableKind::Port,
        SnippetVariableRenderStrategy::ValidatedRaw,
    );
    let secret = transition_snippet_variable_kind(initial, SnippetVariableKind::Secret);

    assert_eq!(secret.kind, SnippetVariableKind::Secret);
    assert!(secret.sensitive);
    assert_eq!(secret.default_value, None);
    assert!(secret.suggestions.is_empty());
    assert_eq!(
        secret.render_strategy,
        SnippetVariableRenderStrategy::ShellArg
    );

    let text = transition_snippet_variable_kind(secret, SnippetVariableKind::Text);
    assert_eq!(text.kind, SnippetVariableKind::Text);
    assert!(!text.sensitive);
    assert_eq!(text.default_value, None);
    assert!(text.suggestions.is_empty());
}

/// “ValidatedRaw” is kept consistent with the allowed values defined in the domain. For other types, the value is revertted to the safe “ShellArg” state after the conversion.
///
/// @author kongweiguang
#[test]
fn validated_raw_is_limited_to_domain_supported_kinds() {
    let supported = [
        SnippetVariableKind::Port,
        SnippetVariableKind::Integer,
        SnippetVariableKind::Host,
        SnippetVariableKind::Service,
        SnippetVariableKind::Container,
        SnippetVariableKind::Enum,
    ];
    let unsupported = [
        SnippetVariableKind::Text,
        SnippetVariableKind::Path,
        SnippetVariableKind::Url,
        SnippetVariableKind::Secret,
        SnippetVariableKind::Raw,
    ];

    assert!(supported.into_iter().all(supports_validated_raw));
    assert!(
        unsupported
            .into_iter()
            .all(|kind| !supports_validated_raw(kind))
    );

    let transitioned = transition_snippet_variable_kind(
        variable(
            SnippetVariableKind::Port,
            SnippetVariableRenderStrategy::ValidatedRaw,
        ),
        SnippetVariableKind::Path,
    );
    assert_eq!(
        transitioned.render_strategy,
        SnippetVariableRenderStrategy::ShellArg
    );
}
