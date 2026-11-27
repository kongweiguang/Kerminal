//! 将格式确认与拖放目标绑定，避免旧 ACK 或超时触发远端粘贴。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{RdpInputCommand, RdpMouseButton, RdpScancodeKind},
};

const MAX_ANNOUNCEMENTS: usize = 64;
const DROP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
struct Announcement {
    generation: u64,
    target: Option<(u16, u16)>,
}

struct PendingDrop {
    generation: u64,
    target: (u16, u16),
    deadline: Instant,
}

/// 所有格式通告都按顺序登记，才能把无代次的服务端 ACK 对应到正确请求。
#[derive(Default)]
pub struct ClipboardDropTracker {
    announcements: VecDeque<Announcement>,
    pending: Option<PendingDrop>,
}

/// 只在对应通告被接受且仍为当前剪贴板时生成远端输入。
pub enum DropAcknowledgement {
    None,
    Paste(Vec<RdpInputCommand>),
    Rejected,
    TimedOut,
}

impl ClipboardDropTracker {
    /// 先限制未确认通告数量；新的拖放会使旧拖放失效但不破坏 ACK 顺序。
    pub fn announced(
        &mut self,
        generation: u64,
        target: Option<(u16, u16)>,
        now: Instant,
    ) -> AppResult<()> {
        if self.announcements.len() >= MAX_ANNOUNCEMENTS {
            return Err(AppError::conflict("RDP 剪贴板待确认通告过多"));
        }
        if let Some(target) = target {
            self.pending = Some(PendingDrop {
                generation,
                target,
                deadline: now + DROP_TIMEOUT,
            });
        }
        self.announcements
            .push_back(Announcement { generation, target });
        Ok(())
    }

    /// ACK 没有代次字段，因此必须消费完整 FIFO，旧通告不能触发新拖放。
    pub fn acknowledge(
        &mut self,
        ok: bool,
        current_generation: u64,
        now: Instant,
    ) -> DropAcknowledgement {
        let Some(announcement) = self.announcements.pop_front() else {
            return DropAcknowledgement::None;
        };
        let Some(target) = announcement.target else {
            return DropAcknowledgement::None;
        };
        let matches = self.pending.as_ref().is_some_and(|pending| {
            pending.generation == announcement.generation && pending.target == target
        });
        if !matches {
            return DropAcknowledgement::None;
        }
        if current_generation != announcement.generation {
            self.pending = None;
            return DropAcknowledgement::None;
        }
        let Some(pending) = self.pending.take() else {
            return DropAcknowledgement::None;
        };
        if now >= pending.deadline {
            return DropAcknowledgement::TimedOut;
        }
        if !ok {
            return DropAcknowledgement::Rejected;
        }
        DropAcknowledgement::Paste(drop_inputs(target.0, target.1))
    }

    /// 文件列表必须等前面的通告完成，避免旧 FAIL 清除新文件快照。
    pub fn has_unacknowledged(&self) -> bool {
        !self.announcements.is_empty()
    }

    /// 超时只清除目标，保留 ACK FIFO 以防迟到响应误匹配后续通告。
    pub fn expire(&mut self, now: Instant) -> bool {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| now >= pending.deadline)
        {
            self.pending = None;
            true
        } else {
            false
        }
    }

    /// 用户更换剪贴板、断开或重激活时使旧目标失效，不发送任何粘贴输入。
    pub fn cancel(&mut self) -> bool {
        self.pending.take().is_some()
    }

    /// 通道重建后旧 ACK 已失去意义，避免它们占据有界队列。
    pub fn reset(&mut self) -> bool {
        let cancelled = self.pending.take().is_some();
        self.announcements.clear();
        cancelled
    }
}

/// 鼠标定位与左右键释放后再发送普通扫描码，目标由 Explorer 原生处理粘贴。
fn drop_inputs(x: u16, y: u16) -> Vec<RdpInputCommand> {
    vec![
        RdpInputCommand::MouseMove { x, y },
        RdpInputCommand::MouseButton {
            button: RdpMouseButton::Left,
            pressed: true,
            x,
            y,
        },
        RdpInputCommand::MouseButton {
            button: RdpMouseButton::Left,
            pressed: false,
            x,
            y,
        },
        RdpInputCommand::KeyScancode {
            scancode: 0x1d,
            kind: RdpScancodeKind::Normal,
            pressed: true,
        },
        RdpInputCommand::KeyScancode {
            scancode: 0x2f,
            kind: RdpScancodeKind::Normal,
            pressed: true,
        },
        RdpInputCommand::KeyScancode {
            scancode: 0x2f,
            kind: RdpScancodeKind::Normal,
            pressed: false,
        },
        RdpInputCommand::KeyScancode {
            scancode: 0x1d,
            kind: RdpScancodeKind::Normal,
            pressed: false,
        },
    ]
}
