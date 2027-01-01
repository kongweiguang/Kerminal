//! RootView 共享的内部状态类型、命令载荷、创建归属与终端标题/模态判定纯函数。
//!
//! @author kongweiguang

use super::*;

/// 模态编辑器拥有按键输入时，终端迟到的 plain/IME 事件不能再路由到 pane。
/// 设置页已迁移为工作区标签，切换到设置标签时中心区不再是终端，自然隔离终端输入而无需作为全屏模态阻塞。
///
/// @author kongweiguang
pub(super) fn logical_input_modal_blocked(
    connections_modal_open: bool,
    snippet_editor_modal_open: bool,
    root_confirmation_open: bool,
    quit_pending: bool,
) -> bool {
    connections_modal_open || snippet_editor_modal_open || root_confirmation_open || quit_pending
}

/// 提取当前窗口已注册的外部插件工具展示元数据，供设置工具栏配置页渲染名称、说明与图标。
///
/// @author kongweiguang
pub(super) fn registered_plugin_tool_presentations(
    plugin_tools: &crate::plugins::tools::PluginTools,
) -> Vec<(ToolRailToolId, crate::plugins::tools::ToolPresentation)> {
    plugin_tools
        .registered_tools()
        .into_iter()
        .filter(|tool| matches!(tool, ToolRailToolId::Plugin(_)))
        .filter_map(|tool| {
            plugin_tools
                .presentation(tool)
                .map(|presentation| (tool, presentation))
        })
        .collect()
}

/// Root 合并既有逻辑模态与常驻 Quick Open 的镜像状态，避免为输入门禁重入读取面板 Entity。
/// Quick Open 打开期间任何下层终端输入路径都必须拒绝；显式选择事件会先清镜像再执行动作。
///
/// @author kongweiguang
pub(super) fn terminal_input_modal_blocked(
    existing_modal_blocked: bool,
    quick_open_modal_open: bool,
) -> bool {
    existing_modal_blocked || quick_open_modal_open
}

/// 危险操作的原始业务实体留在各 feature，Root 只协调一个遮罩与输入焦点边界。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RootConfirmationOwner {
    Operations,
    FileDelete,
    Editor,
}

pub(super) struct PendingKeyCommit {
    pub(super) session_id: SessionId,
    pub(super) text: String,
    pub(super) generation: u64,
}

/// 容器 exec 的刷新归属按创建时目标固定，不能在完成时借用面板当前选中的容器。
pub(super) struct ContainerExecRefreshTarget {
    pub(super) operations: Entity<crate::features::operations::OperationsView>,
    pub(super) host_id: Option<HostId>,
    pub(super) runtime: ContainerRuntime,
}

/// 新标签终端创建的唯一归属；只有相同 tab、pane 和恢复代次的回执才能解除忙状态。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingTerminalCreationOwner {
    pub(super) tab_id: TabId,
    pub(super) pane_id: PaneId,
    pub(super) generation: u64,
}

impl PendingTerminalCreationOwner {
    /// 完整身份匹配阻止旧请求回执解除新请求的忙状态。
    ///
    /// @author kongweiguang
    pub(super) fn matches(&self, tab_id: &TabId, pane_id: &PaneId, generation: u64) -> bool {
        self.tab_id == *tab_id && self.pane_id == *pane_id && self.generation == generation
    }
}

