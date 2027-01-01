//! The plugin process undergoes a bounded transition to the corresponding window; the view identity is provided by the application layer and registered during the window’s lifecycle.
//!
//! @author kongweiguang

use std::{
    future::{Future, poll_fn},
    pin::Pin,
    sync::{Arc, Mutex},
    task::Poll,
};

use gpui_kit::{
    ClipboardEntry, ClipboardItem, Context, Task, Window,
    component::{WindowExt as _, notification::Notification},
};
use kerminal_application::{
    AppError, AppResult,
    plugin_host_api::PluginUiPort,
    plugin_ports::{PluginHostError, PluginViewIdentity},
};
use kerminal_domain::plugins::PluginId;
use kerminal_plugin_protocol::error_code;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::RootView;
use crate::plugins::host_api::{
    PluginUiQueueError, PluginUiReceiver, PluginUiRequest, PluginUiResponse, PluginUiRouteGuard,
    PluginUiRoutes, PluginUiSender, plugin_ui_queue,
};

const UI_QUEUE_CAPACITY: usize = 128;

type UiResult = Result<Value, PluginHostError>;
type UiSender = PluginUiSender<UiCommand, UiResult>;
type UiReceiver = PluginUiReceiver<UiCommand, UiResult>;
type UiRequest = PluginUiRequest<UiCommand, UiResult>;
type UiGuard = PluginUiRouteGuard<PluginViewIdentity, UiCommand, UiResult>;

struct UiCommand {
    plugin: PluginId,
    method: String,
    params: Value,
    cancellation: CancellationToken,
}

/// A bridging instance is associated with a specific main window. View requests must be registered with complete information beforehand.
pub struct PluginUiBridge {
    main_sender: UiSender,
    main_receiver: Mutex<Option<UiReceiver>>,
    routes: PluginUiRoutes<PluginViewIdentity, UiCommand, UiResult>,
}

/// The instance owns this handle. Closing or releasing it will cancel any requests that have not yet been submitted for the instance.
pub struct PluginUiRegistration {
    guard: UiGuard,
}

impl PluginUiBridge {
    /// The bridge only creates bounded memory queues. Window-related tasks are managed by the Root lifecycle mechanism.
    pub fn new() -> AppResult<Arc<Self>> {
        let (main_sender, main_receiver) = plugin_ui_queue(UI_QUEUE_CAPACITY)
            .map_err(|_| AppError::conflict("插件界面队列初始化失败"))?;
        Ok(Arc::new(Self {
            main_sender,
            main_receiver: Mutex::new(Some(main_receiver)),
            routes: PluginUiRoutes::new(),
        }))
    }

    /// The identity can only be registered for the main window to which this bridge belongs. Duplicate identities cannot overwrite existing instances.
    pub fn register_instance(
        &self,
        identity: PluginViewIdentity,
    ) -> AppResult<PluginUiRegistration> {
        let guard = self
            .routes
            .register(identity, self.main_sender.clone())
            .map_err(|_| AppError::conflict("插件界面实例登记失败"))?;
        Ok(PluginUiRegistration { guard })
    }

    /// Only one root consumer is allowed to process this window queue, to prevent two windows from competing for the same plugin requests.
    fn take_receiver(&self) -> AppResult<UiReceiver> {
        self.main_receiver
            .lock()
            .map_err(|_| AppError::conflict("插件界面队列状态不可用"))?
            .take()
            .ok_or_else(|| AppError::conflict("插件界面队列已经安装"))
    }
}

impl PluginUiRegistration {
    /// Explicitly disabling and releasing resources has the same effect, but it allows you to revoke permissions before the view resources are reclaimed asynchronously.
    pub fn close(&mut self) {
        self.guard.close();
    }
}

impl PluginUiPort for PluginUiBridge {
    /// Permissions are verified at the application layer; here, we continue to check the instance ownership, original window routing, and cancel lifecycle.
    fn invoke<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        plugin: &'life1 PluginId,
        instance: Option<&'life2 PluginViewIdentity>,
        method: &'life3 str,
        params: Value,
        cancellation: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = UiResult> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                return Err(host_error(error_code::CANCELLED));
            }
            if !params.is_object() || instance.is_some_and(|identity| identity.plugin != *plugin) {
                return Err(host_error(error_code::INVALID_PARAMS));
            }
            if instance.is_none()
                && matches!(
                    method,
                    "ui.confirm" | "ui.prompt" | "ui.pickFile" | "terminal.paste"
                )
            {
                return Err(host_error(error_code::INVALID_PARAMS));
            }
            let command = UiCommand {
                plugin: plugin.clone(),
                method: method.to_owned(),
                params,
                cancellation: cancellation.clone(),
            };
            let response = match instance {
                Some(identity) => self.routes.try_send(identity, command),
                None => self.main_sender.try_send(command),
            }
            .map_err(queue_error)?;
            await_response(response, cancellation).await
        })
    }
}

