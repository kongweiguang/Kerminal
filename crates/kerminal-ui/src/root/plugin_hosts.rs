//! 主机提供方的异步打开边界；配置与协议资源仍归应用服务所有。
//!
//! @author kongweiguang

use super::*;
use kerminal_application::connections::host_types::PluginHostOpenIntent;
use kerminal_domain::connections::RemoteProtocol;
use tokio_util::sync::{CancellationToken, DropGuard};

/// 请求 owner 被导航替换或窗口释放时传播取消，不把后台任务简单丢弃。
pub(super) struct PendingPluginHostOpen {
    request_id: String,
    navigation_generation: u64,
    _cancellation: DropGuard,
}

impl RootView {
    /// 本地主机仍由原有 profile 用例创建终端，目录存在时先经过与远程相同的提供方校验。
    /// 无目录仅供未装配插件服务的独立 UI 宿主使用，生产组合根始终注入完整目录。
    ///
    /// @author kongweiguang
    pub(super) fn open_saved_local_host(
        &mut self,
        profile_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.services.plugin_hosts.is_none() {
            self.create_terminal_for_target(
                super::connections::local_profile_target_request(profile_id),
                window,
                cx,
            );
            return;
        }
        match HostId::parse(profile_id) {
            Ok(host_id) => self.open_plugin_host(host_id, window, cx),
            Err(_) => {
                self.status = Some(crate::locale::text(
                    "本地主机标识无效，请刷新后重试。",
                    "The local host identity is invalid. Refresh and try again.",
                ));
                cx.notify();
            }
        }
    }

