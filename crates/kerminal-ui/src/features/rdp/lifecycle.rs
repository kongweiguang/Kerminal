//! RDP 会话打开、取消、重试与关闭的资源所有权。
//!
//! @author kongweiguang

use super::*;

/// 固定尺寸只在宽高成对且未选自适应时生效，其余配置按窗口计算。
fn fixed_dimensions(display: &RdpDisplayOptions) -> Option<(u16, u16)> {
    if display.fullscreen {
        None
    } else {
        display.width.zip(display.height)
    }
}

/// 物理尺寸与 DPI 使用同一快照，未测量画布时保留安全的默认尺寸。
pub(super) fn display_dimensions(
    display: &RdpDisplayOptions,
    bounds: Option<Bounds<Pixels>>,
    scale_factor: f32,
) -> (u16, u16, u16) {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let percent = (scale * 100.0).round().clamp(100.0, 500.0) as u16;
    let (width, height) = fixed_dimensions(display).unwrap_or_else(|| {
        bounds
            .filter(|bounds| {
                f32::from(bounds.size.width) > 0.0 && f32::from(bounds.size.height) > 0.0
            })
            .map(|bounds| {
                (
                    (f32::from(bounds.size.width) * scale)
                        .round()
                        .clamp(0.0, f32::from(u16::MAX)) as u16,
                    (f32::from(bounds.size.height) * scale)
                        .round()
                        .clamp(0.0, f32::from(u16::MAX)) as u16,
                )
            })
            .unwrap_or((1280, 720))
    });
    kerminal_application::connections::rdp_session::normalize_rdp_dimensions(width, height, percent)
}

/// 关闭 future 被取消或完成时释放并发门禁，超时后同一资源可重新等待。
struct ClosingGuard(Arc<AtomicBool>);

