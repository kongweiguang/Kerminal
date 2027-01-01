//! Asynchronous RDP clipboard read/write, echo suppression, and transient feedback.
//!
//! @author kongweiguang

use std::{
    collections::{VecDeque, hash_map::DefaultHasher},
    future::Future,
    hash::{Hash, Hasher},
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context as TaskContext, Poll, Waker},
    time::Duration,
};

use gpui_kit::{ClipboardItem, Context, SharedString};
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{RdpClipboardContent, RdpInputCommand, RdpSessionPhase},
};

use super::{RdpSessionView, RdpViewPhase};

/// System clipboard operations serialize across awaits; waiters queue in first-poll order and can cancel at any time.
#[derive(Default)]
pub(super) struct ClipboardLock {
    state: Mutex<ClipboardLockState>,
}

#[derive(Default)]
struct ClipboardLockState {
    locked: bool,
    waiters: VecDeque<(Arc<()>, Waker)>,
}

pub(super) struct ClipboardLockFuture<'a> {
    lock: &'a ClipboardLock,
    waiter: Option<Arc<()>>,
}

pub(super) struct ClipboardLockGuard<'a> {
    lock: &'a ClipboardLock,
}

impl ClipboardLock {
    /// A synchronous lock held briefly guards the queue; waiting on the system clipboard never blocks executor threads.
    pub(super) fn lock(&self) -> ClipboardLockFuture<'_> {
        ClipboardLockFuture {
            lock: self,
            waiter: None,
        }
    }

    /// The queue contains no external data, so state can still be recovered after an unexpected panic and waiters can continue.
    fn state(&self) -> MutexGuard<'_, ClipboardLockState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}

impl<'a> Future for ClipboardLockFuture<'a> {
    type Output = ClipboardLockGuard<'a>;

    /// A queued task may only acquire the lock at the queue head; re-polling updates its executor wake handle.
    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut state = this.lock.state();
        let at_front = this.waiter.as_ref().is_some_and(|waiter| {
            state
                .waiters
                .front()
                .is_some_and(|(front, _)| Arc::ptr_eq(front, waiter))
        });
        if !state.locked && (at_front || state.waiters.is_empty()) {
            if at_front {
                state.waiters.pop_front();
                this.waiter = None;
            }
            state.locked = true;
            return Poll::Ready(ClipboardLockGuard { lock: this.lock });
        }
        if let Some(waiter) = &this.waiter {
            if let Some((_, waker)) = state
                .waiters
                .iter_mut()
                .find(|(candidate, _)| Arc::ptr_eq(candidate, waiter))
            {
                waker.clone_from(cx.waker());
            }
        } else {
            let waiter = Arc::new(());
            state
                .waiters
                .push_back((waiter.clone(), cx.waker().clone()));
            this.waiter = Some(waiter);
        }
        Poll::Pending
    }
}

impl Drop for ClipboardLockFuture<'_> {
    /// A cancelled queue head must not occupy the idle lock; after removal the next waiter is woken outside the synchronous lock.
    fn drop(&mut self) {
        let Some(waiter) = self.waiter.take() else {
            return;
        };
        let wake = {
            let mut state = self.lock.state();
            let index = state
                .waiters
                .iter()
                .position(|(candidate, _)| Arc::ptr_eq(candidate, &waiter));
            if let Some(index) = index {
                state.waiters.remove(index);
                if index == 0 && !state.locked {
                    state.waiters.front().map(|(_, waker)| waker.clone())
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(waker) = wake {
            waker.wake();
        }
    }
}

impl Drop for ClipboardLockGuard<'_> {
    /// Releasing and selecting the queue head happen in the same critical section; waking happens outside it to avoid reentrancy.
    fn drop(&mut self) {
        let wake = {
            let mut state = self.lock.state();
            state.locked = false;
            state.waiters.front().map(|(_, waker)| waker.clone())
        };
        if let Some(waker) = wake {
            waker.wake();
        }
    }
}

/// Only small digests are kept, so the view never holds potentially large images or file lists long-term.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RdpClipboardDigest(u64);

impl RdpClipboardDigest {
    /// Files are sorted by path to eliminate system enumeration order differences; hashing runs in the background without reading file metadata.
    fn of(content: &RdpClipboardContent) -> Self {
        let mut hasher = DefaultHasher::new();
        match content {
            RdpClipboardContent::Text(text) => {
                0_u8.hash(&mut hasher);
                text.hash(&mut hasher);
            }
            RdpClipboardContent::ImagePng(bytes) => {
                1_u8.hash(&mut hasher);
                Self::png_payload(bytes).hash(&mut hasher);
            }
            RdpClipboardContent::Files(paths) => {
                2_u8.hash(&mut hasher);
                let mut sorted = paths.iter().collect::<Vec<_>>();
                sorted.sort_unstable();
                sorted.hash(&mut hasher);
            }
        }
        Self(hasher.finish())
    }

    /// Windows global clipboard memory may exceed the original PNG length; the echo digest is computed only over bytes up to the IEND terminator.
    fn png_payload(bytes: &[u8]) -> &[u8] {
        if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return bytes;
        }
        let mut offset = 8_usize;
        while let Some(header) = bytes.get(offset..offset.saturating_add(8)) {
            let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
            let Some(end) = offset
                .checked_add(12)
                .and_then(|end| end.checked_add(length))
            else {
                break;
            };
            if end > bytes.len() {
                break;
            }
            if length == 0 && &header[4..8] == b"IEND" {
                return &bytes[..end];
            }
            offset = end;
        }
        bytes
    }
}

