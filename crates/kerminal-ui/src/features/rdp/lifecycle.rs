//! RDP 会话打开、取消、重试与关闭的资源所有权。
//!
//! @author kongweiguang

use super::*;

/// 关闭 future 被取消或完成时释放并发门禁，超时后同一资源可重新等待。
struct ClosingGuard(Arc<AtomicBool>);

impl Drop for ClosingGuard {
    /// 资源 owner 仍由视图持有，释放门禁不代表底层资源已经关闭。
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl RdpSessionView {
    /// 等待打开结果的共享 future 同时供关闭流程持有，取消后不会遗失迟到会话的回收责任。
    pub(in crate::features::rdp) fn connect(&mut self, cx: &mut Context<Self>) {
        self.connect_with_password(None, cx);
    }

    /// 覆盖密码只传给本次打开请求，并由 Zeroizing 在请求结束时清除。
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
        let request = RdpSessionOpenRequest {
            host_id: self.saved.host_id.clone(),
            override_password: password,
            initial_width: 1280,
            initial_height: 720,
            scale_percent: 100,
        };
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
        self.last_clipboard = None;
        self.phase = RdpViewPhase::Session(RdpSessionPhase::ConnectingTcp);
        self.detail = None;
        cx.emit(RdpContextChanged);
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |cancel| async move {
                    service.open(request, cancel).await
                })
                .await;
            pending.finish(result.clone());
            let _ = this.update(cx, |view, cx| {
                if view.opening_generation != generation || view.is_closing() {
                    return;
                }
                view.pending_open = None;
                match result {
                    Ok(session) => {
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
        self.opening_generation = self.opening_generation.wrapping_add(1);
        self.cancellation.cancel();
        self.retire_all();
        self.pending_tiles.clear();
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
