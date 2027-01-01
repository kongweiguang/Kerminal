//! Asynchronous request generation, gate, and cancelable status slots are used to eliminate the risk of manual `*_generation` writing and expired callback overrides in each functional module.
//!
//! Design constraints:
//! - Each new request will increment the generation number and cancel the previous `CancellationToken`;
//! - Retain the last readable result (`value`) during the refresh process to avoid displacement of the layout due to loading of placeholders.
//! - Late responses must be verified by generation CAS. Successful, failed, or canceled requests will all be silently discarded.
//!
//! @author kongweiguang

use gpui_kit::SharedString;
use tokio_util::sync::CancellationToken;

/// The ticket issued for a single asynchronous request, carrying the generation number at the time of the request initiation and the cancel token.
///
/// After the asynchronous callback returns to the UI thread, it is necessary to return the ticket
/// to `RequestGate` or `AsyncSlot` for verification. This ensures that only `token.is_cancelled()`
/// is checked, thereby avoiding missing windows that have been canceled but have been replaced by
/// new requests.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub(crate) struct RequestTicket {
    generation: u64,
    token: CancellationToken,
}

impl RequestTicket {
    /// Read the generation associated with this ticket.
    ///
    /// @author kongweiguang
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Borrow a cancel token for asynchronous task monitoring in the background.
    ///
    /// @author kongweiguang
    pub(crate) fn cancellation(&self) -> &CancellationToken {
        &self.token
    }

    /// Cancel the cloning token to initiate asynchronous tasks with `tokio` or `ApplicationTaskExecutor`.
    ///
    /// @author kongweiguang
    pub(crate) fn clone_token(&self) -> CancellationToken {
        self.token.clone()
    }

    /// Determine whether this ticket has been canceled by a new request or explicitly terminated.
    ///
    /// @author kongweiguang
    pub(crate) fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Determine whether this ticket still matches the current generation of the specified gate.
    ///
    /// @author kongweiguang
    pub(crate) fn is_current(&self, gate: &RequestGate) -> bool {
        gate.matches(self.generation) && !self.token.is_cancelled()
    }
}

/// Only manages the lightweight gate of the request generation CAS and `CancellationToken`, suitable for write operations or command streams that do not store a single snapshot value.
///
/// When the object is destroyed, the in-transit tokens are automatically canceled to prevent background requests from continuing to perform meaningless operations after the host entity is terminated.
///
/// @author kongweiguang
#[derive(Debug, Default)]
pub(crate) struct RequestGate {
    generation: u64,
    active_token: Option<CancellationToken>,
}

impl RequestGate {
    /// Create an idle gate that has not yet received any requests.
    ///
    /// @author kongweiguang
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Initiate a new request: Immediately cancel the old token and advance to the next generation (skip `0` sentinel value to avoid collision with the default uninitialized generation).
    ///
    /// @author kongweiguang
    pub(crate) fn begin(&mut self) -> RequestTicket {
        if let Some(previous) = self.active_token.take() {
            previous.cancel();
        }
        let next = self.generation.wrapping_add(1);
        self.generation = if next == 0 { 1 } else { next };
        let token = CancellationToken::new();
        self.active_token = Some(token.clone());
        RequestTicket {
            generation: self.generation,
            token,
        }
    }

    /// Explicitly cancel the ongoing request and advance the generation, ensuring that even if callbacks for results obtained before cancellation are triggered, they will be rejected.
    ///
    /// @author kongweiguang
    pub(crate) fn cancel(&mut self) {
        if let Some(previous) = self.active_token.take() {
            previous.cancel();
        }
        let next = self.generation.wrapping_add(1);
        self.generation = if next == 0 { 1 } else { next };
    }

    /// Verify whether the given generation is currently active; generations that are not initialized `0` will always return `false`.
    ///
    /// @author kongweiguang
    pub(crate) fn matches(&self, generation: u64) -> bool {
        generation != 0 && self.generation == generation
    }