/// Remote events keep the original count, used for accurate feedback after file preparation succeeds.
pub(super) enum RemoteClipboard {
    Text(String),
    Image(Arc<[u8]>),
    Files { count: usize, paths: Vec<PathBuf> },
}

/// The view owns the current generation and the lock survives reconnects, so old writes never race new writes over the system clipboard.
pub(super) struct ClipboardState {
    generation: u64,
    epoch: u64,
    digest: Option<RdpClipboardDigest>,
    lock: Arc<ClipboardLock>,
    writing: bool,
    pending_remote: Option<(u64, RemoteClipboard)>,
    sync_after_write: bool,
    pending_keys: Option<Vec<RdpInputCommand>>,
    pub(super) notice: Option<SharedString>,
    notice_generation: u64,
}

impl Default for ClipboardState {
    /// Async reads and writes share the lock without leaking clipboard contents or task ownership to other views.
    fn default() -> Self {
        Self {
            generation: 0,
            epoch: 0,
            digest: None,
            lock: Arc::new(ClipboardLock::default()),
            writing: false,
            pending_remote: None,
            sync_after_write: false,
            pending_keys: None,
            notice: None,
            notice_generation: 0,
        }
    }
}

impl RdpSessionView {
    /// On blur, revoke pending reads and the keyboard queue so late results never re-press remote keys.
    pub(super) fn cancel_clipboard_read(&mut self) {
        self.clipboard.generation = self.clipboard.generation.wrapping_add(1);
        self.clipboard.pending_keys = None;
        self.clipboard.sync_after_write = false;
    }

    /// Drag-and-drop already changed the remote clipboard; stale reads are invalidated and queued pastes re-driven while remote writes are preserved.
    pub(in crate::features::rdp) fn invalidate_clipboard_digest(&mut self, cx: &mut Context<Self>) {
        self.clipboard.digest = None;
        self.clipboard.generation = self.clipboard.generation.wrapping_add(1);
        if self.clipboard.pending_keys.is_some() {
            self.sync_clipboard(cx);
        }
    }

    /// Reconnect and close clear visible feedback and digests; in-progress system writes are still awaited to completion by the executor.
    pub(super) fn reset_clipboard(&mut self) {
        self.cancel_clipboard_read();
        self.clipboard.epoch = self.clipboard.epoch.wrapping_add(1);
        self.clipboard.digest = None;
        self.clipboard.pending_remote = None;
        self.clipboard.notice = None;
        self.clipboard.notice_generation = self.clipboard.notice_generation.wrapping_add(1);
    }

    /// Only a read-only copy of the short hint is handed to the canvas; state and timing stay owned by the view.
    pub(in crate::features::rdp) fn clipboard_message(&self) -> Option<SharedString> {
        self.clipboard.notice.clone()
    }

