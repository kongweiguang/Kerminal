//! Async Sidecar runtime; stdout is used only for the bounded NDJSON protocol.
//! @author kongweiguang

use std::{
    collections::HashMap,
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

pub use kerminal_plugin_protocol::ProgressParams;
use kerminal_plugin_protocol::{
    InitializeParams, MAX_PENDING_REQUESTS, MAX_RPC_BYTES, PROTOCOL_VERSION, RpcMessage, RpcPeer,
    error_code,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{Mutex, mpsc, oneshot},
};
use tokio_util::sync::CancellationToken;

/// Errors contain only safe messages provided by the plugin, avoiding internal exceptions
/// accidentally entering the protocol.
#[derive(Clone, Debug)]
pub struct Error {
    pub code: i32,
    pub message: String,
}
impl Error {
    /// Explicitly construct a protocol error; the caller chooses a stable error code.
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}
pub type Result<T> = std::result::Result<T, Error>;
type HandlerFuture = Pin<Box<dyn Future<Output = Result<Value>> + Send + 'static>>;
type Handler = Arc<dyn Fn(Context, Value, CancellationToken) -> HandlerFuture + Send + Sync>;

/// Cloned handles share the connection and backpressure; request cancellation affects only itself.
#[derive(Clone)]
pub struct Context {
    shared: Arc<Shared>,
}
struct Shared {
    output: mpsc::Sender<Output>,
    pending: Mutex<HashMap<String, oneshot::Sender<Result<Value>>>>,
    next: AtomicU64,
}
enum Output {
    Frame(Value),
    Final(Value),
}

/// Terminate the callback synchronously when the parent request exits, avoiding background tasks
/// still accessing plugin resources after close.
struct AbortOnDrop(tokio::task::AbortHandle);
impl Drop for AbortOnDrop {
    /// Abort the still-running user callback when the wrapper task is cancelled.
    fn drop(&mut self) {
        self.0.abort();
    }
}
impl Context {
    /// Bidirectional requests share 64 slots; on cancellation release the slot and notify the host
    /// to terminate the work.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let id = format!("p:{}", self.shared.next.fetch_add(1, Ordering::Relaxed));
        let (send, receive) = oneshot::channel();
        {
            let mut pending = self.shared.pending.lock().await;
            if pending.len() >= MAX_PENDING_REQUESTS {
                return Err(Error::new(error_code::OVERLOADED, "overloaded"));
            }
            pending.insert(id.clone(), send);
        }
        let frame = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let result = tokio::select! {
            _ = cancel.cancelled() => Err(Error::new(error_code::CANCELLED, "cancelled")),
            sent = self.shared.output.send(Output::Frame(frame)) => match sent {
                Err(_) => Err(Error::new(error_code::INTERNAL_ERROR, "connection closed")),
                Ok(()) => tokio::select! {
                    _ = cancel.cancelled() => Err(Error::new(error_code::CANCELLED, "cancelled")),
                    result = receive => result.unwrap_or_else(|_| Err(Error::new(error_code::INTERNAL_ERROR, "connection closed"))),
                },
            },
        };
        self.shared.pending.lock().await.remove(&id);
        if cancel.is_cancelled() {
            let _ = self.notify("$/cancel", json!({"id":id})).await;
        }
        result
    }

    /// The bounded send queue limits high-frequency notifications, avoiding unbounded memory growth
    /// in the plugin.
    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.shared
            .output
            .send(Output::Frame(
                json!({"jsonrpc":"2.0","method":method,"params":params}),
            ))
            .await
            .map_err(|_| Error::new(error_code::INTERNAL_ERROR, "connection closed"))
    }

    /// Use the single protocol DTO directly, avoiding convenience methods wrapping message/percent
    /// into a value field the host cannot interpret.
    pub async fn progress(&self, progress: ProgressParams) -> Result<()> {
        let params = serde_json::to_value(progress)
            .map_err(|_| Error::new(error_code::INVALID_PARAMS, "invalid progress"))?;
        self.notify("$/progress", params).await
    }

    /// Standard errors are collected by the supervisor and never pollute stdout protocol frames.
    pub fn log(&self, message: &str) {
        eprintln!("{message}");
    }
}

