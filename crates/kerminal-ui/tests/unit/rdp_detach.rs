//! RDP 折叠、跨窗口展示与内容宿主关闭的真实 GPUI 回归。
//!
//! @author kongweiguang

use super::*;
use gpui_kit::VisualTestContext;
use kerminal_application::workspace::{
    WorkspaceSessionDocument, WorkspaceSessionExpectedRevision, WorkspaceSessionLoad,
    WorkspaceSessionRepository, WorkspaceSessionRevision, WorkspaceSessionService,
};

struct QuitWorkspace;

#[async_trait]
impl WorkspaceSessionRepository for QuitWorkspace {
    /// 使用纯内存回执，避免退出验收访问用户真实工作区。
    async fn load(&self, _: CancellationToken) -> AppResult<WorkspaceSessionLoad> {
        Ok(WorkspaceSessionLoad::Missing)
    }

    /// 确认工作区保存后才能进入真实内容关闭流程。
    async fn save(
        &self,
        _: CancellationToken,
        _: &WorkspaceSessionDocument,
        _: WorkspaceSessionExpectedRevision,
    ) -> AppResult<WorkspaceSessionRevision> {
        Ok(WorkspaceSessionRevision::new("rdp-quit-fixture"))
    }
}

/// 从宿主读取独立窗口的原始实例，避免测试另建一个会话假装迁移成功。
fn detached_state(
    root: &Entity<RootView>,
    visual: &mut VisualTestContext,
    tab: &TabId,
) -> (gpui_kit::AnyWindowHandle, gpui_kit::EntityId) {
    visual.update(|_, app| {
        let state = root.read(app).rdp_detached.get(tab).expect("detached");
        (state.window, state.view.entity_id())
    })
}

/// 旧快照默认显示工具栏，新字段经过内容宿主保存并在还原时继续使用。
#[gpui_kit::test]
fn rdp_hidden_toolbar_persists_and_restores_canvas(app: &mut TestAppContext) {
    let legacy: crate::features::rdp::content::RdpSavedState =
        serde_json::from_value(serde_json::json!({"host_id": "legacy-rdp"})).unwrap();
    assert!(!legacy.toolbar_hidden);
    let (runtime, root, visual, _, first, _) = fixture(app);
    let before = visual.debug_bounds("rdp-canvas").expect("canvas");
    click(visual, "rdp-hide-toolbar");
    settle(&runtime, visual);
    let hidden = visual.debug_bounds("rdp-canvas").expect("expanded canvas");
    assert!(hidden.size.height > before.size.height);
    visual.update(|window, app| {
        assert!(
            gpui_kit::base::test_support::find(window, &[], &"rdp-hidden-toolbar-handle".into())
                .is_some()
        );
        let saved = root
            .read(app)
            .content_host
            .snapshot(&ContentScope::Tab(first.clone()), app)
            .unwrap();
        assert_eq!(saved.value["toolbar_hidden"], true);
        let restored: crate::features::rdp::content::RdpSavedState =
            serde_json::from_value(saved.value).unwrap();
        assert!(restored.toolbar_hidden);
    });
    click(visual, "rdp-show-toolbar");
    settle(&runtime, visual);
    visual.update(|window, app| {
        assert!(
            gpui_kit::base::test_support::find(window, &[], &"rdp-hidden-toolbar-handle".into())
                .is_none()
        );
        assert_eq!(
            root.read(app)
                .content_host
                .snapshot(&ContentScope::Tab(first), app)
                .unwrap()
                .value["toolbar_hidden"],
            false
        );
    });
    assert_eq!(
        visual.debug_bounds("rdp-canvas").unwrap().size.height,
        before.size.height
    );
}

