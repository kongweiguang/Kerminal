//! It supports GPUI event monitoring, off-screen restoration, and bounded persistence bridging capabilities.
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use gpui::{Bounds, Pixels, WindowBounds, point, px, size};
use gpui_kit::{App, Context, Global, Subscription, Window};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor,
    platform::window_state::{
        WindowRect, WindowStateLoad, WindowStateRepository, WindowStateSnapshot,
    },
    platform::{DesktopNotificationService, WindowVisibility as NotificationVisibility},
};
use tokio_util::sync::CancellationToken;

use crate::RootView;

const RESIZE_DEBOUNCE: Duration = Duration::from_millis(350);
const TITLEBAR_HEIGHT: i64 = 44;
const MIN_VISIBLE_TITLEBAR_WIDTH: i64 = 96;
const MIN_VISIBLE_TITLEBAR_HEIGHT: i64 = 20;
const DEFAULT_WINDOW_RECT: WindowRect = WindowRect {
    x: 0,
    y: 0,
    width: 1280,
    height: 820,
};

/// Save the GPUI subscription within the app’s global settings, to prevent observers from being released prematurely during the window’s lifecycle.
pub struct WindowStateBinding {
    handle: WindowStateHandle,
    _subscriptions: Vec<Subscription>,
}

impl Global for WindowStateBinding {}

/// The handle of the cloneable window state is written, and the desktop explicitly flushes it within the same shutdown deadline.
#[derive(Clone)]
pub struct WindowStateHandle {
    controller: Arc<WindowStateController>,
}

struct WindowStateController {
    repository: Arc<dyn WindowStateRepository>,
    executor: ApplicationTaskExecutor,
    state: Mutex<WindowStateWriteState>,
}

struct WindowStateWriteState {
    latest: WindowStateSnapshot,
    revision: Option<u64>,
    generation: u64,
    persisted_generation: u64,
    worker_running: bool,
    read_only: bool,
    failure: Option<String>,
    completed: CancellationToken,
}

#[derive(Clone, Copy)]
struct VisibilityState {
    visible: bool,
    active: bool,
}

impl WindowStateBinding {
    /// The subscription window and sidebar are configured to share the same CAS writer. This ensures that the geometry of the window and its navigation elements do not overlap with each other.
    /// @author kongweiguang
    pub fn install(
        root: &mut RootView,
        window: &mut Window,
        executor: ApplicationTaskExecutor,
        repository: Arc<dyn WindowStateRepository>,
        loaded: WindowStateLoad,
        notifications: Option<Arc<DesktopNotificationService>>,
        cx: &mut Context<RootView>,
    ) -> Self {
        let (snapshot, revision, read_only, failure) = match loaded {
            WindowStateLoad::Restored {
                snapshot, revision, ..
            } => (snapshot, revision, false, None),
            WindowStateLoad::Unavailable { reason } => (
                snapshot_from_window(window, default_snapshot()),
                None,
                true,
                Some(reason.safe_message()),
            ),
            WindowStateLoad::Missing => (
                snapshot_from_window(window, default_snapshot()),
                None,
                false,
                None,
            ),
        };
        let navigation_state = snapshot.host_navigation.clone();
        let handle = WindowStateHandle {
            controller: Arc::new(WindowStateController {
                repository,
                executor,
                state: Mutex::new(WindowStateWriteState {
                    latest: snapshot,
                    revision,
                    generation: 0,
                    persisted_generation: 0,
                    worker_running: false,
                    read_only,
                    failure: failure.clone(),
                    completed: CancellationToken::new(),
                }),
            }),
        };

        if let Some(message) = failure {
            root.report_host_status(message, cx);
        }

        let bounds_handle = handle.clone();
        let bounds_subscription = cx.observe_window_bounds(window, move |_, window, cx| {
            let previous = bounds_handle.snapshot();
            bounds_handle.capture(snapshot_from_window(window, previous), cx);
        });

        let visibility_state = Arc::new(Mutex::new(VisibilityState {
            visible: window.is_visible(),
            active: window.is_window_active(),
        }));
        apply_notification_visibility(&notifications, Arc::clone(&visibility_state));
        let visibility_notifications = notifications.clone();
        let visibility_state_for_event = Arc::clone(&visibility_state);
        let visibility_subscription =
            cx.observe_window_visibility(window, move |_, visibility, window, _cx| {
                if let Ok(mut current) = visibility_state_for_event.lock() {
                    current.visible = visibility.is_visible();
                    current.active = window.is_window_active();
                }
                apply_notification_visibility(
                    &visibility_notifications,
                    Arc::clone(&visibility_state_for_event),
                );
            });

        let activation_notifications = notifications;
        let activation_state = Arc::clone(&visibility_state);
        let activation_subscription =
            cx.observe_window_activation(window, move |_, window, _cx| {
                if let Ok(mut current) = activation_state.lock() {
                    current.visible = window.is_visible();
                    current.active = window.is_window_active();
                }
                apply_notification_visibility(
                    &activation_notifications,
                    Arc::clone(&activation_state),
                );
            });

        let mut subscriptions = vec![
            bounds_subscription,
            visibility_subscription,
            activation_subscription,
        ];
        if let Some(navigation) = root.host_navigation_entity() {
            navigation.update(cx, |navigation, cx| {
                navigation.restore_window_state(navigation_state, cx)
            });
            let navigation_handle = handle.clone();
            subscriptions.push(cx.observe(&navigation, move |root, _, cx| {
                navigation_handle.capture_navigation(root, cx);
            }));
        }
        Self {
            handle,
            _subscriptions: subscriptions,
        }
    }

