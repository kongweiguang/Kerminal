//! The Agent custom launcher allows for item-by-item editing; the Root holds the popover and is responsible for managing the unique Preferences CAS.
//!
//! @author kongweiguang

use gpui_kit::{
    App, AppContext as _, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable as _,
    IntoElement, Render, Subscription, Window,
    assets::IconName,
    component::{
        Disableable, Icon, WindowExt as _,
        button::{Button, ButtonVariant, ButtonVariants},
        input::{Input, InputEvent, InputState, Textarea, TextareaState},
    },
    div,
    prelude::*,
    px, relative,
};
use kerminal_application::preferences::{AgentLauncherSettings, CustomAgentDefinition};
use kerminal_domain::agents::{AgentLauncherKey, AgentProvider};

use crate::theme::ThemeTokens;

/// The manager only sends write, read-back, and close requests to the Root node. The acceptance of these requests is not considered as a successful persistence.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CustomAgentManagerEvent {
    Save {
        settings: AgentLauncherSettings,
        select_key: AgentLauncherKey,
    },
    SaveKeepOpen {
        settings: AgentLauncherSettings,
        select_key: AgentLauncherKey,
    },
    ReadBack,
    OpenPreferences,
    Close,
}

/// Root returns the unique Preferences CAS or the final configuration settings to the manager.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CustomAgentManagerWriteOutcome {
    Confirmed(AgentLauncherSettings),
    ConfirmedKeepOpen(AgentLauncherSettings),
    Failed(String),
    Conflict(String),
    OutcomeUnknown(String),
    ReadBackFailed(String),
    ReadBack {
        settings: AgentLauncherSettings,
        retry_allowed: bool,
    },
}

/// The saving of results is combined with automatic read-back operations to control the number of retries. If the read-back attempt fails, it will be handled manually via Preferences.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ManagerRecoveryFlags {
    readback_required: bool,
    retry_ready: bool,
    preferences_review_required: bool,
}

const RECOVERY_IDLE: ManagerRecoveryFlags = ManagerRecoveryFlags {
    readback_required: false,
    retry_ready: false,
    preferences_review_required: false,
};
const RECOVERY_READBACK: ManagerRecoveryFlags = ManagerRecoveryFlags {
    readback_required: true,
    retry_ready: false,
    preferences_review_required: false,
};
const RECOVERY_RETRY: ManagerRecoveryFlags = ManagerRecoveryFlags {
    readback_required: false,
    retry_ready: true,
    preferences_review_required: false,
};
const RECOVERY_PREFERENCES_REVIEW: ManagerRecoveryFlags = ManagerRecoveryFlags {
    readback_required: false,
    retry_ready: false,
    preferences_review_required: true,
};

/// Synchronous gate rejection, asynchronous failure, and conflict triggers automatically trigger a read-back process. If the read-back fails, it is necessary to recheck the information in Preferences.
///
/// @author kongweiguang
fn recovery_flags_for_outcome(outcome: &CustomAgentManagerWriteOutcome) -> ManagerRecoveryFlags {
    match outcome {
        CustomAgentManagerWriteOutcome::Failed(_)
        | CustomAgentManagerWriteOutcome::Conflict(_)
        | CustomAgentManagerWriteOutcome::OutcomeUnknown(_) => RECOVERY_READBACK,
        CustomAgentManagerWriteOutcome::ReadBackFailed(_) => RECOVERY_PREFERENCES_REVIEW,
        CustomAgentManagerWriteOutcome::ReadBack {
            retry_allowed: true,
            ..
        } => RECOVERY_RETRY,
        CustomAgentManagerWriteOutcome::ReadBack {
            retry_allowed: false,
            ..
        } => RECOVERY_PREFERENCES_REVIEW,
        CustomAgentManagerWriteOutcome::Confirmed(_)
        | CustomAgentManagerWriteOutcome::ConfirmedKeepOpen(_) => RECOVERY_IDLE,
    }
}

/// The retention status of the saved receipts is explicitly selected by the Root. After a transaction is deleted, these receipts must still be retained in the manager.
///
/// @author kongweiguang
const fn manager_closes_after_confirmation(keep_open: bool) -> bool {
    !keep_open
}

/// Both ordinary failures and synchronous rejections share the same event channel. Therefore, it is necessary to explicitly specify that reading back and verification should not be interrupted.
///
/// @author kongweiguang
fn requires_readback_status(message: String) -> String {
    crate::locale::text(
        format!("未确认本次设置变更：{message}。请先读回当前设置；核对前不会重新提交。"),
        format!("The settings change is not confirmed: {message}. Read back the current settings before resubmitting."),
    )
    .to_string()
}

/// The manager only retains the confirmed baseline and the current form. Root is the owner who writes the data and receives a complete snapshot of the constructed settings for each item.
pub(crate) struct CustomAgentLauncherManager {
    initial: AgentLauncherSettings,
    selected_id: Option<String>,
    editing_id: Option<String>,
    name: Entity<InputState>,
    command: Entity<TextareaState>,
    modal_focus: FocusHandle,
    _input_subscriptions: [Subscription; 2],
    pending_submission: Option<AgentLauncherSettings>,
    pending_keep_open: bool,
    pending_deleted_id: Option<String>,
    reset_editor_after_confirmation: bool,
    busy: bool,
    readback_required: bool,
    retry_ready: bool,
    preferences_review_required: bool,
    status: Option<String>,
    validation_error: Option<String>,
}

impl EventEmitter<CustomAgentManagerEvent> for CustomAgentLauncherManager {}

