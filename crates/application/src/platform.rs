//! Desktop platform boundaries: system tray, system notifications, and external startup requests.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use kerminal_domain::identity::SessionId;
use uuid::Uuid;

use crate::{
    AppError, AppResult,
    preferences::settings::{TerminalBellMode, TerminalSettings},
};

pub(crate) mod command_line;
pub mod external_launch;
pub mod window_state;
pub use external_launch::ExternalActivation;

/// The system tray menu retains three clear actions: display, hide, and exit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayAction {
    Show,
    Hide,
    Quit,
}

/// The capabilities of the platform may change depending on the system tray host or system policies. The UI can directly display the conditions and reasons to users.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlatformAvailability {
    Available,
    Conditional { reason: String },
    Unsupported { reason: String },
}

/// The native tray installation interface does not require sending any signals. This ensures that the macOS implementation can be held and destroyed by the GPUI main thread.
pub trait TrayPort {
    /// It must be called within the UI thread and event loop timing required by the platform. The caller holds the adapter to maintain the tray’s lifecycle.
    fn install(&mut self, actions: tokio::sync::mpsc::Sender<TrayAction>) -> AppResult<()>;

    /// Return to the support boundary between the current platform and the desktop tray host. Ensure that successfully compiled false positives are not marked as always visible icons.
    fn availability(&self) -> PlatformAvailability;
}

/// The notification event severity is used to determine whether to apply filtering rules or suppress certain tasks from being displayed in the front end.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotificationImportance {
    Low,
    Normal,
    High,
}

/// The front-end window only suppresses short-term regular tasks. Background processes or minimized windows continue to receive notifications regarding their completion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowVisibility {
    Foreground,
    Hidden,
    Minimized,
}

/// System notifications are presented in a structured format. Any raw text provided by the terminal is processed and masked before being sent to the system.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DesktopNotificationEvent {
    TerminalNotification {
        session_id: SessionId,
        title: Option<String>,
        body: String,
    },
    TerminalCommandCompleted {
        session_id: SessionId,
        exit_code: Option<i32>,
        duration_ms: u64,
    },
    TerminalBell {
        session_id: SessionId,
    },
    SftpBatchCompleted {
        host_label: Option<String>,
        total_count: u32,
        succeeded_count: Option<u32>,
        failed_count: Option<u32>,
        duration: Duration,
        importance: Option<NotificationImportance>,
    },
    SftpTransferFailed {
        host_label: Option<String>,
        failed_count: u32,
        importance: Option<NotificationImportance>,
    },
    AgentFinished {
        agent_name: String,
        exit_code: Option<i32>,
        duration: Duration,
        importance: Option<NotificationImportance>,
    },
    UpdateAvailable {
        version: String,
        current_version: Option<String>,
        importance: Option<NotificationImportance>,
    },
    McpServerFailed {
        port: Option<u16>,
        reason: Option<String>,
        importance: Option<NotificationImportance>,
    },
}

impl DesktopNotificationEvent {
    /// Establish a stable throttle key corresponding to the old notification family; different events on the terminal share the same session key.
    ///
    /// @author kongweiguang
    fn key(&self) -> String {
        match self {
            Self::TerminalNotification { session_id, .. }
            | Self::TerminalCommandCompleted { session_id, .. }
            | Self::TerminalBell { session_id } => {
                event_key("terminal.session", session_id.as_str())
            }
            Self::SftpBatchCompleted { host_label, .. } => event_key(
                "sftp.batch.completed",
                host_label.as_deref().unwrap_or("unknown"),
            ),
            Self::SftpTransferFailed { host_label, .. } => event_key(
                "sftp.transfer.failed",
                host_label.as_deref().unwrap_or("unknown"),
            ),
            Self::AgentFinished { agent_name, .. } => {
                event_key("agent.process.finished", agent_name)
            }
            Self::UpdateAvailable { version, .. } => event_key("updater.available", version),
            Self::McpServerFailed { port, .. } => {
                format!(
                    "mcp.server.failed:{}",
                    port.map_or_else(|| "unknown".to_owned(), |value| value.to_string())
                )
            }
        }
    }

