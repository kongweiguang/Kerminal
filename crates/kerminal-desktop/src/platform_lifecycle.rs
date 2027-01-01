//! GPUI main-thread tray lifecycle and Root exit gate bridge.
//!
//! @author kongweiguang

use gpui_kit::{AnyWindowHandle, App, AsyncApp, Entity, Global};
use kerminal_application::{
    AppResult,
    platform::{PlatformAvailability, TrayAction, TrayPort},
};
use kerminal_infrastructure::platform::tray::NativeTrayAdapter;
use kerminal_ui::{QuitIntent, RootView};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// App Global holds the non-Send native tray object so install and release both happen on the GPUI main thread.
struct TrayLifecycle {
    _adapter: NativeTrayAdapter,
    cancellation: CancellationToken,
}

impl Global for TrayLifecycle {}

/// Return platform capability separately from the actual tray owner so a Conditional state is not mistaken for a registered tray.
pub(super) struct TrayInstallReceipt {
    pub(super) availability: PlatformAvailability,
    pub(super) owner_installed: bool,
}

impl Drop for TrayLifecycle {
    /// Cancel the UI receiver first, then release the tray adapter so it stops and joins the native event bridge thread.
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

/// Install the tray on the GPUI main thread; the hide menu depends on real window capability, and owner state is reported only after Global registration.
/// @author kongweiguang
pub fn install(
    cx: &mut App,
    root: Entity<RootView>,
    window: AnyWindowHandle,
) -> AppResult<TrayInstallReceipt> {
    let hide_window_supported = window
        .update(cx, |_, window, _| window.supports_visibility_control())
        .unwrap_or(false);
    let mut adapter = NativeTrayAdapter::new(hide_window_supported);
    let availability = adapter.availability();
    if matches!(availability, PlatformAvailability::Unsupported { .. }) {
        return Ok(TrayInstallReceipt {
            availability,
            owner_installed: false,
        });
    }

    let (actions, mut receiver) = mpsc::channel(16);
    adapter.install(actions)?;
    let cancellation = CancellationToken::new();
    cx.set_global(TrayLifecycle {
        _adapter: adapter,
        cancellation: cancellation.clone(),
    });

    cx.spawn(async move |cx| {
        loop {
            let action = tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                action = receiver.recv() => action,
            };
            let Some(action) = action else {
                break;
            };
            dispatch_action(action, &root, window, cx);
        }
    })
    .detach();

    Ok(TrayInstallReceipt {
        availability,
        owner_installed: true,
    })
}

/// Map tray actions to platform visibility capabilities; windows that do not support hiding are not faked as hidden or auto-minimized.
fn dispatch_action(
    action: TrayAction,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
) {
    match action {
        TrayAction::Show => set_window_visibility(true, root, window, cx),
        TrayAction::Hide => set_window_visibility(false, root, window, cx),
        TrayAction::Quit => {
            root.update(cx, |root, cx| {
                root.request_quit(QuitIntent::Exit, cx);
            });
        }
    }
}

/// Update user state only after the backend accepts a real hide/show request; on show, also ask GPUI to activate the app and window,
/// avoiding the macOS window remaining behind other apps when clicking the status bar tray.
///
/// @author kongweiguang
fn set_window_visibility(
    visible: bool,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
) {
    let result = window.update(cx, |_, window, app| {
        let supported = window.supports_visibility_control();
        let applied = supported && window.set_window_visibility(visible).is_ok();
        if supported && applied && visible {
            window.activate_window();
            app.activate(true);
        }
        (supported, applied)
    });

    match result {
        Ok((true, true)) => {}
        Ok((false, _)) => {
            tracing::warn!(event = "TRAY_WINDOW_VISIBILITY_UNSUPPORTED");
            report_visibility_failure(visible, root, cx);
        }
        Ok((true, false)) | Err(_) => {
            tracing::warn!(event = "TRAY_WINDOW_VISIBILITY_FAILED");
            report_visibility_failure(visible, root, cx);
        }
    }
}

/// Convert platform window failures into visible prompts containing no native handles or system error text.
/// @author kongweiguang
fn report_visibility_failure(visible: bool, root: &Entity<RootView>, cx: &mut AsyncApp) {
    let message = if visible {
        "窗口恢复请求失败，请从系统窗口列表手动恢复。"
    } else {
        "此平台未能隐藏窗口；窗口仍保持打开状态。"
    };
    root.update(cx, |root, cx| {
        root.report_host_status(message.to_owned(), cx)
    });
}
