//! Shell scan results and overwrite confirmation reuse the Profile write gate, avoiding bypassing the existing draft and revision flow.
//!
//! @author kongweiguang

use gpui_kit::{
    Anchor, Context, Window,
    component::{WindowExt as _, notification::Notification},
};
use kerminal_application::{
    AppResult, PublicErrorCode,
    preferences::{ProfileScanConflict, ProfileScanReport},
};
use kerminal_domain::preferences::ConfigurationMode;

use super::{PreferencesEvent, PreferencesPanel};
use crate::features::preferences::DraftStatus;
use crate::primitives::{RequestGate, RequestTicket};

#[derive(Default)]
pub(in crate::features::preferences) struct ProfileScanState {
    gate: RequestGate,
    active_ticket: Option<RequestTicket>,
    pub(in crate::features::preferences) conflicts: Vec<ProfileScanConflict>,
    pub(in crate::features::preferences) requires_readback: bool,
}

impl PreferencesPanel {
    /// Scanning or overwriting is only allowed when the draft can be safely refreshed; even inputs that cannot be parsed yet must not be replaced.
    /// @author kongweiguang
    pub(in crate::features::preferences) fn can_rescan_profiles(&self) -> bool {
        self.recovery.mode != ConfigurationMode::ReadOnlyRecovery
            && !self.profile_operation_running
            && !self.loading_profiles
            && !self.profile_scan.requires_readback
            && self.profile_input_errors.is_empty()
            && self.profile_draft.as_ref().is_none_or(|draft| {
                !draft.is_dirty()
                    && !matches!(
                        draft.status(),
                        DraftStatus::Saving
                            | DraftStatus::OutcomeUnknown
                            | DraftStatus::ExternalConflict
                    )
            })
    }

    /// Only the scan button shows busy state; other Profile writes share the operation gate and do not build a separate executor.
    /// @author kongweiguang
    pub(in crate::features::preferences) fn rescan_profiles_running(&self) -> bool {
        self.profile_scan.active_ticket.is_some()
    }

    /// Scanning and configuration writes complete in the shared executor; leaving the page only requests cancellation without discarding already-submitted receipts.
    /// @author kongweiguang
    pub(in crate::features::preferences) fn rescan_profiles(&mut self, cx: &mut Context<Self>) {
        if !self.can_rescan_profiles() {
            return;
        }
        let ticket = self.profile_scan.gate.begin();
        let cancellation = ticket.clone_token();
        self.profile_scan.active_ticket = Some(ticket);
        self.profile_scan.conflicts.clear();
        self.profile_operation_running = true;
        let service = self.profiles.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |cancel| async move {
                    service.rescan_system_profiles(cancel).await
                })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                panel.finish_profile_scan(result, window, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Cancellation only blocks writes that have not started; operations already in the repository must still read the real result.
    /// @author kongweiguang
    pub(super) fn cancel_profile_scan(&self) {
        if let Some(ticket) = &self.profile_scan.active_ticket {
            ticket.cancellation().cancel();
        }
    }

    /// Refresh the directory even on partial success; unknown outcomes require an explicit read-back, and further writes or automatic retries are forbidden.
    /// @author kongweiguang
    fn finish_profile_scan(
        &mut self,
        result: AppResult<ProfileScanReport>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cancelled = self
            .profile_scan
            .active_ticket
            .take()
            .is_some_and(|ticket| ticket.is_cancelled());
        self.profile_operation_running = false;
        let (added, skipped, conflicts, stopped) = match result {
            Ok(report) => {
                let (added, skipped) = (report.added(), report.skipped());
                let (conflicts, stopped) = report.into_review();
                (added, skipped, conflicts, stopped)
            }
            Err(error) => (0, 0, Vec::new(), Some(error)),
        };
        let code = stopped
            .as_ref()
            .map(kerminal_application::AppError::public_code);
        if !cancelled
            && !matches!(
                code,
                Some(PublicErrorCode::OutcomeUnknown | PublicErrorCode::Cancelled)
            )
        {
            self.profile_scan.conflicts = conflicts;
        }
        if added > 0 {
            cx.emit(PreferencesEvent::ProfilesChanged);
        }
        if code == Some(PublicErrorCode::OutcomeUnknown) {
            self.profile_scan.requires_readback = true;
            let message = crate::locale::text(
                format!("已新增 {added} 项；有一项写入结果未知，请重新读取 Profile 列表核对。"),
                format!(
                    "{added} added. One write result is unknown. Reload profiles to verify it."
                ),
            );
            self.status = Some(message.to_string());
            notify_profile_scan(Notification::warning(message), window, cx);
        } else {
            if added > 0 || code == Some(PublicErrorCode::Conflict) {
                self.load_profiles_again(cx);
            }
            if cancelled || code == Some(PublicErrorCode::Cancelled) {
                if added > 0 {
                    notify_profile_scan(
                        Notification::info(crate::locale::text(
                            format!("扫描已取消，已新增的 {added} 项已保留。"),
                            format!(
                                "Scan cancelled. The {added} profiles already added were kept."
                            ),
                        )),
                        window,
                        cx,
                    );
                }
            } else if let Some(error) = stopped {
                let reason = super::localized_error(&error);
                notify_profile_scan(
                    Notification::error(crate::locale::text(
                        format!("扫描中止，已新增 {added} 项：{reason}"),
                        format!("Scan stopped after adding {added}: {reason}"),
                    )),
                    window,
                    cx,
                );
            } else {
                let conflicts = self.profile_scan.conflicts.len();
                let summary = if added == 0 && conflicts == 0 && skipped == 0 {
                    crate::locale::text(
                        "没有新的 Shell 或需要更新的 Profile。",
                        "No new shells or profile updates found.",
                    )
                } else {
                    crate::locale::text(
                        format!("新增 {added} 项，待确认 {conflicts} 项，跳过 {skipped} 项。"),
                        format!("{added} added, {conflicts} to review, {skipped} skipped."),
                    )
                };
                notify_profile_scan(Notification::info(summary), window, cx);
            }
        }
        cx.notify();
    }

    /// After user confirmation, install the original revision and new startup fields, then reuse the original save flow to handle conflicts, failures, and unknown outcomes.
    /// @author kongweiguang
    pub(in crate::features::preferences) fn overwrite_scanned_profile(
        &mut self,
        conflict: ProfileScanConflict,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_rescan_profiles()
            || !self.profile_scan.conflicts.iter().any(|pending| {
                pending.current().profile.id == conflict.current().profile.id
                    && pending.current().revision == conflict.current().revision
                    && pending.suggested() == conflict.suggested()
            })
        {
            return;
        }
        self.profile_scan
            .conflicts
            .retain(|pending| pending.current().profile.id != conflict.current().profile.id);
        self.install_profile(conflict.current().clone(), window, cx);
        let suggested = conflict.suggested();
        if self
            .profile_draft
            .as_mut()
            .is_some_and(|draft| draft.replace_value(suggested.clone()).is_ok())
        {
            self.sync_profile_inputs(suggested, window, cx);
            self.save_profile(cx);
        }
    }
}

/// Scan results reuse the same notification placement, avoiding stacked banners covering the close button at the top-right of the settings window.
/// @author kongweiguang
fn notify_profile_scan(
    notification: Notification,
    window: &mut Window,
    cx: &mut Context<PreferencesPanel>,
) {
    window.push_notification(
        notification
            .id::<ProfileScanState>()
            .placement(Anchor::BottomRight),
        cx,
    );
}
