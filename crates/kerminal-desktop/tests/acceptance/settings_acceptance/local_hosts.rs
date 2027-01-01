//! Verify the full connection path for Profile templates and standalone local hosts in background native windows.
//!
//! @author kongweiguang

use kerminal_application::connections::management::ManagedLocalHost;

use super::*;

const HOST_NAME: &str = "Acceptance Local Host";
const PROFILE_NAME: &str = "Edited Profile";
const INITIAL_CWD: &str = "C:\\Windows";
const INITIAL_ARG: &str = "/Q";
const INITIAL_ENV: &str = "K_SETTINGS_ACCEPTANCE=template";

/// Enter Profile settings directly from the host form and return to the draft; all writes still go through production controls before read-back.
///
/// @author kongweiguang
pub(super) async fn verify(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    services: &kerminal_ui::AppServices,
    context: &AcceptanceContext,
    screenshots: &mut Vec<CaptureRecord>,
) -> Result<Vec<SettingCheck>, Box<dyn Error>> {
    let original_sessions = root_state(cx, root, window)?
        .ready_local_session_ids()
        .to_vec();
    if original_sessions.is_empty() {
        return Err(
            io::Error::other("local host acceptance requires the existing terminal").into(),
        );
    }
    let profile_id = root_state(cx, root, window)?
        .profile_id()
        .ok_or_else(|| io::Error::other("saved Profile selection is missing"))?
        .to_owned();
    fill_profile_snapshot(cx, root, window, (INITIAL_CWD, INITIAL_ARG, INITIAL_ENV)).await?;
    save_profile(cx, root, window, &profile_id).await?;
    let template = profiles::read_profile(services, &profile_id).await?;
    if template.profile.name != PROFILE_NAME
        || template.profile.shell != "cmd.exe"
        || template.profile.cwd.as_deref() != Some(INITIAL_CWD)
        || template.profile.args != [INITIAL_ARG]
        || template
            .profile
            .env
            .get("K_SETTINGS_ACCEPTANCE")
            .map(String::as_str)
            != Some("template")
    {
        return Err(io::Error::other("Profile startup fields were not saved").into());
    }
    click_selector(cx, window, "preferences-close")?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        !state.modal_open()
    })
    .await?;
    wait_sidebar_default(cx, root, window, PROFILE_NAME).await?;
    if read_hosts(services)
        .await?
        .iter()
        .any(|host| host.id.as_str() == profile_id)
        || sidebar_name(cx, root, window, &profile_id)?.is_some()
    {
        return Err(io::Error::other("a Profile template appeared as a local host").into());
    }

    open_host_editor(cx, window).await?;
    select_local_protocol(cx, window).await?;
    fill_local_input(
        cx,
        root,
        window,
        "本地主机名称",
        "Local host name",
        HOST_NAME,
    )
    .await?;
    reveal_local_control(
        cx,
        root,
        window,
        LocalControl::Selector("connections-local-profile-edit"),
    )
    .await?;
    click_selector(cx, window, "connections-local-profile-edit")?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.modal_open() && state.page_id() == "profiles"
    })
    .await?;
    click_selector(cx, window, "preferences-close")?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        !state.modal_open()
    })
    .await?;
    wait_connections_modal(cx, root, window, true).await?;
    reveal_local_control(
        cx,
        root,
        window,
        LocalControl::Label("本地主机名称", "Local host name"),
    )
    .await?;
    wait_input_value(cx, window, "本地主机名称", "Local host name", HOST_NAME).await?;
    // Type a different Shell first, then select the template; if the menu did not truly execute, the later cmd.exe read-back necessarily fails.
    fill_local_input(
        cx,
        root,
        window,
        "Shell 程序路径",
        "Shell program path",
        "powershell.exe",
    )
    .await?;
    reveal_local_control(
        cx,
        root,
        window,
        LocalControl::Selector("connections-local-profile-picker"),
    )
    .await?;
    select_menu_item(cx, window, "connections-local-profile-picker", PROFILE_NAME).await?;
    reveal_local_control(
        cx,
        root,
        window,
        LocalControl::Label("Shell 程序路径", "Shell program path"),
    )
    .await?;
    wait_input_value(
        cx,
        window,
        "Shell 程序路径",
        "Shell program path",
        "cmd.exe",
    )
    .await?;
    click_selector(cx, window, "connections-local-editor-save")?;
    let host = wait_for_host(cx, window, services, HOST_NAME, true)
        .await?
        .ok_or_else(|| io::Error::other("saved local host is missing"))?;
    wait_connections_modal(cx, root, window, false).await?;
    if host.id.as_str() == profile_id
        || host.shell != template.profile.shell
        || host.args != template.profile.args
        || host.cwd != template.profile.cwd
        || host.environment_ref.is_none()
        || read_environment(services, &host).await? != template.profile.env
    {
        return Err(io::Error::other("local host did not copy the template snapshot").into());
    }
    ensure_host_row(cx, root, window, host.id.as_str(), HOST_NAME).await?;
    let created_capture = save_frame(
        cx,
        window,
        context
            .output_directory
            .join("settings-functional-local-host-created.png"),
    )?;
    screenshots.push(created_capture.clone());

    close_compact_sidebar(cx, window)?;
    press_key(cx, window, "ctrl-alt-s")?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.modal_open() && state.settings_ready() && state.draft_ready()
    })
    .await?;
    ensure_page(cx, root, window, "profiles", "profiles").await?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.profile_id() == Some(profile_id.as_str()) && state.profile_ready()
    })
    .await?;
    profiles::fill_profile_field(cx, root, window, "profile-shell-field", "powershell.exe").await?;
    fill_profile_snapshot(
        cx,
        root,
        window,
        ("C:\\", "-NoLogo", "K_SETTINGS_ACCEPTANCE=changed"),
    )
    .await?;
    save_profile(cx, root, window, &profile_id).await?;
    let changed = profiles::read_profile(services, &profile_id).await?;
    if changed.profile.shell != "powershell.exe"
        || changed.profile.cwd.as_deref() != Some("C:\\")
        || changed.profile.args != ["-NoLogo"]
        || changed
            .profile
            .env
            .get("K_SETTINGS_ACCEPTANCE")
            .map(String::as_str)
            != Some("changed")
    {
        return Err(io::Error::other("edited Profile startup fields were not saved").into());
    }
    let after_edit = read_host(services, &host)
        .await?
        .ok_or_else(|| io::Error::other("local host disappeared after Profile edit"))?;
    if after_edit.shell != host.shell
        || after_edit.args != host.args
        || after_edit.cwd != host.cwd
        || after_edit.environment_ref != host.environment_ref
        || read_environment(services, &after_edit).await? != template.profile.env
    {
        return Err(
            io::Error::other("editing the template changed the existing local host").into(),
        );
    }
    click_selector(cx, window, "preferences-close")?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        !state.modal_open()
    })
    .await?;
    ensure_host_row(cx, root, window, host.id.as_str(), HOST_NAME).await?;
    right_click_selector(
        cx,
        window,
        &format!("host-navigation-profile-{}", host.id.as_str()),
    )?;
    wait_menu_label(
        cx,
        window,
        &kerminal_ui::locale::text("删除本地主机…", "Delete local host…"),
    )
    .await?;
    click_menu_label(
        cx,
        window,
        &kerminal_ui::locale::text("删除本地主机…", "Delete local host…"),
    )?;
    if selector_visible(cx, window, "workbench-close-compact-host-drawer")? {
        click_selector(cx, window, "workbench-close-compact-host-drawer")?;
    }
    wait_clickable_selector(cx, window, "connections-delete-local-host-confirm").await?;
    click_selector(cx, window, "connections-delete-local-host-confirm")?;
    wait_for_host(cx, window, services, HOST_NAME, false).await?;
    wait_sidebar_absent(cx, root, window, host.id.as_str()).await?;
    ensure_sidebar_open(cx, window).await?;
    let deleted_capture = save_frame(
        cx,
        window,
        context
            .output_directory
            .join("settings-functional-local-host-deleted.png"),
    )?;
    screenshots.push(deleted_capture.clone());
    if profiles::read_profile(services, &profile_id)
        .await?
        .profile
        .name
        != PROFILE_NAME
    {
        return Err(io::Error::other("deleting the local host also changed its template").into());
    }
    // Later settings acceptance still opens the original modal via production shortcuts, keeping its page flow and focus tests unaffected by this round.
    close_compact_sidebar(cx, window)?;
    activate_existing_terminal_tab(cx, window)?;
    wait_terminal_workspace(cx, root, window, &original_sessions).await?;
    press_key(cx, window, "ctrl-alt-s")?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.modal_open() && state.settings_ready() && state.draft_ready()
    })
    .await?;
    Ok(vec![
        check("profile-template-not-a-host", "template-only", None),
        check(
            "profile-create-local-host",
            "copied-and-visible",
            Some(created_capture),
        ),
        check(
            "profile-edit-keeps-host-snapshot",
            "independent-snapshot",
            None,
        ),
        check(
            "profile-delete-local-host",
            "host-deleted-template-retained",
            Some(deleted_capture),
        ),
    ])
}

