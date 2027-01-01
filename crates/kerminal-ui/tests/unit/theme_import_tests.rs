//! Regression tests for real file formats and rejection boundaries of the theme import parser.
//!
//! @author kongweiguang

use std::path::Path;

use kerminal_application::{PublicErrorCode, preferences::MAX_THEME_IMPORT_BYTES};

use super::{parse_theme, validate_theme_path};

/// The path returned by the file picker may not be readable yet; the format is determined only by the trailing extension, and the original file name is kept as a fallback name.
/// @author kongweiguang
#[test]
fn theme_import_validates_suffix_and_extracts_fallback_name() {
    for (path, extension) in [
        ("色盘/夜间.v2.iTermColors", "itermcolors"),
        ("色盘/夜间.v2.TOML", "toml"),
    ] {
        let (format, name) = validate_theme_path(Path::new(path)).expect("supported suffix");
        assert_eq!(format, extension);
        assert_eq!(name, "夜间.v2");
    }
    for path in [
        "色盘/夜间",
        ".toml",
        "夜间.toml.bak",
        "主题.itermcolors/夜间.xml",
    ] {
        let error = validate_theme_path(Path::new(path)).expect_err("unsupported suffix");
        assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    }
}

/// Generates a complete palette including the XML declaration, DOCTYPE, and extra components commonly found in iTerm2.
/// @author kongweiguang
fn itermcolors() -> String {
    let mut text = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>",
    );
    for name in (0..16).map(|index| format!("Ansi {index} Color")).chain([
        "Foreground Color".into(),
        "Background Color".into(),
        "Cursor Color".into(),
    ]) {
        text.push_str(&format!("<key>{name}</key><dict><key>Red Component</key><real>0.5</real><key>Green Component</key><real>0.0</real><key>Blue Component</key><real>1.0</real><key>Color Space</key><string>sRGB</string></dict>"));
    }
    text.push_str("</dict></plist>");
    text
}

/// Real plists may carry extra metadata; colors are still rounded from 0-1 into full RGB.
/// @author kongweiguang
#[test]
fn theme_import_itermcolors_converts_all_components() {
    let parsed = parse_theme("itermcolors", itermcolors().as_bytes(), "主题").expect("valid plist");
    let scheme = parsed.into_scheme("fixture".into());
    assert_eq!(scheme.name, "主题");
    assert_eq!(scheme.foreground, "#8000FF");
    assert!(scheme.ansi.iter().all(|color| color == "#8000FF"));
}

/// Plain standard TOML may span lines and use comments and literal quotes, but every color value must be independently complete.
/// @author kongweiguang
#[test]
fn theme_import_toml_accepts_multiline_arrays_and_comments() {
    let source = format!(
        "name = \"测试\\u4E3B题\"\nforeground = '#aabbcc'\nbackground = \"#000000\"\ncursor = \"#ffffff\"\nansi = [\n{}\n]\n",
        "  '#123456', # color\n".repeat(16)
    );
    let scheme = parse_theme("TOML", source.as_bytes(), "fallback")
        .expect("valid TOML")
        .into_scheme("id".into());
    assert_eq!(scheme.name, "测试主题");
    assert_eq!(scheme.foreground, "#AABBCC");
    assert_eq!(scheme.ansi.len(), 16);
}

/// Unknown, missing, duplicate, or corrupted fields must never produce a saveable palette.
/// @author kongweiguang
#[test]
fn theme_import_rejects_invalid_toml() {
    let valid = format!(
        "foreground=\"#FFFFFF\"\nbackground=\"#000000\"\ncursor=\"#ABCDEF\"\nansi=[{}]",
        vec!["\"#112233\""; 16].join(",")
    );
    for source in [
        valid.replace("#112233", "#11223G"),
        valid.replace("#ABCDEF", "#abc"),
        valid.replace("foreground=", "foreground=\"#FFFFFF\"\nforeground="),
        valid.replace("cursor=", "unknown="),
        format!("{valid}\nother = \"value\""),
        valid.replace("foreground=\"#FFFFFF\"", "foreground=\n\"#FFFFFF\""),
        valid.replace(",\"#112233\"", ""),
    ] {
        assert_eq!(
            parse_theme("toml", source.as_bytes(), "theme")
                .expect_err("invalid TOML")
                .public_code(),
            PublicErrorCode::Invalid
        );
    }
}

