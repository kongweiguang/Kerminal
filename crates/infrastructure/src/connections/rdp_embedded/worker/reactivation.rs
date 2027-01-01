//! A sequence of actions to take when the RDP screen size changes.
//!
//! @author kongweiguang

use ironrdp_connector::{Sequence, connection_activation::ConnectionActivationState};
use ironrdp_core::WriteBuf;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_session::image::DecodedImage;
use ironrdp_tokio::single_sequence_step;
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{RdpSessionEvent, RdpSessionPhase},
};
use tokio_util::sync::CancellationToken;

use super::{ActiveConnection, CONNECT_TIMEOUT, supports_fast_input};
use crate::connections::rdp_embedded::{diagnostics::map_connector_error, events::EventHub};

impl ActiveConnection {
    /// Negotiate new dimensions based on the upstream activation sequence. During this process, old frames will be retained, and BGRA tiles will continue to be generated.
    pub(super) async fn reactivate(
        &mut self,
        open_cancel: &CancellationToken,
        close: &CancellationToken,
        events: &EventHub,
    ) -> AppResult<()> {
        events.publish(RdpSessionEvent::PhaseChanged {
            phase: RdpSessionPhase::Reconnecting,
            detail: None,
        })?;
        let mut sequence = self.activation.create();
        let mut buffer = WriteBuf::new();
        let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
        while !sequence.state().is_terminal() {
            tokio::select! {
                biased;
                _ = close.cancelled() => return Err(AppError::cancelled("RDP 会话关闭")),
                _ = open_cancel.cancelled() => return Err(AppError::cancelled("RDP 会话已取消")),
                _ = tokio::time::sleep_until(deadline) => return Err(AppError::timeout("RDP 重新激活")),
                result = single_sequence_step(&mut self.framed, &mut sequence, &mut buffer) => result.map_err(|error| map_connector_error(error, "RDP 重新激活失败"))?,
            }
        }
        let ConnectionActivationState::Finalized {
            desktop_size,
            share_id,
            input_flags,
            static_channel_chunk_size,
            enable_server_pointer,
            pointer_software_rendering,
            window_support_level,
            ..
        } = sequence.connection_activation_state()
        else {
            return Err(AppError::capability_not_supported("RDP server redirection"));
        };
        // First, verify and allocate frame buffers with size limits. It’s important to prevent situations where unlimited decoding of images occurs due to the absence of size constraints.
        self.presentation
            .reactivate(desktop_size.width, desktop_size.height)?;
        let image = DecodedImage::new(PixelFormat::BgrA32, desktop_size.width, desktop_size.height);
        if !self.stage.reactivate(
            self.activation.io_channel_id(),
            self.activation.user_channel_id(),
            share_id,
            enable_server_pointer,
            pointer_software_rendering,
            static_channel_chunk_size,
        ) {
            return Err(AppError::invalid("RDP 重新激活通道尺寸无效"));
        }
        self.stage.set_window_support_level(window_support_level);
        self.image = image;
        self.reconnecting = true;
        self.fast_input = supports_fast_input(input_flags);
        Ok(())
    }
}
