//! 终端输入建议上下文桥接、后台探测调度与候选菜单事件处理模块。
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// 只有焦点仍属于该 pane 的可信 UI owner 时，建议查询和接受才可以消费按键。
    pub(super) fn is_active_suggestion_binding(&self, binding: &UiSessionBinding) -> bool {
        if self.center_panel != CenterPanel::Terminal || self.focused_agent_terminal {
            return false;
        }
        let SessionOwner::Ui { tab_id, pane_id } = &binding.owner else {
            return false;
        };
        let Some(controller) = self.workspace_controller.as_ref() else {
            return false;
        };
        let snapshot = controller.snapshot();
        snapshot.active_tab_id.as_ref() == Some(tab_id)
            && snapshot.focused_pane_id.as_ref() == Some(pane_id)
            && self.workspace_runtime.session_for_pane(pane_id) == Some(&binding.session_id)
            && self
                .pane_input_handlers
                .get(&binding.session_id)
                .is_some_and(|registration| registration.binding == *binding)
    }

    /// 返回与活动 handler 完全同代且 prompt 可用的服务上下文，拒绝从渲染行重建命令行。
    pub(super) fn suggestion_context_for_binding(
        &self,
        binding: &UiSessionBinding,
    ) -> Option<TerminalCommandContext> {
        if !self.is_active_suggestion_binding(binding) {
            return None;
        }
        let cached = self.terminal_command_contexts.get(&binding.session_id)?;
        (cached.binding == *binding
            && cached.context.session_id == binding.session_id
            && cached.context.owner == binding.owner
            && cached.context.session_generation == binding.session_generation
            && cached.context.prompt_ready
            && !cached.context.alternate_screen)
            .then(|| cached.context.clone())
    }

    /// pane 或 session generation 切换时只把当前可信 context 交给建议 controller。
    pub(super) fn refresh_active_suggestion_context(&mut self, cx: &mut Context<Self>) {
        let active_context = self.active_session_id().and_then(|session_id| {
            let binding = self
                .pane_input_handlers
                .get(&session_id)
                .map(|registration| registration.binding.clone())?;
            self.suggestion_context_for_binding(&binding)
                .map(|context| (binding, context))
        });
        let Some((binding, context)) = active_context else {
            self.terminal_command_suggestions.observe_context(None);
            self.suggestion_menu_binding = None;
            self.sync_suggestion_menu(cx);
            return;
        };
        if self
            .suggestion_menu_binding
            .as_ref()
            .is_some_and(|current| current != &binding)
        {
            self.suggestion_menu_binding = None;
        }
        if !self
            .terminal_command_suggestions
            .observe_context(Some(&context))
        {
            self.suggestion_menu_binding = None;
        }
        self.sync_suggestion_menu(cx);
    }

    /// 同步只读菜单投影；候选和请求代次始终由 bridge 持有，关闭时释放订阅实体。
    pub(super) fn sync_suggestion_menu(&mut self, cx: &mut Context<Self>) {
        let Some(projection) = self.terminal_command_suggestions.menu_projection() else {
            self.suggestion_menu = None;
            self.suggestion_menu_binding = None;
            self._suggestion_menu_subscription = None;
            return;
        };
        if self.suggestion_menu_binding.is_none() {
            self.suggestion_menu = None;
            self._suggestion_menu_subscription = None;
            return;
        }
        if let Some(menu) = self.suggestion_menu.as_ref() {
            menu.update(cx, |menu, cx| menu.set_projection(projection, cx));
            return;
        }
        let menu = cx.new(|_| command_suggestions::TerminalCommandSuggestionMenu::new(projection));
        let subscription = cx.subscribe(
            &menu,
            |root, source, event: &command_suggestions::TerminalCommandSuggestionMenuEvent, cx| {
                root.handle_suggestion_menu_event(source.clone(), event, cx);
            },
        );
        self.suggestion_menu = Some(menu);
        self._suggestion_menu_subscription = Some(subscription);
    }

    /// 手动请求立即探测，自动请求在 FIFO 空闲后合并短时间输入；探测不复用旧命令行投影。
    pub(super) fn request_suggestion_snapshot(
        &mut self,
        binding: UiSessionBinding,
        mode: SuggestionQueryMode,
        immediate: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.is_active_suggestion_binding(&binding) {
            return false;
        }
        let Some(job) = self
            .terminal_command_suggestions
            .begin_snapshot(binding.clone(), mode)
        else {
            return false;
        };
        self.suggestion_menu_binding = (mode == SuggestionQueryMode::Menu).then_some(binding);
        self.pending_suggestion_snapshot = Some((job, immediate));
        self.sync_suggestion_menu(cx);
        self.start_pending_suggestion_snapshot(cx);
        cx.notify();
        true
    }

    /// 空闲 lane 合并 50ms 连续输入，为 Shell 读回和首帧留出响应预算；失败按同一绑定能力提示恢复。
    pub(super) fn start_pending_suggestion_snapshot(&mut self, cx: &mut Context<Self>) {
        let Some((job, _)) = self.pending_suggestion_snapshot.as_ref() else {
            return;
        };
        if !self
            .terminal_command_suggestions
            .snapshot_is_current(job.request_generation, &job.binding)
            || !self.is_active_suggestion_binding(&job.binding)
        {
            self.pending_suggestion_snapshot = None;
            return;
        }
        if !self.session_commands.is_idle(&job.binding.session_id) {
            return;
        }
        let Some((job, immediate)) = self.pending_suggestion_snapshot.take() else {
            return;
        };
        let binding = job.binding.clone();
        let io_binding = binding.clone();
        let generation = job.request_generation;
        let executor = self.services.executor.clone();
        let sessions = self.services.sessions.clone();
        cx.spawn(async move |this, cx| {
            if !immediate {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(50))
                    .await;
            }
            if job.cancellation.is_cancelled() {
                return;
            }
            let result = executor
                .run_cancellable(job.cancellation, move |cancellation| async move {
                    let snapshot_result: kerminal_application::AppResult<_> = async {
                        let snapshot = sessions
                            .request_shell_editing_snapshot(io_binding.clone(), cancellation)
                            .await?;
                        let context = sessions
                            .terminal_command_context(io_binding.session_id.clone())
                            .await?;
                        Ok((snapshot, context))
                    }
                    .await;
                    let availability = if snapshot_result.is_err() {
                        sessions.shell_editing_availability(io_binding).await.ok()
                    } else {
                        None
                    };
                    Ok((snapshot_result, availability))
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if !root
                    .terminal_command_suggestions
                    .snapshot_is_current(generation, &binding)
                    || !root.is_active_suggestion_binding(&binding)
                {
                    return;
                }
                if !root.session_commands.is_idle(&binding.session_id) {
                    let mode = root.terminal_command_suggestions.active_mode();
                    root.request_suggestion_snapshot(binding.clone(), mode, immediate, cx);
                    return;
                }
                match result {
                    Ok((Ok((snapshot, context)), _))
                        if snapshot.binding == binding
                            && snapshot.context == context.version()
                            && root
                                .command_line_projection
                                .seed_shell_snapshot(&snapshot, &context) =>
                    {
                        root.terminal_command_contexts.insert(
                            binding.session_id.clone(),
                            CachedTerminalCommandContext {
                                binding: binding.clone(),
                                context: context.clone(),
                            },
                        );
                        if let Some(job) = root
                            .terminal_command_suggestions
                            .snapshot_received(generation, &context, snapshot)
                        {
                            root.sync_suggestion_menu(cx);
                            root.run_terminal_suggestion_job(job, cx);
                        } else {
                            root.terminal_command_suggestions
                                .snapshot_failed(generation, &binding, None);
                        }
                    }
                    Ok((Err(kerminal_application::AppError::Invalid { context }), _))
                        if context == kerminal_application::sessions::SHELL_EDITING_INPUT_TOO_LONG_CONTEXT =>
                    {
                        root.terminal_command_suggestions
                            .snapshot_input_too_long(generation, &binding);
                    }
                    Ok((_, availability)) => {
                        root.terminal_command_suggestions.snapshot_failed(
                            generation,
                            &binding,
                            availability,
                        );
                    }
                    Err(_) => {
                        root.terminal_command_suggestions
                            .snapshot_failed(generation, &binding, None);
                    }
                }
                root.sync_suggestion_menu(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 在 application executor 中运行可取消查询，主线程仅应用当前快照的增量及最终结果。
    pub(super) fn run_terminal_suggestion_job(
        &mut self,
        job: command_suggestions::TerminalSuggestionJob,
        cx: &mut Context<Self>,
    ) {
        let generation = job.request_generation();
        let Some(commands) = self.services.commands.clone() else {
            self.terminal_command_suggestions.fail_request(generation);
            self.sync_suggestion_menu(cx);
            return;
        };
        let executor = self.services.executor.clone();
        let (updates, mut receiver) =
            kerminal_application::commands::TerminalSuggestionProgressPublisher::channel();
        cx.spawn(async move |this, cx| {
            while let Some(progress) = receiver.recv().await {
                if this
                    .update(cx, |root, cx| {
                        if root
                            .terminal_command_suggestions
                            .is_request_current(generation)
                            && root
                                .terminal_command_suggestions
                                .apply_progress(progress, false)
                        {
                            root.sync_suggestion_menu(cx);
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let result = command_suggestions::TerminalCommandSuggestionBridge::run(
                job,
                executor,
                commands,
                Some(updates),
            )
            .await;
            let _ = this.update(cx, |root, cx| {
                if !root
                    .terminal_command_suggestions
                    .is_request_current(generation)
                {
                    return;
                }
                match result {
                    Ok(progress) => {
                        root.terminal_command_suggestions
                            .apply_progress(progress, true);
                    }
                    Err(_) => {
                        root.terminal_command_suggestions.fail_request(generation);
                    }
                }
                root.sync_suggestion_menu(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 菜单事件带原查询代次和 binding；过期候选不会跨 pane，work 从命令队列只装箱一次。
    /// 打开片段面板也算显式导航，旧 SFTP 预检不能在随后完成时把用户拉回文件工作台。
    ///
    /// @author kongweiguang
    pub(super) fn handle_suggestion_menu_event(
        &mut self,
        source: Entity<command_suggestions::TerminalCommandSuggestionMenu>,
        event: &command_suggestions::TerminalCommandSuggestionMenuEvent,
        cx: &mut Context<Self>,
    ) {
        if !self
            .suggestion_menu
            .as_ref()
            .is_some_and(|menu| menu.entity_id() == source.entity_id())
        {
            return;
        }
        let Some(binding) = self.suggestion_menu_binding.clone() else {
            return;
        };
        if !self.is_active_suggestion_binding(&binding) {
            self.terminal_command_suggestions.clear();
            self.suggestion_menu_binding = None;
            self.sync_suggestion_menu(cx);
            return;
        }
        match event {
            command_suggestions::TerminalCommandSuggestionMenuEvent::Dismiss {
                request_generation,
            } if self
                .terminal_command_suggestions
                .is_menu_projection_current(*request_generation) =>
            {
                self.terminal_command_suggestions.dismiss_menu();
                self.suggestion_menu_binding = None;
                self.sync_suggestion_menu(cx);
                cx.notify();
            }
            command_suggestions::TerminalCommandSuggestionMenuEvent::Retry {
                request_generation,
            } if self
                .terminal_command_suggestions
                .is_request_current(*request_generation) =>
            {
                self.request_suggestion_snapshot(binding, SuggestionQueryMode::Menu, true, cx);
            }
            command_suggestions::TerminalCommandSuggestionMenuEvent::Accept {
                request_generation,
                candidate_id,
                partial_accept,
            } if self
                .terminal_command_suggestions
                .is_request_current(*request_generation) =>
            {
                let Some(context) = self.suggestion_context_for_binding(&binding) else {
                    return;
                };
                if !self.session_commands.is_idle(&binding.session_id) {
                    self.status = Some("终端仍有输入等待写入，请稍后接受建议。".into());
                    cx.notify();
                    return;
                }
                let Some(acceptance) = self
                    .terminal_command_suggestions
                    .accept_candidate_for_generation(
                        *request_generation,
                        candidate_id,
                        *partial_accept,
                        &context,
                    )
                else {
                    return;
                };
                if acceptance.activation
                    == kerminal_domain::commands::CommandSuggestionActivation::OpenSnippetPanel
                {
                    let navigation_generation = self.surface_navigation_generation;
                    let window_handle = self.window_handle;
                    cx.spawn(async move |this, cx| {
                        let _ = cx.update_window(window_handle, move |_, window, app| {
                            let _ = this.update(app, |root, cx| {
                                if root.surface_navigation_generation == navigation_generation
                                    && !root.host_shutdown_requested
                                    && root.is_active_suggestion_binding(&binding)
                                {
                                    root.open_snippets_content(window, cx);
                                }
                            });
                        });
                    })
                    .detach();
                    return;
                }
                if acceptance.shell_snapshot.is_none() {
                    self.terminal_command_suggestions.clear();
                    self.suggestion_menu_binding = None;
                    self.sync_suggestion_menu(cx);
                    return;
                }
                let Some(request) = self.terminal_command_suggestions.acceptance_input_request(
                    &acceptance,
                    0,
                    &context,
                ) else {
                    return;
                };
                let mode = SuggestionQueryMode::Menu;
                if !self.enqueue_session_command(
                    SessionCommand::UiInput(Box::new(session_queue::UiInputWork::new(
                        request,
                        Some(session_queue::SuggestionAcceptanceWrite {
                            acceptance: acceptance.clone(),
                            event_index: 0,
                            mode,
                        }),
                    ))),
                    cx,
                ) {
                    self.terminal_command_suggestions
                        .acceptance_input_failed(&acceptance, 0);
                    self.suggestion_menu_binding = None;
                    self.sync_suggestion_menu(cx);
                } else {
                    self.suggestion_menu_binding = None;
                    self.sync_suggestion_menu(cx);
                }
            }
            _ => {}
        }
    }

    /// 只在同一 FIFO 空闲时开始建议接受；初始 work 只装箱一次，后续编辑仍由前项 ACK 推进。
    ///
    /// @author kongweiguang
    pub(super) fn enqueue_suggestion_acceptance(
        &mut self,
        binding: UiSessionBinding,
        context: &TerminalCommandContext,
        acceptance: command_suggestions::TerminalSuggestionAcceptance,
        mode: SuggestionQueryMode,
        cx: &mut Context<Self>,
    ) -> bool {
        if acceptance.shell_snapshot.is_none()
            || !self.session_commands.is_idle(&binding.session_id)
        {
            self.terminal_command_suggestions.clear();
            self.suggestion_menu_binding = None;
            self.sync_suggestion_menu(cx);
            return false;
        }
        let Some(request) =
            self.terminal_command_suggestions
                .acceptance_input_request(&acceptance, 0, context)
        else {
            return false;
        };
        let accepted = self.enqueue_session_command(
            SessionCommand::UiInput(Box::new(session_queue::UiInputWork::new(
                request,
                Some(session_queue::SuggestionAcceptanceWrite {
                    acceptance: acceptance.clone(),
                    event_index: 0,
                    mode,
                }),
            ))),
            cx,
        );
        if !accepted {
            self.terminal_command_suggestions
                .acceptance_input_failed(&acceptance, 0);
        }
        self.suggestion_menu_binding = None;
        self.sync_suggestion_menu(cx);
        accepted
    }
}