/// Missing colors, NaN, out-of-range values, and mismatched closing tags must not be tolerated into another theme.
/// @author kongweiguang
#[test]
fn theme_import_rejects_malformed_xml_and_components() {
    let valid = itermcolors();
    for source in [
        valid.replace("Ansi 15 Color", "Missing Color"),
        valid.replacen("<real>0.5</real>", "<real>NaN</real>", 1),
        valid.replacen("<real>0.5</real>", "<real>1.01</real>", 1),
        valid.replacen("</dict>", "</array>", 1),
        valid.replace(
            "<!DOCTYPE plist PUBLIC",
            "<!DOCTYPE plist [ <!ENTITY secret SYSTEM",
        ),
        valid.replace("<plist version=\"1.0\">", "<!--><plist version=\"1.0\">"),
        valid.replace("Ansi 0 Color", "Ansi &unknown; Color"),
        valid.replace("<!DOCTYPE plist PUBLIC", "<!DOCTYPE plist INVALID"),
        valid.replace("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "<??>"),
        valid.replace("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "<?xml?>"),
        valid.replace("encoding=\"UTF-8\"", "encoding=\"UTF-16\""),
    ] {
        assert_eq!(
            parse_theme("itermcolors", source.as_bytes(), "theme")
                .expect_err("invalid plist")
                .public_code(),
            PublicErrorCode::Invalid
        );
    }
}

/// XML built-in entities and numeric entities are decoded as Unicode; declared external sources are never accessed.
/// @author kongweiguang
#[test]
fn theme_import_xml_decodes_standard_entities() {
    let source = itermcolors().replace("Ansi 0 Color", "Ansi &#48; Color");
    let scheme = parse_theme("itermcolors", source.as_bytes(), "theme")
        .expect("valid entities")
        .into_scheme("id".into());
    assert_eq!(scheme.ansi[0], "#8000FF");
}

/// Untrusted truncation and random input must never trigger index out-of-bounds or recursive stack faults.
/// @author kongweiguang
#[test]
fn theme_import_malformed_inputs_never_panic() {
    let input = itermcolors();
    for offset in 0..input.len() {
        assert!(
            std::panic::catch_unwind(|| parse_theme(
                "itermcolors",
                &input.as_bytes()[..offset],
                "theme"
            ))
            .is_ok()
        );
    }
    let mut seed = 0x5A17_u32;
    for _ in 0..1000 {
        let mut bytes = Vec::new();
        for _ in 0..64 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            bytes.push((seed >> 24) as u8);
        }
        assert!(std::panic::catch_unwind(|| parse_theme("toml", &bytes, "theme")).is_ok());
        assert!(std::panic::catch_unwind(|| parse_theme("itermcolors", &bytes, "theme")).is_ok());
    }
}

/// Checks the byte budget with a parseable palette: import must still succeed exactly at the limit and fail with one extra byte.
/// @author kongweiguang
#[test]
fn theme_import_enforces_size_encoding_and_extension() {
    let mut bytes = itermcolors().into_bytes();
    bytes.resize(MAX_THEME_IMPORT_BYTES, b' ');
    parse_theme("itermcolors", &bytes, "theme").expect("at size limit");
    bytes.push(b' ');
    let error = parse_theme("itermcolors", &bytes, "theme").expect_err("over size limit");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    assert!(parse_theme("toml", &[0xff], "theme").is_err());
    assert!(parse_theme("json", b"{}", "theme").is_err());
}