impl CustomAgentLauncherManager {
    /// The confirmed launcher sub-snapshot is injected by the Root, to prevent the manager from reading or writing configurations on its own.
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        settings: AgentLauncherSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let modal_focus = cx.focus_handle().tab_stop(false);
        let name = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text(
                "例如：Pi Agent",
                "For example: Pi Agent",
            ))
        });
        let command = cx.new(|cx| {
            // The render layer maintains a fixed height through
            // `.h(theme.metrics.control_height * 3.)`, removes `auto_grow` to prevent content from
            // overflowing the border, and turns off `tab_indent` to retain the focus navigation of
            // form elements `Tab` / `Shift-Tab`.
            TextareaState::new(window, cx)
                .placeholder(crate::locale::text(
                    "例如：pi --model provider/model",
                    "For example: pi --model provider/model",
                ))
                .tab_indent(false)
        });
        let name_subscription =
            cx.subscribe(&name, |manager, _, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    manager.validation_error = None;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => manager.request_save(cx),
                InputEvent::Focus | InputEvent::Blur => {}
            });
        let command_subscription = cx.subscribe(&command, |manager, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                manager.validation_error = None;
                cx.notify();
            }
        });
        Self {
            initial: settings,
            selected_id: None,
            editing_id: None,
            name,
            command,
            modal_focus,
            _input_subscriptions: [name_subscription, command_subscription],
            pending_submission: None,
            pending_keep_open: false,
            pending_deleted_id: None,
            reset_editor_after_confirmation: false,
            busy: false,
            readback_required: false,
            retry_ready: false,
            preferences_review_required: false,
            status: None,
            validation_error: None,
        }
    }

    /// The transaction is only completed when the Root confirms that the receipt has been saved, or when the value read back matches the values submitted for each item. The dialog box for deleting the receipt remains open during this process.
    ///
    /// @author kongweiguang
    pub(crate) fn apply_write_outcome(
        &mut self,
        outcome: CustomAgentManagerWriteOutcome,
        cx: &mut Context<Self>,
    ) -> bool {
        self.busy = false;
        let receipt_keeps_open = matches!(
            &outcome,
            CustomAgentManagerWriteOutcome::ConfirmedKeepOpen(_)
        );
        self.pending_keep_open |= receipt_keeps_open;
        let recovery_flags = recovery_flags_for_outcome(&outcome);
        let mut start_readback = matches!(
            &outcome,
            CustomAgentManagerWriteOutcome::Failed(_)
                | CustomAgentManagerWriteOutcome::Conflict(_)
                | CustomAgentManagerWriteOutcome::OutcomeUnknown(_)
        );
        match outcome {
            CustomAgentManagerWriteOutcome::Confirmed(settings)
            | CustomAgentManagerWriteOutcome::ConfirmedKeepOpen(settings) => {
                let keep_open = self.pending_keep_open || receipt_keeps_open;
                if self.pending_submission.as_ref() == Some(&settings)
                    || (self.pending_deleted_id.as_ref().is_some_and(|id| {
                        !settings
                            .custom_agents
                            .iter()
                            .any(|definition| definition.id.as_str() == id.as_str())
                    }) && keep_open)
                {
                    return self.apply_confirmed_settings(settings, keep_open, cx);
                }
                self.status = Some(crate::locale::text(
                    "保存回执与本次修改不一致，正在读回核对。",
                    "The save receipt differs from this change. Reading settings back to reconcile it.",
                ).to_string());
                self.apply_recovery_flags(RECOVERY_READBACK);
                start_readback = true;
            }
            CustomAgentManagerWriteOutcome::Failed(message) => {
                // Failed. It also handles both synchronous gate rejections and asynchronous failures. The submission value is retained until the actual read operation determines whether it has taken effect.
                self.apply_recovery_flags(recovery_flags);
                self.status = Some(requires_readback_status(message));
            }
            CustomAgentManagerWriteOutcome::Conflict(message) => {
                self.apply_recovery_flags(recovery_flags);
                self.status = Some(message);
            }
            CustomAgentManagerWriteOutcome::OutcomeUnknown(message) => {
                self.apply_recovery_flags(recovery_flags);
                self.status = Some(message);
            }
            CustomAgentManagerWriteOutcome::ReadBackFailed(message) => {
                self.apply_recovery_flags(recovery_flags);
                self.status = Some(message);
            }
            CustomAgentManagerWriteOutcome::ReadBack {
                settings,
                retry_allowed,
            } => {
                let keep_open = self.pending_keep_open;
                let was_delete = self.pending_deleted_id.is_some();
                let deletion_is_applied = self.pending_deleted_id.as_ref().is_some_and(|id| {
                    !settings
                        .custom_agents
                        .iter()
                        .any(|definition| definition.id.as_str() == id.as_str())
                });
                if self.pending_submission.as_ref() == Some(&settings)
                    || (keep_open && deletion_is_applied)
                {
                    return self.apply_confirmed_settings(settings, keep_open, cx);
                }
                self.pending_submission = None;
                self.pending_keep_open = false;
                self.pending_deleted_id = None;
                self.initial = settings.clone();
                if self.editing_id.as_ref().is_some_and(|id| {
                    !settings
                        .custom_agents
                        .iter()
                        .any(|definition| definition.id.as_str() == id.as_str())
                }) {
                    self.editing_id = None;
                    self.selected_id = None;
                }
                self.apply_recovery_flags(if was_delete && retry_allowed {
                    RECOVERY_IDLE
                } else {
                    recovery_flags
                });
                self.status = Some(if was_delete && retry_allowed {
                    crate::locale::text(
                        "删除尚未完成；当前设置已读回，可重新确认删除。",
                        "Deletion was not completed. Settings were read back; confirm deletion again to retry.",
                    ).to_string()
                } else if retry_allowed {
                    crate::locale::text(
                        "设置已更新，当前输入仍保留；确认后可按最新设置重新提交。",
                        "Settings changed. The current form is preserved and can be resubmitted against the latest settings revision.",
                    ).to_string()
                } else {
                    crate::locale::text(
                        "设置已更新，当前输入仍保留；请到设置中完成核对后再提交。",
                        "Settings changed. The current form is preserved; review Settings before submitting again.",
                    ).to_string()
                });
            }
        }
        if start_readback {
            self.request_readback(cx);
            return false;
        }
        cx.notify();
        false
    }

    /// The baseline will be updated only after the Root receipt or field-by-field readback processes are completed. When the currently edited item is deleted, an empty form will remain in the manager.
    ///
    /// @author kongweiguang
    fn apply_confirmed_settings(
        &mut self,
        settings: AgentLauncherSettings,
        keep_open: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let reset_current_editor = self
            .pending_deleted_id
            .take()
            .is_some_and(|id| self.editing_id.as_deref() == Some(id.as_str()));
        self.pending_submission = None;
        self.pending_keep_open = false;
        self.initial = settings;
        if reset_current_editor {
            self.reset_editor_after_confirmation = true;
        }
        if self.selected_id.as_ref().is_some_and(|id| {
            !self
                .initial
                .custom_agents
                .iter()
                .any(|definition| definition.id.as_str() == id.as_str())
        }) {
            self.selected_id = None;
        }
        self.apply_recovery_flags(RECOVERY_IDLE);
        self.status = None;
        cx.notify();
        manager_closes_after_confirmation(keep_open)
    }

    /// Concentrate on updating the retry status of the gate, ensuring that the UI text, the entry point for reading back data, and the actual submission button use the same state.
    ///
    /// @author kongweiguang
    fn apply_recovery_flags(&mut self, flags: ManagerRecoveryFlags) {
        self.readback_required = flags.readback_required;
        self.retry_ready = flags.retry_ready;
        self.preferences_review_required = flags.preferences_review_required;
    }

    /// The Root only uses the name input field as its initial focus; the border of the popover must use a separate container handle and cannot be reduced to the descendant range of that field.
    ///
    /// @author kongweiguang
    pub(crate) fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.name.read(cx).focus_handle(cx)
    }

    /// Provides a separate, non-tab-navigable container ancestor handle for the standard GPUI focus trap of the Root.
    ///
    /// @author kongweiguang
    pub(crate) fn modal_focus_handle(&self) -> FocusHandle {
        self.modal_focus.clone()
    }

    /// The Escape, mask, or system shutdown of Root attempts to reuse the same busy gate. Local forms that have not been submitted will be discarded upon shutdown.
    ///
    /// @author kongweiguang
    pub(crate) fn request_close_from_root(&mut self, cx: &mut Context<Self>) {
        self.request_close(cx);
    }

    /// The Root is in a busy state before processing Escape or navigation actions. Snapshots that need verification cannot be discarded during the writing and read-back processes.
    ///
    /// @author kongweiguang
    pub(crate) fn is_busy(&self) -> bool {
        self.busy
    }

    /// Root maps the confirmed Preferences receipt to keep-open or close completion semantics.
    ///
    /// @author kongweiguang
    pub(crate) fn pending_write_keeps_open(&self) -> bool {
        self.pending_keep_open
    }

    /// Local format, length, uniqueness, and quantity restrictions are verified before the settings are sent to the Root CAS. However, the final settings will still be verified once again at the application layer.
    ///
    /// @author kongweiguang
    fn validate_editor(&self, cx: &Context<Self>) -> Result<(String, String), String> {
        let name = self.name.read(cx).value().to_string();
        let command = self.command.read(cx).value().to_string();
        validate_custom_agent_fields(&self.initial, self.editing_id.as_deref(), &name, &command)?;
        Ok((name.trim().to_owned(), command.trim().to_owned()))
    }

    /// When a new entry is added, the current form will be cleared immediately. Only after saving the confirmation message will the entry be added to the saved list.
    ///
    /// @author kongweiguang
    fn begin_new_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy
            || self.readback_required
            || self.preferences_review_required
            || (self.pending_submission.is_some() && !self.retry_ready)
        {
            return;
        }
        if self.initial.custom_agents.len() >= 32 && self.editing_id.is_none() {
            self.status = Some(
                crate::locale::text(
                    "自定义 Agent 最多保存 32 个。",
                    "You can save up to 32 custom Agents.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        self.selected_id = None;
        self.editing_id = None;
        self.validation_error = None;
        self.status = None;
        set_manager_inputs(
            &self.name,
            &self.command,
            String::new(),
            String::new(),
            window,
            cx,
        );
        let focus_handle = self.name.read(cx).focus_handle(cx);
        window.focus(&focus_handle, cx);
        cx.notify();
    }

    /// Cancel editing to clear the unsubmitted inputs and switch to the add status. The confirmed definitions will not be affected.
    ///
    /// @author kongweiguang
    fn cancel_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.readback_required {
            return;
        }
        self.selected_id = None;
        self.editing_id = None;
        self.validation_error = None;
        self.status = None;
        set_manager_inputs(
            &self.name,
            &self.command,
            String::new(),
            String::new(),
            window,
            cx,
        );
        let focus_handle = self.name.read(cx).focus_handle(cx);
        window.focus(&focus_handle, cx);
        cx.notify();
    }

    /// When editing list items, ensure that both fields are filled in using the stable UUID. No inferences or reconstructions are performed from the current launcher’s definitions.
    ///
    /// @author kongweiguang
    fn edit_agent(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.readback_required || self.preferences_review_required {
            return;
        }
        let Some(definition) = self
            .initial
            .custom_agents
            .iter()
            .find(|definition| definition.id.as_str() == id.as_str())
        else {
            self.status = Some(
                crate::locale::text(
                    "此自定义 Agent 已变化，请刷新设置后重试。",
                    "This custom Agent changed. Reload Settings before trying again.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        let name = definition.name.clone();
        let command = definition.command.clone();
        self.selected_id = Some(id.clone());
        self.editing_id = Some(id);
        self.validation_error = None;
        self.status = None;
        set_manager_inputs(&self.name, &self.command, name, command, window, cx);
        let focus_handle = self.name.read(cx).focus_handle(cx);
        window.focus(&focus_handle, cx);
        cx.notify();
    }

    /// Deleting a transaction only creates a snapshot from the confirmed baseline, preventing uncommitted fields in the editor from being mixed in with the deleted data.
    ///
    /// @author kongweiguang
    fn delete_agent(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.busy || self.readback_required || self.preferences_review_required {
            return;
        }
        let mut settings = self.initial.clone();
        if !remove_custom_agent(&mut settings, id) {
            self.status = Some(
                crate::locale::text(
                    "此自定义 Agent 已变化，请刷新设置后重试。",
                    "This custom Agent changed. Reload Settings before trying again.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let Some(select_key) = launcher_key(&settings.selected_agent_key) else {
            self.status = Some(
                crate::locale::text(
                    "当前选择无效，请重新选择自定义 Agent。",
                    "The selected launcher is invalid. Choose a custom Agent again.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        self.pending_keep_open = true;
        self.pending_deleted_id = Some(id.to_owned());
        self.submit_settings(settings, select_key, cx);
    }

    /// Only one edited item can be submitted at a time. If the submission is successful, it will be closed; if it fails, the input data will be retained, and the system will determine whether retrying is necessary based on the results.
    ///
    /// @author kongweiguang
    fn request_save(&mut self, cx: &mut Context<Self>) {
        if self.busy
            || self.readback_required
            || self.preferences_review_required
            || (self.pending_submission.is_some() && !self.retry_ready)
        {
            return;
        }
        let (name, command) = match self.validate_editor(cx) {
            Ok(values) => values,
            Err(error) => {
                self.validation_error = Some(error);
                cx.notify();
                return;
            }
        };
        let mut settings = self.initial.clone();
        if let Err(error) =
            upsert_custom_agent(&mut settings, self.editing_id.as_deref(), name, command)
        {
            self.validation_error = Some(error);
            cx.notify();
            return;
        }
        self.validation_error = None;
        let Some(select_key) = launcher_key(&settings.selected_agent_key) else {
            self.validation_error = Some(
                crate::locale::text(
                    "当前选择无效，请重新选择自定义 Agent。",
                    "The selected launcher is invalid. Choose a custom Agent again.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        if settings == self.initial {
            self.request_close(cx);
            return;
        }
        self.pending_keep_open = false;
        self.pending_deleted_id = None;
        self.submit_settings(settings, select_key, cx);
    }

    /// Submit the verified single settings for snapshot creation; keep the mount status unchanged for automatic recovery or safe retrying in case of failures.
    ///
    /// @author kongweiguang
    fn submit_settings(
        &mut self,
        settings: AgentLauncherSettings,
        select_key: AgentLauncherKey,
        cx: &mut Context<Self>,
    ) {
        self.pending_submission = Some(settings.clone());
        self.busy = true;
        self.readback_required = false;
        self.retry_ready = false;
        self.preferences_review_required = false;
        self.status = None;
        let event = if self.pending_keep_open {
            CustomAgentManagerEvent::SaveKeepOpen {
                settings,
                select_key,
            }
        } else {
            CustomAgentManagerEvent::Save {
                settings,
                select_key,
            }
        };
        cx.emit(event);
        cx.notify();
    }

    /// Unconfirmed write operations or preference settings are read back from the Root. If automatic read-back fails, only after verification through the Preferences can the data be confirmed to be correct.
    ///
    /// @author kongweiguang
    fn request_readback(&mut self, cx: &mut Context<Self>) {
        if self.busy || !(self.readback_required || self.preferences_review_required) {
            return;
        }
        self.busy = true;
        self.status = Some(
            crate::locale::text(
                "正在读回设置并核对本次提交…",
                "Reading settings back to reconcile this save…",
            )
            .to_string(),
        );
        cx.emit(CustomAgentManagerEvent::ReadBack);
        cx.notify();
    }

    /// When returning from Preferences, the same event path is used to read the settings, thereby avoiding any confusion between form data and persistent confirmation messages.
    ///
    /// @author kongweiguang
    pub(crate) fn request_readback_from_root(&mut self, cx: &mut Context<Self>) {
        self.request_readback(cx);
    }

    /// Disabling this feature prevents any hidden writes or additional confirmations from occurring. During busy periods, pop-ups are still displayed to ensure that transactions being processed aren’t lost.
    ///
    /// @author kongweiguang
    fn request_close(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        cx.emit(CustomAgentManagerEvent::Close);
    }

    /// The header uses shared dialog placeholders and consistent font sizes for titles. Long, unnecessary subtitles are removed. The unique entry point for asynchronous writing is still locked.
    ///
    /// @author kongweiguang
    fn render_header(&self, theme: ThemeTokens, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w_full()
            .px(theme.metrics.dialog_padding)
            .py(theme.metrics.section_gap)
            .flex()
            .items_center()
            .justify_between()
            .gap(theme.metrics.section_gap)
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(theme.text_heading)
                    .line_height(relative(1.35))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(crate::locale::text(
                        "管理自定义 Agent",
                        "Manage custom Agents",
                    )),
            )
            .child(
                crate::ui_button::icon_button(
                    "custom-agent-manager-close",
                    IconName::X,
                    crate::locale::text("关闭", "Close"),
                )
                .tooltip(crate::locale::text("关闭", "Close"))
                .disabled(self.busy)
                .on_click(cx.listener(|manager, _: &ClickEvent, _, cx| manager.request_close(cx))),
            )
    }

    /// The sidebars reuse shared spacing, font sizes, and icon tokens. The list items are
    /// simplified by removing unnecessary opaque boxes and decorative pencil icons. Confirmation
    /// pop-ups are presented only once, and no additional cards are included within the list.
    ///
    /// @author kongweiguang
    fn render_saved_agents(
        &self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
        narrow: bool,
    ) -> impl IntoElement {
        let add_disabled = self.busy
            || self.readback_required
            || self.preferences_review_required
            || (self.initial.custom_agents.len() >= 32 && self.editing_id.is_none());
        let manager_entity = cx.entity().clone();
        let mut list = div()
            .id("custom-agent-manager-list")
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap / 2.);
        for definition in &self.initial.custom_agents {
            let id = definition.id.clone();
            let is_selected = self.selected_id.as_deref() == Some(id.as_str());
            let name = definition.name.clone();
            let command_name = custom_agent_executable_name(&definition.command);
            let action_id = id.clone();
            let action_name = name.clone();
            let delete_id = id.clone();
            let delete_name = name.clone();
            let delete_entity = manager_entity.clone();
            let row = div()
                .id(format!("custom-agent-row-{id}"))
                .w_full()
                .px(theme.metrics.gap)
                .py(theme.metrics.gap / 2.)
                .rounded(theme.control_radius)
                .border_1()
                .border_color(if is_selected {
                    theme.accent.opacity(0.38)
                } else {
                    theme.border.opacity(0.)
                })
                .bg(if is_selected {
                    theme.surface_selected()
                } else {
                    theme.panel.opacity(0.)
                })
                .flex()
                .items_center()
                .gap(theme.metrics.gap)
                .when(!is_selected, |row| {
                    row.hover(move |style| style.bg(theme.surface_hover()))
                })
                .child(
                    Button::new(format!("custom-agent-edit-action-{id}"))
                        .text()
                        .flex_1()
                        .min_w(px(0.))
                        .min_h(theme.metrics.row_height)
                        .accessibility_label(crate::locale::text(
                            format!("编辑 {action_name}"),
                            format!("Edit {action_name}"),
                        ))
                        .disabled(
                            self.busy || self.readback_required || self.preferences_review_required,
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .gap(theme.metrics.gap)
                                .child(
                                    Icon::new(IconName::Terminal)
                                        .size(theme.metrics.icon_size)
                                        .text_color(if is_selected {
                                            theme.accent
                                        } else {
                                            theme.muted
                                        })
                                        .flex_shrink_0(),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_col()
                                        .items_start()
                                        .child(
                                            div()
                                                .w_full()
                                                .text_size(theme.text_sm)
                                                .line_height(relative(1.3))
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(theme.foreground)
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .child(name),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .font_family(
                                                    gpui_kit::component::ActiveTheme::theme(&**cx)
                                                        .mono_font_family
                                                        .clone(),
                                                )
                                                .text_size(theme.text_xs)
                                                .line_height(relative(1.3))
                                                .text_color(theme.muted)
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .child(command_name),
                                        ),
                                ),
                        )
                        .on_click(cx.listener(move |manager, _: &ClickEvent, window, cx| {
                            manager.edit_agent(action_id.clone(), window, cx)
                        })),
                )
                .child(
                    crate::ui_button::icon_button(
                        format!("custom-agent-delete-{id}"),
                        IconName::Trash,
                        crate::locale::text(
                            format!("删除 {delete_name}"),
                            format!("Delete {delete_name}"),
                        ),
                    )
                    .tooltip(crate::locale::text("删除", "Delete"))
                    .disabled(
                        self.busy || self.readback_required || self.preferences_review_required,
                    )
                    .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                        let confirm_entity = delete_entity.clone();
                        let confirm_id = delete_id.clone();
                        let confirm_name = delete_name.clone();
                        let theme = ThemeTokens::current(window, cx).for_tool_panel();
                        window.open_alert_dialog(cx, move |alert, _, _| {
                            let action_entity = confirm_entity.clone();
                            let action_id = confirm_id.clone();
                            alert
                                .backdrop_blur(theme.modal_blur_radius)
                                .surface_backdrop_filter(
                                    theme.floating_blur_radius,
                                    theme.floating_saturation,
                                )
                                .bg(theme.floating_surface)
                                .rounded(theme.radius_dialog)
                                .title(crate::locale::text(
                                    "删除自定义 Agent？",
                                    "Delete custom Agent?",
                                ))
                                .description(crate::locale::text(
                                    format!(
                                        "将从启动器菜单中移除“{confirm_name}”；已创建的历史会话仍会保留。"
                                    ),
                                    format!(
                                        "Remove \"{confirm_name}\" from the launcher menu. Existing session history will remain."
                                    ),
                                ))
                                .confirm()
                                .cancel_text(crate::locale::text("取消", "Cancel"))
                                .ok_text(crate::locale::text("删除定义", "Delete definition"))
                                .ok_variant(ButtonVariant::Danger)
                                .on_ok(move |_, _, app| {
                                    action_entity.update(app, |manager, cx| {
                                        manager.delete_agent(&action_id, cx);
                                    });
                                    true
                                })
                        });
                    })),
                );
            list = list.child(row);
        }
        if self.initial.custom_agents.is_empty() {
            list = list.child(crate::ui_surface::panel_empty_state(
                theme,
                IconName::Wrench,
                crate::locale::text("还没有自定义 Agent", "No custom Agents yet"),
                None,
            ));
        }
        let mut sidebar = div()
            .id("custom-agent-manager-sidebar")
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .bg(theme.secondary)
            .child(
                div()
                    .w_full()
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap / 2.)
                            .child(
                                div()
                                    .text_size(theme.text_sm)
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child(crate::locale::text("已保存", "Saved")),
                            )
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(format!("{}/32", self.initial.custom_agents.len())),
                            ),
                    )
                    .child(
                        Button::new("custom-agent-manager-add")
                            .compact()
                            .ghost()
                            .h(theme.metrics.control_height)
                            .px(theme.metrics.gap)
                            .icon(Icon::new(IconName::Plus).size(theme.metrics.icon_size))
                            .label(crate::locale::text("新增", "Add"))
                            .disabled(add_disabled)
                            .on_click(cx.listener(move |manager, _: &ClickEvent, window, cx| {
                                manager.begin_new_agent(window, cx)
                            })),
                    ),
            )
            .child(
                div()
                    .id("custom-agent-manager-scroll")
                    .w_full()
                    .flex_1()
                    .min_h(px(0.))
                    .px(theme.metrics.gap)
                    .pb(theme.metrics.panel_padding)
                    .overflow_y_scroll()
                    .child(list),
            );
        if narrow {
            sidebar = sidebar
                .h(relative(0.38))
                .flex_shrink_0()
                .border_b_1()
                .border_color(theme.border);
        } else {
            sidebar = sidebar
                .w(relative(0.36))
                .min_w(theme.metrics.control_height * 5.5)
                .flex_shrink_0()
                .border_r_1()
                .border_color(theme.border);
        }
        sidebar
    }

    /// The form utilizes comprehensive consumption sharing tokens along with
    /// `theme.field_surface()`. Any remaining whitespace within the narrow window area is removed
    /// to avoid horizontal cutting. Character count notifications are only displayed when the limit
    /// is approached or exceeded. The action bar uses `ui_surface::dialog_actions` for display
    /// purposes.
    ///
    /// @author kongweiguang
    fn render_editor(&self, theme: ThemeTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let name_count = self.name.read(cx).value().chars().count();
        let command_count = self.command.read(cx).value().chars().count();
        let show_name_count = name_count >= 50;
        let show_command_count = command_count >= 3500;
        let editing_name = self
            .editing_id
            .as_deref()
            .and_then(|id| {
                self.initial
                    .custom_agents
                    .iter()
                    .find(|agent| agent.id == id)
            })
            .map(|agent| agent.name.clone());
        let save_label = if self.busy {
            crate::locale::text("正在保存", "Saving")
        } else if self.retry_ready {
            crate::locale::text("重新保存", "Save again")
        } else if self.editing_id.is_some() {
            crate::locale::text("保存修改", "Save changes")
        } else {
            crate::locale::text("保存并选择", "Save and select")
        };
        let editor_feedback = self.validation_error.clone();
        let save_disabled = manager_save_disabled(
            self.validate_editor(cx).is_ok(),
            self.busy,
            self.readback_required,
            self.preferences_review_required,
        );
        div()
            .id("custom-agent-manager-editor")
            .w_full()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .p(theme.metrics.panel_padding)
            .flex()
            .flex_col()
            .gap(theme.metrics.section_gap)
            .overflow_y_scroll()
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap / 2.)
                    .child(
                        div()
                            .text_size(theme.text_body)
                            .line_height(relative(1.35))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(if let Some(name) = editing_name {
                                crate::locale::text(format!("编辑 {name}"), format!("Edit {name}"))
                            } else {
                                crate::locale::text("添加 Agent", "Add Agent")
                            }),
                    )
                    .when_some(editor_feedback, |element, message| {
                        element.child(
                            div()
                                .id("custom-agent-manager-validation-feedback")
                                .text_size(theme.text_xs)
                                .line_height(relative(1.4))
                                .text_color(theme.error)
                                .child(message),
                        )
                    }),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap / 2.)
                    .child(manager_field_label("名称", "Name", theme))
                    .child(
                        gpui_kit::Styled::h(
                            Input::new(&self.name).w_full(),
                            theme.metrics.control_height,
                        )
                        .text_size(theme.text_body)
                        .line_height(relative(1.4))
                        .bg(theme.field_surface())
                        .border_color(theme.border)
                        .rounded(theme.control_radius)
                        .disabled(self.busy || self.readback_required),
                    )
                    .when(show_name_count, |field| {
                        field.child(
                            div()
                                .w_full()
                                .flex()
                                .justify_end()
                                .text_size(theme.text_xs)
                                .text_color(if name_count > 64 {
                                    theme.error
                                } else {
                                    theme.muted
                                })
                                .child(format!("{name_count} / 64")),
                        )
                    }),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap / 2.)
                    .child(manager_field_label("启动命令", "Launch command", theme))
                    .child(
                        Textarea::new(&self.command)
                            .w_full()
                            .h(theme.metrics.control_height * 3.)
                            .font_family(
                                gpui_kit::component::ActiveTheme::theme(&**cx)
                                    .mono_font_family
                                    .clone(),
                            )
                            .text_size(theme.text_sm)
                            .line_height(relative(1.45))
                            .bg(theme.field_surface())
                            .border_color(theme.border)
                            .rounded(theme.control_radius)
                            .disabled(self.busy || self.readback_required),
                    )
                    .when(show_command_count, |field| {
                        field.child(
                            div()
                                .w_full()
                                .flex()
                                .justify_end()
                                .text_size(theme.text_xs)
                                .text_color(if command_count > 4096 {
                                    theme.error
                                } else {
                                    theme.muted
                                })
                                .child(format!("{command_count} / 4096")),
                        )
                    }),
            )
            .child(
                div()
                    .w_full()
                    .px(theme.metrics.gap)
                    .py(theme.metrics.gap * 0.75)
                    .rounded(theme.control_radius)
                    .border_1()
                    .border_color(theme.warning.opacity(0.35))
                    .bg(theme.warning.opacity(0.08))
                    .flex()
                    .items_start()
                    .gap(theme.metrics.gap)
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(theme.metrics.icon_size)
                            .text_color(theme.warning)
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(theme.text_xs)
                            .line_height(relative(1.4))
                            .text_color(theme.warning)
                            .child(crate::locale::text(
                                "启动命令会以明文保存在 settings.toml，请勿填写 API Key、密码或 token。",
                                "Launch commands are stored in plain text in settings.toml. Do not include API keys, passwords, or tokens.",
                            )),
                    ),
            )
            .child(
                crate::ui_surface::dialog_actions(theme)
                    .w_full()
                    .when(self.editing_id.is_some(), |row| {
                        row.child(
                            Button::new("custom-agent-cancel-edit")
                                .compact()
                                .ghost()
                                .h(theme.metrics.control_height)
                                .px(theme.metrics.panel_padding)
                                .label(crate::locale::text("取消编辑", "Cancel edit"))
                                .disabled(self.busy || self.readback_required)
                                .on_click(cx.listener(
                                    |manager, _: &ClickEvent, window, cx| {
                                        manager.cancel_editor(window, cx)
                                    },
                                )),
                        )
                    })
                    .child(
                        Button::new("custom-agent-manager-save-form")
                            .compact()
                            .primary()
                            .h(theme.metrics.control_height)
                            .px(theme.metrics.panel_padding)
                            .icon(Icon::new(IconName::Save).size(theme.metrics.icon_size))
                            .label(save_label)
                            .disabled(save_disabled)
                            .on_click(cx.listener(|manager, _: &ClickEvent, _, cx| {
                                manager.request_save(cx)
                            })),
                    ),
            )
    }

    /// The popover has a unified background, border, and rounded corners; the manager only arranges the content and clips the scroll area, avoiding duplicate surfaces.
    ///
    /// @author kongweiguang
    fn render_content(
        &mut self,
        theme: ThemeTokens,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let show_footer =
            self.status.is_some() || self.readback_required || self.preferences_review_required;
        let mut footer = div()
            .id("custom-agent-manager-footer")
            .w_full()
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.gap)
            .flex()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .border_t_1()
            .border_color(theme.border);
        footer = footer.child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(theme.metrics.gap / 2.)
                .when_some(self.status.clone(), |element, message| {
                    element.child(
                        div()
                            .text_size(theme.text_xs)
                            .line_height(relative(1.4))
                            .text_color(if self.readback_required {
                                theme.warning
                            } else {
                                theme.muted
                            })
                            .child(message),
                    )
                }),
        );
        if !self.busy && self.preferences_review_required {
            footer = footer.child(
                Button::new("custom-agent-open-settings")
                    .compact()
                    .ghost()
                    .h(theme.metrics.control_height)
                    .label(crate::locale::text("打开设置", "Open Settings"))
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                        cx.emit(CustomAgentManagerEvent::OpenPreferences);
                    })),
            );
        }
        let mut body = div()
            .id("custom-agent-manager-body")
            .w_full()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .child(self.render_saved_agents(theme, cx, narrow))
            .child(self.render_editor(theme, cx));
        if narrow {
            body = body.flex_col();
        }
        let mut content = div()
            .id("custom-agent-manager")
            .w_full()
            .h_full()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .text_color(theme.foreground)
            .child(self.render_header(theme, cx))
            .child(body);
        if show_footer {
            content = content.child(footer);
        }
        content
    }
}

