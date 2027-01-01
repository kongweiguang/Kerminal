//! Desktop primary/secondary window registry and coordinated global close state machine.
//!
//! @author kongweiguang

use super::*;

/// With no restorable saved position, center a reasonably sized first window with margins in the primary display's work area.
///
/// @author kongweiguang
pub(super) fn first_run_window_bounds(cx: &App) -> Option<WindowBounds> {
    const INITIAL_WIDTH: f32 = 1280.0;
    const INITIAL_HEIGHT: f32 = 800.0;
    const MAX_MARGIN: f32 = 24.0;

    let visible = cx.primary_display()?.visible_bounds();
    let visible_width = visible.size.width.as_f32();
    let visible_height = visible.size.height.as_f32();
    if !visible_width.is_finite()
        || !visible_height.is_finite()
        || visible_width <= 0.0
        || visible_height <= 0.0
    {
        return None;
    }

    let horizontal_margin = MAX_MARGIN.min(visible_width * 0.05);
    let vertical_margin = MAX_MARGIN.min(visible_height * 0.05);
    let width = INITIAL_WIDTH.min((visible_width - horizontal_margin * 2.0).max(1.0));
    let height = INITIAL_HEIGHT.min((visible_height - vertical_margin * 2.0).max(1.0));
    Some(WindowBounds::Windowed(Bounds::centered_at(
        visible.center(),
        size(px(width), px(height)),
    )))
}

/// The GPUI thread holds window entities and the current exit intent; real shutdown of shared services is still owned by the original host coordinator.
pub(super) struct DesktopWindows {
    pub(super) coordinator: Rc<RefCell<WindowCoordinator>>,
    pub(super) primary: Option<(gpui_kit::WeakEntity<RootView>, gpui_kit::AnyWindowHandle)>,
    pub(super) secondary:
        BTreeMap<u64, (gpui_kit::WeakEntity<RootView>, gpui_kit::AnyWindowHandle)>,
    pub(super) pending_quit: Option<DesktopWindowQuit>,
}

