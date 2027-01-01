//! macOS application menu actions, file descriptor limit tuning, and URL open listener.
//!
//! @author kongweiguang

use super::*;

/// macOS 菜单退出动作只桥接到 Root 关闭门禁，不直接结束 GPUI 应用。
/// @author kongweiguang
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.requestQuit", no_json, no_register)]
pub(super) struct MacApplicationQuit;

/// macOS 应用菜单“设置”动作，激活当前或主窗口并打开单例设置标签。
/// @author kongweiguang
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.openSettings", no_json, no_register)]
pub(super) struct MacOpenSettings;

/// macOS 标准应用与窗口菜单动作，补齐系统级隐藏、最小化、缩放与全屏交互。
/// @author kongweiguang
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.hide", no_json, no_register)]
pub(super) struct MacHide;

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.hideOthers", no_json, no_register)]
pub(super) struct MacHideOthers;

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.showAll", no_json, no_register)]
pub(super) struct MacShowAll;

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.minimizeWindow", no_json, no_register)]
pub(super) struct MacMinimizeWindow;

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.zoomWindow", no_json, no_register)]
pub(super) struct MacZoomWindow;

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.toggleFullScreen", no_json, no_register)]
pub(super) struct MacToggleFullScreen;

/// macOS 从 Finder/Dock 启动 GUI 进程时默认软文件描述符上限仅 256；
/// 启动早期按系统硬上限夹紧提升到 8192，避免多标签 PTY/SSH/MCP/监听触发 EMFILE。
///
/// @author kongweiguang
#[cfg(target_os = "macos")]
pub(super) fn configure_macos_file_descriptor_limit() {
    #[repr(C)]
    struct RLimit {
        rlim_cur: u64,
        rlim_max: u64,
    }
    const RLIMIT_NOFILE: i32 = 8;
    const TARGET_NOFILE: u64 = 8192;

    unsafe extern "C" {
        fn getrlimit(resource: i32, rlp: *mut RLimit) -> i32;
        fn setrlimit(resource: i32, rlp: *const RLimit) -> i32;
    }

    let mut limit = RLimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `getrlimit`/`setrlimit` 为 POSIX 系统调用，`limit` 在调用期间有效对齐且仅在启动早期单线程执行。
    unsafe {
        if getrlimit(RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < TARGET_NOFILE {
            let desired = TARGET_NOFILE.min(limit.rlim_max);
            if desired > limit.rlim_cur {
                limit.rlim_cur = desired;
                let _ = setrlimit(RLIMIT_NOFILE, &limit);
            }
        }
    }
}

/// 安装 macOS 原生菜单栏（应用 / 编辑 / 窗口）；其中 `Edit` 菜单注册 `OsAction` 选择器以保证
/// `NSOpenPanel`/`NSSavePanel` 等系统文件对话框支持标准 `Cmd+C/V/X/A`，同时不干扰终端快捷键。
///
/// @author kongweiguang
#[cfg(target_os = "macos")]
pub(super) fn install_macos_menus(
    desktop_windows: Rc<RefCell<DesktopWindows>>,
    primary_root: gpui_kit::Entity<RootView>,
    cx: &mut App,
) {
    let quit_root = primary_root.clone();
    cx.on_action(move |_: &MacApplicationQuit, app| {
        quit_root.update(app, |root, cx| {
            root.request_quit(QuitIntent::Exit, cx);
        });
    });

    let settings_windows = desktop_windows.clone();
    cx.on_action(move |_: &MacOpenSettings, app| {
        let target = {
            let state = settings_windows.borrow();
            let active = app.active_window();
            active
                .and_then(|active_handle| {
                    if state
                        .primary
                        .as_ref()
                        .is_some_and(|(_, handle)| *handle == active_handle)
                    {
                        return state.primary.clone();
                    }
                    state
                        .secondary
                        .values()
                        .find(|(_, handle)| *handle == active_handle)
                        .cloned()
                })
                .or_else(|| state.primary.clone())
        };
        if let Some((root, handle)) = target
            && let Some(root) = root.upgrade()
        {
            // GPUI 在 `App::dispatch_action` 内先借出当前活动窗口再触发全局 action 监听；
            // 延后一个微任务再 `handle.update`，确保活动窗口已归还 `App`，避免静默更新失败。
            app.spawn(async move |cx| {
                let _ = handle.update(cx, |_, window, app| {
                    let _ = show_and_activate_window(window, app);
                    root.update(app, |root, cx| {
                        root.open_preferences_tab(window, cx);
                    });
                });
            })
            .detach();
        }
    });

    cx.on_action(|_: &MacHide, app| app.hide());
    cx.on_action(|_: &MacHideOthers, app| app.hide_other_apps());
    cx.on_action(|_: &MacShowAll, app| app.unhide_other_apps());
    cx.on_action(|_: &MacMinimizeWindow, app| {
        if let Some(handle) = app.active_window() {
            app.spawn(async move |cx| {
                let _ = handle.update(cx, |_, window, _| window.minimize_window());
            })
            .detach();
        }
    });
    cx.on_action(|_: &MacZoomWindow, app| {
        if let Some(handle) = app.active_window() {
            app.spawn(async move |cx| {
                let _ = handle.update(cx, |_, window, _| window.zoom_window());
            })
            .detach();
        }
    });
    cx.on_action(|_: &MacToggleFullScreen, app| {
        if let Some(handle) = app.active_window() {
            app.spawn(async move |cx| {
                let _ = handle.update(cx, |_, window, _| window.toggle_fullscreen());
            })
            .detach();
        }
    });

    cx.bind_keys([
        KeyBinding::new("cmd-h", MacHide, None),
        KeyBinding::new("cmd-alt-h", MacHideOthers, None),
        KeyBinding::new("cmd-m", MacMinimizeWindow, None),
        KeyBinding::new("ctrl-cmd-f", MacToggleFullScreen, None),
    ]);

    // 根据用户真实生效的 `settings.open` / `application.quit` 动态同步原生菜单栏快捷键与
    // `!KerminalApp` 无窗口回退绑定：窗口聚焦时交由 `RootKeybindingRuntime`，用户清空或改键后
    // AppKit 菜单不再通过 `performKeyEquivalent:` 拦截旧的 `Cmd+Q` / `Cmd+,`。
    let applied_menu_bindings: Rc<RefCell<(Option<String>, Option<String>)>> =
        Rc::new(RefCell::new((None, None)));
    let fallback_predicate = KeyBindingContextPredicate::parse("!KerminalApp")
        .ok()
        .map(Rc::new);
    let sync_menu_bindings = {
        let applied_menu_bindings = applied_menu_bindings.clone();
        move |desired: (Option<String>, Option<String>), app: &mut App| {
            let mut applied = applied_menu_bindings.borrow_mut();
            if *applied == desired {
                return;
            }
            let (old_settings, old_quit) = applied.clone();
            let (new_settings, new_quit) = desired.clone();
            let mut updates = Vec::new();
            if let Some(old_key) = old_settings
                && let Ok(binding) = KeyBinding::load(
                    &old_key,
                    Box::new(NoAction),
                    fallback_predicate.clone(),
                    false,
                    None,
                    app,
                )
            {
                updates.push(binding);
            }
            if let Some(old_key) = old_quit
                && let Ok(binding) = KeyBinding::load(
                    &old_key,
                    Box::new(NoAction),
                    fallback_predicate.clone(),
                    false,
                    None,
                    app,
                )
            {
                updates.push(binding);
            }
            if let Some(new_key) = new_settings
                && let Ok(binding) = KeyBinding::load(
                    &new_key,
                    Box::new(MacOpenSettings),
                    fallback_predicate.clone(),
                    false,
                    None,
                    app,
                )
            {
                updates.push(binding);
            }
            if let Some(new_key) = new_quit
                && let Ok(binding) = KeyBinding::load(
                    &new_key,
                    Box::new(MacApplicationQuit),
                    fallback_predicate.clone(),
                    false,
                    None,
                    app,
                )
            {
                updates.push(binding);
            }
            if !updates.is_empty() {
                app.bind_keys(updates);
            }
            *applied = desired;
            app.set_menus(build_macos_menus());
        }
    };

    cx.set_menus(build_macos_menus());
    let initial = primary_root.read(cx).macos_menu_keybindings();
    sync_menu_bindings(initial, cx);

    cx.observe(&primary_root, move |root, app| {
        let desired = root.read(app).macos_menu_keybindings();
        sync_menu_bindings(desired, app);
    })
    .detach();
}

/// 构造 macOS 原生菜单栏树；每次动态快捷键变更后复用同一声明重新同步给 AppKit。
///
/// @author kongweiguang
#[cfg(target_os = "macos")]
pub(super) fn build_macos_menus() -> [Menu; 3] {
    [
        Menu::new("Kerminal").items([
            MenuItem::action("Settings…", MacOpenSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Hide Kerminal", MacHide),
            MenuItem::action("Hide Others", MacHideOthers),
            MenuItem::action("Show All", MacShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Kerminal", MacApplicationQuit),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", gpui_kit::component::input::Undo, OsAction::Undo),
            MenuItem::os_action("Redo", gpui_kit::component::input::Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", gpui_kit::component::input::Cut, OsAction::Cut),
            MenuItem::os_action("Copy", gpui_kit::component::input::Copy, OsAction::Copy),
            MenuItem::os_action("Paste", gpui_kit::component::input::Paste, OsAction::Paste),
            MenuItem::os_action(
                "Select All",
                gpui_kit::component::input::SelectAll,
                OsAction::SelectAll,
            ),
        ]),
        Menu::new("Window").items([
            MenuItem::action("Minimize", MacMinimizeWindow),
            MenuItem::action("Zoom", MacZoomWindow),
        ]),
    ]
}

/// 注册 macOS URL 打开回调；只把原生 URL 封装为参数，业务解析仍由 Root 的同一 service 执行。
#[cfg(target_os = "macos")]
pub(super) fn install_open_url_listener(
    application: &gpui::Application,
    sender: ActivationQueueSender,
    runtime: tokio::runtime::Handle,
) {
    let executable = match std::env::current_exe() {
        Ok(path) => path.into_os_string(),
        Err(_) => {
            tracing::warn!(event = "MACOS_URL_LAUNCH_TARGET_UNAVAILABLE");
            return;
        }
    };
    application.on_open_urls(move |urls| {
        for url in urls {
            let activation =
                activation_from_os([executable.clone(), std::ffi::OsString::from(url)], None);
            match activation {
                Ok(Some(activation)) => {
                    let sender = sender.clone();
                    runtime.spawn(async move {
                        if let Err(error) =
                            sender.submit(ActivationRequest::External(activation)).await
                        {
                            if let Some(raw_os_error) = source_raw_os_error(&error) {
                                tracing::warn!(
                                    event = "MACOS_URL_ACTIVATION_QUEUE_REJECTED",
                                    code = error.public_code().as_str(),
                                    raw_os_error,
                                );
                            } else {
                                tracing::warn!(
                                    event = "MACOS_URL_ACTIVATION_QUEUE_REJECTED",
                                    code = error.public_code().as_str(),
                                );
                            }
                        }
                    });
                }
                Ok(None) => {}
                Err(_) => tracing::warn!(event = "MACOS_URL_ACTIVATION_INVALID"),
            }
        }
    });
}