/// 拆出和按钮嵌回沿用同一实体与事件订阅，主标签只显示可操作的占位卡。
#[gpui_kit::test]
fn rdp_detach_and_reattach_preserve_the_live_session(app: &mut TestAppContext) {
    let (runtime, root, visual, handle, first, _) = fixture(app);
    let original = visual.update(|_, app| {
        root.read(app)
            .content_host
            .view(&ContentScope::Tab(first.clone()))
            .unwrap()
            .entity_id()
    });
    click(visual, "rdp-detach");
    settle(&runtime, visual);
    let (detached, entity) = detached_state(&root, visual, &first);
    assert_eq!(entity, original);
    visual.update(|window, _| {
        assert!(
            gpui_kit::base::test_support::find(window, &[], &"rdp-detached-placeholder".into())
                .is_some()
        );
    });
    let mut second = VisualTestContext::from_window(detached, &visual.cx);
    second.update(|window, app| window.draw(app).clear(app));
    assert!(second.debug_bounds("rdp-canvas").is_some());
    click(&mut second, "rdp-hide-toolbar");
    settle(&runtime, visual);
    visual.update(|_, app| {
        let root = root.read(app);
        let tab = root
            .workspace_controller
            .as_ref()
            .unwrap()
            .snapshot()
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == &first)
            .unwrap();
        let WorkspaceSessionTab::Extension { state, .. } = tab else {
            panic!("RDP tab")
        };
        assert_eq!(state["toolbar_hidden"], true);
    });
    click(&mut second, "rdp-show-toolbar");
    assert_eq!(handle.subscriptions.load(Ordering::SeqCst), 1);
    assert_eq!(handle.closes.load(Ordering::SeqCst), 0);
    let bounds = second.update(|window, _| {
        gpui_kit::base::test_support::find(window, &[], &"rdp-reattach".into())
            .unwrap()
            .bounds()
    });
    second.simulate_click(bounds.center(), Default::default());
    settle(&runtime, visual);
    visual.update(|window, app| {
        assert!(root.read(app).rdp_detached.is_empty());
        assert!(
            gpui_kit::base::test_support::find(window, &[], &"rdp-detached-placeholder".into())
                .is_none()
        );
        assert_eq!(
            root.read(app)
                .content_host
                .view(&ContentScope::Tab(first))
                .unwrap()
                .entity_id(),
            original
        );
    });
    assert!(detached.update(&mut visual.cx, |_, _, _| ()).is_err());
    assert_eq!(handle.subscriptions.load(Ordering::SeqCst), 1);
    assert_eq!(handle.closes.load(Ordering::SeqCst), 0);
}

/// 从工作台全屏拆出后，新窗口的全屏操作只改变新窗口。
#[gpui_kit::test]
fn rdp_detach_from_fullscreen_keeps_independent_fullscreen_control(app: &mut TestAppContext) {
    let (runtime, root, visual, handle, first, _) = fixture(app);
    click(visual, "rdp-fullscreen");
    assert_mode(&root, visual, true, true);
    click(visual, "rdp-detach");
    settle(&runtime, visual);
    let (detached, _) = detached_state(&root, visual, &first);
    visual.update(|window, app| {
        assert!(!root.read(app).rdp_fullscreen_visible());
        assert!(!window.is_fullscreen());
    });
    let mut second = VisualTestContext::from_window(detached, &visual.cx);
    click(&mut second, "rdp-fullscreen");
    second.update(|window, _| assert!(window.is_fullscreen()));
    click(&mut second, "rdp-exit-fullscreen");
    second.update(|window, _| assert!(!window.is_fullscreen()));
    assert_eq!(handle.subscriptions.load(Ordering::SeqCst), 1);
    assert_eq!(handle.closes.load(Ordering::SeqCst), 0);
}

/// 迟到的主窗口全屏回执不能关闭已拆出窗口的独占悬浮栏。
#[gpui_kit::test]
fn rdp_detached_fullscreen_survives_late_main_window_confirmation(app: &mut TestAppContext) {
    let (runtime, root, visual, _, first, _) = fixture(app);
    click(visual, "rdp-fullscreen");
    visual.update(|window, app| {
        window.toggle_fullscreen();
        root.update(app, |root, _| {
            root.rdp_fullscreen.as_mut().unwrap().observed_os_fullscreen = false;
        });
    });
    click(visual, "rdp-detach");
    let (detached, _) = detached_state(&root, visual, &first);
    let mut second = VisualTestContext::from_window(detached, &visual.cx);
    click(&mut second, "rdp-fullscreen");
    second.update(|window, _| assert!(window.is_fullscreen()));
    visual.update(|window, app| {
        window.toggle_fullscreen();
        root.update(app, |root, cx| root.reconcile_rdp_fullscreen(window, cx));
    });
    settle(&runtime, visual);
    second.update(|window, app| {
        window.draw(app).clear(app);
        assert!(window.is_fullscreen());
        assert!(
            gpui_kit::base::test_support::find(window, &[], &"rdp-fullscreen-bar".into()).is_some()
        );
    });
}

