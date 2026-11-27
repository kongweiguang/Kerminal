//! 内置 RDP 的应用端口：隔离协议实现、主机配置与短期凭据。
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

/// 一次打开请求的密码只在本次连接中生效，不进入持久化配置。
pub struct RdpSessionOpenRequest {
    pub host_id: HostId,
    pub override_password: Option<Zeroizing<String>>,
    pub initial_width: u16,
    pub initial_height: u16,
    pub scale_percent: u16,
}

impl std::fmt::Debug for RdpSessionOpenRequest {
    /// 调试日志可定位目标和尺寸，但不能展开一次性密码。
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

/// 来自同一主机文档的连接快照，避免名称、共享目录与凭据引用跨版本拼接。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RdpHostSnapshot {
    pub host_id: HostId,
    pub host_name: String,
    pub protocol: RemoteProtocol,
    pub endpoint: HostEndpoint,
    pub password_ref: Option<CredentialRef>,
    pub shared_folders: Vec<RdpSharedFolder>,
}

/// 已验证的连接目标；秘密仅在协议适配器的连接阶段短暂持有。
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
    /// 显式隐藏密码，防止派发目标时的诊断日志泄露凭据。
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

/// 会话阶段区分握手、首帧与终态，连接成功不能仅凭 TCP 建立推断。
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

/// 终止原因供调用方区分重试、用户关闭和认证失败。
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

/// 单块像素按 BGRA 排列，可直接交给后续图像消费者。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RdpDirtyTile {
    pub col: u16,
    pub row: u16,
    pub width: u16,
    pub height: u16,
    pub bgra_bytes: Arc<[u8]>,
}

/// 独立光标更新可表达隐藏和不同热点，而不依赖 UI 类型。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RdpCursorUpdate {
    pub visible: bool,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub width: u16,
    pub height: u16,
    pub bgra_bytes: Option<Arc<[u8]>>,
}

/// 仅包含可展示的连接元数据，不携带密码或本地共享目录路径。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RdpSessionMetadata {
    pub resolution: (u16, u16),
    pub rtt_ms: Option<u32>,
    pub cert_sha256: Option<String>,
    pub cert_subject: Option<String>,
    pub shared_folder_names: Vec<String>,
    pub clipboard_ready: bool,
}

/// 帧代次由会话生产者递增，观察者可识别过期瓦片。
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

/// 侧键单独表示，避免适配器把额外按键误映射成左右键。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpMouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// 调用方指定远端组合键意图，由协议适配器负责完整的按下与释放序列。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpSpecialKeyCombo {
    CtrlAltDel,
    WinKey,
    AltTab,
    PrintScreen,
}

/// 区分标准、E0 和 E1 扫描码，不能丢弃 Pause 等按键的前缀。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpScancodeKind {
    Normal,
    Extended,
    Extended1,
}

/// 输入只描述用户意图，不暴露 IronRDP 或图形框架的内部对象。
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

/// 剪贴板载荷只包含跨平台数据，不暴露窗口系统或协议对象。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RdpClipboardContent {
    Text(String),
    ImagePng(Arc<[u8]>),
    Files(Vec<PathBuf>),
}

/// 系统剪贴板由基础设施异步访问，避免磁盘或系统 API 阻塞调用方。
#[async_trait]
pub trait RdpSystemClipboardPort: Send + Sync {
    /// 按文件、图片、文本的顺序选择当前可用内容。
    async fn read(&self) -> AppResult<Option<RdpClipboardContent>>;
    /// 发布文本，并明确报告系统剪贴板错误。
    async fn write_text(&self, text: String) -> AppResult<()>;
    /// 以 PNG 发布图片，具体平台负责提供兼容的原生格式。
    async fn write_image_png(&self, png_bytes: Arc<[u8]>) -> AppResult<()>;
    /// 只发布已存在的绝对路径，避免粘贴时依赖当前目录。
    async fn write_files(&self, paths: Vec<PathBuf>) -> AppResult<()>;
}

/// 单消费者事件流；观察取消只停止本次等待，不关闭被观察的会话。
#[async_trait]
pub trait RdpSessionEventStream: Send {
    /// 返回下一事件；流正常结束返回 None，取消或事件丢失必须显式报错。
    async fn recv(&mut self, cancel: CancellationToken) -> AppResult<Option<RdpSessionEvent>>;
}

/// 会话句柄由基础设施持有资源；输入排队必须有界且不得阻塞 UI。
pub trait RdpSessionHandle: Send + Sync {
    /// 不透明身份只标识当前会话，不能按地址推断或替换其它会话。
    fn session_id(&self) -> Uuid;
    /// 队列已满或关闭时返回错误，不能静默丢弃按键释放。
    fn try_send_input(&self, command: RdpInputCommand) -> AppResult<()>;
    /// 每次订阅得到独立观察者；具体适配器负责快照和溢出处理。
    fn subscribe(&self) -> Box<dyn RdpSessionEventStream>;
    /// 使用调用方共享的绝对截止时间；超时不代表底层任务已释放。
    fn close_until(
        &self,
        deadline: Instant,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>>;
}

/// 工厂只消费已解析目标，不自行访问 host 配置或 Vault。
#[async_trait]
pub trait RdpSessionFactory: Send + Sync {
    /// 取消必须覆盖建立过程，已创建的资源仍由返回的会话 owner 管理。
    async fn open(
        &self,
        target: RdpSessionTarget,
        cancel: CancellationToken,
    ) -> AppResult<Arc<dyn RdpSessionHandle>>;
}

/// 共享初始画布和远端 resize 的限制，宽度向下对齐以避免越过最大值。
pub fn normalize_rdp_dimensions(width: u16, height: u16, scale_percent: u16) -> (u16, u16, u16) {
    (
        width.clamp(640, 8192) & !1,
        height.clamp(480, 8192),
        scale_percent.clamp(100, 500),
    )
}

/// 将稳定主机身份解析为一次会话目标，并在创建任何资源前检查插件和配置。
pub struct RdpSessionService {
    hosts: Arc<dyn HostConnectionRepository>,
    credentials: Arc<dyn CredentialResolver>,
    factory: Arc<dyn RdpSessionFactory>,
    plugins: Option<Arc<PluginRegistry>>,
}

impl RdpSessionService {
    /// 显式注入端口，让应用层不承担磁盘、网络或协议实现。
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

    /// 生产组合根应提供冻结的插件状态；独立测试可沿用不注入时的既有约定。
    pub fn with_plugins(mut self, plugins: Arc<PluginRegistry>) -> Self {
        self.plugins = Some(plugins);
        self
    }

    /// 先验证协议、目标与共享目录，再按覆盖密码优先原则解析 Vault 并启动。
    pub async fn open(
        &self,
        request: RdpSessionOpenRequest,
        cancel: CancellationToken,
    ) -> AppResult<Arc<dyn RdpSessionHandle>> {
        if self
            .plugins
            .as_ref()
            .is_some_and(|plugins| !plugins.is_enabled("kerminal.rdp"))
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