impl Render for CustomAgentLauncherManager {
    /// The theme token follows the system and projects the local color scale of the right rail; the narrow viewport displays the list above, and the editor only resets after confirmation.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.reset_editor_after_confirmation {
            self.reset_editor_after_confirmation = false;
            self.selected_id = None;
            self.editing_id = None;
            self.validation_error = None;
            set_manager_inputs(
                &self.name,
                &self.command,
                String::new(),
                String::new(),
                window,
                cx,
            );
            let focus_handle = self.name.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
        }
        let narrow = window.viewport_size().width.as_f32() < 768.;
        self.render_content(
            ThemeTokens::current(window, cx).for_tool_panel(),
            narrow,
            cx,
        )
    }
}

/// The name and command should be trimmed before domain validation, and the number of characters as well as uniqueness should be checked according to existing application constraints.
///
/// @author kongweiguang
fn validate_custom_agent_fields(
    settings: &AgentLauncherSettings,
    editing_id: Option<&str>,
    name: &str,
    command: &str,
) -> Result<(), String> {
    let name = name.trim();
    let command = command.trim();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(crate::locale::text(
            "Agent 名称不能为空或超过 64 个字符。",
            "Agent names must be non-empty and no longer than 64 characters.",
        )
        .to_string());
    }
    if command.is_empty() || command.chars().count() > 4096 {
        return Err(crate::locale::text(
            "启动命令不能为空或超过 4096 个字符。",
            "Launch commands must be non-empty and no longer than 4096 characters.",
        )
        .to_string());
    }
    let normalized_name = name.to_lowercase();
    if settings.custom_agents.iter().any(|definition| {
        Some(definition.id.as_str()) != editing_id
            && definition.name.to_lowercase() == normalized_name
    }) {
        return Err(crate::locale::text(
            "Agent 名称已存在，请使用另一个名称。",
            "This Agent name is already in use. Choose another name.",
        )
        .to_string());
    }
    if editing_id.is_none() && settings.custom_agents.len() >= 32 {
        return Err(crate::locale::text(
            "自定义 Agent 最多保存 32 个。",
            "You can save up to 32 custom Agents.",
        )
        .to_string());
    }
    Ok(())
}

