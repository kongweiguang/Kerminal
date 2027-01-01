//! Verify the colors, dirty areas, and border cuts of the RDP tiles.
//!
//! @author kongweiguang

use ironrdp_graphics::{
    image_processing::{ImageRegion, ImageRegionMut, PixelFormat},
    rdp6::{BitmapStreamEncoder, RgbChannels},
};
use ironrdp_pdu::{
    bitmap::{BitmapData, BitmapUpdateData, Compression},
    geometry::InclusiveRectangle,
};
use ironrdp_session::{fast_path::ProcessorBuilder, image::DecodedImage};
use kerminal_infrastructure::connections::rdp_embedded::framebuffer::{TILE_SIZE, TileFramebuffer};

/// The test involves constructing rectangles using the right-bottom boundary-based semantics defined by IronRDP.
fn rect(left: u16, top: u16, right: u16, bottom: u16) -> InclusiveRectangle {
    InclusiveRectangle {
        left,
        top,
        right,
        bottom,
    }
}

/// Asymmetric red-blue values can detect situations where channels are incorrectly copied or repeatedly swapped.
#[test]
fn rdp_framebuffer_converts_rgba_and_copies_bgra() {
    let mut framebuffer = TileFramebuffer::new(2, 1).expect("framebuffer");
    framebuffer.take_dirty_tiles();
    framebuffer
        .update_pixels(
            &[1, 2, 3, 4, 9, 8, 7, 6],
            PixelFormat::RgbA32,
            rect(0, 0, 1, 0),
        )
        .expect("RGBA update");
    let tiles = framebuffer.take_dirty_tiles();
    assert_eq!(&*tiles[0].bgra_bytes, &[3, 2, 1, 4, 7, 8, 9, 6]);
    framebuffer
        .update_pixels(
            &[10, 20, 30, 40, 0, 0, 0, 0],
            PixelFormat::BgrA32,
            rect(0, 0, 0, 0),
        )
        .expect("BGRA update");
    let tiles = framebuffer.take_dirty_tiles();
    assert_eq!(&*tiles[0].bgra_bytes, &[10, 20, 30, 40, 7, 8, 9, 6]);
    assert!(framebuffer.take_dirty_tiles().is_empty());
}

/// It is verified through the upstream actual bitmap processor that the original, interlaced RLE, and RDP6 outputs all use the same target BGRA channel order.
#[test]
fn rdp_framebuffer_bgra_decodes_raw_rle_and_rdp6() {
    let mut processor = ProcessorBuilder {
        io_channel_id: 0,
        user_channel_id: 0,
        share_id: 0,
        enable_server_pointer: false,
        pointer_software_rendering: false,
    }
    .build();
    let mut image = DecodedImage::new(PixelFormat::BgrA32, 2, 1);
    let rect = rect(0, 0, 1, 0);
    // The 24-bit original bitmap is padded to 4 bytes per row; in contrast, RLE color images do not require row padding.
    let raw = [3, 2, 1, 6, 5, 4, 0, 0];
    let rle = [0x82, 3, 2, 1, 6, 5, 4];
    for (data, flags) in [
        (raw.as_slice(), Compression::empty()),
        (rle.as_slice(), Compression::BITMAP_COMPRESSION),
    ] {
        processor
            .process_bitmap_update(
                &mut image,
                BitmapUpdateData {
                    rectangles: vec![BitmapData {
                        rectangle: rect.clone(),
                        width: 2,
                        height: 1,
                        bits_per_pixel: 24,
                        compression_flags: flags,
                        compressed_data_header: None,
                        bitmap_data: data,
                    }],
                },
            )
            .expect("decode bitmap");
        assert_eq!(image.data(), &[3, 2, 1, 255, 6, 5, 4, 255]);
    }
    let rgb = [1, 2, 3, 4, 5, 6];
    for rle in [false, true] {
        let mut encoded = vec![0; 32];
        let written = BitmapStreamEncoder::new(2, 1)
            .encode_bitmap::<RgbChannels>(&rgb, &mut encoded, rle)
            .expect("encode RDP6 bitmap");
        processor
            .process_bitmap_update(
                &mut image,
                BitmapUpdateData {
                    rectangles: vec![BitmapData {
                        rectangle: rect.clone(),
                        width: 2,
                        height: 1,
                        bits_per_pixel: 32,
                        compression_flags: Compression::BITMAP_COMPRESSION,
                        compressed_data_header: None,
                        bitmap_data: &encoded[..written],
                    }],
                },
            )
            .expect("decode RDP6 bitmap");
        assert_eq!(image.data(), &[3, 2, 1, 255, 6, 5, 4, 255]);
    }
    let mut framebuffer = TileFramebuffer::new(2, 1).expect("framebuffer");
    framebuffer
        .update_decoded(&image, rect)
        .expect("copy decoded BGRA");
    assert_eq!(&*framebuffer.take_dirty_tiles()[0].bgra_bytes, image.data());
}