/// 只回滚仍由同一创建 owner 持有的未发布单 pane reservation；删除令牌和代次使迟到回执失效。
/// 已发布 tab、分屏操作、真实 session 或待清理 owner 都继续由原工作区生命周期处理。
/// 显式借用各状态槽以复用生产清理逻辑做无窗口回归，不为一次性回滚引入新的状态所有者。
///
/// @author kongweiguang
#[allow(clippy::too_many_arguments)]
pub(super) fn rollback_unpublished_terminal_creation_state(
    runtime: &mut WorkspaceRuntime,
    controller: Option<&WorkspaceController>,
    has_workspace_resource_operation: bool,
    restore_generations: &mut HashMap<PaneId, u64>,
    restore_cancellations: &mut HashMap<PaneId, CancellationToken>,
    pending_owner: &mut Option<PendingTerminalCreationOwner>,
    is_creating_session: &mut bool,
    pending_focus_intent: &mut Option<PendingPaneFocusIntent>,
    #[cfg(feature = "acceptance-metrics")] pending_fresh_terminal_probes: &mut HashMap<PaneId, u64>,
    tab_id: &TabId,
    pane_id: &PaneId,
    generation: u64,
) -> bool {
    let Some(controller) = controller else {
        return false;
    };
    if has_workspace_resource_operation
        || controller
            .snapshot()
            .terminal_tabs
            .iter()
            .any(|tab| tab.id() == tab_id)
        || !restore_generations
            .get(pane_id)
            .is_some_and(|current| *current == generation)
        || !restore_cancellations
            .get(pane_id)
            .is_some_and(|cancellation| !cancellation.is_cancelled())
        || !pending_owner
            .as_ref()
            .is_some_and(|owner| owner.matches(tab_id, pane_id, generation))
    {
        return false;
    }

    let Some(runtime_pane) = runtime.pane(pane_id) else {
        return false;
    };
    if runtime_pane.tab_id != *tab_id
        || runtime_pane.session_id.is_some()
        || !matches!(
            runtime_pane.phase,
            RuntimePanePhase::RestorePending | RuntimePanePhase::RestoreFailed
        )
        || runtime.orphan_cleanup_for_pane(pane_id).next().is_some()
        || runtime.orphan_cleanup_for_tab(tab_id).next().is_some()
    {
        return false;
    }
    let Some(layout) = runtime.tab_layout(tab_id) else {
        return false;
    };
    let layout_panes = layout.pane_ids();
    if layout_panes.len() != 1 || layout_panes.first() != Some(pane_id) {
        return false;
    }
    if !matches!(runtime.remove_empty_pane(pane_id), Ok(true)) {
        return false;
    }
    runtime.remove_tab_layout(tab_id);

    if let Some(cancellation) = restore_cancellations.remove(pane_id) {
        cancellation.cancel();
    }
    restore_generations.remove(pane_id);
    *pending_owner = None;
    *is_creating_session = false;
    if pending_focus_intent.as_ref().is_some_and(|intent| {
        intent.tab_id == *tab_id
            && intent.pane_id == *pane_id
            && intent.restore_generation == Some(generation)
    }) {
        *pending_focus_intent = None;
    }
    #[cfg(feature = "acceptance-metrics")]
    if pending_fresh_terminal_probes.get(pane_id) == Some(&generation) {
        pending_fresh_terminal_probes.remove(pane_id);
    }
    true
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CenterPanel {
    Terminal,
    Files,
    Editor,
    Preferences,
    Commands,
    Connections,
    Agents,
    /// 所有注册内容共用一个导航入口；具体身份留在实例宿主而不是扩充核心枚举。
    Contributed,
}

/// 将会话目标投影为 v3 可恢复意图；Telnet/Serial 的运行目标不含 HostId，必须由连接请求补入，
/// 否则不能写出可恢复引用，也不能把已创建的 session 伪装成可持久 pane。
///
/// @author kongweiguang
pub(super) fn workspace_pane_for_terminal_target(
    target: Option<&SessionTarget>,
    title: &str,
    host_id: Option<&HostId>,
) -> (WorkspaceSessionPane, bool) {
    let mut transient = false;
    let mut pane = WorkspaceSessionPane {
        id: PaneId::new(),
        title: title.to_owned(),
        machine_id: "machine-local".to_owned(),
        mode: WorkspacePaneMode::Local,
        target: Some(WorkspaceTargetRef::Local { profile_id: None }),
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
        local_machine_scope: Some(WorkspaceLocalMachineScope::Workspace),
        output_history: None,
    };

    match target {
        None => {}
        Some(SessionTarget::Local(local)) => {
            let shell = local.program.to_str().map(str::to_owned);
            let args = local
                .args
                .iter()
                .map(|argument| argument.to_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>();
            let cwd = local
                .working_directory
                .as_ref()
                .map(|path| path.to_str().map(str::to_owned));
            let env = local
                .environment
                .iter()
                .map(|(key, value)| Some((key.to_str()?.to_owned(), value.to_str()?.to_owned())))
                .collect::<Option<std::collections::BTreeMap<_, _>>>();
            transient = shell.is_none()
                || args.is_none()
                || cwd.as_ref().is_some_and(Option::is_none)
                || env.is_none();
            pane.shell = shell;
            pane.args = args;
            pane.cwd = cwd.flatten();
            pane.env = env;
        }
        Some(SessionTarget::Ssh(ssh)) => {
            pane.machine_id = ssh.host_id.as_str().to_owned();
            pane.mode = WorkspacePaneMode::Ssh;
            pane.target = Some(WorkspaceTargetRef::Ssh {
                host_id: ssh.host_id.clone(),
            });
            pane.remote_host_id = Some(ssh.host_id.clone());
            let cwd = ssh
                .working_directory
                .as_ref()
                .map(|path| path.to_str().map(str::to_owned));
            pane.cwd = cwd.clone().flatten();
            transient = cwd.as_ref().is_some_and(Option::is_none);
            pane.remote_command = match ssh.command.as_ref() {
                None => None,
                Some(kerminal_domain::sessions::SshInitialCommand::Shell(command)) => {
                    Some(command.clone())
                }
                Some(kerminal_domain::sessions::SshInitialCommand::Process { .. }) => {
                    transient = true;
                    None
                }
            };
        }
        Some(SessionTarget::Telnet(_)) if let Some(host_id) = host_id => {
            pane.mode = WorkspacePaneMode::Telnet;
            pane.machine_id = host_id.as_str().to_owned();
            pane.remote_host_id = Some(host_id.clone());
            pane.target = Some(WorkspaceTargetRef::Telnet {
                host_id: host_id.clone(),
            });
        }
        Some(SessionTarget::Telnet(_)) => {
            pane.mode = WorkspacePaneMode::Telnet;
            pane.target = None;
            transient = true;
        }
        Some(SessionTarget::Serial(_)) if let Some(host_id) = host_id => {
            pane.mode = WorkspacePaneMode::Serial;
            pane.machine_id = host_id.as_str().to_owned();
            pane.remote_host_id = Some(host_id.clone());
            pane.target = Some(WorkspaceTargetRef::Serial {
                host_id: host_id.clone(),
            });
        }
        Some(SessionTarget::Serial(_)) => {
            pane.mode = WorkspacePaneMode::Serial;
            pane.target = None;
            transient = true;
        }
        Some(SessionTarget::Container(container)) => {
            pane.mode = WorkspacePaneMode::Container;
            pane.container_id = Some(container.container_id.clone());
            pane.remote_host_id = container.host_id.clone();
            pane.machine_id = container.host_id.as_ref().map_or_else(
                || "machine-local-container".to_owned(),
                |host| host.as_str().to_owned(),
            );
            pane.target =
                container
                    .host_id
                    .as_ref()
                    .map(|host_id| WorkspaceTargetRef::DockerContainer {
                        host_id: host_id.clone(),
                        container_id: container.container_id.clone(),
                        runtime: match container.runtime {
                            kerminal_domain::files::ContainerRuntime::Docker => {
                                WorkspaceContainerRuntime::Docker
                            }
                            kerminal_domain::files::ContainerRuntime::Podman => {
                                WorkspaceContainerRuntime::Podman
                            }
                        },
                        container_name: None,
                        user: None,
                        workdir: None,
                    });
            // ContainerSessionTarget.command 是一次性执行意图，恢复时重放会重复产生副作用。
            transient = true;
        }
    }

    (pane, transient)
}

pub(super) enum SessionCommand {
    Input {
        session_id: SessionId,
        event: TerminalInputEvent,
    },
    UiInput(Box<session_queue::UiInputWork>),
    Scroll {
        binding: UiSessionBinding,
        lines: i32,
    },
    ScrollTo {
        binding: UiSessionBinding,
        offset: usize,
    },
    SelectionScroll {
        binding: UiSessionBinding,
        offset: usize,
        gesture_id: u64,
        request_id: u64,
    },
    Resize {
        session_id: SessionId,
        size: TerminalSize,
    },
}

/// 输入 Entity 和订阅与一份完整 owner/generation 绑定，防止迟到的 IME 结果改写新 session。
pub(super) struct PaneInputRegistration {
    pub(super) binding: UiSessionBinding,
    pub(super) entity: Entity<PaneTerminalInputHandler>,
    pub(super) _subscription: gpui_kit::Subscription,
    pub(super) _viewport_subscription: gpui_kit::Subscription,
    pub(super) _focus_out_subscription: gpui_kit::Subscription,
    pub(super) _focus_in_subscription: gpui_kit::Subscription,
    pub(super) _observer_subscription: gpui_kit::Subscription,
}

/// 只在同一 pane 仍活动且原焦点未被用户改变时恢复异步安装的终端焦点。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingPaneFocusIntent {
    pub(super) generation: u64,
    pub(super) tab_id: TabId,
    pub(super) pane_id: PaneId,
    pub(super) session_id: Option<SessionId>,
    pub(super) restore_generation: Option<u64>,
    pub(super) expected_focus: Option<FocusHandle>,
}

/// 建议状态只缓存服务返回的可信上下文和其完整 binding，不复制终端输入正文。
pub(super) struct CachedTerminalCommandContext {
    pub(super) binding: UiSessionBinding,
    pub(super) context: TerminalCommandContext,
}

/// Agent 的候选目标只是活动工作区的提示快照；切换 Tab 不会改变已绑定 Agent。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CachedAgentTargetCandidate(
    pub(super) Option<crate::features::agents::AgentTargetCandidate>,
);

