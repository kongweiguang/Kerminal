//! Built-in RDP application port: supports isolated protocol implementation, host configuration, and short-term credentials.
//!
//! @author kongweiguang

use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc, time::Instant};

use async_trait::async_trait;
use kerminal_domain::{
    connections::{CredentialRef, HostEndpoint, RemoteProtocol},
    identity::HostId,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{
    CredentialResolver, HostConnectionRepository, ResolvedCredential,
    management::{RdpDisplayOptions, RdpSharedFolder},
};
use crate::{AppError, AppResult, plugins::PluginRegistry};

/// The password obtained from a single request is only valid for that specific connection and does not remain stored permanently.
pub struct RdpSessionOpenRequest {
    pub host_id: HostId,
    pub override_password: Option<Zeroizing<String>>,
    pub initial_width: u16,
    pub initial_height: u16,
    pub scale_percent: u16,
}

impl std::fmt::Debug for RdpSessionOpenRequest {
    /// The debugging log can help determine the target and dimensions, but it cannot reveal the one-time password.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RdpSessionOpenRequest")
            .field("host_id", &self.host_id)
            .field(
                "override_password",
                &self.override_password.as_ref().map(|_| "[redacted]"),
            )
            .field("initial_width", &self.initial_width)
            .field("initial_height", &self.initial_height)
            .field("scale_percent", &self.scale_percent)
            .finish()
    }
}

/// Snapshots from the same host documentation are used to avoid conflicts between names, shared directories, and credential references across versions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RdpHostSnapshot {
    pub host_id: HostId,
    pub host_name: String,
    pub protocol: RemoteProtocol,
    pub endpoint: HostEndpoint,
    pub password_ref: Option<CredentialRef>,
    pub shared_folders: Vec<RdpSharedFolder>,
}

/// The connection target has been verified; the secret is only temporarily stored during the connection phase with the protocol adapter.
pub struct RdpSessionTarget {
    pub host_id: HostId,
    pub host_name: String,
    pub endpoint: HostEndpoint,
    pub password: Option<Zeroizing<String>>,
    pub initial_width: u16,
    pub initial_height: u16,
    pub scale_percent: u16,
    pub shared_folders: Vec<RdpSharedFolder>,
}

impl std::fmt::Debug for RdpSessionTarget {
    /// The password is hidden explicitly, preventing the leakage of credentials during the distribution process. This helps protect diagnostic logs from being used for unauthorized purposes.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RdpSessionTarget")
            .field("host_id", &self.host_id)
            .field("host_name", &self.host_name)
            .field("endpoint", &self.endpoint)
            .field("password", &self.password.as_ref().map(|_| "[redacted]"))
            .field("initial_width", &self.initial_width)
            .field("initial_height", &self.initial_height)
            .field("scale_percent", &self.scale_percent)
            .field("shared_folders", &self.shared_folders)
            .finish()
    }
}

/// The session phase is divided into handshake, first frame, and final state. The success of a connection cannot be determined solely based on TCP establishment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpSessionPhase {
    ConnectingTcp,
    NegotiatingTls,
    Authenticating,
    WaitingFirstFrame,
    Connected,
    Reconnecting,
    Disconnected,
    Failed,
}

/// The reason for termination can be used by the caller to distinguish between retry attempts, user termination, or authentication failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpCloseReason {
    UserRequested,
    RemoteDisconnected,
    AuthFailed,
    NetworkError,
    ProtocolError,
    Cancelled,
    Timeout,
}

/// Each pixel is arranged according to the BGRA format, and can be directly passed on to subsequent image processing steps.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RdpDirtyTile {
    pub col: u16,
    pub row: u16,
    pub width: u16,
    pub height: u16,
    pub bgra_bytes: Arc<[u8]>,
}

/// Independent cursor updates can reflect changes in hidden or different hotspots, without relying on the type of UI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RdpCursorUpdate {
    pub visible: bool,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub width: u16,
    pub height: u16,
    pub bgra_bytes: Option<Arc<[u8]>>,
}

/// It only contains the connection metadata that can be displayed, without any passwords or local sharing directory paths.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RdpSessionMetadata {
    pub resolution: (u16, u16),
    pub rtt_ms: Option<u32>,
    pub cert_sha256: Option<String>,
    pub cert_subject: Option<String>,
    pub shared_folder_names: Vec<String>,
    pub clipboard_ready: bool,
}