/// 系统关闭独立窗口也必须回到原标签，而不是断开或重新创建连接。
#[gpui_kit::test]
fn rdp_window_close_reattaches_the_same_session(app: &mut TestAppContext) {
    let (runtime, root, visual, handle, first, _) = fixture(app);
    click(visual, "rdp-detach");
    let (detached, original) = detached_state(&root, visual, &first);
    let mut second = VisualTestContext::from_window(detached, &visual.cx);
    assert!(!second.simulate_close());
    second.run_until_parked();
    second.executor().advance_clock(Duration::from_millis(1));
    settle(&runtime, visual);
    visual.update(|_, app| {
        assert!(root.read(app).rdp_detached.is_empty());
        assert_eq!(
            root.read(app)
                .content_host
                .view(&ContentScope::Tab(first))
                .unwrap()
                .entity_id(),
            original
        );
    });
    assert_eq!(handle.subscriptions.load(Ordering::SeqCst), 1);
    assert_eq!(handle.closes.load(Ordering::SeqCst), 0);
}

/// 切换主标签不隐藏独立画布；嵌回时先经过工作区的真实激活门禁。
#[gpui_kit::test]
fn rdp_detached_survives_main_tab_switch(app: &mut TestAppContext) {
    let (runtime, root, visual, handle, first, second_tab) = fixture(app);
    click(visual, "rdp-detach");
    let (detached, original) = detached_state(&root, visual, &first);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let event =
                crate::features::workspace_tabs::WorkspaceTabEvent::Activate(second_tab.clone());
            assert!(root.handle_workspace_tab_event(&event, window, cx));
            root.activate_workspace_tab(&second_tab, window, cx);
        })
    });
    handle
        .events
        .send(RdpSessionEvent::FrameResized {
            width: 800,
            height: 600,
            tile_size: 256,
        })
        .unwrap();
    settle(&runtime, visual);
    let mut second = VisualTestContext::from_window(detached, &visual.cx);
    second.update(|window, app| window.draw(app).clear(app));
    assert!(second.debug_bounds("rdp-canvas").is_some());
    visual.update(|_, app| {
        let state = root.read(app).rdp_detached.get(&first).unwrap();
        assert_eq!(state.view.read(app).snapshot().resolution, (800, 600));
    });
    let bounds = second.update(|window, _| {
        gpui_kit::base::test_support::find(window, &[], &"rdp-reattach".into())
            .unwrap()
            .bounds()
    });
    second.simulate_click(bounds.center(), Default::default());
    settle(&runtime, visual);
    visual.update(|_, app| {
        let root = root.read(app);
        assert_eq!(
            root.workspace_controller
                .as_ref()
                .unwrap()
                .snapshot()
                .active_tab_id
                .as_ref(),
            Some(&first)
        );
        assert_eq!(
            root.content_host
                .view(&ContentScope::Tab(first))
                .unwrap()
                .entity_id(),
            original
        );
    });
    assert_eq!(handle.subscriptions.load(Ordering::SeqCst), 1);
    assert_eq!(handle.closes.load(Ordering::SeqCst), 0);
}