/// 终端目标由显式连接意图或 Profile 用例解析，不在视图回调中读取配置文件。
pub(super) enum TerminalTargetRequest {
    ProfileDefaultLocal,
    ProfileLocal {
        profile_id: String,
    },
    /// 复制已运行的本地终端时保留实际 shell、参数和环境，不重新猜默认 profile。
    DirectLocal {
        target: kerminal_domain::sessions::LocalSessionTarget,
    },
    ExplicitHost {
        host_id: HostId,
        target: SessionTarget,
    },
    /// 指纹确认续接保留临时目标 lease，避免重试时凭地址重建连接。
    RetryHost {
        host_id: HostId,
        target: SessionTarget,
        lease: Option<kerminal_application::platform::external_launch::ExternalTargetLease>,
    },
}

/// 初始标签只投影已加载的本地主机或默认模板名称；复制本地会话仍只呈现名称，不从终端内容推断目标。
///
/// @author kongweiguang
pub(super) fn terminal_tab_title(
    target_request: &TerminalTargetRequest,
    cached_host_display_name: Option<SharedString>,
) -> SharedString {
    let cached_host_display_name = cached_host_display_name.filter(|name| !name.trim().is_empty());
    match target_request {
        TerminalTargetRequest::ProfileLocal { .. }
        | TerminalTargetRequest::ProfileDefaultLocal
        | TerminalTargetRequest::DirectLocal { .. } => cached_host_display_name
            .unwrap_or_else(|| crate::locale::text("本地终端", "Local terminal")),
        TerminalTargetRequest::ExplicitHost { target, .. }
        | TerminalTargetRequest::RetryHost { target, .. } => match target {
            SessionTarget::Local(_) => crate::locale::text("本地终端", "Local terminal"),
            SessionTarget::Ssh(_) => cached_host_display_name
                .unwrap_or_else(|| crate::locale::text("SSH 终端", "SSH terminal")),
            SessionTarget::Container(_) => cached_host_display_name
                .unwrap_or_else(|| crate::locale::text("容器终端", "Container terminal")),
            SessionTarget::Telnet(_) => crate::locale::text("Telnet 终端", "Telnet terminal"),
            SessionTarget::Serial(_) => crate::locale::text("串口终端", "Serial terminal"),
        },
    }
}

