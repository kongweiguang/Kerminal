//! 终端原始输出日志的用例端口与脱敏状态。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, OnceLock},
    time::Instant,
};

use async_trait::async_trait;
use kerminal_domain::{identity::SessionId, sessions::TerminalSize};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::{AppResult, sessions::SessionService};

/// 用一套旧版兼容规则处理 MCP 快照和文件日志，避免两条输出路径出现脱敏差异。
pub fn redact_terminal_text(input: &str) -> (Zeroizing<String>, bool) {
    let assigned = Zeroizing::new(
        secret_assignment_regex()
            .replace_all(input, |captures: &regex::Captures<'_>| {
                format!("{}=[已脱敏]", &captures[1])
            })
            .into_owned(),
    );
    let bearer = Zeroizing::new(
        bearer_regex()
            .replace_all(&assigned, "${1}[已脱敏]")
            .into_owned(),
    );
    let redacted = Zeroizing::new(
        api_key_regex()
            .replace_all(&bearer, |captures: &regex::Captures<'_>| {
                format!("{}[已脱敏:api-key]{}", &captures[1], &captures[3])
            })
            .into_owned(),
    );
    let changed = redacted.as_str() != input;
    (redacted, changed)
}

/// 缓存旧版凭据赋值模式，保证共享脱敏热路径不重复编译固定正则。
fn secret_assignment_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r#"(?i)\b(api[_-]?key|token|password|passwd|secret)\b\s*[:=]\s*["']?[^\s"']+"#)
            .expect("legacy terminal credential assignment pattern is valid")
    })
}

/// 缓存旧版 Bearer token 模式，保持 MCP 与日志的兼容行为完全一致。
fn bearer_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)\b(bearer\s+)[a-z0-9._~+/\-=]{10,}")
            .expect("legacy terminal bearer pattern is valid")
    })
}

/// 缓存旧版 sk- key 模式并保留分隔符，避免相邻终端文本被意外改写。
fn api_key_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)(^|\\[rnt]|[^A-Za-z0-9_-])(sk-[A-Za-z0-9_-]{10,})([^A-Za-z0-9_-]|$)")
            .expect("legacy terminal API-key pattern is valid")
    })
}

/// 录制格式默认沿用纯文本，避免已有调用方无意改变文件与状态契约。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionLogFormat {
    #[default]
    PlainText,
    AsciicastV2,
}

/// 创建日志时使用会话自身稳定元数据，不把旧 scrollback 当成新输出回放。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionLogStartRequest {
    pub session_id: SessionId,
    /// 可选的可读终端/主机标题（例如 `172.16.40.21 (root)` 或 `PowerShell 7`），写入脱敏头部供列表辨识。
    pub title: Option<String>,
    pub shell: String,
    pub cwd: Option<String>,
    pub format: SessionLogFormat,
    pub initial_size: Option<TerminalSize>,
}

/// 回放只暴露 v2 标准头部所需的元数据，避免依赖写入侧内部状态。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AsciicastHeader {
    pub version: u8,
    pub width: u16,
    pub height: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// 输出帧保留相对时间和文本，供只读回放使用。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AsciicastEvent {
    pub elapsed_seconds: f64,
    pub text: String,
}

/// 有界读取的结果显式标识截断，调用方不能将部分回放误认为完整录制。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AsciicastRecording {
    pub header: AsciicastHeader,
    pub events: Vec<AsciicastEvent>,
    pub truncated: bool,
}

/// 对齐 legacy terminal.log 状态字段，并显式暴露写入失败造成的截断。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLogState {
    pub active: bool,
    pub path: Option<String>,
    pub started_at: Option<String>,
    pub bytes_written: u64,
    #[serde(default, skip_serializing_if = "is_plain_text")]
    pub format: SessionLogFormat,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_missing_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<SessionLogFailureReason>,
}

/// 记录管道失败原因只使用稳定枚举，不把 OS 错误、文件路径或输出正文带入 MCP。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionLogFailureReason {
    QueueFull,
    SequenceGap,
    WriterIo,
    WriterStopped,
    Shutdown,
    RedactionSafetyLimit,
}