/// The report records only fixed result labels, avoiding isolated config, paths, or test environment values in logs.
/// @author kongweiguang
fn check(action: &'static str, result: &str, capture: Option<CaptureRecord>) -> SettingCheck {
    SettingCheck {
        action,
        passed: true,
        expected: result.to_owned(),
        observed: result.to_owned(),
        capture,
    }
}

/// Set non-empty fields via installed input controls so args, directory, and environment copies have real evidence.
/// @author kongweiguang
async fn fill_profile_snapshot(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    (cwd, args, env): (&str, &str, &str),
) -> Result<(), Box<dyn Error>> {
    fill_profile_input(
        cx,
        root,
        window,
        "工作目录（可选）",
        "Working directory (optional)",
        cwd,
    )
    .await?;
    reveal_settings_selector(cx, root, window, "profiles", "profile-advanced-toggle").await?;
    click_selector(cx, window, "profile-advanced-toggle")?;
    fill_profile_input(
        cx,
        root,
        window,
        "启动参数：每行一个参数",
        "Arguments: one per line",
        args,
    )
    .await?;
    fill_profile_input(
        cx,
        root,
        window,
        "环境变量：每行 KEY=VALUE",
        "Environment: one KEY=VALUE per line",
        env,
    )
    .await?;
    Ok(())
}