    /// Error events are assigned a high priority by default, while successful events are assigned a normal priority. Terminal events, on the other hand, follow the standard rules for prioritizing events based on their importance.
    ///
    /// @author kongweiguang
    fn importance(&self) -> NotificationImportance {
        let override_value = match self {
            Self::SftpBatchCompleted { importance, .. }
            | Self::SftpTransferFailed { importance, .. }
            | Self::AgentFinished { importance, .. }
            | Self::UpdateAvailable { importance, .. }
            | Self::McpServerFailed { importance, .. } => *importance,
            Self::TerminalNotification { .. }
            | Self::TerminalCommandCompleted { .. }
            | Self::TerminalBell { .. } => None,
        };
        override_value.unwrap_or(match self {
            Self::SftpTransferFailed { .. } | Self::McpServerFailed { .. } => {
                NotificationImportance::High
            }
            Self::SftpBatchCompleted { .. }
            | Self::AgentFinished { .. }
            | Self::UpdateAvailable { .. }
            | Self::TerminalNotification { .. }
            | Self::TerminalCommandCompleted { .. }
            | Self::TerminalBell { .. } => NotificationImportance::Normal,
        })
    }

    /// Generate a summary of the task, and perform the same masking process on those headers and bodies that are deemed unreliable from the terminal.
    ///
    /// @author kongweiguang
    fn payload(&self) -> NotificationPayload {
        let (title, body) = match self {
            Self::TerminalNotification { title, body, .. } => (
                title
                    .clone()
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| "终端通知".to_owned()),
                body.clone(),
            ),
            Self::TerminalCommandCompleted {
                exit_code,
                duration_ms,
                ..
            } => (
                "终端命令完成".to_owned(),
                format!(
                    "{}，耗时 {:.1} 秒。",
                    exit_code.map_or_else(|| "已结束".to_owned(), |code| format!("退出码 {code}")),
                    *duration_ms as f64 / 1000.0
                ),
            ),
            Self::TerminalBell { .. } => ("终端响铃".to_owned(), "终端请求注意。".to_owned()),
            Self::SftpBatchCompleted {
                host_label,
                total_count,
                succeeded_count,
                failed_count,
                ..
            } => {
                let failed = failed_count.unwrap_or(0).min(*total_count);
                let succeeded = succeeded_count
                    .unwrap_or_else(|| total_count.saturating_sub(failed))
                    .min(total_count.saturating_sub(failed));
                let title = if failed > 0 {
                    "SFTP 传输完成，部分失败"
                } else {
                    "SFTP 传输完成"
                };
                (
                    title.to_owned(),
                    format!(
                        "{succeeded}/{total_count} 项已传输{}。",
                        target_suffix(host_label.as_deref())
                    ),
                )
            }
            Self::SftpTransferFailed {
                host_label,
                failed_count,
                ..
            } => (
                "SFTP 传输失败".to_owned(),
                format!(
                    "{failed_count} 项传输失败{}。",
                    target_suffix(host_label.as_deref())
                ),
            ),
            Self::AgentFinished {
                agent_name,
                exit_code,
                ..
            } => {
                let result =
                    exit_code.map_or_else(|| "已结束".to_owned(), |code| format!("退出码 {code}"));
                (
                    "Agent 任务完成".to_owned(),
                    format!("{}：{result}。", sanitize_notification_text(agent_name, 72)),
                )
            }
            Self::UpdateAvailable {
                version,
                current_version,
                ..
            } => {
                let version = sanitize_notification_text(version, 72);
                let body = current_version.as_deref().map_or_else(
                    || format!("版本 {version} 已可用。"),
                    |current| {
                        format!(
                            "版本 {version} 已可用；当前版本 {}。",
                            sanitize_notification_text(current, 72)
                        )
                    },
                );
                ("Kerminal 更新可用".to_owned(), body)
            }
            Self::McpServerFailed { port, reason, .. } => {
                let port_text = port.map_or_else(String::new, |value| format!("（端口 {value}）"));
                let detail = reason.as_deref().map_or_else(
                    || "打开 Kerminal 查看详情。".to_owned(),
                    |value| format!("{}。", sanitize_notification_text(value, 120)),
                );
                (
                    "MCP 服务异常".to_owned(),
                    format!("本地 MCP 服务{port_text}失败：{detail}"),
                )
            }
        };
        NotificationPayload {
            title: sanitize_notification_text(&title, 72),
            body: sanitize_notification_text(&body, 180),
        }
    }

    /// Terminal event sharing is subject to backend restrictions and cooling periods based on sessions. No keys are used that depend on the caller’s control mechanisms.
    ///
    /// @author kongweiguang
    fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::TerminalNotification { .. }
                | Self::TerminalCommandCompleted { .. }
                | Self::TerminalBell { .. }
        )
    }

    /// Normal front-end notifications will be suppressed based on the actual duration of the event. Failed events and other high-priority events, however, are not affected by this threshold.
    fn duration(&self) -> Duration {
        match self {
            Self::SftpBatchCompleted { duration, .. } | Self::AgentFinished { duration, .. } => {
                *duration
            }
            _ => Duration::ZERO,
        }
    }
}

