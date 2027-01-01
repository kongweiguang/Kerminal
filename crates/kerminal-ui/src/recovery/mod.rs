//! Native startup recovery window; independently rendered before logging, setting, and normal running services.
//!
//! The view only processes data related to display purposes, without directly accessing the file system, processes, or migration repositories. It simply conveys the user’s intentions through its output.
//!
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::{
    AnyElement, ClickEvent, ClipboardItem, Context, EventEmitter, FocusHandle, IntoElement,
    KeyDownEvent, Render, SharedString, Subscription, Window,
    assets::IconName,
    component::{
        Disableable as _, FocusableExt as _, Icon, Theme as KitTheme,
        button::{Button, ButtonVariants as _},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px, rems,
};
use kerminal_application::{
    data_migration::{DataMigrationInspection, RecoveryAction},
    preferences::{AppColorScheme, InterfaceLanguage, ThemeMode},
};

use crate::{
    locale::{apply_interface_language, text},
    theme::{ThemeTokens, apply_app_theme},
};

mod presentation;

pub(crate) use presentation::{RecoveryHeadline, RecoveryTone};

/// It indicates the actual changes made to the data directory during the recovery process. The description must reflect this reality; any claims of no changes at all should be avoided.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum StartupRecoveryDataState {
    /// No original data has been moved, overwritten, or initialized yet.
    #[default]
    Untouched,
    /// Automatic recovery has been performed, and some changes have been made to the transaction data. It is possible that some files have been moved into the recovery directory.
    PartialMutation { backup_location: Option<String> },
    /// The original directory has been completely moved to the backup directory of the same level. However, the subsequent initialization processes are not yet complete.
    PreviousRootBackedUp { backup_directory_name: String },
}

/// Restores the necessary display inputs for window display, without any changes to file system handles or internal paths.
#[derive(Clone, Debug, Default)]
pub struct StartupRecoveryPresentation {
    /// The data directory displayed to users contains text such as `~/.kerminal`.
    pub data_root_display: String,
    /// Pre-check result: If the pre-check fails, the value will be `None`. The reason for the failure is provided by `headline_error`.
    pub inspection: Option<DataMigrationInspection>,
    /// The reasons for pre-check failures, such as occupied directories or read errors.
    pub headline_error: Option<String>,
    /// Diagnostic JSON data that has been anonymized and can be copied or viewed in a scrollable format.
    pub diagnostic_json: String,
    /// The "Back up and restart" option is only available when the ownership of the data has been confirmed.
    pub allow_backup_and_initialize: bool,
    /// The actual status of changes to the data directory. By default, `Untouched` is used only in scenarios where there have been no changes at all.
    pub data_state: StartupRecoveryDataState,
    /// Does the host allow users to explicitly select independent data directories? If it is true, this security outlet will always be available.
    pub allow_isolated_workspace: bool,
    /// Theme preferences that were read before the startup process began are retained. If these preferences are missing, they will be set according to the system’s defaults, thereby avoiding the need to read the configuration files during the recovery process.
    pub preferred_theme_mode: Option<ThemeMode>,
    /// Language preferences that were read before the system started running; if these preferences are missing, the system’s default language will be used.
    pub preferred_language: Option<InterfaceLanguage>,
}

impl StartupRecoveryPresentation {
    /// Continue to use the existing five required input fields to display the DTO. The new fields will use default values, making it easier for hosts to set up the connections gradually.
    ///
    /// @author kongweiguang
    pub fn new(
        data_root_display: impl Into<String>,
        inspection: Option<DataMigrationInspection>,
        headline_error: Option<String>,
        diagnostic_json: impl Into<String>,
        allow_backup_and_initialize: bool,
    ) -> Self {
        Self {
            data_root_display: data_root_display.into(),
            inspection,
            headline_error,
            diagnostic_json: diagnostic_json.into(),
            allow_backup_and_initialize,
            ..Default::default()
        }
    }
}

/// The recovery operation is in progress; reentrancy is disabled when not idle, and a loading indicator is displayed on the corresponding button.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StartupRecoveryBusyState {
    #[default]
    Idle,
    Retrying,
    Resuming,
    OpeningIsolated,
    BackingUpAndInitializing,
}

/// The recovery window attempts to reconcile user intentions with those of the desktop coordinator. Windows will not automatically close processes or modify disk settings on their own.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StartupRecoveryEvent {
    ActionRequested(RecoveryAction),
    OpenDirectoryRequested,
}