/// The generation of frames is incremented by the session producer, allowing observers to identify expired tiles.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RdpSessionEvent {
    PhaseChanged {
        phase: RdpSessionPhase,
        detail: Option<String>,
    },
    FrameResized {
        width: u16,
        height: u16,
        tile_size: u16,
    },
    TilesUpdated {
        generation: u64,
        tiles: Vec<RdpDirtyTile>,
    },
    CursorUpdated(RdpCursorUpdate),
    ClipboardTextReceived(String),
    ClipboardImageReceived(Arc<[u8]>),
    ClipboardFilesReceived {
        count: usize,
        paths: Vec<PathBuf>,
    },
    MetadataUpdated(RdpSessionMetadata),
    Closed {
        reason: RdpCloseReason,
        message: Option<String>,
    },
}

/// The side buttons are represented separately, to prevent the adapter from mistakenly mapping additional buttons as left or right arrow keys.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpMouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// The caller specifies the remote combination key sequence. It is the protocol adapter that is responsible for handling the entire pressing and releasing process of the key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpSpecialKeyCombo {
    CtrlAltDel,
    WinKey,
    AltTab,
    PrintScreen,
}

/// The distinguishing criteria include the E0 and E1 scan codes. It is not necessary to discard the prefixes of keys such as Pause.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpScancodeKind {
    Normal,
    Extended,
    Extended1,
}

/// Enter only descriptions of the user’s intentions, without revealing any details about the internal objects of IronRDP or the graphical framework.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RdpInputCommand {
    MouseMove {
        x: u16,
        y: u16,
    },
    MouseButton {
        button: RdpMouseButton,
        pressed: bool,
        x: u16,
        y: u16,
    },
    MouseWheel {
        horizontal: bool,
        delta_units: i16,
        x: u16,
        y: u16,
    },
    KeyScancode {
        scancode: u8,
        kind: RdpScancodeKind,
        pressed: bool,
    },
    UnicodeChar {
        ch: char,
        pressed: bool,
    },
    ReleaseAllModifiers,
    SyncLockKeys {
        caps_lock: bool,
        num_lock: bool,
        scroll_lock: bool,
    },
    RequestResize {
        width: u16,
        height: u16,
        scale_percent: u16,
    },
    SendSpecialCombo(RdpSpecialKeyCombo),
    SetClipboardText(String),
    SetClipboardImagePng(Arc<[u8]>),
    SetClipboardFiles(Vec<PathBuf>),
    DropLocalFiles {
        paths: Vec<PathBuf>,
        x: u16,
        y: u16,
    },
}

/// The clipboard contains only cross-platform data, and does not expose any window system or protocol-related information.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RdpClipboardContent {
    Text(String),
    ImagePng(Arc<[u8]>),
    Files(Vec<PathBuf>),
}

/// The system clipboard is accessed asynchronously through the infrastructure, ensuring that disk or system APIs do not block the caller.
#[async_trait]
pub trait RdpSystemClipboardPort: Send + Sync {
    /// Select the currently available content based on the order of files, images, and text.
    async fn read(&self) -> AppResult<Option<RdpClipboardContent>>;
    /// Published the text, and reported any errors with the system clipboard.
    async fn write_text(&self, text: String) -> AppResult<()>;
    /// Images should be published in PNG format. The specific platform responsible for providing compatible native formats will handle the conversion process.
    async fn write_image_png(&self, png_bytes: Arc<[u8]>) -> AppResult<()>;
    /// Only absolute paths that already exist will be displayed. This prevents issues caused by relying on the current directory during paste operations.
    async fn write_files(&self, paths: Vec<PathBuf>) -> AppResult<()>;
}

/// Single consumer session flow; the cancellation of the observation only stops the current wait, without closing the observed session.
#[async_trait]
pub trait RdpSessionEventStream: Send {
    /// Return to the next event; if the stream ends normally, return None. If cancellation occurs or the event is lost, an explicit error must be reported.
    async fn recv(&mut self, cancel: CancellationToken) -> AppResult<Option<RdpSessionEvent>>;
}

