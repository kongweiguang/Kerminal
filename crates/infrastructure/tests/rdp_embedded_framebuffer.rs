//! 验证 RDP 瓦片的色彩、脏区和边界裁切。
//!
//! @author kongweiguang

use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_session::image::DecodedImage;
use kerminal_infrastructure::connections::rdp_embedded::framebuffer::{TILE_SIZE, TileFramebuffer};

/// 测试矩形按 IronRDP 的包含右下边界语义构造。
fn rect(left: u16, top: u16, right: u16, bottom: u16) -> InclusiveRectangle {
    InclusiveRectangle {
        left,
        top,
        right,
        bottom,
    }
}

/// 非对称红蓝值能发现通道被错误地直接复制或重复交换。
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

/// 包含边界的矩形同时标记四个瓦片，边缘瓦片只包含有效像素。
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

/// 分辨率变化不泄漏旧像素，非法尺寸与区域失败时保留已有画面。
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
