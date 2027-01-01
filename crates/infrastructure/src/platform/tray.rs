//! A cross-platform native tray adapter. For Linux, the preferred backend is a GTK-free KSNI implementation with a tray icon.
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};

use kerminal_application::{
    AppError, AppResult,
    platform::{PlatformAvailability, TrayAction, TrayPort},
};
use tokio::sync::mpsc;
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};

const TRAY_ID: &str = "io.github.kongweiguang.kerminal";
const SHOW_ID: &str = "kerminal.tray.show";
const HIDE_ID: &str = "kerminal.tray.hide";
const QUIT_ID: &str = "kerminal.tray.quit";
const MAX_EVENTS_PER_SOURCE_PER_TURN: usize = 32;
const TRAY_IDLE_POLL_INTERVAL: Duration = Duration::from_millis(20);
const TRAY_BACKPRESSURE_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Using `Mutex + Condvar` to send stop signals eliminates the polling latency caused by relying on `thread::sleep` during shutdown processes.
///
/// @author kongweiguang
#[derive(Default)]
struct TrayStopSignal {
    stopped: Mutex<bool>,
    wake: Condvar,
}

impl TrayStopSignal {
    /// Set the stop flag and immediately wake up the event bridge thread that is currently waiting in an idle or backpressure mode.
    ///
    /// @author kongweiguang
    fn request_stop(&self) {
        let mut stopped = self
            .stopped
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *stopped = true;
        self.wake.notify_all();
    }

    /// Check whether a stop request has been received.
    fn is_stopped(&self) -> bool {
        *self
            .stopped
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Wait for the timeout notification on the dedicated synchronization event bridge thread; returning `true` indicates that immediate exit is required.
    ///
    /// @author kongweiguang
    fn wait_timeout(&self, duration: Duration) -> bool {
        let stopped = self
            .stopped
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *stopped {
            return true;
        }
        let (stopped, _) = self
            .wake
            .wait_timeout_while(stopped, duration, |flag| !*flag)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *stopped
    }
}

/// Only holds the native object on the platform UI thread corresponding to GPUI. Stops the event bridge and releases the tray handle during dropping.
pub struct NativeTrayAdapter {
    icon: Option<TrayIcon>,
    stop_bridge: Option<Arc<TrayStopSignal>>,
    bridge_thread: Option<JoinHandle<()>>,
    hide_window_supported: bool,
}

impl NativeTrayAdapter {
    /// Create a tray controller, and make the ability to hide real windows the only criterion for menu availability.
    pub fn new(hide_window_supported: bool) -> Self {
        Self {
            icon: None,
            stop_bridge: None,
            bridge_thread: None,
            hide_window_supported,
        }
    }
}

impl Default for NativeTrayAdapter {
    /// The hidden menu is disabled by default to prevent the display of unfulfillable tray actions when the window does not have the necessary capabilities.
    fn default() -> Self {
        Self::new(false)
    }
}

impl TrayPort for NativeTrayAdapter {
    /// Create an available menu and bridge global events; perform batch polling to prevent continuous tray events from starving the menu events or closing markers.
    fn install(&mut self, actions: mpsc::Sender<TrayAction>) -> AppResult<()> {
        if self.icon.is_some() {
            return Err(AppError::conflict("系统托盘已安装"));
        }

        let show = MenuItem::with_id(SHOW_ID, "显示 Kerminal", true, None);
        let (hide_label, hide_enabled) = if self.hide_window_supported {
            ("隐藏 Kerminal", true)
        } else {
            ("隐藏窗口不可用", false)
        };
        let hide = MenuItem::with_id(HIDE_ID, hide_label, hide_enabled, None);
        let separator = PredefinedMenuItem::separator();
        let quit = MenuItem::with_id(QUIT_ID, "退出 Kerminal", true, None);
        let menu = Menu::with_items(&[&show, &hide, &separator, &quit])
            .map_err(|error| AppError::infrastructure_with_source("托盘菜单创建失败", error))?;
        let tray = TrayIconBuilder::new()
            .with_id(TRAY_ID)
            .with_tooltip("Kerminal")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_icon(kerminal_tray_icon()?)
            .build()
            .map_err(|error| AppError::infrastructure_with_source("系统托盘安装失败", error))?;

        let tray_id = tray.id().clone();
        let stop = Arc::new(TrayStopSignal::default());
        let thread_stop = Arc::clone(&stop);
        let tray_events = TrayIconEvent::receiver().clone();
        let menu_events = MenuEvent::receiver().clone();
        let bridge_thread = thread::Builder::new()
            .name("kerminal-tray-events".to_owned())
            .spawn(move || {
                tracing::debug!(target: "desktop.tray", event = "TRAY_BRIDGE_THREAD_STARTED");
                run_event_bridge(
                    &thread_stop,
                    || tray_events.try_recv().ok(),
                    |event| {
                        if event.id() == &tray_id && tray_event_requests_show(&event) {
                            dispatch_tray_action(&actions, &thread_stop, TrayAction::Show);
                        }
                    },
                    || menu_events.try_recv().ok(),
                    |event| {
                        if let Some(action) = tray_action_for_menu_id(event.id().as_ref()) {
                            dispatch_tray_action(&actions, &thread_stop, action);
                        }
                    },
                );
                tracing::debug!(target: "desktop.tray", event = "TRAY_BRIDGE_THREAD_EXITED");
            })
            .map_err(|error| {
                AppError::infrastructure_with_source("托盘事件桥接线程启动失败", error)
            })?;

        self.icon = Some(tray);
        self.stop_bridge = Some(stop);
        self.bridge_thread = Some(bridge_thread);
        Ok(())
    }