/// The session handle is a resource held by the infrastructure; input queuing must be bounded and should not block the UI.
pub trait RdpSessionHandle: Send + Sync {
    /// An opaque identity only identifies the current session and cannot be used to infer or replace other sessions based on their addresses.
    fn session_id(&self) -> Uuid;
    /// When the queue is full or closed, an error is returned. Pressing the button will not result in silent disposal of the message.
    fn try_send_input(&self, command: RdpInputCommand) -> AppResult<()>;
    /// Each subscription provides an independent observer; the specific adapter is responsible for handling snapshots and overflow situations.
    fn subscribe(&self) -> Box<dyn RdpSessionEventStream>;
    /// Use the absolute deadline shared by the caller; exceeding the deadline does not mean that the underlying task has been released.
    fn close_until(
        &self,
        deadline: Instant,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>>;
}

/// The factory only consumes data from parsed targets; it does not access host configurations or the Vault independently.
#[async_trait]
pub trait RdpSessionFactory: Send + Sync {
    /// The cancel operation must overwrite the creation process. The created resources will still be managed by the returned session owner.
    async fn open(
        &self,
        target: RdpSessionTarget,
        cancel: CancellationToken,
    ) -> AppResult<Arc<dyn RdpSessionHandle>>;
}

/// Shared initial canvas and remote resizing capabilities are utilized. The width is aligned downward to prevent exceeding the maximum value.
pub fn normalize_rdp_dimensions(width: u16, height: u16, scale_percent: u16) -> (u16, u16, u16) {
    (
        width.clamp(640, 8192) & !1,
        height.clamp(480, 8192),
        scale_percent.clamp(100, 500),
    )
}

/// Translate "session" to "session".
pub struct RdpSessionService {
    hosts: Arc<dyn HostConnectionRepository>,
    credentials: Arc<dyn CredentialResolver>,
    factory: Arc<dyn RdpSessionFactory>,
    plugins: Option<Arc<PluginRegistry>>,
}

impl RdpSessionService {
    /// Explicit injection of data into the ports, allowing the application layer to avoid dealing with matters related to disk storage, network communications, or protocol implementations.
    pub fn new(
        hosts: Arc<dyn HostConnectionRepository>,
        credentials: Arc<dyn CredentialResolver>,
        factory: Arc<dyn RdpSessionFactory>,
    ) -> Self {
        Self {
            hosts,
            credentials,
            factory,
            plugins: None,
        }
    }

    /// The production configuration should provide frozen plugin states. For independent testing, the existing conventions used when no plugins are injected can be continued to be applied.
    pub fn with_plugins(mut self, plugins: Arc<PluginRegistry>) -> Self {
        self.plugins = Some(plugins);
        self
    }

    /// First, verify the protocol, target, and shared directory. Then, follow the principle of prioritizing password verification before proceeding with the vault’s activation.
    pub async fn open(
        &self,
        request: RdpSessionOpenRequest,
        cancel: CancellationToken,
    ) -> AppResult<Arc<dyn RdpSessionHandle>> {
        if self
            .plugins
            .as_ref()
            .is_some_and(|plugins| !plugins.host_type_enabled("rdp"))
        {
            return Err(AppError::capability_not_supported("RDP plugin disabled"));
        }
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("RDP 会话打开已取消"));
        }
        let host = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AppError::cancelled("RDP 会话打开已取消")),
            result = self.hosts.load_rdp_host(&request.host_id) => result?,
        };
        if host.host_id != request.host_id {
            return Err(AppError::conflict("RDP 主机身份不一致"));
        }
        if host.protocol != RemoteProtocol::Rdp {
            return Err(AppError::capability_not_supported("RDP session"));
        }
        if host.endpoint.host.trim().is_empty()
            || host.endpoint.port == 0
            || host
                .endpoint
                .host
                .chars()
                .chain(host.endpoint.username.chars())
                .any(char::is_control)
        {
            return Err(AppError::invalid("RDP endpoint 无效"));
        }
        RdpDisplayOptions::validate_shared_folders(&host.shared_folders)?;
        let password = if let Some(password) = request.override_password {
            Some(password)
        } else if let Some(reference) = &host.password_ref {
            let credential = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::cancelled("RDP 会话打开已取消")),
                result = self.credentials.resolve(reference, &cancel) => result?,
            };
            match credential {
                ResolvedCredential::Password(password) => Some(password),
                _ => {
                    return Err(AppError::invalid(
                        "RDP password credential has the wrong type",
                    ));
                }
            }
        } else {
            None
        };
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("RDP 会话打开已取消"));
        }
        let (initial_width, initial_height, scale_percent) = normalize_rdp_dimensions(
            request.initial_width,
            request.initial_height,
            request.scale_percent,
        );
        self.factory
            .open(
                RdpSessionTarget {
                    host_id: host.host_id,
                    host_name: host.host_name,
                    endpoint: host.endpoint,
                    password,
                    initial_width,
                    initial_height,
                    scale_percent,
                    shared_folders: host.shared_folders,
                },
                cancel,
            )
            .await
    }
}
