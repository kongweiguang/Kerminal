//! Generation and single-flight coordination for debounced settings saving; holds no UI or application services.
//!
//! @author kongweiguang

/// Identity of a started settings write, rejecting late receipts from pre-reload tasks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SettingsSaveTicket {
    request_id: u64,
    edit_generation: u64,
}

/// Outcome of a debounce expiry or explicit flush request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingsSaveRequest {
    Started(SettingsSaveTicket),
    Queued,
    Stale,
}

/// Discard stale debounce tasks with monotonic generations and serialize reuse of the same CAS revision with a single-flight ticket.
#[derive(Debug, Default)]
pub(super) struct SettingsAutosaveState {
    edit_generation: u64,
    request_generation: u64,
    in_flight: Option<SettingsSaveTicket>,
    queued_generation: Option<u64>,
    /// The editing generation still holding the debounce timer; cleared once a manual save takes over the same generation.
    debounce_generation: Option<u64>,
}

impl SettingsAutosaveState {
    /// Each effective edit advances the generation and invalidates old timers and queued requests, while registering a new debounce timer for this edit.
    pub(super) fn edited(&mut self) -> u64 {
        self.edit_generation = next_generation(self.edit_generation);
        self.queued_generation = None;
        self.debounce_generation = Some(self.edit_generation);
        self.edit_generation
    }

    /// Return the current editing generation for manual saves and immediate flush on close.
    pub(super) const fn current_generation(&self) -> u64 {
        self.edit_generation
    }

    /// Only accept timers from the most recent edit not yet taken over by a manual save; after fast failure or reload, old tasks never submit drafts.
    pub(super) fn is_current(&self, generation: u64) -> bool {
        self.edit_generation == generation && self.debounce_generation == Some(generation)
    }

    /// Invalidate stale debounce requests after watcher or unknown-outcome read-backs; safely-confirmed dirty drafts may continue saving immediately with a new generation.
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_pending(&mut self) {
        self.edit_generation = next_generation(self.edit_generation);
        self.queued_generation = None;
        self.debounce_generation = None;
    }

    /// Only one CAS request is allowed at a time; newer edits expiring during a save only queue the latest generation.
    /// When a manual save takes over the current generation, clear its debounce timer so a known failure is not silently retried by the timer.
    pub(super) fn request_save(&mut self, generation: u64) -> SettingsSaveRequest {
        if generation != self.edit_generation {
            return SettingsSaveRequest::Stale;
        }
        if self.debounce_generation == Some(generation) {
            self.debounce_generation = None;
        }
        if let Some(active) = self.in_flight {
            if active.edit_generation != generation {
                self.queued_generation = Some(generation);
            }
            return SettingsSaveRequest::Queued;
        }

        self.request_generation = next_generation(self.request_generation);
        let ticket = SettingsSaveTicket {
            request_id: self.request_generation,
            edit_generation: generation,
        };
        self.in_flight = Some(ticket);
        SettingsSaveRequest::Started(ticket)
    }

    /// Confirm the receipt still belongs to the current request, avoiding an old response completing a newer save round.
    pub(super) fn is_active(&self, ticket: SettingsSaveTicket) -> bool {
        self.in_flight == Some(ticket)
    }

    /// After finishing the current request, only release the latest queued edit that has expired; conflicts or unknown outcomes may close continued writing.
    pub(super) fn finish_save(
        &mut self,
        ticket: SettingsSaveTicket,
        allow_follow_up: bool,
    ) -> Option<u64> {
        if !self.is_active(ticket) {
            return None;
        }
        self.in_flight = None;
        let queued = self.queued_generation.take();
        if allow_follow_up
            && queued.is_some_and(|generation| {
                generation == self.edit_generation && generation != ticket.edit_generation
            })
        {
            queued
        } else {
            None
        }
    }

    /// Release the reserved ticket when the draft state refuses to start saving, avoiding the coordinator being stuck in the single-flight state forever.
    pub(super) fn cancel_save(&mut self, ticket: SettingsSaveTicket) {
        if self.is_active(ticket) {
            self.in_flight = None;
            self.queued_generation = None;
        }
    }

    /// Invalidate old tasks after new configuration installation; keep the request sequence so a late receipt cannot coincide with a new request identity.
    pub(super) fn reset(&mut self) {
        self.edit_generation = next_generation(self.edit_generation);
        self.debounce_generation = None;
        self.in_flight = None;
        self.queued_generation = None;
    }
}

/// Generations start at 1 and never return to the sentinel 0, distinguishing the default state from effective edits.
fn next_generation(current: u64) -> u64 {
    current.wrapping_add(1).max(1)
}

#[cfg(test)]
#[path = "../../../../tests/unit/preferences_settings_autosave.rs"]
mod tests;
