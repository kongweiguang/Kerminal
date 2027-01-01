//! State, frame cache, and resource lifecycle of a single remote desktop session.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use gpui_kit::{
    AnyWindowHandle, Bounds, Context, Entity, EventEmitter, FocusHandle, Pixels, Render,
    RenderImage, Subscription, Window, div, prelude::*,
};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor, PublicErrorCode,
    connections::{
        management::{HostManagementService, RdpDisplayOptions},
        rdp_session::{
            RdpCloseReason, RdpDirtyTile, RdpInputCommand, RdpSessionEvent, RdpSessionHandle,
            RdpSessionMetadata, RdpSessionOpenRequest, RdpSessionPhase, RdpSessionService,
            RdpSystemClipboardPort,
        },
    },
};
use kerminal_domain::identity::HostId;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

#[path = "clipboard.rs"]
mod clipboard;
#[path = "detached_window.rs"]
pub(crate) mod detached_window;
#[path = "lifecycle.rs"]
mod lifecycle;
#[path = "pending.rs"]
mod pending;

#[cfg(test)]
use lifecycle::display_dimensions;
use pending::PendingOpen;

use super::content::{RdpSavedState, RdpScaleMode};
use crate::plugins::content::{ContentCloseFuture, ContentInstanceIdentity, ContentStateChanged};

#[cfg(test)]
#[path = "../../../tests/unit/rdp_view.rs"]
mod tests;

type OpenResult = AppResult<Arc<dyn RdpSessionHandle>>;

/// Idle is a UI restore state; protocol phases only appear after an actual open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpViewPhase {
    Idle,
    Session(RdpSessionPhase),
}

/// The Context panel only reads displayable information and holds no frame data, credentials, or local share paths.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RdpViewSnapshot {
    pub host_id: HostId,
    pub host_name: String,
    pub endpoint: String,
    pub phase: RdpViewPhase,
    pub resolution: (u16, u16),
    pub rtt_ms: Option<u32>,
    pub cert_sha256: Option<String>,
    pub cert_subject: Option<String>,
    pub shared_folder_names: Vec<String>,
    pub clipboard_ready: bool,
}

/// Emitted only when displayable session information actually changes; frame tiles never trigger the right-panel projection.
pub(crate) struct RdpContextChanged;

impl EventEmitter<RdpContextChanged> for RdpSessionView {}

/// Only this entity owns the textures and corresponding session of the current window; focus and connection are never shared across tabs.
pub struct RdpSessionView {
    pub(super) saved: RdpSavedState,
    pub(super) content_identity: Option<ContentInstanceIdentity>,
    sessions: Arc<RdpSessionService>,
    hosts: Option<HostManagementService>,
    executor: ApplicationTaskExecutor,
    pub(super) focus: FocusHandle,
    pub(super) owner_window: AnyWindowHandle,
    workspace_window: AnyWindowHandle,
    pub(super) detached: bool,
    pub(super) hidden_toolbar_hovered: bool,
    _blur: Subscription,
    _release: Subscription,
    _password_submit: Subscription,
    pub(super) phase: RdpViewPhase,
    pub(super) detail: Option<String>,
    pub(super) host_name: String,
    pub(super) endpoint: String,
    pub(super) metadata: RdpSessionMetadata,
    pub(super) tiles: HashMap<(u16, u16), Arc<RenderImage>>,
    pub(super) retired_images: Vec<Arc<RenderImage>>,
    pending_tiles: HashMap<(u16, u16), RdpDirtyTile>,
    latest_tiles: HashMap<(u16, u16), RdpDirtyTile>,
    pub(super) tile_size: u16,
    pub(super) canvas_bounds: Option<Bounds<Pixels>>,
    pub(super) native_scroll: (f32, f32),
    pub(super) display: Option<RdpDisplayOptions>,
    pub(super) scale_factor: f32,
    resize_generation: u64,
    pub(super) ime_marked: bool,
    pub(super) skip_text: Option<(Zeroizing<String>, Instant)>,
    pub(super) caps_lock: bool,
    generation: u64,
    visible: bool,
    window_active: bool,
    pub(super) keyboard: super::input::RdpKeyboardEncoder,
    pub(super) pressed_keys: HashMap<
        String,
        (
            u8,
            kerminal_application::connections::rdp_session::RdpScancodeKind,
        ),
    >,
    pub(super) pressed_mouse: HashSet<gpui_kit::MouseButton>,
    pub(super) last_pointer: Option<(u16, u16)>,
    pub(super) pointer_throttle: super::pointer::PointerThrottle,
    pub(super) password: Entity<super::password::RdpPasswordInput>,
    pub(super) auth_failed: bool,
    pub(super) capturing: bool,
    /// Fullscreen and the floating bar belong only to the current window and are never written into session configuration.
    pub(super) fullscreen: super::fullscreen::FullscreenHud,
    pub(super) session: Option<Arc<dyn RdpSessionHandle>>,
    pending_open: Option<PendingOpen>,
    cancellation: CancellationToken,
    opening_generation: u64,
    closing: Arc<AtomicBool>,
    pub(super) system_clipboard: Option<Arc<dyn RdpSystemClipboardPort>>,
    clipboard: clipboard::ClipboardState,
}