    /// The status overlay is absolutely positioned and auto-dismisses by generation, without changing canvas or toolbar size.
    pub(in crate::features::rdp) fn clipboard_notice(
        &mut self,
        message: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.clipboard.notice_generation = self.clipboard.notice_generation.wrapping_add(1);
        let generation = self.clipboard.notice_generation;
        let opening = self.opening_generation;
        self.clipboard.notice = Some(message.into());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(4)).await;
            let _ = this.update(cx, |view, cx| {
                if view.opening_generation == opening
                    && view.clipboard.notice_generation == generation
                {
                    view.clipboard.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Paste waits for the asynchronous read first; all keyboard events queue meanwhile, preserving the original order of Ctrl and V.
    pub(in crate::features::rdp) fn sync_clipboard_for_paste(&mut self, cx: &mut Context<Self>) {
        if !self.is_connected() || self.session.is_none() {
            return;
        }
        if self.system_clipboard.is_some() {
            if self.clipboard.pending_keys.is_some() {
                return;
            }
            self.clipboard.pending_keys = Some(Vec::new());
        }
        self.sync_clipboard(cx);
    }

    /// Only keyboard input is delayed; on bounded-queue overflow the modifiers are released and the paste cancelled, avoiding stuck remote keys.
    pub(super) fn queue_paste_input(
        &mut self,
        command: &RdpInputCommand,
        cx: &mut Context<Self>,
    ) -> bool {
        if !matches!(
            command,
            RdpInputCommand::KeyScancode { .. }
                | RdpInputCommand::UnicodeChar { .. }
                | RdpInputCommand::SyncLockKeys { .. }
                | RdpInputCommand::ReleaseAllModifiers
        ) {
            return false;
        }
        let Some(pending) = &mut self.clipboard.pending_keys else {
            return false;
        };
        if pending.len() < 128 {
            pending.push(command.clone());
        } else {
            if let Err(error) = self.release_capture() {
                self.detail = Some(error.public_message().to_owned());
            }
            self.clipboard_notice(
                crate::locale::text(
                    "剪贴板同步超时，请重试粘贴",
                    "Clipboard sync delayed; try pasting again",
                ),
                cx,
            );
        }
        true
    }

    /// Reads go through the shared executor and lock, and the generation also isolates newer reads, disconnects, and new sessions.
    pub(in crate::features::rdp) fn sync_clipboard(&mut self, cx: &mut Context<Self>) {
        if !self.is_connected() || self.session.is_none() {
            return;
        }
        if self.clipboard.writing {
            self.clipboard.sync_after_write = true;
            return;
        }
        let Some(port) = self.system_clipboard.clone() else {
            let content = cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .map(RdpClipboardContent::Text);
            self.publish_clipboard(content, cx);
            return;
        };
        self.clipboard.generation = self.clipboard.generation.wrapping_add(1);
        let generation = self.clipboard.generation;
        let opening = self.opening_generation;
        let executor = self.executor.clone();
        let lock = self.clipboard.lock.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move {
                    let _guard = lock.lock().await;
                    Ok(port.read().await?.map(|content| {
                        let digest = RdpClipboardDigest::of(&content);
                        (content, digest)
                    }))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.opening_generation != opening
                    || view.clipboard.generation != generation
                    || !view.is_connected()
                {
                    return;
                }
                match result {
                    Ok(Some((content, digest))) => view.publish_digest(content, digest, cx),
                    Ok(None) => {
                        let content = cx
                            .read_from_clipboard()
                            .and_then(|item| item.text())
                            .map(RdpClipboardContent::Text);
                        view.publish_clipboard(content, cx);
                    }
                    Err(error) => view.clipboard_error(error, cx),
                }
            });
        })
        .detach();
    }

    /// Without platform ports only GPUI text is handled; test hosts are not required to access the system clipboard.
    fn publish_clipboard(&mut self, content: Option<RdpClipboardContent>, cx: &mut Context<Self>) {
        if let Some(content) = content {
            let digest = RdpClipboardDigest::of(&content);
            self.publish_digest(content, digest, cx);
        } else {
            self.finish_paste(cx);
        }
    }

    /// The digest is remembered only when the send succeeds, so the next operation can still retry.
    fn publish_digest(
        &mut self,
        content: RdpClipboardContent,
        digest: RdpClipboardDigest,
        cx: &mut Context<Self>,
    ) {
        if self.clipboard.digest != Some(digest) {
            let command = match content {
                RdpClipboardContent::Text(text) => RdpInputCommand::SetClipboardText(text),
                RdpClipboardContent::ImagePng(bytes) => {
                    RdpInputCommand::SetClipboardImagePng(bytes)
                }
                RdpClipboardContent::Files(paths) => RdpInputCommand::SetClipboardFiles(paths),
            };
            let result = self
                .session
                .as_ref()
                .ok_or_else(|| AppError::cancelled("RDP 会话已断开"))
                .and_then(|session| session.try_send_input(command));
            if let Err(error) = result {
                self.clipboard_error(error, cx);
                return;
            }
            self.clipboard.digest = Some(digest);
        }
        self.finish_paste(cx);
    }

    /// After synchronization completes, queued keyboard events are delivered in order, so the paste never precedes the clipboard update.
    fn finish_paste(&mut self, cx: &mut Context<Self>) {
        if let Some(commands) = self.clipboard.pending_keys.take() {
            for command in commands {
                self.send_input(command, cx);
            }
        }
    }