/// The inline feedback injected by the host; errors and confirmations share a fixed height slot, avoiding or eliminating crowded layouts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StartupRecoveryFeedback {
    Error(String),
    Info(String),
}

impl StartupRecoveryFeedback {
    /// Constructing inline feedback based on the reasons for failure.
    ///
    /// @author kongweiguang
    pub fn error(message: impl Into<String>) -> Self {
        Self::Error(message.into())
    }

    /// Constructing inline feedback using non-blocking confirmation messages.
    ///
    /// @author kongweiguang
    pub fn info(message: impl Into<String>) -> Self {
        Self::Info(message.into())
    }
}

/// Independent recovery view can be launched separately. It can be created independently of the regular workbench, logs, and settings services.
pub struct StartupRecoveryView {
    presentation: StartupRecoveryPresentation,
    busy: StartupRecoveryBusyState,
    inline_feedback: Option<StartupRecoveryFeedback>,
    details_expanded: bool,
    backup_confirmation_open: bool,
    copied: bool,
    copied_revision: u64,
    focus_handle: FocusHandle,
    primary_focus_handle: FocusHandle,
    backup_cancel_focus: FocusHandle,
    /// The backup button in the secondary footer retains focus independently. When canceling confirmation, it can accurately return to the trigger button.
    backup_trigger_focus_handle: FocusHandle,
    /// Record whether this confirmation was initiated by the main button or a secondary button, to prevent the focus from jumping to irrelevant controls after cancellation.
    backup_confirmation_trigger: Option<FocusHandle>,
    _appearance_subscription: Subscription,
}

impl StartupRecoveryView {
    /// Create a separate fallback view; prioritize using the preferences already read by the host, and only fall back to the system appearance and language when they are missing.
    ///
    /// @author kongweiguang
    pub fn new(
        presentation: StartupRecoveryPresentation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        if cx.try_global::<KitTheme>().is_none() {
            crate::init(cx);
        }
        let theme_mode = presentation
            .preferred_theme_mode
            .unwrap_or(ThemeMode::System);
        let language = presentation
            .preferred_language
            .unwrap_or(InterfaceLanguage::System);
        apply_interface_language(language, &startup_system_locale());
        apply_app_theme(
            theme_mode,
            AppColorScheme::Kerminal,
            window.appearance(),
            cx,
        );
        let appearance_subscription = cx.observe_window_appearance(window, move |_, window, cx| {
            apply_app_theme(
                theme_mode,
                AppColorScheme::Kerminal,
                window.appearance(),
                cx,
            );
            cx.notify();
        });
        let focus_handle = cx.focus_handle();
        let primary_focus_handle = cx.focus_handle().tab_stop(true);
        let backup_cancel_focus = cx.focus_handle().tab_stop(true);
        let backup_trigger_focus_handle = cx.focus_handle().tab_stop(true);
        let view_entity = cx.entity();
        window.on_window_should_close(cx, move |_window, app| {
            view_entity.update(app, |view, cx| {
                view.request_exit_from_window(cx);
            });
            false
        });
        window.focus(&primary_focus_handle, cx);
        Self {
            presentation,
            busy: StartupRecoveryBusyState::Idle,
            inline_feedback: None,
            details_expanded: false,
            backup_confirmation_open: false,
            copied: false,
            copied_revision: 0,
            focus_handle,
            primary_focus_handle,
            backup_cancel_focus,
            backup_trigger_focus_handle,
            backup_confirmation_trigger: None,
            _appearance_subscription: appearance_subscription,
        }
    }

    /// Refresh the window with the latest pre-check results. Any previous confirmation steps are voided immediately, preventing the submission of backups for directories that have changed.
    ///
    /// @author kongweiguang
    pub fn update_presentation(
        &mut self,
        presentation: StartupRecoveryPresentation,
        cx: &mut Context<Self>,
    ) {
        let changed = self.presentation.data_root_display != presentation.data_root_display
            || self.presentation.inspection != presentation.inspection
            || self.presentation.headline_error != presentation.headline_error
            || self.presentation.diagnostic_json != presentation.diagnostic_json
            || self.presentation.allow_backup_and_initialize
                != presentation.allow_backup_and_initialize
            || self.presentation.data_state != presentation.data_state
            || self.presentation.allow_isolated_workspace != presentation.allow_isolated_workspace;
        self.presentation = presentation;
        self.backup_confirmation_open = false;
        self.backup_confirmation_trigger = None;
        if changed {
            self.copied = false;
            self.copied_revision = self.copied_revision.wrapping_add(1).max(1);
        }
        cx.notify();
    }