/// The RemoteFX decoder first generates RGBA tiles, which are then converted into BGRA format by the upstream ImageRegion module.
#[test]
fn rdp_framebuffer_remotefx_tile_conversion_uses_bgra_destination() {
    let source = [1, 2, 3, 255, 4, 5, 6, 255];
    let mut destination = [0; 8];
    ImageRegion {
        region: rect(0, 0, 1, 0),
        step: 8,
        pixel_format: PixelFormat::RgbA32,
        data: &source,
    }
    .copy_to(&mut ImageRegionMut {
        region: rect(0, 0, 1, 0),
        step: 8,
        pixel_format: PixelFormat::BgrA32,
        data: &mut destination,
    })
    .expect("convert RemoteFX tile");
    assert_eq!(destination, [3, 2, 1, 255, 6, 5, 4, 255]);
}

/// Rectangles that include boundaries mark four tiles simultaneously. The edge tiles only contain valid pixels.
#[test]
fn rdp_framebuffer_dirty_rectangle_and_edge_tiles() {
    let (width, height) = (257_u16, 259_u16);
    let mut framebuffer = TileFramebuffer::new(width, height).expect("framebuffer");
    let initial = framebuffer.take_dirty_tiles();
    assert_eq!(initial.len(), 4);
    let mut source = vec![0_u8; usize::from(width) * usize::from(height) * 4];
    for y in 255..=256_usize {
        for x in 255..=256_usize {
            let offset = (y * usize::from(width) + x) * 4;
            source[offset..offset + 4].copy_from_slice(&[1, 2, 3, 255]);
        }
    }
    framebuffer
        .update_pixels(&source, PixelFormat::RgbA32, rect(255, 255, 256, 256))
        .expect("partial update");
    let tiles = framebuffer.take_dirty_tiles();
    assert_eq!(
        tiles
            .iter()
            .map(|tile| (tile.col, tile.row, tile.width, tile.height))
            .collect::<Vec<_>>(),
        vec![
            (0, 0, 256, 256),
            (1, 0, 1, 256),
            (0, 1, 256, 3),
            (1, 1, 1, 3)
        ]
    );
    for tile in &tiles {
        assert_eq!(
            tile.bgra_bytes.len(),
            usize::from(tile.width) * usize::from(tile.height) * 4
        );
    }
    assert_eq!(&tiles[3].bgra_bytes[0..4], &[3, 2, 1, 255]);
    assert_eq!(&tiles[3].bgra_bytes[4..8], &[0, 0, 0, 0]);
    framebuffer
        .update_pixels(&source, PixelFormat::RgbA32, rect(256, 258, 900, 900))
        .expect("clipped update");
    let tiles = framebuffer.take_dirty_tiles();
    assert_eq!(tiles.len(), 1);
    assert_eq!((tiles[0].col, tiles[0].row), (1, 1));
    assert_eq!(TILE_SIZE, 256);
}

/// The resolution can be changed without leaking any old pixels. If an illegal size or area is encountered, the existing image will still be retained.
#[test]
fn rdp_framebuffer_resize_and_invalid_input() {
    let mut framebuffer = TileFramebuffer::new(3, 1).expect("framebuffer");
    framebuffer.take_dirty_tiles();
    framebuffer
        .update_pixels(
            &[1, 2, 3, 255, 1, 2, 3, 255, 1, 2, 3, 255],
            PixelFormat::RgbA32,
            rect(0, 0, 2, 0),
        )
        .expect("update");
    assert!(framebuffer.resize(0, 1).is_err());
    assert!(
        framebuffer
            .update_pixels(&[0; 12], PixelFormat::RgbA32, rect(3, 0, 3, 0))
            .is_err()
    );
    assert!(
        framebuffer
            .update_pixels(&[0; 11], PixelFormat::RgbA32, rect(0, 0, 0, 0))
            .is_err()
    );
    assert!(
        framebuffer
            .update_pixels(&[0; 12], PixelFormat::RgbX32, rect(0, 0, 0, 0))
            .is_err()
    );
    assert_eq!(
        &framebuffer.take_dirty_tiles()[0].bgra_bytes[..4],
        &[3, 2, 1, 255]
    );
    framebuffer.resize(1, 2).expect("resize");
    let tiles = framebuffer.take_dirty_tiles();
    assert_eq!((tiles[0].width, tiles[0].height), (1, 2));
    assert_eq!(&*tiles[0].bgra_bytes, &[0; 8]);
    assert!(framebuffer.take_dirty_tiles().is_empty());
    let decoded = DecodedImage::new(PixelFormat::RgbA32, 1, 2);
    framebuffer
        .update_decoded(&decoded, rect(0, 0, 0, 1))
        .expect("matching decoded image");
    assert_eq!(framebuffer.take_dirty_tiles().len(), 1);
    let wrong_size = DecodedImage::new(PixelFormat::RgbA32, 2, 2);
    assert!(
        framebuffer
            .update_decoded(&wrong_size, rect(0, 0, 0, 0))
            .is_err()
    );
}
