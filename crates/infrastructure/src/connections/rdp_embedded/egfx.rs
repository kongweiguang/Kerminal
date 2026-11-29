//! EGFX 动态通道及逐个逻辑帧提取上游合成结果。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, mpsc},
};

use ironrdp_core::impl_as_any;
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_egfx::{
    CHANNEL_NAME,
    client::{GraphicsPipelineClient, GraphicsPipelineHandler},
    compositor::OutputUpdate,
    decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame},
    pdu::Codec1Type,
};
use ironrdp_graphics::zgfx;
use ironrdp_pdu::{PduError, PduResult, decode_err, pdu_other_err};

// 单个网络消息可能包含多个完整帧；限制尚未交给 actor 的像素，避免远端放大内存。
const MAX_PENDING_BYTES: usize = 256 * 1024 * 1024;
const MAX_PENDING_FRAMES: usize = 4096;
const HEADER_SIZE: usize = 8;
const END_FRAME: u16 = 0x000c;
const RESET_GRAPHICS: u16 = 0x000e;

pub(super) struct DecoderState {
    decoder: Box<dyn H264Decoder>,
    usable: bool,
}

pub(super) type SharedDecoder = Arc<Mutex<DecoderState>>;

/// 同一连接复用解码器状态，通道关闭后仍能识别先前的解码失败。
/// 非 Windows 下由 `#[path]` 集成测试 `rdp_embedded_egfx` 直接调用，`lib --test` 目标不引用。
///
/// @author kongweiguang
#[cfg(any(windows, test))]
#[cfg_attr(all(not(windows), test), allow(dead_code))]
pub(super) fn share_decoder(decoder: Box<dyn H264Decoder>) -> SharedDecoder {
    Arc::new(Mutex::new(DecoderState {
        decoder,
        usable: true,
    }))
}

/// 有序保留输出重置和每个 EndFrame，避免同一 DVC 消息中的相邻帧混在一起。
pub(super) enum GraphicsEvent {
    Reset { width: u32, height: u32 },
    Frame { updates: Vec<OutputUpdate> },
}

enum Signal {
    Reset(u32, u32),
    Frame,
}

struct Handler(mpsc::Sender<Signal>);

impl GraphicsPipelineHandler for Handler {
    /// 把重置与帧完成按协议顺序交给通道适配器；实际尺寸发布推迟到完整首帧。
    fn on_reset_graphics(&mut self, width: u32, height: u32) {
        let _ = self.0.send(Signal::Reset(width, height));
    }

    /// 回调发生时合成器已提交，但仍由客户端持有；适配器在当前 PDU 返回后提取。
    fn on_frame_complete(&mut self, _frame_id: u32) {
        let _ = self.0.send(Signal::Frame);
    }
}

/// 通道关闭再打开时复用已初始化的系统解码器，避免在 Tokio 线程上重新等待 COM 启动。
struct DecoderLease(SharedDecoder);

impl H264Decoder for DecoderLease {
    /// 解码器由当前会话独占；锁中毒时显式返回解码失败。
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        let mut state = self
            .0
            .lock()
            .map_err(|_| DecoderError::msg("RDP H.264 解码器状态不可用"))?;
        if !state.usable {
            return Err(DecoderError::msg("RDP H.264 解码器已失效"));
        }
        let result = state.decoder.decode(data);
        state.usable = result.is_ok();
        result
    }

    /// AVC444 需要实际 YUV 平面，不能将 RGBA 输出误报为支持双视图合成。
    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let mut state = self
            .0
            .lock()
            .map_err(|_| DecoderError::msg("RDP H.264 解码器状态不可用"))?;
        if !state.usable {
            return Err(DecoderError::msg("RDP H.264 解码器已失效"));
        }
        let result = state.decoder.decode_yuv420(data);
        state.usable = result.is_ok();
        result
    }

    /// 以底层解码器的真实能力决定是否向服务器通告 AVC444。
    fn supports_yuv420(&self) -> bool {
        self.0
            .lock()
            .is_ok_and(|state| state.usable && state.decoder.supports_yuv420())
    }

    /// 解码器出错后重新打开通道时禁止继续通告已失效的 AVC 能力。
    fn wait_until_ready(&mut self) -> bool {
        self.0
            .lock()
            .is_ok_and(|mut state| state.usable && state.decoder.wait_until_ready())
    }

    /// 重置仅作用于本会话的解码器，防止新流引用旧通道的 H.264 状态。
    fn reset(&mut self) {
        match self.0.lock() {
            Ok(mut state) if state.usable => state.decoder.reset(),
            Ok(_) => {}
            Err(_) => tracing::warn!("RDP H.264 解码器重置失败"),
        }
    }
}

