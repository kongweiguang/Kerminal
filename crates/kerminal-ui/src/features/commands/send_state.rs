//! Normal commands have a single transmission lifecycle, while broadcast operations ensure timely receipt of acknowledgments after target switching occurs.
//!
//! @author kongweiguang

/// The Commands panel allows for the existence of only one type of sending operation at a time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SendOperationKind {
    Command,
    Broadcast,
}

/// Binding the types of messages sent to specific generations may prevent subsequent operations from being completed due to outdated asynchronous notifications.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct SendOperationToken {
    generation: u64,
    pub(super) kind: SendOperationKind,
}

/// Save a unique activity receipt; the panel only needs one token slot to isolate the tasks related to reconnections and session switching.
#[derive(Default)]
pub(super) struct SendOperationState {
    generation: u64,
    pub(super) active: Option<SendOperationToken>,
}

impl SendOperationState {
    /// Reject the second transmission when it’s busy; the unique activity token ensures both the busy status and the ownership of the cancel handle are properly managed.
    ///
    /// @author kongweiguang
    pub(super) fn begin(&mut self, kind: SendOperationKind) -> Option<SendOperationToken> {
        if self.active.is_some() {
            return None;
        }
        self.generation = self.generation.wrapping_add(1).max(1);
        let token = SendOperationToken {
            generation: self.generation,
            kind,
        };
        self.active = Some(token);
        Some(token)
    }

    /// When reconnecting to the same session, the old receipt needs to be discarded. Reconnecting to the same session does not trigger this process; it must wait for the old data to converge before proceeding.
    ///
    /// @author kongweiguang
    pub(super) fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.active = None;
    }

    /// Only the exact activity token can clear the busy status; expired receipts cannot affect new tokens or newly canceled handles.
    ///
    /// @author kongweiguang
    pub(super) fn finish(&mut self, token: SendOperationToken) -> bool {
        if self.active != Some(token) {
            return false;
        }
        self.active = None;
        true
    }
}
