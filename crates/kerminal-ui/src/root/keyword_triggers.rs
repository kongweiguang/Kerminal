//! Key actions are retrieved from session snapshots of the same generation; tag prompts and desktop notifications are shared with a bounded deduplication mechanism.
//!
//! @author kongweiguang

use std::collections::HashMap;

use gpui_kit::Context;
use kerminal_application::{
    platform::DesktopNotificationEvent,
    preferences::{TerminalKeywordHighlightSettings, settings::TerminalKeywordTriggerAction},
    sessions::{RenderSnapshotRequest, TerminalCommandContext, UiSessionBinding},
};
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};
use kerminal_terminal::snapshot::RenderSnapshot;

use super::RootView;
use crate::features::terminal_tools::keywords::{KeywordTrigger, KeywordTriggerTracker};

/// When the same session is reconnectioned, the binding generation increases; outdated snapshots that are delayed cannot overwrite the new baseline or trigger ghost notifications.
fn snapshot_binding_is_stale(
    current: Option<&UiSessionBinding>,
    incoming: &UiSessionBinding,
) -> bool {
    current.is_some_and(|current| {
        current != incoming && incoming.session_generation < current.session_generation
    })
}

/// The screen state of the same session; `grid_epoch` being None indicates that the runtime context does not provide grid water level information.
#[derive(Clone, Debug, Eq, PartialEq)]
struct KeywordScreenState {
    session_id: SessionId,
    screen_epoch: u64,
    grid_epoch: Option<u64>,
    alternate_screen: bool,
}

impl KeywordScreenState {
    /// The session, screen/grid generation, and standby screen status are consistent. Regular output revisions do not participate in identity comparison.
    fn matches(&self, current: &Self) -> bool {
        self.session_id == current.session_id
            && self.screen_epoch == current.screen_epoch
            && self.alternate_screen == current.alternate_screen
            && match (self.grid_epoch, current.grid_epoch) {
                (Some(expected), Some(current)) => expected == current,
                _ => true,
            }
    }
}

/// The keyword screen identity has been frozen. The comparison rule for the expected target and the current authoritative state is based on sharing the same value object.
#[derive(Clone, Debug, Eq, PartialEq)]
struct KeywordScreenIdentity {
    owner: SessionOwner,
    session_generation: u64,
    screen: KeywordScreenState,
}

impl KeywordScreenIdentity {
    /// The bound and snapshot are frozen simultaneously; an asynchronous notification is sent to the closure to replicate the same identity.
    fn from_binding_snapshot(binding: &UiSessionBinding, snapshot: &RenderSnapshot) -> Self {
        Self::from_parts(
            binding,
            KeywordScreenState {
                session_id: binding.session_id.clone(),
                screen_epoch: snapshot.modes.screen_epoch,
                grid_epoch: Some(snapshot.grid_epoch),
                alternate_screen: snapshot.modes.alternate_screen,
            },
        )
    }

    /// The screen targets have been frozen at the accepted level; both synchronous delivery and asynchronous notifications use the same event identifier to track events.
    fn from_binding_watermark(
        binding: &UiSessionBinding,
        watermark: &KeywordScreenWatermark,
    ) -> Self {
        Self::from_parts(
            binding,
            KeywordScreenState {
                session_id: watermark.session_id.clone(),
                screen_epoch: watermark.screen_epoch,
                grid_epoch: Some(watermark.grid_epoch),
                alternate_screen: watermark.alternate_screen,
            },
        )
    }

    /// The current identity is constructed from the visible snapshot level; the ownership of the session and the reconnect generation are derived from the verified binding.
    fn from_watermark(watermark: &KeywordScreenWatermark, binding: &UiSessionBinding) -> Self {
        Self::from_binding_watermark(binding, watermark)
    }

    /// The current identity is constructed from the authoritative context during terminal operation. Since the context does not have a grid generation, this item is ignored in the comparison.
    fn from_terminal_context(context: &TerminalCommandContext) -> Self {
        Self {
            owner: context.owner.clone(),
            session_generation: context.session_generation,
            screen: KeywordScreenState {
                session_id: context.session_id.clone(),
                screen_epoch: context.screen_epoch,
                grid_epoch: None,
                alternate_screen: context.alternate_screen,
            },
        }
    }