/// 仅把当前协议对应的本地化占位名视为自动标题，避免覆盖用户自定义 pane 名。
///
/// @author kongweiguang
pub(super) fn is_generated_terminal_pane_title(
    title: &str,
    target: Option<&SessionTarget>,
) -> bool {
    match target {
        Some(SessionTarget::Local(_)) | None => {
            matches!(title, "Terminal" | "本地终端" | "Local terminal")
        }
        Some(SessionTarget::Ssh(_)) => {
            matches!(title, "Terminal" | "SSH 终端" | "SSH terminal")
        }
        Some(SessionTarget::Telnet(_)) => {
            matches!(title, "Terminal" | "Telnet 终端" | "Telnet terminal")
        }
        Some(SessionTarget::Serial(_)) => {
            matches!(title, "Terminal" | "串口终端" | "Serial terminal")
        }
        Some(SessionTarget::Container(_)) => {
            matches!(title, "Terminal" | "容器终端" | "Container terminal")
        }
    }
}

/// 三类运维/恢复终端都复用同一 UI owner 和生命周期安装流程，避免伪装成普通 SSH。
pub(super) enum WorkspaceTerminalOpenKind {
    Direct(SessionTarget),
    ContainerExec {
        target: ContainerTarget,
        command: Vec<String>,
    },
    ContainerLogs {
        target: ContainerTarget,
    },
    TmuxAttach {
        target: TmuxTarget,
        session_id: String,
    },
}
