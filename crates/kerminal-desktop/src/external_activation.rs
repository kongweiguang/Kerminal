//! Versioned external launch message boundary shared by single-instance and first-start flows.
//!
//! @author kongweiguang

use std::ffi::OsString;

use kerminal_application::{AppError, AppResult, platform::ExternalActivation};
use tokio::sync::mpsc::{self, error::TrySendError};

const MESSAGE_VERSION: u64 = 1;
const MAX_TRANSPORT_FRAME_BYTES: usize = 128 * 1024;
const ACTIVATION_QUEUE_CAPACITY: usize = 16;

/// Typed single-instance actions consumed by Root; remote target arguments are still parsed by the application whitelist.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ActivationRequest {
    FocusWindow,
    External(ExternalActivation),
}

/// Submit a request to the bounded Root queue; a successful send only means the local queue accepted it, not that routing or connection succeeded.
#[derive(Clone)]
pub struct ActivationQueueSender {
    sender: mpsc::Sender<ActivationRequest>,
}

/// Create a fixed-capacity queue; when full, callers wait for consumption or explicitly report the request as not queued.
pub fn activation_queue() -> (ActivationQueueSender, mpsc::Receiver<ActivationRequest>) {
    let (sender, receiver) = mpsc::channel(ACTIVATION_QUEUE_CAPACITY);
    (ActivationQueueSender { sender }, receiver)
}

impl ActivationQueueSender {
    /// Submit a local request from a path that does not wait for the UI event loop; return an explicit error when the queue is full.
    pub fn try_submit(&self, request: ActivationRequest) -> AppResult<()> {
        validate_request(&request)?;
        match self.sender.try_send(request) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(AppError::conflict("外部启动请求队列已满")),
            Err(TrySendError::Closed(_)) => Err(AppError::infrastructure("外部启动请求队列已关闭")),
        }
    }

    /// In the single-instance listener, wait in order for a bounded queue slot to avoid unbounded buffering from rapid second launches.
    pub async fn submit(&self, request: ActivationRequest) -> AppResult<()> {
        validate_request(&request)?;
        self.sender
            .send(request)
            .await
            .map_err(|_| AppError::infrastructure("外部启动请求队列已关闭"))
    }
}

/// Convert platform-native arguments losslessly into the UTF-8 contract; explicitly reject Windows/Unix arguments that cannot be represented.
pub fn activation_from_os(
    arguments: impl IntoIterator<Item = OsString>,
    working_directory: Option<OsString>,
) -> AppResult<Option<ExternalActivation>> {
    const MAX_ARGUMENTS: usize = 128;
    const MAX_ARGUMENT_BYTES: usize = 16 * 1024;
    const MAX_DIRECTORY_BYTES: usize = 4 * 1024;

    let arguments = arguments.into_iter().collect::<Vec<_>>();
    if arguments.len() <= 1 {
        return Ok(None);
    }
    if arguments.len() > MAX_ARGUMENTS {
        return Err(AppError::invalid("外部启动参数超出安全限制"));
    }

    let mut converted = Vec::with_capacity(arguments.len());
    for argument in arguments {
        if argument.len() > MAX_ARGUMENT_BYTES {
            return Err(AppError::invalid("外部启动参数超出安全限制"));
        }
        converted.push(
            argument
                .into_string()
                .map_err(|_| AppError::invalid("外部启动参数包含非 Unicode 文本"))?,
        );
    }
    let working_directory = working_directory
        .map(|directory| {
            if directory.len() > MAX_DIRECTORY_BYTES {
                return Err(AppError::invalid("外部启动工作目录超出安全限制"));
            }
            directory
                .into_string()
                .map_err(|_| AppError::invalid("外部启动工作目录包含非 Unicode 文本"))
        })
        .transpose()?;

    let activation = ExternalActivation {
        arguments: converted,
        working_directory,
    };
    validate_external_activation(&activation)?;
    Ok(Some(activation))
}