    /// The binding provides the owner and the generation for reconnection. The snapshot/watermark only provides the screen status.
    fn from_parts(binding: &UiSessionBinding, screen: KeywordScreenState) -> Self {
        Self {
            owner: binding.owner.clone(),
            session_generation: binding.session_generation,
            screen,
        }
    }

    /// Complete identity consistency: The owner, the generation reconnecting, and the identity on the regular screen all match each other.
    fn matches(&self, current: &Self) -> bool {
        self.owner == current.owner
            && self.session_generation == current.session_generation
            && self.screen.matches(&current.screen)
    }
}

/// Final review of desktop notifications delivery: It is necessary for the session and the generation to remain the same as when the event occurred.
///
/// @author kongweiguang
fn keyword_notification_screen_is_current(
    target: &KeywordScreenIdentity,
    current: &TerminalCommandContext,
) -> bool {
    target.matches(&KeywordScreenIdentity::from_terminal_context(current))
}

/// Extract the minimum screen level from the currently visible snapshot to avoid updating keyword sessions while holding the Root borrow.
#[derive(Clone)]
struct KeywordScreenWatermark {
    session_id: SessionId,
    #[allow(
        dead_code,
        reason = "保留普通输出 revision 水位供回归核对，不参与屏幕身份失效判断"
    )]
    revision: u64,
    grid_epoch: u64,
    screen_epoch: u64,
    alternate_screen: bool,
}

impl KeywordScreenWatermark {
    /// Freeze the screen identity of the latest observed snapshot, to prevent the display of late-keyword results that have fallen behind the current screen.
    fn from_snapshot(snapshot: &RenderSnapshot) -> Self {
        Self {
            session_id: snapshot.session_id.clone(),
            revision: snapshot.revision,
            grid_epoch: snapshot.grid_epoch,
            screen_epoch: snapshot.modes.screen_epoch,
            alternate_screen: snapshot.modes.alternate_screen,
        }
    }

    /// Determine whether the currently observed snapshot has exceeded the screen identity of the candidate snapshot, thereby overwriting any changes in the standby screen switching or screen/grid generation.
    ///
    /// The same normal output on the same ordinary screen only advances the revision, and no candidate snapshot is considered expired anymore. Subsequent refreshes are scheduled through dirty merging.
    #[allow(
        dead_code,
        reason = "供水位回归直接验证同一普通屏的 revision 推进不作废候选快照"
    )]
    fn supersedes(&self, incoming: &RenderSnapshot) -> bool {
        self.supersedes_watermark(&Self::from_snapshot(incoming))
    }

    /// The reuse of unified screen identities involves comparing two frozen status values. If either party lacks a grid or has different identities, it is considered a violation of the rules.
    #[allow(
        dead_code,
        reason = "供水位回归直接验证屏幕身份比较，生产路径复用同一底层函数"
    )]
    fn supersedes_watermark(&self, incoming: &Self) -> bool {
        if self.session_id != incoming.session_id {
            return false;
        }
        let incoming_state = KeywordScreenState {
            session_id: incoming.session_id.clone(),
            screen_epoch: incoming.screen_epoch,
            grid_epoch: Some(incoming.grid_epoch),
            alternate_screen: incoming.alternate_screen,
        };
        let current_state = KeywordScreenState {
            session_id: self.session_id.clone(),
            screen_epoch: self.screen_epoch,
            grid_epoch: Some(self.grid_epoch),
            alternate_screen: self.alternate_screen,
        };
        !incoming_state.matches(&current_state)
    }
}

/// The authoritative context is frozen before the asynchronous keyword results are received by the UI thread. All values are of value type, to avoid borrowing across Root fields.
struct KeywordResultContext {
    settings_changed: bool,
    session_current: bool,
    observed_newer_output: bool,
    installed_binding: Option<UiSessionBinding>,
    latest_observed: Option<KeywordScreenWatermark>,
}