/// Explicitly wait for the save gate and visible buttons, avoiding treating async echo or uncommitted drafts as persisted.
/// @author kongweiguang
async fn save_profile(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    id: &str,
) -> Result<(), Box<dyn Error>> {
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.profile_id() == Some(id) && state.profile_input_ready()
    })
    .await?;
    reveal_settings_selector(cx, root, window, "profiles", "profile-save").await?;
    click_selector(cx, window, "profile-save")?;
    wait_for_state(cx, root, window, Instant::now() + ACTION_TIMEOUT, |state| {
        state.profile_id() == Some(id) && state.profile_ready()
    })
    .await?;
    Ok(())
}

/// The Profile page reveals target inputs step by step via the real wheel, using only their current accessible labels.
/// @author kongweiguang
async fn fill_profile_input(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    zh: &str,
    en: &str,
    value: &str,
) -> Result<(), Box<dyn Error>> {
    scroll_settings_content(cx, root, window, "profiles", 5_000.)?;
    for _ in 0..20 {
        if click_labeled_input(cx, root, window, zh, en, false)? {
            return type_focused_input(cx, window, zh, en, value).await;
        }
        scroll_settings_content(cx, root, window, "profiles", -180.)?;
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
    Err(io::Error::other(format!("Profile input {en:?} could not be revealed")).into())
}

/// The local editor has its own scroll area; clipped fields must not be clicked while typing.
/// @author kongweiguang
async fn fill_local_input(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    zh: &str,
    en: &str,
    value: &str,
) -> Result<(), Box<dyn Error>> {
    reveal_local_control(cx, root, window, LocalControl::Label(zh, en)).await?;
    if !click_labeled_input(cx, root, window, zh, en, true)? {
        return Err(io::Error::other(format!("local host input {en:?} is not visible")).into());
    }
    type_focused_input(cx, window, zh, en, value).await
}

#[derive(Clone, Copy)]
enum LocalControl<'a> {
    Selector(&'a str),
    Label(&'a str, &'a str),
}

/// Scroll to locate on the real host form and compare control with clip area, forbidding partially visible clicks.
/// @author kongweiguang
async fn reveal_local_control(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    control: LocalControl<'_>,
) -> Result<(), Box<dyn Error>> {
    scroll_local_editor(cx, root, window, 5_000.)?;
    for _ in 0..20 {
        let found = window.update(cx, |_, window, app| {
            ensure_hidden_window(window)?;
            draw_acceptance_frame(window, app);
            let clip = root.update(app, |root, cx| {
                root.settings_acceptance_local_editor_bounds(cx)
            });
            let bounds = match control {
                LocalControl::Selector(id) => selector_bounds(window, id).ok(),
                LocalControl::Label(zh, en) => {
                    labeled_input(window, zh, en).map(|item| item.bounds())
                }
            };
            Ok::<_, io::Error>(
                clip.zip(bounds)
                    .is_some_and(|(clip, bounds)| bounds_inside_viewport(bounds, clip)),
            )
        })??;
        if found {
            return Ok(());
        }
        scroll_local_editor(cx, root, window, -180.)?;
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
    Err(io::Error::other("local host control could not be revealed").into())
}

/// Wheel events go only to the host form clip area, never touching the OS input desktop.
/// @author kongweiguang
fn scroll_local_editor(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    delta: f32,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        draw_acceptance_frame(window, app);
        let clip = root
            .update(app, |root, cx| {
                root.settings_acceptance_local_editor_bounds(cx)
            })
            .ok_or_else(|| io::Error::other("local host editor is not mounted"))?;
        let event = ScrollEvent {
            position: clip.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(delta))),
            touch_phase: TouchPhase::Moved,
            ..ScrollEvent::default()
        };
        window.dispatch_event(event.to_platform_input(), app);
        Ok::<_, io::Error>(())
    })??;
    Ok(())
}