    /// When read or send fails, old content is never treated as the new paste result; modifiers must still be released.
    fn clipboard_error(&mut self, error: AppError, cx: &mut Context<Self>) {
        if self.clipboard.pending_keys.is_some()
            && let Err(release_error) = self.release_capture()
        {
            self.detail = Some(release_error.public_message().to_owned());
        }
        self.clipboard_notice(
            crate::locale::text(
                format!("剪贴板同步失败：{}", error.public_message()),
                format!("Clipboard sync failed: {}", error.public_message()),
            ),
            cx,
        );
    }

    /// Remote clipboard events can also arrive during handshake; handles in terminal or closing states must not write to the system.
    fn accepts_remote_clipboard(&self) -> bool {
        !self.is_closing()
            && self.session.is_some()
            && matches!(
                self.phase,
                RdpViewPhase::Session(
                    RdpSessionPhase::ConnectingTcp
                        | RdpSessionPhase::NegotiatingTls
                        | RdpSessionPhase::Authenticating
                        | RdpSessionPhase::WaitingFirstFrame
                        | RdpSessionPhase::Connected
                        | RdpSessionPhase::Reconnecting
                )
            )
    }

    /// Remote data invalidates in-flight reads; serialized publishing ensures later remote content ultimately wins.
    pub(super) fn receive_clipboard(&mut self, content: RemoteClipboard, cx: &mut Context<Self>) {
        if !self.accepts_remote_clipboard() {
            return;
        }
        self.clipboard.generation = self.clipboard.generation.wrapping_add(1);
        self.clipboard.sync_after_write |= self.clipboard.pending_keys.is_some();
        self.clipboard.pending_remote = Some((self.clipboard.generation, content));
        self.write_next_clipboard(cx);
    }

    /// GPUI text is published immediately; images and files are written to the system serially through the application executor.
    fn write_next_clipboard(&mut self, cx: &mut Context<Self>) {
        if self.clipboard.writing || !self.accepts_remote_clipboard() {
            return;
        }
        let Some((generation, content)) = self.clipboard.pending_remote.take() else {
            if std::mem::take(&mut self.clipboard.sync_after_write) {
                self.sync_clipboard(cx);
            }
            return;
        };
        if let RemoteClipboard::Text(text) = content {
            if self.clipboard.generation == generation {
                self.clipboard.digest = Some(RdpClipboardDigest::of(&RdpClipboardContent::Text(
                    text.clone(),
                )));
            }
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.write_next_clipboard(cx);
            return;
        }
        let Some(port) = self.system_clipboard.clone() else {
            self.clipboard_error(AppError::unsupported("RDP 系统剪贴板不可用"), cx);
            self.write_next_clipboard(cx);
            return;
        };
        let (data, count) = match content {
            RemoteClipboard::Image(bytes) => (RdpClipboardContent::ImagePng(bytes), None),
            RemoteClipboard::Files { count, paths } => {
                (RdpClipboardContent::Files(paths), Some(count))
            }
            RemoteClipboard::Text(_) => unreachable!(),
        };
        self.clipboard.writing = true;
        let opening = self.opening_generation;
        let epoch = self.clipboard.epoch;
        let cancellation = self.cancellation.clone();
        let executor = self.executor.clone();
        let lock = self.clipboard.lock.clone();
        cx.spawn(async move |this, cx| {
            let result: AppResult<RdpClipboardDigest> = executor
                .run_cancellable(cancellation, move |cancel| async move {
                    let _guard = lock.lock().await;
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("RDP 会话已关闭"));
                    }
                    let digest = RdpClipboardDigest::of(&data);
                    match data {
                        RdpClipboardContent::ImagePng(bytes) => port.write_image_png(bytes).await?,
                        RdpClipboardContent::Files(paths) => port.write_files(paths).await?,
                        RdpClipboardContent::Text(_) => unreachable!(),
                    }
                    Ok(digest)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.clipboard.writing = false;
                if view.opening_generation == opening
                    && view.clipboard.epoch == epoch
                    && view.accepts_remote_clipboard()
                {
                    match result {
                        Ok(digest) => {
                            if view.clipboard.generation == generation {
                                view.clipboard.digest = Some(digest);
                            }
                            let message = match count {
                                Some(count) => crate::locale::text(
                                    format!("已复制 {count} 个远端文件，可在本机粘贴"),
                                    format!("Copied {count} remote file(s) to clipboard"),
                                ),
                                None => crate::locale::text(
                                    "已同步远端图片到剪贴板",
                                    "Remote image copied to clipboard",
                                ),
                            };
                            view.clipboard_notice(message, cx);
                        }
                        Err(error) => view.clipboard_error(error, cx),
                    }
                }
                view.write_next_clipboard(cx);
            });
        })
        .detach();
    }
}
