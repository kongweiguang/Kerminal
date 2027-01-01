//! Unify the reentrancy guard, reuse the native `AlertDialog` mechanism, and enforce generation-level reentrancy guards along with clear object descriptions.
//!
//! Follow `design.md`:
//! - The confirmation button must clearly specify the target and result, such as "Delete Host" or "Overwrite Workspace". Use clear terms like "OK/Yes" instead of vague expressions.
//! - At the same time, multiple confirmation boxes are displayed to prevent consecutive attacks from occurring.
//! - The callback uses the monotonic token CAS and `WeakEntity` guard to prevent old confirmation boxes from being closed prematurely, or new objects from being accidentally deleted.
//!
//! @author kongweiguang

use std::rc::Rc;

use gpui_kit::{
    App, SharedString, WeakEntity, Window,
    component::{WindowExt as _, button::ButtonVariant, dialog::DialogId},
};

type ConfirmSlotAccessor<T> = Rc<dyn Fn(&mut T) -> &mut ConfirmHost>;
type ConfirmActionCallback<T> = Rc<dyn Fn(&mut T, &mut Window, &mut App)>;

/// Confirm the weak reference callback collection in the pop-up window. Reduce the number of parameters and support omitting the cancel callback.
///
/// @author kongweiguang
pub(crate) struct ConfirmCallbacks<T: 'static> {
    host: WeakEntity<T>,
    host_slot: ConfirmSlotAccessor<T>,
    on_confirm: ConfirmActionCallback<T>,
    on_cancel: Option<ConfirmActionCallback<T>>,
}

impl<T: 'static> ConfirmCallbacks<T> {
    /// Bind the host `WeakEntity`, status slot accessor with the main confirmation callback.
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        host: WeakEntity<T>,
        host_slot: impl Fn(&mut T) -> &mut ConfirmHost + 'static,
        on_confirm: impl Fn(&mut T, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            host,
            host_slot: Rc::new(host_slot),
            on_confirm: Rc::new(on_confirm),
            on_cancel: None,
        }
    }

    /// Optional business cleanup callback for canceling registered users.
    ///
    /// @author kongweiguang
    pub(crate) fn on_cancel(
        mut self,
        handler: impl Fn(&mut T, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_cancel = Some(Rc::new(handler));
        self
    }
}

/// Descriptions of requests that require explicit decision-making or handling of risks.
///
/// The fields are kept private and assembled using a chain constructor, to avoid direct dependencies on the internal field layout across modules.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub(crate) struct ConfirmRequest {
    object_key: SharedString,
    title: SharedString,
    description: SharedString,
    confirm_label: SharedString,
    cancel_label: SharedString,
    destructive: bool,
    generation: u64,
}

impl ConfirmRequest {
    /// Create a confirmation request with the default dangerous style (`ButtonVariant::Danger`).
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        title: impl Into<SharedString>,
        description: impl Into<SharedString>,
        confirm_label: impl Into<SharedString>,
    ) -> Self {
        Self {
            object_key: SharedString::default(),
            title: title.into(),
            description: description.into(),
            confirm_label: confirm_label.into(),
            cancel_label: crate::locale::text("取消", "Cancel"),
            destructive: true,
            generation: 0,
        }
    }

    /// The identity key of the target object is bound to this value, which is used for deduplication and troubleshooting duplicate triggers.
    ///
    /// @author kongweiguang
    pub(crate) fn object_key(mut self, key: impl Into<SharedString>) -> Self {
        self.object_key = key.into();
        self
    }

    /// Cancel the text for the cancel button.
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_label(mut self, label: impl Into<SharedString>) -> Self {
        self.cancel_label = label.into();
        self
    }

    /// Determine whether the main control confirmation button should use dangerous semantic colors. The default value is `true`.
    ///
    /// @author kongweiguang
    pub(crate) fn destructive(mut self, destructive: bool) -> Self {
        self.destructive = destructive;
        self
    }

    /// Bind the data generation of the business side, making it easier for the caller to verify that the snapshot is not outdated during the callback process.
    ///
    /// @author kongweiguang
    pub(crate) fn generation(mut self, generation: u64) -> Self {
        self.generation = generation;
        self
    }

    /// Read the identity key of the target object.
    ///
    /// @author kongweiguang
    pub(crate) fn key(&self) -> &SharedString {
        &self.object_key
    }

    /// Read the associated business generation.
    ///
    /// @author kongweiguang
    pub(crate) fn request_generation(&self) -> u64 {
        self.generation
    }

    /// Based on the semantic analysis of risks, the confirmation button has been modified accordingly.
    ///
    /// @author kongweiguang
    pub(crate) fn ok_variant(&self) -> ButtonVariant {
        if self.destructive {
            ButtonVariant::Danger
        } else {
            ButtonVariant::Primary
        }
    }
}

#[derive(Clone, Debug)]
struct ActiveConfirm {
    dialog_id: Option<DialogId>,
    token: u64,
    object_key: SharedString,
}

/// The unique risk operation confirmation coordinator within a single window prevents the accumulation of multiple popovers and interference from expired callback messages.
///
/// @author kongweiguang
#[derive(Debug, Default)]
pub(crate) struct ConfirmHost {
    next_token: u64,
    active: Option<ActiveConfirm>,
}

impl ConfirmHost {
    /// Create an idle coordinator for coordination purposes.
    ///
    /// @author kongweiguang
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Is there any confirmation dialog box that hasn’t been closed yet?
    ///
    /// @author kongweiguang
    pub(crate) fn is_open(&self) -> bool {
        self.active.is_some()
    }

    /// Read the object key associated with the current confirmation box.
    ///
    /// @author kongweiguang
    pub(crate) fn active_key(&self) -> Option<&SharedString> {
        self.active.as_ref().map(|entry| &entry.object_key)
    }