/// Match the placeholder label actually exposed by the Kit input and require unique identity.
/// @author kongweiguang
fn labeled_input(
    window: &gpui::Window,
    zh: &str,
    en: &str,
) -> Option<gpui_kit::base::test_support::ElementSnapshot> {
    let label = kerminal_ui::locale::text(zh.to_owned(), en.to_owned());
    let matches = gpui_kit::base::test_support::snapshots(window)
        .into_iter()
        .filter(|item| item.visible() && item.label() == Some(label.as_ref()))
        .collect::<Vec<_>>();
    (matches.len() == 1).then(|| matches[0].clone())
}

/// Control focus is gained by an actual click and cannot be rewritten directly on the input entity.
/// @author kongweiguang
fn click_labeled_input(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    zh: &str,
    en: &str,
    local: bool,
) -> Result<bool, Box<dyn Error>> {
    Ok(window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        draw_acceptance_frame(window, app);
        let clip = root.update(app, |root, cx| {
            if local {
                root.settings_acceptance_local_editor_bounds(cx)
            } else {
                Some(root.settings_acceptance_content_bounds(cx))
            }
        });
        let Some(item) = labeled_input(window, zh, en) else {
            return Ok::<_, io::Error>(false);
        };
        if !clip.is_some_and(|clip| bounds_inside_viewport(item.bounds(), clip)) {
            return Ok(false);
        }
        click_bounds(window, app, item.bounds(), en)?;
        Ok(true)
    })??)
}

/// Send characters one by one after confirming input focus in a newly drawn frame, avoiding the system clipboard.
/// @author kongweiguang
async fn type_focused_input(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    zh: &str,
    en: &str,
    value: &str,
) -> Result<(), Box<dyn Error>> {
    let focused = window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        draw_acceptance_frame(window, app);
        Ok::<_, io::Error>(
            labeled_input(window, zh, en).is_some_and(|item| item.focused() == Some(true)),
        )
    })??;
    if !focused {
        return Err(io::Error::other(format!("input {en:?} did not receive focus")).into());
    }
    press_key(cx, window, "secondary-a")?;
    press_key(cx, window, "backspace")?;
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        for character in value.chars() {
            let key = character.to_string();
            window.dispatch_keystroke(
                Keystroke {
                    modifiers: gpui::Modifiers::default(),
                    key: key.clone(),
                    key_char: Some(key),
                },
                app,
            );
        }
        Ok::<_, io::Error>(())
    })??;
    wait_input_value(cx, window, zh, en, value).await
}