    /// Synchronize the progress of operations on the host side; when entering or switching to the busy state, discard old confirmations and errors. After becoming idle, the host will explicitly provide feedback on the results.
    ///
    /// @author kongweiguang
    pub fn set_busy(&mut self, busy: StartupRecoveryBusyState, cx: &mut Context<Self>) {
        let changed = self.busy != busy;
        self.busy = busy;
        if busy != StartupRecoveryBusyState::Idle {
            self.backup_confirmation_open = false;
            self.backup_confirmation_trigger = None;
            if changed {
                self.inline_feedback = None;
            }
        }
        cx.notify();
    }

    /// Set up host-level inline feedback, such as the reasons for retry failures or errors during backup verification.
    ///
    /// @author kongweiguang
    pub fn set_inline_feedback(
        &mut self,
        feedback: Option<StartupRecoveryFeedback>,
        cx: &mut Context<Self>,
    ) {
        self.inline_feedback = feedback;
        cx.notify();
    }

    /// The currently displayed read-only accessor is used by the host to verify the late receipts and window status.
    ///
    /// @author kongweiguang
    pub fn presentation(&self) -> &StartupRecoveryPresentation {
        &self.presentation
    }

    /// Currently in busy state, only read-only access is allowed. New recovery actions can be initiated only when the system is idle.
    ///
    /// @author kongweiguang
    pub fn busy_state(&self) -> StartupRecoveryBusyState {
        self.busy
    }

    /// The current inline feedback is accessible only through read-only access.
    ///
    /// @author kongweiguang
    pub fn inline_feedback(&self) -> Option<&StartupRecoveryFeedback> {
        self.inline_feedback.as_ref()
    }

    /// Should the technical details be displayed? By default, they are hidden to keep the homepage clean and tidy.
    ///
    /// @author kongweiguang
    pub fn is_details_expanded(&self) -> bool {
        self.details_expanded
    }

    /// Whether the backup confirmation bar is expanded; used by the host or for testing to confirm the status of the two-step gate.
    ///
    /// @author kongweiguang
    pub fn is_backup_confirmation_open(&self) -> bool {
        self.backup_confirmation_open
    }

    /// Exit can be initiated through the window close button or system shutdown events. Operations during transmission process are ignored to prevent interruption of the writing transaction.
    ///
    /// @author kongweiguang
    fn request_exit_from_window(&mut self, cx: &mut Context<Self>) {
        if self.busy != StartupRecoveryBusyState::Idle {
            return;
        }
        cx.emit(StartupRecoveryEvent::ActionRequested(RecoveryAction::Exit));
    }

    /// Both primary and secondary buttons are processed in the same way. The backup action only triggers an inline confirmation process; no actual write request is sent.
    ///
    /// @author kongweiguang
    fn request_action(
        &mut self,
        action: RecoveryAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy != StartupRecoveryBusyState::Idle {
            return;
        }
        match action {
            RecoveryAction::CopyDiagnostics => self.copy_diagnostics(cx),
            RecoveryAction::OpenDataDirectory => {
                cx.emit(StartupRecoveryEvent::OpenDirectoryRequested);
            }
            RecoveryAction::BackupAndInitialize => {
                if !self.presentation.allow_backup_and_initialize {
                    return;
                }
                let trigger = if presentation::primary_action(&self.presentation)
                    == RecoveryAction::BackupAndInitialize
                {
                    self.primary_focus_handle.clone()
                } else {
                    self.backup_trigger_focus_handle.clone()
                };
                self.backup_confirmation_trigger = Some(trigger);
                self.backup_confirmation_open = true;
                self.inline_feedback = None;
                window.focus(&self.backup_cancel_focus, cx);
                cx.notify();
            }
            RecoveryAction::Exit => {
                cx.emit(StartupRecoveryEvent::ActionRequested(RecoveryAction::Exit));
            }
            RecoveryAction::OpenIsolatedWorkspace => {
                if !self.presentation.allow_isolated_workspace {
                    return;
                }
                cx.emit(StartupRecoveryEvent::ActionRequested(action));
            }
            RecoveryAction::Retry | RecoveryAction::ResumeTransaction => {
                cx.emit(StartupRecoveryEvent::ActionRequested(action));
            }
        }
    }

