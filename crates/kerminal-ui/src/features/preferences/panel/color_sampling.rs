//! Color-well sampling requests belong to the current rule editing session; late results are rejected after close or cancel.
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use gpui_kit::{Context, Entity, Window, component::color_picker::ColorPickerState};
use kerminal_application::preferences::color_sampler::{ColorSampleOutcome, ScreenColorSampler};

use crate::primitives::RequestGate;

use super::PreferencesPanel;

#[derive(Default)]
pub(super) struct ScreenColorSamplingState {
    service: Option<Arc<dyn ScreenColorSampler>>,
    gate: RequestGate,
}

impl ScreenColorSamplingState {
    /// Cancel only revokes the current in-flight sample, reusing the `RequestGate` generation bump to reject late results from writing into a new rule.
    ///
    /// @author kongweiguang
    pub(super) fn cancel(&mut self) -> bool {
        if !self.gate.has_active() {
            return false;
        }
        self.gate.cancel();
        true
    }
}

impl PreferencesPanel {
    /// The composition root injects the one-shot capability; without platform support, no substitute system service is constructed locally.
    pub(crate) fn attach_screen_color_sampler(
        &mut self,
        service: Option<Arc<dyn ScreenColorSampler>>,
    ) {
        self.screen_color_sampling.service = service;
    }

    /// The pick request freezes the rule identity and the platform only returns RGB; the final change still follows the color well's original draft event chain.
    pub(in crate::features::preferences) fn sample_keyword_screen_color(
        &mut self,
        picker: Entity<ColorPickerState>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_controls_locked() || self.keyword_editor.save_pending.is_some() {
            return;
        }
        let Some(rule_id) = self
            .keyword_editor
            .session
            .as_ref()
            .map(|session| session.draft.id.clone())
        else {
            return;
        };
        let Some(service) = self.screen_color_sampling.service.clone() else {
            self.keyword_editor.error = Some(
                crate::locale::text(
                    "屏幕取色服务不可用。",
                    "Screen color sampling is unavailable.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        let ticket = self.screen_color_sampling.gate.begin();
        let cancellation = ticket.clone_token();
        picker.update(cx, |picker, cx| picker.set_open(false, cx));
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result =
                executor
                    .run(move |_| async move {
                        service.sample(Duration::from_secs(30), cancellation).await
                    })
                    .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                if !panel.screen_color_sampling.gate.accepts(&ticket) {
                    return;
                }
                panel.screen_color_sampling.gate.cancel();
                if panel
                    .keyword_editor
                    .session
                    .as_ref()
                    .is_none_or(|session| session.draft.id != rule_id)
                {
                    return;
                }
                match result {
                    Ok(ColorSampleOutcome::Selected(color)) => {
                        let rgb = (u32::from(color.red) << 16)
                            | (u32::from(color.green) << 8)
                            | u32::from(color.blue);
                        picker.update(cx, |picker, cx| {
                            picker.update_color(gpui_kit::rgb(rgb).into(), window, cx)
                        });
                    }
                    Ok(ColorSampleOutcome::Cancelled(_)) => {}
                    Err(error) => panel.keyword_editor.error = Some(super::localized_error(&error)),
                }
                cx.notify();
            });
        })
        .detach();
    }
}
