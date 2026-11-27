//! 主题导入解析器的真实文件格式与拒绝边界回归。
//!
//! @author kongweiguang

use std::path::Path;

use kerminal_application::{PublicErrorCode, preferences::MAX_THEME_IMPORT_BYTES};

use super::{parse_theme, validate_theme_path};

/// 文件选择器返回的路径可能尚不可读，只用末尾扩展名确定格式，并保留原文件名作为备用名。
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

/// 生成包含 iTerm2 常见 XML 声明、DOCTYPE 和额外组件的完整色盘。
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

/// 真实 plist 可包含额外元数据，颜色仍按 0–1 舍入为完整 RGB。
/// @author kongweiguang
#[test]
fn theme_import_itermcolors_converts_all_components() {
    let parsed = parse_theme("itermcolors", itermcolors().as_bytes(), "主题").expect("valid plist");
    let scheme = parsed.into_scheme("fixture".into());
    assert_eq!(scheme.name, "主题");
    assert_eq!(scheme.foreground, "#8000FF");
    assert!(scheme.ansi.iter().all(|color| color == "#8000FF"));
}

/// 标准简洁 TOML 可以跨行、注释和字面引号，但每个色值必须独立完整。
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

/// 未知、缺失、重复或损坏字段均不能生成可保存的色盘。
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

/// 缺失颜色、NaN、越界与错误闭合不能被容错为另一套主题。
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

/// XML 内建实体和数字实体按 Unicode 解码，不访问声明的外部来源。
/// @author kongweiguang
#[test]
fn theme_import_xml_decodes_standard_entities() {
    let source = itermcolors().replace("Ansi 0 Color", "Ansi &#48; Color");
    let scheme = parse_theme("itermcolors", source.as_bytes(), "theme")
        .expect("valid entities")
        .into_scheme("id".into());
    assert_eq!(scheme.ansi[0], "#8000FF");
}

/// 不可信截断和随机输入均不得触发索引越界或递归栈异常。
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

/// 选用可解析的色盘检验字节预算，确保刚好达到上限时仍可导入，多一个字节即拒绝。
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