/// Single-item saving is only available when the current form is valid, and there are no ongoing writes or configuration checks being performed.
///
/// @author kongweiguang
fn manager_save_disabled(
    editor_valid: bool,
    busy: bool,
    readback_required: bool,
    preferences_review_required: bool,
) -> bool {
    busy || readback_required || preferences_review_required || !editor_valid
}

/// Remove the definition from the snapshot that is pending submission. The Codex will only fall back when the deleted item is selected.
///
/// @author kongweiguang
fn remove_custom_agent(settings: &mut AgentLauncherSettings, id: &str) -> bool {
    let before = settings.custom_agents.len();
    settings
        .custom_agents
        .retain(|definition| definition.id != id);
    if settings.custom_agents.len() == before {
        return false;
    }
    if settings.selected_agent_key == format!("custom:{id}") {
        settings.selected_agent_key = "builtin:codex".to_owned();
    }
    true
}

/// In the standalone snapshot submission process, add or replace definitions based on the stable
/// ID. When adding a new definition, set it as the current selection. If you edit an existing
/// definition, keep the original `selected_agent_key` to avoid accidentally switching the current
/// launcher during maintenance of the list.
///
/// @author kongweiguang
fn upsert_custom_agent(
    settings: &mut AgentLauncherSettings,
    editing_id: Option<&str>,
    name: String,
    command: String,
) -> Result<String, String> {
    validate_custom_agent_fields(settings, editing_id, &name, &command)?;
    let name = name.trim().to_owned();
    let command = command.trim().to_owned();
    let id = if let Some(id) = editing_id {
        let Some(definition) = settings
            .custom_agents
            .iter_mut()
            .find(|definition| definition.id == id)
        else {
            return Err(crate::locale::text(
                "此自定义 Agent 已变化，请刷新设置后重试。",
                "This custom Agent changed. Reload Settings before trying again.",
            )
            .to_string());
        };
        definition.name = name;
        definition.command = command;
        id.to_owned()
    } else {
        let definition = CustomAgentDefinition::new(name, command);
        let id = definition.id.clone();
        settings.custom_agents.push(definition);
        settings.selected_agent_key = format!("custom:{id}");
        id
    };
    Ok(id)
}