/// The notification settings use the default values from the previous version. The application settings module is responsible for persisting data and normalizing various fields.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopNotificationSettings {
    pub enabled: bool,
    pub background_only: bool,
    pub important_only: bool,
    pub min_duration: Duration,
    pub throttle: Duration,
}

impl From<crate::preferences::settings::DesktopNotificationSettings>
    for DesktopNotificationSettings
{
    /// Persistently store millisecond-based preferences as runtime policies, and enforce these constraints again at the consumer level.
    fn from(settings: crate::preferences::settings::DesktopNotificationSettings) -> Self {
        Self {
            enabled: settings.enabled,
            background_only: settings.background_only,
            important_only: settings.important_only,
            min_duration: Duration::from_millis(
                u64::from(settings.min_duration_ms).clamp(1_000, 120_000),
            ),
            throttle: Duration::from_millis(u64::from(settings.throttle_ms).min(600_000)),
        }
    }
}

impl Default for DesktopNotificationSettings {
    /// By default, notifications are turned off to prevent users from circumventing their previous settings after an upgrade occurs.
    fn default() -> Self {
        Self {
            enabled: false,
            background_only: true,
            important_only: false,
            min_duration: Duration::from_secs(10),
            throttle: Duration::from_secs(30),
        }
    }
}

/// The system notification message has been cleaned up. However, whether it will be actually displayed or not still depends on the decision made by the operating system’s notification service at the implementation level.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationPayload {
    pub title: String,
    pub body: String,
}

/// It is an interface for sending system notifications. The platform adapter is responsible for placing blocked APIs into the dedicated thread pool.
#[async_trait]
pub trait NotificationPort: Send + Sync + 'static {
    /// The success return indicates that the OS notification API has accepted the request, but it does not mean that the user has actually seen or authorized the notification.
    async fn send(&self, payload: NotificationPayload) -> AppResult<()>;
}

/// The results of a single notification are categorized based on user-defined filtering, throttle settings, and those that have been submitted to the system services.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotificationDisposition {
    Submitted,
    Disabled,
    BackgroundOnly,
    ImportantOnly,
    ForegroundShortEvent,
    Throttled,
}

/// Only the fields necessary for terminal notifications are displayed; background command alerts are permanently disabled after 0 seconds.
///
/// @author kongweiguang
#[derive(Clone, Copy)]
struct TerminalNotificationPolicy {
    bell_mode: TerminalBellMode,
    background_command_notify_seconds: u32,
}

/// The application layer notification policy is responsible for setting up, suppressing foreground activities, throttle control, and data masking. The infrastructure only sends the final payload.
#[derive(Clone)]
pub struct DesktopNotificationService {
    port: Arc<dyn NotificationPort>,
    settings: Arc<RwLock<DesktopNotificationSettings>>,
    terminal_policy: Arc<RwLock<Option<TerminalNotificationPolicy>>>,
    visibility: Arc<RwLock<WindowVisibility>>,
    last_sent_at: Arc<Mutex<HashMap<String, (Instant, Uuid)>>>,
    terminal_last_sent_at: Arc<Mutex<HashMap<String, (Instant, Uuid)>>>,
}

