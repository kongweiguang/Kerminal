//! IronRDP 文本剪贴板后端：有界消息、UTF-16 校验和双向去重。
//!
//! @author kongweiguang

use std::collections::VecDeque;

use ironrdp_cliprdr::{
    backend::CliprdrBackend,
    pdu::{
        ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest,
        FileContentsResponse, FormatDataRequest, FormatDataResponse, LockDataId,
        OwnedFormatDataResponse,
    },
};
use ironrdp_core::{IntoOwned, impl_as_any};
use kerminal_application::{AppError, AppResult};
use sha2::{Digest, Sha256};

/// 限制的是带终止符的 UTF-16LE 线数据，也限制传入和传出的 UTF-8 内存。
pub const MAX_CLIPBOARD_BYTES: usize = 2 * 1024 * 1024;
const MAX_PENDING_ACTIONS: usize = 64;

/// 回调不得重入通道，因此由会话 actor 在本次 PDU 处理结束后按序执行。
pub enum ClipboardAction {
    Ready,
    Advertise(Vec<ClipboardFormat>),
    RequestText { generation: u64 },
    SendText(OwnedFormatDataResponse),
    SendFileError(FileContentsResponse<'static>),
    RemoteText(String),
    Failed(&'static str),
}

/// 每个会话独立保存文本状态；Debug 不能输出可能包含密码的剪贴板内容。
pub struct TextClipboardBackend {
    local_text: Option<String>,
    local_hash: Option<[u8; 32]>,
    remote_hash: Option<[u8; 32]>,
    local_pending: bool,
    rejected: bool,
    generation: u64,
    pending_requests: VecDeque<u64>,
    actions: VecDeque<ClipboardAction>,
    overflowed: bool,
}

impl std::fmt::Debug for TextClipboardBackend {
    /// 只展示队列长度，避免诊断时泄露剪贴板内容或摘要。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextClipboardBackend")
            .field("pending_requests", &self.pending_requests.len())
            .field("actions", &self.actions.len())
            .field("overflowed", &self.overflowed)
            .finish()
    }
}

impl Default for TextClipboardBackend {
    /// 新会话不继承前一会话的剪贴板内容与回声状态。
    fn default() -> Self {
        Self {
            local_text: None,
            local_hash: None,
            remote_hash: None,
            local_pending: false,
            rejected: false,
            generation: 0,
            pending_requests: VecDeque::new(),
            actions: VecDeque::new(),
            overflowed: false,
        }
    }
}

impl TextClipboardBackend {
    /// 限制两种编码长度并拒绝内嵌 NUL，防止 Windows 对端静默截断。
    pub fn set_local_text(&mut self, text: String) -> AppResult<bool> {
        validate_text(&text)?;
        let hash = text_hash(&text);
        let advertise = Some(hash) != self.local_hash && Some(hash) != self.remote_hash;
        if advertise {
            // 旧远端响应不能覆盖用户刚刚复制的新文本。
            self.generation = self.generation.wrapping_add(1);
            self.remote_hash = None;
        }
        self.local_text = Some(text);
        self.local_hash = Some(hash);
        self.local_pending = advertise;
        Ok(advertise)
    }

    /// 只公布当前持有的 Unicode 文本，不宣称支持文件剪贴板。
    pub fn local_formats(&self) -> Vec<ClipboardFormat> {
        if self.local_text.is_some() {
            vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]
        } else {
            Vec::new()
        }
    }

    /// 只有成功交给通道编码的通告才能清除待发送标记。
    pub fn mark_local_advertised(&mut self) {
        self.local_pending = false;
    }

    /// 在发送请求前登记代次；远端连续复制时旧响应不能覆盖新内容。
    pub fn mark_text_requested(&mut self, generation: u64) -> AppResult<bool> {
        if generation != self.generation {
            return Ok(false);
        }
        if self.pending_requests.len() >= MAX_PENDING_ACTIONS {
            return Err(AppError::conflict("RDP 剪贴板待处理请求过多"));
        }
        self.pending_requests.push_back(generation);
        Ok(true)
    }

    /// 队列溢出必须显式终止处理，不能静默遗失格式响应或错误。
    pub fn take_actions(&mut self) -> AppResult<Vec<ClipboardAction>> {
        if self.overflowed {
            return Err(AppError::conflict("RDP 剪贴板事件队列已满"));
        }
        Ok(self.actions.drain(..).collect())
    }

    /// 限制同步回调期间可产生的动作，避免恶意远端无限堆积。
    fn enqueue(&mut self, action: ClipboardAction) {
        if self.actions.len() >= MAX_PENDING_ACTIONS {
            self.overflowed = true;
        } else {
            self.actions.push_back(action);
        }
    }
}

impl_as_any!(TextClipboardBackend);

impl CliprdrBackend for TextClipboardBackend {
    /// 本后端不传输剪贴板文件，空目录占位不暴露本机路径。
    fn temporary_directory(&self) -> &str {
        ""
    }