    /// Verifies whether the ticket is still in an active, unconsumed state. Tickets that have already been processed or released should not be submitted again.
    ///
    /// @author kongweiguang
    pub(crate) fn accepts(&self, ticket: &RequestTicket) -> bool {
        self.active_token.is_some() && ticket.is_current(self)
    }

    /// Release the current active token when it is still valid, to avoid keeping the token reference indefinitely after the operation is completed.
    ///
    /// @author kongweiguang
    fn release_if_current(&mut self, ticket: &RequestTicket) -> bool {
        if !self.accepts(ticket) {
            return false;
        }
        self.active_token = None;
        true
    }

    /// Read the latest generation.
    ///
    /// @author kongweiguang
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Is there any active request token that has not been canceled yet?
    ///
    /// @author kongweiguang
    pub(crate) fn has_active(&self) -> bool {
        self.active_token
            .as_ref()
            .is_some_and(|token| !token.is_cancelled())
    }
}

impl Drop for RequestGate {
    /// The cancel action is triggered immediately when the host entity or status slot is released, ensuring that background tasks can exit as soon as possible.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if let Some(token) = self.active_token.take() {
            token.cancel();
        }
    }
}

/// Carries the generation of gate, busy status, error messages, and a common asynchronous state slot for the last readable results.
///
/// Follow the debounce contract of `design.md`: When `begin()` is refreshed, existing `value` will
/// never be cleared. The caller uses `is_initial_loading()` to render the placeholder only when
/// there is no data for the first time. During the refresh phase, a local icon can be used instead.
///
/// @author kongweiguang
#[derive(Debug)]
pub(crate) struct AsyncSlot<T> {
    gate: RequestGate,
    value: Option<T>,
    busy: bool,
    error: Option<SharedString>,
    last_succeeded_generation: Option<u64>,
}

impl<T> Default for AsyncSlot<T> {
    /// It’s possible to create an empty state slot without using `T: Default`, thereby reducing the impact of generic constraints.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self::new()
    }
}

impl<T> AsyncSlot<T> {
    /// Create an idle slot that hasn’t been allocated any data yet.
    ///
    /// @author kongweiguang
    pub(crate) fn new() -> Self {
        Self {
            gate: RequestGate::new(),
            value: None,
            busy: false,
            error: None,
            last_succeeded_generation: None,
        }
    }

    /// Create a state slot using the existing initial snapshot. This is suitable for views that are preheated from local indexes or caches.
    ///
    /// @author kongweiguang
    pub(crate) fn with_value(value: T) -> Self {
        Self {
            gate: RequestGate::new(),
            value: Some(value),
            busy: false,
            error: None,
            last_succeeded_generation: None,
        }
    }

    /// Start a new load or refresh: Cancel the old request, clear the previous errors, and keep the old `value` readable.
    ///
    /// @author kongweiguang
    pub(crate) fn begin(&mut self) -> RequestTicket {
        self.busy = true;
        self.error = None;
        self.gate.begin()
    }

    /// Submission succeeded. If the ticket has expired, it will be discarded, and `false` will be returned.
    ///
    /// @author kongweiguang
    pub(crate) fn finish_ok(&mut self, ticket: &RequestTicket, value: T) -> bool {
        if !self.gate.release_if_current(ticket) {
            return false;
        }
        self.value = Some(value);
        self.busy = false;
        self.error = None;
        self.last_succeeded_generation = Some(ticket.generation);
        true
    }

    /// Submission failed. The previous readable results are retained. If the ticket has expired, it will be discarded, and `false` will be returned as an error message.
    ///
    /// @author kongweiguang
    pub(crate) fn finish_err(
        &mut self,
        ticket: &RequestTicket,
        error: impl Into<SharedString>,
    ) -> bool {
        if !self.gate.release_if_current(ticket) {
            return false;
        }
        self.busy = false;
        self.error = Some(error.into());
        true
    }