    /// 所有中央导航共用取消入口；已经受理的会话资源不在这里关闭。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_plugin_host_open(&mut self) {
        self.pending_plugin_host_open = None;
    }

    /// 内容标签受理后才收起主机抽屉；实例恢复失败仍展示原标签和重试入口。
    /// 抽屉仍持有焦点时在卸载后再次请求内容焦点，已转移的焦点不被关闭动作抢回。
    ///
    /// @author kongweiguang
    pub(super) fn open_plugin_host_content(
        &mut self,
        provider_id: &str,
        request: &crate::plugins::actions::OpenContentTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> kerminal_application::AppResult<()> {
        let declaration = self
            .services
            .plugins
            .content_type(&request.content_id)
            .ok_or_else(|| kerminal_application::AppError::not_found("内容提供方不可用"))?;
        // 声明与被禁用的归属单元分离保存；打开内容必须同时通过启用视图。
        if !self
            .services
            .plugins
            .content_type_enabled(&request.content_id)
        {
            return Err(kerminal_application::AppError::not_found(
                "内容提供方不可用",
            ));
        }
        if declaration.provider.as_str() != provider_id {
            return Err(kerminal_application::AppError::conflict(
                "主机不能打开其它提供方的内容",
            ));
        }
        let tab_id = self.open_plugin_tab(request, window, cx)?;
        if self.compact_host_drawer_open {
            if self.tool_rail_rendered_compact.0 && self.tool_rail_rendered_compact.1.is_some() {
                self.tool_rail_state
                    .hide_compact_drawer_for_tab(Some(&tab_id));
            }
            let drawer_had_focus = self
                .compact_drawer_focus_handle
                .contains_focused(window, cx);
            self.close_compact_drawer_for_center_navigation(window, cx);
            let scope = crate::plugins::content::ContentScope::Tab(tab_id);
            if drawer_had_focus
                && !self.content_failures.contains_key(&scope)
                && let Err(error) = self.content_host.focus(&scope, window, cx)
            {
                self.status = Some(error.public_message().to_owned().into());
            }
        }
        Ok(())
    }

    /// 只把已保存主机交给冻结提供方；收到结果后再次核对请求及导航身份。
    /// 提供方返回打开意图，不获得窗口、Root 或会话注册表的所有权。
    ///
    /// @author kongweiguang
    pub(super) fn open_plugin_host(
        &mut self,
        host_id: HostId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.host_shutdown_requested || self.tool_panel_overlay_focus_is_blocked(window, cx) {
            return;
        }
        let Some(service) = self.services.plugin_hosts.clone() else {
            self.status = Some(crate::locale::text(
                "主机提供方不可用。",
                "The host provider is unavailable.",
            ));
            cx.notify();
            return;
        };
        // 导航和 Root 可能处于不同刷新代次；打开前用当前快照复核插件启停，禁用时保留配置。
        let disabled_host = self
            .host_navigation
            .as_ref()
            .and_then(|navigation| navigation.read(cx).plugin_host_snapshot(&host_id))
            .filter(|host| !service.host_enabled(host));
        if disabled_host.is_some() {
            self.status = Some(crate::locale::text(
                "插件主机已禁用，配置仍保留供查看或迁移。",
                "This plugin host is disabled; its configuration is kept for review or migration.",
            ));
            cx.notify();
            return;
        }
        let cancellation = CancellationToken::new();
        let request_id = uuid::Uuid::new_v4().to_string();
        self.pending_plugin_host_open = Some(PendingPluginHostOpen {
            request_id: request_id.clone(),
            navigation_generation: self.surface_navigation_generation,
            _cancellation: cancellation.clone().drop_guard(),
        });
        let executor = self.services.executor.clone();
        let window_handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            let task_host = host_id.clone();
            let result = executor
                .run_cancellable(cancellation, move |cancel| async move {
                    service.open(&task_host, cancel).await
                })
                .await;
            let _ = cx.update_window(window_handle, move |_, window, app| {
                let _ = this.update(app, |root, cx| {
                    let accepts = root
                        .pending_plugin_host_open
                        .as_ref()
                        .is_some_and(|pending| {
                            pending.request_id == request_id
                                && pending.navigation_generation
                                    == root.surface_navigation_generation
                        });
                    if !accepts || root.host_shutdown_requested {
                        return;
                    }
                    root.pending_plugin_host_open = None;
                    let opened = result.and_then(|intent| match intent {
                        PluginHostOpenIntent::Builtin(intent) => {
                            if intent.host_id != host_id {
                                return Err(kerminal_application::AppError::conflict(
                                    "主机提供方返回了不匹配的目标",
                                ));
                            }
                            if intent.configuration_type == "local" {
                                root.selected_host_id = None;
                                root.selected_plugin_host_id = None;
                                root.refresh_operations_panel_targets(cx);
                                root.create_terminal_for_target(
                                    TerminalTargetRequest::ProfileLocal {
                                        profile_id: host_id.as_str().to_owned(),
                                    },
                                    window,
                                    cx,
                                );
                                return Ok(());
                            }
                            let protocol = match intent.configuration_type.as_str() {
                                "ssh" => RemoteProtocol::Ssh,
                                "sftp" => RemoteProtocol::Sftp,
                                "telnet" => RemoteProtocol::Telnet,
                                "serial" => RemoteProtocol::Serial,
                                "rdp" => RemoteProtocol::Rdp,
                                _ => {
                                    return Err(kerminal_application::AppError::unsupported(
                                        "内置主机提供方返回了未知协议",
                                    ));
                                }
                            };
                            let panel = root.connections_panel.clone().ok_or_else(|| {
                                kerminal_application::AppError::unsupported("主机连接服务不可用")
                            })?;
                            if !panel.update(cx, |panel, cx| {
                                panel.request_connect_builtin_host(&host_id, protocol, cx)
                            }) {
                                return Err(kerminal_application::AppError::conflict(
                                    "主机配置已变化，请刷新后重试",
                                ));
                            }
                            Ok(())
                        }
                        PluginHostOpenIntent::Terminal(target) => {
                            root.create_plugin_host_terminal_tab(host_id, target, window, cx);
                            Ok(())
                        }
                        PluginHostOpenIntent::Content {
                            provider_id,
                            content_type_id,
                            title,
                            state_version,
                            state,
                        } => root.open_plugin_host_content(
                            &provider_id,
                            &crate::plugins::actions::OpenContentTab {
                                content_id: content_type_id,
                                title,
                                state_version,
                                state,
                            },
                            window,
                            cx,
                        ),
                        PluginHostOpenIntent::Rdp {
                            host_id: requested_host_id,
                        } => {
                            if requested_host_id != host_id {
                                return Err(kerminal_application::AppError::conflict(
                                    "主机提供方返回了不匹配的 RDP 目标",
                                ));
                            }
                            let panel = root.connections_panel.clone().ok_or_else(|| {
                                kerminal_application::AppError::unsupported("RDP 启动服务不可用")
                            })?;
                            if !panel.update(cx, |panel, cx| {
                                panel.request_connect_builtin_host(
                                    &requested_host_id,
                                    RemoteProtocol::Rdp,
                                    cx,
                                )
                            }) {
                                return Err(kerminal_application::AppError::conflict(
                                    "RDP 主机配置已变化，请刷新后重试",
                                ));
                            }
                            Ok(())
                        }
                        _ => Err(kerminal_application::AppError::unsupported(
                            "当前版本不支持此主机打开方式",
                        )),
                    });
                    if let Err(error) = opened {
                        root.status = Some(error.public_message().to_owned().into());
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// 打开插件主机终端意图，创建真实终端标签并只持久化 `WorkspaceTargetRef::PluginHost`。
    /// 绝不把插件返回的环境变量、命令或明文参数写入 `workspace-session.json`，冷启动统一重走 `host.open`。
    ///
    /// @author kongweiguang
    fn create_plugin_host_terminal_tab(
        &mut self,
        host_id: HostId,
        target: kerminal_domain::sessions::SessionTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.host_shutdown_requested
            || self.pending_quit_intent.is_some()
            || self.quit_ready_intent.is_some()
        {
            return;
        }
        if self.workspace_load_pending {
            self.status = Some("正在读取工作区，请稍后再创建终端。".into());
            cx.notify();
            return;
        }
        if self.is_creating_session {
            self.status = Some(crate::locale::text(
                "正在创建终端，请稍后重试。",
                "A terminal is being created. Try again when it finishes.",
            ));
            cx.notify();
            return;
        }
        self.is_creating_session = true;
        self.pending_terminal_creation_owner = None;
        self.status = Some("正在连接终端…".into());

        let recovery_reserved_height = recovery_banner_height(&self.configuration_recovery);
        let size =
            terminal_size_for_window(window, recovery_reserved_height, &self.terminal_metrics);
        let tab_title = self
            .host_navigation
            .as_ref()
            .and_then(|navigation| navigation.read(cx).display_name_for(&host_id))
            .map(|name| name.to_string())
            .unwrap_or_else(|| host_id.as_str().to_owned());
        let pane = plugin_host_terminal_pane(host_id, &target, &tab_title);
        let reservation =
            match self.reserve_new_workspace_terminal_tab(pane, tab_title, size, false, cx) {
                Ok(reservation) => reservation,
                Err(error) => {
                    self.finish_unreserved_terminal_creation();
                    self.status = Some(error);
                    cx.notify();
                    return;
                }
            };
        let pane_id = reservation.pane_id.clone();
        self.set_center_panel(CenterPanel::Terminal, window, cx);
        self.remember_new_workspace_pane_focus_intent(
            reservation.tab_id.clone(),
            pane_id.clone(),
            reservation.generation,
            window,
            cx,
        );
        if self
            .workspace_runtime
            .set_pending_size(&pane_id, size)
            .is_err()
        {
            self.cancel_workspace_restore(&pane_id);
            let _ = self.workspace_runtime.remove_empty_pane(&pane_id);
            self.workspace_runtime
                .remove_tab_layout(&reservation.tab_id);
            self.finish_unreserved_terminal_creation();
            self.status = Some("无法为终端 pane 保留窗口尺寸。".into());
            self.refresh_workspace_views(cx);
            cx.notify();
            return;
        }
        let _ = self
            .workspace_runtime
            .set_restore_target(&pane_id, target.clone());

        #[cfg(feature = "acceptance-metrics")]
        if matches!(target, kerminal_domain::sessions::SessionTarget::Local(_)) {
            self.pending_fresh_terminal_probes
                .insert(pane_id.clone(), reservation.generation);
        }

        self.set_pending_terminal_creation_owner(
            reservation.tab_id.clone(),
            pane_id.clone(),
            reservation.generation,
        );
        if let Err(error) = self.open_workspace_terminal_pane(
            terminal_open::WorkspaceTerminalOpenRequest {
                tab_id: reservation.tab_id.clone(),
                pane_id: pane_id.clone(),
                kind: WorkspaceTerminalOpenKind::Direct(target),
                size,
                lease: None,
                transient: reservation.transient,
                generation: reservation.generation,
                cancellation: reservation.cancellation.clone(),
            },
            cx,
        ) {
            if !self.rollback_unpublished_terminal_creation(
                &reservation.tab_id,
                &pane_id,
                reservation.generation,
            ) {
                reservation.cancellation.cancel();
                self.finish_pending_terminal_creation(
                    &reservation.tab_id,
                    &pane_id,
                    reservation.generation,
                );
            }
            self.status = Some(error);
            self.refresh_workspace_views(cx);
            cx.notify();
        }
    }
}

/// 构造插件托管终端对应的工作区持久 pane，只保存 `WorkspaceTargetRef::PluginHost { host_id }`，
/// 刻意清空 `shell`/`args`/`cwd`/`env`/`remote_command` 防止任何插件运行态秘密落盘。
///
/// @author kongweiguang
pub(super) fn plugin_host_terminal_pane(
    host_id: HostId,
    target: &kerminal_domain::sessions::SessionTarget,
    title: &str,
) -> WorkspaceSessionPane {
    let mode = match target {
        kerminal_domain::sessions::SessionTarget::Local(_) => WorkspacePaneMode::Local,
        kerminal_domain::sessions::SessionTarget::Ssh(_) => WorkspacePaneMode::Ssh,
        kerminal_domain::sessions::SessionTarget::Telnet(_) => WorkspacePaneMode::Telnet,
        kerminal_domain::sessions::SessionTarget::Serial(_) => WorkspacePaneMode::Serial,
        kerminal_domain::sessions::SessionTarget::Container(_) => WorkspacePaneMode::Container,
    };
    WorkspaceSessionPane {
        id: PaneId::new(),
        title: title.to_owned(),
        machine_id: host_id.as_str().to_owned(),
        mode,
        target: Some(WorkspaceTargetRef::PluginHost { host_id }),
        remote_host_id: None,
        container_id: None,
        profile_id: None,
        shell: None,
        args: None,
        cwd: None,
        current_cwd: None,
        env: None,
        remote_command: None,
        tmux_binding: None,
        prompt: String::new(),
        status: WorkspaceMachineStatus::Offline,
        latency_ms: None,
        local_machine_scope: Some(
            kerminal_application::workspace::WorkspaceLocalMachineScope::Workspace,
        ),
        output_history: None,
    }
}