/// The results that have been submitted will take precedence over those that have been canceled. Once the cancel operation is performed, no further submissions can be made through the gate window.
async fn await_response(
    mut response: PluginUiResponse<UiResult>,
    cancellation: CancellationToken,
) -> UiResult {
    let mut cancelled = Box::pin(cancellation.cancelled());
    poll_fn(|cx| {
        if let Poll::Ready(result) = Pin::new(&mut response).poll(cx) {
            return Poll::Ready(result.map_err(queue_error).and_then(|value| value));
        }
        if cancelled.as_mut().poll(cx).is_ready() {
            return Poll::Ready(match response.cancel_if_pending() {
                Ok(Some(result)) => result,
                Ok(None) => Err(host_error(error_code::CANCELLED)),
                Err(error) => Err(queue_error(error)),
            });
        }
        Poll::Pending
    })
    .await
}

/// Internal synchronization errors are not disclosed in detail. Overloads and instance failures are handled according to established protocols.
fn queue_error(error: PluginUiQueueError) -> PluginHostError {
    let code = match error {
        PluginUiQueueError::Full => error_code::OVERLOADED,
        PluginUiQueueError::Closed | PluginUiQueueError::MissingRoute => error_code::STALE,
        PluginUiQueueError::Poisoned
        | PluginUiQueueError::InvalidCapacity
        | PluginUiQueueError::DuplicateRoute => error_code::INTERNAL_ERROR,
    };
    host_error(code)
}

/// Only stable copywriting will be returned to avoid introducing internal errors of the host, user data, or paths into the plugin protocol.
fn host_error(code: i32) -> PluginHostError {
    let message = match code {
        error_code::INVALID_PARAMS => "invalid params",
        error_code::METHOD_NOT_FOUND => "method not found",
        error_code::CANCELLED => "cancelled",
        error_code::OVERLOADED => "overloaded",
        error_code::STALE => "stale",
        _ => "internal error",
    };
    PluginHostError {
        code,
        message: message.to_owned(),
    }
}

/// Only actual text entries are returned; empty texts are different from those without any text at all. File paths cannot be used to replace text from the clipboard.
fn clipboard_text(item: Option<ClipboardItem>) -> Option<String> {
    let item = item?;
    let mut text = None::<String>;
    for entry in item.into_entries() {
        if let ClipboardEntry::String(value) = entry {
            text.get_or_insert_with(String::new).push_str(&value.text);
        }
    }
    text
}

impl RootView {
    /// The receiving side is bound to this root node and the corresponding window. The caller must save the returned task; upon release, the receiving side will automatically close down.
    pub fn install_plugin_ui(
        &mut self,
        bridge: &PluginUiBridge,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AppResult<Task<()>> {
        let mut receiver = bridge.take_receiver()?;
        Ok(cx.spawn_in(window, async move |this, cx| {
            loop {
                let request = match receiver.next().await {
                    Ok(Some(request)) => request,
                    Ok(None) => break,
                    Err(_) => {
                        tracing::error!("插件界面队列读取失败");
                        break;
                    }
                };
                if this
                    .update_in(cx, |root, window, cx| {
                        root.dispatch_plugin_ui(request, window, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        }))
    }

    /// The synchronization capability is only submitted within the popover of the original window; the interaction capability requires separate coordination between the popover and the cancel lifecycle.
    fn dispatch_plugin_ui(
        &mut self,
        mut request: UiRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(command) = request.take_message() else {
            return;
        };
        let shutdown = self.host_shutdown_requested;
        request.complete_with(|| {
            if command.cancellation.is_cancelled() {
                return Err(host_error(error_code::CANCELLED));
            }
            if shutdown {
                return Err(host_error(error_code::STALE));
            }
            match command.method.as_str() {
                "ui.notify" => {
                    let level = command
                        .params
                        .get("level")
                        .and_then(Value::as_str)
                        .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
                    let message = command
                        .params
                        .get("message")
                        .and_then(Value::as_str)
                        .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
                    let message = format!("[{}] {message}", command.plugin.as_str());
                    let notification = match level {
                        "info" => Notification::info(message),
                        "success" => Notification::success(message),
                        "warning" | "warn" => Notification::warning(message),
                        "error" => Notification::error(message),
                        _ => return Err(host_error(error_code::INVALID_PARAMS)),
                    };
                    window.push_notification(notification, cx);
                    Ok(json!({}))
                }
                "clipboard.read" => {
                    if !command
                        .params
                        .as_object()
                        .is_some_and(|params| params.is_empty())
                    {
                        return Err(host_error(error_code::INVALID_PARAMS));
                    }
                    Ok(json!({"text": clipboard_text(cx.read_from_clipboard())}))
                }
                "clipboard.write" => {
                    let text = command
                        .params
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
                    cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
                    Ok(json!({}))
                }
                "shell.openExternal" => {
                    let raw_url = command
                        .params
                        .get("url")
                        .and_then(Value::as_str)
                        .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
                    let url = kerminal_application::plugin_host_api::validate_external_browser_url(
                        raw_url, None,
                    )
                    .map_err(|_| host_error(error_code::INVALID_PARAMS))?;
                    cx.open_url(url.as_str());
                    Ok(json!({}))
                }
                _ => Err(host_error(error_code::METHOD_NOT_FOUND)),
            }
        });
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_plugin_host_api.rs"]
mod tests;