    /// Giving the desktop an independent flush handle; the subscription to GPUI observers is still maintained by Global.
    pub fn handle(&self) -> WindowStateHandle {
        self.handle.clone()
    }
}

impl WindowStateHandle {
    /// Retains the last valid state in case of platform abnormalities; cloning snapshots ensures that the sidebar collection does not share mutable references across threads.
    /// @author kongweiguang
    fn snapshot(&self) -> WindowStateSnapshot {
        self.controller
            .state
            .lock()
            .map(|state| state.latest.clone())
            .unwrap_or_else(|_| default_snapshot())
    }

    /// It’s possible to capture the navigation view before completing normal interactions or exiting the application. Scrolling the sidebar can also ensure that the state is properly saved upon exit.
    /// @author kongweiguang
    pub fn capture_navigation(&self, root: &RootView, cx: &mut Context<RootView>) {
        let Some(navigation) = root.host_navigation_entity() else {
            return;
        };
        let Some(navigation_state) = navigation.read(cx).window_state() else {
            return;
        };
        let mut snapshot = self.snapshot();
        snapshot.host_navigation = Some(navigation_state);
        self.capture(snapshot, cx);
    }

    /// The boundaries have been merged into a single, bounded debounce function. Subsequent CAS operations will be performed by the shared ApplicationTaskExecutor.
    fn capture(&self, snapshot: WindowStateSnapshot, cx: &mut Context<RootView>) {
        if !snapshot.normal_bounds.is_valid() {
            return;
        }
        let should_start = match self.controller.state.lock() {
            Ok(mut state) => {
                if state.read_only || state.latest == snapshot {
                    return;
                }
                state.latest = snapshot;
                state.generation = match state.generation.checked_add(1) {
                    Some(generation) => generation,
                    None => {
                        state.failure = Some("窗口状态变更过多，已停止自动保存。".to_owned());
                        return;
                    }
                };
                if state.worker_running || state.failure.is_some() {
                    false
                } else {
                    state.worker_running = true;
                    state.completed = CancellationToken::new();
                    true
                }
            }
            Err(_) => {
                tracing::warn!("window state observer lock is unavailable");
                return;
            }
        };
        if should_start {
            let handle = self.clone();
            cx.spawn(async move |view, cx| {
                cx.background_executor().timer(RESIZE_DEBOUNCE).await;
                if let Err(error) = handle.persist_pending().await {
                    let message = error.public_message().to_owned();
                    let _ = view.update(cx, |root, cx| root.report_host_status(message, cx));
                }
            })
            .detach();
        }
    }