    /// Confirm that the current request has been canceled. Do not treat a normal cancel render as an error message, and retain any readable results that have already been obtained.
    ///
    /// Only checks for consistency between generations (allows the caller to directly cancel
    /// `ticket.clone_token()` and then write back `finish_cancelled`). This prevents false
    /// judgments of expiration when the token is already set, causing `busy` to remain stuck
    /// permanently. New requests or those with `cancel()` will still be rejected.
    ///
    /// @author kongweiguang
    pub(crate) fn finish_cancelled(&mut self, ticket: &RequestTicket) -> bool {
        if self.gate.active_token.is_none() || !self.gate.matches(ticket.generation()) {
            return false;
        }
        self.gate.active_token = None;
        self.busy = false;
        true
    }

    /// Cancel the currently in-transit request and exit the busy state, while retaining any existing readable results.
    ///
    /// @author kongweiguang
    pub(crate) fn cancel(&mut self) {
        self.gate.cancel();
        self.busy = false;
    }

    /// Completely clear the data, cancel any errors, and terminate ongoing requests. This is useful when switching target objects or logging out of a session.
    ///
    /// @author kongweiguang
    pub(crate) fn clear(&mut self) {
        self.gate.cancel();
        self.value = None;
        self.busy = false;
        self.error = None;
        self.last_succeeded_generation = None;
    }

    /// Update the current value locally without advancing the generation of in-transit requests. This is used for synchronous editing or optimistic projection.
    ///
    /// @author kongweiguang
    pub(crate) fn set_value_local(&mut self, value: T) {
        self.value = Some(value);
    }

    /// Only error messages are updated or cleared. This function is useful for external validation purposes.
    ///
    /// @author kongweiguang
    pub(crate) fn set_error(&mut self, error: Option<SharedString>) {
        self.error = error;
    }

    /// Read the currently retained data snapshot.
    ///
    /// @author kongweiguang
    pub(crate) fn value(&self) -> Option<&T> {
        self.value.as_ref()
    }

    /// It borrows the current data snapshot for local in-place updates, avoiding the need for a full clone.
    ///
    /// @author kongweiguang
    pub(crate) fn value_mut(&mut self) -> Option<&mut T> {
        self.value.as_mut()
    }

    /// Are there any asynchronous requests that have not been completed yet?
    ///
    /// @author kongweiguang
    pub(crate) fn is_busy(&self) -> bool {
        self.busy
    }

    /// The loading state when there is no readable data for the first time; only this state allows the display of placeholders.
    ///
    /// @author kongweiguang
    pub(crate) fn is_initial_loading(&self) -> bool {
        self.busy && self.value.is_none()
    }

    /// In the background, when there is readable data available, the interface should remain unchanged, with local busy status indicators displayed appropriately.
    ///
    /// @author kongweiguang
    pub(crate) fn is_refreshing(&self) -> bool {
        self.busy && self.value.is_some()
    }

    /// Read the error messages related to the most recently accepted requests.
    ///
    /// @author kongweiguang
    pub(crate) fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    /// Has the result been submitted at least once successfully?
    ///
    /// @author kongweiguang
    pub(crate) fn has_succeeded(&self) -> bool {
        self.last_succeeded_generation.is_some()
    }

    /// Read the current generation of the internal gate.
    ///
    /// @author kongweiguang
    pub(crate) fn generation(&self) -> u64 {
        self.gate.generation()
    }

    /// Verify whether the given generation still matches the current state slot.
    ///
    /// @author kongweiguang
    pub(crate) fn matches(&self, generation: u64) -> bool {
        self.gate.matches(generation)
    }

    /// Read-only borrowing of underlying requests through the gate.
    ///
    /// @author kongweiguang
    pub(crate) fn gate(&self) -> &RequestGate {
        &self.gate
    }
}

#[cfg(test)]
#[path = "../../tests/unit/primitives_async_slot.rs"]
mod tests;