/// 初始化句柄归会话所有；握手取消后仍须等待阻塞任务结束，不能提前宣称已回收。
#[derive(Default)]
pub(super) struct DecoderInitialization {
    #[cfg(windows)]
    task: Option<
        tokio::task::JoinHandle<DecoderResult<ironrdp_egfx_native::MediaFoundationH264Decoder>>,
    >,
}

impl DecoderInitialization {
    /// 系统解码器自行管理 COM/MF 线程，耗时初始化不占用 Tokio 工作线程。
    #[cfg(windows)]
    pub(super) fn start(&mut self) {
        use ironrdp_egfx_native::{MediaFoundationH264Decoder, YuvMatrix};
        self.task = Some(tokio::task::spawn_blocking(|| {
            MediaFoundationH264Decoder::new(YuvMatrix::Bt709Full)
        }));
    }

    /// 非 Windows 不创建系统线程，允许上游只通告不需要 AVC 的能力。
    #[cfg(not(windows))]
    pub(super) fn start(&mut self) {}

    /// JoinHandle 通过可取消的借用等待；取消后句柄仍可由会话清理阶段等待。
    #[cfg(windows)]
    pub(super) async fn finish(&mut self) -> Option<SharedDecoder> {
        let result = self.task.as_mut()?.await;
        self.task = None;
        match result {
            Ok(Ok(decoder)) => Some(share_decoder(Box::new(decoder))),
            Ok(Err(error)) => {
                tracing::warn!(%error, "Media Foundation H.264 不可用，使用其他 EGFX 编码");
                None
            }
            Err(error) => {
                tracing::warn!(%error, "Media Foundation H.264 初始化任务失败，使用其他 EGFX 编码");
                None
            }
        }
    }

    /// 非 Windows 无需等待平台资源。
    #[cfg(not(windows))]
    pub(super) async fn finish(&mut self) -> Option<SharedDecoder> {
        None
    }
}

/// 保留上游 ZGFX 历史，并在每个 EndFrame/ResetGraphics 后提取结果。
///
/// 上游一次 process 会吞下多个 PDU，而 drain_output 不包含帧边界；因此先用同版本
/// ZGFX 解压并按合法 PDU 长度切组，再以未压缩 ZGFX 包交给原客户端逐组处理。
pub(super) struct GraphicsChannel {
    client: GraphicsPipelineClient,
    decoder: Option<SharedDecoder>,
    decompressor: zgfx::Decompressor,
    signals: mpsc::Receiver<Signal>,
    pending: VecDeque<GraphicsEvent>,
    pending_bytes: usize,
    deferred_error: Option<PduError>,
}

impl GraphicsChannel {
    /// 每次通道重建都使用新合成器和压缩历史，解码器仅复用同一会话的系统资源。
    pub(super) fn new(decoder: Option<SharedDecoder>) -> Self {
        let (sender, signals) = mpsc::channel();
        let lease = decoder
            .as_ref()
            .map(|decoder| Box::new(DecoderLease(decoder.clone())) as Box<dyn H264Decoder>);
        Self {
            client: GraphicsPipelineClient::new(Box::new(Handler(sender)), lease),
            decoder,
            decompressor: zgfx::Decompressor::new(),
            signals,
            pending: VecDeque::new(),
            pending_bytes: 0,
            deferred_error: None,
        }
    }

    /// 只有服务端完成图形能力协商后才停用旧位图流的提交。
    pub(super) fn is_active(&self) -> bool {
        self.client.is_active()
    }

    /// actor 在发送协议回复后一次取走已完成帧，避免跨网络包持有旧画面。
    pub(super) fn take_events(&mut self) -> VecDeque<GraphicsEvent> {
        self.pending_bytes = 0;
        std::mem::take(&mut self.pending)
    }

    /// 已完成帧先回写确认并交付；同消息后续失败再由 actor 终止连接。
    pub(super) fn take_error(&mut self) -> Option<PduError> {
        self.deferred_error.take()
    }

    /// 帧边界之前不能静默跳过未配置的 AVC 解码器，否则空画面会冒充成功帧。
    fn validate_codec(&self, pdu: &[u8]) -> PduResult<()> {
        let codec = pdu
            .get(10..12)
            .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
            .and_then(|value| Codec1Type::try_from(value).ok());
        if !matches!(
            codec,
            Some(Codec1Type::Avc420 | Codec1Type::Avc444 | Codec1Type::Avc444v2)
        ) {
            return Ok(());
        }
        let available = self
            .decoder
            .as_ref()
            .and_then(|decoder| decoder.lock().ok());
        match codec {
            Some(Codec1Type::Avc420) if !available.as_ref().is_some_and(|state| state.usable) => {
                Err(pdu_other_err!("AVC420 decoder is unavailable"))
            }
            Some(Codec1Type::Avc444 | Codec1Type::Avc444v2)
                if !available
                    .as_ref()
                    .is_some_and(|state| state.usable && state.decoder.supports_yuv420()) =>
            {
                Err(pdu_other_err!("AVC444 decoder is unavailable"))
            }
            _ => Ok(()),
        }
    }