impl DesktopNotificationService {
    /// It is required that the composition module takes into account the previously retrieved user preferences, afin to prevent default policies from overriding existing configurations. Terminal-specific policies will be applied separately.
    ///
    /// @author kongweiguang
    pub fn new(
        port: Arc<dyn NotificationPort>,
        settings: crate::preferences::settings::DesktopNotificationSettings,
    ) -> Self {
        Self {
            port,
            settings: Arc::new(RwLock::new(settings.into())),
            terminal_policy: Arc::new(RwLock::new(None)),
            // If no real window status is received, proceed with the foreground processing. Ensure that the “background-only” setting prevents false notifications from being sent to the background.
            visibility: Arc::new(RwLock::new(WindowVisibility::Foreground)),
            last_sent_at: Arc::new(Mutex::new(HashMap::new())),
            terminal_last_sent_at: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// The shared visibility is updated based on window lifecycle events. In the absence of specific status information, the default front-end security setting remains in effect.
    pub fn set_window_visibility(&self, visibility: WindowVisibility) -> AppResult<()> {
        *self
            .visibility
            .write()
            .map_err(|_| AppError::infrastructure("通知窗口状态不可用"))? = visibility;
        Ok(())
    }

    /// Returns the latest window state shared by the composition and the UI. Unknown states are represented by the initial foreground values.
    pub fn window_visibility(&self) -> AppResult<WindowVisibility> {
        self.visibility
            .read()
            .map(|visibility| *visibility)
            .map_err(|_| AppError::infrastructure("通知窗口状态不可用"))
    }

    /// After the settings are saved, the corresponding application service instance will be updated. Subsequent notifications will use the new policy directly, without the need to read any files or check the UI status.
    pub fn update_settings(
        &self,
        settings: crate::preferences::settings::DesktopNotificationSettings,
    ) -> AppResult<()> {
        *self
            .settings
            .write()
            .map_err(|_| AppError::infrastructure("通知策略不可用"))? = settings.into();
        Ok(())
    }

    /// Receive the verified terminal settings snapshot; when the snapshot is missing, commands and notifications will be disabled.
    ///
    /// @author kongweiguang
    pub fn update_terminal_settings(&self, settings: &TerminalSettings) -> AppResult<()> {
        *self
            .terminal_policy
            .write()
            .map_err(|_| AppError::infrastructure("终端通知策略不可用"))? =
            Some(TerminalNotificationPolicy {
                bell_mode: settings.bell_mode,
                background_command_notify_seconds: settings.background_command_notify_seconds,
            });
        Ok(())
    }

    /// The configuration will enter a recovery state, or revert to the previous policy in case of read failures. This helps prevent the continued use of outdated terminal preferences.
    ///
    /// @author kongweiguang
    pub fn clear_terminal_settings(&self) -> AppResult<()> {
        *self
            .terminal_policy
            .write()
            .map_err(|_| AppError::infrastructure("终端通知策略不可用"))? = None;
        Ok(())
    }

    /// There is a short lock period before sending to perform deduplication reservations. During asynchronous system calls, no locks are required. If there is a failure, only the UUID reservation for this request will be revoked.
    ///
    /// @author kongweiguang
    pub async fn notify(
        &self,
        event: DesktopNotificationEvent,
        visibility: WindowVisibility,
    ) -> AppResult<NotificationDisposition> {
        let settings = *self
            .settings
            .read()
            .map_err(|_| AppError::infrastructure("通知策略不可用"))?;
        if !settings.enabled {
            return Ok(NotificationDisposition::Disabled);
        }
        if event.is_terminal() {
            if visibility == WindowVisibility::Foreground {
                return Ok(NotificationDisposition::BackgroundOnly);
            }
            let policy = *self
                .terminal_policy
                .read()
                .map_err(|_| AppError::infrastructure("终端通知策略不可用"))?;
            match &event {
                DesktopNotificationEvent::TerminalCommandCompleted { duration_ms, .. } => {
                    if !policy.is_some_and(|policy| {
                        policy.background_command_notify_seconds > 0
                            && *duration_ms
                                >= u64::from(policy.background_command_notify_seconds) * 1000
                    }) {
                        return Ok(NotificationDisposition::Disabled);
                    }
                }
                DesktopNotificationEvent::TerminalBell { .. }
                    if !policy.is_some_and(|policy| {
                        policy.bell_mode == TerminalBellMode::Notification
                    }) =>
                {
                    return Ok(NotificationDisposition::Disabled);
                }
                _ => {}
            }
        }

        let importance = event.importance();
        if settings.important_only && importance != NotificationImportance::High {
            return Ok(NotificationDisposition::ImportantOnly);
        }
        if settings.background_only && visibility == WindowVisibility::Foreground {
            return Ok(NotificationDisposition::BackgroundOnly);
        }
        let min_duration = settings
            .min_duration
            .max(Duration::from_secs(1))
            .min(Duration::from_secs(120));
        let throttle = if event.is_terminal() {
            settings
                .throttle
                .min(Duration::from_secs(600))
                .max(Duration::from_secs(3))
        } else {
            settings.throttle.min(Duration::from_secs(600))
        };
        if visibility == WindowVisibility::Foreground
            && importance != NotificationImportance::High
            && event.duration() < min_duration
        {
            return Ok(NotificationDisposition::ForegroundShortEvent);
        }

        let key = event.key();
        let now = Instant::now();
        let reservation_id = Uuid::new_v4();
        {
            let reservations = if event.is_terminal() {
                &self.terminal_last_sent_at
            } else {
                &self.last_sent_at
            };
            let mut last_sent_at = reservations
                .lock()
                .map_err(|_| AppError::infrastructure("通知节流状态不可用"))?;
            last_sent_at.retain(|_, (sent_at, _)| {
                now.saturating_duration_since(*sent_at) < Duration::from_secs(30 * 60)
            });
            if last_sent_at
                .get(&key)
                .is_some_and(|(sent_at, _)| now.saturating_duration_since(*sent_at) < throttle)
            {
                return Ok(NotificationDisposition::Throttled);
            }
            if last_sent_at.len() >= 256
                && !last_sent_at.contains_key(&key)
                && let Some((oldest_key, oldest_time)) = last_sent_at
                    .iter()
                    .min_by_key(|(_, reservation)| reservation.0)
                    .map(|(key, reservation)| (key.clone(), reservation.0))
            {
                // In cases of full load, it is better to discard new notifications than to eliminate sessions that are still within the three-second protection period.
                if event.is_terminal()
                    && now.saturating_duration_since(oldest_time) < Duration::from_secs(3)
                {
                    return Ok(NotificationDisposition::Throttled);
                }
                last_sent_at.remove(&oldest_key);
            }
            last_sent_at.insert(key.clone(), (now, reservation_id));
        }

        if let Err(error) = self.port.send(event.payload()).await {
            let reservations = if event.is_terminal() {
                &self.terminal_last_sent_at
            } else {
                &self.last_sent_at
            };
            if let Ok(mut last_sent_at) = reservations.lock()
                && last_sent_at
                    .get(&key)
                    .is_some_and(|(_, current_id)| *current_id == reservation_id)
            {
                last_sent_at.remove(&key);
            }
            return Err(error);
        }
        Ok(NotificationDisposition::Submitted)
    }
}

/// The Windows protocol handler’s query results only indicate whether the current Kerminal instance has user-level permissions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExternalProtocolStatus {
    pub supported: bool,
    pub registered: bool,
}

/// The external protocol registration port is used only for explicitly triggering actions within the setup interface.
pub trait ExternalProtocolPort: Send + Sync + 'static {
    /// This function queries the system-level capabilities related to the current program. It does not automatically modify system settings during application startup.
    fn status(&self) -> AppResult<ExternalProtocolStatus>;

