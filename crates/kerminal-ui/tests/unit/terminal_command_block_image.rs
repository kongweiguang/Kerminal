//! Tested the export boundary of command-block images; the test results show that they remain outside the src directory.
//!
//! @author kongweiguang

use super::*;

/// SVG text must be escaped using XML-specific delimiters. Control characters should be removed according to established rules, ensuring that the text remains readable.
#[test]
fn svg_text_escapes_markup_and_terminal_controls() {
    let escaped = escape_xml_text("<script a=\"&\">\0\u{1b}中文");

    assert_eq!(escaped, "&lt;script a=&quot;&amp;&quot;&gt;� 中文");
}

/// Non-character data that is prohibited by XML 1.0 rules cannot be included in an SVG document through the escape layer.
#[test]
fn svg_text_replaces_xml_10_forbidden_noncharacters() {
    let escaped = escape_xml_text("a\u{fffe}\u{ffff}b");

    assert_eq!(escaped, "a��b");
    assert!(escaped.chars().all(is_valid_xml_10_character));
}

/// The image preview must be cropped to fit within the UTF-8 character range, and visible cropping markers should be retained.
///
/// @author kongweiguang
#[test]
fn svg_preview_truncates_at_utf8_boundary_and_marks_omission() {
    let long_text = "中".repeat(MAX_RENDER_BYTES / 3 + 2);
    let (svg, _, _) = build_svg_document(&long_text).expect("SVG document is bounded");

    assert!(svg.contains("内容已裁切"));
    assert!(svg.len() < MAX_RENDER_BYTES * 3);
    assert!(svg.contains("中"));
}

/// Non-ASCII characters are truncated according to the number of columns displayed on the terminal. Wide characters will not cause the output image to exceed the pixel budget.
#[test]
fn dimensions_and_line_width_are_bounded_for_wide_text() {
    let line = truncate_line_columns(&"界🙂".repeat(200), MAX_COLUMNS);
    let (width, height) = dimensions_for_lines(&[line]);

    assert!(width <= MAX_WIDTH);
    assert!(height <= MAX_HEIGHT);
    assert!(u64::from(width) * u64::from(height) <= MAX_PIXELS);
}

/// The channel conversion from BGR to PNG has been verified through real decoding, ensuring that the red and blue colors are not reversed after copying.
#[test]
fn bgra_encoder_produces_decodable_png_with_correct_channels() {
    let png = encode_bgra_png(&[0, 0, 255, 255], 1, 1).expect("one pixel encodes");

    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
        .expect("PNG can be decoded")
        .to_rgba8();
    assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0, 255]);
}

/// If the dimensions do not match those of the source buffer, encoding will be rejected, and no successful output file can be generated.
#[test]
fn bgra_encoder_rejects_invalid_buffer_and_excessive_dimensions() {
    assert_eq!(
        encode_bgra_png(&[0, 0, 0, 255], 2, 1),
        Err(ImageExportError::InvalidPixelBuffer)
    );
    assert_eq!(
        encode_bgra_png(&[], MAX_WIDTH, MAX_HEIGHT + 1),
        Err(ImageExportError::PixelBudgetExceeded)
    );
}

/// Documents can only be constructed from limited amounts of text. Empty contents and overly long texts are clearly not allowed.
#[test]
fn svg_document_rejects_empty_and_oversized_input() {
    assert_eq!(
        encode_command_block_png("", &gpui_kit::SvgRenderer::new(std::sync::Arc::new(()))),
        Err(ImageExportError::Empty)
    );
    assert_eq!(
        build_svg_document(&"x".repeat(MAX_SOURCE_BYTES + 1)),
        Err(ImageExportError::SourceTooLarge)
    );
}
