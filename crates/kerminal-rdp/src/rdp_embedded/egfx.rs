//! EGFX dynamically processes channels and extracts upstream synthesis results frame by frame.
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

// A single network message may contain multiple complete frames. This helps to limit the number of pixels that remain unprocessed by the actor, thereby avoiding excessive memory usage from the remote side.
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

/// The state of the decoder is reused across different channels. Even after the channel is closed,
/// previous decoding failures can still be identified. In non-Windows environments, this is
/// integrated by `#[path]` and tested directly by `rdp_embedded_egfx`; `lib --test` targets are not
/// referenced.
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

/// It’s important to maintain a proper order when resetting the output and handling each EndFrame. This ensures that adjacent frames from the same DVC message aren’t mixed together.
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
    /// Resets and frame completion are handed over to the channel adapter in accordance with the protocol sequence; the actual size release is postponed until the complete first frame is received.
    fn on_reset_graphics(&mut self, width: u32, height: u32) {
        let _ = self.0.send(Signal::Reset(width, height));
    }

    /// When the callback occurs, the synthesizer has already submitted the data, but it is still held by the client. The adapter will retrieve this data after the current PDU is returned.
    fn on_frame_complete(&mut self, _frame_id: u32) {
        let _ = self.0.send(Signal::Frame);
    }
}

/// When the channel is closed and then reopened, the initialized system decoder is reused, avoiding the need to wait for COM to start on the Tokio thread.
struct DecoderLease(SharedDecoder);

impl H264Decoder for DecoderLease {
    /// The decoder is exclusive to the current session. When lock poisoning occurs, a failure to decode will be explicitly reported.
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

    /// AVC444 requires actual YUV data. It is not possible to falsely report that the RGBA format supports dual-view synthesis.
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

    /// It depends on the actual capabilities of the underlying decoder to decide whether to notify the server about AVC444 or not.
    fn supports_yuv420(&self) -> bool {
        self.0
            .lock()
            .is_ok_and(|state| state.usable && state.decoder.supports_yuv420())
    }

    /// When the decoder encounters an error and the channel is reopened, it is prohibited from continuing to announce the invalid AVC capabilities.
    fn wait_until_ready(&mut self) -> bool {
        self.0
            .lock()
            .is_ok_and(|mut state| state.usable && state.decoder.wait_until_ready())
    }

    /// The reset only applies to the decoder in this session, to prevent new streams from referencing the old channel’s H.264 state.
    fn reset(&mut self) {
        match self.0.lock() {
            Ok(mut state) if state.usable => state.decoder.reset(),
            Ok(_) => {}
            Err(_) => tracing::warn!("RDP H.264 解码器重置失败"),
        }
    }
}

/// The initialized handle is owned by the session. Even after the handshake is canceled, it is still necessary to wait for the blocking task to finish. It cannot be declared as reclaimed in advance.
#[derive(Default)]
pub(super) struct DecoderInitialization {
    #[cfg(windows)]
    task: Option<
        tokio::task::JoinHandle<DecoderResult<ironrdp_egfx_native::MediaFoundationH264Decoder>>,
    >,
}

impl DecoderInitialization {
    /// The system decoder automatically manages COM/MF threads. The time required for initialization does not involve any resources from Tokio’s worker threads.
    #[cfg(windows)]
    pub(super) fn start(&mut self) {
        use ironrdp_egfx_native::{MediaFoundationH264Decoder, YuvMatrix};
        self.task = Some(tokio::task::spawn_blocking(|| {
            MediaFoundationH264Decoder::new(YuvMatrix::Bt709Full)
        }));
    }

    /// In non-Windows environments, no system threads are created, allowing upstream components to only notify about those capabilities that do not require AVC.
    #[cfg(not(windows))]
    pub(super) fn start(&mut self) {}

    /// The JoinHandle waits for the borrow to be canceled; even after cancellation, the handle can still be waited for during the session cleanup phase.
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

    /// For systems that aren’t based on Windows operating systems, there’s no need to wait for platform resources to be available.
    #[cfg(not(windows))]
    pub(super) async fn finish(&mut self) -> Option<SharedDecoder> {
        None
    }
}

/// Retain the history of ZGFX operations, and extract the results after each EndFrame/ResetGraphics operation.
///
/// In the upstream process, multiple PDUs are combined into a single packet. Since the drain_output
/// does not include frame boundaries, it is necessary to decompress the data using the same version
/// of ZGFX, and then split the data into packets of the correct length. Finally, the uncompressed
/// ZGFX packets are sent back to the original client for processing.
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
    /// Each time the channel is recreated, a new synthesizer and compression history are used. The decoder only reuses the system resources from the same session.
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

    /// The submission of the old bitmap stream will only be stopped after the server has completed the negotiation regarding graphics capabilities.
    pub(super) fn is_active(&self) -> bool {
        self.client.is_active()
    }

    /// After sending a protocol response, the actor retrieves only those frames that have been processed, thereby avoiding the need to retain outdated images across different network segments.
    pub(super) fn take_events(&mut self) -> VecDeque<GraphicsEvent> {
        self.pending_bytes = 0;
        std::mem::take(&mut self.pending)
    }

    /// The frame has been successfully written back and delivered. If the operation fails later, the actor will terminate the connection.
    pub(super) fn take_error(&mut self) -> Option<PduError> {
        self.deferred_error.take()
    }

    /// Do not silently skip unconfigured AVC decoders before the frame boundaries. Otherwise, empty frames will be treated as valid frames.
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

    /// When the current message contains a complete frame, both the receipt and output of that frame are retained. Only in case the next frame fails will the failure be reported.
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

    /// Deliver protocol data group by group, and immediately retrieve the corresponding frames. The callbacks and output queues always follow the same order.
    fn process_group(&mut self, channel_id: u32, bytes: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let dropped = self.client.dropped_updates();
        let responses = self
            .client
            .process(channel_id, &zgfx::wrap_uncompressed(bytes))?;
        // If a decoding error occurs upstream, the corresponding area will be skipped. It is also prohibited to disguise incomplete frames as valid frames.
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
    /// Continue using the same name for the upstream channel. The server and Drdynvc do not need to be aware of the frame boundary adapter.
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    /// Let the upstream party generate capacity reports based on their actual H.264/YUV processing capabilities.
    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.client.start(channel_id)
    }

    /// Check each frame individually and process them properly. Any subsequent corrupted frames should not be allowed to overwrite the completed frames and their corresponding acknowledgments.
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

    /// When the upstream is closed, the old graphic stream ends; the factory will create a new processor to reopen the channel for the server.
    fn close(&mut self, channel_id: u32) {
        self.client.close(channel_id);
    }
}

impl DvcClientProcessor for GraphicsChannel {}
