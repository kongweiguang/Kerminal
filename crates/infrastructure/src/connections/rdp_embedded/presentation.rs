//! 将完整画面批次提交给会话事件，并为旧位图流维护有限静默窗口。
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

/// 保持像素、尺寸与代次属于同一个会话，重置时不提前通知视图清除旧帧。
pub(super) struct FramePresentation {
    framebuffer: TileFramebuffer,
    size: (u16, u16),
    pending_resize: Option<(u16, u16)>,
    first_frame: bool,
    generation: u64,
    legacy_pending: Option<(Instant, Instant)>,
}

impl FramePresentation {
    /// 首次画面和重连画面都必须等到真正的完整批次才向观察者发布。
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

    /// 只有提交过首帧才允许输入，避免用已协商尺寸冒充可见画面。
    pub(super) fn is_ready(&self) -> bool {
        self.first_frame
    }

    /// 重激活保留观察者的旧图像，只替换生产者缓冲并等待新首帧。
    pub(super) fn reactivate(&mut self, width: u16, height: u16) -> AppResult<()> {
        self.reset(width, height)?;
        self.first_frame = false;
        Ok(())
    }

    /// 在成功分配后暂存尺寸变化；直到下一完整帧才使观察者切换画布。
    fn reset(&mut self, width: u16, height: u16) -> AppResult<()> {
        let framebuffer = TileFramebuffer::new(width, height)?;
        self.framebuffer = framebuffer;
        self.size = (width, height);
        self.pending_resize = Some((width, height));
        self.legacy_pending = None;
        Ok(())
    }

    /// 旧协议可能逐条发送屏幕条带；持续更新延长静默期但不能超过总等待上限。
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

    /// 固定总等待上限使没有明确帧标记的连续画面不会无限滞留。
    pub(super) fn legacy_deadline(&self) -> Option<Instant> {
        self.legacy_pending
            .map(|(first, last)| (first + LEGACY_MAX_WAIT).min(last + LEGACY_QUIET))
    }

    /// 静默期或总等待到期时只发布一批瓦片；返回值表示首次变为可交互。
    pub(super) fn flush_legacy(&mut self, events: &EventHub, now: Instant) -> AppResult<bool> {
        if self.legacy_deadline().is_none_or(|deadline| now < deadline) {
            return Ok(false);
        }
        self.legacy_pending = None;
        self.commit(events)
    }

    /// 仅在 EndFrame 复制所有已合成区域并统一提交；尺寸重置先暂存。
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
                // 重置后空帧没有可显示像素，继续保留订阅者已经看到的上一帧。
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

    /// 尺寸、全部脏块及 Connected 按顺序发布，任何完整帧最多发送一次瓦片事件。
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

    /// 尺寸属于待提交的新缓冲，可用于同步协议解码图像和元数据。
    pub(super) fn size(&self) -> (u16, u16) {
        self.size
    }
}