    /// Submit the last snapshot that needs to be written; use the same absolute deadline to limit this future and the host’s closure.
    pub async fn flush(&self) -> AppResult<()> {
        loop {
            let (wait_for_worker, should_run) = {
                let mut state = self
                    .controller
                    .state
                    .lock()
                    .map_err(|_| AppError::infrastructure("窗口状态写入状态不可用"))?;
                if !state.worker_running && state.persisted_generation == state.generation {
                    return Ok(());
                }
                if state.read_only {
                    return Err(AppError::conflict("窗口状态处于只读恢复模式，原文件已保留"));
                }
                if state.worker_running {
                    (state.completed.clone(), false)
                } else {
                    // The exit path allows for one additional attempt to process the CAS that failed previously. The persistence layer still rejects any unknown overwrites using the original revision number.
                    state.failure = None;
                    state.worker_running = true;
                    state.completed = CancellationToken::new();
                    (state.completed.clone(), true)
                }
            };
            if should_run {
                return self.persist_pending().await;
            }
            wait_for_worker.cancelled().await;
        }
    }

    /// The CAS is only completed through the shared runtime. Cloning the current snapshot allows changes on the concurrent sidebar to be queued for subsequent writes.
    /// @author kongweiguang
    async fn persist_pending(&self) -> AppResult<()> {
        loop {
            let (snapshot, expected_revision, generation) = {
                let mut state = self
                    .controller
                    .state
                    .lock()
                    .map_err(|_| AppError::infrastructure("窗口状态写入状态不可用"))?;
                if state.read_only {
                    state.worker_running = false;
                    state.completed.cancel();
                    return Ok(());
                }
                if state.failure.is_some() {
                    return Err(AppError::infrastructure(
                        "窗口状态写入已停止，请查看窗口状态提示",
                    ));
                }
                if state.persisted_generation == state.generation {
                    state.worker_running = false;
                    state.completed.cancel();
                    return Ok(());
                }
                (state.latest.clone(), state.revision, state.generation)
            };

            let repository = Arc::clone(&self.controller.repository);
            let compare_result = self
                .controller
                .executor
                .run(move |_| async move {
                    repository
                        .compare_and_swap(expected_revision, snapshot)
                        .await
                })
                .await;
            match compare_result {
                Ok(revision) => {
                    let more_changes = match self.controller.state.lock() {
                        Ok(mut state) => {
                            state.revision = Some(revision);
                            state.persisted_generation = generation;
                            if state.generation == generation {
                                state.worker_running = false;
                                state.completed.cancel();
                                false
                            } else {
                                true
                            }
                        }
                        Err(_) => {
                            self.finish_worker(Some("窗口状态写入状态不可用".to_owned()));
                            return Err(AppError::infrastructure("窗口状态写入状态不可用"));
                        }
                    };
                    if more_changes {
                        continue;
                    }
                    return Ok(());
                }
                Err(error) => {
                    let message = error.public_message().to_owned();
                    self.finish_worker(Some(message.clone()));
                    return Err(error);
                }
            }
        }
    }

    /// End the only writer process and wake up all explicit flush waiters. In case of an error, retain the security summary for subsequent window and gate operations.
    fn finish_worker(&self, failure: Option<String>) {
        if let Ok(mut state) = self.controller.state.lock() {
            if let Some(message) = failure {
                state.failure = Some(message);
            }
            state.worker_running = false;
            state.completed.cancel();
        }
    }
}