/// Encode a protocol-versioned message and enforce the exact single-application JSON string frame size limit.
pub fn encode_message(request: &ActivationRequest) -> AppResult<String> {
    validate_request(request)?;
    let value = match request {
        ActivationRequest::FocusWindow => serde_json::json!({
            "version": MESSAGE_VERSION,
            "kind": "activate",
        }),
        ActivationRequest::External(activation) => serde_json::json!({
            "version": MESSAGE_VERSION,
            "kind": "external",
            "arguments": &activation.arguments,
            "workingDirectory": &activation.working_directory,
        }),
    };
    let wire = serde_json::to_string(&value)
        .map_err(|error| AppError::infrastructure_with_source("外部启动消息编码失败", error))?;
    ensure_transport_frame_limit(&wire)?;
    Ok(wire)
}

/// Parse versioned messages and reject unknown fields, unknown versions, corrupted JSON, and over-limit arguments.
pub fn decode_message(wire: &str) -> AppResult<ActivationRequest> {
    if wire == "activate" {
        return Ok(ActivationRequest::FocusWindow);
    }
    ensure_transport_frame_limit(wire)?;
    let value: serde_json::Value =
        serde_json::from_str(wire).map_err(|_| AppError::invalid("外部启动消息格式无效"))?;
    let object = value
        .as_object()
        .ok_or_else(|| AppError::invalid("外部启动消息格式无效"))?;
    let version = object
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| AppError::invalid("外部启动消息版本无效"))?;
    if version != MESSAGE_VERSION {
        return Err(AppError::invalid("外部启动消息版本不受支持"));
    }

    let kind = object
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| AppError::invalid("外部启动消息类型无效"))?;
    match kind {
        "activate" if object.len() == 2 => Ok(ActivationRequest::FocusWindow),
        "external" if has_exact_external_fields(object) => {
            let activation = serde_json::from_value::<ExternalActivation>(serde_json::json!({
                "arguments": object.get("arguments"),
                "workingDirectory": object.get("workingDirectory"),
            }))
            .map_err(|_| AppError::invalid("外部启动参数格式无效"))?;
            validate_external_activation(&activation)?;
            Ok(ActivationRequest::External(activation))
        }
        _ => Err(AppError::invalid("外部启动消息类型或字段无效")),
    }
}

/// Validate the App data contract of queue requests so initial startup and IPC branches use the same limits.
fn validate_request(request: &ActivationRequest) -> AppResult<()> {
    if let ActivationRequest::External(activation) = request {
        validate_external_activation(activation)?;
    }
    Ok(())
}

/// IPC external requests must include a program name and at least one argument; focus actions use a separate message type.
fn validate_external_activation(activation: &ExternalActivation) -> AppResult<()> {
    activation.validate()?;
    if activation.arguments.len() < 2 {
        return Err(AppError::invalid("外部启动参数不完整"));
    }
    Ok(())
}

/// External envelopes must have exactly four fields so unknown extension fields cannot bypass the version upgrade boundary.
fn has_exact_external_fields(object: &serde_json::Map<String, serde_json::Value>) -> bool {
    object.len() == 4
        && object.contains_key("version")
        && object.contains_key("kind")
        && object.contains_key("arguments")
        && object.contains_key("workingDirectory")
}

/// Compute the exact serde_json frame length for string messages without allocating another copy for hostile text.
fn ensure_transport_frame_limit(wire: &str) -> AppResult<()> {
    let mut frame_bytes = 2_usize;
    for character in wire.chars() {
        let escaped_bytes = match character {
            '"' | '\\' | '\u{0008}' | '\t' | '\n' | '\u{000c}' | '\r' => 2,
            '\u{0000}'..='\u{001f}' => 6,
            _ => character.len_utf8(),
        };
        frame_bytes = frame_bytes
            .checked_add(escaped_bytes)
            .ok_or_else(|| AppError::invalid("外部启动消息超出安全限制"))?;
        if frame_bytes > MAX_TRANSPORT_FRAME_BYTES {
            return Err(AppError::invalid("外部启动消息超出安全限制"));
        }
    }
    Ok(())
}
