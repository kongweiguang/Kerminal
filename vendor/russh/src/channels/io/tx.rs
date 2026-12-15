use std::convert::TryFrom;
use std::future::Future;
use std::io;
use std::num::NonZeroUsize;
use std::ops::DerefMut;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use futures::FutureExt;
use tokio::io::AsyncWrite;
use tokio::sync::mpsc::error::SendError;
use tokio::sync::mpsc::{self, OwnedPermit};
use tokio::sync::{Mutex, Notify, OwnedMutexGuard};

use bytes::Bytes;

use super::ChannelMsg;
use crate::ChannelId;

type BoxedThreadsafeFuture<T> = Pin<Box<dyn Sync + Send + std::future::Future<Output = T>>>;
type OwnedPermitFuture<S> = BoxedThreadsafeFuture<Result<OwnedPermit<S>, SendError<()>>>;

struct WatchNotification(Pin<Box<dyn Sync + Send + Future<Output = ()>>>);

/// A single future that becomes ready once the window size
/// changes to a positive value
impl WatchNotification {
    fn new(n: Arc<Notify>) -> Self {
        Self(Box::pin(async move { n.notified().await }))
    }
}

impl Future for WatchNotification {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = self.deref_mut().0.as_mut();
        ready!(inner.poll(cx));
        Poll::Ready(())
    }
}

pub struct ChannelTx<S> {
    sender: mpsc::Sender<S>,
    send_fut: Option<OwnedPermitFuture<S>>,
    id: ChannelId,
    window_size_fut: Option<BoxedThreadsafeFuture<OwnedMutexGuard<u32>>>,
    window_size: Arc<Mutex<u32>>,
    notify: Arc<Notify>,
    window_size_notication: WatchNotification,
    max_packet_size: u32,
    ext: Option<u32>,
}

impl<S> ChannelTx<S>
where
    S: From<(ChannelId, ChannelMsg)> + 'static + Send,
{
    pub fn new(
        sender: mpsc::Sender<S>,
        id: ChannelId,
        window_size: Arc<Mutex<u32>>,
        window_size_notification: Arc<Notify>,
        max_packet_size: u32,
        ext: Option<u32>,
    ) -> Self {
        Self {
            sender,
            send_fut: None,
            id,
            notify: Arc::clone(&window_size_notification),
            window_size_notication: WatchNotification::new(window_size_notification),
            window_size,
            window_size_fut: None,
            max_packet_size,
            ext,
        }
    }

    /// 先检查可用窗口，实际取得发送许可后才扣减，避免取消写入丢失窗口额度。
    fn poll_writable(
        &mut self,
        cx: &mut Context<'_>,
        buf_len: usize,
        consume: bool,
    ) -> Poll<NonZeroUsize> {
        let window_size = self.window_size.clone();
        let window_size_fut = self
            .window_size_fut
            .get_or_insert_with(|| Box::pin(window_size.lock_owned()));
        let mut window_size = ready!(window_size_fut.poll_unpin(cx));
        self.window_size_fut.take();

        let writable = (self.max_packet_size.min(*window_size) as usize).min(buf_len);

        match NonZeroUsize::try_from(writable) {
            Ok(w) => {
                if consume {
                    *window_size -= writable as u32;
                }
                if consume && *window_size > 0 {
                    self.notify.notify_one();
                }
                Poll::Ready(w)
            }
            Err(_) => {
                drop(window_size);
                ready!(self.window_size_notication.poll_unpin(cx));
                self.window_size_notication = WatchNotification::new(Arc::clone(&self.notify));
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    /// 只缓存许可等待，不保留调用方缓冲区，保证取消后下一次 poll 使用当前输入。
    fn poll_permit(&mut self, cx: &mut Context<'_>) -> Poll<Result<OwnedPermit<S>, io::Error>> {
        let future = self
            .send_fut
            .get_or_insert_with(|| Box::pin(self.sender.clone().reserve_owned()));
        let result = ready!(future.as_mut().poll_unpin(cx));
        self.send_fut = None;
        Poll::Ready(
            result.map_err(|SendError(())| {
                io::Error::new(io::ErrorKind::BrokenPipe, "channel closed")
            }),
        )
    }
}

impl<S> AsyncWrite for ChannelTx<S>
where
    S: From<(ChannelId, ChannelMsg)> + 'static + Send,
{
    /// 仅在窗口和队列许可同时可用时消费当前缓冲区，Pending 不发送旧数据。
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        if buf.is_empty() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "cannot send empty buffer",
            )));
        }
        if self.poll_writable(cx, buf.len(), false).is_pending() {
            self.send_fut = None;
            return Poll::Pending;
        }
        let permit = ready!(self.poll_permit(cx))?;
        let writable = ready!(self.poll_writable(cx, buf.len(), true)).get();
        #[allow(clippy::indexing_slicing)]
        let data = Bytes::copy_from_slice(&buf[..writable]);
        let msg = match self.ext {
            None => ChannelMsg::Data { data },
            Some(ext) => ChannelMsg::ExtendedData { data, ext },
        };
        permit.send((self.id, msg).into());
        Poll::Ready(Ok(writable))
    }

    /// flush 结束尚未提交的写入等待，避免已取消的写入占住许可、窗口锁或通知。
    fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        self.send_fut = None;
        self.window_size_fut = None;
        self.window_size_notication = WatchNotification::new(Arc::clone(&self.notify));
        Poll::Ready(Ok(()))
    }

    /// EOF 复用许可等待，不沿用可能已取消的写入内容。
    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        self.window_size_fut = None;
        self.window_size_notication = WatchNotification::new(Arc::clone(&self.notify));
        let permit = ready!(self.poll_permit(cx))?;
        permit.send((self.id, ChannelMsg::Eof).into());
        Poll::Ready(Ok(()))
    }
}