    /// 只协商基础文本功能，不宣称文件或锁定能力。
    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::empty()
    }

    /// 通知 actor 真实通道已就绪，不能把初始化中的格式请求当成可用状态。
    fn on_ready(&mut self) {
        self.enqueue(ClipboardAction::Ready);
        if self.local_pending {
            self.enqueue(ClipboardAction::Advertise(self.local_formats()));
            self.local_pending = false;
        }
    }

    /// 首次格式通告也要执行，即便本地没有文本，以完成协议初始化。
    fn on_request_format_list(&mut self) {
        self.enqueue(ClipboardAction::Advertise(self.local_formats()));
        self.local_pending = false;
    }

    /// 远端明确拒绝通告时不得静默声称剪贴板同步成功。
    fn on_format_list_response(&mut self, ok: bool) {
        if !ok {
            self.rejected = true;
            self.local_hash = None;
            self.enqueue(ClipboardAction::Failed("远端拒绝 RDP 剪贴板格式"));
        } else if self.rejected {
            self.rejected = false;
            self.enqueue(ClipboardAction::Ready);
        }
    }

    /// 没有可选能力需要额外启用；文本使用协议基础格式。
    fn on_process_negotiated_capabilities(
        &mut self,
        _capabilities: ClipboardGeneralCapabilityFlags,
    ) {
    }

    /// 每次远端格式变化推进代次，仅对 Unicode 文本发起拉取。
    fn on_remote_copy(&mut self, formats: &[ClipboardFormat]) {
        self.generation = self.generation.wrapping_add(1);
        if formats
            .iter()
            .any(|format| format.id() == ClipboardFormatId::CF_UNICODETEXT)
        {
            self.enqueue(ClipboardAction::RequestText {
                generation: self.generation,
            });
        } else {
            self.remote_hash = None;
        }
    }

    /// 只响应 Unicode 文本请求；其他格式返回协议失败而非假数据。
    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let response = if request.format == ClipboardFormatId::CF_UNICODETEXT {
            self.local_text
                .as_ref()
                .map(|text| FormatDataResponse::new_unicode_string(text).into_owned())
        } else {
            None
        }
        .unwrap_or_else(|| FormatDataResponse::new_error().into_owned());
        self.enqueue(ClipboardAction::SendText(response));
    }

    /// 拒绝过大或损坏的 UTF-16；旧代次和从本地回传的内容不能再次投递。
    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let Some(generation) = self.pending_requests.pop_front() else {
            self.enqueue(ClipboardAction::Failed("RDP 剪贴板收到未请求的响应"));
            return;
        };
        if generation != self.generation {
            return;
        }
        if response.is_error() {
            self.enqueue(ClipboardAction::Failed("远端剪贴板读取失败"));
            return;
        }
        let text = match decode_unicode_text(response.data()) {
            Ok(text) => text,
            Err(_) => {
                self.enqueue(ClipboardAction::Failed("远端剪贴板文本无效或过大"));
                return;
            }
        };
        let hash = text_hash(&text);
        let duplicate = Some(hash) == self.local_hash || Some(hash) == self.remote_hash;
        self.remote_hash = Some(hash);
        if !duplicate {
            self.enqueue(ClipboardAction::RemoteText(text));
        }
    }

    /// 不支持文件剪贴板时明确回复失败，避免远端请求悬挂。
    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        self.enqueue(ClipboardAction::SendFileError(
            FileContentsResponse::new_error(request.stream_id),
        ));
    }

    /// 从未发起文件请求，因此无需维护远端文件流状态。
    fn on_file_contents_response(&mut self, _response: FileContentsResponse<'_>) {}

    /// 未协商文件剪贴板锁定能力，不持有可锁定的文件快照。
    fn on_lock(&mut self, _data_id: LockDataId) {}

    /// 与不支持文件快照的锁定路径保持对称。
    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

/// 两种编码都受限，避免短 UTF-8 字符串编码后超过线消息上限。
pub(super) fn validate_text(text: &str) -> AppResult<()> {
    if text.contains('\0') || text.len() > MAX_CLIPBOARD_BYTES {
        return Err(AppError::invalid("RDP 剪贴板文本无效或过大"));
    }
    let wire_bytes = text
        .encode_utf16()
        .count()
        .checked_add(1)
        .and_then(|count| count.checked_mul(2));
    if wire_bytes.is_none_or(|size| size > MAX_CLIPBOARD_BYTES) {
        return Err(AppError::invalid("RDP 剪贴板文本无效或过大"));
    }
    Ok(())
}

/// 校验终止符和 UTF-16 配对，不能将损坏的远端字节静默替换为别的文本。
fn decode_unicode_text(bytes: &[u8]) -> AppResult<String> {
    if bytes.len() < 2 || bytes.len() > MAX_CLIPBOARD_BYTES || !bytes.len().is_multiple_of(2) {
        return Err(AppError::invalid("RDP 剪贴板 UTF-16 数据无效"));
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    if units.last() != Some(&0) || units[..units.len() - 1].contains(&0) {
        return Err(AppError::invalid("RDP 剪贴板 UTF-16 终止符无效"));
    }
    let text = String::from_utf16(&units[..units.len() - 1])
        .map_err(|_| AppError::invalid("RDP 剪贴板 UTF-16 数据无效"))?;
    validate_text(&text)?;
    Ok(text)
}

/// 只保存内容摘要用于抑制跨端回声，避免长期保留额外明文副本。
fn text_hash(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}
