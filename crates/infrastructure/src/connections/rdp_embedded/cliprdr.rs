//! IronRDP's text and image clipboard backend features bounded messages, format validation, and bidirectional deduplication capabilities.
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

/// What is restricted are those UTF-16LE data streams that contain terminators. Similarly, the UTF-8 encoding used for both incoming and outgoing data is also limited.
pub const MAX_CLIPBOARD_BYTES: usize = 2 * 1024 * 1024;
const MAX_PENDING_ACTIONS: usize = 64;

/// The callback cannot access the reentrancy channel, so it must be executed in sequence by the session actor after this PDU is processed.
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

/// The text state is independently saved for each session; Debug cannot output clipboard contents that may contain passwords.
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
    /// Only the queue length is displayed, to avoid revealing any clipboard contents or summary information during diagnosis.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextClipboardBackend")
            .field("pending_requests", &self.pending_requests.len())
            .field("actions", &self.actions.len())
            .field("overflowed", &self.overflowed)
            .finish()
    }
}

impl Default for TextClipboardBackend {
    /// New sessions do not inherit the clipboard content and echo status from previous sessions.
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
    /// Does the current platform support native system clipboard adapters, as well as the ability
    /// to handle RDP file transfers? This information is shared with local file copying mechanisms,
    /// thereby avoiding unnecessary scans on non-Windows platforms, or false positives indicating
    /// that the remote system does not support these functions.
    ///
    /// @author kongweiguang
    pub const fn supports_file_clipboard() -> bool {
        cfg!(windows)
    }

    /// The lengths of both types of encoding are limited, and the use of NUL characters is prohibited. This prevents Windows from silently truncating the data during transmission.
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
            // The old remote response cannot cover up the new text that the user just copied.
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

    /// Image conversion is now performed in a blocking manner. Pixel summarization also helps to eliminate the echo phenomenon caused by the conversion between PNG and DIB formats.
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

    /// Remote images that are delayed in completion cannot be overwritten by subsequent replication processes, and also cannot be sent back to this server for further processing.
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

    /// Only disclose the current content at a time, to avoid exposing the format used in the previous copy to remote parties.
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

    /// Only the announcements that have been successfully encoded and sent to the channel can be marked as ready for transmission.
    pub fn mark_local_advertised(&mut self) -> AppResult<()> {
        self.mark_non_file_advertised()
    }

    /// Register the generation before sending the request; when replicating continuously from the remote end, the old responses cannot overwrite the new content.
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

    /// Images and text are stored in the ordered response queue, ensuring that there are no format errors during remote continuous replication.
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

    /// Queue overflow situations must be handled explicitly, without allowing any format-related responses or errors to go unnoticed.
    pub fn take_actions(&mut self) -> AppResult<Vec<ClipboardAction>> {
        if self.overflowed {
            return Err(AppError::conflict("RDP 剪贴板事件队列已满"));
        }
        Ok(self.actions.drain(..).collect())
    }

    /// Limit the actions that can be performed during synchronization callbacks, to prevent malicious parties from accumulating too many resources indefinitely.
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
    /// This backend does not transmit clipboard files. Empty directories serve as placeholders without exposing the local path.
    fn temporary_directory(&self) -> &str {
        ""
    }

    /// The feature of handling large files is only available on platforms that have native
    /// clipboard support for handling such files. Currently, this feature is available only in
    /// Windows operating systems. This avoids the problem where non-Windows platforms may encounter
    /// errors when trying to download complete remote files, due to the system’s clipboard not
    /// supporting the file format.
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

    /// Notified the actor that the real channel is ready. Do not consider the format requests that are still in initialization as available.
    fn on_ready(&mut self) {
        self.enqueue(ClipboardAction::Ready);
        if self.local_pending {
            self.enqueue(ClipboardAction::Advertise(self.local_formats()));
            self.local_pending = false;
        }
    }

    /// The initial format notification must also be executed, even if there is no text available locally. This is necessary to complete the initialization process of the protocol.
    fn on_request_format_list(&mut self) {
        self.enqueue(ClipboardAction::Advertise(self.local_formats()));
        self.local_pending = false;
    }

    /// When the remote side explicitly refuses to accept the notification, it is not allowed to silently claim that clipboard synchronization was successful.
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

    /// Text and images do not require any additional file streams or locking mechanisms.
    fn on_process_negotiated_capabilities(
        &mut self,
        _capabilities: ClipboardGeneralCapabilityFlags,
    ) {
    }

    /// The mixed format retrieves both text and images. The text behavior of the old UI is retained, and expired responses are discarded by generation.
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

    /// Only texts or images in known formats will be processed. Requests for unknown formats will result in protocol failures.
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

    /// Identify formats and limit their size according to the order of requests. Old generations and text echoes cannot be re-delivered.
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

    /// File requests are only bound to the currently announced local snapshots. Requests with a data_id will be rejected if no lock is negotiated.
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

    /// File responses are only queued for processing by the actor. Disk writes must be performed by the managed blocking threads.
    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        if let Some(generation) = self.file_state.remote_generation {
            self.enqueue(ClipboardAction::RemoteFileResponse {
                generation,
                response: response.into_owned(),
            });
        }
    }

    /// The original list has been verified by the SVC gate. The relative path divided upstream is still verified again by the downloader.
    fn on_remote_file_list(&mut self, files: &[FileDescriptor], data_id: Option<u32>) {
        self.accept_file_list(files, data_id);
    }

    /// The clipboard locking capability has not been negotiated, and no snapshot of eligible files is stored.
    fn on_lock(&mut self, _data_id: LockDataId) {}

    /// Symmetrical to the locking path that does not support file snapshots.
    fn on_unlock(&mut self, _data_id: LockDataId) {}
}