/// Wait for the native accessible value of the input; sent keys do not replace UI acceptance success.
/// @author kongweiguang
async fn wait_input_value(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    zh: &str,
    en: &str,
    value: &str,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + ACTION_TIMEOUT;
    loop {
        let matches = window.update(cx, |_, window, app| {
            ensure_hidden_window(window)?;
            draw_acceptance_frame(window, app);
            Ok::<_, io::Error>(
                labeled_input(window, zh, en).is_some_and(|item| item.value() == Some(value)),
            )
        })??;
        if matches {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "input {en:?} did not receive the expected value"
            ))
            .into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Regular windows use the bottom add button; narrow windows open the same connection dialog via the drawer background menu.
/// @author kongweiguang
async fn open_host_editor(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
) -> Result<(), Box<dyn Error>> {
    ensure_sidebar_open(cx, window).await?;
    if selector_visible(cx, window, "workbench-create-host")? {
        click_selector(cx, window, "workbench-create-host")?;
    } else {
        right_click_drawer_background(cx, window)?;
        let label = kerminal_ui::locale::text("添加连接…", "Add connection…");
        wait_menu_label(cx, window, &label).await?;
        click_menu_label(cx, window, &label)?;
    }
    wait_selector(cx, window, "connections-editor-save").await
}

/// Choose the protocol from what the production UI actually shows, compatible with dropdown menus in very short windows.
/// @author kongweiguang
async fn select_local_protocol(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
) -> Result<(), Box<dyn Error>> {
    if selector_visible(cx, window, "connections-protocol-None")? {
        click_selector(cx, window, "connections-protocol-None")?;
    } else {
        wait_selector(cx, window, "connections-compact-protocol").await?;
        select_menu_item(cx, window, "connections-compact-protocol", "Local").await?;
    }
    wait_selector(cx, window, "connections-local-editor-save").await
}

/// The sidebar may unmount at narrow widths; open the corresponding host only via the actual switch button.
/// @author kongweiguang
async fn ensure_sidebar_open(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
) -> Result<(), Box<dyn Error>> {
    if selector_visible(cx, window, "workbench-create-host")?
        || selector_visible(cx, window, "workbench-close-compact-host-drawer")?
    {
        return Ok(());
    }
    click_selector(cx, window, "workbench-toggle-host-sidebar")?;
    let deadline = Instant::now() + ACTION_TIMEOUT;
    loop {
        if selector_visible(cx, window, "workbench-create-host")?
            || selector_visible(cx, window, "workbench-close-compact-host-drawer")?
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("host sidebar did not open").into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Close the compact drawer before executing the settings shortcut so its focus trap does not capture later input.
/// @author kongweiguang
fn close_compact_sidebar(cx: &mut AsyncApp, window: AnyWindowHandle) -> Result<(), Box<dyn Error>> {
    if selector_visible(cx, window, "workbench-close-compact-host-drawer")? {
        click_selector(cx, window, "workbench-close-compact-host-drawer")?;
    }
    Ok(())
}

/// The isolated config has no existing hosts; open the production background menu in the blank area at the drawer bottom.
/// @author kongweiguang
fn right_click_drawer_background(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        draw_acceptance_frame(window, app);
        let close = selector_bounds(window, "workbench-close-compact-host-drawer")?;
        let viewport = window.visual_viewport_bounds();
        let position = point(close.center().x - px(80.), viewport.bottom() - px(80.));
        dispatch_right_click(window, app, position);
        Ok::<_, io::Error>(())
    })??;
    Ok(())
}

/// Right-click the stable host ID, avoiding operating on other currently selected objects.
/// @author kongweiguang
fn right_click_selector(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    selector: &str,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        draw_acceptance_frame(window, app);
        let bounds = selector_bounds(window, selector)?;
        if !bounds_inside_viewport(bounds, window.visual_viewport_bounds()) {
            return Err(io::Error::other("host row is outside the viewport"));
        }
        dispatch_right_click(window, app, bounds.center());
        Ok::<_, io::Error>(())
    })??;
    Ok(())
}