/// The final processing of the snapshot that is delayed; Retry triggers a new ticket read, and Drop waits for the next output or synchronization.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum KeywordSnapshotDisposition {
    Accept,
    Drop,
    Retry,
}

/// A session can have at most one ongoing read operation. Any new output is only marked as "dirty" to prevent the accumulation of tasks due to frequent outputs.
#[derive(Default)]
pub(super) struct KeywordTriggerRuntime {
    sessions: HashMap<SessionId, KeywordSession>,
    next_request: u64,
}

#[derive(Default)]
pub(super) struct KeywordSession {
    binding: Option<UiSessionBinding>,
    tracker: KeywordTriggerTracker,
    request: Option<u64>,
    dirty: bool,
}

impl KeywordSession {
    /// Requesting exclusive read access to tickets. When there are already ongoing reads, only the new output level will be marked, without overwriting the existing tickets.
    fn begin_request(&mut self, request: u64) -> bool {
        if self.request.is_some() {
            self.dirty = true;
            return false;
        }
        self.request = Some(request);
        self.dirty = false;
        true
    }

    /// Any terminal output observed during the reading process will cause the buffer to become corrupted. Therefore, delayed results must be re-fetched from the latest state before they can be processed as events.
    fn observe_new_output(&mut self) {
        self.dirty = true;
    }

    /// Only the current ticket can have its “in transit” status cleared. It also reports whether any further outputs occur after the request is initiated.
    fn complete_request(&mut self, request: u64) -> Option<bool> {
        if self.request != Some(request) {
            return None;
        }
        self.request = None;
        Some(std::mem::take(&mut self.dirty))
    }

    /// Verify the session, bind the generation, rule generation with the latest authoritative screen identity before the results are accepted or delivered.
    ///
    /// For regular outputs, only the “dirty” flag is set and the revision is advanced. Snapshots of
    /// the same regular screen must still be consumed; otherwise, each snapshot will be rejected
    /// during continuous output, resulting in permanent missed reports after a viewport is flushed.
    /// Only when there are real changes to the screen/grid generation, alternate screens, rules, or
    /// session identities, will old results be rejected and new ones retrieved or baselines rebuilt
    /// as needed.
    fn snapshot_disposition(
        &self,
        context: &KeywordResultContext,
        binding: &UiSessionBinding,
        snapshot: &RenderSnapshot,
    ) -> KeywordSnapshotDisposition {
        if !context.session_current || snapshot.session_id != binding.session_id {
            return KeywordSnapshotDisposition::Drop;
        }
        if let Some(installed) = context.installed_binding.as_ref()
            && installed != binding
        {
            if installed.session_id != binding.session_id || installed.owner != binding.owner {
                return KeywordSnapshotDisposition::Drop;
            }
            return if installed.session_generation > binding.session_generation {
                KeywordSnapshotDisposition::Retry
            } else {
                KeywordSnapshotDisposition::Drop
            };
        }
        if snapshot_binding_is_stale(self.binding.as_ref(), binding) {
            return KeywordSnapshotDisposition::Drop;
        }
        if context.settings_changed {
            return KeywordSnapshotDisposition::Retry;
        }
        let target = KeywordScreenIdentity::from_binding_snapshot(binding, snapshot);
        if let Some(latest) = context.latest_observed.as_ref() {
            let current = KeywordScreenIdentity::from_watermark(latest, binding);
            if !target.matches(&current) {
                return KeywordSnapshotDisposition::Retry;
            }
        } else if context.observed_newer_output {
            // When the water level is not visible, it cannot be determined whether it still refers to the same screen. The “dirty” mode requires a re-calculation to avoid misusing previous screen data in the background.
            return KeywordSnapshotDisposition::Retry;
        }
        KeywordSnapshotDisposition::Accept
    }