impl<S> Drop for ChannelTx<S> {
    fn drop(&mut self) {
        // Allow other writers to make progress
        self.notify.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::task::noop_waker;

    /// 被取消的 Pending 写入不能消耗窗口或在后续写入中重放旧内容。
    #[tokio::test]
    async fn cancelled_pending_write_never_replays_old_buffer() {
        let (sender, mut receiver) = mpsc::channel(1);
        sender.send((ChannelId(1), ChannelMsg::Eof)).await.unwrap();
        let window = Arc::new(Mutex::new(32));
        let mut writer = ChannelTx::new(
            sender,
            ChannelId(1),
            window.clone(),
            Arc::new(Notify::new()),
            32,
            Some(2),
        );
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        assert!(
            Pin::new(&mut writer)
                .poll_write(&mut context, b"old")
                .is_pending()
        );
        assert_eq!(*window.lock().await, 32);
        receiver.recv().await.unwrap();
        assert!(matches!(
            Pin::new(&mut writer).poll_write(&mut context, b"new"),
            Poll::Ready(Ok(3))
        ));
        match receiver.recv().await.unwrap() {
            (_, ChannelMsg::ExtendedData { data, ext }) => {
                assert_eq!(data.as_ref(), b"new");
                assert_eq!(ext, 2);
            }
            other => panic!("unexpected message: {other:?}"),
        }
        assert_eq!(*window.lock().await, 29);
    }

    /// 零窗口时不能占用唯一队列许可，避免阻塞负责恢复窗口的控制消息。
    #[tokio::test]
    async fn zero_window_does_not_reserve_queue_capacity() {
        let (sender, mut receiver) = mpsc::channel(1);
        let window = Arc::new(Mutex::new(0));
        let notify = Arc::new(Notify::new());
        let mut writer = ChannelTx::new(
            sender.clone(),
            ChannelId(1),
            window.clone(),
            notify.clone(),
            32,
            None,
        );
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        assert!(
            Pin::new(&mut writer)
                .poll_write(&mut context, b"new")
                .is_pending()
        );
        assert!(matches!(
            Pin::new(&mut writer).poll_flush(&mut context),
            Poll::Ready(Ok(()))
        ));
        sender.try_send((ChannelId(1), ChannelMsg::Eof)).unwrap();
        receiver.recv().await.unwrap();
        *window.lock().await = 32;
        notify.notify_one();
        assert!(matches!(
            Pin::new(&mut writer).poll_write(&mut context, b"new"),
            Poll::Ready(Ok(3))
        ));
        assert!(
            matches!(receiver.recv().await.unwrap(), (_, ChannelMsg::Data { data }) if data.as_ref() == b"new")
        );
    }

    /// 等待期间窗口耗尽后，取消的写入不能持有控制消息所需的队列许可。
    #[tokio::test]
    async fn cancelled_waiter_does_not_hold_capacity_after_window_closes() {
        let (sender, mut receiver) = mpsc::channel(1);
        sender.send((ChannelId(1), ChannelMsg::Eof)).await.unwrap();
        let window = Arc::new(Mutex::new(32));
        let mut writer = ChannelTx::new(
            sender.clone(),
            ChannelId(1),
            window.clone(),
            Arc::new(Notify::new()),
            32,
            None,
        );
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        assert!(
            Pin::new(&mut writer)
                .poll_write(&mut context, b"old")
                .is_pending()
        );
        assert!(matches!(
            Pin::new(&mut writer).poll_flush(&mut context),
            Poll::Ready(Ok(()))
        ));
        *window.lock().await = 0;
        receiver.recv().await.unwrap();
        assert!(sender.try_send((ChannelId(1), ChannelMsg::Eof)).is_ok());
    }

    /// 取消竞争中的窗口锁等待后，锁释放不得被未再轮询的写入占住。
    #[tokio::test]
    async fn flush_cancels_pending_window_mutex_wait() {
        let (sender, _receiver) = mpsc::channel::<(ChannelId, ChannelMsg)>(1);
        let window = Arc::new(Mutex::new(32));
        let guard = window.lock().await;
        let mut writer = ChannelTx::new(
            sender,
            ChannelId(1),
            window.clone(),
            Arc::new(Notify::new()),
            32,
            None,
        );
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        assert!(
            Pin::new(&mut writer)
                .poll_write(&mut context, b"old")
                .is_pending()
        );
        assert!(matches!(
            Pin::new(&mut writer).poll_flush(&mut context),
            Poll::Ready(Ok(()))
        ));
        drop(guard);
        assert!(window.try_lock().is_ok());
    }

    /// 关闭流不依赖窗口，须释放先前数据写入残留的窗口锁等待。
    #[tokio::test]
    async fn shutdown_cancels_pending_window_mutex_wait() {
        let (sender, mut receiver) = mpsc::channel::<(ChannelId, ChannelMsg)>(1);
        let window = Arc::new(Mutex::new(32));
        let guard = window.lock().await;
        let mut writer = ChannelTx::new(
            sender,
            ChannelId(1),
            window.clone(),
            Arc::new(Notify::new()),
            32,
            None,
        );
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        assert!(
            Pin::new(&mut writer)
                .poll_write(&mut context, b"old")
                .is_pending()
        );
        assert!(matches!(
            Pin::new(&mut writer).poll_shutdown(&mut context),
            Poll::Ready(Ok(()))
        ));
        drop(guard);
        assert!(window.try_lock().is_ok());
        assert!(matches!(
            receiver.recv().await.unwrap(),
            (_, ChannelMsg::Eof)
        ));
    }

    /// 取消等待中的数据写入后关闭流，只发送 EOF 且不消费窗口。
    #[tokio::test]
    async fn shutdown_after_pending_write_sends_only_eof() {
        let (sender, mut receiver) = mpsc::channel(1);
        sender.send((ChannelId(1), ChannelMsg::Eof)).await.unwrap();
        let window = Arc::new(Mutex::new(32));
        let mut writer = ChannelTx::new(
            sender,
            ChannelId(1),
            window.clone(),
            Arc::new(Notify::new()),
            32,
            None,
        );
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        assert!(
            Pin::new(&mut writer)
                .poll_write(&mut context, b"old")
                .is_pending()
        );
        receiver.recv().await.unwrap();
        assert!(matches!(
            Pin::new(&mut writer).poll_shutdown(&mut context),
            Poll::Ready(Ok(()))
        ));
        assert!(matches!(
            receiver.recv().await.unwrap(),
            (_, ChannelMsg::Eof)
        ));
        assert_eq!(*window.lock().await, 32);
    }
}