/// Events go directly to the isolated window, never touching the OS mouse.
/// @author kongweiguang
fn dispatch_right_click(
    window: &mut gpui::Window,
    app: &mut App,
    position: gpui::Point<gpui::Pixels>,
) {
    for event in [
        MouseMoveEvent {
            position,
            ..Default::default()
        }
        .to_platform_input(),
        MouseDownEvent {
            button: MouseButton::Right,
            position,
            click_count: 1,
            ..Default::default()
        }
        .to_platform_input(),
        MouseUpEvent {
            button: MouseButton::Right,
            position,
            click_count: 1,
            ..Default::default()
        }
        .to_platform_input(),
    ] {
        window.dispatch_event(event, app);
    }
}

/// The list may be refreshing asynchronously; reopen the menu each time to read the latest entries, avoiding stale closures.
/// @author kongweiguang
async fn select_menu_item(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    trigger: &str,
    label: &str,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + ACTION_TIMEOUT;
    loop {
        click_selector(cx, window, trigger)?;
        let until = (Instant::now() + Duration::from_millis(700)).min(deadline);
        while Instant::now() < until {
            if menu_label_visible(cx, window, label)? {
                click_menu_label(cx, window, label)?;
                return Ok(());
            }
            cx.background_executor().timer(POLL_INTERVAL).await;
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!("menu item {label:?} did not appear")).into());
        }
        press_key(cx, window, "escape")?;
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Query only the unique menu item of the current frame each time, preventing clicks at old positions after async refresh.
/// @author kongweiguang
fn menu_label_visible(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    label: &str,
) -> Result<bool, Box<dyn Error>> {
    Ok(window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        draw_acceptance_frame(window, app);
        Ok::<_, io::Error>(
            gpui_kit::base::test_support::snapshots(window)
                .iter()
                .filter(|item| {
                    item.visible()
                        && item.role() == Some(gpui::Role::MenuItem)
                        && item.label() == Some(label)
                })
                .count()
                == 1,
        )
    })??)
}

/// Wait for the dynamically constructed menu to actually appear before triggering its action.
/// @author kongweiguang
async fn wait_menu_label(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    label: &str,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + ACTION_TIMEOUT;
    loop {
        if menu_label_visible(cx, window, label)? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!("menu item {label:?} did not appear")).into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Real menu clicks must hit a unique accessible item inside the viewport.
/// @author kongweiguang
fn click_menu_label(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    label: &str,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        draw_acceptance_frame(window, app);
        let items = gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter(|item| {
                item.visible()
                    && item.role() == Some(gpui::Role::MenuItem)
                    && item.label() == Some(label)
            })
            .collect::<Vec<_>>();
        if items.len() != 1 {
            return Err(io::Error::other(format!(
                "menu item {label:?} is not unique"
            )));
        }
        click_bounds(window, app, items[0].bounds(), label)
    })??;
    Ok(())
}

/// Read the selector again after each redraw, avoiding cached coordinates of unmounted pages.
/// @author kongweiguang
fn selector_visible(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    selector: &str,
) -> Result<bool, Box<dyn Error>> {
    Ok(window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        draw_acceptance_frame(window, app);
        Ok::<_, io::Error>(selector_bounds(window, selector).is_ok())
    })??)
}