/// PTY reader 在不等待磁盘的情况下获知某次原始输出是否已进入受控队列。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputRecordResult {
    Ignored,
    Queued,
    Failed {
        first_missing_sequence: u64,
        reason: SessionLogFailureReason,
    },
}

/// 持久化或录制中的终端日志/回放文件元数据；正文只在用户显式打开时读取。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionLogRecord {
    /// 目录内唯一文件名（单段名，不含路径分隔符，防止路径穿越）。
    pub file_name: String,
    /// 从文件头读取的可读终端/主机标题（例如 `172.16.40.21 (root)` 或 `PowerShell 7`），旧文件可能为空。
    pub title: Option<String>,
    /// 供内置编辑器打开、复制路径使用的绝对文件路径。
    pub path: String,
    /// 文件格式（`.log` 或 `.cast`）。
    pub format: SessionLogFormat,
    /// true 表示由当前终端输出快照导出（`export-`），false 表示实时会话录制（`session-`）。
    pub exported: bool,
    /// true 表示当前有活动 writer 正在持续写入该文件。
    pub active: bool,
    /// 活动录制所属会话 ID，用于在列表中直接停止。
    pub active_session_id: Option<SessionId>,
    /// 文件当前字节数。
    pub bytes: u64,
    /// 最近修改 Unix 时间戳（秒），用于倒序排序与展示。
    pub modified_unix_secs: u64,
}

/// 导出当前终端完整缓冲区为脱敏纯文本文件的请求。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionLogExportRequest {
    pub session_id: SessionId,
    pub title: String,
    pub shell: String,
    pub cwd: Option<String>,
    pub content: String,
}

/// 文件日志持久化端口；业务调用始终显式给出 SessionId。
#[async_trait]
pub trait SessionLogRepository: Send + Sync + 'static {
    /// 幂等启动当前 session 的日志；重复 start 返回已有状态。
    async fn start(
        &self,
        cancellation: CancellationToken,
        request: SessionLogStartRequest,
    ) -> AppResult<SessionLogState>;

    /// 排空有序输出队列、刷新文件并结束录制。
    async fn stop(
        &self,
        cancellation: CancellationToken,
        session_id: SessionId,
    ) -> AppResult<SessionLogState>;

    /// 只查询状态；未启用日志时返回与旧版一致的 inactive 状态。
    async fn state(
        &self,
        cancellation: CancellationToken,
        session_id: SessionId,
    ) -> AppResult<SessionLogState>;

    /// 列出录制目录中的全部 `.log` / `.cast` 文件并合并当前活动录制状态。
    ///
    /// @author kongweiguang
    async fn list_records(
        &self,
        _cancellation: CancellationToken,
    ) -> AppResult<Vec<SessionLogRecord>> {
        Err(crate::AppError::unsupported(
            "当前构建未启用录制记录列表能力",
        ))
    }

    /// 删除单条已结束的录制或导出文件；活动中的录制必须先停止再删。
    ///
    /// @author kongweiguang
    async fn delete_record(
        &self,
        _cancellation: CancellationToken,
        _file_name: String,
    ) -> AppResult<()> {
        Err(crate::AppError::unsupported(
            "当前构建未启用删除录制记录能力",
        ))
    }

    /// 将当前终端脱敏文本快照一次性导出到同一录制目录，便于统一查看与管理。
    ///
    /// @author kongweiguang
    async fn export_snapshot(
        &self,
        _cancellation: CancellationToken,
        _request: SessionLogExportRequest,
    ) -> AppResult<SessionLogRecord> {
        Err(crate::AppError::unsupported(
            "当前构建未启用终端输出导出能力",
        ))
    }
}