    /// The protocol association for the current account is only established after the user explicitly enables the kerminal:// protocol.
    fn register_for_current_user(&self) -> AppResult<ExternalProtocolStatus>;

    /// Only the associations related to the current account and pointing to the current Kerminal executable file are removed.
    fn unregister_for_current_user(&self) -> AppResult<ExternalProtocolStatus>;
}

/// The use cases for external protocol settings should maintain explicit operations, to avoid overriding the URL handlers selected by the user during startup.
#[derive(Clone)]
pub struct ExternalProtocolService {
    port: Arc<dyn ExternalProtocolPort>,
}

impl ExternalProtocolService {
    /// Composition Root: This refers to the assembly platform adapter. For non-Windows adapters, it only indicates that the adapter is unavailable.
    pub fn new(port: Arc<dyn ExternalProtocolPort>) -> Self {
        Self { port }
    }

    /// Registering platforms that may cause blocking operations in the registry as part of the Tokio blocking pool, thereby preventing them from occupying resources used by asynchronous workers.
    ///
    /// @author kongweiguang
    pub async fn status(&self) -> AppResult<ExternalProtocolStatus> {
        let port = Arc::clone(&self.port);
        tokio::task::spawn_blocking(move || port.status())
            .await
            .map_err(|error| {
                AppError::infrastructure_with_source("外部协议状态读取后台任务失败", error)
            })?
    }