/// Routes are frozen before running; the SDK takes over handshake, heartbeat, cancellation, and exit.
pub struct Router {
    id: String,
    version: String,
    handlers: HashMap<String, Handler>,
}
impl Router {
    /// Identity is provided by the plugin itself, preventing a wrong program from blindly echoing
    /// the identity the host expects.
    pub fn new(id: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            version: version.into(),
            handlers: HashMap::new(),
        }
    }

    /// Duplicate and protocol-reserved methods are always rejected, avoiding registration order
    /// changing built-in behavior.
    pub fn method<F, Fut>(&mut self, method: impl Into<String>, handler: F) -> Result<()>
    where
        F: Fn(Context, Value, CancellationToken) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value>> + Send + 'static,
    {
        let method = method.into();
        if method.is_empty()
            || method.starts_with("$/")
            || matches!(method.as_str(), "initialize" | "initialized" | "shutdown")
            || self.handlers.contains_key(&method)
        {
            return Err(Error::new(
                error_code::INVALID_REQUEST,
                "invalid or duplicate method",
            ));
        }
        self.handlers.insert(
            method,
            Arc::new(move |cx, params, cancel| Box::pin(handler(cx, params, cancel))),
        );
        Ok(())
    }

    /// The formal entry reuses the injectable-stream run loop, making it easy to test the same
    /// protocol implementation.
    pub async fn run(self) -> io::Result<()> {
        self.run_with_io(tokio::io::stdin(), tokio::io::stdout())
            .await
    }

    /// A single reader preserves request identity, while business tasks run concurrently so
    /// heartbeat and cancellation arrive promptly.
    pub async fn run_with_io<R, W>(self, input: R, output: W) -> io::Result<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (sender, mut receiver) = mpsc::channel::<Output>(MAX_PENDING_REQUESTS);
        let mut writer = tokio::spawn(async move {
            let mut output = output;
            while let Some(frame) = receiver.recv().await {
                let (value, final_frame) = match frame {
                    Output::Frame(value) => (value, false),
                    Output::Final(value) => (value, true),
                };
                let mut bytes = serde_json::to_vec(&value).map_err(io::Error::other)?;
                if bytes.len() + 1 > MAX_RPC_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "RPC frame too large",
                    ));
                }
                bytes.push(b'\n');
                output.write_all(&bytes).await?;
                output.flush().await?;
                if final_frame {
                    break;
                }
            }
            Ok::<(), io::Error>(())
        });
        let cx = Context {
            shared: Arc::new(Shared {
                output: sender,
                pending: Mutex::new(HashMap::new()),
                next: AtomicU64::new(1),
            }),
        };
        let active: Arc<Mutex<HashMap<String, CancellationToken>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let mut reader = BufReader::new(input);
        let mut initialized = false;
        let mut graceful = false;
        let mut tasks = tokio::task::JoinSet::new();
        let result = loop {
            // Terminate reading immediately when the writer side fails, avoiding waiting forever for
            // input after the host closes output.
            let bytes = tokio::select! {
                written = &mut writer => break match written {
                    Ok(Err(error)) => Err(error),
                    Ok(Ok(())) => Err(io::Error::other("writer closed")),
                    Err(error) => Err(io::Error::other(error)),
                },
                frame = read_frame(&mut reader) => match frame {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => break Ok(()),
                    Err(error) => break Err(error),
                },
            };
            let message: RpcMessage = match serde_json::from_slice(&bytes) {
                Ok(message) => message,
                Err(error) => break Err(io::Error::new(io::ErrorKind::InvalidData, error)),
            };
            match message {
                RpcMessage::Response(response) => {
                    if response.validate().is_err() {
                        break Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid response",
                        ));
                    }
                    if let Some(id) = response.id
                        && let Some(waiter) = cx.shared.pending.lock().await.remove(&id)
                    {
                        let result = match response.error {
                            Some(error) => Err(Error::new(error.code, error.message)),
                            None => Ok(response.result.unwrap_or(Value::Null)),
                        };
                        let _ = waiter.send(result);
                    }
                }
                RpcMessage::Notification(notification) => {
                    if notification.validate().is_err() {
                        break Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid notification",
                        ));
                    }
                    if notification.method == "$/cancel" {
                        if let Some(id) = notification
                            .params
                            .as_ref()
                            .and_then(|value| value.get("id"))
                            .and_then(Value::as_str)
                            && let Some(token) = active.lock().await.get(id)
                        {
                            token.cancel();
                        }
                    } else if initialized && notification.method != "initialized" {
                        while tasks.try_join_next().is_some() {}
                        if tasks.len() >= MAX_PENDING_REQUESTS {
                            continue;
                        }
                        if let Some(handler) = self.handlers.get(&notification.method) {
                            let handler = handler.clone();
                            let cx = cx.clone();
                            let params = notification.params.unwrap_or_else(|| json!({}));
                            tasks.spawn(async move {
                                let _ = handler(cx, params, CancellationToken::new()).await;
                            });
                        }
                    }
                }
                RpcMessage::Request(request) => {
                    if request.validate(RpcPeer::Host).is_err() {
                        break Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid request",
                        ));
                    }
                    let id = request.id;
                    let params = request.params.unwrap_or_else(|| json!({}));
                    if request.method == "initialize" && !initialized {
                        let valid = serde_json::from_value::<InitializeParams>(params)
                            .ok()
                            .is_some_and(|params| {
                                params.protocol == PROTOCOL_VERSION
                                    && params.plugin.id == self.id
                                    && params.plugin.version == self.version
                            });
                        if !valid {
                            break Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "plugin identity mismatch",
                            ));
                        }
                        initialized = true;
                        if cx.shared.output.send(Output::Frame(json!({"jsonrpc":"2.0","id":id,"result":{"protocol":PROTOCOL_VERSION,"plugin":{"id":self.id,"version":self.version}}}))).await.is_err() { break Err(io::Error::other("writer closed")); }
                    } else if initialized && request.method == "$/ping" {
                        if cx
                            .shared
                            .output
                            .send(Output::Frame(json!({"jsonrpc":"2.0","id":id,"result":{}})))
                            .await
                            .is_err()
                        {
                            break Err(io::Error::other("writer closed"));
                        }
                    } else if initialized && request.method == "shutdown" {
                        for token in active.lock().await.values() {
                            token.cancel();
                        }
                        tasks.abort_all();
                        while tasks.join_next().await.is_some() {}
                        if cx
                            .shared
                            .output
                            .send(Output::Final(json!({"jsonrpc":"2.0","id":id,"result":{}})))
                            .await
                            .is_err()
                        {
                            break Err(io::Error::other("writer closed"));
                        }
                        graceful = true;
                        break Ok(());
                    } else if !initialized {
                        break Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "handshake required",
                        ));
                    } else {
                        let mut requests = active.lock().await;
                        if requests.contains_key(&id) {
                            break Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "duplicate request",
                            ));
                        }
                        if requests.len() >= MAX_PENDING_REQUESTS {
                            drop(requests);
                            if cx.shared.output.send(Output::Frame(json!({"jsonrpc":"2.0","id":id,"error":{"code":error_code::OVERLOADED,"message":"overloaded"}}))).await.is_err() { break Err(io::Error::other("writer closed")); }
                            continue;
                        }
                        let token = CancellationToken::new();
                        requests.insert(id.clone(), token.clone());
                        drop(requests);
                        let handler = self.handlers.get(&request.method).cloned();
                        let cx = cx.clone();
                        let active = active.clone();
                        tasks.spawn(async move {
                            // Supervise the plugin callback separately; a panic must also release the
                            // request slot and return a controlled error.
                            let result = match handler {
                                Some(handler) => {
                                    let child_cx = cx.clone();
                                    let child = tokio::spawn(async move {
                                        handler(child_cx, params, token).await
                                    });
                                    let abort = child.abort_handle();
                                    let guard = AbortOnDrop(abort);
                                    let result = child.await;
                                    drop(guard);
                                    match result {
                                        Ok(result) => result,
                                        Err(_) => Err(Error::new(error_code::INTERNAL_ERROR, "handler failed")),
                                    }
                                },
                                None => Err(Error::new(error_code::METHOD_NOT_FOUND, "method not found")),
                            };
                            let response = match result { Ok(value) => json!({"jsonrpc":"2.0","id":id,"result":value}), Err(error) => json!({"jsonrpc":"2.0","id":id,"error":{"code":error.code,"message":error.message}}) };
                            // Release the slot before the receipt becomes visible, avoiding a false
                            // overload if retried right after a cancellation receipt.
                            active.lock().await.remove(&id);
                            let _ = cx.shared.output.send(Output::Frame(response)).await;
                        });
                    }
                }
            }
            while tasks.try_join_next().is_some() {}
        };
        for token in active.lock().await.values() {
            token.cancel();
        }
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        drop(cx);
        if graceful {
            writer.await.map_err(io::Error::other)??;
        } else if !writer.is_finished() {
            writer.abort();
            let _ = writer.await;
        }
        result
    }
}

/// Check the limit before copying, so unterminated or overly long frames do not grow memory
/// unboundedly.
async fn read_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut frame = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if frame.is_empty() {
                Ok(None)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "incomplete RPC frame",
                ))
            };
        }
        let end = available.iter().position(|byte| *byte == b'\n');
        let count = end.unwrap_or(available.len());
        if frame.len() + count + 1 > MAX_RPC_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "RPC frame too large",
            ));
        }
        frame.extend_from_slice(&available[..count]);
        reader.consume(count + usize::from(end.is_some()));
        if end.is_some() {
            return Ok(Some(frame));
        }
    }
}

/// Register routes centrally and propagate duplicate-method errors, preserving normal Rust closure
/// signatures.
#[macro_export]
macro_rules! routes {
    ($router:expr, $( $name:expr => $handler:expr ),+ $(,)?) => {{
        (|| -> $crate::Result<()> { $( $router.method($name, $handler)?; )+ Ok(()) })()
    }};
}
