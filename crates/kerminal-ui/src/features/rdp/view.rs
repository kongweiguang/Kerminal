//! 单个远程桌面会话的状态、帧缓存和资源生命周期。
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

/// Idle 属于界面恢复状态，协议阶段只在实际打开后出现。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpViewPhase {
    Idle,
    Session(RdpSessionPhase),
}

/// Context 面板只读取可展示信息，不持有帧数据、凭据或本地共享路径。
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

/// 仅在可展示的会话信息实际变化时发出，画面瓦片不会触发右栏投影。
pub(crate) struct RdpContextChanged;

impl EventEmitter<RdpContextChanged> for RdpSessionView {}

/// 只有此实体拥有当前窗口的纹理和对应会话，不跨标签共享焦点或连接。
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
    /// 全屏与悬浮栏只属于当前窗口，不写入会话配置。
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
    /// 保留窗口句柄以便关闭时即使视图不再绘制也能从原 atlas 回收纹理。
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
                        // 打开流程自行读取当前显示配置，避免迟到的展示回执覆盖它。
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

    /// 仅暴露上下文面板需要的只读投影，不让调用方访问会话和图像所有权。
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

    /// 保存状态永远清除瞬时启动意图，秘密和图像不属于该结构。
    pub(super) fn saved_state(&self) -> RdpSavedState {
        let mut state = self.saved.clone();
        state.auto_connect = false;
        state.capture_keyboard = self.capturing;
        state
    }

    /// 焦点句柄由内容宿主使用，避免重绘时抢走其他控件焦点。
    pub(crate) fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// 关闭 future 结束或被取消后释放门禁，使超时后的相同 owner 可再次回收。
    pub(super) fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    /// 仅完成首帧握手的连接接收普通输入，重连期间的手势不能排入新会话。
    pub(crate) fn is_connected(&self) -> bool {
        self.phase == RdpViewPhase::Session(RdpSessionPhase::Connected) && !self.is_closing()
    }

    /// 同一初始连接意图只消费一次，冷启动恢复保持空闲。
    pub(super) fn activate(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.saved.auto_connect) {
            self.connect(cx);
        }
    }

    /// 仅通知当前代次的宿主保存偏好，不让迟到回调影响同一 TabId 的新实例。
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

    /// 仅低频会话事件比较可展示快照，瓦片、光标和剪贴板文本不会触发右栏刷新。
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
                // 终态事件证明 actor 已结束；不再向失效队列发送释放或重复关闭。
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

    /// 空批次无需遍历或触碰纹理；替换时先退休旧图像，避免 GPU atlas 长期保留。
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

    /// 分辨率改变和关闭都要统一转交旧纹理回收，不能仅清空 HashMap。
    fn retire_all(&mut self) {
        self.retired_images
            .extend(self.tiles.drain().map(|(_, image)| image));
    }

    /// 隐藏或失焦即解除捕获，重新显示时再把最新待处理瓦片交给 GPU。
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

    /// 失焦前先交付最新指针位置，释放远端按键后使旧定时器失效；队列失败必须返回。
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

    /// 输入队列满或关闭时展示真实错误并退出捕获，不能静默丢弃释放事件。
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
    /// 绘制前回收退休图像；全屏悬浮栏叠在画布上，不占远端桌面的布局高度。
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
