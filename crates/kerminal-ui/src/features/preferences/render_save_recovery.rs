//! Fixed error feedback for settings transactions; recovery is still handled by the original preferences owner and typed use cases.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, IntoElement,
    component::{Disableable as _, button::Button},
    div,
    prelude::*,
    px,
};

use super::{
    DraftStatus,
    panel::{PreferencesPanel, PreferencesSection},
};
use crate::theme::ThemeTokens;

impl PreferencesPanel {
    /// Error feedback is independent of the content scroll; the terminal keeps its existing fixed bottom bar, avoiding two error notifications for one transaction.
    /// Takes no space when there is no error; ordinary business status and success notifications remain the original pages' responsibility.
    /// @author kongweiguang
    pub(super) fn render_save_recovery(
        &self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let state = self.settings.as_ref()?.status();
        if self.section == PreferencesSection::Terminal
            || (self.settings_error.is_none()
                && !matches!(
                    state,
                    DraftStatus::Failed
                        | DraftStatus::ExternalConflict
                        | DraftStatus::OutcomeUnknown
                ))
        {
            return None;
        }
        let fallback = match state {
            DraftStatus::OutcomeUnknown => crate::locale::text(
                "保存结果尚未确认。更改已保留，请读回核对。",
                "The save outcome is unconfirmed. Your changes are preserved; read back to verify.",
            ),
            DraftStatus::ExternalConflict => crate::locale::text(
                "设置已在外部更改。更改已保留，请读回核对。",
                "Settings changed externally. Your changes are preserved; read back to verify.",
            ),
            _ => crate::locale::text(
                "未能保存。更改已保留，可重试。",
                "Could not save. Your changes are preserved; you can retry.",
            ),
        };
        let message = self
            .settings_error
            .clone()
            .unwrap_or_else(|| fallback.to_string());
        Some(
            div()
                .id("preferences-save-recovery")
                .w_full()
                .flex_shrink_0()
                .border_t_1()
                .border_color(theme.border)
                .bg(theme.content_surface())
                .px(gpui_kit::rems(super::layout::SETTINGS_PAGE_PAD_X_REMS))
                .py(theme.metrics.gap)
                .flex()
                .justify_center()
                .child(
                    div()
                        .w_full()
                        .max_w(gpui_kit::rems(
                            super::layout::SETTINGS_CONTENT_MAX_WIDTH_REMS,
                        ))
                        .min_w(px(0.))
                        .flex()
                        .items_center()
                        .gap(theme.metrics.gap)
                        .text_size(theme.text_xs)
                        .text_color(theme.error)
                        .child(
                            div()
                                .id("preferences-save-recovery-message")
                                .flex_1()
                                .min_w_0()
                                .max_h(px(96.))
                                .overflow_y_scroll()
                                .child(message),
                        )
                        .when_some(self.render_save_recovery_action(cx), |row, action| {
                            row.child(action)
                        }),
                )
                .into_any_element(),
        )
    }

    /// Retry saving only on definite failure; conflicts and unknown outcomes only trigger read-back, and the busy state is released in the original request receipt.
    /// The terminal keeps the original stable button identity; focus is returned to the content immediately after acceptance, avoiding stale focus when a success removes the button.
    /// @author kongweiguang
    pub(super) fn render_save_recovery_action(&self, cx: &mut Context<Self>) -> Option<Button> {
        let draft = self.settings.as_ref()?;
        match draft.status() {
            DraftStatus::Failed
                if draft.is_dirty()
                    && self.settings_input_errors.is_empty()
                    && !self.settings_issues.iter().any(|issue| issue.blocks_save())
                    && !self.settings_controls_locked() =>
            {
                let id = if self.section == PreferencesSection::Terminal {
                    "terminal-retry-save"
                } else {
                    "preferences-retry-save"
                };
                Some(
                    Button::new(id)
                        .compact()
                        .outline()
                        .label(crate::locale::text("重试保存", "Retry save"))
                        .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                            if panel.save_settings(cx) {
                                window.focus(&panel.settings_content_focus, cx);
                            }
                        })),
                )
            }
            DraftStatus::OutcomeUnknown | DraftStatus::ExternalConflict => Some(
                Button::new("preferences-read-back-settings")
                    .compact()
                    .outline()
                    .label(crate::locale::text("读回核对", "Read back"))
                    .loading(self.settings_readback_running)
                    .disabled(self.loading_settings || self.settings_readback_running)
                    .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                        panel.recover_pending_settings_on_open(cx);
                        window.focus(&panel.settings_content_focus, cx);
                    })),
            ),
            _ => None,
        }
    }
}