    /// Read the monotonous token contained within the current confirmation box.
    ///
    /// @author kongweiguang
    pub(crate) fn active_token(&self) -> Option<u64> {
        self.active.as_ref().map(|entry| entry.token)
    }

    /// Register a new reentrancy request; if there is already an active confirmation box, reject the reentrancy and return `None`.
    ///
    /// @author kongweiguang
    pub(crate) fn begin_request(&mut self, object_key: SharedString) -> Option<u64> {
        if self.active.is_some() {
            return None;
        }
        let next = self.next_token.wrapping_add(1);
        let token = if next == 0 { 1 } else { next };
        self.next_token = token;
        self.active = Some(ActiveConfirm {
            dialog_id: None,
            token,
            object_key,
        });
        Some(token)
    }

    /// Associated with the already opened native `DialogId` instance (only written when the token still matches the current active context).
    ///
    /// @author kongweiguang
    fn attach_dialog_id(&mut self, token: u64, dialog_id: DialogId) {
        if let Some(entry) = self.active.as_mut()
            && entry.token == token
        {
            entry.dialog_id = Some(dialog_id);
        }
    }

    /// Release the device from active state based on the token’s CAS value. If the token expires or the device is closed multiple times, `false` will be returned as the error code.
    ///
    /// @author kongweiguang
    pub(crate) fn complete_token(&mut self, token: u64) -> bool {
        let matches = self
            .active
            .as_ref()
            .is_some_and(|entry| entry.token == token);
        if matches {
            self.active = None;
        }
        matches
    }

    /// Determine whether the given token is still valid for the current active confirmation box.
    ///
    /// @author kongweiguang
    pub(crate) fn matches_token(&self, token: u64) -> bool {
        self.active
            .as_ref()
            .is_some_and(|entry| entry.token == token)
    }

    /// Open the native `AlertDialog` and bind it to the host `WeakEntity` guard. Ensure that a callback is triggered for safe exit after the host is terminated.
    ///
    /// If there is already a confirmation dialog box open, then `None` will be returned (indicating prevention of consecutive attacks).
    ///
    /// @author kongweiguang
    pub(crate) fn present<T: 'static>(
        &mut self,
        request: ConfirmRequest,
        callbacks: ConfirmCallbacks<T>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<u64> {
        let token = self.begin_request(request.object_key.clone())?;
        let ok_variant = request.ok_variant();
        let title = request.title;
        let description = request.description;
        let confirm_label = request.confirm_label;
        let cancel_label = request.cancel_label;

        let ok_host = callbacks.host.clone();
        let ok_slot = Rc::clone(&callbacks.host_slot);
        let on_confirm = Rc::clone(&callbacks.on_confirm);
        let cancel_host = callbacks.host.clone();
        let cancel_slot = Rc::clone(&callbacks.host_slot);
        let on_cancel = callbacks.on_cancel;
        let close_host = callbacks.host;
        let close_slot = callbacks.host_slot;

        let dialog_id = window.open_alert_dialog(cx, move |alert, _, _| {
            let ok_host = ok_host.clone();
            let ok_slot = Rc::clone(&ok_slot);
            let on_confirm = Rc::clone(&on_confirm);
            let cancel_host = cancel_host.clone();
            let cancel_slot = Rc::clone(&cancel_slot);
            let on_cancel = on_cancel.clone();
            let close_host = close_host.clone();
            let close_slot = Rc::clone(&close_slot);

            alert
                .confirm()
                .title(title.clone())
                .description(description.clone())
                .ok_text(confirm_label.clone())
                .ok_variant(ok_variant)
                .cancel_text(cancel_label.clone())
                .on_ok(move |_, window, app| {
                    let _ = ok_host.update(app, |owner, cx| {
                        if ok_slot(owner).complete_token(token) {
                            on_confirm(owner, window, cx);
                        }
                    });
                    true
                })
                .on_cancel(move |_, window, app| {
                    let _ = cancel_host.update(app, |owner, cx| {
                        if cancel_slot(owner).complete_token(token)
                            && let Some(on_cancel) = on_cancel.as_ref()
                        {
                            on_cancel(owner, window, cx);
                        }
                    });
                    true
                })
                .on_close(move |_, _, app| {
                    let _ = close_host.update(app, |owner, _| {
                        close_slot(owner).complete_token(token);
                    });
                })
        });

        self.attach_dialog_id(token, dialog_id);
        Some(token)
    }

    /// Actively close the confirmation dialog box currently opened by this coordinator. Only close it when there’s no other dialog boxes open above it.
    ///
    /// The caller should use this method to close the confirmation dialog box managed by
    /// `ConfirmHost`. Direct invocation of `window.close_dialog` will not trigger
    /// `AlertDialog::on_close`. If the dialog box needs to be closed manually, it must be reset
    /// using [`Self::reset_active`].
    ///
    /// @author kongweiguang
    pub(crate) fn dismiss_if_active(&mut self, window: &mut Window, cx: &mut App) -> bool {
        let Some(entry) = self.active.take() else {
            return false;
        };
        if let Some(dialog_id) = entry.dialog_id {
            window.close_dialog_by_id(dialog_id, cx);
        }
        true
    }

    /// Reset the local active records to restore the system from a locked state caused by forced shutdown of external devices (by bypassing `dismiss_if_active`/`on_close`).
    ///
    /// It is called only when the host confirms that the underlying dialog box no longer exists. The returned old token can be used for logging or audit troubleshooting purposes.
    ///
    /// @author kongweiguang
    pub(crate) fn reset_active(&mut self) -> Option<u64> {
        self.active.take().map(|entry| entry.token)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/primitives_confirm_host.rs"]
mod tests;
