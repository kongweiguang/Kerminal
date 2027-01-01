//! A pure-format regression test of the RDP system clipboard, without accessing the actual clipboard.
//!
//! @author kongweiguang

use image::{Rgba, RgbaImage};
use kerminal_infrastructure::platform::rdp_clipboard::{
    dropfiles::{decode_dropfiles, encode_dropfiles},
    image::{MAX_IMAGE_BYTES, decode_png, dib_to_png, encode_png, png_to_dib},
};

/// The order in which files and Chinese pathnames are stored is important. If a pathname lacks certain components at the end, it cannot be considered a complete path.
#[test]
fn rdp_clipboard_dropfiles_round_trip_and_reject_truncation() {
    let root = std::env::temp_dir();
    for paths in [
        vec![root.join("单个文件.txt")],
        vec![root.join("目录"), root.join("你好.png")],
    ] {
        let encoded = encode_dropfiles(&paths).expect("encode");
        assert_eq!(decode_dropfiles(&encoded).expect("decode"), paths);
        assert!(decode_dropfiles(&encoded[..encoded.len() - 2]).is_err());
        assert!(decode_dropfiles(&encoded[..19]).is_err());
        let mut invalid_offset = encoded.clone();
        invalid_offset[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_dropfiles(&invalid_offset).is_err());
    }
    assert!(encode_dropfiles(&[]).is_err());
}

/// The traditional ANSI path format also requires two NUL characters at the end, and it is not possible to bypass the absolute path requirements.
#[test]
fn rdp_clipboard_dropfiles_ansi_and_bad_paths() {
    let path = std::env::temp_dir().join("rdp-ansi.txt");
    let Some(text) = path.to_str().filter(|text| text.is_ascii()) else {
        return;
    };
    let mut bytes = vec![0u8; 20];
    bytes[..4].copy_from_slice(&20u32.to_le_bytes());
    bytes.extend_from_slice(text.as_bytes());
    bytes.extend_from_slice(&[0, 0]);
    assert_eq!(decode_dropfiles(&bytes).expect("ANSI"), vec![path]);
    bytes.pop();
    assert!(decode_dropfiles(&bytes).is_err());
    assert!(encode_dropfiles(&["relative.txt".into()]).is_err());
}

/// PNG and DIB formats are processed simultaneously, with attention paid to the direction of lines, color order, and transparency of pixels.
#[test]
fn rdp_clipboard_png_dib_preserves_pixels_and_alpha() {
    let mut original = RgbaImage::new(2, 2);
    original.put_pixel(0, 0, Rgba([255, 4, 9, 255]));
    original.put_pixel(1, 0, Rgba([3, 200, 5, 99]));
    original.put_pixel(0, 1, Rgba([7, 8, 240, 0]));
    original.put_pixel(1, 1, Rgba([100, 90, 80, 128]));
    let png = encode_png(original.clone()).expect("PNG");
    let dib = png_to_dib(&png).expect("DIB");
    let result = decode_png(&dib_to_png(&dib).expect("PNG again")).expect("decode");
    assert_eq!(result, original);
}

/// The row filling and bottom-up order of the 24-bit DIB must be consistent with those used in Windows.
#[test]
fn rdp_clipboard_dib_24_bit_padding_and_limits() {
    let mut dib = vec![0u8; 48];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&1i32.to_le_bytes());
    dib[8..12].copy_from_slice(&2i32.to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&24u16.to_le_bytes());
    dib[40..43].copy_from_slice(&[255, 0, 0]);
    dib[44..47].copy_from_slice(&[0, 0, 255]);
    let image = decode_png(&dib_to_png(&dib).expect("24 bit DIB")).expect("PNG");
    assert_eq!(image.get_pixel(0, 0).0, [255, 0, 0, 255]);
    assert_eq!(image.get_pixel(0, 1).0, [0, 0, 255, 255]);
    let mut with_palette = dib[..40].to_vec();
    with_palette[32..36].copy_from_slice(&1u32.to_le_bytes());
    with_palette.extend_from_slice(&[20, 30, 40, 0]);
    with_palette.extend_from_slice(&dib[40..]);
    let palette_image = decode_png(&dib_to_png(&with_palette).expect("palette DIB")).expect("PNG");
    assert_eq!(palette_image, image);
    assert!(dib_to_png(&dib[..46]).is_err());
    assert!(dib_to_png(&vec![0; MAX_IMAGE_BYTES + 1]).is_err());
    assert!(decode_png(&vec![0; MAX_IMAGE_BYTES + 1]).is_err());
}

/// The order of custom bitfields and the alpha value should not be confused with standard BGRA values. Overlapping masks should be rejected.
#[test]
fn rdp_clipboard_dib_bitfields_masks() {
    let mut dib = vec![0u8; 60];
    dib[0..4].copy_from_slice(&56u32.to_le_bytes());
    dib[4..8].copy_from_slice(&1i32.to_le_bytes());
    dib[8..12].copy_from_slice(&1i32.to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    dib[16..20].copy_from_slice(&3u32.to_le_bytes());
    dib[40..44].copy_from_slice(&0x000000ffu32.to_le_bytes());
    dib[44..48].copy_from_slice(&0x0000ff00u32.to_le_bytes());
    dib[48..52].copy_from_slice(&0x00ff0000u32.to_le_bytes());
    dib[52..56].copy_from_slice(&0xff000000u32.to_le_bytes());
    dib[56..60].copy_from_slice(&[12, 34, 56, 78]);
    let image = decode_png(&dib_to_png(&dib).expect("bitfields")).expect("PNG");
    assert_eq!(image.get_pixel(0, 0).0, [12, 34, 56, 78]);
    dib[44..48].copy_from_slice(&0x000000ffu32.to_le_bytes());
    assert!(dib_to_png(&dib).is_err());
}
