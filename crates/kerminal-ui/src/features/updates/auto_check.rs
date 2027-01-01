//! Background silent auto-update check scheduling: delayed first check after startup, 24-hour periodic rechecks while running, and offline candidate protection.
//!
//! @author kongweiguang

use std::time::Duration;

use gpui_kit::Context;
use kerminal_application::updates::UpdateAvailability;

use super::UpdatesPanel;

/// Delay of the silent first check after application startup, avoiding the peak of first-frame rendering, config loading, and terminal session restore.
pub const AUTO_UPDATE_CHECK_STARTUP_DELAY: Duration = Duration::from_secs(10);

/// Background silent recheck interval (24 hours) while the application stays resident.
pub const AUTO_UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

impl UpdatesPanel {
    /// Starts or stops the background silent update schedule according to persisted preference; builds without a configured update source start no timer, avoiding useless spinning.
    ///
    /// When the user turns the switch off, revoke the timer immediately and silently cancel any in-flight background auto check (keeping user-initiated manual checks or downloads).
    ///
    /// @author kongweiguang
    pub fn set_auto_check_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let updater_configured = self
            .service
            .as_ref()
            .is_some_and(|service| service.availability() == UpdateAvailability::Configured);
        if self.auto_check_enabled == enabled
            && (!enabled || !updater_configured || self.auto_check_task.is_some())
        {
            return;
        }
        self.auto_check_enabled = enabled;
        self.reschedule_auto_check(cx);
        cx.notify();
    }

    /// Rebuilds the single-flight timer task generation, preventing coexisting stale timers from firing duplicate requests after rapid toggle round-trips.
    ///
    /// @author kongweiguang
    fn reschedule_auto_check(&mut self, cx: &mut Context<Self>) {
        self.auto_check_schedule_generation = self.auto_check_schedule_generation.wrapping_add(1);
        self.auto_check_task = None;

        if !self.auto_check_enabled {
            self.cancel_in_flight_automatic_check();
            return;
        }

        let updater_configured = self
            .service
            .as_ref()
            .is_some_and(|service| service.availability() == UpdateAvailability::Configured);
        if !updater_configured {
            return;
        }

        let schedule_generation = self.auto_check_schedule_generation;
        let startup_delay = self.auto_check_startup_delay;
        let interval = self.auto_check_interval;

        self.auto_check_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(startup_delay).await;
            let keep_running = this
                .update(cx, |panel, cx| {
                    if !panel.auto_check_enabled
                        || panel.auto_check_schedule_generation != schedule_generation
                    {
                        return false;
                    }
                    panel.trigger_automatic_check(cx);
                    true
                })
                .unwrap_or(false);
            if !keep_running {
                return;
            }

            loop {
                cx.background_executor().timer(interval).await;
                let keep_running = this
                    .update(cx, |panel, cx| {
                        if !panel.auto_check_enabled
                            || panel.auto_check_schedule_generation != schedule_generation
                        {
                            return false;
                        }
                        panel.trigger_automatic_check(cx);
                        true
                    })
                    .unwrap_or(false);
                if !keep_running {
                    break;
                }
            }
        }));
    }

    /// Performs one silent background update check; skipped while downloading, installing, restoring terminal state, or when a visible download error already exists, never overwriting the user's operation context.
    ///
    /// @author kongweiguang
    pub(super) fn trigger_automatic_check(&mut self, cx: &mut Context<Self>) {
        if !self.auto_check_enabled {
            return;
        }
        self.begin_automatic_check(cx);
    }

    /// Cooperatively cancels the in-flight independent background silent probe without touching user-initiated foreground checks or download tasks.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_in_flight_automatic_check(&mut self) {
        if let Some(in_flight) = self.in_flight_auto_check.take() {
            in_flight.cancel.cancel();
        }
    }
}
