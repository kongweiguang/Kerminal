//! 验证窗口迁移时旧 atlas、最新 CPU 瓦片和失焦订阅的所有权。
//!
//! @author kongweiguang

use super::*;
use gpui_kit::VisualTestContext;

/// 每次迁移均先释放旧纹理，再重建首帧并在新窗口响应失焦。
#[gpui_kit::test]
fn rdp_window_transfer_rebuilds_tiles_and_rebinds_blur(app: &mut TestAppContext) {
    let (_runtime, view, main, _) = mount(app, false);
    let commands = Arc::new(Mutex::new(Vec::new()));
    main.update(|_, app| {
        view.update(app, |view, cx| {
            view.session = Some(Arc::new(RecordingHandle {
                commands: commands.clone(),
                closed: Arc::new(AtomicUsize::new(0)),
            }));
            view.phase = RdpViewPhase::Session(RdpSessionPhase::Connected);
            view.visibility_changed(true, true, cx).unwrap();
            view.apply_event(
                RdpSessionEvent::FrameResized {
                    width: 2,
                    height: 2,
                    tile_size: 2,
                },
                cx,
            );
            view.apply_event(
                RdpSessionEvent::TilesUpdated {
                    generation: 1,
                    tiles: vec![RdpDirtyTile {
                        col: 0,
                        row: 0,
                        width: 2,
                        height: 2,
                        bgra_bytes: Arc::from(vec![7; 16]),
                    }],
                },
                cx,
            );
            view.capturing = true;
        })
    });
    main.update(|window, app| window.draw(app).clear(app));
    let old = main.update(|window, app| {
        let old = view.read(app).tiles[&(0, 0)].clone();
        assert!(window.has_image_atlas_entry(&old));
        old
    });
    main.update(|window, app| {
        view.update(app, |view, cx| {
            view.prepare_window_transfer(window, cx).unwrap()
        });
        // gpui 0.3.0 通过 ImageAtlasCache::request_drop 延迟到下一帧不再绘制该图后才回收图集条目。
        window.draw(app).clear(app);
        assert!(!window.has_image_atlas_entry(&old));
    });
    let moved = view.clone();
    let window = main.cx.add_window(move |window, cx| {
        moved.update(cx, |view, cx| view.rebind_window(window, true, cx));
        gpui_kit::base::Root::new(moved, window, cx)
    });
    let mut detached = VisualTestContext::from_window(window.into(), &main.cx);
    detached.update(|window, _| window.activate_window());
    detached.run_until_parked();
    detached.update(|window, app| {
        assert!(window.is_window_active());
        window.draw(app).clear(app);
    });
    detached.update(|window, app| {
        let current = view.read(app).tiles[&(0, 0)].clone();
        assert!(!Arc::ptr_eq(&old, &current));
        assert_eq!(current.as_bytes(0).unwrap()[0], 7);
        assert!(window.has_image_atlas_entry(&current));
        assert_eq!(view.read(app).owner_window, window.window_handle());
        let focus = view.read(app).focus.clone();
        window.focus(&focus, app);
        view.update(app, |view, _| view.capturing = true);
    });
    detached.update(|window, app| window.draw(app).clear(app));
    detached.update(|window, app| {
        window.blur(app);
        window.draw(app).clear(app);
    });
    detached.run_until_parked();
    detached.update(|_, app| assert!(!view.read(app).capturing));
    detached.update(|window, app| {
        view.update(app, |view, cx| {
            view.prepare_window_transfer(window, cx).unwrap()
        });
    });
    main.update(|window, _| window.activate_window());
    main.run_until_parked();
    main.update(|window, app| {
        assert!(window.is_window_active());
        view.update(app, |view, cx| view.rebind_window(window, false, cx));
        window.draw(app).clear(app);
        let current = view.read(app).tiles[&(0, 0)].clone();
        assert!(window.has_image_atlas_entry(&current));
        assert_eq!(view.read(app).owner_window, window.window_handle());
        let focus = view.read(app).focus.clone();
        window.focus(&focus, app);
        view.update(app, |view, _| view.capturing = true);
    });
    main.update(|window, app| window.draw(app).clear(app));
    main.update(|window, app| {
        window.blur(app);
        window.draw(app).clear(app);
    });
    main.run_until_parked();
    main.update(|_, app| assert!(!view.read(app).capturing));
    assert!(
        commands
            .lock()
            .unwrap()
            .contains(&RdpInputCommand::ReleaseAllModifiers)
    );
}

/// 主窗口隐藏标签时内容宿主不能暂停已转到独立窗口的瓦片处理。
#[gpui_kit::test]
fn rdp_detached_content_ignores_main_window_visibility(app: &mut TestAppContext) {
    use crate::features::rdp::content::RdpContentFactory;
    use crate::plugins::content::{ContentFactory, ContentSavedState, ContentScope};
    use kerminal_domain::identity::TabId;

    let (_runtime, original, main, _) = mount(app, false);
    main.update(|window, app| {
        let factory = RdpContentFactory::new(
            original.read(app).sessions.clone(),
            None,
            original.read(app).executor.clone(),
        );
        let mut instance = factory
            .create(
                &ContentScope::Tab(TabId::new()),
                Some(&ContentSavedState {
                    version: 1,
                    value: serde_json::json!({"host_id": "other-rdp"}),
                }),
                window,
                app,
            )
            .unwrap();
        let view = instance.view().downcast::<RdpSessionView>().unwrap();
        view.update(app, |view, cx| {
            view.rebind_window(window, true, cx);
            view.visibility_changed(true, true, cx).unwrap();
        });
        instance.visibility_changed(false, false, app).unwrap();
        view.update(app, |view, cx| {
            view.apply_event(
                RdpSessionEvent::TilesUpdated {
                    generation: 1,
                    tiles: vec![RdpDirtyTile {
                        col: 0,
                        row: 0,
                        width: 1,
                        height: 1,
                        bgra_bytes: Arc::from(vec![9; 4]),
                    }],
                },
                cx,
            );
            assert!(view.visible);
            assert!(view.pending_tiles.is_empty());
            assert_eq!(view.tiles[&(0, 0)].as_bytes(0).unwrap()[0], 9);
        });
    });
}