/// Read the snapshot and move the off-screen window to an available monitor; if there is no valid record, use the default layout of GPUI.
pub fn restored_window_bounds(load: &WindowStateLoad, cx: &App) -> Option<WindowBounds> {
    let WindowStateLoad::Restored { snapshot, .. } = load else {
        return None;
    };
    let display_bounds = display_visible_rects(cx);
    let normal_bounds = restore_rect_for_displays(snapshot.normal_bounds, &display_bounds);
    let bounds = gpui_bounds(normal_bounds);
    Some(if snapshot.fullscreen {
        WindowBounds::Fullscreen(bounds)
    } else if snapshot.maximized {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    })
}

/// At least keep the title bar area visible; otherwise, re-center the window according to the primary display setting, to prevent the window from becoming disconnected after the screen is detached.
pub fn restore_rect_for_displays(rect: WindowRect, displays: &[WindowRect]) -> WindowRect {
    let Some(primary) = displays
        .first()
        .copied()
        .filter(|display| display_has_area(*display))
    else {
        return rect;
    };
    let max_width = displays
        .iter()
        .filter(|display| display_has_area(**display))
        .map(|display| display.width)
        .max()
        .unwrap_or(primary.width);
    let max_height = displays
        .iter()
        .filter(|display| display_has_area(**display))
        .map(|display| display.height)
        .max()
        .unwrap_or(primary.height);
    let rect = WindowRect {
        width: rect.width.min(max_width).max(1),
        height: rect.height.min(max_height).max(1),
        ..rect
    };
    if displays
        .iter()
        .any(|display| display_has_area(*display) && titlebar_intersects(rect, *display))
    {
        return rect;
    }
    let rect = clamp_rect_to_display(rect, primary);
    WindowRect {
        x: primary.x.saturating_add(
            i32::try_from(primary.width.saturating_sub(rect.width) / 2).unwrap_or(i32::MAX),
        ),
        y: primary.y.saturating_add(
            i32::try_from(primary.height.saturating_sub(rect.height) / 2).unwrap_or(i32::MAX),
        ),
        ..rect
    }
}

/// The visible area of the monitor should be non-zero, to avoid losing the recovery target when the low resolution or workspace is cut off.
fn display_has_area(display: WindowRect) -> bool {
    display.width > 0 && display.height > 0
}

/// First, limit the window size to the visible area of the main monitor. Then, check whether there is any screen area where the title bar strips can be operated on.
fn clamp_rect_to_display(rect: WindowRect, display: WindowRect) -> WindowRect {
    let width = rect.width.min(display.width).max(1);
    let height = rect.height.min(display.height).max(1);
    WindowRect {
        x: rect.x,
        y: rect.y,
        width,
        height,
    }
}

/// Only the intersection between the title bar at the top of the window and the visible display area is considered valid for recovery purposes. This ensures that the main content remains hidden, while the title bar remains visible on the screen.
fn titlebar_intersects(rect: WindowRect, display: WindowRect) -> bool {
    let left = i64::from(rect.x).max(i64::from(display.x));
    let right = (i64::from(rect.x) + i64::from(rect.width))
        .min(i64::from(display.x) + i64::from(display.width));
    let top = i64::from(rect.y).max(i64::from(display.y));
    let bottom =
        (i64::from(rect.y) + TITLEBAR_HEIGHT).min(i64::from(display.y) + i64::from(display.height));
    right - left >= MIN_VISIBLE_TITLEBAR_WIDTH && bottom - top >= MIN_VISIBLE_TITLEBAR_HEIGHT
}

