//! The lifecycle boundaries for input processing, focus requests, and blur cleanup in the pane.
//!
//! The session owner, generation, and the actual focus intention must match each other. Blur only cancels the local combination, while keeping the healthy sessions and those queued for input.
//! @author kongweiguang

use gpui_kit::{AppContext as _, Context, Entity, Window};
use kerminal_application::sessions::{
    TerminalCommandContext, UiInputProjection, UiSessionBinding, UiTerminalInputRequest,
};
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};
use kerminal_terminal::input::{KeyPhase, TerminalInputEvent, TerminalKeyEvent};

use super::pane_input::{
    PaneTerminalInputEvent, PaneTerminalInputHandler, PaneTerminalViewportEvent, PaneTextOrigin,
};
use super::{
    CachedTerminalCommandContext, CenterPanel, PaneInputRegistration, PendingPaneFocusIntent,
    RootView, RuntimePanePhase, SessionCommand, logical_input_modal_blocked, pane_input,
    terminal_input_modal_blocked, terminal_wheel, tracked_projection_for_input,
};

/// The profile parsing continues to follow the focus intention set during creation, but only updates the precise previous generation. It does not reset the original focus or navigation generation, nor restores any canceled intentions.
///
/// Reconnects of already bound sessions, other tabs/panes, and delayed old resolutions cannot be transferred to prevent users from preempting new targets due to restored receipts.
///
/// @author kongweiguang
pub(super) fn advance_new_workspace_pane_focus_restore_generation(
    intent: Option<&mut PendingPaneFocusIntent>,
    tab_id: &TabId,
    pane_id: &PaneId,
    previous_generation: u64,
    generation: u64,
) -> bool {
    let Some(intent) = intent else {
        return false;
    };
    if intent.tab_id != *tab_id
        || intent.pane_id != *pane_id
        || intent.session_id.is_some()
        || intent.restore_generation != Some(previous_generation)
    {
        return false;
    }
    intent.restore_generation = Some(generation);
    true
}