    /// Consume the asynchronous snapshot once uniformly: Only update the binding, rebuild the baseline, or generate events when Accept is called.
    fn evaluate_snapshot(
        &mut self,
        settings: &TerminalKeywordHighlightSettings,
        context: &KeywordResultContext,
        binding: &UiSessionBinding,
        snapshot: &RenderSnapshot,
    ) -> Result<(KeywordSnapshotDisposition, Vec<KeywordTrigger>), String> {
        let disposition = self.snapshot_disposition(context, binding, snapshot);
        if disposition != KeywordSnapshotDisposition::Accept {
            return Ok((disposition, Vec::new()));
        }
        if self
            .binding
            .as_ref()
            .is_some_and(|current| current != binding)
        {
            self.tracker = KeywordTriggerTracker::default();
        }
        self.binding = Some(binding.clone());
        let events = self.tracker.observe(settings, snapshot)?;
        Ok((KeywordSnapshotDisposition::Accept, events))
    }
}

impl RootView {
    /// The first frame establishes a historical baseline. Subsequent outputs will be recognized as new hits, even if they occur in the background.
    ///
    /// @author kongweiguang
    pub(super) fn seed_keyword_trigger_snapshot(
        &mut self,
        session_id: &SessionId,
        snapshot: &kerminal_terminal::snapshot::RenderSnapshot,
        cx: &mut Context<Self>,
    ) {
        let Some(settings) = self
            .settings_snapshot
            .as_ref()
            .map(|settings| &settings.terminal.keyword_highlights)
        else {
            return;
        };
        if !settings.enabled
            || !settings.rules.iter().any(|rule| {
                rule.enabled && rule.trigger_action != TerminalKeywordTriggerAction::None
            })
        {
            return;
        }
        let state = self
            .keyword_triggers
            .sessions
            .entry(session_id.clone())
            .or_default();
        if let Err(error) = state.tracker.observe(settings, snapshot) {
            self.status = Some(error.into());
            cx.notify();
        }
    }