    /// Confirm the backup and start the process anew. Wait until the confirmation message is dismissed before handing over the instructions to the desktop coordinator for execution.
    ///
    /// @author kongweiguang
    fn confirm_backup_and_initialize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy != StartupRecoveryBusyState::Idle
            || !self.backup_confirmation_open
            || !self.presentation.allow_backup_and_initialize
        {
            return;
        }
        self.backup_confirmation_open = false;
        self.backup_confirmation_trigger = None;
        window.focus(&self.primary_focus_handle, cx);
        cx.emit(StartupRecoveryEvent::ActionRequested(
            RecoveryAction::BackupAndInitialize,
        ));
        cx.notify();
    }

    /// Cancel the inline confirmation and return to the keyboard position before the trigger occurred. No file changes will be made as a result.
    ///
    /// @author kongweiguang
    fn cancel_backup_confirmation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.backup_confirmation_open {
            return;
        }
        self.backup_confirmation_open = false;
        let trigger = self.backup_confirmation_trigger.take();
        if let Some(trigger) = trigger {
            window.focus(&trigger, cx);
        } else {
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
    }

    /// The data is written to the system clipboard and a temporary confirmation message is displayed. The generation timer prevents the system from closing new copies due to time constraints.
    ///
    /// @author kongweiguang
    fn copy_diagnostics(&mut self, cx: &mut Context<Self>) {
        if self.presentation.diagnostic_json.trim().is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(
            self.presentation.diagnostic_json.clone(),
        ));
        self.copied = true;
        self.copied_revision = self.copied_revision.wrapping_add(1).max(1);
        let revision = self.copied_revision;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |view, cx| {
                if view.copied_revision == revision && view.copied {
                    view.copied = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// The native title bar is also rendered. Windows uses the same system button placement as found in the workbench interface. For other platforms, the Kit TitleBar framework is used instead.
    ///
    /// @author kongweiguang
    fn render_title_bar(
        &self,
        theme: &ThemeTokens,
        window: &Window,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        let title_content = div()
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .text_color(theme.foreground)
            .child("Kerminal")
            .child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(text("数据恢复", "Data recovery")),
            )
            .into_any_element();
        #[cfg(target_os = "windows")]
        {
            crate::root::windows_title_bar::windows_workbench_title_bar(
                title_content,
                None,
                theme.materials.chrome,
                *theme,
                window,
            )
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = window;
            let view = _cx.entity();
            gpui_kit::component::TitleBar::new()
                .h(px(36.))
                .bg(theme.materials.chrome)
                .border_b_1()
                .border_color(theme.border)
                .on_close_window(move |_: &ClickEvent, _window, app| {
                    view.update(app, |view, cx| view.request_exit_from_window(cx));
                })
                .child(title_content)
                .into_any_element()
        }
    }

    /// The title area only displays the text descriptions and a statement indicating that the original file remains intact. Any error codes related to the internal processing are not included in the main title.
    ///
    /// @author kongweiguang
    fn render_header(&self, theme: &ThemeTokens, headline: &RecoveryHeadline) -> AnyElement {
        let tone_color = match headline.tone {
            RecoveryTone::Error => theme.error,
            RecoveryTone::Warning => theme.warning,
            RecoveryTone::Accent => theme.accent,
        };
        div()
            .id("startup-recovery-header")
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .child(
                        Icon::new(presentation::tone_icon(headline.tone))
                            .size(theme.text_title)
                            .text_color(tone_color),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(theme.text_title)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(headline.title.clone()),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(rems(0.25))
                    .text_size(theme.text_sm)
                    .child(
                        div()
                            .text_color(theme.foreground)
                            .child(headline.body.clone()),
                    )
                    .child(
                        div()
                            .text_color(theme.muted)
                            .child(headline.reassurance.clone()),
                    ),
            )
            .into_any_element()
    }

    /// In the summary area, a single weak surface is used to store directories, states, paths, etc. The content is truncated at equal widths, while the tooltips remain intact.
    ///
    /// @author kongweiguang
    fn render_summary(&self, theme: &ThemeTokens, mono_font: &SharedString) -> AnyElement {
        let data_root = {
            let trimmed = self.presentation.data_root_display.trim();
            if trimmed.is_empty() {
                text("未知数据目录", "Unknown data folder")
            } else {
                SharedString::from(trimmed.to_owned())
            }
        };
        let data_root_tooltip = data_root.clone();
        let status = presentation::status_summary(&self.presentation);
        let key_width = rems(7.);
        div()
            .id("startup-recovery-summary")
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .p(theme.metrics.panel_padding)
            .rounded(theme.radius)
            .bg(theme.muted_surface())
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_start()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .w(key_width)
                            .flex_shrink_0()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(text("数据目录", "Data folder")),
                    )
                    .child(
                        div()
                            .id("startup-recovery-data-root")
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_family(mono_font.clone())
                            .text_size(theme.text_xs)
                            .text_color(theme.foreground)
                            .tooltip(move |window, cx| {
                                Tooltip::new(data_root_tooltip.clone()).build(window, cx)
                            })
                            .child(data_root),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_start()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .w(key_width)
                            .flex_shrink_0()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(text("当前状态", "Current status")),
                    )
                    .child(
                        div()
                            .id("startup-recovery-status")
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(theme.text_sm)
                            .text_color(theme.foreground)
                            .child(status),
                    ),
            )
            .into_any_element()
    }

    /// Tool actions should be performed in a lightweight manner. The process of confirmation for copying requires a fixed width slot; no buttons may be displaced due to the appearance or disappearance of this slot.
    ///
    /// @author kongweiguang
    fn render_utility_row(&self, theme: &ThemeTokens, cx: &mut Context<Self>) -> AnyElement {
        let open_label = text("打开数据目录", "Open data folder");
        let copy_label = text("复制诊断信息", "Copy diagnostics");
        let can_copy = !self.presentation.diagnostic_json.trim().is_empty();
        let copy_confirmation = if self.copied {
            text("已复制", "Copied")
        } else {
            SharedString::from("")
        };
        div()
            .id("startup-recovery-utility-row")
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(theme.metrics.gap)
            .child(
                Button::new("startup-recovery-open-directory")
                    .compact()
                    .ghost()
                    .icon(IconName::FolderOpen)
                    .label(open_label.clone())
                    .accessibility_label(open_label)
                    .disabled(self.busy != StartupRecoveryBusyState::Idle)
                    .tab_stop(true)
                    .focus_ring(true)
                    .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                        view.request_action(RecoveryAction::OpenDataDirectory, window, cx);
                    })),
            )
            .child(
                Button::new("startup-recovery-copy-diagnostics")
                    .compact()
                    .ghost()
                    .icon(IconName::Copy)
                    .label(copy_label.clone())
                    .accessibility_label(copy_label)
                    .disabled(!can_copy)
                    .tab_stop(true)
                    .focus_ring(true)
                    .on_click(cx.listener(|view, _: &ClickEvent, _window, cx| {
                        view.copy_diagnostics(cx);
                    })),
            )
            .child(div().flex_1().min_w(px(0.)))
            .child(
                div()
                    .id("startup-recovery-copy-confirmation")
                    .min_w(rems(4.5))
                    .flex()
                    .justify_end()
                    .text_size(theme.text_xs)
                    .text_color(theme.success)
                    .child(copy_confirmation),
            )
            .into_any_element()
    }

    /// Technical details are folded by default. When expanded, the structured problem list and bounded diagnostic blocks will scroll independently, ensuring that the entire window does not occupy too much space within the viewport.
    ///
    /// @author kongweiguang
    fn render_details(
        &self,
        theme: &ThemeTokens,
        mono_font: &SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let toggle_label = text("技术诊断", "Technical diagnostics");
        let toggle_icon = if self.details_expanded {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        };
        let mut column = div()
            .id("startup-recovery-details-section")
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .child(
                Button::new("startup-recovery-details-toggle")
                    .compact()
                    .ghost()
                    .icon(toggle_icon)
                    .label(toggle_label.clone())
                    .accessibility_label(toggle_label)
                    .aria_expanded(self.details_expanded)
                    .tab_stop(true)
                    .focus_ring(true)
                    .on_click(cx.listener(|view, _: &ClickEvent, _window, cx| {
                        view.details_expanded = !view.details_expanded;
                        cx.notify();
                    })),
            );
        if !self.details_expanded {
            return column.into_any_element();
        }

        let rows = self
            .presentation
            .inspection
            .as_ref()
            .map(presentation::issue_rows)
            .unwrap_or_default();
        let mut details = div()
            .id("startup-recovery-details")
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .p(theme.metrics.panel_padding)
            .rounded(theme.radius)
            .bg(theme.muted_surface());
        if let Some(summary) = self
            .presentation
            .inspection
            .as_ref()
            .map(presentation::technical_summary)
        {
            details = details.child(
                div()
                    .id("startup-recovery-technical-summary")
                    .debug_selector(|| "startup-recovery-technical-summary".to_owned())
                    .w_full()
                    .min_w(px(0.))
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(summary),
            );
        }
        if rows.is_empty() {
            details = details.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(text(
                        "没有更多诊断条目。",
                        "No additional diagnostic entries.",
                    )),
            );
        } else {
            for (index, row) in rows.into_iter().enumerate() {
                let presentation::RecoveryIssueRow {
                    subsystem,
                    description,
                    relative_path,
                } = row;
                let path_tooltip = relative_path.clone();
                details = details.child(
                    div()
                        .id(format!("startup-recovery-issue-{index}"))
                        .w_full()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(rems(0.25))
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(subsystem),
                        )
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .text_color(theme.foreground)
                                .child(description),
                        )
                        .when_some(relative_path, |row_element, path| {
                            row_element.child(
                                div()
                                    .id(format!("startup-recovery-issue-path-{index}"))
                                    .w_full()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .font_family(mono_font.clone())
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .when_some(path_tooltip, |element, tooltip| {
                                        element.tooltip(move |window, cx| {
                                            Tooltip::new(tooltip.clone()).build(window, cx)
                                        })
                                    })
                                    .child(path),
                            )
                        }),
                );
            }
        }

        let diagnostic = if self.presentation.diagnostic_json.trim().is_empty() {
            text("暂无诊断信息。", "No diagnostic details available.")
        } else {
            SharedString::from(self.presentation.diagnostic_json.clone())
        };
        let diagnostic_lines = diagnostic
            .split('\n')
            .map(|line| {
                let display = if line.is_empty() { " " } else { line };
                div()
                    .whitespace_normal()
                    .child(SharedString::from(display.to_owned()))
            })
            .collect::<Vec<_>>();
        details = details.child(
            div()
                .w_full()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(theme.metrics.gap)
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(text("诊断信息", "Diagnostic details")),
                )
                .child(
                    div()
                        .id("startup-recovery-diagnostic")
                        .debug_selector(|| "startup-recovery-diagnostic".to_owned())
                        .w_full()
                        .min_w(px(0.))
                        .max_h(rems(12.))
                        .overflow_y_scroll()
                        .p(theme.metrics.gap)
                        .rounded(theme.radius_sm)
                        .bg(theme.code_surface())
                        .font_family(mono_font.clone())
                        .text_size(theme.text_xs)
                        .text_color(theme.foreground)
                        .flex()
                        .flex_col()
                        .children(diagnostic_lines),
                ),
        );
        column = column.child(details);
        column.into_any_element()
    }

    /// The host has feedback that retains a fixed height for the slots. The error is displayed on the inside, and the bottom area in the middle is never squeezed.
    ///
    /// @author kongweiguang
    fn render_feedback(&self, theme: &ThemeTokens) -> AnyElement {
        let feedback = match self.inline_feedback.as_ref() {
            Some(StartupRecoveryFeedback::Error(message)) => Some((message.clone(), theme.error)),
            Some(StartupRecoveryFeedback::Info(message)) => Some((message.clone(), theme.success)),
            None => None,
        };
        let feedback_height = theme.metrics.control_height + theme.metrics.gap;
        let mut slot = div()
            .id("startup-recovery-feedback-slot")
            .debug_selector(|| "startup-recovery-feedback-slot".to_owned())
            .w_full()
            .min_w(px(0.))
            .h(feedback_height)
            .max_h(feedback_height)
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_start();
        if let Some((message, color)) = feedback {
            slot = slot.child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .whitespace_normal()
                    .text_size(theme.text_xs)
                    .text_color(color)
                    .child(SharedString::from(message)),
            );
        }
        slot.into_any_element()
    }

    /// The inline confirmation message explains the true consequences of “moving the original directory instead of deleting it”. Both canceling and confirming remain accessible via the keyboard.
    ///
    /// @author kongweiguang
    fn render_confirmation(&self, theme: &ThemeTokens, cx: &mut Context<Self>) -> AnyElement {
        let cancel_label = text("取消", "Cancel");
        let confirm_label = text("确认备份并启动", "Back up and start fresh");
        div()
            .id("startup-recovery-backup-confirmation")
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .p(theme.metrics.panel_padding)
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.warning.opacity(0.35))
            .bg(theme.muted_surface())
            .child(
                div()
                    .text_size(theme.text_sm)
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(text(
                        "确认备份并全新启动？",
                        "Back up and start fresh?",
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(rems(0.25))
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(text(
                        "原目录将被完整移动到同级时间戳备份目录，不会删除任何原始文件。",
                        "The original folder will be moved intact to a timestamped backup folder next to it. No original files will be deleted.",
                    ))
                    .child(text(
                        "随后将在原位置初始化干净的配置，并立即打开 Kerminal。",
                        "A clean configuration will then be initialized in the original location and Kerminal will open immediately.",
                    )),
            )
            .child(
                crate::ui_surface::dialog_actions(*theme)
                    .w_full()
                    .child(
                        Button::new("startup-recovery-backup-cancel")
                            .outline()
                            .label(cancel_label.clone())
                            .accessibility_label(cancel_label)
                            .track_focus(&self.backup_cancel_focus)
                            .tab_stop(true)
                            .focus_ring(true)
                            .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                view.cancel_backup_confirmation(window, cx);
                            })),
                    )
                    .child(
                        Button::new("startup-recovery-backup-confirm")
                            .primary()
                            .label(confirm_label.clone())
                            .accessibility_label(confirm_label)
                            .tab_stop(true)
                            .focus_ring(true)
                            .disabled(self.busy != StartupRecoveryBusyState::Idle)
                            .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                view.confirm_backup_and_initialize(window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    /// Action buttons share the same icon slots and loading rules. The main button uses the standard semantics for triggering actions, while the rest remain inactive.
    ///
    /// @author kongweiguang
    fn render_action_button(
        &self,
        action: RecoveryAction,
        primary: bool,
        actions_disabled: bool,
        cx: &mut Context<Self>,
    ) -> Button {
        let label = presentation::action_label(action);
        let is_loading = self.busy != StartupRecoveryBusyState::Idle
            && self.busy == presentation::busy_state_for_action(action);
        let disabled = actions_disabled && !is_loading;
        let button = Button::new(action_button_id(action))
            .icon(presentation::action_icon(action))
            .label(label.clone())
            .accessibility_label(label)
            .tab_stop(true)
            .focus_ring(true)
            .loading(is_loading)
            .disabled(disabled)
            .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                view.request_action(action, window, cx);
            }));
        match (primary, action) {
            (true, _) => button.primary().track_focus(&self.primary_focus_handle),
            (false, RecoveryAction::BackupAndInitialize) => button
                .outline()
                .track_focus(&self.backup_trigger_focus_handle),
            (false, RecoveryAction::Exit) => button.ghost(),
            (false, _) => button.outline(),
        }
    }

    /// The bottom action area remains configured as “left-side secondary, right-side primary submission”. The narrow window will automatically wrap text when necessary, and the recovery path is not hidden.
    ///
    /// @author kongweiguang
    fn render_footer(
        &self,
        theme: &ThemeTokens,
        primary: RecoveryAction,
        secondary: &[RecoveryAction],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let actions_disabled =
            self.busy != StartupRecoveryBusyState::Idle || self.backup_confirmation_open;
        let mut secondary_group = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(theme.metrics.gap);
        for action in secondary {
            secondary_group = secondary_group.child(self.render_action_button(
                *action,
                false,
                actions_disabled,
                cx,
            ));
        }
        div()
            .id("startup-recovery-footer")
            .debug_selector(|| "startup-recovery-footer".to_owned())
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme.metrics.gap)
            .pt(theme.metrics.section_gap)
            .border_t_1()
            .border_color(theme.border)
            .child(secondary_group)
            .child(div().flex_shrink_0().child(self.render_action_button(
                primary,
                true,
                actions_disabled,
                cx,
            )))
            .into_any_element()
    }
}