/// Only those built-in keys defined in the domain, or custom canonical UUID keys, are accepted.
///
/// @author kongweiguang
fn launcher_key(value: &str) -> Option<AgentLauncherKey> {
    let provider = match value {
        "builtin:codex" => AgentProvider::Codex,
        "builtin:claude" => AgentProvider::Claude,
        "builtin:pi" => AgentProvider::Pi,
        _ => AgentProvider::Custom,
    };
    AgentLauncherKey::new(value.to_owned(), provider).ok()
}

/// The list only displays the name of the shell executable file, while hiding the parameters. This helps to prevent sensitive values from being exposed in the general summary.
///
/// @author kongweiguang
fn custom_agent_executable_name(command: &str) -> String {
    let mut executable = String::new();
    let mut quote = None;
    let mut characters = command.trim().chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\' {
            let escaped = characters.peek().is_some_and(|next| {
                *next == '"' || *next == '\'' || *next == '\\' || next.is_whitespace()
            });
            if escaped {
                if let Some(next) = characters.next() {
                    executable.push(next);
                }
            } else {
                executable.push(character);
            }
            continue;
        }
        if let Some(active_quote) = quote {
            if character == active_quote {
                quote = None;
            } else {
                executable.push(character);
            }
            continue;
        }
        match character {
            '"' | '\'' => quote = Some(character),
            character if character.is_whitespace() => break,
            character => executable.push(character),
        }
    }
    let name = executable.rsplit(['/', '\\']).next();
    name.filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| crate::locale::text("自定义命令", "Custom command").to_string())
}

/// Synchronizes the two input entities without treating programmatic backfill as user input.
///
/// @author kongweiguang
fn set_manager_inputs(
    name: &Entity<InputState>,
    command: &Entity<TextareaState>,
    name_value: String,
    command_value: String,
    window: &mut Window,
    cx: &mut Context<CustomAgentLauncherManager>,
) {
    name.update(cx, |input, cx| input.set_value(name_value, window, cx));
    command.update(cx, |input, cx| input.set_value(command_value, window, cx));
}

/// Field labels consume the shared secondary text and relative line height. When scaled down to 200%, there is no cutting occurring.
///
/// @author kongweiguang
fn manager_field_label(zh: &'static str, en: &'static str, theme: ThemeTokens) -> impl IntoElement {
    div()
        .text_size(theme.text_xs)
        .line_height(relative(1.35))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(theme.field_label)
        .child(crate::locale::text(zh, en))
}

#[cfg(test)]
#[path = "../../../tests/unit/custom_agent_launcher_manager.rs"]
mod tests;