    /// Linux KSNI can operate without the need for the GTK main loop, but the desktop environment still needs to provide a SNI watcher mechanism.
    fn availability(&self) -> PlatformAvailability {
        #[cfg(target_os = "linux")]
        {
            PlatformAvailability::Conditional {
                reason: "Linux 使用纯 D-Bus StatusNotifierItem；桌面需要 SNI watcher，GNOME 通常需安装 AppIndicator 扩展。".to_owned(),
            }
        }
        #[cfg(target_os = "macos")]
        {
            PlatformAvailability::Conditional {
                reason: "macOS 托盘必须在主线程的 GPUI 事件循环开始运行后安装。".to_owned(),
            }
        }
        #[cfg(target_os = "windows")]
        {
            PlatformAvailability::Conditional {
                reason: "Windows 托盘必须在 GPUI 原生事件循环线程安装。".to_owned(),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            PlatformAvailability::Unsupported {
                reason: "当前目标平台没有配置原生系统托盘实现。".to_owned(),
            }
        }
    }
}

impl Drop for NativeTrayAdapter {
    /// First, request to stop the operation, then join the event bridge that still holds the sender information. After that, release the native handle to maintain the order of resource ownership.
    fn drop(&mut self) {
        if let Some(stop) = self.stop_bridge.take() {
            tracing::debug!(target: "desktop.tray", event = "TRAY_BRIDGE_STOP_REQUESTED");
            stop.request_stop();
        }
        if let Some(thread) = self.bridge_thread.take() {
            tracing::debug!(target: "desktop.tray", event = "TRAY_BRIDGE_JOIN_BEGIN");
            match thread.join() {
                Ok(()) => {
                    tracing::debug!(target: "desktop.tray", event = "TRAY_BRIDGE_JOIN_COMPLETE")
                }
                Err(_) => {
                    tracing::warn!(target: "desktop.tray", event = "TRAY_BRIDGE_JOIN_PANICKED")
                }
            }
        }
        if self.icon.is_some() {
            tracing::debug!(target: "desktop.tray", event = "TRAY_NATIVE_ICON_RELEASE_BEGIN");
            drop(self.icon.take());
            tracing::debug!(target: "desktop.tray", event = "TRAY_NATIVE_ICON_RELEASE_COMPLETE");
        }
    }
}

/// Limited batches are processed in a round-robin manner based on their origin, thereby preventing one type of event from continuously occupying the global queue and blocking other requests.
fn run_event_bridge<T, M>(
    stop: &TrayStopSignal,
    mut try_tray_event: impl FnMut() -> Option<T>,
    mut handle_tray_event: impl FnMut(T),
    mut try_menu_event: impl FnMut() -> Option<M>,
    mut handle_menu_event: impl FnMut(M),
) {
    loop {
        if stop.is_stopped() {
            break;
        }

        let tray_count = drain_event_batch(stop, &mut try_tray_event, &mut handle_tray_event);
        if stop.is_stopped() {
            break;
        }

        let menu_count = drain_event_batch(stop, &mut try_menu_event, &mut handle_menu_event);
        if stop.is_stopped() {
            break;
        }

        if tray_count == 0 && menu_count == 0 && stop.wait_timeout(TRAY_IDLE_POLL_INTERVAL) {
            break;
        }
    }
}

/// The number of items that can be processed in each batch is limited by the number of events and the shared “stop” flag. This ensures that, even when sources from any origin remain active, the overall processing rate remains bounded and can be returned to a reasonable level.
fn drain_event_batch<E>(
    stop: &TrayStopSignal,
    try_event: &mut impl FnMut() -> Option<E>,
    handle_event: &mut impl FnMut(E),
) -> usize {
    let mut handled = 0;
    while handled < MAX_EVENTS_PER_SOURCE_PER_TURN && !stop.is_stopped() {
        let Some(event) = try_event() else {
            break;
        };
        handled += 1;
        handle_event(event);
    }
    handled
}

/// Map the three fixed menu IDs to corresponding application actions. Unknown menu items will not be propagated to the window layer.
fn tray_action_for_menu_id(menu_id: &str) -> Option<TrayAction> {
    match menu_id {
        SHOW_ID => Some(TrayAction::Show),
        HIDE_ID => Some(TrayAction::Hide),
        QUIT_ID => Some(TrayAction::Quit),
        _ => None,
    }
}

/// Click the left button of the tray to display the main window; events and button states that are not supported by the platform will be ignored by default.
fn tray_event_requests_show(event: &TrayIconEvent) -> bool {
    matches!(
        event,
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } | TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        }
    )
}

