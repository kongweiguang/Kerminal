//! IronRDP 文本和图片剪贴板后端：有界消息、格式校验和双向去重。
//!
//! @author kongweiguang

use std::collections::VecDeque;

use ironrdp_cliprdr::{
    backend::CliprdrBackend,
    pdu::{
        ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags,
        FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
        FormatDataResponse, LockDataId, OwnedFileContentsResponse, OwnedFormatDataResponse,
    },
};
use ironrdp_core::{IntoOwned, impl_as_any};
use kerminal_application::{AppError, AppResult, connections::rdp_session::RdpInputCommand};

mod file_state;
mod text;
use file_state::FileState;
pub(super) use text::validate_text;
use text::{decode_unicode_text, text_hash};

use super::cliprdr_image::ClipboardImage;
use crate::platform::rdp_clipboard::image::MAX_IMAGE_BYTES;

const PNG_FORMAT: ClipboardFormatId = ClipboardFormatId(0xc0fc);

/// 限制的是带终止符的 UTF-16LE 线数据，也限制传入和传出的 UTF-8 内存。
pub const MAX_CLIPBOARD_BYTES: usize = 2 * 1024 * 1024;
const MAX_PENDING_ACTIONS: usize = 64;

/// 回调不得重入通道，因此由会话 actor 在本次 PDU 处理结束后按序执行。
pub enum ClipboardAction {
    Ready,
    Advertise(Vec<ClipboardFormat>),
    RequestText {
        generation: u64,
    },
    RequestImage {
        generation: u64,
        format: ClipboardFormatId,
    },
    SendText(OwnedFormatDataResponse),
    DecodeImage {
        generation: u64,
        format: ClipboardFormatId,
        bytes: Vec<u8>,
    },
    SendFileError(FileContentsResponse<'static>),
    RequestFiles {
        generation: u64,
        format: ClipboardFormatId,
    },
    RemoteFiles {
        generation: u64,
        files: Vec<FileDescriptor>,
        data_id: Option<u32>,
    },
    LocalFileRequest {
        generation: u64,
        request: FileContentsRequest,
    },
    RemoteFileResponse {
        generation: u64,
        response: OwnedFileContentsResponse,
    },
    CancelFileDownload {
        generation: u64,
    },
    DropInput(Vec<RdpInputCommand>),
    DropFailed(&'static str),
    FileFailed(&'static str),
    RemoteText(String),
    Failed(&'static str),
}

/// 每个会话独立保存文本状态；Debug 不能输出可能包含密码的剪贴板内容。
pub struct TextClipboardBackend {
    file_state: FileState,
    local_text: Option<String>,
    local_image: Option<ClipboardImage>,
    local_image_hash: Option<[u8; 32]>,
    remote_image_hash: Option<[u8; 32]>,
    remote_mixed: bool,
    local_hash: Option<[u8; 32]>,
    remote_hash: Option<[u8; 32]>,
    local_pending: bool,
    rejected: bool,
    generation: u64,
    pending_requests: VecDeque<(u64, ClipboardFormatId)>,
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
            file_state: FileState::default(),
            local_text: None,
            local_image: None,
            local_image_hash: None,
            remote_image_hash: None,
            remote_mixed: false,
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
    /// 当前平台是否具备原生系统文件剪贴板适配器并协商 RDP 文件流能力；
    /// 能力通告与本地文件复制入口共用该单一事实源，避免非 Windows 平台白扫盘或误报远端不支持。
    ///
    /// @author kongweiguang
    pub const fn supports_file_clipboard() -> bool {
        cfg!(windows)
    }

    /// 限制两种编码长度并拒绝内嵌 NUL，防止 Windows 对端静默截断。
    pub fn set_local_text(&mut self, text: String) -> AppResult<bool> {
        validate_text(&text)?;
        if self.local_image.take().is_some() {
            self.local_hash = None;
            self.local_image_hash = None;
            self.remote_image_hash = None;
        }
        let hash = text_hash(&text);
        let advertise = Some(hash) != self.local_hash && Some(hash) != self.remote_hash;
        if advertise {
            // 旧远端响应不能覆盖用户刚刚复制的新文本。
            self.generation = self.generation.wrapping_add(1);
            self.remote_hash = None;
            self.remote_image_hash = None;
            self.file_state.local_generation = None;
            self.file_state.drops.cancel();
            if let Some(generation) = self.file_state.remote_generation.take() {
                self.enqueue(ClipboardAction::CancelFileDownload { generation });
            }
        }
        self.local_text = Some(text);
        self.local_hash = Some(hash);
        self.local_pending = advertise;
        Ok(advertise)
    }

    /// 图片转换在阻塞线程完成；像素摘要抑制 PNG 与 DIB 互转造成的回声。
    pub fn set_local_image(&mut self, image: ClipboardImage) -> bool {
        let advertise =
            Some(image.hash) != self.local_image_hash && Some(image.hash) != self.remote_image_hash;
        if advertise {
            self.generation = self.generation.wrapping_add(1);
            self.remote_image_hash = None;
            self.file_state.local_generation = None;
            self.file_state.drops.cancel();
            if let Some(generation) = self.file_state.remote_generation.take() {
                self.enqueue(ClipboardAction::CancelFileDownload { generation });
            }
        }
        self.local_text = None;
        self.local_hash = None;
        self.remote_hash = None;
        self.local_image_hash = Some(image.hash);
        self.local_image = Some(image);
        self.local_pending = advertise;
        advertise
    }

    /// 延迟完成的远端图片不能覆盖后续复制操作，也不能再次投递本端回声。
    pub fn accept_remote_image(&mut self, generation: u64, image: &ClipboardImage) -> bool {
        if generation != self.generation {
            return false;
        }
        let duplicate =
            Some(image.hash) == self.local_image_hash || Some(image.hash) == self.remote_image_hash;
        self.remote_image_hash = Some(image.hash);
        if !duplicate {
            if !self.remote_mixed {
                self.local_hash = None;
                self.remote_hash = None;
                self.local_text = None;
            }
            self.local_image_hash = None;
            self.local_image = None;
        }
        !duplicate
    }

    /// 每次只通告当前持有的内容，避免把上一次复制的格式暴露给远端。
    pub fn local_formats(&self) -> Vec<ClipboardFormat> {
        if self.local_image.is_some() {
            vec![
                ClipboardFormat::new(PNG_FORMAT).with_name(ClipboardFormatName::new_static("PNG")),
                ClipboardFormat::new(ClipboardFormatId::CF_DIB),
            ]
        } else if self.local_text.is_some() {
            vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]
        } else {
            Vec::new()
        }
    }

    /// 只有成功交给通道编码的通告才能清除待发送标记。
    pub fn mark_local_advertised(&mut self) -> AppResult<()> {
        self.mark_non_file_advertised()
    }

    /// 在发送请求前登记代次；远端连续复制时旧响应不能覆盖新内容。
    pub fn mark_text_requested(&mut self, generation: u64) -> AppResult<bool> {
        if generation != self.generation {
            return Ok(false);
        }
        if self.pending_requests.len() >= MAX_PENDING_ACTIONS {
            return Err(AppError::conflict("RDP 剪贴板待处理请求过多"));
        }
        self.pending_requests
            .push_back((generation, ClipboardFormatId::CF_UNICODETEXT));
        Ok(true)
    }

    /// 图片和文本共用有序响应队列，确保远端连续复制时不会错认格式。
    pub fn mark_image_requested(
        &mut self,
        generation: u64,
        format: ClipboardFormatId,
    ) -> AppResult<bool> {
        if generation != self.generation {
            return Ok(false);
        }
        if self.pending_requests.len() >= MAX_PENDING_ACTIONS {
            return Err(AppError::conflict("RDP 剪贴板待处理请求过多"));
        }
        self.pending_requests.push_back((generation, format));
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

    /// 仅在已具备原生剪贴板文件适配器的平台（当前为 Windows）通告文件流与大文件能力，
    /// 避免非 Windows 平台下载完整远端文件后必然因系统剪贴板不支持文件格式而弹错。
    ///
    /// @author kongweiguang
    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        if Self::supports_file_clipboard() {
            ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
                | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
                | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
        } else {
            ClipboardGeneralCapabilityFlags::empty()
        }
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
        let drop_failure = self.handle_file_ack(ok);
        if !ok {
            self.rejected = !drop_failure;
            self.local_hash = None;
            self.local_image_hash = None;
            if !drop_failure {
                self.enqueue(ClipboardAction::Failed("远端拒绝 RDP 剪贴板格式"));
            }
        } else if self.rejected {
            self.rejected = false;
            self.enqueue(ClipboardAction::Ready);
        }
    }

    /// 文本和图片不依赖额外的文件流或锁定能力。
    fn on_process_negotiated_capabilities(
        &mut self,
        _capabilities: ClipboardGeneralCapabilityFlags,
    ) {
    }

    /// 混合格式同时拉取文本和图片，保留旧 UI 的文本行为并按代次丢弃过期响应。
    fn on_remote_copy(&mut self, formats: &[ClipboardFormat]) {
        self.generation = self.generation.wrapping_add(1);
        self.file_state.local_generation = None;
        self.file_state.drops.cancel();
        if let Some(generation) = self.file_state.remote_generation.take() {
            self.enqueue(ClipboardAction::CancelFileDownload { generation });
        }
        if Self::supports_file_clipboard()
            && let Some(format) = formats.iter().find(|format| {
                format
                    .name()
                    .is_some_and(|name| name.value() == "FileGroupDescriptorW")
            })
        {
            self.local_hash = None;
            self.remote_hash = None;
            self.local_image_hash = None;
            self.remote_image_hash = None;
            self.local_text = None;
            self.local_image = None;
            if format.id().is_registered() {
                self.enqueue(ClipboardAction::RequestFiles {
                    generation: self.generation,
                    format: format.id(),
                });
            } else {
                self.enqueue(ClipboardAction::FileFailed("远端 RDP 文件剪贴板格式无效"));
            }
            return;
        }
        let image = formats
            .iter()
            .find(|format| {
                format.id().is_registered()
                    && format
                        .name()
                        .is_some_and(|name| name.value().eq_ignore_ascii_case("PNG"))
            })
            .map(ClipboardFormat::id)
            .or_else(|| {
                formats
                    .iter()
                    .find(|format| format.id() == ClipboardFormatId::CF_DIB)
                    .map(ClipboardFormat::id)
            });
        let text = formats
            .iter()
            .any(|format| format.id() == ClipboardFormatId::CF_UNICODETEXT);
        self.remote_mixed = image.is_some() && text;
        if text {
            self.enqueue(ClipboardAction::RequestText {
                generation: self.generation,
            });
        }
        if let Some(format) = image {
            self.enqueue(ClipboardAction::RequestImage {
                generation: self.generation,
                format,
            });
        }
        if !text && image.is_none() {
            self.remote_hash = None;
            self.remote_image_hash = None;
        }
    }

    /// 只响应已通告的文本或图片格式，未知格式返回协议失败。
    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let response = if let Some(image) = &self.local_image {
            if request.format == PNG_FORMAT {
                Some(FormatDataResponse::new_data(image.png.to_vec()).into_owned())
            } else if request.format == ClipboardFormatId::CF_DIB {
                Some(FormatDataResponse::new_data(image.dib.to_vec()).into_owned())
            } else {
                None
            }
        } else if request.format == ClipboardFormatId::CF_UNICODETEXT {
            self.local_text
                .as_ref()
                .map(|text| FormatDataResponse::new_unicode_string(text).into_owned())
        } else {
            None
        }
        .unwrap_or_else(|| FormatDataResponse::new_error().into_owned());
        self.enqueue(ClipboardAction::SendText(response));
    }

    /// 按请求次序识别格式并限制大小，旧代次和文本回声不能再次投递。
    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let Some((generation, format)) = self.pending_requests.pop_front() else {
            self.enqueue(ClipboardAction::Failed("RDP 剪贴板收到未请求的响应"));
            return;
        };
        if self.retire_failed_file_request((generation, format)) {
            if generation == self.generation {
                self.enqueue(ClipboardAction::FileFailed("远端 RDP 文件列表读取失败"));
            }
            return;
        }
        if generation != self.generation {
            return;
        }
        if response.is_error() {
            self.enqueue(ClipboardAction::Failed("远端剪贴板读取失败"));
            return;
        }
        if format != ClipboardFormatId::CF_UNICODETEXT {
            if response.data().is_empty() || response.data().len() > MAX_IMAGE_BYTES {
                self.enqueue(ClipboardAction::Failed("远端剪贴板图片无效或过大"));
            } else {
                self.enqueue(ClipboardAction::DecodeImage {
                    generation,
                    format,
                    bytes: response.data().to_vec(),
                });
            }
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
            if !self.remote_mixed {
                self.local_image_hash = None;
                self.remote_image_hash = None;
                self.local_image = None;
            }
            self.local_hash = None;
            self.local_text = None;
            self.enqueue(ClipboardAction::RemoteText(text));
        }
    }

    /// 文件请求只绑定已通告的当前本地快照；未协商锁定时拒绝带 data_id 的请求。
    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        if request.data_id.is_some() || self.file_state.local_generation != Some(self.generation) {
            self.enqueue(ClipboardAction::SendFileError(
                FileContentsResponse::new_error(request.stream_id),
            ));
        } else {
            self.enqueue(ClipboardAction::LocalFileRequest {
                generation: self.generation,
                request,
            });
        }
    }

    /// 文件响应只排队给 actor，磁盘写入必须在受管阻塞线程执行。
    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        if let Some(generation) = self.file_state.remote_generation {
            self.enqueue(ClipboardAction::RemoteFileResponse {
                generation,
                response: response.into_owned(),
            });
        }
    }

    /// 原始列表已在 SVC 门禁验证，上游拆分的相对路径仍由下载器再次校验。
    fn on_remote_file_list(&mut self, files: &[FileDescriptor], data_id: Option<u32>) {
        self.accept_file_list(files, data_id);
    }

    /// 未协商文件剪贴板锁定能力，不持有可锁定的文件快照。
    fn on_lock(&mut self, _data_id: LockDataId) {}

    /// 与不支持文件快照的锁定路径保持对称。
    fn on_unlock(&mut self, _data_id: LockDataId) {}
}