impl EventEmitter<StartupRecoveryEvent> for StartupRecoveryView {}

impl Render for StartupRecoveryView {
    /// The root view only includes the title bar, the content column that is centered horizontally, and the fixed bottom buttons. The first frame does not read any settings or invoke any services.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let ui_font_family = cx.read_global::<KitTheme, _>(|theme, _| theme.font_family.clone());
        let mono_font = cx.read_global::<KitTheme, _>(|theme, _| theme.mono_font_family.clone());
        let headline = presentation::headline(&self.presentation);
        let primary = presentation::primary_action(&self.presentation);
        let secondary = presentation::secondary_actions(&self.presentation, primary);
        let title_bar = self.render_title_bar(&theme, window, cx);

        let content = div()
            .id("startup-recovery-content-column")
            .w_full()
            .max_w(rems(34.))
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(theme.metrics.section_gap)
            .child(self.render_header(&theme, &headline))
            .child(self.render_summary(&theme, &mono_font))
            .child(self.render_utility_row(&theme, cx))
            .child(self.render_details(&theme, &mono_font, cx))
            .child(self.render_feedback(&theme))
            .when(self.backup_confirmation_open, |column| {
                column.child(self.render_confirmation(&theme, cx))
            })
            .child(self.render_footer(&theme, primary, &secondary, cx));