/// Convert the existing visible bounds of GPUI into pure geometric DTOs. Platform queries will only occur during the UI callback when windows are created.
fn display_visible_rects(cx: &App) -> Vec<WindowRect> {
    let displays = cx.displays();
    let primary_id = cx.primary_display().map(|display| display.id());
    let mut rects = displays
        .iter()
        .filter_map(|display| rect_from_bounds(display.visible_bounds()))
        .collect::<Vec<_>>();
    if let Some(primary_id) = primary_id
        && let Some(index) = displays
            .iter()
            .position(|display| display.id() == primary_id)
        && let Some(primary) = rect_from_bounds(displays[index].visible_bounds())
        && let Some(primary_index) = rects.iter().position(|rect| *rect == primary)
    {
        rects.swap(0, primary_index);
    }
    rects
}

/// Convert the display rectangle into GPUI WindowBounds format. Keep the window’s position and size using the same pixel coordinate system.
fn gpui_bounds(rect: WindowRect) -> Bounds<Pixels> {
    Bounds {
        origin: point(px(rect.x as f32), px(rect.y as f32)),
        size: size(px(rect.width as f32), px(rect.height as f32)),
    }
}

/// Read the current GPUI geometry and the maximum/minimum window size settings. The latter two
/// values represent the restore rectangle of the GPUI interface. If the conversion fails, only the
/// last valid rectangle will be retained. Only the geometry information is updated; the status of
/// the sidebar remains unchanged.
/// @author kongweiguang
fn snapshot_from_window(window: &Window, previous: WindowStateSnapshot) -> WindowStateSnapshot {
    let bounds = window.window_bounds();
    let (normal_bounds, maximized, fullscreen) = match bounds {
        WindowBounds::Windowed(bounds) => (
            rect_from_bounds(bounds).unwrap_or(previous.normal_bounds),
            false,
            false,
        ),
        WindowBounds::Maximized(bounds) => (
            rect_from_bounds(bounds).unwrap_or(previous.normal_bounds),
            true,
            false,
        ),
        WindowBounds::Fullscreen(bounds) => (
            rect_from_bounds(bounds).unwrap_or(previous.normal_bounds),
            false,
            true,
        ),
    };
    WindowStateSnapshot {
        normal_bounds,
        maximized,
        fullscreen,
        host_navigation: previous.host_navigation,
    }
}

/// When starting up for the first time, no preset status is assigned to the sidebars. Instead, the default layout is determined based on the actual number of groups in the directory.
/// @author kongweiguang
fn default_snapshot() -> WindowStateSnapshot {
    WindowStateSnapshot {
        normal_bounds: DEFAULT_WINDOW_RECT,
        maximized: false,
        fullscreen: false,
        host_navigation: None,
    }
}

/// Only the limited coordinates are converted to integer pixels. For exceptional platform results, the previous valid rectangle provided by the caller is retained.
fn rect_from_bounds(bounds: Bounds<Pixels>) -> Option<WindowRect> {
    let x = f32::from(bounds.origin.x);
    let y = f32::from(bounds.origin.y);
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    if !x.is_finite() || !y.is_finite() || !width.is_finite() || !height.is_finite() {
        return None;
    }
    let rect = WindowRect {
        x: x.round() as i32,
        y: y.round() as i32,
        width: width.round().clamp(1.0, u32::MAX as f32) as u32,
        height: height.round().clamp(1.0, u32::MAX as f32) as u32,
    };
    rect.is_valid().then_some(rect)
}

/// Map the true visibility and activation state of the GPUI window to the notification strategy. Do not infer that the window is still in the foreground based on tray actions.
fn apply_notification_visibility(
    notifications: &Option<Arc<DesktopNotificationService>>,
    state: Arc<Mutex<VisibilityState>>,
) {
    let Some(notifications) = notifications else {
        return;
    };
    let Ok(state) = state.lock() else {
        tracing::warn!("window visibility state is unavailable");
        return;
    };
    let visibility = if !state.visible {
        NotificationVisibility::Hidden
    } else if state.active {
        NotificationVisibility::Foreground
    } else {
        NotificationVisibility::Minimized
    };
    if let Err(error) = notifications.set_window_visibility(visibility) {
        tracing::warn!(message = %error.public_message(), "notification visibility update failed");
    }
}
