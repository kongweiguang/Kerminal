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
    AnyElement, AnyWindowHandle, Bounds, ClipboardItem, Context, Entity, EventEmitter, FocusHandle,
    Pixels, Render, RenderImage, Subscription, Window, div, prelude::*,
};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor, PublicErrorCode,
    connections::{
        management::HostManagementService,
        rdp_session::{
            RdpCloseReason, RdpDirtyTile, RdpInputCommand, RdpSessionEvent, RdpSessionHandle,
            RdpSessionMetadata, RdpSessionOpenRequest, RdpSessionPhase, RdpSessionService,
        },
    },
};
use kerminal_domain::identity::HostId;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

#[path = "lifecycle.rs"]
mod lifecycle;
#[path = "pending.rs"]
mod pending;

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
    content_identity: Option<ContentInstanceIdentity>,
    sessions: Arc<RdpSessionService>,
    executor: ApplicationTaskExecutor,
    pub(super) focus: FocusHandle,
    owner_window: AnyWindowHandle,
    _blur: Subscription,
    _release: Subscription,
    pub(super) phase: RdpViewPhase,
    pub(super) detail: Option<String>,
    pub(super) host_name: String,
    pub(super) endpoint: String,
    pub(super) metadata: RdpSessionMetadata,
    pub(super) tiles: HashMap<(u16, u16), Arc<RenderImage>>,
    pub(super) retired_images: Vec<Arc<RenderImage>>,
    pending_tiles: HashMap<(u16, u16), RdpDirtyTile>,
    pub(super) tile_size: u16,
    pub(super) canvas_bounds: Option<Bounds<Pixels>>,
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
    pub(super) password: Entity<super::password::RdpPasswordInput>,
    pub(super) auth_failed: bool,
    pub(super) capturing: bool,
    pub(super) session: Option<Arc<dyn RdpSessionHandle>>,
    pending_open: Option<PendingOpen>,
    cancellation: CancellationToken,
    opening_generation: u64,
    closing: Arc<AtomicBool>,
    last_clipboard: Option<String>,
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
        let blur = cx.on_blur(&focus, window, |view, window, cx| {
            if let Err(error) = view.release_capture() {
                view.detail = Some(error.public_message().to_owned());
            }
            view.state_changed(window, cx);
            cx.notify();
        });
        let owner_window = window.window_handle();
        let release = cx.on_release(move |view: &mut Self, app| {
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
        if let Some(hosts) = hosts {
            let id = saved.host_id.clone();
            let task_executor = executor.clone();
            cx.spawn(async move |this, cx| {
                let result = task_executor
                    .run(move |_| async move { hosts.load_host(&id).await })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    if let Ok(Some(host)) = result {
                        view.host_name = host.name;
                        view.endpoint = format!("{}:{}", host.endpoint.host, host.endpoint.port);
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
            executor,
            focus,
            owner_window,
            _blur: blur,
            _release: release,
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
            tile_size: 0,
            canvas_bounds: None,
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
            password,
            auth_failed: false,
            capturing: false,
            session: None,
            pending_open: None,
            cancellation: CancellationToken::new(),
            opening_generation: 0,
            closing: Arc::new(AtomicBool::new(false)),
            last_clipboard: None,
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
    pub(super) fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// 关闭 future 结束或被取消后释放门禁，使超时后的相同 owner 可再次回收。
    pub(super) fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    /// 仅完成首帧握手的连接接收普通输入，重连期间的手势不能排入新会话。
    pub(super) fn is_connected(&self) -> bool {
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
                        self.canvas_resized(bounds, cx);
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
                self.retire_all();
                self.pending_tiles.clear();
                self.generation = 0;
                self.metadata.resolution = (width, height);
                self.tile_size = tile_size;
            }
            RdpSessionEvent::TilesUpdated { generation, tiles }
                if generation >= self.generation =>
            {
                self.generation = generation;
                for tile in tiles {
                    self.pending_tiles.insert((tile.col, tile.row), tile);
                }
                if self.visible {
                    self.flush_tiles();
                }
            }
            RdpSessionEvent::TilesUpdated { .. } => {}
            RdpSessionEvent::MetadataUpdated(metadata) => self.metadata = metadata,
            RdpSessionEvent::ClipboardTextReceived(text) => {
                self.last_clipboard = Some(text.clone());
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            RdpSessionEvent::Closed { reason, message } => {
                let release_error = self.release_capture().err();
                self.retire_all();
                self.pending_tiles.clear();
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

    /// 每次替换先退休旧图像，避免 Arc 释放后 GPU atlas 仍保留纹理。
    fn flush_tiles(&mut self) {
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
    pub(super) fn visibility_changed(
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

    /// 即使本地状态已清空也发送统一释放命令；有界队列拒绝时把错误交还宿主。
    pub(super) fn release_capture(&mut self) -> AppResult<()> {
        self.capturing = false;
        self.skip_text = None;
        self.ime_marked = false;
        self.keyboard.release_all_modifiers();
        let mut first_error = None;
        if let Some(session) = &self.session {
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
        first_error.map_or(Ok(()), Err)
    }

    /// 只在文字发生变化时发送本机剪贴板，避免远端回写形成回环。
    pub(super) fn sync_clipboard(&mut self, cx: &mut Context<Self>) {
        if !self.is_connected() {
            return;
        }
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
            && self.last_clipboard.as_ref() != Some(&text)
            && let Some(session) = &self.session
        {
            match session.try_send_input(RdpInputCommand::SetClipboardText(text.clone())) {
                Ok(()) => self.last_clipboard = Some(text),
                Err(error) => {
                    self.detail = Some(error.public_message().to_owned());
                    cx.notify();
                }
            }
        }
    }

    /// 画布几何只在布局真正变化时提交；Fit 模式延迟 resize 以避免拖动时不断重建远端桌面。
    pub(super) fn canvas_resized(&mut self, bounds: Bounds<Pixels>, cx: &mut Context<Self>) {
        if self.canvas_bounds == Some(bounds) {
            return;
        }
        self.canvas_bounds = Some(bounds);
        self.resize_generation = self.resize_generation.wrapping_add(1);
        let generation = self.resize_generation;
        if self.saved.scale_mode != RdpScaleMode::Fit {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(350))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.resize_generation != generation
                    || view.saved.scale_mode != RdpScaleMode::Fit
                {
                    return;
                }
                let width = f32::from(bounds.size.width).clamp(0., f32::from(u16::MAX)) as u16;
                let height = f32::from(bounds.size.height).clamp(0., f32::from(u16::MAX)) as u16;
                let (width, height, scale_percent) =
                    kerminal_application::connections::rdp_session::normalize_rdp_dimensions(
                        width, height, 100,
                    );
                view.send_input(
                    RdpInputCommand::RequestResize {
                        width,
                        height,
                        scale_percent,
                    },
                    cx,
                );
            });
        })
        .detach();
    }

    /// 输入队列满或关闭时展示真实错误并退出捕获，不能静默丢弃释放事件。
    pub(super) fn send_input(&mut self, command: RdpInputCommand, cx: &mut Context<Self>) {
        if !self.is_connected() {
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
    /// 绘制前先回收退休图像，保证持续更新时 atlas 使用量有界。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for image in self.retired_images.drain(..) {
            let _ = window.drop_image(image);
        }
        let toolbar: AnyElement = super::toolbar::render(self, cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(toolbar)
            .child(super::canvas::render(self, cx))
    }
}