        let scroll_area = div()
            .id("startup-recovery-scroll")
            .debug_selector(|| "startup-recovery-scroll".to_owned())
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .overflow_y_scroll()
            .child(
                div()
                    .id("startup-recovery-centered")
                    .w_full()
                    .min_h_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .px(theme.metrics.dialog_padding)
                    .py(theme.metrics.section_gap)
                    .child(content),
            );

        div()
            .id("startup-recovery-view")
            .size_full()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                if event.is_held || !event.keystroke.key.eq_ignore_ascii_case("escape") {
                    return;
                }
                if view.backup_confirmation_open {
                    view.cancel_backup_confirmation(window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                } else if view.details_expanded {
                    view.details_expanded = false;
                    cx.notify();
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.background)
            .text_color(theme.foreground)
            .font_family(ui_font_family)
            .text_size(theme.text_body)
            .child(title_bar)
            .child(scroll_area)
    }
}

/// The stable position of the action buttons remains unchanged, regardless of whether they are in the primary or secondary position. This prevents the focus and element state from being re-established after updates.
///
/// @author kongweiguang
fn action_button_id(action: RecoveryAction) -> &'static str {
    match action {
        RecoveryAction::Retry => "startup-recovery-action-retry",
        RecoveryAction::ResumeTransaction => "startup-recovery-action-resume",
        RecoveryAction::OpenIsolatedWorkspace => "startup-recovery-action-isolated",
        RecoveryAction::BackupAndInitialize => "startup-recovery-action-backup",
        RecoveryAction::OpenDataDirectory => "startup-recovery-action-open-directory",
        RecoveryAction::CopyDiagnostics => "startup-recovery-action-copy-diagnostics",
        RecoveryAction::Exit => "startup-recovery-action-exit",
    }
}

/// Restore the system language source that was not injected before the window creation. Windows
/// directly reads the user's default BCP-47 locale, while other platforms read the standard locale
/// environment variables. Ultimately, it reverts to the current Kit locale.
///
/// @author kongweiguang
fn startup_system_locale() -> String {
    #[cfg(target_os = "windows")]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetUserDefaultLocaleName(lp_locale_name: *mut u16, cch_locale_name: i32) -> i32;
        }
        let mut buffer = [0u16; 85];
        // SECURITY: The length of the buffer is fixed at Windows’ LOCALE_NAME_MAX_LENGTH. System calls only write within this range.
        let length = unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32) };
        if length > 0 {
            let end = (length as usize).saturating_sub(1).min(buffer.len());
            let locale = String::from_utf16_lossy(&buffer[..end]);
            if !locale.trim().is_empty() {
                return locale;
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(value) = std::env::var(key) {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_owned();
                }
            }
        }
    }
    let current = gpui_kit::component::locale().to_string();
    if current.trim().is_empty() {
        "en-US".to_owned()
    } else {
        current
    }
}

#[cfg(test)]
#[path = "../../tests/unit/recovery_view.rs"]
mod tests;