/// 原始 PTY reader 的轻量同步接口；实现必须有界、nonblocking，不能反压终端消费。
#[async_trait]
pub trait SessionOutputRecorder: Send + Sync + 'static {
    /// 按 reader sequence 排队刚读取的原始字节，不从 UI 或终端 snapshot 重建数据。
    fn try_record_output(
        &self,
        session_id: &SessionId,
        sequence: u64,
        bytes: &[u8],
    ) -> OutputRecordResult;

    /// 在 session close 前排空并 join writer；超时由调用方传入绝对 deadline。
    async fn finish_session(
        &self,
        session_id: &SessionId,
        deadline: Instant,
    ) -> AppResult<SessionLogState>;

    /// 应用关闭时停止全部 writer，且不让超出 deadline 的关闭挂住桌面退出。
    async fn shutdown_until(&self, deadline: Instant) -> AppResult<()>;
}

/// 提供 MCP 与 UI 共用的日志 start/stop/state 用例，不暴露基础设施路径拼接。
#[derive(Clone)]
pub struct SessionLogService {
    repository: Arc<dyn SessionLogRepository>,
}

impl SessionLogState {
    /// 构造旧契约中的未启用状态，保证 stop/state 不会伪报活动文件。
    pub const fn inactive() -> Self {
        Self {
            active: false,
            path: None,
            started_at: None,
            bytes_written: 0,
            format: SessionLogFormat::PlainText,
            truncated: false,
            first_missing_sequence: None,
            failure_reason: None,
        }
    }
}

/// 默认格式省略于旧状态 JSON，新录制格式则显式告知调用方。
fn is_plain_text(format: &SessionLogFormat) -> bool {
    *format == SessionLogFormat::PlainText
}

/// false 值保持旧 MCP 状态对象的四字段形状，只在实际发生截断时公开诊断扩展字段。
fn is_false(value: &bool) -> bool {
    !value
}

impl SessionLogService {
    /// 注入实际会话目录适配器，避免用例直接创建文件或推测用户日志根路径。
    pub fn new(repository: Arc<dyn SessionLogRepository>) -> Self {
        Self { repository }
    }

    /// 启动会话日志；调用层需先确认该 SessionId 属于当前明确操作范围。
    pub async fn start(
        &self,
        cancellation: CancellationToken,
        request: SessionLogStartRequest,
    ) -> AppResult<SessionLogState> {
        self.repository.start(cancellation, request).await
    }

    /// 停止后要求 adapter flush 已排队的原始输出，再返回最终状态。
    pub async fn stop(
        &self,
        cancellation: CancellationToken,
        session_id: SessionId,
    ) -> AppResult<SessionLogState> {
        self.repository.stop(cancellation, session_id).await
    }

    /// 查询状态本身不创建日志文件，也不读取或输出滚动缓冲数据。
    pub async fn state(
        &self,
        cancellation: CancellationToken,
        session_id: SessionId,
    ) -> AppResult<SessionLogState> {
        self.repository.state(cancellation, session_id).await
    }

    /// 列出历史录制与导出记录，按活动录制置顶、最新时间倒序排列。
    ///
    /// @author kongweiguang
    pub async fn list_records(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<SessionLogRecord>> {
        self.repository.list_records(cancellation).await
    }

    /// 安全删除单条历史录制或导出文件，拒绝路径穿越和删除正在录制中的文件。
    ///
    /// @author kongweiguang
    pub async fn delete_record(
        &self,
        cancellation: CancellationToken,
        file_name: String,
    ) -> AppResult<()> {
        self.repository.delete_record(cancellation, file_name).await
    }

    /// 导出当前终端内容到同一录制目录，返回新文件记录以便立即打开或定位。
    ///
    /// @author kongweiguang
    pub async fn export_snapshot(
        &self,
        cancellation: CancellationToken,
        request: SessionLogExportRequest,
    ) -> AppResult<SessionLogRecord> {
        self.repository.export_snapshot(cancellation, request).await
    }

    /// 用共享 SessionService 检查日志目标仍处于 runtime registry。
    pub async fn ensure_session_exists(
        sessions: &dyn SessionService,
        session_id: &SessionId,
    ) -> AppResult<()> {
        sessions
            .list(Default::default())
            .await?
            .into_iter()
            .find(|session| &session.session_id == session_id)
            .map(|_| ())
            .ok_or_else(|| crate::AppError::not_found("终端会话不存在"))
    }
}
