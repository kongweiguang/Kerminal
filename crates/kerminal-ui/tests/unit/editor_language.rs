//! Select the boundary tests using the file names. The system will use the built-in Tree-Sitter language for executing these tests.
//!
//! @author kongweiguang

use super::language_for_file_name;

#[test]
/// It’s common to use local and remote file names, which are mapped to the standard names defined by the GPUI Kit’s grammar.
fn known_extensions_resolve_case_insensitively() {
    assert_eq!(language_for_file_name("src/main.RS"), Some("rust"));
    assert_eq!(language_for_file_name("settings.JSON"), Some("json"));
    assert_eq!(language_for_file_name("C:\\repo\\app.tsx"), Some("tsx"));
    assert_eq!(language_for_file_name("/srv/config.yml"), Some("yaml"));
    assert_eq!(language_for_file_name("theme.scss"), Some("css"));
    assert_eq!(language_for_file_name("Makefile"), Some("make"));
}

#[test]
/// Keep the text in plain text mode when no suffixes indicating grammar rules are present. Do not attempt to infer the type of grammar rules based on the text.
fn unsupported_names_remain_plain_text() {
    assert_eq!(language_for_file_name("README"), None);
    assert_eq!(language_for_file_name("component.vue"), None);
}

#[test]
/// Common shell dotfiles can also be configured using the Bash grammar, without relying on file extensions.
fn shell_dotfiles_resolve_without_an_extension() {
    assert_eq!(language_for_file_name(".zshrc"), Some("bash"));
}
