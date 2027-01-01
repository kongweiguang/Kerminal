//! Submit the entire batch of images to the session event, and maintain a limited silent window for the old bitmap stream.
//!
//! @author kongweiguang

use std::time::Duration;

use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_session::image::DecodedImage;
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{RdpSessionEvent, RdpSessionPhase},
};
use tokio::time::Instant;

use super::{
    egfx::GraphicsEvent,
    events::EventHub,
    framebuffer::{TILE_SIZE, TileFramebuffer},
};

const LEGACY_QUIET: Duration = Duration::from_millis(6);
const LEGACY_MAX_WAIT: Duration = Duration::from_millis(32);

/// Ensure that the pixels, dimensions, and generation remain within the same session. When resetting, there should be no notification to clear old frames from the view.
pub(super) struct FramePresentation {
    framebuffer: TileFramebuffer,
    size: (u16, u16),
    pending_resize: Option<(u16, u16)>,
    first_frame: bool,
    generation: u64,
    legacy_pending: Option<(Instant, Instant)>,
}

impl FramePresentation {
    /// Both the initial screen and the reconnection screen must be displayed only after a complete batch has been completed.
    pub(super) fn new(width: u16, height: u16) -> AppResult<Self> {
        Ok(Self {
            framebuffer: TileFramebuffer::new(width, height)?,
            size: (width, height),
            pending_resize: Some((width, height)),
            first_frame: false,
            generation: 0,
            legacy_pending: None,
        })
    }

    /// Only those who have already submitted the first frame are allowed to submit new entries. This prevents the use of pre-negotiated sizes to pretend to be visible images.
    pub(super) fn is_ready(&self) -> bool {
        self.first_frame
    }

    /// Reactivates the old images retained by the observer. Only the producer buffer is replaced, and the system waits for the next frame to be available.
    pub(super) fn reactivate(&mut self, width: u16, height: u16) -> AppResult<()> {
        self.reset(width, height)?;
        self.first_frame = false;
        Ok(())
    }

    /// The size changes are temporarily stored after the allocation is completed. The observer will only switch to the next full frame when that frame is available.
    fn reset(&mut self, width: u16, height: u16) -> AppResult<()> {
        let framebuffer = TileFramebuffer::new(width, height)?;
        self.framebuffer = framebuffer;
        self.size = (width, height);
        self.pending_resize = Some((width, height));
        self.legacy_pending = None;
        Ok(())
    }

    /// The old protocol may send the screen strip line by line. Continuous updates can extend the silence period, but this cannot exceed the total waiting time limit.
    pub(super) fn legacy_update(
        &mut self,
        image: &DecodedImage,
        rect: InclusiveRectangle,
        now: Instant,
    ) -> AppResult<()> {
        self.framebuffer.update_decoded(image, rect)?;
        match &mut self.legacy_pending {
            Some((_, last)) => *last = now,
            None => self.legacy_pending = Some((now, now)),
        }
        Ok(())
    }

    /// By setting a maximum waiting time, continuous frames without clear markers will not be retained indefinitely.
    pub(super) fn legacy_deadline(&self) -> Option<Instant> {
        self.legacy_pending
            .map(|(first, last)| (first + LEGACY_MAX_WAIT).min(last + LEGACY_QUIET))
    }

    /// Only one batch of tiles will be released when the silence period or total waiting time expires. The return value indicates that interaction is now possible for the first time.
    pub(super) fn flush_legacy(&mut self, events: &EventHub, now: Instant) -> AppResult<bool> {
        if self.legacy_deadline().is_none_or(|deadline| now < deadline) {
            return Ok(false);
        }
        self.legacy_pending = None;
        self.commit(events)
    }

    /// Only the entire synthesized areas are copied to EndFrame, and then submitted together. The size settings are reset and saved temporarily before proceeding.
    pub(super) fn graphics_event(
        &mut self,
        event: GraphicsEvent,
        events: &EventHub,
    ) -> AppResult<bool> {
        match event {
            GraphicsEvent::Reset { width, height } => {
                let width =
                    u16::try_from(width).map_err(|_| AppError::invalid("RDP 图形输出宽度无效"))?;
                let height =
                    u16::try_from(height).map_err(|_| AppError::invalid("RDP 图形输出高度无效"))?;
                self.reset(width, height)?;
                Ok(false)
            }
            GraphicsEvent::Frame { updates } => {
                self.legacy_pending = None;
                // After resetting, the empty frames will have no pixels to display. The previous frame that subscribers have already seen will remain intact.
                if updates.is_empty() && self.pending_resize.is_some() {
                    return Ok(false);
                }
                for update in updates {
                    self.framebuffer
                        .update_rgba_region(&update.data, update.region)?;
                }
                self.commit(events)
            }
        }
    }

    /// Dimensions, all dirty blocks, and Connected data are released in sequence. Any complete frame can have its tile events sent only once.
    fn commit(&mut self, events: &EventHub) -> AppResult<bool> {
        let tiles = self.framebuffer.take_dirty_tiles();
        if !tiles.is_empty() {
            self.generation = self
                .generation
                .checked_add(1)
                .ok_or_else(|| AppError::conflict("RDP 画面代次耗尽"))?;
            let resize = self
                .pending_resize
                .take()
                .map(|(width, height)| (width, height, TILE_SIZE));
            events.publish_frame(resize, self.generation, tiles)?;
        }
        let became_connected = !self.first_frame;
        self.first_frame = true;
        if became_connected {
            events.publish(RdpSessionEvent::PhaseChanged {
                phase: RdpSessionPhase::Connected,
                detail: None,
            })?;
        }
        Ok(became_connected)
    }

    /// The dimensions refer to those of the new buffer that need to be submitted. These dimensions can be used for synchronizing image decoding and metadata processing.
    pub(super) fn size(&self) -> (u16, u16) {
        self.size
    }
}