impl Drop for ClosingGuard {
    /// 资源 owner 仍由视图持有，释放门禁不代表底层资源已经关闭。
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl RdpSessionView {
    /// 自适应尺寸独立于本地缩放；窗口变化仍合并，手动选项则立即请求。
    pub(in crate::features::rdp) fn canvas_resized(
        &mut self,
        bounds: Bounds<Pixels>,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) {
        if self.canvas_bounds == Some(bounds) && self.scale_factor == scale_factor {
            return;
        }
        self.canvas_bounds = Some(bounds);
        self.scale_factor = scale_factor;
        // 实际画布变窄可能触发工具栏图标布局，下一帧复用更新后的测量值。
        cx.notify();
        self.native_scroll = super::super::input::RdpViewportGeometry::clamp_native_scroll(
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
            self.metadata.resolution.0,
            self.metadata.resolution.1,
            self.native_scroll,
        );
        self.resize_generation = self.resize_generation.wrapping_add(1);
        let generation = self.resize_generation;
        if self
            .display
            .as_ref()
            .is_none_or(|display| fixed_dimensions(display).is_some())
        {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(350))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.resize_generation != generation {
                    return;
                }
                let Some(display) = view.display.as_ref() else {
                    return;
                };
                if fixed_dimensions(display).is_some() {
                    return;
                }
                let (width, height, scale_percent) =
                    display_dimensions(display, Some(bounds), scale_factor);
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

    /// 切换会话尺寸时取消旧防抖请求；自适应使用当前画布，预设不受 DPI 缩放。
    pub(in crate::features::rdp) fn select_display_size(
        &mut self,
        fixed: Option<(u16, u16)>,
        cx: &mut Context<Self>,
    ) {
        if !self.is_connected() {
            return;
        }
        let display = self.display.get_or_insert_default();
        display.fullscreen = fixed.is_none();
        display.width = fixed.map(|size| size.0);
        display.height = fixed.map(|size| size.1);
        if fixed.is_none() {
            self.saved.scale_mode = RdpScaleMode::Fit;
            self.native_scroll = (0.0, 0.0);
        }
        self.resize_generation = self.resize_generation.wrapping_add(1);
        if fixed.is_some() || self.canvas_bounds.is_some() {
            let (width, height, scale_percent) =
                display_dimensions(display, self.canvas_bounds, self.scale_factor);
            self.send_input(
                RdpInputCommand::RequestResize {
                    width,
                    height,
                    scale_percent,
                },
                cx,
            );
        }
        cx.notify();
    }

    /// 等待打开结果的共享 future 同时供关闭流程持有，取消后不会遗失迟到会话的回收责任。
    pub(in crate::features::rdp) fn connect(&mut self, cx: &mut Context<Self>) {
        self.connect_with_password(None, cx);
    }

    /// 打开前以可取消的主机快照确定显示模式；密码只用于本次请求并由 Zeroizing 清除。
    fn connect_with_password(
        &mut self,
        password: Option<Zeroizing<String>>,
        cx: &mut Context<Self>,
    ) {
        if self.is_closing() || self.pending_open.is_some() || self.session.is_some() {
            return;
        }
        self.auth_failed = false;
        self.cancellation = CancellationToken::new();
        self.opening_generation = self.opening_generation.wrapping_add(1);
        let generation = self.opening_generation;
        let service = self.sessions.clone();
        let executor = self.executor.clone();
        let cancellation = self.cancellation.clone();
        let hosts = self.hosts.clone();
        let host_id = self.saved.host_id.clone();
        let bounds = self.canvas_bounds;
        let scale_factor = self.scale_factor;
        // 等待当前连接的主机配置，不能用上次连接的固定/自适应模式发送 resize。
        self.display = None;
        let pending = PendingOpen::new();
        self.pending_open = Some(pending.clone());
        // 新连接必须等待自己的元数据，不能沿用上一次握手的证书或剪贴板状态。
        self.metadata = RdpSessionMetadata {
            resolution: (0, 0),
            rtt_ms: None,
            cert_sha256: None,
            cert_subject: None,
            shared_folder_names: Vec::new(),
            clipboard_ready: false,
        };
        self.reset_clipboard();
        self.phase = RdpViewPhase::Session(RdpSessionPhase::ConnectingTcp);
        self.detail = None;
        cx.emit(RdpContextChanged);
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |cancel| async move {
                    let host = if let Some(hosts) = hosts {
                        // 只读主机加载可安全取消；复用现有 token 而不让 UI 依赖 Tokio 宏。
                        let loaded = cancel
                            .run_until_cancelled(hosts.load_host(&host_id))
                            .await
                            .ok_or_else(|| AppError::cancelled("RDP 会话打开已取消"))??;
                        Some(loaded.ok_or_else(|| AppError::not_found("RDP 主机"))?)
                    } else {
                        None
                    };
                    let display = host
                        .as_ref()
                        .map(|host| host.rdp_display.clone())
                        .unwrap_or_default();
                    let (initial_width, initial_height, scale_percent) =
                        display_dimensions(&display, bounds, scale_factor);
                    let request = RdpSessionOpenRequest {
                        host_id,
                        override_password: password,
                        initial_width,
                        initial_height,
                        scale_percent,
                    };
                    let session = service.open(request, cancel).await?;
                    Ok((session, host, display))
                })
                .await;
            pending.finish(
                result
                    .as_ref()
                    .map(|(session, _, _)| session.clone())
                    .map_err(Clone::clone),
            );
            let _ = this.update(cx, |view, cx| {
                if view.opening_generation != generation || view.is_closing() {
                    return;
                }
                view.pending_open = None;
                match result {
                    Ok((session, host, display)) => {
                        if let Some(host) = host {
                            view.host_name = host.name;
                            view.endpoint =
                                format!("{}:{}", host.endpoint.host, host.endpoint.port);
                        }
                        view.display = Some(display);
                        view.session = Some(session.clone());
                        view.observe(session, generation, cx);
                    }
                    Err(error) => {
                        view.phase = RdpViewPhase::Session(RdpSessionPhase::Failed);
                        view.auth_failed =
                            error.public_code() == PublicErrorCode::AuthenticationFailed;
                        view.detail = Some(error.public_message().to_owned());
                        cx.emit(RdpContextChanged);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 事件流由应用执行器等待；每次只回投到建立它的会话代次。
    fn observe(&self, session: Arc<dyn RdpSessionHandle>, generation: u64, cx: &mut Context<Self>) {
        let mut stream = session.subscribe();
        let executor = self.executor.clone();
        let cancellation = self.cancellation.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let token = cancellation.clone();
                let result = executor
                    .run_cancellable(token, move |cancel| async move {
                        let event = stream.recv(cancel).await?;
                        Ok((stream, event))
                    })
                    .await;
                match result {
                    Ok((next_stream, Some(event))) => {
                        stream = next_stream;
                        let closed = matches!(event, RdpSessionEvent::Closed { .. });
                        if this
                            .update(cx, |view, cx| {
                                if view.opening_generation == generation && !view.is_closing() {
                                    view.apply_event(event, cx);
                                }
                            })
                            .is_err()
                        {
                            break;
                        }
                        if closed {
                            break;
                        }
                    }
                    Ok((_, None)) => {
                        let _ = this.update(cx, |view, cx| {
                            if view.opening_generation == generation && !view.is_closing() {
                                view.apply_event(
                                    RdpSessionEvent::Closed {
                                        reason: RdpCloseReason::RemoteDisconnected,
                                        message: None,
                                    },
                                    cx,
                                );
                            }
                        });
                        break;
                    }
                    Err(error) => {
                        if !cancellation.is_cancelled() {
                            let _ = this.update(cx, |view, cx| {
                                if view.opening_generation == generation && !view.is_closing() {
                                    view.reset_clipboard();
                                    view.phase = RdpViewPhase::Session(RdpSessionPhase::Failed);
                                    view.metadata.clipboard_ready = false;
                                    view.detail = Some(error.public_message().to_owned());
                                    cx.emit(RdpContextChanged);
                                    cx.notify();
                                }
                            });
                        }
                        break;
                    }
                }
            }
        })
        .detach();
    }

    /// 断开与重连先确认旧资源已关闭；失败继续保留句柄供用户重试。
    pub(in crate::features::rdp) fn disconnect(&mut self, reconnect: bool, cx: &mut Context<Self>) {
        self.disconnect_with_password(reconnect, None, cx);
    }

    /// 认证失败后的输入仅随这次重试传递，旧会话关闭失败时立即零化。
    pub(in crate::features::rdp) fn retry(&mut self, cx: &mut Context<Self>) {
        let password = self.password.update(cx, |input, _| input.take());
        if self.session.is_some() || self.pending_open.is_some() {
            self.disconnect_with_password(true, password, cx);
        } else {
            self.connect_with_password(password, cx);
        }
    }

    /// 重连必须先回收旧连接，并保持待用的一次性密码受零化所有权保护。
    fn disconnect_with_password(
        &mut self,
        reconnect: bool,
        password: Option<Zeroizing<String>>,
        cx: &mut Context<Self>,
    ) {
        if self.is_closing() {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let close = match self.begin_close(deadline, cx) {
            Ok(close) => close,
            Err(error) => {
                self.detail = Some(error.public_message().to_owned());
                cx.notify();
                return;
            }
        };
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move {
                    kerminal_application::executor::await_until(deadline, "关闭 RDP 会话", close)
                        .await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                match result {
                    Ok(()) => {
                        view.pending_open = None;
                        view.session = None;
                        view.phase = RdpViewPhase::Session(RdpSessionPhase::Disconnected);
                        view.metadata.clipboard_ready = false;
                        view.detail = None;
                        cx.emit(RdpContextChanged);
                        if reconnect {
                            view.connect_with_password(password, cx);
                        }
                    }
                    Err(error) => {
                        view.detail = Some(error.public_message().to_owned());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 取消连接并等待迟到打开结果，失败时宿主仍持有实体供重试关闭。
    pub(in crate::features::rdp) fn begin_close(
        &mut self,
        deadline: Instant,
        cx: &mut Context<Self>,
    ) -> AppResult<ContentCloseFuture> {
        if self.closing.swap(true, Ordering::AcqRel) {
            return Err(AppError::conflict("RDP 会话仍在关闭"));
        }
        let guard = ClosingGuard(self.closing.clone());
        self.password.update(cx, |password, _| password.clear());
        if let Err(error) = self.release_capture() {
            // 输入队列已失效也必须继续关闭会话，避免失焦错误永久阻止资源回收。
            self.detail = Some(error.public_message().to_owned());
        }
        self.reset_clipboard();
        self.opening_generation = self.opening_generation.wrapping_add(1);
        self.cancellation.cancel();
        self.retire_all();
        self.pending_tiles.clear();
        self.latest_tiles.clear();
        let images = std::mem::take(&mut self.retired_images);
        let owner = self.owner_window;
        cx.defer(move |cx| {
            let _ = owner.update(cx, |_, window, _| {
                for image in images {
                    let _ = window.drop_image(image);
                }
            });
        });
        let session = self.session.clone();
        let pending = self.pending_open.clone();
        Ok(Box::pin(async move {
            let _guard = guard;
            let session = match (session, pending) {
                (Some(session), _) => Some(session),
                (None, Some(pending)) => pending.await.ok(),
                (None, None) => None,
            };
            if let Some(session) = session {
                session.close_until(deadline).await?;
            }
            Ok(())
        }))
    }
}