/// 原标签关闭必须先销毁独立窗口，并等待原连接的关闭回执。
#[gpui_kit::test]
fn rdp_tab_close_reclaims_detached_window_and_session(app: &mut TestAppContext) {
    let (runtime, root, visual, handle, first, _) = fixture(app);
    click(visual, "rdp-detach");
    let (detached, _) = detached_state(&root, visual, &first);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_tab_event(
                &crate::features::workspace_tabs::WorkspaceTabEvent::Close(first),
                window,
                cx,
            );
        })
    });
    settle(&runtime, visual);
    visual.update(|_, app| assert!(root.read(app).rdp_detached.is_empty()));
    assert!(detached.update(&mut visual.cx, |_, _, _| ()).is_err());
    assert_eq!(handle.closes.load(Ordering::SeqCst), 1);
    assert_eq!(handle.subscriptions.load(Ordering::SeqCst), 1);
}

/// 关闭失败时原会话仍归内容宿主；重新拆出必须先恢复主窗口归属。
#[gpui_kit::test]
fn rdp_failed_tab_close_rebinds_the_preserved_session(app: &mut TestAppContext) {
    let (runtime, root, visual, handle, first, _) = fixture(app);
    handle.failed_closes.store(1, Ordering::SeqCst);
    click(visual, "rdp-detach");
    let (original_window, original_entity) = detached_state(&root, visual, &first);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            root.handle_workspace_tab_event(
                &crate::features::workspace_tabs::WorkspaceTabEvent::Close(first.clone()),
                window,
                cx,
            );
        })
    });
    settle(&runtime, visual);
    assert!(
        original_window
            .update(&mut visual.cx, |_, _, _| ())
            .is_err()
    );
    assert_eq!(handle.closes.load(Ordering::SeqCst), 1);
    visual.update(|_, app| assert!(root.read(app).rdp_detached.is_empty()));
    click(visual, "rdp-detach");
    let (_, same_entity) = detached_state(&root, visual, &first);
    assert_eq!(same_entity, original_entity);
    assert_eq!(handle.subscriptions.load(Ordering::SeqCst), 1);
}

/// 正常应用退出通过内容宿主关闭独立窗口和原会话，不留下额外窗口。
#[gpui_kit::test]
fn rdp_application_quit_reclaims_detached_window(app: &mut TestAppContext) {
    let (runtime, root, visual, handle, first, _) = fixture(app);
    click(visual, "rdp-detach");
    let (detached, _) = detached_state(&root, visual, &first);
    visual.update(|_, app| {
        root.update(app, |root, cx| {
            root.services.workspace_sessions =
                Some(WorkspaceSessionService::new(Arc::new(QuitWorkspace)));
            assert!(root.request_quit(crate::root::QuitIntent::Exit, cx));
        })
    });
    settle(&runtime, visual);
    assert!(detached.update(&mut visual.cx, |_, _, _| ()).is_err());
    assert_eq!(handle.closes.load(Ordering::SeqCst), 1);
    assert_eq!(handle.subscriptions.load(Ordering::SeqCst), 1);
}

/// 异步拆出记录按内容代次匹配移除，避免过期建窗失败清除较新代次的并发保护。
///
/// @author kongweiguang
#[gpui_kit::test]
fn rdp_detaching_guard_requires_matching_identity_and_clears_on_complete(app: &mut TestAppContext) {
    let (_runtime, root, visual, _, first, _) = fixture(app);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let current = root
                .content_host
                .identity(&ContentScope::Tab(first.clone()))
                .expect("active rdp identity")
                .clone();
            let extra_tab = TabId::new();
            let extra_state = crate::plugins::content::ContentSavedState {
                version: 1,
                value: serde_json::json!({"host_id": "other-rdp"}),
            };
            root.content_host
                .open(
                    ContentScope::Tab(extra_tab.clone()),
                    crate::features::rdp::content::RDP_SESSION_CONTENT_ID,
                    Some(&extra_state),
                    window,
                    cx,
                )
                .expect("open second rdp identity");
            let other = root
                .content_host
                .identity(&ContentScope::Tab(extra_tab))
                .expect("second rdp identity")
                .clone();
            assert_ne!(current, other);
            root.rdp_detaching.insert(first.clone(), current.clone());
            assert!(!root.take_matching_rdp_detaching(&first, &other));
            assert!(root.rdp_detaching.contains_key(&first));
            assert!(root.take_matching_rdp_detaching(&first, &current));
            assert!(root.rdp_detaching.is_empty());
        });
    });
}