/// In the independent event bridge, the full queue can be subjected to interruptable backpressure, thereby avoiding loss of actions. This also prevents issues where nodes may wait indefinitely after being disconnected from the system.
fn dispatch_tray_action(
    actions: &mpsc::Sender<TrayAction>,
    stop: &TrayStopSignal,
    mut action: TrayAction,
) {
    loop {
        match actions.try_send(action) {
            Ok(()) => return,
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::warn!(target: "desktop.tray", "tray action queue is closed");
                return;
            }
            Err(mpsc::error::TrySendError::Full(returned)) => {
                action = returned;
                if stop.wait_timeout(TRAY_BACKPRESSURE_POLL_INTERVAL) {
                    tracing::debug!(target: "desktop.tray", "tray action abandoned during shutdown");
                    return;
                }
            }
        }
    }
}

/// Embed the original PNG files and reuse the existing PNG decoding dependencies. This ensures that the tray matches the application icons, without relying on the installation directory or working directory.
fn kerminal_tray_icon() -> AppResult<Icon> {
    let image = image::load_from_memory_with_format(
        include_bytes!("../../../../resources/icons/32x32.png"),
        image::ImageFormat::Png,
    )
    .map_err(|error| AppError::infrastructure_with_source("系统托盘图标解码失败", error))?
    .into_rgba8();
    let (width, height) = image.dimensions();
    Icon::from_rgba(image.into_raw(), width, height)
        .map_err(|error| AppError::infrastructure_with_source("系统托盘图标创建失败", error))
}

#[cfg(test)]
#[path = "../../tests/support/platform_tray_unit.rs"]
mod tests;
