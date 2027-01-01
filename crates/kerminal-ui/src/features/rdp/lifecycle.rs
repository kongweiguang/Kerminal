//! Resource ownership of RDP session open, cancel, retry, and close.
//!
//! @author kongweiguang

use super::*;

/// Fixed size only takes effect when width and height come as a pair and auto-fit is not selected; other configurations follow the window.
fn fixed_dimensions(display: &RdpDisplayOptions) -> Option<(u16, u16)> {
    if display.fullscreen {
        None
    } else {
        display.width.zip(display.height)
    }
}

/// Physical size and DPI use the same snapshot; a safe default size is kept before the canvas is measured.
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

/// The concurrency gate is released when the close future is cancelled or completes, so the same resource can be awaited again after timeout.
struct ClosingGuard(Arc<AtomicBool>);

impl Drop for ClosingGuard {
    /// The resource owner is still held by the view; releasing the gate does not mean the underlying resource is closed.
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl RdpSessionView {
    /// Auto-fit size is independent of local scaling; window changes are still coalesced while manual options request immediately.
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
        // A narrower actual canvas may trigger toolbar icon layout; the next frame reuses the updated measurement.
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

    /// Switching session size cancels the old debounced request; auto-fit uses the current canvas and presets are not DPI-scaled.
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

    /// The shared future awaiting the open result is also held by the close flow, so cancelling never loses responsibility for reclaiming a late session.
    pub(in crate::features::rdp) fn connect(&mut self, cx: &mut Context<Self>) {
        self.connect_with_password(None, cx);
    }

    /// Before opening, the display mode is determined from a cancellable host snapshot; the password is used only for this request and cleared by Zeroizing.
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
        // Wait for the host configuration of the current connection; resize must not be sent with the fixed/auto-fit mode of the previous connection.
        self.display = None;
        let pending = PendingOpen::new();
        self.pending_open = Some(pending.clone());
        // A new connection must wait for its own metadata and cannot reuse the certificate or clipboard state of the previous handshake.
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
                        // Read-only host loading is safe to cancel; the existing token is reused instead of letting the UI depend on Tokio macros.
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

    /// The event stream is awaited by the application executor; each event is only delivered back to the session generation that established it.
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

    /// Disconnect and reconnect first confirm the old resource is closed; on failure the handle is kept for user retry.
    pub(in crate::features::rdp) fn disconnect(&mut self, reconnect: bool, cx: &mut Context<Self>) {
        self.disconnect_with_password(reconnect, None, cx);
    }

    /// Input after authentication failure is only passed with this retry and is zeroized immediately if closing the old session fails.
    pub(in crate::features::rdp) fn retry(&mut self, cx: &mut Context<Self>) {
        let password = self.password.update(cx, |input, _| input.take());
        if self.session.is_some() || self.pending_open.is_some() {
            self.disconnect_with_password(true, password, cx);
        } else {
            self.connect_with_password(password, cx);
        }
    }

    /// Reconnect must first reclaim the old connection and keep the pending one-time password under zeroizing ownership.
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

    /// Cancels the connection and awaits the late open result; on failure the host still owns the entity for close retry.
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
            // The session must still close even if the input queue is already invalid, so a blur error never permanently blocks resource reclamation.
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