/// The host stores only rounds and exit intents; window order is determined by the coordinator's live set.
pub(super) struct DesktopWindowQuit {
    pub(super) round_id: u64,
    pub(super) intent: QuitIntent,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum WindowCloseStep {
    Confirm { round_id: u64, window_id: u64 },
    Finish { round_id: u64 },
}

impl DesktopWindows {
    /// Recheck the authoritative set after each reply so windows closed independently during the wait are not asked for handles again.
    ///
    /// @author kongweiguang
    pub(super) fn next_close_step(&self) -> Option<WindowCloseStep> {
        let round_id = self.pending_quit.as_ref()?.round_id;
        let coordinator = self.coordinator.borrow();
        if let Some(window_id) = coordinator.next_secondary_to_close(round_id) {
            Some(WindowCloseStep::Confirm {
                round_id,
                window_id,
            })
        } else {
            coordinator
                .global_close_ready(round_id)
                .then_some(WindowCloseStep::Finish { round_id })
        }
    }
}

/// Update Root in the original window context to avoid reentrant focus and popup state from another window.
///
/// @author kongweiguang
pub(super) fn update_window_root(
    root: &gpui_kit::Entity<RootView>,
    handle: gpui_kit::AnyWindowHandle,
    app: &mut App,
    update: impl FnOnce(&mut RootView, &mut gpui_kit::Window, &mut gpui_kit::Context<RootView>) -> bool,
) -> bool {
    handle
        .update(app, |_, window, app| {
            root.update(app, |root, cx| update(root, window, cx))
        })
        .unwrap_or(false)
}

/// Secondary windows install no window_state binding; their size is platform-determined and never overrides the main window position;
/// The initial window compositing surface aligns directly with the main window's current settings to avoid a first-frame flip flicker from `Transparent`.
///
/// @author kongweiguang
pub(super) fn secondary_window_options(
    app: &mut App,
    window_background: WindowBackgroundAppearance,
) -> WindowOptions {
    WindowOptions {
        window_background,
        window_bounds: first_run_window_bounds(app),
        titlebar: Some(kerminal_title_bar_options("Kerminal")),
        #[cfg(target_os = "linux")]
        window_decorations: Some(WindowDecorations::Client),
        ..TitleBar::window_options()
    }
}

/// On window creation failure or target rejection, return the payload immediately so the real session always has a window owner.
///
/// @author kongweiguang
pub(super) fn open_secondary_window(
    windows: Rc<RefCell<DesktopWindows>>,
    services: AppServices,
    source: gpui_kit::Entity<RootView>,
    source_handle: gpui_kit::AnyWindowHandle,
    transfer: Option<DetachedTabTransfer>,
    app: &mut App,
) {
    let coordinator = windows.borrow().coordinator.clone();
    let reserved = coordinator.borrow_mut().reserve_secondary();
    let Some(window_id) = reserved else {
        if let Some(transfer) = &transfer {
            let restored = update_window_root(&source, source_handle, app, |root, window, cx| {
                root.rollback_window_transfer(transfer, window, cx)
            });
            if !restored {
                source.update(app, |root, cx| {
                    root.report_host_status("窗口转移未完成，请保留当前窗口并检查终端状态。", cx)
                });
            }
        } else {
            source.update(app, |root, cx| {
                root.report_host_status("当前正在退出，无法新建窗口。", cx)
            });
        }
        return;
    };
    let (initial_theme, initial_settings) = windows
        .borrow()
        .primary
        .as_ref()
        .and_then(|(root, _)| root.upgrade())
        .map(|root| {
            let root = root.read(app);
            (
                Some(root.window_theme_mode()),
                root.window_settings_snapshot(),
            )
        })
        .unwrap_or((None, None));
    let options = secondary_window_options(
        app,
        kerminal_ui::window_background_for_settings(initial_settings.as_ref()),
    );
    let factory_windows = windows.clone();
    let factory_services = services.clone();
    let open_task = gpui_kit::open_window(options, app, move |window, app| {
        let root = app.new(|cx| {
            RootView::new_for_window(
                factory_services.clone(),
                WindowRole::Secondary { window_id },
                initial_theme,
                initial_settings.clone(),
                window,
                cx,
            )
        });
        root.update(app, |root, _| {
            root.set_window_coordinator(factory_windows.borrow().coordinator.clone())
        });
        let handle = window.window_handle();
        let event_windows = factory_windows.clone();
        let event_services = factory_services.clone();
        app.subscribe(&root, move |root, event, app| {
            route_secondary_window_event(
                event_windows.clone(),
                event_services.clone(),
                root.clone(),
                handle,
                event.clone(),
                app,
            );
        })
        .detach();
        app.observe(&root, |root, app| {
            if root.read(app).host_lifecycle() == kerminal_ui::RootHostLifecycle::StopFailed {
                root.update(app, |root, cx| root.cancel_failed_secondary_close(cx));
            }
        })
        .detach();
        root
    });
    app.spawn(async move |cx| {
        let result = open_task.await;
        cx.update(|app| {
            let (handle, root) = match result {
                Ok(opened) => opened,
                Err(error) => {
                    coordinator.borrow_mut().remove_secondary(window_id);
                    tracing::warn!(%error, "could not open secondary window");
                    if let Some(transfer) = &transfer {
                        let restored =
                            update_window_root(&source, source_handle, app, |root, window, cx| {
                                root.rollback_window_transfer(transfer, window, cx)
                            });
                        if !restored {
                            source.update(app, |root, cx| {
                                root.report_host_status(
                                    "窗口创建失败，终端恢复尚未完成，请保留当前窗口。",
                                    cx,
                                )
                            });
                        }
                    } else {
                        source.update(app, |root, cx| {
                            root.report_host_status("新窗口创建失败，请重试。", cx)
                        });
                    }
                    return;
                }
            };
            // If global exit has started or the reservation was revoked during async window creation, destroy the new window immediately and roll back uncommitted tab transfers.
            let stale_or_closing = windows.borrow().pending_quit.is_some()
                || !coordinator.borrow().contains_secondary(window_id);
            if stale_or_closing {
                let _ = handle.update(app, |_, window, _| window.remove_window());
                coordinator.borrow_mut().remove_secondary(window_id);
                if let Some(transfer) = &transfer {
                    let restored =
                        update_window_root(&source, source_handle, app, |root, window, cx| {
                            root.rollback_window_transfer(transfer, window, cx)
                        });
                    if !restored {
                        source.update(app, |root, cx| {
                            root.report_host_status(
                                "应用正在退出，终端恢复尚未完成，请保留当前窗口。",
                                cx,
                            )
                        });
                    }
                }
                return;
            }
            windows
                .borrow_mut()
                .secondary
                .insert(window_id, (root.downgrade(), handle));
            if let Some(transfer) = transfer {
                let accepted = update_window_root(&root, handle, app, |root, window, cx| {
                    root.accept_window_transfer(&transfer, window, cx)
                });
                if accepted {
                    let finalized =
                        update_window_root(&source, source_handle, app, |root, window, cx| {
                            root.finish_window_transfer(&transfer, window, cx)
                        });
                    if !finalized {
                        source.update(app, |root, cx| {
                            root.report_host_status(
                                "终端已移至新窗口，源窗口的转移状态未能完成，请重试。",
                                cx,
                            )
                        });
                    }
                } else {
                    if !close_secondary_window(&windows, window_id, app) {
                        root.update(app, |root, cx| {
                            root.report_host_status("新窗口未能关闭，请手动关闭该窗口。", cx)
                        });
                    }
                    let restored =
                        update_window_root(&source, source_handle, app, |root, window, cx| {
                            root.rollback_window_transfer(&transfer, window, cx)
                        });
                    if !restored {
                        tracing::error!(event = "WINDOW_TRANSFER_ROLLBACK_FAILED");
                        source.update(app, |root, cx| {
                            root.report_host_status("终端恢复尚未完成，请保留当前窗口。", cx)
                        });
                    }
                }
            }
        });
    })
    .detach();
}

/// Route secondary window events to the explicit main window; never borrow the currently active window or stop global services.
///
/// @author kongweiguang
pub(super) fn route_secondary_window_event(
    windows: Rc<RefCell<DesktopWindows>>,
    services: AppServices,
    source: gpui_kit::Entity<RootView>,
    source_handle: gpui_kit::AnyWindowHandle,
    event: RootViewEvent,
    app: &mut App,
) {
    match event {
        RootViewEvent::OpenNewWindow => {
            open_secondary_window(windows, services, source, source_handle, None, app)
        }
        RootViewEvent::MergeTabToPrimaryWindow(transfer) => {
            let primary = windows.borrow().primary.clone();
            let accepted = primary.as_ref().is_some_and(|(root, handle)| {
                root.upgrade().is_some_and(|root| {
                    update_window_root(&root, *handle, app, |root, window, cx| {
                        let accepted = root.accept_window_transfer(&transfer, window, cx);
                        if accepted {
                            // If the main window is hidden to the system tray, moving a tab back must wake and bring it to front so the session is not invisible after the secondary window closes.
                            show_and_activate_window(window, cx);
                        }
                        accepted
                    })
                })
            });
            if accepted {
                let finalized =
                    update_window_root(&source, source_handle, app, |root, window, cx| {
                        root.finish_window_transfer(&transfer, window, cx)
                    });
                if !finalized {
                    source.update(app, |root, cx| {
                        root.report_host_status(
                            "终端已移回主窗口，源窗口的转移状态未能完成，请重试。",
                            cx,
                        )
                    });
                }
            } else {
                let restored =
                    update_window_root(&source, source_handle, app, |root, window, cx| {
                        root.rollback_window_transfer(&transfer, window, cx)
                    });
                if !restored {
                    tracing::error!(event = "WINDOW_TRANSFER_ROLLBACK_FAILED");
                    source.update(app, |root, cx| {
                        root.report_host_status("终端恢复尚未完成，请保留当前窗口。", cx)
                    });
                }
            }
        }
        RootViewEvent::QuitReady { deadline, .. } => {
            source.update(app, |root, cx| {
                root.begin_secondary_session_shutdown(deadline, cx)
            });
        }
        RootViewEvent::SecondaryWindowCloseReady { window_id } => {
            let active = matches!(windows.borrow().next_close_step(), Some(WindowCloseStep::Confirm { window_id: active, .. }) if active == window_id);
            if close_secondary_window(&windows, window_id, app) {
                if active {
                    drive_global_window_close(windows, app);
                }
            } else {
                source.update(app, |root, cx| {
                    root.report_quit_failure(QuitIntent::Exit, "窗口未能关闭，请重试。", cx)
                });
            }
        }
        RootViewEvent::SecondaryWindowCloseReadyForRound {
            window_id,
            round_id,
        } => {
            let accepted = {
                let state = windows.borrow();
                let mut coordinator = state.coordinator.borrow_mut();
                coordinator.secondary_close_ready(round_id, window_id)
            };
            if accepted {
                if close_secondary_window(&windows, window_id, app) {
                    drive_global_window_close(windows, app);
                } else {
                    source.update(app, |root, cx| {
                        root.report_quit_failure(QuitIntent::Exit, "窗口未能关闭，请重试。", cx)
                    });
                    cancel_global_window_close(&windows, round_id, app);
                }
            }
        }
        RootViewEvent::SecondaryWindowCloseCancelledForRound {
            window_id,
            round_id,
        } => {
            if windows.borrow().next_close_step()
                == Some(WindowCloseStep::Confirm {
                    round_id,
                    window_id,
                })
            {
                cancel_global_window_close(&windows, round_id, app);
            }
        }
        RootViewEvent::CoordinateGlobalQuit { intent, update_id } => {
            let primary = windows.borrow().primary.clone();
            let accepted = primary
                .and_then(|(root, _)| root.upgrade())
                .is_some_and(|root| {
                    root.update(app, |root, cx| {
                        root.request_coordinated_quit(intent, update_id, cx)
                    })
                });
            source.update(app, |root, cx| {
                root.finish_forwarded_quit(update_id, accepted, cx)
            });
        }
        RootViewEvent::PreferencesCommitted => {
            broadcast_peer_window_sync(&windows, source_handle, true, app);
        }
        RootViewEvent::HostDirectoryCommitted => {
            broadcast_peer_window_sync(&windows, source_handle, false, app);
        }
        RootViewEvent::SecondaryWindowCloseCancelled { .. } => {}
        _ => tracing::warn!(event = "SECONDARY_UNEXPECTED_WINDOW_EVENT"),
    }
}

/// Broadcast committed settings or host directory changes from any window to all other live windows, preventing multi-window appearance tearing and CAS revision conflicts.
///
/// @author kongweiguang
pub(super) fn broadcast_peer_window_sync(
    windows: &Rc<RefCell<DesktopWindows>>,
    origin: gpui_kit::AnyWindowHandle,
    preferences: bool,
    app: &mut App,
) {
    let targets = {
        let state = windows.borrow();
        let mut list = Vec::new();
        if let Some((root, handle)) = state.primary.as_ref()
            && *handle != origin
            && let Some(root) = root.upgrade()
        {
            list.push(root);
        }
        for (root, handle) in state.secondary.values() {
            if *handle != origin
                && let Some(root) = root.upgrade()
            {
                list.push(root);
            }
        }
        list
    };
    for root in targets {
        root.update(app, |root, cx| {
            if preferences {
                root.sync_external_preferences(cx);
            } else {
                root.sync_external_host_directory(cx);
            }
        });
    }
}

/// Destroy the native window only after the secondary window reports all sessions closed, and revoke the exact identity from the coordinator.
///
/// @author kongweiguang
pub(super) fn close_secondary_window(
    windows: &Rc<RefCell<DesktopWindows>>,
    window_id: u64,
    app: &mut App,
) -> bool {
    let entry = windows.borrow().secondary.get(&window_id).cloned();
    let Some((_, handle)) = entry else {
        return false;
    };
    if handle
        .update(app, |_, window, _| window.remove_window())
        .is_err()
    {
        return false;
    }
    let coordinator = {
        let mut state = windows.borrow_mut();
        state.secondary.remove(&window_id);
        state.coordinator.clone()
    };
    coordinator.borrow_mut().remove_secondary(window_id);
    true
}

/// Cancellation only revokes the matching round so late confirmations do not affect later exits.
///
/// @author kongweiguang
pub(super) fn cancel_global_window_close(
    windows: &Rc<RefCell<DesktopWindows>>,
    round_id: u64,
    app: &mut App,
) {
    let (primary, intent) = {
        let mut state = windows.borrow_mut();
        if !state
            .pending_quit
            .as_ref()
            .is_some_and(|pending| pending.round_id == round_id)
        {
            return;
        }
        let Some(pending) = state.pending_quit.take() else {
            return;
        };
        state.coordinator.borrow_mut().cancel_global_close(round_id);
        (state.primary.clone(), pending.intent)
    };
    if let Some(root) = primary.and_then(|(root, _)| root.upgrade()) {
        root.update(app, |root, cx| root.cancel_coordinated_quit(&intent, cx));
    }
}

/// Wait for each secondary window's choice and close receipt; only after all complete does the main window enter its original exit/update flow.
///
/// @author kongweiguang
pub(super) fn drive_global_window_close(windows: Rc<RefCell<DesktopWindows>>, app: &mut App) {
    let Some(step) = windows.borrow().next_close_step() else {
        return;
    };
    if let WindowCloseStep::Confirm {
        round_id,
        window_id,
    } = step
    {
        let target = windows.borrow().secondary.get(&window_id).cloned();
        let Some((root, handle)) =
            target.and_then(|(root, handle)| root.upgrade().map(|root| (root, handle)))
        else {
            cancel_global_window_close(&windows, round_id, app);
            return;
        };
        let accepted = update_window_root(&root, handle, app, |root, window, cx| {
            root.request_secondary_window_close(Some(round_id), window, cx);
            true
        });
        if !accepted {
            cancel_global_window_close(&windows, round_id, app);
        }
        return;
    }
    let WindowCloseStep::Finish { round_id } = step else {
        return;
    };
    let completion = {
        let mut state = windows.borrow_mut();
        let pending = state.pending_quit.take();
        state.coordinator.borrow_mut().cancel_global_close(round_id);
        pending.zip(state.primary.clone())
    };
    if let Some((pending, (root, _))) = completion
        && let Some(root) = root.upgrade()
    {
        root.update(app, |root, cx| {
            root.request_quit(pending.intent, cx);
        });
    }
}

/// Freeze secondary windows before the main window starts any irreversible cleanup; user cancellation aborts the whole exit round.
///
/// @author kongweiguang
pub(super) fn begin_global_window_close(
    windows: Rc<RefCell<DesktopWindows>>,
    intent: QuitIntent,
    app: &mut App,
) {
    let coordinator = windows.borrow().coordinator.clone();
    let Some((round_id, _)) = coordinator.borrow_mut().begin_global_close() else {
        return;
    };
    windows.borrow_mut().pending_quit = Some(DesktopWindowQuit { round_id, intent });
    drive_global_window_close(windows, app);
}