impl RootView {
    /// Create an input handler only for the Ready pane that matches precisely; asynchronously bind
    /// to the window thread to register a lifecycle-based blur subscription. Any focus changes only
    /// cancel the combination; a natural exit leaves a read-only binding, and the repaint should
    /// not re-open the input path for it. Closing the projection may still be rendered; check the
    /// actual owner before initiating any actions or displaying old lookup errors.
    ///
    /// @author kongweiguang
    pub(super) fn ensure_pane_input_handler(
        &mut self,
        session_id: SessionId,
        owner: SessionOwner,
        cx: &mut Context<Self>,
    ) -> Option<Entity<PaneTerminalInputHandler>> {
        if self.session_command_owner(&session_id).as_ref() != Some(&owner) {
            return None;
        }
        if self
            .terminal_view_bindings
            .get(&session_id)
            .is_some_and(|binding| binding.owner == owner)
            && !self.pane_input_handlers.contains_key(&session_id)
        {
            return None;
        }
        if let Some(current) = self.pane_input_handlers.get(&session_id)
            && current.binding.owner == owner
        {
            return Some(current.entity.clone());
        }

        if self
            .pane_input_handlers
            .get(&session_id)
            .is_some_and(|current| current.binding.owner != owner)
        {
            self.invalidate_pane_input_handler(&session_id, cx);
        }
        if self.pane_input_binding_failures.contains(&session_id)
            || self
                .pane_input_binding_requests
                .get(&session_id)
                .is_some_and(|request| request.owner == owner)
        {
            return None;
        }
        self.pane_input_binding_requests.remove(&session_id);

        self.pane_input_binding_request_generation = self
            .pane_input_binding_request_generation
            .wrapping_add(1)
            .max(1);
        let request_generation = self.pane_input_binding_request_generation;
        self.pane_input_binding_requests.insert(
            session_id.clone(),
            super::terminal_open::PaneInputBindingRequest {
                generation: request_generation,
                owner: owner.clone(),
                output_during_lookup: None,
            },
        );
        let executor = self.services.executor.clone();
        let sessions = self.services.sessions.clone();
        let requested_session = session_id.clone();
        let window_handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            let lookup_session = requested_session.clone();
            let result = executor
                .run(
                    move |_| async move { sessions.terminal_command_context(lookup_session).await },
                )
                .await;
            let _ = cx.update_window(window_handle, move |_, window, app| {
                let _ = this.update(app, |root, cx| {
                    let request_is_current = root
                        .pane_input_binding_requests
                        .get(&requested_session)
                        .is_some_and(|request| {
                            request.generation == request_generation && request.owner == owner
                        });
                    if !request_is_current {
                        return;
                    }
                    root.pane_input_binding_requests.remove(&requested_session);
                    if root.session_command_owner(&requested_session).as_ref() != Some(&owner) {
                        return;
                    }
                    match result {
                        Ok(context)
                            if context.session_id == requested_session
                                && context.owner == owner =>
                        {
                            root.pane_input_binding_failures.remove(&requested_session);
                            root.install_pane_input_handler(
                                UiSessionBinding {
                                    session_id: context.session_id.clone(),
                                    owner: context.owner.clone(),
                                    session_generation: context.session_generation,
                                },
                                context,
                                window,
                                cx,
                            );
                        }
                        Ok(_) => {
                            root.pane_input_binding_failures
                                .insert(requested_session.clone());
                            let message = "终端输入绑定与当前会话所有者不匹配，输入已停用。";
                            if let SessionOwner::Agent { agent_session_id } = &owner {
                                root.report_agent_terminal_failure(
                                    agent_session_id,
                                    message.into(),
                                    cx,
                                );
                            } else {
                                root.status = Some(message.into());
                            }
                            cx.notify();
                        }
                        Err(error) => {
                            root.pane_input_binding_failures
                                .insert(requested_session.clone());
                            if let SessionOwner::Agent { agent_session_id } = &owner {
                                root.report_agent_terminal_failure(
                                    agent_session_id,
                                    error.public_message().into(),
                                    cx,
                                );
                            } else {
                                root.status = Some(error.public_message().to_owned().into());
                            }
                            cx.notify();
                        }
                    }
                });
            });
        })
        .detach();
        None
    }

    /// Bind the handler to the context and read the dirty snapshot that needs to be bound. The blur
    /// function only clears the pre-edited data, without releasing the session input owner. The
    /// focus is redrawn for both entering and exiting sessions, to avoid the search control
    /// inheriting the Tab key behavior from the previous focus. When the first reply reaches the
    /// new running generation, it must also take over the focus of the same pane before canceling
    /// the old handler.
    ///
    /// @author kongweiguang
    pub(super) fn install_pane_input_handler(
        &mut self,
        binding: UiSessionBinding,
        context: TerminalCommandContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if context.session_id != binding.session_id
            || context.owner != binding.owner
            || context.session_generation != binding.session_generation
        {
            return;
        }
        if self
            .pane_input_handlers
            .get(&binding.session_id)
            .is_some_and(|current| current.binding == binding)
        {
            self.terminal_view_bindings
                .insert(binding.session_id.clone(), binding.clone());
            self.command_line_projection
                .observe_context(&binding, &context);
            self.terminal_command_contexts.insert(
                binding.session_id.clone(),
                CachedTerminalCommandContext {
                    binding: binding.clone(),
                    context: context.clone(),
                },
            );
            self.refresh_active_suggestion_context(cx);
            self.refresh_commands_session(cx);
            self.restore_pending_pane_focus(&binding, cx);
            self.resume_bound_workspace_snapshot(&binding, cx);
            return;
        }
        if matches!(binding.owner, SessionOwner::Ui { .. })
            && window.is_window_active()
            && !window.has_active_prompt()
            && self
                .pane_input_handlers
                .get(&binding.session_id)
                .is_some_and(|old| {
                    old.binding.owner == binding.owner
                        && self.pane_input_binding_is_focused(&old.binding, window, cx)
                })
        {
            self.focus_reconnect_anchor(&binding, window, cx);
        }
        let keyword_state = self.take_keyword_state_for_binding(&binding);
        self.invalidate_pane_input_handler(&binding.session_id, cx);
        self.restore_keyword_state(binding.session_id.clone(), keyword_state);
        self.terminal_view_bindings
            .insert(binding.session_id.clone(), binding.clone());
        let input = cx.new(|input_cx| {
            PaneTerminalInputHandler::new(binding.clone(), input_cx.focus_handle())
        });
        let subscription = cx.subscribe_in(
            &input,
            window,
            |root, input, event: &PaneTerminalInputEvent, window, cx| {
                if root.quick_select_blocks_input(&event.binding)
                    || root.keyboard_copy_blocks_input(&event.binding)
                {
                    return;
                }
                if super::paste_confirm::intercept(root, input, event, window, cx) {
                    return;
                }
                root.handle_pane_input_event(event, cx);
            },
        );
        let focus_handle = input.read(cx).focus_handle();
        let viewport_subscription = cx.subscribe(
            &input,
            |root, _input, event: &PaneTerminalViewportEvent, cx| {
                if root
                    .pane_input_handlers
                    .get(&event.binding.session_id)
                    .is_some_and(|registration| registration.binding == event.binding)
                    && root.logical_focused_pane_binding(cx).as_ref() == Some(&event.binding)
                {
                    root.handle_terminal_viewport_scroll(event.binding.clone(), 0, cx);
                }
            },
        );
        let blur_session = binding.session_id.clone();
        let focus_out_subscription = cx.on_blur(&focus_handle, window, move |root, window, cx| {
            root.cancel_quick_select_for_session(&blur_session, cx);
            root.cancel_keyboard_copy_for_session(&blur_session, cx);
            root.cancel_unfocused_pane_compositions(window, cx);
            cx.notify();
        });
        let focus_in_subscription = cx.on_focus(&focus_handle, window, |_, _, cx| {
            cx.notify();
        });
        let observer_session_id = binding.session_id.clone();
        let observer_subscription = cx.observe(&input, move |root, _, cx| {
            root.sync_terminal_pane_view_for_session(&observer_session_id, cx);
        });
        self.pane_input_handlers.insert(
            binding.session_id.clone(),
            PaneInputRegistration {
                binding: binding.clone(),
                entity: input,
                _subscription: subscription,
                _viewport_subscription: viewport_subscription,
                _focus_out_subscription: focus_out_subscription,
                _focus_in_subscription: focus_in_subscription,
                _observer_subscription: observer_subscription,
            },
        );
        self.command_line_projection
            .observe_context(&binding, &context);
        self.terminal_command_contexts.insert(
            binding.session_id.clone(),
            CachedTerminalCommandContext {
                binding: binding.clone(),
                context: context.clone(),
            },
        );
        self.refresh_active_suggestion_context(cx);
        self.refresh_commands_session(cx);
        if self.logical_focused_pane_binding(cx).as_ref() == Some(&binding)
            && self
                .status
                .as_deref()
                .is_some_and(super::terminal_keyboard::is_transient_disconnect_status)
        {
            self.status = None;
        }
        self.restore_pending_pane_focus(&binding, cx);
        self.resume_bound_workspace_snapshot(&binding, cx);
        if let SessionOwner::Ui { tab_id, pane_id } = &binding.owner {
            self.request_keyword_trigger_snapshot(
                tab_id.clone(),
                pane_id.clone(),
                binding.session_id.clone(),
                cx,
            );
        }
        self.sync_terminal_pane_view_for_session(&binding.session_id, cx);
        cx.notify();
    }

    /// Binding and installation are the last steps that need to be performed during the initialization process. These steps are only carried out for those objects that are currently visible and have the “dirty” status. Such objects are then merged using the coalescer mechanism.
    ///
    /// @author kongweiguang
    fn resume_bound_workspace_snapshot(
        &mut self,
        binding: &UiSessionBinding,
        cx: &mut Context<Self>,
    ) {
        let SessionOwner::Ui { tab_id, pane_id } = &binding.owner else {
            return;
        };
        if self.terminal_view_bindings.get(&binding.session_id) == Some(binding)
            && self.workspace_tab_is_visible(tab_id)
            && self.workspace_runtime.snapshot_needs_refresh(pane_id)
        {
            self.request_workspace_pane_snapshot(tab_id.clone(), pane_id.clone(), cx);
        }
    }

    /// After the asynchronous handler is successfully bound, the user's focus intention needs to be re-verified, and then the focus should be restored to the same panel.
    ///
    /// Any change in focus of other input controls or through Quick Open, as well as any changes in Tab/pane layout or resource generation levels, can render the request ineffective. This helps prevent late ACK messages from taking over the focus.
    ///
    /// @author kongweiguang
    fn restore_pending_pane_focus(&mut self, binding: &UiSessionBinding, cx: &mut Context<Self>) {
        let Some(intent) = self.pending_pane_focus_intent.clone() else {
            return;
        };
        if self.center_panel != CenterPanel::Terminal
            || intent
                .session_id
                .as_ref()
                .is_some_and(|session_id| session_id != &binding.session_id)
            || binding.owner
                != (SessionOwner::Ui {
                    tab_id: intent.tab_id.clone(),
                    pane_id: intent.pane_id.clone(),
                })
        {
            return;
        }
        let Some(pane) = self.workspace_runtime.pane(&intent.pane_id) else {
            self.pending_pane_focus_intent = None;
            return;
        };
        if pane.tab_id != intent.tab_id
            || pane.phase != RuntimePanePhase::Ready
            || pane.session_id.as_ref() != Some(&binding.session_id)
            || intent.restore_generation.is_some_and(|generation| {
                self.workspace_restore_generations.get(&intent.pane_id) != Some(&generation)
            })
        {
            self.pending_pane_focus_intent = None;
            return;
        }
        let active_matches = self
            .workspace_controller
            .as_ref()
            .is_some_and(|controller| {
                let snapshot = controller.snapshot();
                snapshot.active_tab_id.as_ref() == Some(&intent.tab_id)
                    && snapshot.focused_pane_id.as_ref() == Some(&intent.pane_id)
            });
        let Some(registration) = self.pane_input_handlers.get(&binding.session_id) else {
            return;
        };
        if !active_matches || registration.binding != *binding {
            self.pending_pane_focus_intent = None;
            return;
        }

        let handler = registration.entity.clone();
        let binding = binding.clone();
        let window_handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            let _ = cx.update_window(window_handle, move |_, window, app| {
                let _ = this.update(app, |root, cx| {
                    let intent_is_current = root
                        .pending_pane_focus_intent
                        .as_ref()
                        .is_some_and(|current| current.generation == intent.generation);
                    if !intent_is_current {
                        return;
                    }
                    // During the actual handover process, sampling of the front-end state and modalities is necessary again. Even if the response is valid during the reservation process, it doesn’t mean that the delay is acceptable. The ACK message can still change the user’s current focus.
                    let modal_clear = !window.has_active_prompt()
                        && !root.host_shutdown_requested
                        && !root.connection_prompt_modal_open
                        && !root.quick_open_modal_open
                        && !root.split_target_picker.read(cx).is_open()
                        && !logical_input_modal_blocked(
                            root.connections_modal_is_active(),
                            root.snippet_editor_modal_open,
                            root.root_confirmation_owner.is_some(),
                            root.pending_quit_intent.is_some(),
                        );
                    let focus_unchanged = window.is_window_active()
                        && modal_clear
                        && window.focused(cx) == intent.expected_focus;
                    let pane_is_current =
                        root.workspace_controller
                            .as_ref()
                            .is_some_and(|controller| {
                                let snapshot = controller.snapshot();
                                snapshot.active_tab_id.as_ref() == Some(&intent.tab_id)
                                    && snapshot.focused_pane_id.as_ref() == Some(&intent.pane_id)
                            })
                            && root.center_panel == CenterPanel::Terminal
                            && root
                                .workspace_runtime
                                .pane(&intent.pane_id)
                                .is_some_and(|pane| {
                                    pane.phase == RuntimePanePhase::Ready
                                        && pane.tab_id == intent.tab_id
                                        && pane.session_id.as_ref() == Some(&binding.session_id)
                                })
                            && intent.restore_generation.is_none_or(|generation| {
                                root.workspace_restore_generations.get(&intent.pane_id)
                                    == Some(&generation)
                            })
                            && root
                                .pane_input_handlers
                                .get(&binding.session_id)
                                .is_some_and(|current| current.binding == binding);
                    if focus_unchanged && pane_is_current {
                        window.focus(&handler.read(cx).focus_handle(), cx);
                        root.pending_pane_focus_intent = None;
                    } else if !window.is_window_active()
                        && modal_clear
                        && pane_is_current
                        && window.focused(cx) == intent.expected_focus
                    {
                        // The newly created secondary window may not have received the OS
                        // activation event by the time of the first frame's asynchronous query. It
                        // is recommended to focus the cursor on the terminal handle in advance
                        // (waiting for the window to be activated), to avoid issues where pressing
                        // keys after the window has been separated results in no response.
                        window.focus(&handler.read(cx).focus_handle(), cx);
                        root.pending_pane_focus_intent = None;
                    } else {
                        root.pending_pane_focus_intent = None;
                    }
                    root.cancel_unfocused_pane_compositions(window, cx);
                });
            });
        })
        .detach();
    }

    /// When clicking or explicitly switching back to the Terminal, the history pane focuses on the
    /// Root read-only route. If other input bindings fail, the attempt will be retried as
    /// originally intended. Late ACKs do not cause the focus to change. Read-only frames may be
    /// waiting to be replaced, but the focus intention remains intact. Once the input becomes
    /// writable, the original pane and focus can be rechecked. Automatically reconnection
    /// notifications may be merged with other outputs. When activated, a lifecycle check is
    /// performed to restore both the title and the input.
    ///
    /// @author kongweiguang
    pub(super) fn request_workspace_pane_focus(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pane_focus_intent_generation =
            self.pane_focus_intent_generation.wrapping_add(1).max(1);
        let session_id = self.workspace_runtime.session_for_pane(&pane_id).cloned();
        let owner = SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        };
        let session_action = self.session_action_projection(&pane_id);
        let input_handler = session_id.as_ref().and_then(|session_id| {
            // Automatic rendering remains in a failed state after binding errors; only explicit focus operations will break the lock and retry the process once, avoiding repeated rendering cycles.
            self.pane_input_binding_failures.remove(session_id);
            if let Some(action) = session_action.as_ref().filter(|action| action.busy) {
                if action.is_automatic_connecting()
                    && !self
                        .pane_input_binding_requests
                        .get(session_id)
                        .is_some_and(|request| request.output_during_lookup.is_some())
                {
                    self.request_snapshot_binding_reconcile(
                        tab_id.clone(),
                        pane_id.clone(),
                        session_id.clone(),
                        cx,
                    );
                }
                return None;
            }
            self.ensure_pane_input_handler(session_id.clone(), owner.clone(), cx)
        });
        if let Some(input_handler) = input_handler {
            window.focus(&input_handler.read(cx).focus_handle(), cx);
            self.pending_pane_focus_intent = None;
        } else if let Some(binding) = session_id
            .as_ref()
            .and_then(|session_id| self.terminal_view_bindings.get(session_id))
            .filter(|binding| {
                binding.owner == owner
                    && is_retired_history_binding(
                        self.terminal_view_bindings.get(&binding.session_id),
                        binding,
                        self.pane_input_handlers.contains_key(&binding.session_id),
                    )
                    && self.logical_focused_terminal_view_binding(cx).as_ref() == Some(*binding)
                    && window.is_window_active()
                    && !window.has_active_prompt()
                    && !self.host_shutdown_requested
                    && !self.connection_prompt_modal_open
            })
            .cloned()
        {
            self.focus_reconnect_anchor(&binding, window, cx);
        } else {
            // Keep the current real focus unchanged; it can also be restored after the pane is ready when there is no focus, but any change in focus will be canceled.
            self.pending_pane_focus_intent = Some(PendingPaneFocusIntent {
                generation: self.pane_focus_intent_generation,
                tab_id: tab_id.clone(),
                pane_id: pane_id.clone(),
                session_id: session_id.clone(),
                restore_generation: self.workspace_restore_generations.get(&pane_id).copied(),
                expected_focus: window.focused(cx),
            });
        }
        self.set_reported_focus_session(session_id, cx);
        self.cancel_unfocused_pane_compositions(window, cx);
    }

    /// The newly created terminal clearly includes the focus intention. First, the current real focus is fixed. The focus is only restored after this intention, the generation level, and the activity pane remain unchanged.
    pub(super) fn remember_new_workspace_pane_focus_intent(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        restore_generation: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.pane_focus_intent_generation =
            self.pane_focus_intent_generation.wrapping_add(1).max(1);
        self.pending_pane_focus_intent = Some(PendingPaneFocusIntent {
            generation: self.pane_focus_intent_generation,
            tab_id,
            pane_id,
            session_id: None,
            restore_generation: Some(restore_generation),
            expected_focus: window.focused(cx),
        });
    }

    /// When reconnecting, the old input handler will be canceled first. The actual focus during
    /// regular clicks will remain fixed until the new generation is successfully bound and
    /// installed, at which point a decision can be made whether to restore the focus or not. When
    /// the mouse button is pressed, the focus will not be moved. Therefore, the intention must be
    /// preserved across successful, failed, and canceled scenarios. Otherwise, after the old
    /// handler is canceled, the terminal will lose its focus for input. During the actual
    /// transition, the current focus of the user will still be checked, and when the user switches
    /// to other controls, the focus will not be lost.
    ///
    /// Since the reconnect operation reuses the same pane, it does not bind the restore generation
    /// to a specific workspace. In fact, the focus of the tab, pane, session, and user is still
    /// determined by `restore_pending_pane_focus`.
    ///
    /// @author kongweiguang
    pub(super) fn remember_reconnect_pane_focus_intent(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        session_id: SessionId,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.pane_focus_intent_generation =
            self.pane_focus_intent_generation.wrapping_add(1).max(1);
        self.pending_pane_focus_intent = Some(PendingPaneFocusIntent {
            generation: self.pane_focus_intent_generation,
            tab_id,
            pane_id,
            session_id: Some(session_id),
            restore_generation: None,
            expected_focus: window.focused(cx),
        });
    }

    /// Create a new generation of shared user navigation for Pane and Agent; explicitly cancel any attempts to grab focus in late frames when the target is changed.
    ///
    /// @author kongweiguang
    pub(super) fn clear_pending_pane_focus(&mut self) {
        self.pending_pane_focus_intent = None;
        self.pending_agent_focus_intent = None;
        self.pane_focus_intent_generation =
            self.pane_focus_intent_generation.wrapping_add(1).max(1);
    }

    /// When closing/replacing generations, it is necessary to first invalidate the handler and
    /// cache, then synchronize the cleanup of the command panel binding. This prevents the old
    /// generation from continuing to execute. The handles for size, ringing, and toolbars are
    /// released with each generation. Serial port writes during transmission retain an independent
    /// receipt, allowing for partial reporting after disconnection.
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_pane_input_handler(
        &mut self,
        session_id: &SessionId,
        cx: &mut Context<Self>,
    ) {
        self.cancel_quick_select_for_session(session_id, cx);
        self.cancel_keyboard_copy_for_session(session_id, cx);
        self.invalidate_serial_toolbar(session_id);
        self.invalidate_keyword_triggers(session_id);
        self.invalidate_ssh_drop(session_id);
        self.cancel_terminal_drag_for_session(session_id, cx);
        self.suspend_terminal_search(session_id, cx);
        self.terminal_tools_runtime.cancel_session(session_id);
        self.session_commands.cancel_pending(session_id);
        self.terminal_view_bindings.remove(session_id);
        self.terminal_pane_views.remove(session_id);
        self.visual_bells.remove(session_id);
        self.failed_session_resizes.remove(session_id);
        self.pane_input_binding_requests.remove(session_id);
        self.pane_input_binding_failures.remove(session_id);
        terminal_wheel::remove(&mut self.terminal_wheels, session_id);
        if let Some(cached) = self.terminal_command_contexts.remove(session_id) {
            self.command_line_projection
                .invalidate_binding(&cached.binding);
        }
        if let Some(registration) = self.pane_input_handlers.remove(session_id) {
            registration
                .entity
                .update(cx, |handler, cx| handler.invalidate(cx));
        }
        if self
            .suggestion_menu_binding
            .as_ref()
            .is_some_and(|binding| &binding.session_id == session_id)
        {
            self.terminal_command_suggestions.clear();
            self.suggestion_menu_binding = None;
            self.sync_suggestion_menu(cx);
        }
        self.refresh_commands_session(cx);
    }

    /// After the process is completed, the read-only binding used for service verification is
    /// retained. Even if the reconnection fails and the old handler has been cleared, the history
    /// can still be accessed. The physical focus is transferred to Root only when the actual
    /// handler in the current pane is still focused and not covered by searches, menus, or modal
    /// states. The intention to return focus is recorded after the transfer to Root, and whether
    /// the user has moved away is still determined by the existing gate during input.
    ///
    /// @author kongweiguang
    pub(super) fn retire_pane_input_handler_for_history(
        &mut self,
        session_id: &SessionId,
        observed_binding: Option<UiSessionBinding>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let binding =
            observed_binding.or_else(|| self.terminal_view_bindings.get(session_id).cloned());
        let should_focus_history = binding.as_ref().is_some_and(|binding| {
            let logical_binding_matches =
                self.logical_focused_terminal_view_binding(cx).as_ref() == Some(binding);
            let handler_is_focused =
                self.pane_input_handlers
                    .get(session_id)
                    .is_some_and(|registration| {
                        registration.binding == *binding
                            && registration
                                .entity
                                .read(cx)
                                .focus_handle()
                                .is_focused(window)
                    });
            let search_is_open = self
                .workspace_tools
                .get(session_id)
                .is_some_and(|tools| tools.read(cx).search_overlay().is_some());
            let app_overlay_is_open = self.host_shutdown_requested
                || self.connection_prompt_modal_open
                || self.quit_ready_intent.is_some();
            should_focus_terminal_history_after_exit(
                window.is_window_active(),
                window.has_active_prompt(),
                logical_binding_matches,
                handler_is_focused,
                search_is_open,
                app_overlay_is_open,
            )
        });
        let pane_id = self.workspace_runtime.pane_for_session(session_id).cloned();
        if let (Some(pane_id), Some(binding)) = (pane_id.as_ref(), binding.as_ref()) {
            let _ = self
                .workspace_runtime
                .retire_history_binding(pane_id, binding.clone());
        }
        let dropped = self.session_commands.cancel_pending(session_id);
        let in_flight_history_resize = self
            .session_commands
            .in_flight_history_resize_size(session_id);
        if let Some(pane_id) = pane_id {
            if dropped.history_resize_commands > 0 {
                let _ = self
                    .workspace_runtime
                    .reset_pending_history_view_resize_after_queue_cancel(
                        &pane_id,
                        session_id,
                        in_flight_history_resize,
                    );
            }
            let _ = self
                .workspace_runtime
                .clear_pending_transport_resize_after_exit(&pane_id, session_id);
        }
        let already_retired_same_binding = !self.pane_input_handlers.contains_key(session_id)
            && binding.is_some()
            && self.terminal_view_bindings.get(session_id) == binding.as_ref();
        if already_retired_same_binding {
            // The automatic reconnection still belongs to the same read-only generation when it goes back and forth between the "Failed" and "Starting" states. This means that the search, selection, or copy mode is not revoked twice.
            return;
        }
        self.invalidate_pane_input_handler(session_id, cx);
        if should_focus_history && let Some(binding) = binding.as_ref() {
            self.focus_reconnect_anchor(binding, window, cx);
        }
        if let Some(binding) = binding {
            self.terminal_view_bindings
                .insert(session_id.clone(), binding);
            // Immediately restore the ability to search for read-only historical terminals. Avoid pressing Ctrl+F before the next render_workbench, so that it does not fall into a suspended state.
            self.reconcile_workspace_search_visibility(cx);
            if self.agent_terminal_session_id.as_ref() == Some(session_id) {
                self.reconcile_agent_search_visibility(self.agent_terminal_visible, cx);
            }
        }
    }

    /// The old FocusHandle will be destroyed, and now the focus is held by Root. During asynchronous recovery, it is necessary to check whether the user is still connected to this anchor point.
    ///
    /// @author kongweiguang
    fn focus_reconnect_anchor(
        &mut self,
        binding: &UiSessionBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        if let SessionOwner::Ui { tab_id, pane_id } = &binding.owner {
            self.remember_reconnect_pane_focus_intent(
                tab_id.clone(),
                pane_id.clone(),
                binding.session_id.clone(),
                window,
                cx,
            );
        }
    }

    /// Only returns the input target for the panel when it matches the root focus, and there is no modal input involved.
    ///
    /// @author kongweiguang
    pub(super) fn logical_focused_pane_binding(
        &self,
        cx: &Context<RootView>,
    ) -> Option<UiSessionBinding> {
        self.logical_focused_terminal_view_binding(cx)
            .filter(|binding| {
                self.pane_input_handlers
                    .get(&binding.session_id)
                    .is_some_and(|registration| registration.binding == *binding)
            })
    }

    /// Read-only operations still follow the current logical target and modal attribution, but the
    /// survival of writable handlers is not considered as a condition for being readable in the
    /// past. The Quick Open image disables the terminal logic binding, preventing the reuse of the
    /// old terminal as the target when the input field becomes blurred.
    ///
    /// @author kongweiguang
    pub(super) fn logical_focused_terminal_view_binding(
        &self,
        cx: &Context<RootView>,
    ) -> Option<UiSessionBinding> {
        if self.split_target_picker.read(cx).is_open() {
            return None;
        }
        if terminal_input_modal_blocked(
            logical_input_modal_blocked(
                self.connections_modal_is_active(),
                self.snippet_editor_modal_open,
                self.root_confirmation_owner.is_some(),
                self.pending_quit_intent.is_some(),
            ),
            self.quick_open_modal_open,
        ) {
            return None;
        }

        if self.focused_agent_terminal {
            let session_id = self.agent_terminal_session_id.as_ref()?;
            let agent_session_id = self.selected_agent_session_id.as_ref()?;
            let binding = self.terminal_view_bindings.get(session_id)?;
            let expected_owner = SessionOwner::Agent {
                agent_session_id: agent_session_id.clone(),
            };
            return (binding.session_id == *session_id && binding.owner == expected_owner)
                .then(|| binding.clone());
        }

        if self.center_panel != CenterPanel::Terminal {
            return None;
        }
        let snapshot = self.workspace_controller.as_ref()?.snapshot();
        let tab_id = snapshot.active_tab_id.as_ref()?;
        let active_tab = snapshot
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == tab_id)?;
        let layout = active_tab.terminal_layout()?;
        let pane_id = snapshot
            .focused_pane_id
            .as_ref()
            .filter(|pane_id| layout.contains_pane(pane_id))
            .cloned()
            .or_else(|| layout.pane_ids().into_iter().next())?;
        let pane = self.workspace_runtime.pane(&pane_id)?;
        let history_binding = self.terminal_view_bindings.get(pane.session_id.as_ref()?)?;
        let close_failed_history = pane.phase == RuntimePanePhase::CloseFailed
            && self
                .workspace_runtime
                .close_failed_history_binding_matches(&pane_id, history_binding);
        if (pane.phase != RuntimePanePhase::Ready && !close_failed_history)
            || &pane.tab_id != tab_id
        {
            return None;
        }
        let session_id = pane.session_id.as_ref()?;
        let binding = self.terminal_view_bindings.get(session_id)?;
        let expected_owner = SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id,
        };
        (binding.session_id == *session_id && binding.owner == expected_owner)
            .then(|| binding.clone())
    }

    /// Verify that the physical focus, logical current pane, and the immutable bindings specified during registration are all consistent with each other.
    ///
    /// @author kongweiguang
    pub(super) fn pane_input_binding_is_focused(
        &self,
        binding: &UiSessionBinding,
        window: &Window,
        cx: &Context<Self>,
    ) -> bool {
        let Some(registration) = self.pane_input_handlers.get(&binding.session_id) else {
            return false;
        };
        let focus_handle_is_focused = registration
            .entity
            .read(cx)
            .focus_handle()
            .is_focused(window);
        pane_input::input_binding_is_focused(
            binding,
            &registration.binding,
            self.logical_focused_pane_binding(cx).as_ref(),
            focus_handle_is_focused,
        )
    }

    /// When the focus moves away from the pane, any local combinations or drag operations are canceled. This prevents the edges of the pane from being hidden during scrolling, thereby maintaining the reader’s current position.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_unfocused_pane_compositions(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let logical_binding = self.logical_focused_pane_binding(cx);
        let logical_view_binding = self.logical_focused_terminal_view_binding(cx);
        let drag_sessions = self
            .terminal_view_bindings
            .values()
            .filter(|binding| {
                let physical_focus = self
                    .pane_input_handlers
                    .get(&binding.session_id)
                    .map(|registration| {
                        registration
                            .entity
                            .read(cx)
                            .focus_handle()
                            .is_focused(window)
                    })
                    .unwrap_or_else(|| self.focus_handle.is_focused(window));
                !window.is_window_active()
                    || !physical_focus
                    || logical_view_binding.as_ref() != Some(*binding)
            })
            .map(|binding| binding.session_id.clone())
            .collect::<Vec<_>>();
        for session_id in drag_sessions {
            self.cancel_terminal_drag_for_session(&session_id, cx);
        }
        let to_cancel = self
            .pane_input_handlers
            .values()
            .filter_map(|registration| {
                let has_physical_focus = registration
                    .entity
                    .read(cx)
                    .focus_handle()
                    .is_focused(window);
                let is_current = window.is_window_active()
                    && has_physical_focus
                    && logical_binding.as_ref() == Some(&registration.binding);
                (!is_current && registration.entity.read(cx).needs_focus_loss_cancellation())
                    .then(|| registration.entity.clone())
            })
            .collect::<Vec<_>>();
        for handler in to_cancel {
            handler.update(cx, |handler, cx| handler.cancel_for_focus_loss(cx));
        }
    }

    /// It covers both the workspace and the Agent tool views. Once a generation becomes invalid, the old scheduled tasks will automatically terminate, without affecting the completed selections.
    pub(super) fn cancel_terminal_drag_for_session(
        &mut self,
        session_id: &SessionId,
        cx: &mut Context<Self>,
    ) {
        if let Some(tools) = self.workspace_tools.get(session_id) {
            tools.update(cx, |tools, cx| tools.cancel_canvas_selection_gesture(cx));
        }
        if self.agent_terminal_session_id.as_ref() == Some(session_id)
            && let Some(tools) = self.agent_terminal_tools.as_ref()
        {
            tools.update(cx, |tools, cx| tools.cancel_canvas_selection_gesture(cx));
        }
    }

    /// The snapshot and admission only accept the current logical focus. The key-up associated with
    /// binding can still release previously pressed terminal keys. Requests are transmitted between
    /// the command and session FIFO using the same UiInputWorkBox. Bindings are retained as
    /// snapshots, and no duplicate assignments are made along the key-by-key path. Isolation
    /// diagnostics only reveal fixed stages and rejection codes; admission records must be placed
    /// after deduplication, and subsequent discarded submissions cannot be marked as accepted.
    ///
    /// @author kongweiguang
    pub(super) fn handle_pane_input_event(
        &mut self,
        event: &PaneTerminalInputEvent,
        cx: &mut Context<Self>,
    ) {
        let text_probe = if pane_input::ime_diagnostics_enabled() {
            match &event.event {
                TerminalInputEvent::Text(text) => Some((
                    text.encode_utf16().count() as u64,
                    event.binding.session_generation,
                )),
                _ => None,
            }
        } else {
            None
        };
        if let Some((utf16_units, session_generation)) = text_probe {
            tracing::info!(
                event = "TERMINAL_IME_DIAGNOSTIC",
                phase = 20_u64,
                count = utf16_units,
                ime_session_generation = session_generation
            );
        }
        let Some(registration) = self.pane_input_handlers.get(&event.binding.session_id) else {
            if text_probe.is_some() {
                tracing::info!(
                    event = "TERMINAL_IME_DIAGNOSTIC",
                    phase = 21_u64,
                    ime_reason = 1_u64
                );
            }
            return;
        };
        let is_key_release = matches!(
            &event.event,
            TerminalInputEvent::Key(TerminalKeyEvent {
                phase: KeyPhase::Release,
                ..
            })
        );
        if registration.binding != event.binding
            || (!is_key_release
                && self.logical_focused_pane_binding(cx).as_ref() != Some(&event.binding))
        {
            if text_probe.is_some() {
                tracing::info!(
                    event = "TERMINAL_IME_DIAGNOSTIC",
                    phase = 21_u64,
                    ime_reason = if registration.binding != event.binding {
                        2_u64
                    } else {
                        3_u64
                    }
                );
            }
            return;
        }
        if matches!(
            (&event.event, event.text_origin),
            (
                TerminalInputEvent::Text(text),
                Some(PaneTextOrigin::Plain)
            ) if self.consume_duplicate_key_commit(&event.binding.session_id, text)
        ) {
            if text_probe.is_some() {
                tracing::info!(
                    event = "TERMINAL_IME_DIAGNOSTIC",
                    phase = 21_u64,
                    ime_reason = 4_u64
                );
            }
            return;
        }
        if text_probe.is_some() {
            tracing::info!(event = "TERMINAL_IME_DIAGNOSTIC", phase = 22_u64);
        }
        let broadcast_active = matches!(&event.binding.owner, SessionOwner::Ui { .. })
            && self.center_panel == CenterPanel::Terminal
            && self.focused_terminal_session_id().as_ref() == Some(&event.binding.session_id)
            && self.broadcast_session_ids.is_some();
        if broadcast_active {
            self.terminal_command_suggestions.clear();
            self.suggestion_menu_binding = None;
            self.sync_suggestion_menu(cx);
            self.enqueue_session_command(
                SessionCommand::Input {
                    session_id: event.binding.session_id.clone(),
                    event: event.event.clone(),
                },
                cx,
            );
            return;
        }
        let projection = if self
            .pane_input_handlers
            .get(&event.binding.session_id)
            .is_some_and(|registration| registration.entity.read(cx).is_composing())
        {
            UiInputProjection::Invalidates
        } else {
            tracked_projection_for_input(&event.binding.owner, event)
        };
        let suspended_suggestions = self.is_active_suggestion_binding(&event.binding)
            && !matches!(&event.event, TerminalInputEvent::Focus(_))
            && !is_key_release;
        if suspended_suggestions {
            self.terminal_command_suggestions
                .suspend_for_pending_input();
            self.sync_suggestion_menu(cx);
        }
        let plain_text_origin = matches!(
            (&event.event, event.text_origin),
            (TerminalInputEvent::Text(_), Some(PaneTextOrigin::Plain))
        );
        let accepted = self.enqueue_session_command(
            SessionCommand::UiInput(Box::new({
                let mut work = super::session_queue::UiInputWork::new(
                    UiTerminalInputRequest {
                        binding: event.binding.clone(),
                        expected_context: None,
                        projection,
                        event: event.event.clone(),
                    },
                    None,
                );
                // Only submissions using a regular keyboard can be sent to the ASCII batch processing system. In the case of IME submissions, even when individual characters are entered, the original FIFO path remains unchanged.
                work.plain_text_origin = plain_text_origin;
                work
            })),
            cx,
        );
        if !accepted && suspended_suggestions {
            let mode = self.terminal_command_suggestions.active_mode();
            self.request_suggestion_snapshot(event.binding.clone(), mode, false, cx);
        }
    }
}

/// When exiting, the focus is transferred to Root only if the original pane remains active, the
/// window is visible, and there is no menu/search/modal focus owner. The parameterized gate allows
/// for the use of late-life receipts and stack states through pure unit testing.
///
/// @author kongweiguang
fn should_focus_terminal_history_after_exit(
    window_is_active: bool,
    prompt_is_open: bool,
    logical_binding_matches: bool,
    handler_is_focused: bool,
    search_is_open: bool,
    app_overlay_is_open: bool,
) -> bool {
    window_is_active
        && !prompt_is_open
        && logical_binding_matches
        && handler_is_focused
        && !search_is_open
        && !app_overlay_is_open
}

/// Historical focus targets can only be identified by the same read-only binding that has been reserved. New sessions that currently lack a handler cannot be considered as historical pages.
///
/// @author kongweiguang
fn is_retired_history_binding(
    current_binding: Option<&UiSessionBinding>,
    expected_binding: &UiSessionBinding,
    has_input_handler: bool,
) -> bool {
    !has_input_handler && current_binding == Some(expected_binding)
}

#[cfg(test)]
#[path = "../../tests/unit/root_pane_input_focus.rs"]
mod history_focus_tests;
