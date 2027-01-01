//! Partial entry in the right rail data area: Only the accepted data layers are adjusted from a 94%
//! opacity to full opacity. No business state is carried over, the layout does not change, and the
//! hit area remains unchanged.
//!
//! @author kongweiguang

use std::time::Instant;

use crate::theme::UI_TRANSITION_DURATION as TRANSITION_DURATION;

/// The fixed starting point helps to maintain the readable outline of the text, preventing the data area from becoming invisible during transitions between targets.
pub(crate) const DATA_ENTRANCE_OPACITY: f32 = 0.94;

/// The target switch only registers the generation, freezes the current sample, and interrupts the old animation. Only when the first successful result is achieved will the entry process be initiated.
///
/// In this case, ordinary refreshes, continuous updates, and delayed old requests will not cause
/// the animation to be replayed. When the target is unavailable, it simply remains in that state,
/// without holding any list contents or any business-related cache data. The visual state also
/// cannot determine whether the data should be displayed or not.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TargetDataEntrance {
    epoch: u64,
    from: f32,
    pending_from: f32,
    started_at: Option<Instant>,
    armed: bool,
    initialized: bool,
    allow_motion: bool,
}

impl Default for TargetDataEntrance {
    /// Maintain the full screen before observing the target; the initial mount does not depend on an additional frame to settle in.
    fn default() -> Self {
        Self {
            epoch: 0,
            from: 1.0,
            pending_from: DATA_ENTRANCE_OPACITY,
            started_at: None,
            armed: false,
            initialized: false,
            allow_motion: false,
        }
    }
}

impl TargetDataEntrance {
    /// The first valid result serves as the initial mount baseline. During startup, no flashing
    /// occurs when the target is re-bound. Only when the target identity changes does a wait occur.
    /// If the data is not ready, the original screen remains displayed.
    ///
    /// The change in the target will immediately interrupt the in-progress animation, and the
    /// samples at that time will be reserved for the first results of the new target. Loading the
    /// placeholder does not belong to data entry, and cannot continue with the fade-in process.
    pub(crate) fn target_changed(
        &mut self,
        has_target: bool,
        allow_motion: bool,
        now: Instant,
    ) -> u64 {
        self.epoch = self.epoch.saturating_add(1);
        self.allow_motion = allow_motion;
        if self.initialized && has_target {
            self.pending_from = if self.is_running(now) {
                self.opacity(now)
            } else {
                DATA_ENTRANCE_OPACITY
            };
            self.armed = true;
        } else {
            self.pending_from = DATA_ENTRANCE_OPACITY;
            self.armed = false;
        }
        self.settle();
        self.epoch
    }

    /// Only the first successful result of the current generation will be accepted. Even if old requests are delayed, they cannot obtain new entry opportunities.
    ///
    /// If the first result of the current generation does not have a baseline, it is only
    /// registered as an initial mount, without any animation being played. It is deliberately not
    /// considered as an entry: it uses the target value for the first time without automatically
    /// playing any animation. Only explicit generations and armed states can distinguish between
    /// "data being ready for the first time" and regular refreshes. The state retains only one
    /// generation and one sample, without copying the list content or creating an unbounded cache.
    ///
    /// `animate` is determined by the caller based on considerations such as panel visibility and
    /// preferences for local animations. Only when both cache preferences match those required
    /// during runtime, and when the current system checks are completed successfully, will the
    /// animation start playing. In case of failures in reading from Windows SPI, a backup mechanism
    /// is used to ensure smooth operation.
    pub(crate) fn ready(&mut self, epoch: u64, now: Instant, animate: bool) -> bool {
        if epoch != self.epoch {
            return false;
        }
        if !self.armed {
            self.initialized = true;
            return false;
        }
        self.armed = false;
        if !animate || !self.allow_motion {
            self.settle();
            return false;
        }
        self.from = self.pending_from.clamp(DATA_ENTRANCE_OPACITY, 1.0);
        self.started_at = Some(now);
        true
    }

    /// When motion effects are hidden or reduced, the target remains visible on the full screen.
    /// However, any unconsumed targets continue to wait for activation. The panel will be hidden
    /// until data becomes available again. Once the panel reappears, the first valid result will
    /// still be accessible for use.
    pub(crate) fn settle(&mut self) {
        self.from = 1.0;
        self.started_at = None;
    }

    /// The generation captured at the time of the request is important; after the target changes, the old generation can no longer trigger animations.
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Caches preferences based on changes in the target object, avoiding the need to access system settings frame by frame.
    pub(crate) fn allows_motion(&self) -> bool {
        self.allow_motion
    }

    /// Is it currently waiting for the first valid result from a new target? The caller only checks the system preferences in this window.
    pub(crate) fn awaiting_result(&self) -> bool {
        self.armed
    }

    /// The same three-level slow release as the workbench; only the transparency is changed, and it does not participate in layout measurements.
    pub(crate) fn opacity(&self, now: Instant) -> f32 {
        let Some(started_at) = self.started_at else {
            return self.from;
        };
        let elapsed = now.saturating_duration_since(started_at).as_secs_f32();
        let linear = (elapsed / TRANSITION_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        let eased = 1.0 - (1.0 - linear).powi(3);
        self.from + (1.0 - self.from) * eased
    }

    /// After the process is completed, no more frames will be requested. Additionally, if the target becomes unavailable, this condition will immediately become false.
    pub(crate) fn is_running(&self, now: Instant) -> bool {
        self.started_at
            .is_some_and(|started| now.saturating_duration_since(started) < TRANSITION_DURATION)
    }
}

/// The right rail shares the same system motion preferences with the workbench. In such cases, GPUI's reduce_motion setting is always given priority.
pub(crate) fn motion_allowed(reduce_motion: bool) -> bool {
    !reduce_motion && system_allows_motion()
}

/// Windows’ system animation preferences are retrieved when changes occur in the target environment
/// and necessary data is available. They are not queried during frame-by-frame rendering. If the
/// retrieval fails, animations are gracefully disabled to avoid unexpected animations caused by
/// interface abnormalities.
#[cfg(target_os = "windows")]
fn system_allows_motion() -> bool {
    const SPI_GETCLIENTAREAANIMATION: u32 = 4162;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SystemParametersInfoW(
            action: u32,
            parameter: u32,
            value: *mut core::ffi::c_void,
            flags: u32,
        ) -> i32;
    }
    let mut enabled: i32 = 0;
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL to this valid pointer and retains no reference.
    let success = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&mut enabled as *mut i32).cast(),
            0,
        )
    };
    success != 0 && enabled != 0
}

/// For systems that are not Windows, no additional system preferences need to be checked. The value
/// “true” is directly returned, and the caller can then follow the priority setting of GPUI’s
/// reduce_motion for gate management. The gpui-base reads this preference during macOS startup, and
/// switching the system settings may take time until a reboot. On Linux, the settings follow those
/// of portal.
#[cfg(not(target_os = "windows"))]
fn system_allows_motion() -> bool {
    true
}

/// Test the pure state contract that involves fixed starting points, delayed results, rapid switching, and frame requests that stop after being hidden.
#[cfg(test)]
#[path = "../tests/unit/ui_motion.rs"]
mod tests;
