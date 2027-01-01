//! A narrow mapping from file names to the syntax highlighting language supported by the GPUI Kit.
//!
//! @author kongweiguang

/// Only those languages provided with the Kit along with `tree-sitter-languages` can be used. All languages with unknown suffixes will be treated as plain text.
pub(super) fn language_for_file_name(file_name: &str) -> Option<&'static str> {
    let name = file_name.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
    let language = match name.as_str() {
        "makefile" | "gnumakefile" => "make",
        ".bashrc" | ".bash_profile" | ".zshrc" | ".profile" => "bash",
        _ => match name.rsplit_once('.').map(|(_, extension)| extension)? {
            "astro" => "astro",
            "bash" | "sh" | "zsh" => "bash",
            "c" | "h" => "c",
            "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
            "cmake" => "cmake",
            "cs" => "csharp",
            "css" | "scss" => "css",
            "diff" | "patch" => "diff",
            "ejs" => "ejs",
            "ex" | "exs" => "elixir",
            "go" => "go",
            "graphql" | "gql" => "graphql",
            "htm" | "html" => "html",
            "java" => "java",
            "js" | "mjs" | "cjs" | "jsx" => "javascript",
            "json" | "jsonc" => "json",
            "kt" | "kts" | "ktm" => "kotlin",
            "lua" => "lua",
            "md" | "mdx" | "markdown" => "markdown",
            "php" | "php3" | "php4" | "php5" | "phtml" => "php",
            "proto" | "protobuf" => "proto",
            "py" | "pyi" => "python",
            "rb" => "ruby",
            "rs" => "rust",
            "scala" => "scala",
            "sql" => "sql",
            "svelte" => "svelte",
            "swift" => "swift",
            "toml" => "toml",
            "ts" | "mts" | "cts" => "typescript",
            "tsx" => "tsx",
            "yaml" | "yml" => "yaml",
            "zig" => "zig",
            _ => return None,
        },
    };
    Some(language)
}

#[cfg(test)]
#[path = "../../../tests/unit/editor_language.rs"]
mod tests;
