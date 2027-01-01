//! Bind the format confirmation with the drag-and-drop target to avoid triggering remote pasting due to old ACKs or timeouts.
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

/// All format notifications must be registered in order, so that the ACK from servers without a specific generation can be correctly associated with the appropriate requests.
#[derive(Default)]
pub struct ClipboardDropTracker {
    announcements: VecDeque<Announcement>,
    pending: Option<PendingDrop>,
}

/// The remote input is generated only when the corresponding announcement is accepted and still active in the current clipboard.
pub enum DropAcknowledgement {
    None,
    Paste(Vec<RdpInputCommand>),
    Rejected,
    TimedOut,
}

impl ClipboardDropTracker {
    /// First, limit the number of unacknowledged notifications. New drag-and-drop operations will invalidate existing ones, but won’t disrupt the sequence of acknowledgments.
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

    /// Since the ACK does not have a generation field, it is necessary to consume the entire FIFO. Old notifications cannot trigger new drag-and-drop operations.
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

    /// The file list must wait for the previous announcements to complete, to avoid clearing new file snapshots due to old failures.
    pub fn has_unacknowledged(&self) -> bool {
        !self.announcements.is_empty()
    }

    /// The timeout only clears the target, while keeping the ACK FIFO to prevent mismatches of late responses with subsequent notifications.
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

    /// When a user changes the clipboard, disconnects or reactivates it, the old target becomes invalid, and no data is sent.
    pub fn cancel(&mut self) -> bool {
        self.pending.take().is_some()
    }

    /// After channel reconstruction, the old ACKs become meaningless, so they should be avoided from occupying the bounded queue.
    pub fn reset(&mut self) -> bool {
        let cancelled = self.pending.take().is_some();
        self.announcements.clear();
        cancelled
    }
}

/// After positioning the mouse and releasing the left button, send a regular scanning code. The target will be processed by Explorer’s native functionality.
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
