//! macOS application menu actions, file descriptor limit tuning, and URL open listener.
//!
//! @author kongweiguang

use super::*;

/// The macOS menu quit action only bridges to the Root shutdown gate and does not end the GPUI app directly.
/// @author kongweiguang
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.requestQuit", no_json, no_register)]
pub(super) struct MacApplicationQuit;

/// macOS app menu "Settings" action: activate the current or main window and open the singleton settings tab.
/// @author kongweiguang
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.openSettings", no_json, no_register)]
pub(super) struct MacOpenSettings;

/// macOS standard app and window menu actions, completing system-level hide, minimize, zoom, and full-screen interaction.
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

/// When macOS launches a GUI process from Finder/Dock, the default soft file descriptor limit is only 256;
/// early in startup raise it clamped to the system hard limit up to 8192, avoiding EMFILE from multi-tab PTY/SSH/MCP/listener load.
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
    // SAFETY: `getrlimit`/`setrlimit` are POSIX syscalls, `limit` stays properly aligned during the call, and this runs single-threaded early in startup.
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

/// Install the macOS native menu bar (App / Edit / Window); the `Edit` menu registers `OsAction` selectors to ensure
/// system file dialogs like `NSOpenPanel`/`NSSavePanel` support standard `Cmd+C/V/X/A` without interfering with terminal shortcuts.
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
            // GPUI borrows the current active window inside `App::dispatch_action` before firing global action listeners;
            // defer one microtask before `handle.update` so the active window has returned to `App`, avoiding silent update failure.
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

    // Dynamically sync native menu bar shortcuts and the `!KerminalApp` windowless fallback binding from the user's effective
    // `settings.open` / `application.quit`: when a window is focused, `RootKeybindingRuntime` handles them; after the user clears or remaps keys,
    // the AppKit menu no longer intercepts old `Cmd+Q` / `Cmd+,` via `performKeyEquivalent:`.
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

/// Build the macOS native menu bar tree; after each dynamic shortcut change, resync the same declaration to AppKit.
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

/// Register the macOS URL open callback; it only wraps the native URL as an argument, and business parsing still runs in Root's same service.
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