/// Async editor or confirmation pages use real button mounting as the precondition for further operation.
/// @author kongweiguang
async fn wait_selector(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    selector: &str,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + ACTION_TIMEOUT;
    loop {
        if selector_visible(cx, window, selector)? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!("control {selector:?} did not appear")).into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// The delete confirmation may be temporarily disabled by catalog rereads after mounting; use actual Click capability as operable evidence.
/// Do not bypass production gates by modifying panel state, nor treat a default disabled marker as proof of enablement.
/// @author kongweiguang
async fn wait_clickable_selector(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    selector: &str,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + ACTION_TIMEOUT;
    let selector_id: ElementId = selector.to_owned().into();
    loop {
        let (ready, observation) = window.update(cx, |_, window, app| {
            ensure_hidden_window(window)?;
            draw_acceptance_frame(window, app);
            let target = gpui_kit::base::test_support::find(window, &[], &selector_id);
            let ready = target.as_ref().is_some_and(|target| {
                target.visible() && target.supports_click() && target.disabled() != Some(true)
            });
            Ok::<_, io::Error>((ready, format!("{target:?}")))
        })??;
        if ready {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "control {selector:?} did not become clickable: {observation}"
            ))
            .into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Modal close must be confirmed by Root's production receipt; a successful repository write alone does not prove UI completion.
/// @author kongweiguang
async fn wait_connections_modal(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    open: bool,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + ACTION_TIMEOUT;
    loop {
        let actual = window.update(cx, |_, window, app| {
            ensure_hidden_window(window)?;
            draw_acceptance_frame(window, app);
            Ok::<_, io::Error>(root.read(app).workbench_acceptance_connections_modal_open())
        })??;
        if actual == open {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("connection modal did not settle").into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Locate the same real Tab by its unique visible close button identity and click only its body not overlapping the close button.
///
/// @author kongweiguang
fn activate_existing_terminal_tab(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        draw_acceptance_frame(window, app);
        let targets = gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter(|item| item.visible())
            .filter_map(|item| match item.path().last() {
                Some(ElementId::Name(name)) => name
                    .strip_prefix("workspace-tab-close-")
                    .filter(|id| !id.is_empty())
                    .map(|id| (id.to_owned(), item.bounds())),
                _ => None,
            })
            .collect::<Vec<_>>();
        let [(id, close_bounds)] = targets.as_slice() else {
            return Err(io::Error::other(format!(
                "expected one existing terminal tab, found {}",
                targets.len()
            )));
        };
        let body = selector_bounds(window, &format!("workspace-tab-hitbox-{id}"))?;
        if body.center().x >= close_bounds.left() {
            return Err(io::Error::other(
                "terminal tab center overlaps its close button",
            ));
        }
        click_bounds(window, app, body, "existing terminal tab")
    })??;
    Ok(())
}

/// Wait for the existing Tab to truly restore the terminal workspace and confirm the original Ready session set was not rebuilt or replaced.
/// @author kongweiguang
async fn wait_terminal_workspace(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    original_sessions: &[String],
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + ACTION_TIMEOUT;
    loop {
        let terminal = window.update(cx, |_, window, app| {
            ensure_hidden_window(window)?;
            draw_acceptance_frame(window, app);
            Ok::<_, io::Error>(root.read(app).workbench_acceptance_local_profile_selected())
        })??;
        let sessions = root_state(cx, root, window)?
            .ready_local_session_ids()
            .to_vec();
        if terminal && sessions.as_slice() == original_sessions {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "terminal workspace did not resume after host deletion: terminal={terminal}, original_sessions={}, current_sessions={}, unchanged={}",
                original_sessions.len(),
                sessions.len(),
                sessions.as_slice() == original_sessions,
            ))
            .into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Default template names in the left sidebar prove the catalog refreshed; do not mistake an initial empty snapshot for template isolation success.
/// @author kongweiguang
async fn wait_sidebar_default(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    expected: &str,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + ACTION_TIMEOUT;
    loop {
        let name = window.update(cx, |_, window, app| {
            ensure_hidden_window(window)?;
            draw_acceptance_frame(window, app);
            Ok::<_, io::Error>(root.update(app, |root, cx| {
                root.settings_acceptance_default_profile_name(cx)
            }))
        })??;
        if name.as_deref() == Some(expected) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(
                io::Error::other("sidebar did not observe the saved default Profile").into(),
            );
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Read left-sidebar data by host ID, avoiding mistaking same-named templates for visible hosts.
/// @author kongweiguang
fn sidebar_name(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    id: &str,
) -> Result<Option<String>, Box<dyn Error>> {
    Ok(window.update(cx, |_, window, app| {
        ensure_hidden_window(window)?;
        draw_acceptance_frame(window, app);
        Ok::<_, io::Error>(root.update(app, |root, cx| {
            root.settings_acceptance_local_host_name(id, cx)
        }))
    })??)
}

/// Require both catalog identity and real row controls, ensuring hosts truly reach the user-operable left sidebar.
/// @author kongweiguang
async fn ensure_host_row(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    id: &str,
    name: &str,
) -> Result<(), Box<dyn Error>> {
    ensure_sidebar_open(cx, window).await?;
    let selector = format!("host-navigation-profile-{id}");
    let deadline = Instant::now() + ACTION_TIMEOUT;
    loop {
        if sidebar_name(cx, root, window, id)?.as_deref() == Some(name)
            && selector_visible(cx, window, &selector)?
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("saved local host did not appear in sidebar").into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// After delete confirmation wait for the catalog watcher receipt, preventing screenshots still containing old rows.
/// @author kongweiguang
async fn wait_sidebar_absent(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    id: &str,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + ACTION_TIMEOUT;
    loop {
        if sidebar_name(cx, root, window, id)?.is_none() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("deleted local host remained in sidebar").into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// List read-back runs on the same isolated application executor, not through the real home or bypass file paths.
/// @author kongweiguang
async fn read_hosts(
    services: &kerminal_ui::AppServices,
) -> Result<Vec<ManagedLocalHost>, Box<dyn Error>> {
    let hosts = services
        .hosts
        .clone()
        .ok_or_else(|| io::Error::other("host service is unavailable"))?;
    Ok(services
        .executor
        .run(move |_| async move { hosts.list_local_hosts().await })
        .await?
        .to_vec())
}

/// Read the latest version of the stable host ID to distinguish template changes from the host's own snapshot.
/// @author kongweiguang
async fn read_host(
    services: &kerminal_ui::AppServices,
    host: &ManagedLocalHost,
) -> Result<Option<ManagedLocalHost>, Box<dyn Error>> {
    let hosts = services
        .hosts
        .clone()
        .ok_or_else(|| io::Error::other("host service is unavailable"))?;
    let id = host.id.clone();
    Ok(services
        .executor
        .run(move |_| async move { hosts.load_local_host(&id).await })
        .await?)
}

/// Environment is decrypted only via the formal credential service and compared in memory, never entering reports, screenshot names, or diagnostic logs.
/// @author kongweiguang
async fn read_environment(
    services: &kerminal_ui::AppServices,
    host: &ManagedLocalHost,
) -> Result<std::collections::BTreeMap<String, String>, Box<dyn Error>> {
    let hosts = services
        .hosts
        .clone()
        .ok_or_else(|| io::Error::other("host service is unavailable"))?;
    let host = host.clone();
    Ok(services
        .executor
        .run(move |cancel| async move { hosts.read_local_environment(&host, &cancel).await })
        .await?)
}

/// Keep advancing hidden-window real frames while waiting for the repository result of the sole isolated host, ensuring async receipts are consumed.
/// Duplicate names and timeouts keep actual counts and expected state; unaccepted clicks cannot be misreported as completed writes.
/// @author kongweiguang
async fn wait_for_host(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    services: &kerminal_ui::AppServices,
    name: &str,
    present: bool,
) -> Result<Option<ManagedLocalHost>, Box<dyn Error>> {
    let deadline = Instant::now() + ACTION_TIMEOUT;
    loop {
        window.update(cx, |_, window, app| {
            ensure_hidden_window(window)?;
            draw_acceptance_frame(window, app);
            Ok::<_, io::Error>(())
        })??;
        let mut matches = read_hosts(services)
            .await?
            .into_iter()
            .filter(|host| host.name == name)
            .collect::<Vec<_>>();
        if matches.len() > 1 {
            return Err(io::Error::other("duplicate local hosts in isolated acceptance").into());
        }
        if matches.is_empty() != present {
            return Ok(matches.pop());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "local host persistence did not settle: expected_present={present}, actual_count={}",
                matches.len()
            ))
            .into());
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}