    /// Even if the backend tag has not been created yet, it can still read snapshots belonging to the same owner. Each request retrieves the service generation again.
    ///
    /// @author kongweiguang
    pub(super) fn request_keyword_trigger_snapshot(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        session_id: SessionId,
        cx: &mut Context<Self>,
    ) {
        let Some(settings) = self
            .settings_snapshot
            .as_ref()
            .map(|settings| settings.terminal.keyword_highlights.clone())
        else {
            return;
        };
        if !settings.enabled
            || !settings.rules.iter().any(|rule| {
                rule.enabled && rule.trigger_action != TerminalKeywordTriggerAction::None
            })
            || self.workspace_runtime.session_for_pane(&pane_id) != Some(&session_id)
        {
            return;
        }
        let state = self
            .keyword_triggers
            .sessions
            .entry(session_id.clone())
            .or_default();
        if state.request.is_some() {
            state.observe_new_output();
            return;
        }
        self.keyword_triggers.next_request =
            self.keyword_triggers.next_request.wrapping_add(1).max(1);
        let request = self.keyword_triggers.next_request;
        if !state.begin_request(request) {
            return;
        }
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let query_session = session_id.clone();
        let owner = SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        };
        cx.spawn(async move |root, cx| {
            let result = executor
                .run(move |_| async move {
                    let context = sessions
                        .terminal_command_context(query_session.clone())
                        .await?;
                    if context.session_id != query_session || context.owner != owner {
                        return Err(kerminal_application::AppError::conflict(
                            "终端关键词目标已变化",
                        ));
                    }
                    let binding = UiSessionBinding {
                        session_id: query_session.clone(),
                        owner,
                        session_generation: context.session_generation,
                    };
                    let snapshot = sessions
                        .render_snapshot_ui(binding.clone(), RenderSnapshotRequest::default())
                        .await?;
                    // After a snapshot is generated, the real-time context of the same session is
                    // read again. However, if there are changes in the session, such as changes in
                    // the owner or screen switching occurs, the old snapshot that was generated
                    // before the output event arrives cannot be used to establish a baseline or
                    // send notifications to the UI.
                    let latest = sessions.terminal_command_context(query_session).await?;
                    let target = KeywordScreenIdentity::from_binding_snapshot(&binding, &snapshot);
                    if !target.matches(&KeywordScreenIdentity::from_terminal_context(&latest)) {
                        return Err(kerminal_application::AppError::conflict(
                            "终端关键词屏幕状态已变化",
                        ));
                    }
                    Ok((binding, snapshot))
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                if root.workspace_runtime.session_for_pane(&pane_id) != Some(&session_id) {
                    root.keyword_triggers.sessions.remove(&session_id);
                    return;
                }
                let installed_binding = root.terminal_view_bindings.get(&session_id).cloned();
                let latest_observed = root
                    .snapshot_for_session(&session_id)
                    .map(KeywordScreenWatermark::from_snapshot);
                let session_current = root
                    .workspace_runtime
                    .snapshot_session_is_current(&pane_id, &session_id);
                let settings_changed = root
                    .settings_snapshot
                    .as_ref()
                    .map(|current| &current.terminal.keyword_highlights)
                    != Some(&settings);
                let Some(state) = root.keyword_triggers.sessions.get_mut(&session_id) else {
                    return;
                };
                let Some(observed_newer_output) = state.complete_request(request) else {
                    return;
                };
                // When the screen remains “dirty” after consumption, only the next read operation will be scheduled. This ensures that each request continues to be processed until it completes successfully, and the output stops once that happens.
                let mut dirty = observed_newer_output || settings_changed;
                let mut accepted_binding = None;
                let mut accepted_watermark = None;
                let events = match result {
                    Ok((binding, snapshot)) => {
                        let context = KeywordResultContext {
                            settings_changed,
                            session_current,
                            observed_newer_output,
                            installed_binding,
                            latest_observed,
                        };
                        match state.evaluate_snapshot(&settings, &context, &binding, &snapshot) {
                            Ok((KeywordSnapshotDisposition::Accept, events)) => {
                                accepted_watermark =
                                    Some(KeywordScreenWatermark::from_snapshot(&snapshot));
                                accepted_binding = Some(binding);
                                events
                            }
                            Ok((KeywordSnapshotDisposition::Retry, _)) => {
                                dirty = true;
                                Vec::new()
                            }
                            Ok((KeywordSnapshotDisposition::Drop, _)) => {
                                dirty = false;
                                Vec::new()
                            }
                            Err(error) => {
                                root.status = Some(error.into());
                                Vec::new()
                            }
                        }
                    }
                    Err(error)
                        if matches!(
                            error.public_code(),
                            kerminal_application::PublicErrorCode::Cancelled
                                | kerminal_application::PublicErrorCode::Conflict
                                | kerminal_application::PublicErrorCode::NotFound
                        ) =>
                    {
                        tracing::debug!(
                            event = "KEYWORD_SNAPSHOT_STALE",
                            code = error.public_code().as_str()
                        );
                        // The cancellation of the session is an irreversible state, and the dirty retries will be terminated immediately. The conflicting screen will still be reloaded with dirty bits as needed.
                        if matches!(
                            error.public_code(),
                            kerminal_application::PublicErrorCode::Cancelled
                                | kerminal_application::PublicErrorCode::NotFound
                        ) {
                            dirty = false;
                        }
                        Vec::new()
                    }
                    Err(error) => {
                        root.status = Some(error.public_message().to_owned().into());
                        Vec::new()
                    }
                };
                if let (Some(binding), Some(watermark)) = (accepted_binding, accepted_watermark) {
                    root.deliver_keyword_triggers(&tab_id, &binding, &watermark, events, cx);
                }
                if dirty {
                    root.request_keyword_trigger_snapshot(tab_id, pane_id, session_id, cx);
                }
            });
        })
        .detach();
    }

    /// Microdots only mark inactive tags; desktop notifications utilize the status of shared windows and terminal cooling strategies.
    ///
    /// Before synchronous delivery, reuse the unified screen identity rules to verify the latest
    /// visible snapshots. This prevents legitimate requests from being blocked due to incorrect
    /// output on the same screen. At the same time, reject any ordinary screen events that have
    /// just been accepted and encounter a switch to an alternative screen or changes in the screen
    /// generation before delivery. The background desktop notification mechanism freezes the same
    /// session/ordinary screen target. Asynchronous verification of generation and screen_epoch is
    /// performed. Any attempts to switch to an alternative screen, access RIS, reconnect, or close
    /// old notifications are all intercepted. The agent terminal only uses highlighting for display
    /// purposes and does not trigger any background operations.
    ///
    /// @author kongweiguang
    fn deliver_keyword_triggers(
        &mut self,
        tab_id: &TabId,
        binding: &UiSessionBinding,
        accepted: &KeywordScreenWatermark,
        events: Vec<KeywordTrigger>,
        cx: &mut Context<Self>,
    ) {
        let SessionOwner::Ui { pane_id, .. } = &binding.owner else {
            return;
        };
        if !self
            .workspace_runtime
            .snapshot_session_is_current(pane_id, &binding.session_id)
        {
            return;
        }
        let screen_target = KeywordScreenIdentity::from_binding_watermark(binding, accepted);
        if self
            .snapshot_for_session(&binding.session_id)
            .is_some_and(|current| {
                let current = KeywordScreenWatermark::from_snapshot(current);
                !screen_target.matches(&KeywordScreenIdentity::from_watermark(&current, binding))
            })
        {
            return;
        }
        for event in events {
            match event.action {
                TerminalKeywordTriggerAction::TabBadge => self
                    .workspace_tabs_view
                    .update(cx, |tabs, cx| tabs.mark_background_attention(tab_id, cx)),
                TerminalKeywordTriggerAction::Notify => {
                    let Some(notifications) = self.services.notifications.clone() else {
                        continue;
                    };
                    let executor = self.services.executor.clone();
                    let sessions = self.services.sessions.clone();
                    let screen_target = screen_target.clone();
                    let rule_id = event.rule_id;
                    let title = crate::locale::text("终端关键词", "Terminal keyword").to_string();
                    let body = crate::locale::text(
                        format!("终端输出命中关键词规则 {rule_id}。"),
                        format!("Terminal output matched keyword rule {rule_id}."),
                    )
                    .to_string();
                    cx.spawn(async move |_, _| {
                        let result = executor
                            .run(move |_| async move {
                                let current = sessions
                                    .terminal_command_context(
                                        screen_target.screen.session_id.clone(),
                                    )
                                    .await?;
                                if !keyword_notification_screen_is_current(&screen_target, &current)
                                {
                                    return Err(kerminal_application::AppError::cancelled(
                                        "终端关键词屏幕代次已变化",
                                    ));
                                }
                                let visibility = notifications.window_visibility()?;
                                notifications
                                    .notify(
                                        DesktopNotificationEvent::TerminalNotification {
                                            session_id: screen_target.screen.session_id,
                                            title: Some(title),
                                            body,
                                        },
                                        visibility,
                                    )
                                    .await?;
                                Ok(())
                            })
                            .await;
                        if let Err(error) = result {
                            tracing::warn!(
                                event = "KEYWORD_NOTIFICATION_FAILED",
                                code = error.public_code().as_str()
                            );
                        }
                    })
                    .detach();
                }
                TerminalKeywordTriggerAction::None => {}
            }
        }
    }

    /// When installing for the first time, keep the same-generation backend baseline; when upgrading, discard the old snapshot and in-transit tickets.
    ///
    /// @author kongweiguang
    pub(super) fn take_keyword_state_for_binding(
        &mut self,
        binding: &UiSessionBinding,
    ) -> Option<KeywordSession> {
        self.keyword_triggers
            .sessions
            .remove(&binding.session_id)
            .filter(|state| {
                state
                    .binding
                    .as_ref()
                    .is_none_or(|current| current == binding)
            })
    }

    /// Put the baseline of the same generation back into the session table; subsequent reads will still use the original request ticket to prevent cross-correction of late results.
    ///
    /// @author kongweiguang
    pub(super) fn restore_keyword_state(
        &mut self,
        session_id: SessionId,
        state: Option<KeywordSession>,
    ) {
        if let Some(state) = state {
            self.keyword_triggers.sessions.insert(session_id, state);
        }
    }

    /// When a reconnection or shutdown occurs, the trigger levels and in-transit results of this session will be cleared. The old generation cannot be used anymore.
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_keyword_triggers(&mut self, session_id: &SessionId) {
        self.keyword_triggers.sessions.remove(session_id);
    }
}

#[cfg(test)]
#[path = "../../tests/unit/keyword_triggers_root.rs"]
mod tests;