    /// 当前消息已有完整帧时保留其回执与输出，随后再传播后一帧的失败。
    fn defer_failure(
        &mut self,
        responses: Vec<DvcMessage>,
        error: PduError,
    ) -> PduResult<Vec<DvcMessage>> {
        if responses.is_empty() && self.pending.is_empty() {
            Err(error)
        } else {
            self.deferred_error = Some(error);
            Ok(responses)
        }
    }

    /// 逐组交付协议数据并立即取走对应帧；回调与输出队列始终按同一顺序。
    fn process_group(&mut self, channel_id: u32, bytes: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let dropped = self.client.dropped_updates();
        let responses = self
            .client
            .process(channel_id, &zgfx::wrap_uncompressed(bytes))?;
        // 上游遇到解码错误会跳过区域；禁止把不完整画面伪装成成功帧。
        if self.client.dropped_updates() != dropped {
            return Err(pdu_other_err!("EGFX surface decoding failed"));
        }
        while let Ok(signal) = self.signals.try_recv() {
            if self.pending.len() >= MAX_PENDING_FRAMES {
                return Err(pdu_other_err!("too many pending EGFX frames"));
            }
            match signal {
                Signal::Reset(width, height) => {
                    let _ = self.client.take_output_reset();
                    self.pending
                        .push_back(GraphicsEvent::Reset { width, height });
                }
                Signal::Frame => {
                    let updates = self.client.drain_output();
                    let bytes = updates
                        .iter()
                        .try_fold(self.pending_bytes, |total, update| {
                            total.checked_add(update.data.len())
                        });
                    self.pending_bytes = bytes
                        .filter(|bytes| *bytes <= MAX_PENDING_BYTES)
                        .ok_or_else(|| {
                            pdu_other_err!("pending EGFX output exceeds memory limit")
                        })?;
                    self.pending.push_back(GraphicsEvent::Frame { updates });
                }
            }
        }
        Ok(responses)
    }
}

impl_as_any!(GraphicsChannel);

impl DvcProcessor for GraphicsChannel {
    /// 沿用上游通道名，服务端和 Drdynvc 无需感知帧边界适配器。
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    /// 让上游按真实 H.264/YUV 能力生成能力通告。
    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.client.start(channel_id)
    }

    /// 逐帧校验并处理，后续坏帧不能吞掉已经完成的帧及其确认。
    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let mut data = Vec::new();
        self.decompressor
            .decompress(payload, &mut data)
            .map_err(|error| decode_err!(error))?;
        let mut offset = 0;
        let mut start = 0;
        let mut boundaries = 0;
        let mut responses = Vec::new();
        while offset < data.len() {
            let Some(header) = data.get(offset..offset + HEADER_SIZE) else {
                return self.defer_failure(responses, pdu_other_err!("truncated EGFX header"));
            };
            let command = u16::from_le_bytes([header[0], header[1]]);
            let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
            let Some(end) = offset
                .checked_add(length)
                .filter(|end| length >= HEADER_SIZE && *end <= data.len())
            else {
                return self.defer_failure(responses, pdu_other_err!("invalid EGFX PDU length"));
            };
            if command == 0x0001
                && let Err(error) = self.validate_codec(&data[offset..end])
            {
                return self.defer_failure(responses, error);
            }
            if command == END_FRAME || command == RESET_GRAPHICS {
                boundaries += 1;
                if boundaries > MAX_PENDING_FRAMES {
                    return self.defer_failure(
                        responses,
                        pdu_other_err!("too many EGFX frame boundaries"),
                    );
                }
                match self.process_group(channel_id, &data[start..end]) {
                    Ok(group_responses) => responses.extend(group_responses),
                    Err(error) => return self.defer_failure(responses, error),
                }
                start = end;
            }
            offset = end;
        }
        if start < data.len() {
            match self.process_group(channel_id, &data[start..]) {
                Ok(group_responses) => responses.extend(group_responses),
                Err(error) => return self.defer_failure(responses, error),
            }
        }
        Ok(responses)
    }

    /// 上游关闭时结束旧图形流；工厂会为服务端重开通道创建新的处理器。
    fn close(&mut self, channel_id: u32) {
        self.client.close(channel_id);
    }
}

impl DvcClientProcessor for GraphicsChannel {}