impl RdpSessionView {
    /// The window handle is kept so textures can be reclaimed from the original atlas at close even when the view no longer paints.
    pub(super) fn new(
        saved: RdpSavedState,
        content_identity: Option<ContentInstanceIdentity>,
        sessions: Arc<RdpSessionService>,
        hosts: Option<HostManagementService>,
        executor: ApplicationTaskExecutor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle().tab_stop(true);
        let password = cx.new(super::password::RdpPasswordInput::new);
        let password_submit = cx.subscribe(
            &password,
            |view, _, _: &super::password::RdpPasswordSubmit, cx| {
                view.retry(cx);
            },
        );
        let blur = cx.on_blur(&focus, window, |view, window, cx| {
            if let Err(error) = view.release_capture() {
                view.detail = Some(error.public_message().to_owned());
            }
            view.state_changed(window, cx);
            cx.notify();
        });
        let owner_window = window.window_handle();
        let release = cx.on_release(move |view: &mut Self, app| {
            let owner_window = view.owner_window;
            let mut images = std::mem::take(&mut view.retired_images);
            images.extend(view.tiles.drain().map(|(_, image)| image));
            if !images.is_empty() {
                app.defer(move |app| {
                    let _ = owner_window.update(app, |_, window, _| {
                        for image in images {
                            let _ = window.drop_image(image);
                        }
                    });
                });
            }
        });
        if let Some(hosts) = hosts.clone() {
            let id = saved.host_id.clone();
            let task_executor = executor.clone();
            cx.spawn(async move |this, cx| {
                let result = task_executor
                    .run(move |_| async move { hosts.load_host(&id).await })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    if (view.opening_generation == 0 || view.display.is_none())
                        && let Ok(Some(host)) = result
                    {
                        view.host_name = host.name;
                        view.endpoint = format!("{}:{}", host.endpoint.host, host.endpoint.port);
                        // The open flow reads the current display configuration itself, so a late display acknowledgement cannot overwrite it.
                        if view.opening_generation == 0 {
                            view.display = Some(host.rdp_display);
                        }
                        cx.emit(RdpContextChanged);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        Self {
            host_name: saved.host_id.as_str().to_owned(),
            endpoint: String::new(),
            saved,
            content_identity,
            sessions,
            hosts,
            executor,
            focus,
            owner_window,
            workspace_window: owner_window,
            detached: false,
            hidden_toolbar_hovered: false,
            _blur: blur,
            _release: release,
            _password_submit: password_submit,
            phase: RdpViewPhase::Idle,
            detail: None,
            metadata: RdpSessionMetadata {
                resolution: (0, 0),
                rtt_ms: None,
                cert_sha256: None,
                cert_subject: None,
                shared_folder_names: Vec::new(),
                clipboard_ready: false,
            },
            tiles: HashMap::new(),
            retired_images: Vec::new(),
            pending_tiles: HashMap::new(),
            latest_tiles: HashMap::new(),
            tile_size: 0,
            canvas_bounds: None,
            native_scroll: (0.0, 0.0),
            display: None,
            scale_factor: window.scale_factor(),
            resize_generation: 0,
            ime_marked: false,
            skip_text: None,
            caps_lock: false,
            generation: 0,
            visible: false,
            window_active: false,
            keyboard: super::input::RdpKeyboardEncoder::default(),
            pressed_keys: HashMap::new(),
            pressed_mouse: HashSet::new(),
            last_pointer: None,
            pointer_throttle: super::pointer::PointerThrottle::default(),
            password,
            auth_failed: false,
            capturing: false,
            fullscreen: super::fullscreen::FullscreenHud::default(),
            session: None,
            pending_open: None,
            cancellation: CancellationToken::new(),
            opening_generation: 0,
            closing: Arc::new(AtomicBool::new(false)),
            system_clipboard: None,
            clipboard: clipboard::ClipboardState::default(),
        }
    }

    /// Exposes only the read-only projection the context panel needs, without giving callers access to session or image ownership.
    pub fn snapshot(&self) -> RdpViewSnapshot {
        RdpViewSnapshot {
            host_id: self.saved.host_id.clone(),
            host_name: self.host_name.clone(),
            endpoint: self.endpoint.clone(),
            phase: self.phase,
            resolution: self.metadata.resolution,
            rtt_ms: self.metadata.rtt_ms,
            cert_sha256: self.metadata.cert_sha256.clone(),
            cert_subject: self.metadata.cert_subject.clone(),
            shared_folder_names: self.metadata.shared_folder_names.clone(),
            clipboard_ready: self.metadata.clipboard_ready,
        }
    }

    /// Saving state always clears transient launch intents; secrets and images never belong to this structure.
    pub(super) fn saved_state(&self) -> RdpSavedState {
        let mut state = self.saved.clone();
        state.auto_connect = false;
        state.capture_keyboard = self.capturing;
        state
    }

    /// The focus handle is used by the content host, avoiding focus theft from other controls during repaint.
    pub(crate) fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// The gate is released when the close future finishes or is cancelled, so the same owner can be reclaimed again after timeout.
    pub(super) fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    /// Only connections that completed the first-frame handshake receive normal input; gestures during reconnect never queue into the new session.
    pub(crate) fn is_connected(&self) -> bool {
        self.phase == RdpViewPhase::Session(RdpSessionPhase::Connected) && !self.is_closing()
    }

    /// The same initial connection intent is consumed only once; cold-start restore stays idle.
    pub(super) fn activate(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.saved.auto_connect) {
            self.connect(cx);
        }
    }

    /// Only the host of the current generation is notified to save preferences, so late callbacks never affect a new instance of the same TabId.
    pub(super) fn state_changed(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(identity) = &self.content_identity {
            window.dispatch_action(
                Box::new(ContentStateChanged {
                    identity: identity.clone(),
                }),
                cx,
            );
        }
    }

    /// Only low-frequency session events compare displayable snapshots; tiles, cursor, and clipboard text never trigger right-panel refresh.
    ///
    /// @author kongweiguang
    fn apply_event(&mut self, event: RdpSessionEvent, cx: &mut Context<Self>) {
        let before = matches!(
            &event,
            RdpSessionEvent::PhaseChanged { .. }
                | RdpSessionEvent::FrameResized { .. }
                | RdpSessionEvent::MetadataUpdated(_)
                | RdpSessionEvent::Closed { .. }
        )
        .then(|| self.snapshot());
        match event {
            RdpSessionEvent::PhaseChanged { phase, detail } => {
                let release_error = if phase != RdpSessionPhase::Connected
                    && (self.capturing
                        || !self.pressed_keys.is_empty()
                        || !self.pressed_mouse.is_empty())
                {
                    self.release_capture()
                        .err()
                        .map(|error| error.public_message().to_owned())
                } else {
                    None
                };
                if phase != RdpSessionPhase::Connected {
                    if self.phase != RdpViewPhase::Session(phase)
                        && (self.phase == RdpViewPhase::Session(RdpSessionPhase::Connected)
                            || matches!(
                                phase,
                                RdpSessionPhase::Reconnecting
                                    | RdpSessionPhase::Disconnected
                                    | RdpSessionPhase::Failed
                            ))
                    {
                        self.reset_clipboard();
                    }
                    let _ = self.pointer_throttle.reset();
                    self.last_pointer = None;
                }
                self.phase = RdpViewPhase::Session(phase);
                if matches!(
                    phase,
                    RdpSessionPhase::Reconnecting
                        | RdpSessionPhase::Disconnected
                        | RdpSessionPhase::Failed
                ) {
                    self.metadata.clipboard_ready = false;
                }
                self.detail = detail.or(release_error);
                if phase == RdpSessionPhase::Connected {
                    if let Some(bounds) = self.canvas_bounds.take() {
                        self.canvas_resized(bounds, self.scale_factor, cx);
                    }
                    if self.visible && self.window_active {
                        self.sync_clipboard(cx);
                    }
                }
            }
            RdpSessionEvent::FrameResized {
                width,
                height,
                tile_size,
            } => {
                let _ = self.pointer_throttle.reset();
                self.retire_all();
                self.pending_tiles.clear();
                self.latest_tiles.clear();
                self.generation = 0;
                if self.metadata.resolution != (width, height) {
                    self.native_scroll = (0.0, 0.0);
                }
                self.metadata.resolution = (width, height);
                self.tile_size = tile_size;
            }
            RdpSessionEvent::TilesUpdated { generation, tiles }
                if generation >= self.generation =>
            {
                self.generation = generation;
                if tiles.is_empty() {
                    return;
                }
                for tile in tiles {
                    let key = (tile.col, tile.row);
                    self.latest_tiles.insert(key, tile.clone());
                    self.pending_tiles.insert(key, tile);
                }
                if self.visible {
                    self.flush_tiles();
                }
            }
            RdpSessionEvent::TilesUpdated { .. } => return,
            RdpSessionEvent::MetadataUpdated(metadata) => {
                if self.metadata.resolution != metadata.resolution {
                    self.native_scroll = (0.0, 0.0);
                }
                self.metadata = metadata;
            }
            RdpSessionEvent::ClipboardTextReceived(text) => {
                self.receive_clipboard(clipboard::RemoteClipboard::Text(text), cx);
            }
            RdpSessionEvent::ClipboardImageReceived(png) => {
                self.receive_clipboard(clipboard::RemoteClipboard::Image(png), cx);
            }
            RdpSessionEvent::ClipboardFilesReceived { count, paths } => {
                self.receive_clipboard(clipboard::RemoteClipboard::Files { count, paths }, cx);
            }
            RdpSessionEvent::Closed { reason, message } => {
                // Terminal events prove the actor has ended; releases or duplicate closes are never sent to the invalid queue again.
                self.reset_clipboard();
                self.session = None;
                self.pending_open = None;
                let release_error = self.release_capture().err();
                self.retire_all();
                self.pending_tiles.clear();
                self.latest_tiles.clear();
                self.metadata.clipboard_ready = false;
                self.auth_failed = reason == RdpCloseReason::AuthFailed;
                self.phase = RdpViewPhase::Session(if self.auth_failed {
                    RdpSessionPhase::Failed
                } else {
                    RdpSessionPhase::Disconnected
                });
                self.detail = message
                    .or_else(|| release_error.map(|error| error.public_message().to_owned()));
            }
            RdpSessionEvent::CursorUpdated(_) => {}
        }
        if before.is_some_and(|before| before != self.snapshot()) {
            cx.emit(RdpContextChanged);
        }
        cx.notify();
    }

    /// Empty batches need no traversal or texture touching; on replacement old images are retired first, avoiding long-term GPU atlas retention.
    fn flush_tiles(&mut self) {
        if self.pending_tiles.is_empty() {
            return;
        }
        for (key, tile) in self.pending_tiles.drain() {
            if let Some(buffer) = image::RgbaImage::from_raw(
                u32::from(tile.width),
                u32::from(tile.height),
                tile.bgra_bytes.to_vec(),
            ) {
                let image = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
                if let Some(previous) = self.tiles.insert(key, image) {
                    self.retired_images.push(previous);
                }
            }
        }
    }

    /// Resolution change and close both uniformly hand old textures to reclamation; merely clearing the HashMap is not enough.
    fn retire_all(&mut self) {
        self.retired_images
            .extend(self.tiles.drain().map(|(_, image)| image));
    }

    /// Capture is released on hide or blur; the latest pending tiles are handed to the GPU when shown again.
    pub(crate) fn visibility_changed(
        &mut self,
        visible: bool,
        active: bool,
        cx: &mut Context<Self>,
    ) -> AppResult<()> {
        self.visible = visible;
        self.window_active = active;
        if !visible || !active {
            self.password.update(cx, |password, _| password.clear());
            let captured = self.capturing;
            self.release_capture()?;
            if captured && let Some(identity) = self.content_identity.clone() {
                let owner = self.owner_window;
                cx.defer(move |cx| {
                    let _ = owner.update(cx, |_, window, cx| {
                        window.dispatch_action(Box::new(ContentStateChanged { identity }), cx);
                    });
                });
            }
        }
        if visible {
            self.flush_tiles();
        }
        if visible && active {
            self.sync_clipboard(cx);
        }
        cx.notify();
        Ok(())
    }

    /// Deliver the latest pointer position before losing focus, invalidate old timers after releasing remote keys; queue failure must be reported.
    pub(super) fn release_capture(&mut self) -> AppResult<()> {
        self.cancel_clipboard_read();
        self.capturing = false;
        self.skip_text = None;
        self.ime_marked = false;
        self.keyboard.release_all_modifiers();
        let mut first_error = None;
        let pending_pointer = self.pointer_throttle.reset();
        if let Some(session) = &self.session {
            if let Some((x, y)) = pending_pointer
                && let Err(error) = session.try_send_input(RdpInputCommand::MouseMove { x, y })
            {
                first_error.get_or_insert(error);
            }
            if let Some((x, y)) = self.last_pointer {
                for button in self.pressed_mouse.drain() {
                    let input = super::input::RdpEncodedInput::MouseButton {
                        button: super::canvas::button(button),
                        pressed: false,
                        x,
                        y,
                    };
                    if let Err(error) = session.try_send_input(super::canvas::command(input)) {
                        first_error.get_or_insert(error);
                    }
                }
            } else {
                self.pressed_mouse.clear();
            }
            for (_, (scancode, kind)) in self.pressed_keys.drain() {
                if let Err(error) = session.try_send_input(RdpInputCommand::KeyScancode {
                    scancode,
                    kind,
                    pressed: false,
                }) {
                    first_error.get_or_insert(error);
                }
            }
            if let Err(error) = session.try_send_input(RdpInputCommand::ReleaseAllModifiers) {
                first_error.get_or_insert(error);
            }
        } else {
            self.pressed_mouse.clear();
            self.pressed_keys.clear();
        }
        self.last_pointer = None;
        first_error.map_or(Ok(()), Err)
    }

    /// When the input queue is full or closed, show the real error and exit capture; release events must never be silently dropped.
    pub(super) fn send_input(&mut self, command: RdpInputCommand, cx: &mut Context<Self>) {
        if !self.is_connected() {
            return;
        }
        if self.queue_paste_input(&command, cx) {
            return;
        }
        if let Some(session) = &self.session
            && let Err(error) = session.try_send_input(command)
        {
            self.capturing = false;
            self.detail = Some(error.public_message().to_owned());
            cx.notify();
        }
    }
}

impl Render for RdpSessionView {
    /// Retired images are reclaimed before painting; the fullscreen floating bar overlays the canvas and takes no layout height from the remote desktop.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for image in self.retired_images.drain(..) {
            let _ = window.drop_image(image);
        }
        let mut content = div().size_full().relative().flex().flex_col();
        if !self.fullscreen.active && !self.saved.toolbar_hidden {
            content = content.child(super::toolbar::render(self, window, cx));
        }
        content = content.child(super::canvas::render(self, cx));
        if self.fullscreen.active {
            content = content.child(super::fullscreen::render(self, window, cx));
        } else if self.saved.toolbar_hidden {
            content = content.child(super::toolbar::render_hidden(self, cx));
        }
        content
    }
}