    /// Registration may cross the system call boundary; when a worker encounters an exception, the response is unknown, and it must be explicitly confirmed by the caller through a read-back operation.
    ///
    /// @author kongweiguang
    pub async fn enable_for_current_user(&self) -> AppResult<ExternalProtocolStatus> {
        let port = Arc::clone(&self.port);
        tokio::task::spawn_blocking(move || port.register_for_current_user())
            .await
            .map_err(|error| AppError::outcome_unknown_with_source("外部协议注册结果未知", error))?
    }

    /// Logging out may also result in the worker’s acknowledgment being lost after the action has been performed. Therefore, exceptions are not disguised as confirmed failures.
    ///
    /// @author kongweiguang
    pub async fn disable_for_current_user(&self) -> AppResult<ExternalProtocolStatus> {
        let port = Arc::clone(&self.port);
        tokio::task::spawn_blocking(move || port.unregister_for_current_user())
            .await
            .map_err(|error| AppError::outcome_unknown_with_source("外部协议注销结果未知", error))?
    }
}

/// Limit the length of both the notification title and body. Also, eliminate common credential formats and user directories to prevent the OS notifications from revealing local information. The generated placeholders should remain unchanged to avoid subsequent rules overwriting the masking categories.
fn sanitize_notification_text(value: &str, max_length: usize) -> String {
    use std::sync::OnceLock;

    static PATTERNS: OnceLock<Result<Vec<(regex::Regex, &'static str)>, regex::Error>> =
        OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        [
            (
                r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
                "[已隐藏私钥]",
            ),
            (r"\bBearer\s+[A-Za-z0-9._~+/=-]+", "Bearer [已隐藏]"),
            (r"\bsk-[A-Za-z0-9_-]{12,}\b", "[已隐藏令牌]"),
            (
                r"\b(password|passwd|token|api[_-]?key|secret)\s*[:=]\s*([^,\s;]+)",
                "$1=[已隐藏]",
            ),
            (r"\b[A-Za-z]:\\Users\\[^\\\s]+\\[^\s,;]+", "[本机路径]"),
            (r"\b(?:/Users|/home)/[^/\s]+/[^\s,;]+", "[本机路径]"),
        ]
        .into_iter()
        .map(|(pattern, replacement)| {
            regex::Regex::new(pattern).map(|compiled| (compiled, replacement))
        })
        .collect()
    });

    let Ok(patterns) = patterns else {
        return "[通知内容已省略]".to_owned();
    };
    let mut text = value.to_owned();
    for (pattern, replacement) in patterns {
        if *replacement == "$1=[已隐藏]" {
            text = pattern
                .replace_all(&text, |captures: &regex::Captures<'_>| {
                    let value = captures.get(2).map_or("", |capture| capture.as_str());
                    if matches!(
                        value,
                        "[已隐藏]" | "[已隐藏令牌]" | "[已隐藏私钥]" | "[本机路径]"
                    ) {
                        captures
                            .get(0)
                            .map_or("", |capture| capture.as_str())
                            .to_owned()
                    } else {
                        format!(
                            "{}=[已隐藏]",
                            captures.get(1).map_or("", |capture| capture.as_str())
                        )
                    }
                })
                .into_owned();
        } else {
            text = pattern.replace_all(&text, *replacement).into_owned();
        }
    }
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.len() <= max_length {
        return normalized;
    }
    let mut boundary = max_length.saturating_sub(3).min(normalized.len());
    while !normalized.is_char_boundary(boundary) {
        boundary = boundary.saturating_sub(1);
    }
    format!("{}...", normalized[..boundary].trim_end())
}

/// The host tag serves only as an optional description for SFTP notifications. It is masked and its length is regulated by the caller.
fn target_suffix(host_label: Option<&str>) -> String {
    host_label
        .map(|label| format!("（{}）", sanitize_notification_text(label, 72)))
        .unwrap_or_default()
}

/// Use bounded fixed-length hashing to generate throttle keys, preventing any host tags or agent names from expanding the long-term memory state.
fn event_key(family: &str, value: &str) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    format!("{family}:{:016x}", hasher.finish())
}
