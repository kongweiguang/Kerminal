//! RDP 事件流的快照一致性、瓦片合批与有界内存。
//!
//! @author kongweiguang

#[allow(dead_code)]
#[path = "../src/connections/rdp_embedded/events.rs"]
mod events;

use kerminal_application::connections::rdp_session::{
    RdpDirtyTile, RdpSessionEvent, RdpSessionPhase,
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// 每块使用独立字节，便于检测旧帧是否仍被广播队列持有。
fn tile(col: u16, bytes: Arc<[u8]>) -> RdpDirtyTile {
    RdpDirtyTile {
        col,
        row: 0,
        width: 1,
        height: 1,
        bgra_bytes: bytes,
    }
}

/// 订阅快照与后续瓦片更新原子衔接，快速更新可合并且不保留旧像素。
#[tokio::test]
async fn rdp_events_coalesce_tiles_without_retaining_old_pixels() {
    let hub = events::EventHub::new();
    hub.publish(RdpSessionEvent::FrameResized {
        width: 2,
        height: 1,
        tile_size: 1,
    })
    .expect("resize");
    let mut stream = hub.subscribe().expect("subscribe");
    assert!(matches!(
        stream.recv(CancellationToken::new()).await.expect("phase"),
        Some(RdpSessionEvent::PhaseChanged { .. })
    ));
    assert!(matches!(
        stream.recv(CancellationToken::new()).await.expect("resize"),
        Some(RdpSessionEvent::FrameResized { .. })
    ));
    let old: Arc<[u8]> = Arc::from([1, 2, 3, 4]);
    hub.publish(RdpSessionEvent::TilesUpdated {
        generation: 1,
        tiles: vec![tile(0, old.clone())],
    })
    .expect("old");
    hub.publish(RdpSessionEvent::TilesUpdated {
        generation: 2,
        tiles: vec![
            tile(0, Arc::from([5, 6, 7, 8])),
            tile(1, Arc::from([9, 10, 11, 12])),
        ],
    })
    .expect("new");
    assert_eq!(
        Arc::strong_count(&old),
        1,
        "broadcast must not retain superseded tile bytes"
    );
    let Some(RdpSessionEvent::TilesUpdated { generation, tiles }) =
        stream.recv(CancellationToken::new()).await.expect("tiles")
    else {
        panic!("tiles expected")
    };
    assert_eq!(generation, 2);
    assert_eq!(tiles.len(), 2);
    assert_eq!(&*tiles[0].bgra_bytes, &[5, 6, 7, 8]);
    hub.publish(RdpSessionEvent::PhaseChanged {
        phase: RdpSessionPhase::Connected,
        detail: None,
    })
    .expect("phase");
    assert!(matches!(
        stream.recv(CancellationToken::new()).await.expect("phase"),
        Some(RdpSessionEvent::PhaseChanged {
            phase: RdpSessionPhase::Connected,
            ..
        })
    ));
}

/// 尺寸变化再次领先时禁止用新尺寸像素填充旧画布，应要求重新订阅。
#[tokio::test]
async fn rdp_events_resize_race_requires_resubscription() {
    let hub = events::EventHub::new();
    let mut stream = hub.subscribe().expect("subscribe");
    stream
        .recv(CancellationToken::new())
        .await
        .expect("initial");
    hub.publish(RdpSessionEvent::FrameResized {
        width: 640,
        height: 480,
        tile_size: 256,
    })
    .expect("first resize");
    hub.publish(RdpSessionEvent::FrameResized {
        width: 800,
        height: 600,
        tile_size: 256,
    })
    .expect("second resize");
    assert!(stream.recv(CancellationToken::new()).await.is_err());
    let mut replacement = hub.subscribe().expect("resubscribe");
    replacement
        .recv(CancellationToken::new())
        .await
        .expect("phase");
    assert!(matches!(
        replacement
            .recv(CancellationToken::new())
            .await
            .expect("current size"),
        Some(RdpSessionEvent::FrameResized {
            width: 800,
            height: 600,
            ..
        })
    ));
}

/// 慢订阅者只持有最新图片；后续文本也会使旧图片通知失效。
#[tokio::test]
async fn rdp_events_coalesce_clipboard_images_without_retaining_old_data() {
    let hub = events::EventHub::new();
    let mut stream = hub.subscribe().expect("subscribe");
    stream
        .recv(CancellationToken::new())
        .await
        .expect("initial");
    let old: Arc<[u8]> = Arc::from([1, 2, 3]);
    let latest: Arc<[u8]> = Arc::from([4, 5, 6]);
    hub.publish(RdpSessionEvent::ClipboardImageReceived(old.clone()))
        .expect("old image");
    hub.publish(RdpSessionEvent::ClipboardImageReceived(latest.clone()))
        .expect("new image");
    assert_eq!(
        Arc::strong_count(&old),
        1,
        "old image must not be retained by the queue"
    );
    assert!(
        matches!(stream.recv(CancellationToken::new()).await.expect("image"), Some(RdpSessionEvent::ClipboardImageReceived(data)) if data.as_ref() == latest.as_ref())
    );
    let superseded: Arc<[u8]> = Arc::from([7, 8, 9]);
    hub.publish(RdpSessionEvent::ClipboardImageReceived(superseded.clone()))
        .expect("image");
    hub.publish(RdpSessionEvent::ClipboardTextReceived("text".to_owned()))
        .expect("text");
    assert_eq!(
        Arc::strong_count(&superseded),
        1,
        "text must release the old image"
    );
    assert!(
        matches!(stream.recv(CancellationToken::new()).await.expect("text"), Some(RdpSessionEvent::ClipboardTextReceived(text)) if text == "text")
    );
}
