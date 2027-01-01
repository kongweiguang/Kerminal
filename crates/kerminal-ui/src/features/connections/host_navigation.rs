//! 左侧主机树；只发出带稳定 HostId 的意图，具体协议与连接流程留给完整连接面板。
//!
//! @author kongweiguang

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gpui_kit::{
    AppContext as _, Bounds, ClickEvent, Context, Entity, EventEmitter, Focusable as _,
    IntoElement, KeyDownEvent, MouseButton, MouseUpEvent, Pixels, Point, Render, ScrollHandle,
    StatefulInteractiveElement, Subscription, Task, Window,
    base::TestSupportExt as _,
    component::{
        Disableable, FocusableExt as _, Icon, IconName, Sizable as _,
        button::{Button, ButtonCustomVariant, ButtonVariants as _},
        input::{Input, InputEvent, InputState},
        menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
        spinner::Spinner,
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::{
    ApplicationTaskExecutor, ConfigurationChangeService,
    configuration_changes::ConfigurationChangeMessage,
    connections::{
        host_types::PluginHost,
        management::{
            HostGroup, HostGroupDraft, HostManagementService, ManagedHost, RdpClientMode,
        },
    },
    platform::window_state::HostNavigationWindowState,
    preferences::{InterfaceDensity, ProfileService, VersionedProfile},
    workspace::{WorkspacePinnedContainer, WorkspaceTargetRef},
};
use kerminal_domain::{
    connections::RemoteProtocol,
    identity::HostId,
    preferences::{ConfigRevision, ConfigurationMode, ConfigurationRecoveryState},
};
use tokio_util::sync::CancellationToken;

use crate::features::workspace_controller::WorkspaceSplitTargetOption;
use crate::theme::{ThemeTokens, UiMetrics};

use super::host_icons::{
    HostIconKind, host_icon, local_host_icon_name, plugin_host_icon_name, remote_protocol_icon_name,
};

const DUPLICATE_OPEN_GUARD: Duration = Duration::from_millis(650);

/// 导航保留双行主机的专用几何；输入控件与全局密度共用尺度。
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq)]
struct HostNavigationLayoutMetrics {
    control_height: f32,
    action_width: f32,
    header_gap: f32,
    header_padding_x: f32,
    header_padding_y: f32,
    row_height: f32,
    group_header_height: f32,
    tree_gap: f32,
    section_gap: f32,
    list_padding_x: f32,
    list_padding_bottom: f32,
    row_padding_x: f32,
    row_gap: f32,
    icon_size: f32,
    /// 分组内行的左缩进，使成员相对根层未分组行形成一级层次；与文件树每层 14px 的约定一致。
    child_indent: f32,
}

/// 图标按钮使用独立宽度；所有侧栏几何随窗口 rem 缩放，避免放大字体后裁剪主机行。
/// 控件高度来自共享指标，主机双行与分组间距保留导航自身的密度节奏。
/// @author kongweiguang
fn host_navigation_layout_metrics(
    density: InterfaceDensity,
    rem_size: Pixels,
) -> HostNavigationLayoutMetrics {
    let mut metrics = match density {
        InterfaceDensity::Compact => HostNavigationLayoutMetrics {
            control_height: 28.,
            action_width: 24.,
            header_gap: 6.,
            header_padding_x: 10.,
            header_padding_y: 10.,
            row_height: 40.,
            group_header_height: 32.,
            tree_gap: 7.,
            section_gap: 4.,
            list_padding_x: 10.,
            list_padding_bottom: 10.,
            row_padding_x: 9.,
            row_gap: 8.,
            icon_size: 28.,
            child_indent: 14.,
        },
        InterfaceDensity::Comfortable => HostNavigationLayoutMetrics {
            control_height: 32.,
            action_width: 26.,
            header_gap: 8.,
            header_padding_x: 12.,
            header_padding_y: 14.,
            row_height: 48.,
            group_header_height: 32.,
            tree_gap: 10.,
            section_gap: 4.,
            list_padding_x: 12.,
            list_padding_bottom: 12.,
            row_padding_x: 10.,
            row_gap: 10.,
            icon_size: 30.,
            child_indent: 14.,
        },
        InterfaceDensity::Spacious => HostNavigationLayoutMetrics {
            control_height: 36.,
            action_width: 28.,
            header_gap: 8.,
            header_padding_x: 14.,
            header_padding_y: 16.,
            row_height: 54.,
            group_header_height: 32.,
            tree_gap: 12.,
            section_gap: 4.,
            list_padding_x: 14.,
            list_padding_bottom: 14.,
            row_padding_x: 12.,
            row_gap: 12.,
            icon_size: 32.,
            child_indent: 14.,
        },
    };
    let scale = rem_size.as_f32() / 16.;
    metrics.control_height = UiMetrics::resolve(density, rem_size)
        .control_height
        .as_f32();
    metrics.action_width *= scale;
    metrics.header_gap *= scale;
    metrics.header_padding_x *= scale;
    metrics.header_padding_y *= scale;
    metrics.row_height *= scale;
    metrics.group_header_height *= scale;
    metrics.tree_gap *= scale;
    metrics.section_gap *= scale;
    metrics.list_padding_x *= scale;
    metrics.list_padding_bottom *= scale;
    metrics.row_padding_x *= scale;
    metrics.row_gap *= scale;
    metrics.icon_size *= scale;
    metrics.child_indent *= scale;
    metrics
}

/// 左侧导航表达主机目录、主机选择、连接与 SFTP 意图；协议动作仍由 Root 交给现有面板。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HostNavigationEvent {
    PluginHostSelected {
        host_id: HostId,
    },
    PluginHostOpenRequested {
        host_id: HostId,
    },
    PluginHostEditRequested {
        host_id: HostId,
    },
    CreateLocalProfileRequested {
        group_id: Option<String>,
    },
    LocalProfileSelected {
        profile_id: String,
    },
    LocalProfileConnectRequested {
        profile_id: String,
    },
    EditLocalProfileRequested {
        profile_id: String,
    },
    CopyLocalProfileRequested {
        profile_id: String,
    },
    DeleteLocalProfileRequested {
        profile_id: String,
    },
    HostSelected {
        host_id: HostId,
    },
    EditHostRequested {
        host_id: HostId,
    },
    CopyHostRequested {
        host_id: HostId,
    },
    CopyHostAsSshRequested {
        host_id: HostId,
    },
    DeleteHostRequested {
        host_id: HostId,
    },
    ConnectRequested {
        host_id: HostId,
    },
    /// 一次性覆盖客户端类型，不修改主机保存的默认模式。
    RdpClientOverrideRequested {
        host_id: HostId,
        mode: RdpClientMode,
    },
    OpenSftpRequested {
        host_id: HostId,
    },
    CreateSftpTransferTabRequested {
        host_id: HostId,
    },
    PinnedContainerSelected {
        stable_id: String,
    },
    PinnedContainerOpenRequested {
        stable_id: String,
    },
    PinnedContainerRemoveRequested {
        stable_id: String,
    },
    PinnedContainerDetailsRequested {
        stable_id: String,
    },
    PinnedContainerFilesRequested {
        stable_id: String,
    },
    OpenSftpWorkbenchRequested,
    /// 新建连接事件。`group_explicit` 区分背景入口与命中具体行的入口：
    /// 背景入口沿用表单上次显式选择的分组，具体行/分组入口必须使用点击到的分组（可为未分组）。
    CreateHostRequested {
        group_id: Option<String>,
        group_explicit: bool,
    },
    CreateGroupRequested,
    RenameGroupRequested {
        group_id: String,
    },
    DeleteGroupRequested {
        group_id: String,
    },
    /// 请求打开 SSH Config 导入弹框；由 Root 统一执行模态门禁与紧凑抽屉收口。
    ImportSshConfigRequested,
}

/// 保存确认后切换两个互斥的左栏选择身份，避免远端 Host 与本地 Profile 同时高亮。
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
enum SavedNavigationTarget {
    Host(HostId),
    LocalProfile(String),
}

/// 将保存目标写入导航选择状态；只由明确保存/采用回执调用，列表刷新不会推断选择。
/// @author kongweiguang
fn apply_saved_navigation_target(
    selected_host: &mut Option<HostId>,
    selected_profile: &mut Option<String>,
    target: SavedNavigationTarget,
) {
    match target {
        SavedNavigationTarget::Host(host_id) => {
            *selected_host = Some(host_id);
            *selected_profile = None;
        }
        SavedNavigationTarget::LocalProfile(profile_id) => {
            *selected_host = None;
            *selected_profile = Some(profile_id);
        }
    }
}

/// 主机行只展示由工作区运行态推导出的会话阶段；未出现的主机表示没有可见会话。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostSessionStatus {
    Opening,
    Ready,
    Failed,
}

/// Root 依据实际 pane/session 阶段生成的单主机状态投影，不代表网络可达性。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostSessionProjection {
    pub host_id: HostId,
    pub status: HostSessionStatus,
}

#[derive(Clone, Copy)]
enum HostAction {
    Edit,
    Copy,
    CopyAsSsh,
    Delete,
}

/// 主机右键菜单根据当前 SFTP 能力裁剪动作；SFTP-only 无能力时不暴露不可执行的主动作。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct HostContextMenuActions {
    show_primary: bool,
    show_open_files: bool,
    show_transfer_tab: bool,
}

#[derive(Clone, Copy)]
enum LocalProfileAction {
    Edit,
    Copy,
    Delete,
}

#[derive(Clone, Copy)]
enum GroupAction {
    CreateHost,
    Rename,
    Delete,
}

/// 主机拖动绑定导航实体和开始时的 revision，拒绝其它窗口、文件或过期目录载荷。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
struct HostNavigationDrag {
    source_navigation: gpui_kit::EntityId,
    host_id: HostId,
    revision: ConfigRevision,
}

/// 移动菜单与拖动共享同一只读投影，避免每帧复制完整主机配置或读取本地环境。
///
/// @author kongweiguang
#[derive(Clone, Copy)]
struct HostMoveSnapshot<'a> {
    group_id: Option<&'a str>,
    revision: &'a ConfigRevision,
    local: bool,
}

/// 同时只允许一次移动，直到对应目录读取成功；写入回执本身不等于读回完成。
///
/// @author kongweiguang
struct PendingHostMove {
    host_id: HostId,
    destination: Option<String>,
    destination_name: String,
    phase: HostMovePhase,
}

/// 保存与读回显式分阶段，旧读取和失败读取不能解除提交门禁。
///
/// @author kongweiguang
enum HostMovePhase {
    Saving,
    AwaitingReadback(kerminal_application::AppResult<()>),
}

/// 轻量导航只持有目录快照和筛选状态，不读取文件、不访问网络，也不保存连接秘密。
pub struct HostNavigation {
    hosts: HostManagementService,
    profiles: Option<ProfileService>,
    executor: ApplicationTaskExecutor,
    recovery: ConfigurationRecoveryState,
    density: InterfaceDensity,
    search: String,
    search_input: Entity<InputState>,
    _search_subscription: Subscription,
    rows: Vec<ManagedHost>,
    plugin_rows: Vec<PluginHost>,
    /// 为保留现有导航渲染，主机列表使用无环境变量的私有投影；不包含模板。
    profile_rows: Vec<VersionedProfile>,
    default_profile_name: Option<gpui_kit::SharedString>,
    default_profile_task: Option<Task<()>>,
    groups: Vec<HostGroup>,
    group_revision: Option<ConfigRevision>,
    selected_host: Option<HostId>,
    selected_profile: Option<String>,
    pinned_containers: Vec<WorkspacePinnedContainer>,
    selected_machine_id: Option<String>,
    session_projection: HashMap<HostId, HostSessionStatus>,
    collapsed_groups: HashSet<String>,
    search_collapsed_groups: HashSet<String>,
    group_state_initialized: bool,
    restored_navigation_state: Option<HostNavigationWindowState>,
    pending_restored_scroll: Option<i32>,
    reveal_saved_target: bool,
    pending_host_move: Option<PendingHostMove>,
    pending_group_pins: HashSet<String>,
    last_open_request: Option<(HostId, Instant)>,
    feedback: Option<NavigationFeedback>,
    loading: bool,
    status: Option<String>,
    status_dismissed: bool,
    reload_pending: bool,
    catalog_generation: u64,
    configuration_changes: Option<ConfigurationChangeService>,
    configuration_watch_cancellation: CancellationToken,
    configuration_watch_started: bool,
    host_tree_scroll_handle: ScrollHandle,
    search_tree_scroll_handle: ScrollHandle,
    active_host_drag: Option<HostNavigationDrag>,
    host_drag_task: Option<Task<()>>,
    host_drag_generation: u64,
    window_handle: gpui_kit::AnyWindowHandle,
}

/// 只呈现最近一次分组移动回执，避免把普通连接列表替换成错误页。
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
struct NavigationFeedback {
    message: String,
    is_error: bool,
}

impl EventEmitter<HostNavigationEvent> for HostNavigation {}

impl HostNavigation {
    /// 首轮读取前装配模板用例，避免先加载主机再为默认终端名称排队重读整个目录。
    /// @author kongweiguang
    pub fn new(
        hosts: HostManagementService,
        profiles: Option<ProfileService>,
        executor: ApplicationTaskExecutor,
        recovery: ConfigurationRecoveryState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        super::ssh_config_import_dialog::register_navigation(window, cx);
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text("搜索", "Search"))
        });
        let search_subscription = cx.subscribe(&search_input, |navigation, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                let search = input.read(cx).value().to_string();
                if navigation.search != search {
                    navigation.search_collapsed_groups.clear();
                }
                if navigation.search.trim().is_empty() != search.trim().is_empty() {
                    navigation
                        .search_tree_scroll_handle
                        .set_offset(Point::default());
                }
                navigation.search = search;
                cx.notify();
            }
        });
        let mut navigation = Self {
            hosts,
            profiles,
            executor,
            recovery,
            density: InterfaceDensity::Compact,
            search: String::new(),
            search_input,
            _search_subscription: search_subscription,
            rows: Vec::new(),
            plugin_rows: Vec::new(),
            profile_rows: Vec::new(),
            default_profile_name: None,
            default_profile_task: None,
            groups: Vec::new(),
            group_revision: None,
            selected_host: None,
            selected_profile: None,
            pinned_containers: Vec::new(),
            selected_machine_id: None,
            session_projection: HashMap::new(),
            collapsed_groups: HashSet::new(),
            search_collapsed_groups: HashSet::new(),
            group_state_initialized: false,
            restored_navigation_state: None,
            pending_restored_scroll: None,
            reveal_saved_target: false,
            pending_host_move: None,
            pending_group_pins: HashSet::new(),
            last_open_request: None,
            feedback: None,
            loading: false,
            status: None,
            status_dismissed: false,
            reload_pending: false,
            catalog_generation: 0,
            configuration_changes: None,
            configuration_watch_cancellation: CancellationToken::new(),
            configuration_watch_started: false,
            host_tree_scroll_handle: ScrollHandle::new(),
            search_tree_scroll_handle: ScrollHandle::new(),
            active_host_drag: None,
            host_drag_task: None,
            host_drag_generation: 0,
            window_handle: window.window_handle(),
        };
        navigation.reload(cx);
        let this = cx.entity().downgrade();
        cx.defer(move |app| {
            let _ = this.update(app, |navigation, cx| {
                navigation.start_configuration_watch(cx);
            });
        });
        navigation
    }

    /// 更新左栏搜索框缓存文案，同时保留原实体、搜索值和当前焦点。
    /// @author kongweiguang
    pub fn refresh_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_input.update(cx, |input, cx| {
            input.set_placeholder(crate::locale::text("搜索", "Search"), window, cx);
        });
        cx.notify();
    }

    /// Root 在设置快照变更后同步密度；叶子自行完成布局换算，避免把持久化值复制到主题全局。
    /// @author kongweiguang
    pub fn set_interface_density(&mut self, density: InterfaceDensity, cx: &mut Context<Self>) {
        if self.density == density {
            return;
        }
        self.density = density;
        cx.notify();
    }

    /// 注入 composition root 创建的共享配置 watcher，避免轻量导航另建文件监听服务。
    pub fn with_configuration_changes(mut self, service: ConfigurationChangeService) -> Self {
        self.configuration_changes = Some(service);
        self
    }

    /// 首次绘制时开始订阅；导航销毁时使用自身 token 停止等待而不影响其他面板。
    fn start_configuration_watch(&mut self, cx: &mut Context<Self>) {
        if self.configuration_watch_started {
            return;
        }
        let Some(service) = self.configuration_changes.clone() else {
            return;
        };
        self.configuration_watch_started = true;
        let mut subscription = service.subscribe();
        let cancellation = self.configuration_watch_cancellation.child_token();
        cx.spawn(async move |this, cx| {
            loop {
                match subscription.recv(cancellation.clone()).await {
                    ConfigurationChangeMessage::Changed(event) => {
                        let hosts_changed = event.full_rescan_required
                            || event
                                .relative_paths
                                .iter()
                                .any(|path| is_navigation_configuration_path(path));
                        let _ = this.update(cx, |navigation, cx| {
                            navigation.recovery = event.recovery_state;
                            if hosts_changed {
                                navigation.reload(cx);
                            } else {
                                cx.notify();
                            }
                        });
                    }
                    ConfigurationChangeMessage::RescanRequired => {
                        let recovery = service.recovery_state();
                        let _ = this.update(cx, |navigation, cx| {
                            navigation.recovery = recovery;
                            navigation.reload(cx);
                        });
                    }
                    ConfigurationChangeMessage::Cancelled | ConfigurationChangeMessage::Closed => {
                        break;
                    }
                }
            }
        })
        .detach();
    }

    /// 先按稳定 HostId 查远端，再查同 ID 的本地主机；只借用分组和 revision。
    ///
    /// @author kongweiguang
    fn host_move_snapshot(&self, host_id: &HostId) -> Option<HostMoveSnapshot<'_>> {
        if let Some(host) = self.rows.iter().find(|host| &host.id == host_id) {
            return Some(HostMoveSnapshot {
                group_id: host.group_id.as_deref(),
                revision: &host.revision,
                local: false,
            });
        }
        if let Some(host) = self.plugin_rows.iter().find(|host| &host.id == host_id) {
            return Some(HostMoveSnapshot {
                group_id: host.group_id.as_deref(),
                revision: &host.revision,
                local: false,
            });
        }
        self.profile_rows
            .iter()
            .find(|row| row.profile.id == host_id.as_str())
            .map(|row| HostMoveSnapshot {
                group_id: row.profile.sidebar_group_id.as_deref(),
                revision: &row.revision,
                local: true,
            })
    }

    /// 从一次目录读取生成各类主机条目，再与分组一起更新，避免重复扫描或显示不完整的树。
    /// @author kongweiguang
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            self.reload_pending = true;
            return;
        }
        self.loading = true;
        self.default_profile_task = None;
        self.default_profile_name = None;
        self.status_dismissed = false;
        let generation = self.catalog_generation;
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move {
                    let catalog = hosts.list_catalog().await?;
                    let groups = hosts.load_groups().await?;
                    Ok((catalog, groups))
                })
                .await;
            cx.update(|app| {
                let _ =
                    this.update(app, |navigation, cx| {
                        navigation.loading = false;
                        if generation != navigation.catalog_generation {
                            navigation.reload_pending = true;
                        } else {
                            match result {
                                Ok((catalog, groups)) => {
                                    navigation.rows = catalog.hosts.to_vec();
                                    navigation.plugin_rows = catalog.plugin_hosts.to_vec();
                                    navigation.reconcile_groups(groups.groups, cx);
                                    navigation.group_revision = groups.revision;
                                    navigation.status = None;
                                    navigation.profile_rows = catalog
                                        .local_hosts
                                        .iter()
                                        .cloned()
                                        .map(|host| {
                                            super::local_hosts::local_host_projection(
                                                host,
                                                Default::default(),
                                            )
                                        })
                                        .collect();
                                    navigation.reveal_saved_group();
                                    if navigation.selected_host.as_ref().is_some_and(|selected| {
                                        !navigation.rows.iter().any(|host| &host.id == selected)
                                            && !navigation
                                                .plugin_rows
                                                .iter()
                                                .any(|host| &host.id == selected)
                                    }) {
                                        navigation.selected_host = None;
                                    }
                                    if navigation.selected_profile.as_ref().is_some_and(
                                        |selected| {
                                            !navigation
                                                .profile_rows
                                                .iter()
                                                .any(|row| &row.profile.id == selected)
                                        },
                                    ) {
                                        navigation.selected_profile = None;
                                    }
                                    navigation.finish_host_move_readback();
                                    if !navigation.reload_pending {
                                        navigation.load_default_profile_name(cx);
                                    }
                                }
                                Err(error) => navigation.status = Some(load_error_message(&error)),
                            }
                        }
                        cx.notify();
                        if navigation.reload_pending {
                            navigation.reload_pending = false;
                            navigation.reload(cx);
                        }
                    });
            });
        })
        .detach();
        cx.notify();
    }

    /// 主机树先发布；默认模板只用于新标签标题，失败时使用通用标题并保留诊断。
    /// 新一轮刷新取消旧标题任务，关闭侧栏实体时也不会保留该任务。
    /// @author kongweiguang
    fn load_default_profile_name(&mut self, cx: &mut Context<Self>) {
        let Some(profiles) = self.profiles.clone() else {
            return;
        };
        let executor = self.executor.clone();
        self.default_profile_task = Some(cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move { profiles.list_profiles().await })
                .await;
            match result {
                Ok(profiles) => {
                    let _ = this.update(cx, |navigation, cx| {
                        navigation.default_profile_name = unique_default_profile_name(&profiles);
                        cx.notify();
                    });
                }
                Err(error) => {
                    tracing::warn!(code = ?error.public_code(), "默认终端模板名称读取失败")
                }
            }
        }));
    }

    /// 仅当前代次完整读取成功后结算移动；未知写入按实际位置反馈，不能伪装成普通成功。
    ///
    /// @author kongweiguang
    fn finish_host_move_readback(&mut self) {
        let Some(pending) = self.pending_host_move.take() else {
            return;
        };
        let HostMovePhase::AwaitingReadback(save_result) = pending.phase else {
            self.pending_host_move = Some(pending);
            return;
        };
        let at_destination = self
            .host_move_snapshot(&pending.host_id)
            .is_some_and(|snapshot| snapshot.group_id == pending.destination.as_deref());
        let confirmed = save_result.is_ok();
        let message = match save_result {
            Ok(()) if at_destination => crate::locale::text(
                format!("主机已移至「{}」。", pending.destination_name),
                format!("Host moved to ‘{}’.", pending.destination_name),
            )
            .to_string(),
            Ok(()) => crate::locale::text(
                "主机在移动后已变化，请核对当前位置。",
                "The host changed after the move. Check its current location.",
            )
            .to_string(),
            Err(error)
                if error.public_code() == kerminal_application::PublicErrorCode::OutcomeUnknown
                    && at_destination =>
            {
                self.feedback = Some(NavigationFeedback {
                    message: crate::locale::text(
                        format!("当前位置已核对：{}", pending.destination_name),
                        format!("Current location verified: {}", pending.destination_name),
                    )
                    .to_string(),
                    is_error: false,
                });
                return;
            }
            Err(error) => {
                self.feedback = Some(NavigationFeedback {
                    message: error.public_message().to_owned(),
                    is_error: true,
                });
                return;
            }
        };
        let is_error = !confirmed || !at_destination;
        self.feedback = Some(NavigationFeedback { message, is_error });
    }

    /// 只从当前已加载的主机投影返回显示名；缺失时返回 None，避免把内部 HostId 当标题。
    pub fn display_name_for(&self, host_id: &HostId) -> Option<gpui_kit::SharedString> {
        self.rows
            .iter()
            .find(|host| &host.id == host_id)
            .map(|host| host.name.clone().into())
    }

    /// 向 Root 打开入口提供当前插件主机快照，使启用判定复用注入后的同一服务映射。
    ///
    /// 不直接暴露整张表，避免打开路径自行缓存或改写配置；缺失表示目录尚未包含该身份。
    ///
    /// @author kongweiguang
    pub(crate) fn plugin_host_snapshot(&self, host_id: &HostId) -> Option<PluginHost> {
        self.plugin_rows
            .iter()
            .find(|host| &host.id == host_id)
            .cloned()
    }

    /// 向 Root 的 SFTP 打开/传输入口提供当前远程主机快照，用来判断 SSH 端点是否还依赖
    /// SSH 单元；只读投影避免事件处理复制整张目录，缺失表示该身份尚未进入当前快照。
    ///
    /// @author kongweiguang
    pub(crate) fn host_snapshot(&self, host_id: &HostId) -> Option<ManagedHost> {
        self.rows.iter().find(|host| &host.id == host_id).cloned()
    }

    /// 复制当前已加载主机的稳定 ID→显示名投影，供 Operations 标题与多主机转发行使用。
    ///
    /// @author kongweiguang
    pub fn display_names(&self) -> HashMap<HostId, gpui_kit::SharedString> {
        self.rows
            .iter()
            .map(|host| (host.id.clone(), host.name.clone().into()))
            .collect()
    }

    /// 端点副标题只来自已加载主机配置，不把凭据或当前左栏选择带入工具的目标解析。
    /// @author kongweiguang
    pub(crate) fn endpoint_subtitles(&self) -> HashMap<HostId, gpui_kit::SharedString> {
        self.rows
            .iter()
            .map(|host| {
                let protocol = host_protocol_label(host.protocol);
                (
                    host.id.clone(),
                    format!("{} · {protocol}", host_endpoint_label(host)).into(),
                )
            })
            .collect()
    }

    /// 仅从已加载的 Profile 投影取可读标题，缺失项由恢复用例显式报错。
    /// @author kongweiguang
    pub fn display_profile_name_for(&self, profile_id: &str) -> Option<gpui_kit::SharedString> {
        self.profile_rows
            .iter()
            .find(|row| row.profile.id == profile_id)
            .map(|row| row.profile.name.clone().into())
    }

    /// 只使用稳定目录快照中的唯一默认 Profile；刷新期间不把可能过期的标题用于新标签。
    ///
    /// @author kongweiguang
    pub fn display_default_profile_name(&self) -> Option<gpui_kit::SharedString> {
        if self.loading {
            return None;
        }
        self.default_profile_name.clone()
    }

    /// 分屏选择器复用导航的过滤规则，但只投影终端目标 ID、名称和端点摘要，避免复制完整连接配置。
    ///
    /// @author kongweiguang
    pub(crate) fn split_target_options(&self, query: &str) -> Vec<WorkspaceSplitTargetOption> {
        let mut options = split_target_hosts(&self.rows, &self.groups, query)
            .into_iter()
            .filter_map(|host| {
                // 禁用协议仍保留在主机树中供查看和编辑，但不能成为新标签或分屏目标。
                if !self.hosts.protocol_enabled(host.protocol) {
                    return None;
                }
                let (target, protocol_label) = match host.protocol {
                    RemoteProtocol::Ssh => (
                        WorkspaceTargetRef::Ssh {
                            host_id: host.id.clone(),
                        },
                        "SSH",
                    ),
                    RemoteProtocol::Telnet => (
                        WorkspaceTargetRef::Telnet {
                            host_id: host.id.clone(),
                        },
                        "Telnet",
                    ),
                    RemoteProtocol::Serial => (
                        WorkspaceTargetRef::Serial {
                            host_id: host.id.clone(),
                        },
                        "Serial",
                    ),
                    RemoteProtocol::Sftp | RemoteProtocol::Rdp => return None,
                };
                Some(WorkspaceSplitTargetOption {
                    target,
                    title: host.name,
                    detail: Some(format!(
                        "{protocol_label} · {}@{}:{}",
                        host.endpoint.username, host.endpoint.host, host.endpoint.port
                    )),
                    group_id: host.group_id,
                })
            })
            .collect::<Vec<_>>();
        options.extend(
            filtered_profiles(&self.profile_rows, &self.groups, query)
                .into_iter()
                .map(|row| WorkspaceSplitTargetOption {
                    target: WorkspaceTargetRef::Local {
                        profile_id: Some(row.profile.id.clone()),
                    },
                    title: row.profile.name,
                    detail: Some(row.profile.shell),
                    group_id: row.profile.sidebar_group_id,
                }),
        );
        options
    }

    /// 复用主机导航当前分组快照，使同一个 selector 能按已存在分组呈现目标。
    ///
    /// @author kongweiguang
    pub(crate) fn split_target_groups(&self) -> Vec<HostGroup> {
        self.groups.clone()
    }

    /// 选择器区分目录加载中的空状态与确实没有可用终端目标。
    ///
    /// @author kongweiguang
    pub(crate) fn split_target_loading(&self) -> bool {
        self.loading
    }

    /// 失败状态只传递公开文案；候选选择不会自行重新连接或回退到其它目标。
    ///
    /// @author kongweiguang
    pub(crate) fn split_target_status(&self) -> Option<String> {
        self.status.clone()
    }

    /// 把稳定本地主机 ID 交给 Root 的工作区恢复路径，不在导航中复制启动参数。
    /// @author kongweiguang
    /// 复核当前本地主机快照后逐次发出打开意图，允许同一 Profile 创建多个独立标签。
    /// @author kongweiguang
    fn request_local_profile(&mut self, profile_id: String, cx: &mut Context<Self>) {
        if !self
            .profile_rows
            .iter()
            .any(|row| row.profile.id == profile_id)
        {
            self.status = Some(
                crate::locale::text(
                    "本地主机已不存在，请刷新列表。",
                    "This local host no longer exists. Refresh the list.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        cx.emit(HostNavigationEvent::LocalProfileConnectRequested { profile_id });
    }

    /// 本地主机单击只改变导航焦点；Root 清除旧远程运维目标，双击才创建会话。
    /// @author kongweiguang
    fn select_local_profile(&mut self, profile_id: String, cx: &mut Context<Self>) {
        if !self
            .profile_rows
            .iter()
            .any(|row| row.profile.id == profile_id)
        {
            return;
        }
        self.selected_profile = Some(profile_id.clone());
        self.selected_host = None;
        self.feedback = None;
        cx.emit(HostNavigationEvent::LocalProfileSelected { profile_id });
        cx.notify();
    }

    /// 单击容器行只保存稳定选择身份，不切换活动终端或创建会话。
    /// @author kongweiguang
    fn select_pinned_container(&mut self, stable_id: String, cx: &mut Context<Self>) {
        if !self
            .pinned_containers
            .iter()
            .any(|container| container.stable_id() == stable_id)
        {
            return;
        }
        self.selected_machine_id = Some(stable_id.clone());
        self.selected_host = None;
        self.selected_profile = None;
        cx.emit(HostNavigationEvent::PinnedContainerSelected { stable_id });
        cx.notify();
    }

    /// 双击或 Enter 仅对当前 projection 中仍存在的 pin 发出打开请求。
    /// @author kongweiguang
    fn request_open_pinned_container(&mut self, stable_id: String, cx: &mut Context<Self>) {
        if !self
            .pinned_containers
            .iter()
            .any(|container| container.stable_id() == stable_id)
        {
            return;
        }
        self.selected_machine_id = Some(stable_id.clone());
        self.selected_host = None;
        self.selected_profile = None;
        cx.emit(HostNavigationEvent::PinnedContainerOpenRequested { stable_id });
        cx.notify();
    }

    /// 容器详情只接受仍存在的稳定 pin，不能从当前终端或同名容器猜测宿主身份。
    /// @author kongweiguang
    fn request_pinned_container_details(&mut self, stable_id: String, cx: &mut Context<Self>) {
        if self
            .pinned_containers
            .iter()
            .any(|container| container.stable_id() == stable_id)
        {
            cx.emit(HostNavigationEvent::PinnedContainerDetailsRequested { stable_id });
        }
    }

    /// 固定容器文件入口传递稳定 pin，宿主与容器内路径的权限及连接检查留在 Root 文件流程。
    /// @author kongweiguang
    fn request_pinned_container_files(&mut self, stable_id: String, cx: &mut Context<Self>) {
        if self
            .pinned_containers
            .iter()
            .any(|container| container.stable_id() == stable_id)
        {
            cx.emit(HostNavigationEvent::PinnedContainerFilesRequested { stable_id });
        }
    }

    /// 右键菜单只允许移除仍投影的 pin，避免过期菜单删除后续重加的目标。
    /// @author kongweiguang
    fn request_remove_pinned_container(&mut self, stable_id: String, cx: &mut Context<Self>) {
        if self
            .pinned_containers
            .iter()
            .any(|container| container.stable_id() == stable_id)
        {
            cx.emit(HostNavigationEvent::PinnedContainerRemoveRequested { stable_id });
        }
    }

    /// 新建连接携带命中分组；背景入口标记为非显式，由表单沿用上次分组，不提前建立会话。
    /// @author kongweiguang
    fn request_create_host(
        &mut self,
        group_id: Option<String>,
        group_explicit: bool,
        cx: &mut Context<Self>,
    ) {
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "配置只读恢复中，暂不能添加连接。",
                    "Configuration is read-only during recovery; a connection cannot be added.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        if group_id
            .as_ref()
            .is_some_and(|id| !self.groups.iter().any(|group| &group.id == id))
        {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "分组已变化，请刷新后重试。",
                    "The group changed. Refresh and try again.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        cx.emit(HostNavigationEvent::CreateHostRequested {
            group_id,
            group_explicit,
        });
    }

    /// 在指定分组新建本地主机；Root 将其路由到统一连接表单而非偏好页。
    /// @author kongweiguang
    fn request_create_local_profile(&mut self, group_id: Option<String>, cx: &mut Context<Self>) {
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            self.status = Some(
                crate::locale::text(
                    "配置只读恢复中，暂不能新建本地主机。",
                    "Configuration is read-only during recovery; a local host cannot be created.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if group_id
            .as_ref()
            .is_some_and(|id| !self.groups.iter().any(|group| &group.id == id))
        {
            self.status = Some(
                crate::locale::text(
                    "分组已变化，请刷新后重试。",
                    "The group changed. Refresh and try again.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        cx.emit(HostNavigationEvent::CreateLocalProfileRequested { group_id });
    }

    /// 右键菜单项只发送稳定 Profile 身份，不先切换导航焦点，避免操作对象与当前工作区脱节。
    /// Root 仍复用统一本地主机表单与确认/删除事务。
    /// @author kongweiguang
    fn request_local_profile_action(
        &mut self,
        profile_id: String,
        action: LocalProfileAction,
        cx: &mut Context<Self>,
    ) {
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "配置处于只读恢复模式，本地主机仅供查看。",
                    "Local hosts are view-only during configuration recovery.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        if !self
            .profile_rows
            .iter()
            .any(|row| row.profile.id == profile_id)
        {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "本地主机已不存在，请刷新列表后重试。",
                    "This local host no longer exists. Refresh the list and try again.",
                )
                .to_string(),
                is_error: true,
            });
            self.reload(cx);
            cx.notify();
            return;
        }
        cx.emit(local_profile_action_event(profile_id, action));
    }

    /// 使用 Root 从真实工作区 pane 汇总的状态更新行标记；相同快照不触发重绘循环。
    pub fn set_session_projection(
        &mut self,
        projection: Vec<HostSessionProjection>,
        cx: &mut Context<Self>,
    ) {
        let mut next: HashMap<HostId, HostSessionStatus> = HashMap::new();
        for item in projection {
            next.entry(item.host_id)
                .and_modify(|status| *status = merge_session_status(*status, item.status))
                .or_insert(item.status);
        }
        if self.session_projection == next {
            return;
        }
        self.session_projection = next;
        cx.notify();
    }

    /// Root 只投影已验证的 workspace pins 与机器选择；导航视图不另存业务状态。
    /// @author kongweiguang
    pub(crate) fn set_pinned_container_projection(
        &mut self,
        pinned_containers: Vec<WorkspacePinnedContainer>,
        selected_machine_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.pinned_containers == pinned_containers
            && self.selected_machine_id == selected_machine_id
        {
            return;
        }
        self.pinned_containers = pinned_containers;
        self.selected_machine_id = selected_machine_id;
        cx.notify();
    }

    /// 将 pin 操作绑定到仍存在的 SSH 主机，并返回该主机当前所属分组供 Root 持久化。
    /// @author kongweiguang
    pub(crate) fn ssh_host_group_id(&self, host_id: &HostId) -> Option<Option<String>> {
        self.rows
            .iter()
            .find(|host| &host.id == host_id && host.protocol == RemoteProtocol::Ssh)
            .map(|host| host.group_id.clone())
    }

    /// 选择主机时同步本地焦点和运维目标，事件只包含显式主机身份。
    fn select_host(&mut self, host_id: HostId, cx: &mut Context<Self>) {
        self.selected_host = Some(host_id.clone());
        self.selected_profile = None;
        self.feedback = None;
        cx.emit(HostNavigationEvent::HostSelected { host_id });
        cx.notify();
    }

    /// 插件选择单独通知宿主，以便切换目标时清理旧主机的上下文。
    /// 禁用插件的记录仍可查看或编辑，但不能成为运行目标或运维选择。
    fn select_plugin_host(&mut self, host_id: HostId, cx: &mut Context<Self>) {
        if self
            .plugin_rows
            .iter()
            .find(|host| host.id == host_id)
            .is_some_and(|host| !self.hosts.plugin_host_enabled(host))
        {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "插件主机已禁用，配置仍保留供查看或迁移。",
                    "This plugin host is disabled; its configuration is kept for review or migration.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        self.selected_host = Some(host_id.clone());
        self.selected_profile = None;
        self.feedback = None;
        cx.emit(HostNavigationEvent::PluginHostSelected { host_id });
        cx.notify();
    }

    /// 打开时重新检查当前目录快照；没有运行提供方、已移除或所属插件被禁用的主机不派发意图。
    fn request_plugin_host_open(&mut self, host_id: HostId, cx: &mut Context<Self>) {
        let Some(host) = self.plugin_rows.iter().find(|host| host.id == host_id) else {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "插件主机不可用，请检查提供方后刷新。",
                    "This plugin host is unavailable. Check its provider and refresh.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        };
        if !self.hosts.plugin_host_enabled(host) {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "插件主机已禁用，配置仍保留供查看或迁移。",
                    "This plugin host is disabled; its configuration is kept for review or migration.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        if !host.is_runnable() {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "插件主机不可用，请检查提供方后刷新。",
                    "This plugin host is unavailable. Check its provider and refresh.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        if self.suppress_duplicate_open(&host_id) {
            return;
        }
        self.select_plugin_host(host_id.clone(), cx);
        cx.emit(HostNavigationEvent::PluginHostOpenRequested { host_id });
    }

    /// 快速导航按稳定身份校验目标并展开所属分组，失效主机只显示反馈并刷新。
    ///
    /// @author kongweiguang
    pub(crate) fn select_host_from_external(
        &mut self,
        host_id: &HostId,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.rows.iter().any(|host| &host.id == host_id) {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "主机已不存在，请刷新列表后重试。",
                    "This host no longer exists. Refresh the list and try again.",
                )
                .to_string(),
                is_error: true,
            });
            self.reload(cx);
            cx.notify();
            return false;
        }
        if let Some(group_id) = self
            .rows
            .iter()
            .find(|host| &host.id == host_id)
            .and_then(|host| host.group_id.as_ref())
        {
            self.collapsed_groups.remove(group_id);
            self.search_collapsed_groups.remove(group_id);
        }
        self.select_host(host_id.clone(), cx);
        true
    }

    /// 明确保存远端主机后按 HostId 选中并重读目录，避免依赖旧列表快照或普通 reload 推断选择。
    /// @author kongweiguang
    pub(crate) fn select_saved_host(&mut self, host_id: HostId, cx: &mut Context<Self>) {
        self.reveal_saved_target = true;
        apply_saved_navigation_target(
            &mut self.selected_host,
            &mut self.selected_profile,
            SavedNavigationTarget::Host(host_id),
        );
        self.feedback = None;
        self.reload(cx);
        cx.notify();
    }

    /// 扩展主机保存回执同样先记录身份再重读，不能要求旧目录已包含新行。
    pub(crate) fn select_saved_plugin_host(&mut self, host_id: HostId, cx: &mut Context<Self>) {
        self.select_saved_host(host_id, cx);
    }

    /// 明确保存本地主机后按 ProfileId 选中；本地目标清除远端 Host 选择。
    /// @author kongweiguang
    pub(crate) fn select_saved_profile(&mut self, profile_id: String, cx: &mut Context<Self>) {
        self.reveal_saved_target = true;
        apply_saved_navigation_target(
            &mut self.selected_host,
            &mut self.selected_profile,
            SavedNavigationTarget::LocalProfile(profile_id),
        );
        self.feedback = None;
        self.reload(cx);
        cx.notify();
    }

    /// 每次显式打开都进入原连接面板预检；会话是否已存在不改变新标签的创建意图。
    /// 协议被禁用时保留主机行与配置，但在导航层直接拒绝，不向连接面板发出可执行意图。
    /// @author kongweiguang
    fn request_connect(&mut self, host_id: HostId, cx: &mut Context<Self>) {
        let Some(host) = self.rows.iter().find(|host| host.id == host_id) else {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "主机已不存在，请刷新列表后重试。",
                    "This host no longer exists. Refresh the list and try again.",
                )
                .to_string(),
                is_error: true,
            });
            self.reload(cx);
            cx.notify();
            return;
        };
        if !self.hosts.protocol_enabled(host.protocol) {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "该协议已禁用，请先在插件设置中启用。",
                    "This protocol is disabled. Enable it in plugin settings first.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        let protocol = host.protocol;
        match primary_host_action(protocol) {
            HostPrimaryAction::Connect => {
                self.select_host(host_id.clone(), cx);
                cx.emit(HostNavigationEvent::ConnectRequested { host_id });
            }
            HostPrimaryAction::OpenSftp => self.request_open_sftp(host_id, cx),
        }
    }

    /// 菜单可能停留在旧快照，因此再次核对主机协议与启用状态后才分发单次覆盖。
    ///
    /// @author kongweiguang
    fn request_rdp_client_override(
        &mut self,
        host_id: HostId,
        mode: RdpClientMode,
        cx: &mut Context<Self>,
    ) {
        if !self.hosts.protocol_enabled(RemoteProtocol::Rdp)
            || !self
                .rows
                .iter()
                .any(|host| host.id == host_id && host.protocol == RemoteProtocol::Rdp)
        {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "RDP 主机不可用，请刷新并检查插件设置。",
                    "The RDP host is unavailable. Refresh and check plugin settings.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        self.select_host(host_id.clone(), cx);
        cx.emit(HostNavigationEvent::RdpClientOverrideRequested { host_id, mode });
    }

    /// 菜单闭包可能捕获旧目录快照；每次执行前按当前 HostId 和已启用能力复核，避免热更新后误发请求。
    ///
    /// @author kongweiguang
    fn request_open_sftp(&mut self, host_id: HostId, cx: &mut Context<Self>) {
        if !self.ensure_host_sftp_available(&host_id, cx) {
            return;
        }
        if self.suppress_duplicate_open(&host_id) {
            return;
        }
        self.select_host(host_id.clone(), cx);
        cx.emit(HostNavigationEvent::OpenSftpRequested { host_id });
    }

    /// 独立传输 Tab 复用现有连接流程；菜单可能滞留在旧快照上，故先复核当前 SFTP 能力。
    ///
    /// @author kongweiguang
    fn request_create_sftp_transfer_tab(&mut self, host_id: HostId, cx: &mut Context<Self>) {
        if !self.ensure_host_sftp_available(&host_id, cx) {
            return;
        }
        if self.suppress_duplicate_open(&host_id) {
            return;
        }
        self.select_host(host_id.clone(), cx);
        cx.emit(HostNavigationEvent::CreateSftpTransferTabRequested { host_id });
    }

    /// 使用最新目录快照校验菜单目标；禁用或已删除的主机不向 Root 发出 SFTP 意图。
    ///
    /// @author kongweiguang
    fn ensure_host_sftp_available(&mut self, host_id: &HostId, cx: &mut Context<Self>) -> bool {
        let Some(host) = self.rows.iter().find(|host| &host.id == host_id) else {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "主机已不存在，未执行 SFTP 操作。",
                    "This host no longer exists; no SFTP action was performed.",
                )
                .to_string(),
                is_error: true,
            });
            self.reload(cx);
            cx.notify();
            return false;
        };
        if !self.hosts.protocol_enabled(RemoteProtocol::Sftp) {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "SFTP 已禁用，请先在插件设置中启用。",
                    "SFTP is disabled. Enable it in plugin settings first.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return false;
        }
        // SSH 主机上的文件动作复用 SSH 连接能力；SSH 单元禁用时即使 SFTP 启用也不能发起。
        if host.protocol == RemoteProtocol::Ssh && !self.hosts.protocol_enabled(RemoteProtocol::Ssh)
        {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "SSH 已禁用，请先在插件设置中启用。",
                    "SSH is disabled. Enable it in plugin settings first.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return false;
        }
        if host_context_menu_actions(host).show_transfer_tab {
            return true;
        }

        self.feedback = Some(NavigationFeedback {
            message: if matches!(host.protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp) {
                crate::locale::text(
                    "此主机已禁用 SFTP，可在文件传输设置中启用。",
                    "SFTP is disabled for this host. Enable it in file transfer settings.",
                )
            } else {
                crate::locale::text(
                    "此协议不支持 SFTP。",
                    "This protocol does not support SFTP.",
                )
            }
            .to_string(),
            is_error: true,
        });
        cx.notify();
        false
    }

    /// 迟到的工作区状态投影到达前，短暂抑制同一主机的重复双击和重复菜单提交。
    /// @author kongweiguang
    fn suppress_duplicate_open(&mut self, host_id: &HostId) -> bool {
        if self
            .last_open_request
            .as_ref()
            .is_some_and(|(last_id, at)| last_id == host_id && at.elapsed() < DUPLICATE_OPEN_GUARD)
        {
            return true;
        }
        self.last_open_request = Some((host_id.clone(), Instant::now()));
        false
    }

    /// 主机管理菜单只发送稳定身份事件，由 Root 调用完整面板用例而不复制业务逻辑。
    /// SFTP 转 SSH 再校验源协议，避免旧菜单作用在已被修改成其它协议的对象上。
    /// @author kongweiguang
    fn request_host_action(&mut self, host_id: HostId, action: HostAction, cx: &mut Context<Self>) {
        self.select_host(host_id.clone(), cx);
        let event = match action {
            HostAction::Edit => HostNavigationEvent::EditHostRequested { host_id },
            HostAction::Copy => HostNavigationEvent::CopyHostRequested { host_id },
            HostAction::CopyAsSsh => {
                if !self
                    .rows
                    .iter()
                    .any(|host| host.id == host_id && host.protocol == RemoteProtocol::Sftp)
                {
                    return;
                }
                HostNavigationEvent::CopyHostAsSshRequested { host_id }
            }
            HostAction::Delete => HostNavigationEvent::DeleteHostRequested { host_id },
        };
        cx.emit(event);
    }

    /// 分组写操作只接受真实 groups.toml 条目，避免把未分组筛选当作可写实体。
    /// @author kongweiguang
    fn request_group_action(
        &mut self,
        group_id: String,
        action: GroupAction,
        cx: &mut Context<Self>,
    ) {
        if !self.groups.iter().any(|group| group.id == group_id) {
            return;
        }
        let event = match action {
            GroupAction::CreateHost => HostNavigationEvent::CreateHostRequested {
                group_id: Some(group_id),
                group_explicit: true,
            },
            GroupAction::Rename => HostNavigationEvent::RenameGroupRequested { group_id },
            GroupAction::Delete => HostNavigationEvent::DeleteGroupRequested { group_id },
        };
        cx.emit(event);
    }

    /// 置顶沿用负 sort_order 的现有兼容约定，并以 groups.toml 整份 revision 做 CAS；完成后回读确认最终状态。
    /// @author kongweiguang
    fn request_group_pin(&mut self, group_id: String, pinned: bool, cx: &mut Context<Self>) {
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "配置只读恢复中，不能调整分组置顶状态。",
                    "Groups cannot be pinned during read-only configuration recovery.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        if self.pending_group_pins.contains(&group_id) {
            return;
        }
        let Some(group) = self
            .groups
            .iter()
            .find(|group| group.id == group_id)
            .cloned()
        else {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "分组已不存在，请刷新列表后重试。",
                    "This group no longer exists. Refresh the list and try again.",
                )
                .to_string(),
                is_error: true,
            });
            self.reload(cx);
            cx.notify();
            return;
        };
        let Some(sort_order) = group_sort_order_after_pin(&self.groups, &group_id, pinned) else {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "分组排序值已到边界，不能调整置顶顺序。",
                    "The group sort order reached its limit and cannot be changed.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        };
        if sort_order == group.sort_order {
            return;
        }
        let Some(expected_revision) = self.group_revision.clone() else {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "分组版本不可用，请刷新列表后重试。",
                    "The group revision is unavailable. Refresh the list and try again.",
                )
                .to_string(),
                is_error: true,
            });
            self.reload(cx);
            cx.notify();
            return;
        };

        self.pending_group_pins.insert(group_id.clone());
        self.feedback = None;
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        let draft = HostGroupDraft {
            id: Some(group.id.clone()),
            name: group.name.clone(),
            sort_order,
        };
        let group_name = group.name;
        cx.spawn(async move |this, cx| {
            let execution_result = executor
                .run(move |_| async move {
                    let saved = hosts.save_group(draft, Some(expected_revision)).await;
                    let readback = hosts.load_groups().await;
                    Ok((saved, readback))
                })
                .await;
            let _ = this.update(cx, |navigation, cx| {
                navigation.pending_group_pins.remove(&group_id);
                match execution_result {
                    Ok((save_result, readback_result)) => match readback_result {
                        Ok(snapshot) => {
                            let persisted = snapshot
                                .groups
                                .iter()
                                .find(|group| group.id == group_id)
                                .is_some_and(|group| is_group_pinned(group.sort_order) == pinned);
                            navigation.groups = snapshot.groups;
                            navigation.group_revision = snapshot.revision;
                            navigation.feedback = Some(if persisted {
                                NavigationFeedback {
                                    message: if pinned {
                                        crate::locale::text(
                                            format!("「{group_name}」已置顶。"),
                                            format!("‘{group_name}’ is pinned."),
                                        )
                                    } else {
                                        crate::locale::text(
                                            format!("「{group_name}」已取消置顶。"),
                                            format!("‘{group_name}’ is unpinned."),
                                        )
                                    }
                                    .to_string(),
                                    is_error: false,
                                }
                            } else {
                                NavigationFeedback {
                                    message: save_result.err().map_or_else(
                                        || crate::locale::text(
                                            "置顶状态未能确认，请刷新后重试。",
                                            "The pin state could not be confirmed. Refresh and try again.",
                                        ).to_string(),
                                        |error| error.public_message().to_owned(),
                                    ),
                                    is_error: true,
                                }
                            });
                        }
                        Err(readback_error) => {
                            let message = save_result
                                .err()
                                .map(|error| error.public_message().to_owned())
                                .unwrap_or_else(|| load_error_message(&readback_error));
                            navigation.feedback = Some(NavigationFeedback {
                                message,
                                is_error: true,
                            });
                            navigation.reload(cx);
                        }
                    },
                    Err(error) => {
                        let public_message = error.public_message().to_owned();
                        navigation.feedback = Some(NavigationFeedback {
                            message: crate::locale::text(
                                format!("分组置顶结果未知：{public_message}"),
                                format!("The group pin result is unknown: {public_message}"),
                            )
                            .to_string(),
                            is_error: true,
                        });
                        navigation.reload(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 按稳定 HostId 二次确认网络协议与非空地址，避免串口路径或空值覆盖剪贴板。
    /// @author kongweiguang
    fn request_copy_host_address(&mut self, host_id: HostId, cx: &mut Context<Self>) {
        let Some(host) = self.rows.iter().find(|host| host.id == host_id) else {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "主机已不存在，请刷新列表后重试。",
                    "This host no longer exists. Refresh the list and try again.",
                )
                .to_string(),
                is_error: true,
            });
            self.reload(cx);
            cx.notify();
            return;
        };
        if host.protocol == RemoteProtocol::Serial || host.endpoint.host.trim().is_empty() {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "此主机没有可复制的网络地址。",
                    "This host has no network address to copy.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        let address = host.endpoint.host.trim().to_owned();
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(address));
        self.feedback = Some(NavigationFeedback {
            message: crate::locale::text("已复制主机地址。", "Host address copied.").to_string(),
            is_error: false,
        });
        cx.notify();
    }

    /// 每个主机拖动只保留一个边缘滚动任务；失活、源变化或代次变化均立即失效。
    /// 失焦由 Root activation observer 统一取消，避免后台验收窗口被计时器误判。
    ///
    /// @author kongweiguang
    fn begin_host_drag(
        &mut self,
        drag: HostNavigationDrag,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.stop_host_drag();
        self.host_drag_generation = self.host_drag_generation.wrapping_add(1).max(1);
        let generation = self.host_drag_generation;
        self.active_host_drag = Some(drag.clone());
        let scroll_handle = if self.search.trim().is_empty() {
            self.host_tree_scroll_handle.clone()
        } else {
            self.search_tree_scroll_handle.clone()
        };
        let mut window_context = window.to_async(cx);
        let task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                let pointer = window_context
                    .update(|window, app| app.has_active_drag().then(|| window.mouse_position()))
                    .ok()
                    .flatten();
                let source_is_current = this
                    .update(cx, |navigation, _| {
                        navigation.host_drag_generation == generation
                            && navigation.active_host_drag.as_ref() == Some(&drag)
                            && navigation.recovery.mode != ConfigurationMode::ReadOnlyRecovery
                            && navigation
                                .host_move_snapshot(&drag.host_id)
                                .is_some_and(|snapshot| snapshot.revision == &drag.revision)
                    })
                    .unwrap_or(false);
                if !source_is_current {
                    let _ = window_context.update(|window, app| {
                        if app.has_active_drag() {
                            app.stop_active_drag(window);
                        }
                    });
                    break;
                }
                let Some(pointer) = pointer else {
                    break;
                };
                if let Some(next_offset) = next_host_drag_scroll_offset(
                    pointer,
                    scroll_handle.bounds(),
                    scroll_handle.offset(),
                    scroll_handle.max_offset(),
                ) {
                    scroll_handle.set_offset(next_offset);
                    let _ = this.update(cx, |navigation, cx| {
                        if navigation.host_drag_generation == generation {
                            cx.notify();
                        }
                    });
                }
            }
            let _ = this.update(cx, |navigation, _| {
                if navigation.host_drag_generation == generation {
                    navigation.host_drag_task = None;
                    navigation.active_host_drag = None;
                }
            });
        });
        self.host_drag_task = Some(task);
    }

    /// 释放、取消或换源只清理本导航的任务与视觉状态，不提前吞掉后续 drop。
    ///
    /// @author kongweiguang
    fn stop_host_drag(&mut self) {
        self.host_drag_generation = self.host_drag_generation.wrapping_add(1).max(1);
        self.host_drag_task = None;
        self.active_host_drag = None;
    }

    /// 仅在本导航仍持有主机手势时停止 GPUI drag；文件和其它标签手势不受影响。
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_host_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.active_host_drag.is_none() {
            return false;
        }
        if !cx.has_active_drag() {
            self.stop_host_drag();
            return false;
        }
        if !cx.stop_active_drag(window) {
            return false;
        }
        self.stop_host_drag();
        cx.notify();
        true
    }

    /// 高亮和投放共用身份、revision、目录和单飞门禁；最终提交仍由 request 再校验。
    ///
    /// @author kongweiguang
    fn host_move_target_is_actionable(
        &self,
        drag: &HostNavigationDrag,
        destination: Option<&str>,
        navigation_id: gpui_kit::EntityId,
    ) -> bool {
        drag.source_navigation == navigation_id
            && self.recovery.mode != ConfigurationMode::ReadOnlyRecovery
            && self.pending_host_move.is_none()
            && !self.loading
            && self.status.is_none()
            && destination.is_none_or(|id| self.groups.iter().any(|group| group.id == id))
            && self
                .host_move_snapshot(&drag.host_id)
                .is_some_and(|snapshot| {
                    snapshot.revision == &drag.revision && snapshot.group_id != destination
                })
    }

    /// 远端和本地移动共用冻结 revision；保存回执仅推进到读回阶段，不乐观修改目录。
    /// @author kongweiguang
    fn request_move_host(
        &mut self,
        host_id: HostId,
        destination: Option<String>,
        expected_revision: ConfigRevision,
        cx: &mut Context<Self>,
    ) {
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "配置处于只读恢复模式，不能移动主机。",
                    "Hosts cannot be moved during read-only recovery.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        if self.loading {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "主机目录正在刷新，请稍后重试。",
                    "The host list is refreshing. Try again shortly.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        if self.status.is_some() {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "主机目录读取失败，请刷新后重试。",
                    "The host list could not be read. Refresh and try again.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        if self.pending_host_move.is_some() {
            return;
        }
        if destination
            .as_ref()
            .is_some_and(|id| !self.groups.iter().any(|group| &group.id == id))
        {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "目标分组已变化，请刷新后重试。",
                    "The destination group changed. Refresh and try again.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        let Some(snapshot) = self.host_move_snapshot(&host_id) else {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "主机已不存在，请刷新列表。",
                    "This host no longer exists. Refresh the list.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        };
        if snapshot.revision != &expected_revision {
            self.feedback = Some(NavigationFeedback {
                message: crate::locale::text(
                    "主机配置已变化，请刷新后重试。",
                    "The host configuration changed. Refresh and try again.",
                )
                .to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }
        if snapshot.group_id == destination.as_deref() {
            return;
        }
        let local = snapshot.local;
        let destination_name = destination.as_ref().map_or_else(
            || crate::locale::text("未分组", "Ungrouped").to_string(),
            |id| {
                self.groups
                    .iter()
                    .find(|group| &group.id == id)
                    .map(|group| group.name.clone())
                    .unwrap_or_else(|| id.clone())
            },
        );
        if local {
            self.select_local_profile(host_id.as_str().to_owned(), cx);
        } else if self.plugin_rows.iter().any(|host| host.id == host_id) {
            self.select_plugin_host(host_id.clone(), cx);
        } else {
            self.select_host(host_id.clone(), cx);
        }
        self.pending_host_move = Some(PendingHostMove {
            host_id: host_id.clone(),
            destination: destination.clone(),
            destination_name,
            phase: HostMovePhase::Saving,
        });
        self.feedback = None;
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        let request_host_id = host_id.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |_| async move {
                    hosts
                        .move_host_to_group(request_host_id, destination, expected_revision)
                        .await
                })
                .await;
            let _ = this.update(cx, |navigation, cx| {
                let matches_request =
                    navigation
                        .pending_host_move
                        .as_ref()
                        .is_some_and(|pending| {
                            pending.host_id == host_id
                                && matches!(pending.phase, HostMovePhase::Saving)
                        });
                if !matches_request {
                    return;
                }
                if let Some(pending) = navigation.pending_host_move.as_mut() {
                    pending.phase = HostMovePhase::AwaitingReadback(result);
                }
                navigation.catalog_generation =
                    navigation.catalog_generation.wrapping_add(1).max(1);
                navigation.reload(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 已知分组保留用户选择，新分组默认收起；首次只有一个分组时直接展示内容。
    /// @author kongweiguang
    fn reconcile_groups(&mut self, groups: Vec<HostGroup>, cx: &mut Context<Self>) {
        let previous = self
            .groups
            .iter()
            .map(|group| group.id.as_str())
            .collect::<HashSet<_>>();
        let current = groups
            .iter()
            .map(|group| group.id.as_str())
            .collect::<HashSet<_>>();
        if self.group_state_initialized {
            self.collapsed_groups
                .retain(|id| current.contains(id.as_str()));
            self.collapsed_groups
                .extend(current.difference(&previous).map(|id| (*id).to_owned()));
        } else {
            self.collapsed_groups = if groups.len() == 1 {
                HashSet::new()
            } else {
                groups.iter().map(|group| group.id.clone()).collect()
            };
            self.group_state_initialized = true;
        }
        self.groups = groups;
        if let Some(state) = self.restored_navigation_state.take() {
            self.apply_window_state(state, cx);
        }
    }

    /// 恢复只应用已存在的身份，过期分组不会凭空出现在侧栏中。
    /// @author kongweiguang
    fn apply_window_state(&mut self, state: HostNavigationWindowState, cx: &mut Context<Self>) {
        let expanded = state.expanded_group_ids.into_iter().collect::<HashSet<_>>();
        self.collapsed_groups = self
            .groups
            .iter()
            .filter(|group| !expanded.contains(&group.id))
            .map(|group| group.id.clone())
            .collect();
        self.pending_restored_scroll = Some(state.scroll_offset.min(0));
        // 延迟到窗口下一帧应用滚动偏移，确保真实列表完成布局后再定位且不在 `render()` 内派发帧回调。
        let this = cx.entity().downgrade();
        let window_handle = self.window_handle;
        cx.defer(move |app| {
            let _ = window_handle.update(app, |_, window, _| {
                window.on_next_frame(move |_, app| {
                    let _ = this.update(app, |navigation, cx| {
                        if navigation.group_state_initialized
                            && navigation.search.trim().is_empty()
                            && let Some(offset) = navigation.pending_restored_scroll.take()
                        {
                            navigation
                                .host_tree_scroll_handle
                                .set_offset(Point::new(px(0.), px(offset as f32)));
                            cx.notify();
                        }
                    });
                });
            });
        });
    }

    /// 先等待真实目录快照，防止异步加载前把保存的状态误判为过期。
    /// @author kongweiguang
    pub(crate) fn restore_window_state(
        &mut self,
        state: Option<HostNavigationWindowState>,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = state {
            if self.group_state_initialized {
                self.apply_window_state(state, cx);
            } else {
                self.restored_navigation_state = Some(state);
            }
            cx.notify();
        }
    }

    /// 只返回已完成目录加载的普通视图，避免临时搜索和加载中空快照覆盖磁盘记录。
    /// @author kongweiguang
    pub(crate) fn window_state(&self) -> Option<HostNavigationWindowState> {
        if !self.group_state_initialized {
            return None;
        }
        let expanded_group_ids = self
            .groups
            .iter()
            .filter(|group| !self.collapsed_groups.contains(&group.id))
            .map(|group| group.id.clone())
            .collect();
        let offset = self
            .pending_restored_scroll
            .unwrap_or_else(|| self.host_tree_scroll_handle.offset().y.as_f32() as i32);
        Some(HostNavigationWindowState {
            expanded_group_ids,
            scroll_offset: offset.min(0),
        })
    }

    /// 搜索投影拥有独立折叠集合，清空搜索即可无损恢复普通状态。
    /// @author kongweiguang
    fn active_collapsed_groups(&self) -> &HashSet<String> {
        if self.search.trim().is_empty() {
            &self.collapsed_groups
        } else {
            &self.search_collapsed_groups
        }
    }

    /// 批量折叠只作用于实际可见的搜索分组，避免隐藏组改变按钮的状态。
    /// @author kongweiguang
    fn visible_group_ids(&self) -> Vec<String> {
        if self.search.trim().is_empty() {
            return navigation_group_ids(&self.groups);
        }
        let hosts = filtered_hosts(&self.rows, &self.groups, &self.search);
        let profiles = filtered_profiles(&self.profile_rows, &self.groups, &self.search);
        let plugins = filtered_plugin_hosts(&self.plugin_rows, &self.groups, &self.search);
        self.groups
            .iter()
            .filter(|group| {
                let matches_host = hosts
                    .iter()
                    .any(|host| host.group_id.as_deref() == Some(&group.id));
                let matches_profile = profiles
                    .iter()
                    .any(|row| row.profile.sidebar_group_id.as_deref() == Some(&group.id));
                let matches_plugin = plugins
                    .iter()
                    .any(|host| host.group_id.as_deref() == Some(&group.id));
                let matches_container = self.pinned_containers.iter().any(|container| {
                    pinned_container_matches_query(container, &self.search)
                        && container.target.host_id.as_ref().is_some_and(|host_id| {
                            self.rows.iter().any(|host| {
                                &host.id == host_id
                                    && host.protocol == RemoteProtocol::Ssh
                                    && host.group_id.as_deref() == Some(&group.id)
                            })
                        })
                });
                should_render_saved_group_header(
                    &group.name,
                    &self.search,
                    matches_host || matches_profile || matches_plugin || matches_container,
                )
            })
            .map(|group| group.id.clone())
            .collect()
    }

    /// 保存成功后展示目标所在组，避免新保存的连接被折叠状态遮住。
    /// @author kongweiguang
    fn reveal_saved_group(&mut self) {
        if !std::mem::take(&mut self.reveal_saved_target) {
            return;
        }
        let host_group = self.selected_host.as_ref().and_then(|id| {
            self.rows
                .iter()
                .find(|row| &row.id == id)
                .and_then(|row| row.group_id.as_ref())
                .or_else(|| {
                    self.plugin_rows
                        .iter()
                        .find(|row| &row.id == id)
                        .and_then(|row| row.group_id.as_ref())
                })
        });
        let profile_group = self.selected_profile.as_ref().and_then(|id| {
            self.profile_rows
                .iter()
                .find(|row| &row.profile.id == id)
                .and_then(|row| row.profile.sidebar_group_id.as_ref())
        });
        if let Some(group_id) = host_group.or(profile_group) {
            self.collapsed_groups.remove(group_id);
        }
    }

    /// 搜索时的折叠只作用于临时投影，避免覆盖普通视图的用户选择。
    /// @author kongweiguang
    fn toggle_group(&mut self, group_id: String, cx: &mut Context<Self>) {
        let collapsed = if self.search.trim().is_empty() {
            &mut self.collapsed_groups
        } else {
            &mut self.search_collapsed_groups
        };
        if !collapsed.remove(&group_id) {
            collapsed.insert(group_id);
        }
        cx.notify();
    }

    /// 一次性切换当前投影的分组，搜索时不改变普通视图。
    /// @author kongweiguang
    fn toggle_all_groups(&mut self, cx: &mut Context<Self>) {
        let group_ids = self.visible_group_ids();
        if group_ids.is_empty() {
            return;
        }
        let collapsed = if self.search.trim().is_empty() {
            &mut self.collapsed_groups
        } else {
            &mut self.search_collapsed_groups
        };
        if all_groups_are_collapsed(&group_ids, collapsed) {
            collapsed.clear();
        } else {
            *collapsed = group_ids.into_iter().collect();
        }
        cx.notify();
    }
}

impl Render for HostNavigation {
    /// 导航不重复绘制宿主材质，保证停靠侧栏与紧凑抽屉都只合成一次背景。
    /// 背景菜单提供无分组的新建入口，不从当前选中行推断目标。
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx).for_workbench();
        let metrics = host_navigation_layout_metrics(self.density, window.rem_size());
        let search_focused = self
            .search_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        let mut content = div()
            .w_full()
            .h_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .text_color(theme.foreground)
            .child(render_navigation_header(
                self,
                theme,
                search_focused,
                metrics,
                window,
                cx,
            ));

        let mut filtered = filtered_hosts(&self.rows, &self.groups, self.search.as_str());
        for container in &self.pinned_containers {
            if !pinned_container_matches_query(container, self.search.as_str()) {
                continue;
            }
            let Some(host_id) = container.target.host_id.as_ref() else {
                continue;
            };
            if filtered.iter().any(|host| &host.id == host_id) {
                continue;
            }
            if let Some(host) = self
                .rows
                .iter()
                .find(|host| &host.id == host_id && host.protocol == RemoteProtocol::Ssh)
            {
                filtered.push(host.clone());
            }
        }
        let filtered_profiles =
            filtered_profiles(&self.profile_rows, &self.groups, self.search.as_str());
        let filtered_plugins =
            filtered_plugin_hosts(&self.plugin_rows, &self.groups, self.search.as_str());
        // 空分组是用户保存的导航对象；无成员时仍须保留可右键管理的入口。
        let has_visible_saved_group = self.groups.iter().any(|group| {
            should_render_saved_group_header(&group.name, self.search.as_str(), false)
        });
        if self.recovery.mode == ConfigurationMode::ReadOnlyRecovery {
            content = content.child(
                div()
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(theme.secondary)
                    .text_size(theme.text_xs)
                    .text_color(theme.error)
                    .child(crate::locale::text(
                        "配置只读恢复中；主机目录仅供查看。",
                        "Configuration is in read-only recovery mode; hosts are view-only.",
                    )),
            );
        }

        let mut host_tree = div()
            .id("host-navigation-tree")
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .gap(px(metrics.tree_gap))
            .px(px(metrics.list_padding_x))
            .pb(px(metrics.list_padding_bottom))
            .overflow_y_scroll()
            .track_scroll(if self.search.trim().is_empty() {
                &self.host_tree_scroll_handle
            } else {
                &self.search_tree_scroll_handle
            });

        // 分组状态随首份目录一同初始化；空目录也是可继续展示的有效快照。
        let has_cached_catalog = self.group_state_initialized;
        let waiting_for_first_catalog = self.loading && !has_cached_catalog;
        if !self.loading
            && !has_cached_catalog
            && let Some(status) = self.status.clone()
        {
            host_tree = host_tree.child(
                div()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .text_color(theme.error)
                    .child(status)
                    .child(
                        Button::new("host-navigation-retry")
                            .compact()
                            .label(crate::locale::text("重试", "Retry"))
                            .on_click(cx.listener(|navigation, _: &ClickEvent, _, cx| {
                                navigation.reload(cx)
                            })),
                    ),
            );
        } else if !waiting_for_first_catalog
            && filtered.is_empty()
            && filtered_plugins.is_empty()
            && filtered_profiles.is_empty()
            && !has_visible_saved_group
        {
            host_tree = host_tree.child(empty_state(
                self.rows.is_empty()
                    && self.plugin_rows.is_empty()
                    && self.profile_rows.is_empty()
                    && self.search.trim().is_empty(),
                self.recovery.mode == ConfigurationMode::ReadOnlyRecovery,
                theme,
            ));
        } else if !waiting_for_first_catalog {
            host_tree = render_tree_groups(
                self,
                (&filtered, &filtered_profiles, &filtered_plugins),
                theme,
                metrics,
                window,
                cx,
                host_tree,
            );
        }
        content = content.child(host_tree.test_support());

        let floating_feedback = self.feedback.as_ref().map_or_else(
            || {
                (has_cached_catalog && !self.status_dismissed)
                    .then(|| self.status.as_ref().map(|message| (message.clone(), true)))
                    .flatten()
            },
            |feedback| Some((feedback.message.clone(), feedback.is_error)),
        );
        if self.active_host_drag.is_none()
            && let Some((message, is_error)) = floating_feedback
        {
            content = content.child(
                div()
                    .absolute()
                    .left_2()
                    .right_2()
                    .bottom_2()
                    .p_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_md()
                    .border_1()
                    .border_color(if is_error { theme.error } else { theme.border })
                    .bg(theme.panel)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(theme.text_xs)
                            .text_color(if is_error { theme.error } else { theme.muted })
                            .child(message),
                    )
                    .when(self.status.is_some() && has_cached_catalog, |overlay| {
                        overlay.child(
                            Button::new("host-navigation-retry-read")
                                .compact()
                                .label(crate::locale::text("重试读取", "Retry read"))
                                .on_click(cx.listener(|navigation, _: &ClickEvent, _, cx| {
                                    navigation.reload(cx)
                                })),
                        )
                    })
                    .child(
                        Button::new("host-navigation-dismiss-feedback")
                            .compact()
                            .ghost()
                            .icon(IconName::Close)
                            .accessibility_label(crate::locale::text(
                                "关闭反馈",
                                "Dismiss feedback",
                            ))
                            .on_click(cx.listener(|navigation, _: &ClickEvent, _, cx| {
                                navigation.feedback = None;
                                navigation.status_dismissed = true;
                                cx.notify();
                            })),
                    ),
            );
        }

        let entity = cx.entity().clone();
        let local_entity = entity.clone();
        let group_entity = entity.clone();
        let create_entity = entity.clone();
        let readonly = self.recovery.mode == ConfigurationMode::ReadOnlyRecovery;
        div()
            .id("host-navigation")
            .relative()
            .w_full()
            .h_full()
            .capture_any_mouse_up(cx.listener(|navigation, _: &MouseUpEvent, _, cx| {
                navigation.stop_host_drag();
                cx.notify();
            }))
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|navigation, _: &MouseUpEvent, _, cx| {
                    navigation.stop_host_drag();
                    cx.notify();
                }),
            )
            .child(content.context_menu(move |menu, window, app| {
                let refresh_entity = entity.clone();
                let mut menu = menu.item(
                    PopupMenuItem::new(crate::locale::text("刷新主机列表", "Refresh hosts"))
                        .icon(gpui_kit::assets::IconName::RefreshCw)
                        .on_click(move |_, _, app| {
                            refresh_entity.update(app, |navigation, cx| navigation.reload(cx));
                        }),
                );
                if !readonly {
                    let create_group_entity = group_entity.clone();
                    let create_local_entity = local_entity.clone();
                    menu = menu
                        .separator()
                        .item(
                            PopupMenuItem::new(crate::locale::text("新建主机…", "New host…"))
                                .icon(gpui_kit::assets::IconName::Plus)
                                .on_click({
                                    let create_entity = create_entity.clone();
                                    move |_, _, app| {
                                        create_entity.update(app, |navigation, cx| {
                                            navigation.request_create_host(None, false, cx);
                                        });
                                    }
                                }),
                        )
                        .item(
                            PopupMenuItem::new(crate::locale::text(
                                "新建本地主机…",
                                "New local host…",
                            ))
                            .icon(local_host_icon_name())
                            .on_click(move |_, _, app| {
                                create_local_entity.update(app, |navigation, cx| {
                                    navigation.request_create_local_profile(None, cx);
                                });
                            }),
                        )
                        .item(
                            PopupMenuItem::new(crate::locale::text("新建分组…", "New group…"))
                                .icon(gpui_kit::assets::IconName::FolderPlus)
                                .on_click(move |_, _, app| {
                                    create_group_entity.update(app, |_, cx| {
                                        cx.emit(HostNavigationEvent::CreateGroupRequested);
                                    });
                                }),
                        );
                    if super::ssh_config_import_dialog::available(window, app) {
                        let import_entity = entity.clone();
                        menu = menu.separator().item(
                            PopupMenuItem::new(crate::locale::text(
                                "导入 SSH Config…",
                                "Import SSH Config…",
                            ))
                            .icon(gpui_kit::assets::IconName::Download)
                            .on_click(move |_, window, app| {
                                let import_entity = import_entity.clone();
                                window.defer(app, move |_, app| {
                                    import_entity.update(app, |_, cx| {
                                        cx.emit(HostNavigationEvent::ImportSshConfigRequested);
                                    });
                                });
                            }),
                        );
                    }
                }
                menu
            }))
    }
}

/// 菜单与树使用同一真实分组集合，旧的悬空引用不能成为新建或移动动作的目的组。
/// @author kongweiguang
fn effective_navigation_group(group_id: Option<&str>, groups: &[HostGroup]) -> Option<String> {
    group_id
        .filter(|id| groups.iter().any(|group| group.id == *id))
        .map(str::to_owned)
}

/// 仅在非空搜索时预计算小写分组名索引，空查询短路跳过全部字符串分配与哈希构建。
/// @author kongweiguang
fn lowercase_group_names(groups: &[HostGroup]) -> HashMap<&str, String> {
    groups
        .iter()
        .map(|group| (group.id.as_str(), group.name.to_lowercase()))
        .collect()
}

/// 搜索只裁剪当前分组树，未知分组引用归入未分组，不附加伪分组筛选。
/// @author kongweiguang
fn filtered_hosts(rows: &[ManagedHost], groups: &[HostGroup], query: &str) -> Vec<ManagedHost> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return rows.to_vec();
    }
    let group_names = lowercase_group_names(groups);
    rows.iter()
        .filter(|host| {
            host.name.to_lowercase().contains(&query)
                || host.endpoint.host.to_lowercase().contains(&query)
                || host
                    .tags
                    .iter()
                    .any(|tag| tag.to_lowercase().contains(&query))
                || host
                    .group_id
                    .as_deref()
                    .and_then(|group_id| group_names.get(group_id))
                    .is_some_and(|name| name.contains(&query))
        })
        .cloned()
        .collect()
}

/// 分屏仅可启动真正具有 terminal capability 的 host；SFTP-only 与 RDP 不冒充 shell 目标。
///
/// @author kongweiguang
fn split_target_hosts(rows: &[ManagedHost], groups: &[HostGroup], query: &str) -> Vec<ManagedHost> {
    filtered_hosts(rows, groups, query)
        .into_iter()
        .filter(|host| {
            matches!(
                host.protocol,
                RemoteProtocol::Ssh | RemoteProtocol::Telnet | RemoteProtocol::Serial
            )
        })
        .collect()
}

/// 只在快照中存在唯一且非空默认项时返回名称；缺省或配置歧义由调用方使用通用标题。
///
/// @author kongweiguang
fn unique_default_profile_name(rows: &[VersionedProfile]) -> Option<gpui_kit::SharedString> {
    let mut defaults = rows.iter().filter(|row| row.profile.is_default);
    let profile = defaults.next()?;
    if defaults.next().is_some() {
        return None;
    }
    let name = profile.profile.name.trim();
    (!name.is_empty()).then(|| gpui_kit::SharedString::from(name.to_owned()))
}

/// 本地 Profile 与主机共用搜索词和分组树，但不伪装成远程主机项。
/// @author kongweiguang
fn filtered_profiles(
    rows: &[VersionedProfile],
    groups: &[HostGroup],
    query: &str,
) -> Vec<VersionedProfile> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return rows.to_vec();
    }
    let group_names = lowercase_group_names(groups);
    rows.iter()
        .filter(|row| {
            row.profile.name.to_lowercase().contains(&query)
                || row.profile.shell.to_lowercase().contains(&query)
                || row
                    .profile
                    .sidebar_group_id
                    .as_deref()
                    .and_then(|id| group_names.get(id))
                    .is_some_and(|name| name.contains(&query))
        })
        .cloned()
        .collect()
}

/// 插件主机按名称、类型和所属组搜索，不把配置正文或凭据引用用于搜索。
/// @author kongweiguang
fn filtered_plugin_hosts(
    rows: &[PluginHost],
    groups: &[HostGroup],
    query: &str,
) -> Vec<PluginHost> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return rows.to_vec();
    }
    let group_names = lowercase_group_names(groups);
    rows.iter()
        .filter(|host| {
            host.name.to_lowercase().contains(&query)
                || host.type_id.to_lowercase().contains(&query)
                || host
                    .group_id
                    .as_deref()
                    .and_then(|id| group_names.get(id))
                    .is_some_and(|name| name.contains(&query))
        })
        .cloned()
        .collect()
}

/// 两种配置快照均较大且体积不等，装箱让混排目录的枚举保持紧凑，避免按较大快照扩张每行空间。
/// @author kongweiguang
#[derive(Clone)]
enum GroupNavigationItem {
    RemoteHost(Box<ManagedHost>),
    LocalHost(Box<VersionedProfile>),
    PluginHost(Box<PluginHost>),
    PinnedContainer(Box<WorkspacePinnedContainer>),
}

/// 归并四种导航条目的排序键，避免 `sort_by` 两侧重复编写同一套匹配分支。
/// @author kongweiguang
fn navigation_sort_key(item: &GroupNavigationItem) -> (i64, &str, u8, &str) {
    match item {
        GroupNavigationItem::RemoteHost(host) => {
            (host.sort_order, host.name.as_str(), 1_u8, host.id.as_str())
        }
        GroupNavigationItem::LocalHost(profile) => (
            profile.profile.sort_order,
            profile.profile.name.as_str(),
            0_u8,
            profile.profile.id.as_str(),
        ),
        GroupNavigationItem::PluginHost(host) => {
            (host.sort_order, host.name.as_str(), 2_u8, host.id.as_str())
        }
        GroupNavigationItem::PinnedContainer(container) => (
            0,
            container.name.as_str(),
            2_u8,
            container.target.container_id.as_str(),
        ),
    }
}

/// 主机和本地主机按相同的 order/name 排序，快照装箱以控制枚举体积，再以稳定身份消除并列。
/// @author kongweiguang
fn group_navigation_items(
    hosts: &[ManagedHost],
    profiles: &[VersionedProfile],
    plugin_hosts: &[PluginHost],
    pinned_containers: &[WorkspacePinnedContainer],
    query: &str,
) -> Vec<GroupNavigationItem> {
    let mut items = hosts
        .iter()
        .cloned()
        .map(|host| GroupNavigationItem::RemoteHost(Box::new(host)))
        .chain(
            profiles
                .iter()
                .cloned()
                .map(|profile| GroupNavigationItem::LocalHost(Box::new(profile))),
        )
        .chain(
            plugin_hosts
                .iter()
                .cloned()
                .map(|host| GroupNavigationItem::PluginHost(Box::new(host))),
        )
        .collect::<Vec<_>>();
    items.sort_by(|left, right| {
        let (left_order, left_name, left_kind, left_id) = navigation_sort_key(left);
        let (right_order, right_name, right_kind, right_id) = navigation_sort_key(right);
        left_order
            .cmp(&right_order)
            .then_with(|| left_name.cmp(right_name))
            .then_with(|| left_kind.cmp(&right_kind))
            .then_with(|| left_id.cmp(right_id))
    });
    let mut projected = Vec::with_capacity(items.len() + pinned_containers.len());
    for item in items {
        let parent_host_id = match &item {
            GroupNavigationItem::RemoteHost(host) if host.protocol == RemoteProtocol::Ssh => {
                Some(host.id.clone())
            }
            _ => None,
        };
        projected.push(item);
        if let Some(host_id) = parent_host_id {
            projected.extend(
                pinned_containers
                    .iter()
                    .filter(|container| {
                        container.target.host_id.as_ref() == Some(&host_id)
                            && pinned_container_matches_query(container, query)
                    })
                    .cloned()
                    .map(Box::new)
                    .map(GroupNavigationItem::PinnedContainer),
            );
        }
    }
    projected
}

/// 容器名称、说明和完整 ID 共用导航搜索语义，命中容器时其 SSH 父行也会投影出来。
/// @author kongweiguang
fn pinned_container_matches_query(container: &WorkspacePinnedContainer, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    query.is_empty()
        || container.name.to_lowercase().contains(&query)
        || container.description.to_lowercase().contains(&query)
        || container
            .target
            .container_id
            .to_lowercase()
            .contains(&query)
}

/// 无障碍名称使用“本地主机”而不是内部配置类型，确保语音与屏幕阅读器保持产品术语一致。
/// @author kongweiguang
fn local_host_accessibility_label(name: &str) -> gpui_kit::SharedString {
    crate::locale::text(
        format!("本地主机：{name}，双击或按 Enter 打开"),
        format!("Local host: {name}; double-click or press Enter to open"),
    )
}

/// 将本地主机行操作映射为带 Profile 身份的 Root 意图，禁止把本地 ID 混入 HostId 空间。
/// @author kongweiguang
fn local_profile_action_event(
    profile_id: String,
    action: LocalProfileAction,
) -> HostNavigationEvent {
    match action {
        LocalProfileAction::Edit => HostNavigationEvent::EditLocalProfileRequested { profile_id },
        LocalProfileAction::Copy => HostNavigationEvent::CopyLocalProfileRequested { profile_id },
        LocalProfileAction::Delete => {
            HostNavigationEvent::DeleteLocalProfileRequested { profile_id }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HostPrimaryAction {
    Connect,
    OpenSftp,
}

/// 协议显示名集中在这里，供目录副标题、禁用标记和选择器保持同一拼写。
/// @author kongweiguang
pub(super) fn host_protocol_label(protocol: RemoteProtocol) -> &'static str {
    match protocol {
        RemoteProtocol::Ssh => "SSH",
        RemoteProtocol::Sftp => "SFTP",
        RemoteProtocol::Telnet => "Telnet",
        RemoteProtocol::Serial => "Serial",
        RemoteProtocol::Rdp => "RDP",
    }
}

/// SFTP-only 主机双击打开文件工作区；其它协议沿用连接面板的原协议分派。
/// @author kongweiguang
fn primary_host_action(protocol: RemoteProtocol) -> HostPrimaryAction {
    if protocol == RemoteProtocol::Sftp {
        HostPrimaryAction::OpenSftp
    } else {
        HostPrimaryAction::Connect
    }
}

/// 只向菜单投影可执行动作；SSH 终端主动作始终保留，传输动作要求该主机当前启用了 SFTP。
///
/// @author kongweiguang
fn host_context_menu_actions(host: &ManagedHost) -> HostContextMenuActions {
    let can_sftp = super::panel::host_sftp_capable(host.protocol, host.sftp_options.enabled);
    HostContextMenuActions {
        show_primary: host.protocol != RemoteProtocol::Sftp || can_sftp,
        show_open_files: can_sftp && host.protocol != RemoteProtocol::Sftp,
        show_transfer_tab: can_sftp,
    }
}

/// Kit 将 Enter/Space 确认投影成单次 Keyboard click，必须与仅选择主机的鼠标单击区分。
/// 鼠标仅第二击连接，后续三击不重放，避免一次连击创建多个会话。
/// @author kongweiguang
fn is_open_gesture(event: &ClickEvent) -> bool {
    event.is_keyboard() || event.click_count() == 2
}

/// 空组在无搜索时始终可达；搜索时仅保留名称命中或仍含筛选结果的组。
/// 该纯投影规则与列表过滤分离，避免空结果提示遮住可管理的空组。
/// @author kongweiguang
fn should_render_saved_group_header(
    group_name: &str,
    query: &str,
    has_filtered_items: bool,
) -> bool {
    if has_filtered_items {
        return true;
    }
    let query = query.trim().to_lowercase();
    query.is_empty() || group_name.to_lowercase().contains(&query)
}

/// 旧版以负 sort_order 表示置顶；新导航继续识别这份已持久化约定，不增添并行配置字段。
/// @author kongweiguang
fn is_group_pinned(sort_order: i64) -> bool {
    sort_order < 0
}

/// 按旧版每 10 位的间隔分配 pin/unpin 顺序；边界溢出时拒绝改写而不产生重复排序值。
/// @author kongweiguang
fn group_sort_order_after_pin(groups: &[HostGroup], group_id: &str, pinned: bool) -> Option<i64> {
    let group = groups.iter().find(|group| group.id == group_id)?;
    if is_group_pinned(group.sort_order) == pinned {
        return Some(group.sort_order);
    }
    if pinned {
        groups
            .iter()
            .map(|group| group.sort_order)
            .fold(0_i64, i64::min)
            .checked_sub(10)
    } else {
        groups
            .iter()
            .filter(|group| !is_group_pinned(group.sort_order))
            .map(|group| group.sort_order)
            .fold(0_i64, i64::max)
            .checked_add(10)
    }
}

/// 全量折叠按钮只覆盖已保存分组；未分组主机直接挂在目录根层，没有可折叠的目录行。
///
/// @author kongweiguang
fn navigation_group_ids(groups: &[HostGroup]) -> Vec<String> {
    groups.iter().map(|group| group.id.clone()).collect()
}

/// 无项目时不把空集合误报为已全部折叠；混合状态采取可预测的“折叠全部”。
/// @author kongweiguang
fn all_groups_are_collapsed(group_ids: &[String], collapsed: &HashSet<String>) -> bool {
    !group_ids.is_empty() && group_ids.iter().all(|id| collapsed.contains(id))
}

/// 双击说明按协议给出简短动作词，避免把 SFTP-only 目标误称成终端连接。
/// @author kongweiguang
fn host_primary_action_label(protocol: RemoteProtocol) -> gpui_kit::SharedString {
    match protocol {
        RemoteProtocol::Sftp => crate::locale::text("打开文件", "open files"),
        RemoteProtocol::Rdp => crate::locale::text("启动远程桌面", "launch remote desktop"),
        RemoteProtocol::Telnet => {
            crate::locale::text("连接 Telnet 终端", "connect the Telnet terminal")
        }
        RemoteProtocol::Serial => {
            crate::locale::text("连接串口终端", "connect the serial terminal")
        }
        RemoteProtocol::Ssh => crate::locale::text("打开 SSH 终端", "open the SSH terminal"),
    }
}

/// 搜索框取得按钮组以外的全部宽度；窄图标槽位保留控件高度，避免搜索被工具按钮挤压。
/// 顶部仅保留搜索、刷新与分组折叠/展开动作，SFTP 工作台与新增/导入均由统一工具栏和右键菜单承接。
/// 刷新沿用同一异步加载门禁，按钮组按固定的两个操作按钮精确计算宽度并保留小间距。
/// 搜索悬停与普通工具动作使用中性色，强调色保留给真实焦点或选中状态。
/// 搜索外框统一控制两侧留白，避免输入组件为后缀叠加右侧内边距；清除后焦点回到输入框。
/// @author kongweiguang
fn render_navigation_header(
    navigation: &mut HostNavigation,
    theme: ThemeTokens,
    search_focused: bool,
    metrics: HostNavigationLayoutMetrics,
    _window: &Window,
    cx: &mut Context<HostNavigation>,
) -> impl IntoElement {
    let group_ids = navigation.visible_group_ids();
    let all_collapsed = all_groups_are_collapsed(&group_ids, navigation.active_collapsed_groups());
    let action_count = 2.0;
    let action_gaps = (action_count - 1.) * 2.;
    let search = div()
        .id("host-navigation-search-frame")
        .test_support()
        .flex_1()
        .min_w(px(0.))
        .h(px(metrics.control_height))
        .flex()
        .items_center()
        .gap_1()
        .px_2()
        .rounded_lg()
        .border_1()
        .border_color(if search_focused {
            theme.accent
        } else {
            theme.border
        })
        .bg(if search_focused {
            theme.panel
        } else {
            theme.secondary.opacity(0.18)
        })
        .hover(move |style| {
            if search_focused {
                style.border_color(theme.accent).bg(theme.panel)
            } else {
                style
                    .border_color(theme.strong_border())
                    .bg(theme.field_hover_surface())
            }
        })
        .child(
            Input::new(&navigation.search_input)
                .appearance(false)
                .flex_1()
                .min_w_0()
                .px_0()
                .aria_label(crate::locale::text("搜索主机", "Search hosts"))
                .prefix(
                    div()
                        .id("host-navigation-search-icon")
                        .test_support()
                        .text_color(theme.subtle)
                        .child(IconName::Search),
                ),
        )
        .when(!navigation.search.is_empty(), |frame| {
            let label = crate::locale::text("清除搜索", "Clear search");
            let search_input = navigation.search_input.clone();
            frame.child(
                Button::new("host-navigation-clear-search")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .accessibility_label(label.clone())
                    .tooltip(label)
                    .on_click(move |_, window, cx| {
                        search_input.update(cx, |input, cx| {
                            input.clean(window, cx);
                            input.focus(window, cx);
                        });
                    }),
            )
        });
    let actions = div()
        .w(px(metrics.action_width * action_count + action_gaps))
        .flex_shrink_0()
        .flex()
        .gap(px(2.))
        .items_center();
    let actions = actions.child(
        Button::new("host-navigation-refresh")
            .compact()
            .ghost()
            .w(px(metrics.action_width))
            .h(px(metrics.control_height))
            .icon(IconName::RefreshCw)
            .loading(navigation.loading)
            .custom(
                ButtonCustomVariant::new(cx)
                    .color(theme.sidebar.opacity(0.))
                    .foreground(theme.muted)
                    .hover(theme.hover)
                    .active(theme.selected),
            )
            .accessibility_label(crate::locale::text("刷新主机列表", "Refresh hosts"))
            .tooltip(crate::locale::text("刷新主机列表", "Refresh hosts"))
            .on_click(cx.listener(|navigation, _: &ClickEvent, _, cx| navigation.reload(cx))),
    );
    let actions = actions.child(
        Button::new("host-navigation-toggle-groups")
            .compact()
            .ghost()
            .w(px(metrics.action_width))
            .h(px(metrics.control_height))
            .icon(if all_collapsed {
                gpui_kit::assets::IconName::ChevronsUpDown
            } else {
                gpui_kit::assets::IconName::ChevronsDownUp
            })
            .custom(
                ButtonCustomVariant::new(cx)
                    .color(theme.sidebar.opacity(0.))
                    .foreground(theme.muted)
                    .hover(theme.hover)
                    .active(theme.selected),
            )
            .accessibility_label(if all_collapsed {
                crate::locale::text("展开全部分组", "Expand all groups")
            } else {
                crate::locale::text("折叠全部分组", "Collapse all groups")
            })
            .tooltip(if all_collapsed {
                crate::locale::text("展开全部分组", "Expand all groups")
            } else {
                crate::locale::text("折叠全部分组", "Collapse all groups")
            })
            .disabled(group_ids.is_empty())
            .on_click(
                cx.listener(|navigation, _: &ClickEvent, _, cx| navigation.toggle_all_groups(cx)),
            ),
    );
    div()
        .id("host-navigation-header")
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(metrics.header_gap))
        .px(px(metrics.header_padding_x))
        .pt(px(metrics.header_padding_y))
        .pb(px(metrics.header_padding_y - 2.))
        .child(search)
        .child(actions)
}

/// 无搜索时保留完整分组树（含空组）；搜索时仅保留命中组名或仍有命中条目的组，并在每组内统一排序两类主机。
/// 未分组的远端主机与本地主机直接挂在目录根层，不生成额外的“未分组”目录行。
/// Window 只用于稳定行焦点，不把键盘身份混入业务导航状态。
/// @author kongweiguang
fn render_tree_groups(
    navigation: &mut HostNavigation,
    filtered_items: (&[ManagedHost], &[VersionedProfile], &[PluginHost]),
    theme: ThemeTokens,
    metrics: HostNavigationLayoutMetrics,
    window: &mut Window,
    cx: &mut Context<HostNavigation>,
    mut tree: gpui_kit::Stateful<gpui_kit::Div>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let (filtered, filtered_profiles, filtered_plugins) = filtered_items;
    // 单次 O(N) 按组归桶，消除原先每个分组重复全表扫描导致的 O(G * N) 卡顿。
    let group_index: HashMap<&str, usize> = navigation
        .groups
        .iter()
        .enumerate()
        .map(|(idx, group)| (group.id.as_str(), idx))
        .collect();
    let group_count = navigation.groups.len();
    let mut group_hosts: Vec<Vec<ManagedHost>> = vec![Vec::new(); group_count];
    let mut ungrouped_hosts = Vec::new();
    for host in filtered {
        if let Some(&idx) = host.group_id.as_deref().and_then(|id| group_index.get(id)) {
            group_hosts[idx].push(host.clone());
        } else {
            ungrouped_hosts.push(host.clone());
        }
    }
    let mut group_profiles: Vec<Vec<VersionedProfile>> = vec![Vec::new(); group_count];
    let mut ungrouped_profiles = Vec::new();
    for row in filtered_profiles {
        if let Some(&idx) = row
            .profile
            .sidebar_group_id
            .as_deref()
            .and_then(|id| group_index.get(id))
        {
            group_profiles[idx].push(row.clone());
        } else {
            ungrouped_profiles.push(row.clone());
        }
    }
    let mut group_plugins: Vec<Vec<PluginHost>> = vec![Vec::new(); group_count];
    let mut ungrouped_plugins = Vec::new();
    for host in filtered_plugins {
        if let Some(&idx) = host.group_id.as_deref().and_then(|id| group_index.get(id)) {
            group_plugins[idx].push(host.clone());
        } else {
            ungrouped_plugins.push(host.clone());
        }
    }
    // 根据当前滚动视口计算可视区间（含 overscan）；小列表或首帧未测量时全量渲染以保几何精确。
    const VIRTUALIZE_THRESHOLD: usize = 64;
    const OVERSCAN_ROWS: usize = 6;
    let active_scroll = if navigation.search.trim().is_empty() {
        &navigation.host_tree_scroll_handle
    } else {
        &navigation.search_tree_scroll_handle
    };
    let scroll_bounds = active_scroll.bounds();
    let scroll_offset_y = (-active_scroll.offset().y.as_f32()).max(0.0);
    let viewport_h = scroll_bounds.size.height.as_f32();
    let total_entries = filtered.len() + filtered_profiles.len() + filtered_plugins.len();
    let virtualize = total_entries > VIRTUALIZE_THRESHOLD && viewport_h > 1.0;
    let overscan_px = (metrics.row_height + metrics.section_gap) * OVERSCAN_ROWS as f32;
    let view_top = (scroll_offset_y - overscan_px).max(0.0);
    let view_bottom = scroll_offset_y + viewport_h + overscan_px;
    let mut cursor_y = 0.0_f32;
    let row_stride = metrics.row_height + metrics.section_gap;

    let groups_snapshot = navigation.groups.clone();
    for (idx, group) in groups_snapshot.iter().enumerate() {
        let items = group_navigation_items(
            &group_hosts[idx],
            &group_profiles[idx],
            &group_plugins[idx],
            &navigation.pinned_containers,
            navigation.search.as_str(),
        );
        let has_filtered_items = !items.is_empty();
        if !should_render_saved_group_header(
            &group.name,
            navigation.search.as_str(),
            has_filtered_items,
        ) {
            continue;
        }
        let collapsed = navigation.active_collapsed_groups().contains(&group.id);
        let visible_rows = if collapsed { 0 } else { items.len() };
        let section_h = metrics.group_header_height
            + if visible_rows > 0 {
                visible_rows as f32 * row_stride
            } else {
                0.0
            };
        let section_top = cursor_y;
        let section_bottom = section_top + section_h;
        cursor_y = section_bottom + metrics.tree_gap;
        if virtualize && (section_bottom < view_top || section_top > view_bottom) {
            tree = tree.child(div().w_full().h(px(section_h)).flex_shrink_0());
            continue;
        }
        let row_slice = if virtualize && !collapsed && visible_rows > 0 {
            let rows_start_y = section_top + metrics.group_header_height + metrics.section_gap;
            let first = ((view_top - rows_start_y) / row_stride).floor().max(0.0) as usize;
            let last = ((view_bottom - rows_start_y) / row_stride).ceil().max(0.0) as usize;
            Some((first.min(visible_rows), last.min(visible_rows)))
        } else {
            None
        };
        tree = render_host_group(
            navigation,
            HostGroupRenderItems {
                group_id: group.id.clone(),
                label: crate::locale::text(group.name.clone(), group.name.clone()),
                items,
                row_slice,
            },
            theme,
            metrics,
            window,
            cx,
            tree,
        );
    }

    let ungrouped_items = group_navigation_items(
        &ungrouped_hosts,
        &ungrouped_profiles,
        &ungrouped_plugins,
        &navigation.pinned_containers,
        navigation.search.as_str(),
    );
    if !ungrouped_items.is_empty() {
        // 未分组主机直接挂在目录根层，不生成“未分组”目录行：用户未选分组时目标就在最外层，
        // 不会凭空多出一层目录，也不参与分组折叠和分组右键菜单。
        let count = ungrouped_items.len();
        let section_h = count as f32 * metrics.row_height
            + count.saturating_sub(1) as f32 * metrics.section_gap;
        let section_top = cursor_y;
        let section_bottom = section_top + section_h;
        let (first, last) = if virtualize {
            let first = ((view_top - section_top) / row_stride).floor().max(0.0) as usize;
            let last = ((view_bottom - section_top) / row_stride).ceil().max(0.0) as usize;
            (first.min(count), last.min(count))
        } else {
            (0, count)
        };
        let (top_spacer, bottom_spacer) =
            virtualized_row_spacers(first, last, count, row_stride, metrics.section_gap);
        let mut section = div()
            .id("host-navigation-section-ungrouped")
            .w_full()
            .rounded_lg()
            .flex()
            .flex_col()
            .gap(px(metrics.section_gap));
        if virtualize && (section_bottom < view_top || section_top > view_bottom) {
            section = section.child(div().w_full().h(px(section_h)).flex_shrink_0());
        } else {
            if top_spacer > 0.0 {
                section = section.child(div().w_full().h(px(top_spacer)).flex_shrink_0());
            }
            if first < last {
                for item in ungrouped_items
                    .into_iter()
                    .skip(first)
                    .take(last.saturating_sub(first))
                {
                    section = section.child(navigation_item_row(
                        navigation, item, theme, metrics, window, cx,
                    ));
                }
            }
            if bottom_spacer > 0.0 {
                section = section.child(div().w_full().h(px(bottom_spacer)).flex_shrink_0());
            }
        }
        let section = host_drop_target(section, cx.entity().clone(), None, theme);
        tree = tree.child(section);
    }

    let show_root_label = navigation
        .active_host_drag
        .as_ref()
        .is_some_and(|drag| navigation.host_move_target_is_actionable(drag, None, cx.entity_id()));
    let root_drop = div()
        .id("host-navigation-root-drop")
        .w_full()
        .min_h(gpui_kit::rems(2.0))
        .flex_1()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded_lg()
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .when(show_root_label, |target| {
            target
                .aria_label(crate::locale::text("移到未分组", "Move to Ungrouped"))
                .child(crate::locale::text("移到未分组", "Move to Ungrouped"))
        });
    tree = tree.child(host_drop_target(
        root_drop,
        cx.entity().clone(),
        None,
        theme,
    ));
    tree
}

/// 计算带 `flex` `gap` 容器内虚拟化切片的上下占位高度，扣除由 `gap` 自动补齐的一份间距，
/// 保证裁剪后的总高度与全量渲染完全一致，避免滚动时出现 `+2 * section_gap` 抖动。
/// 当切片为空（`first >= last`）时，仅返回单个覆盖全部行的占位高度。
/// @author kongweiguang
fn virtualized_row_spacers(
    first: usize,
    last: usize,
    total: usize,
    row_stride: f32,
    section_gap: f32,
) -> (f32, f32) {
    if total == 0 {
        return (0.0, 0.0);
    }
    if first >= last {
        return ((total as f32 * row_stride - section_gap).max(0.0), 0.0);
    }
    let top = if first > 0 {
        (first as f32 * row_stride - section_gap).max(0.0)
    } else {
        0.0
    };
    let bottom = if last < total {
        (total.saturating_sub(last) as f32 * row_stride - section_gap).max(0.0)
    } else {
        0.0
    };
    (top, bottom)
}

/// 分组行统一由单个按钮承载点击、焦点与 hover，避免 chevron、标题和计数各自形成窄命中区。
/// @author kongweiguang
fn host_group_accessibility_label(
    label: &str,
    count: usize,
    collapsed: bool,
    pinned: bool,
) -> gpui_kit::SharedString {
    let (state_zh, action_zh, state_en, action_en) = if collapsed {
        (
            "已折叠",
            "按 Enter 或空格展开",
            "collapsed",
            "Press Enter or Space to expand",
        )
    } else {
        (
            "已展开",
            "按 Enter 或空格折叠",
            "expanded",
            "Press Enter or Space to collapse",
        )
    };
    if pinned {
        crate::locale::text(
            format!("分组：{label}，已置顶，{count} 项，{state_zh}，{action_zh}"),
            format!("Group: {label}, pinned, {count} items, {state_en}. {action_en}."),
        )
    } else {
        crate::locale::text(
            format!("分组：{label}，{count} 项，{state_zh}，{action_zh}"),
            format!("Group: {label}, {count} items, {state_en}. {action_en}."),
        )
    }
}

/// 将同一分组的显示快照合成参数，避免拆散筛选和树渲染状态。
/// @author kongweiguang
struct HostGroupRenderItems {
    group_id: String,
    label: gpui_kit::SharedString,
    items: Vec<GroupNavigationItem>,
    /// 视口虚拟化裁剪区间 `[first, last)`；`None` 表示全量渲染。
    row_slice: Option<(usize, usize)>,
}

/// 分组 section 和根层留白共用唯一类型化落点；无效目标只结束手势，不向祖先冒泡成未分组。
///
/// @author kongweiguang
fn host_drop_target(
    target: gpui_kit::Stateful<gpui_kit::Div>,
    entity: Entity<HostNavigation>,
    destination: Option<String>,
    theme: ThemeTokens,
) -> gpui_kit::base::ObservedElement<gpui_kit::Stateful<gpui_kit::Div>> {
    let navigation_id = entity.entity_id();
    let highlight_entity = entity.clone();
    let highlight_destination = destination.clone();
    target
        .test_support()
        .border_1()
        .border_color(theme.sidebar.opacity(0.))
        .drag_over::<HostNavigationDrag>(move |style, drag, _, app| {
            if highlight_entity.read(app).host_move_target_is_actionable(
                drag,
                highlight_destination.as_deref(),
                navigation_id,
            ) {
                style.border_color(theme.accent).bg(theme.selected)
            } else {
                style
            }
        })
        .on_drop(move |drag: &HostNavigationDrag, _, app| {
            entity.update(app, |navigation, cx| {
                navigation.stop_host_drag();
                if drag.source_navigation == navigation_id {
                    navigation.request_move_host(
                        drag.host_id.clone(),
                        destination.clone(),
                        drag.revision.clone(),
                        cx,
                    );
                }
                cx.notify();
            });
        })
}

/// 分组标题保持紧凑并使用单一全行按钮，让 chevron、名称和计数共享圆角 hover、点击及键盘焦点。
/// 右键菜单仍捕获稳定组 ID；行内容来自一个已按 order/name 合并的序列，不先分种类渲染。
/// 点击任意行内位置只切换折叠状态，不增加行高或分拆命中区。
/// 子行从同一 Window 获取 keyed focus，重绘或目录选中态更新不会丢失键盘连接入口。
/// 置顶标记与名称同属左侧内容，数量独立靠右并保持单数字的圆形轮廓。
/// @author kongweiguang
fn render_host_group(
    navigation: &mut HostNavigation,
    items: HostGroupRenderItems,
    theme: ThemeTokens,
    metrics: HostNavigationLayoutMetrics,
    window: &mut Window,
    cx: &mut Context<HostNavigation>,
    mut tree: gpui_kit::Stateful<gpui_kit::Div>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let HostGroupRenderItems {
        group_id,
        label,
        items,
        row_slice,
    } = items;
    let count = items.len();
    let collapsed = navigation.active_collapsed_groups().contains(&group_id);
    let saved_group = navigation.groups.iter().find(|group| group.id == group_id);
    let pinned = saved_group.is_some_and(|group| is_group_pinned(group.sort_order));
    let pin_pending = navigation.pending_group_pins.contains(&group_id);
    let group_for_toggle = group_id.clone();
    let header = Button::new(format!("host-navigation-group-{group_id}"))
        .ghost()
        .w_full()
        .h(px(metrics.group_header_height))
        .min_w(px(0.))
        .flex_shrink_0()
        .px_2()
        .flex()
        .items_center()
        .gap_1()
        .rounded_lg()
        .border_1()
        .border_color(theme.sidebar.opacity(0.))
        .bg(theme.sidebar.opacity(0.))
        .text_color(theme.muted)
        .custom(
            ButtonCustomVariant::new(cx)
                .color(theme.sidebar.opacity(0.))
                .foreground(theme.muted)
                .hover(theme.hover)
                .active(theme.selected),
        )
        .child(
            Icon::new(if collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            })
            .size(px(12.))
            .text_color(theme.muted),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .min_w(px(0.))
                        .flex_shrink_1()
                        .truncate()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(label.clone()),
                )
                .when(pinned, |label_row| {
                    // 置顶属于常驻组织属性而非当前选中态，复用中性次级胶囊避免多组置顶在侧栏分散焦点。
                    label_row.child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(3.))
                            .px_1()
                            .rounded_full()
                            .bg(theme.secondary)
                            .text_color(theme.muted)
                            .text_size(theme.text_xs)
                            .child(
                                Icon::new(gpui_kit::assets::IconName::Pin)
                                    .size(px(10.))
                                    .text_color(theme.muted),
                            )
                            .child(crate::locale::text("置顶", "Pinned")),
                    )
                }),
        )
        .child(
            div()
                .min_w(px(22.))
                .h(px(22.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .px_1()
                .rounded_full()
                .bg(theme.secondary)
                .text_center()
                .text_color(theme.muted)
                .text_size(theme.text_xs)
                .child(count.to_string()),
        )
        .accessibility_label(host_group_accessibility_label(
            &label, count, collapsed, pinned,
        ))
        .on_click(cx.listener(move |navigation, _: &ClickEvent, _, cx| {
            navigation.toggle_group(group_for_toggle.clone(), cx)
        }));
    let header = if navigation.recovery.mode != ConfigurationMode::ReadOnlyRecovery
        && saved_group.is_some()
    {
        let entity = cx.entity().clone();
        let menu_group_id = group_id.clone();
        header
            .context_menu(move |menu, _, _| {
                group_context_menu(
                    menu,
                    entity.clone(),
                    menu_group_id.clone(),
                    pinned,
                    pin_pending,
                )
            })
            .into_any_element()
    } else {
        header.into_any_element()
    };
    let mut section = div()
        .id(format!("host-navigation-section-{group_id}"))
        .w_full()
        .rounded_lg()
        .flex()
        .flex_col()
        .gap(px(metrics.section_gap))
        .child(header);
    if !collapsed {
        let total = items.len();
        let row_stride = metrics.row_height + metrics.section_gap;
        let (first, last) = row_slice.unwrap_or((0, total));
        let (top_spacer, bottom_spacer) =
            virtualized_row_spacers(first, last, total, row_stride, metrics.section_gap);
        if top_spacer > 0.0 {
            section = section.child(div().w_full().h(px(top_spacer)).flex_shrink_0());
        }
        if first < last {
            for item in items
                .into_iter()
                .skip(first)
                .take(last.saturating_sub(first))
            {
                // 分组成员缩进一级，根层未分组行保持最左侧，目录层次不依赖分组标题本身。
                section = section.child(div().w_full().pl(px(metrics.child_indent)).child(
                    navigation_item_row(navigation, item, theme, metrics, window, cx),
                ));
            }
        }
        if bottom_spacer > 0.0 {
            section = section.child(div().w_full().h(px(bottom_spacer)).flex_shrink_0());
        }
    }
    let section = host_drop_target(section, cx.entity().clone(), Some(group_id), theme);
    tree = tree.child(section);
    tree
}

/// 目录行按条目种类分派；分组内行与未分组根层行共用同一实现，避免两种树的交互规则分叉。
/// @author kongweiguang
fn navigation_item_row(
    navigation: &mut HostNavigation,
    item: GroupNavigationItem,
    theme: ThemeTokens,
    metrics: HostNavigationLayoutMetrics,
    window: &mut Window,
    cx: &mut Context<HostNavigation>,
) -> gpui_kit::AnyElement {
    match item {
        GroupNavigationItem::LocalHost(profile) => {
            let selected =
                navigation.selected_profile.as_deref() == Some(profile.profile.id.as_str());
            let pending = navigation
                .pending_host_move
                .as_ref()
                .is_some_and(|pending| pending.host_id.as_str() == profile.profile.id);
            let move_blocked = navigation.pending_host_move.is_some();
            local_profile_row(
                *profile,
                LocalProfileRowState {
                    selected,
                    readonly: navigation.recovery.mode == ConfigurationMode::ReadOnlyRecovery,
                    pending,
                    move_blocked,
                    catalog_available: !navigation.loading && navigation.status.is_none(),
                },
                theme,
                metrics,
                window,
                cx,
            )
            .into_any_element()
        }
        GroupNavigationItem::RemoteHost(host) => {
            host_row(navigation, *host, theme, metrics, window, cx).into_any_element()
        }
        GroupNavigationItem::PluginHost(host) => {
            plugin_host_row(navigation, *host, theme, metrics, window, cx).into_any_element()
        }
        GroupNavigationItem::PinnedContainer(container) => {
            pinned_container_row(navigation, *container, theme, metrics, window, cx)
                .into_any_element()
        }
    }
}

/// 主机行用填充表达选择，鼠标焦点不绘制外圈；键盘导航使用内侧边线显示焦点。
/// 这里不能设置 hover/active：Kit render 会在同一底层 Div 安装它们，重复安装会触发 GPUI 启动断言。
/// @author kongweiguang
fn navigation_row_button(
    id: impl Into<gpui_kit::ElementId>,
    selected: bool,
    theme: ThemeTokens,
    metrics: HostNavigationLayoutMetrics,
) -> Button {
    Button::new(id)
        .ghost()
        .focus_ring(false)
        .focus_visible(|style| style.border_color(theme.accent))
        .w_full()
        .h(px(metrics.row_height))
        .px(px(metrics.row_padding_x))
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(metrics.row_gap))
        .rounded_lg()
        .border_1()
        .border_color(theme.sidebar.opacity(0.))
        .bg(if selected {
            theme.selected
        } else {
            theme.sidebar.opacity(0.)
        })
        .text_color(theme.foreground)
}

/// 导航行统一的选中/悬停按钮色变体，避免多类主机行各自复制同一配置。
/// @author kongweiguang
fn navigation_row_variant(
    selected: bool,
    theme: ThemeTokens,
    cx: &mut Context<HostNavigation>,
) -> ButtonCustomVariant {
    ButtonCustomVariant::new(cx)
        .color(if selected {
            theme.selected
        } else {
            theme.sidebar.opacity(0.)
        })
        .foreground(theme.foreground)
        .hover(if selected {
            theme.selected
        } else {
            theme.hover
        })
        .active(theme.selected)
}

/// 导航行统一双行文字栈（标题 + 截断副标题），保持本地/远端/插件/容器行基线对齐。
/// @author kongweiguang
fn navigation_row_text_stack(
    title: impl Into<gpui_kit::SharedString>,
    subtitle: impl Into<gpui_kit::SharedString>,
    title_medium: bool,
    subtitle_color: gpui_kit::Hsla,
    theme: ThemeTokens,
) -> gpui_kit::Div {
    div()
        .flex_1()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .items_start()
        .gap(px(1.))
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .truncate()
                .text_size(theme.text_sm)
                .when(title_medium, |el| {
                    el.font_weight(gpui_kit::FontWeight::MEDIUM)
                })
                .text_color(theme.foreground)
                .child(title.into()),
        )
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .truncate()
                .text_size(theme.text_xs)
                .text_color(subtitle_color)
                .child(subtitle.into()),
        )
}

/// 导航行右侧固定宽度忙态指示槽，避免刷新/移动时文字左右抖动。
/// @author kongweiguang
fn navigation_row_pending_slot(pending: bool, theme: ThemeTokens) -> gpui_kit::Div {
    div()
        .w_4()
        .flex_shrink_0()
        .flex()
        .justify_center()
        .when(pending, |slot| {
            slot.child(Spinner::new().small().color(theme.muted))
        })
}

/// 本地主机的副标题只保留 shell 名：终端图标与分组已说明“本地”，
/// 重复“本地主机”只会挤占名称宽度。显式 shell 路径取文件名，未指定时显示默认，
/// 让本地行与远端行的地址副标题保持同样的两行节奏。
///
/// @author kongweiguang
fn local_shell_label(shell: &str) -> gpui_kit::SharedString {
    let shell = shell.trim();
    let stem = std::path::Path::new(shell)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty());
    match stem {
        Some(stem) => {
            let name = stem.to_owned();
            crate::locale::text(name.clone(), name)
        }
        None => crate::locale::text("默认 shell", "Default shell"),
    }
}

/// 本地行的选择、只读、移动和目录门禁合并传递，避免渲染函数因布尔参数过多失焦。
///
/// @author kongweiguang
#[derive(Clone, Copy)]
struct LocalProfileRowState {
    selected: bool,
    readonly: bool,
    pending: bool,
    move_blocked: bool,
    catalog_available: bool,
}

/// 本地主机鼠标单击选择、双击或键盘确认打开；右键只展示菜单，避免浏览菜单便建立会话。
/// Kit 按钮默认不在鼠标点击时聚焦，因此显式绑定稳定行焦点，支持先单击再按 Enter。
/// 同组新建从目录快照解析有效组；已丢失的组引用与树根层的无分组呈现一致。
/// @author kongweiguang
fn local_profile_row(
    row: VersionedProfile,
    state: LocalProfileRowState,
    theme: ThemeTokens,
    metrics: HostNavigationLayoutMetrics,
    window: &mut Window,
    cx: &mut Context<HostNavigation>,
) -> impl IntoElement + 'static {
    let LocalProfileRowState {
        selected,
        readonly,
        pending,
        move_blocked,
        catalog_available,
    } = state;
    let id = row.profile.id.clone();
    let dom_id = id.clone();
    let focus_handle = window
        .use_keyed_state(
            format!("host-navigation-profile-focus-{dom_id}"),
            cx,
            |_, cx| cx.focus_handle(),
        )
        .read(cx)
        .clone();
    let name = row.profile.name.clone();
    let accessible_name = name.clone();
    let shell = row.profile.shell.clone();
    let group_id = row.profile.sidebar_group_id.clone();
    let entity = cx.entity().clone();
    let click_id = id.clone();
    let move_host_id = HostId::parse(&id).ok();
    let move_revision = row.revision.clone();
    let drag = move_host_id.clone().map(|host_id| HostNavigationDrag {
        source_navigation: cx.entity_id(),
        host_id,
        revision: move_revision.clone(),
    });
    let can_drag = !readonly && !move_blocked && catalog_available && drag.is_some();
    let drag_entity = cx.entity().clone();
    let preview_title: gpui_kit::SharedString = name.clone().into();
    let row = navigation_row_button(
        format!("host-navigation-profile-{dom_id}"),
        selected,
        theme,
        metrics,
    )
    .track_focus(&focus_handle)
    .child(
        host_row_icon_container(selected, true, theme, metrics)
            .child(host_icon(HostIconKind::Local).size(theme.metrics.icon_size)),
    )
    .child(navigation_row_text_stack(
        name,
        local_shell_label(&shell),
        true,
        theme.muted,
        theme,
    ))
    .child(navigation_row_pending_slot(pending, theme))
    .accessibility_label({
        let label = local_host_accessibility_label(&accessible_name);
        if can_drag {
            crate::locale::text(
                format!("{label}，可拖动到分组"),
                format!("{label}; drag to a group"),
            )
        } else {
            label
        }
    })
    .on_click(
        cx.listener(move |navigation, event: &ClickEvent, window, cx| {
            if is_open_gesture(event) {
                navigation.request_local_profile(click_id.clone(), cx);
            } else if event.click_count() == 1 {
                window.focus(&focus_handle, cx);
                navigation.select_local_profile(click_id.clone(), cx);
            }
        }),
    )
    .context_menu(move |menu, window, cx| {
        let open_entity = entity.clone();
        let open_id = id.clone();
        let mut menu = menu.item(
            PopupMenuItem::new(crate::locale::text("打开本地主机", "Open local host"))
                .icon(local_host_icon_name())
                .on_click(move |_, _, app| {
                    open_entity.update(app, |navigation, cx| {
                        navigation.request_local_profile(open_id.clone(), cx)
                    });
                }),
        );
        if !readonly {
            let create_entity = entity.clone();
            let create_group =
                effective_navigation_group(group_id.as_deref(), &entity.read(cx).groups);
            menu = menu.separator().item(
                PopupMenuItem::new(crate::locale::text(
                    "添加同组连接…",
                    "Add connection to this group…",
                ))
                .icon(gpui_kit::assets::IconName::FolderPlus)
                .on_click(move |_, _, app| {
                    create_entity.update(app, |navigation, cx| {
                        navigation.request_create_host(create_group.clone(), true, cx);
                    });
                }),
            );
            let edit_entity = entity.clone();
            let edit_id = id.clone();
            menu = menu.separator().item(
                PopupMenuItem::new(crate::locale::text("编辑…", "Edit…")).on_click(
                    move |_, _, app| {
                        edit_entity.update(app, |navigation, cx| {
                            navigation.request_local_profile_action(
                                edit_id.clone(),
                                LocalProfileAction::Edit,
                                cx,
                            )
                        });
                    },
                ),
            );
            let copy_entity = entity.clone();
            let copy_id = id.clone();
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text(
                    "复制本地主机…",
                    "Duplicate local host…",
                ))
                .on_click(move |_, _, app| {
                    copy_entity.update(app, |navigation, cx| {
                        navigation.request_local_profile_action(
                            copy_id.clone(),
                            LocalProfileAction::Copy,
                            cx,
                        )
                    });
                }),
            );
            if let Some(host_id) = move_host_id.clone() {
                menu = append_host_move_menu(
                    menu,
                    entity.clone(),
                    host_id,
                    move_revision.clone(),
                    window,
                    cx,
                );
            }
            let delete_entity = entity.clone();
            let delete_id = id.clone();
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text("删除本地主机…", "Delete local host…"))
                    .danger()
                    .on_click(move |_, _, app| {
                        delete_entity.update(app, |navigation, cx| {
                            navigation.request_local_profile_action(
                                delete_id.clone(),
                                LocalProfileAction::Delete,
                                cx,
                            )
                        });
                    }),
            );
        }
        menu
    });
    if can_drag && let Some(drag) = drag {
        div()
            .id(format!("host-navigation-profile-drag-{dom_id}"))
            .w_full()
            .on_drag(drag, move |drag, cursor_offset, window, app| {
                drag_entity.update(app, |navigation, cx| {
                    navigation.begin_host_drag(drag.clone(), window, cx);
                });
                app.new(|_| HostDragPreview {
                    title: preview_title.clone(),
                    icon: host_icon(HostIconKind::Local),
                    cursor_offset,
                })
            })
            .child(row)
            .into_any_element()
    } else {
        row.into_any_element()
    }
}

/// 插件行保留稳定焦点和分组移动能力，缺失运行提供方时仍展示原记录且不发出打开意图。
/// @author kongweiguang
fn plugin_host_row(
    navigation: &mut HostNavigation,
    host: PluginHost,
    theme: ThemeTokens,
    metrics: HostNavigationLayoutMetrics,
    window: &mut Window,
    cx: &mut Context<HostNavigation>,
) -> impl IntoElement + 'static {
    let host_id = host.id.clone();
    let dom_id = host_id.as_str().to_owned();
    let focus_handle = window
        .use_keyed_state(
            format!("host-navigation-plugin-focus-{dom_id}"),
            cx,
            |_, cx| cx.focus_handle(),
        )
        .read(cx)
        .clone();
    let selected = navigation.selected_host.as_ref() == Some(&host_id);
    let plugin_enabled = navigation.hosts.plugin_host_enabled(&host);
    let runnable = host.is_runnable();
    let openable = runnable && plugin_enabled;
    let readonly = navigation.recovery.mode == ConfigurationMode::ReadOnlyRecovery;
    let editable = host.is_available() && !readonly;
    let can_drag = !readonly
        && navigation.pending_host_move.is_none()
        && !navigation.loading
        && navigation.status.is_none();
    let pending = navigation
        .pending_host_move
        .as_ref()
        .is_some_and(|pending| pending.host_id == host_id);
    let subtitle = if !plugin_enabled {
        crate::locale::text("插件已禁用", "Plugin disabled")
    } else if !host.is_available() {
        crate::locale::text("插件配置不可用", "Plugin configuration unavailable")
    } else if !runnable {
        crate::locale::text("插件运行提供方不可用", "Plugin runtime unavailable")
    } else {
        crate::locale::text(host.type_id.clone(), host.type_id.clone())
    };
    let name = host.name.clone();
    let click_id = host_id.clone();
    let menu_id = host_id.clone();
    let menu_entity = cx.entity().clone();
    let move_revision = host.revision.clone();
    let drag = HostNavigationDrag {
        source_navigation: cx.entity_id(),
        host_id,
        revision: host.revision,
    };
    let drag_entity = cx.entity().clone();
    let preview_title: gpui_kit::SharedString = name.clone().into();
    let row = navigation_row_button(
        format!("host-navigation-plugin-{dom_id}"),
        selected,
        theme,
        metrics,
    )
    .track_focus(&focus_handle)
    .min_w(px(0.))
    .custom(navigation_row_variant(selected, theme, cx))
    .child(
        host_row_icon_container(selected, openable, theme, metrics)
            .child(host_icon(HostIconKind::Plugin).size(theme.metrics.icon_size)),
    )
    .child(navigation_row_text_stack(
        name.clone(),
        subtitle,
        true,
        theme.muted,
        theme,
    ))
    .child(navigation_row_pending_slot(pending, theme))
    .accessibility_label(if openable {
        crate::locale::text(
            format!("{name}，单击选择，双击或按 Enter 打开"),
            format!("{name}; click to select, double-click or press Enter to open"),
        )
    } else if !plugin_enabled {
        crate::locale::text(
            format!("{name}，插件已禁用，可查看或编辑配置"),
            format!("{name}; plugin disabled; configuration can still be viewed or edited"),
        )
    } else {
        crate::locale::text(
            format!("{name}，插件主机不可用"),
            format!("{name}; plugin host unavailable"),
        )
    })
    .on_click(
        cx.listener(move |navigation, event: &ClickEvent, window, cx| {
            if is_open_gesture(event) {
                navigation.request_plugin_host_open(click_id.clone(), cx);
            } else if event.click_count() == 1 {
                window.focus(&focus_handle, cx);
                navigation.select_plugin_host(click_id.clone(), cx);
            }
        }),
    )
    .context_menu(move |mut menu, window, cx| {
        if openable {
            let open_entity = menu_entity.clone();
            let open_id = menu_id.clone();
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text("打开", "Open"))
                    .icon(plugin_host_icon_name())
                    .on_click(move |_, _, app| {
                        open_entity.update(app, |navigation, cx| {
                            navigation.request_plugin_host_open(open_id.clone(), cx)
                        });
                    }),
            );
        }
        if editable {
            let edit_entity = menu_entity.clone();
            let edit_id = menu_id.clone();
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text("编辑", "Edit")).on_click(
                    move |_, _, app| {
                        edit_entity.update(app, |_, cx| {
                            cx.emit(HostNavigationEvent::PluginHostEditRequested {
                                host_id: edit_id.clone(),
                            });
                        });
                    },
                ),
            );
        }
        if !readonly {
            menu = append_host_move_menu(
                menu,
                menu_entity.clone(),
                menu_id.clone(),
                move_revision.clone(),
                window,
                cx,
            );
        }
        menu
    });
    if can_drag {
        div()
            .id(format!("host-navigation-plugin-drag-{dom_id}"))
            .w_full()
            .on_drag(drag, move |drag, cursor_offset, window, app| {
                drag_entity.update(app, |navigation, cx| {
                    navigation.begin_host_drag(drag.clone(), window, cx);
                });
                app.new(|_| HostDragPreview {
                    title: preview_title.clone(),
                    icon: host_icon(HostIconKind::Plugin),
                    cursor_offset,
                })
            })
            .child(row)
            .into_any_element()
    } else {
        row.into_any_element()
    }
}

/// 远端和本地主机复用同一移动菜单；条目冻结打开菜单时的 revision，提交时再次校验。
///
/// @author kongweiguang
fn append_host_move_menu(
    menu: PopupMenu,
    entity: Entity<HostNavigation>,
    host_id: HostId,
    revision: ConfigRevision,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let navigation = entity.read(cx);
    let current_group = navigation
        .host_move_snapshot(&host_id)
        .and_then(|snapshot| snapshot.group_id)
        .and_then(|group| effective_navigation_group(Some(group), &navigation.groups));
    if current_group.is_none() && navigation.groups.is_empty() {
        return menu;
    }
    let groups = navigation.groups.clone();
    let blocked = navigation.pending_host_move.is_some();
    menu.separator().submenu(
        crate::locale::text("移动到分组", "Move to group"),
        window,
        cx,
        move |mut submenu, _, _| {
            if current_group.is_some() {
                let entity = entity.clone();
                let id = host_id.clone();
                let revision = revision.clone();
                submenu = submenu.item(
                    PopupMenuItem::new(crate::locale::text("未分组", "Ungrouped"))
                        .disabled(blocked)
                        .on_click(move |_, _, app| {
                            entity.update(app, |navigation, cx| {
                                navigation.request_move_host(id.clone(), None, revision.clone(), cx)
                            });
                        }),
                );
            }
            for group in &groups {
                if current_group.as_deref() == Some(group.id.as_str()) {
                    continue;
                }
                let entity = entity.clone();
                let id = host_id.clone();
                let destination = group.id.clone();
                let revision = revision.clone();
                submenu = submenu.item(
                    PopupMenuItem::new(group.name.clone())
                        .disabled(blocked)
                        .on_click(move |_, _, app| {
                            entity.update(app, |navigation, cx| {
                                navigation.request_move_host(
                                    id.clone(),
                                    Some(destination.clone()),
                                    revision.clone(),
                                    cx,
                                )
                            });
                        }),
                );
            }
            submenu
        },
    )
}

/// 分组右键只保留分组 CRUD 动作；目录浏览由左侧导航承载，重命名和删除按稳定 group ID 路由。
/// @author kongweiguang
fn group_context_menu(
    menu: PopupMenu,
    entity: gpui_kit::Entity<HostNavigation>,
    group_id: String,
    pinned: bool,
    pin_pending: bool,
) -> PopupMenu {
    let create_entity = entity.clone();
    let create_id = group_id.clone();
    let menu = menu.item(
        PopupMenuItem::new(crate::locale::text(
            "新建主机到此分组…",
            "New host in this group…",
        ))
        .icon(gpui_kit::assets::IconName::Plus)
        .on_click(move |_, _, app| {
            create_entity.update(app, |navigation, cx| {
                navigation.request_group_action(create_id.clone(), GroupAction::CreateHost, cx)
            });
        }),
    );
    let profile_entity = entity.clone();
    let profile_group_id = group_id.clone();
    let menu = menu.item(
        PopupMenuItem::new(crate::locale::text(
            "新建本地主机到此分组…",
            "New local host in this group…",
        ))
        .icon(local_host_icon_name())
        .on_click(move |_, _, app| {
            profile_entity.update(app, |navigation, cx| {
                navigation.request_create_local_profile(Some(profile_group_id.clone()), cx)
            });
        }),
    );
    let rename_entity = entity.clone();
    let rename_id = group_id.clone();
    let menu = menu.separator().item(
        PopupMenuItem::new(crate::locale::text("重命名分组", "Rename group"))
            .icon(gpui_kit::assets::IconName::Pencil)
            .on_click(move |_, _, app| {
                rename_entity.update(app, |navigation, cx| {
                    navigation.request_group_action(rename_id.clone(), GroupAction::Rename, cx)
                });
            }),
    );
    let pin_entity = entity.clone();
    let pin_id = group_id.clone();
    let pin_item = PopupMenuItem::new(if pinned {
        crate::locale::text("取消置顶", "Unpin group")
    } else {
        crate::locale::text("置顶分组", "Pin group")
    })
    .icon(if pinned {
        gpui_kit::assets::IconName::PinOff
    } else {
        gpui_kit::assets::IconName::Pin
    })
    .disabled(pin_pending)
    .on_click(move |_, _, app| {
        pin_entity.update(app, |navigation, cx| {
            navigation.request_group_pin(pin_id.clone(), !pinned, cx)
        });
    });
    let menu = menu.item(pin_item);
    let delete_entity = entity.clone();
    let delete_id = group_id;
    menu.item(
        PopupMenuItem::new(crate::locale::text("删除分组…", "Delete group…"))
            .danger()
            .icon(gpui_kit::assets::IconName::Trash)
            .on_click(move |_, _, app| {
                delete_entity.update(app, |navigation, cx| {
                    navigation.request_group_action(delete_id.clone(), GroupAction::Delete, cx)
                });
            }),
    )
    .separator()
    .item({
        let new_group_entity = entity.clone();
        PopupMenuItem::new(crate::locale::text("新建分组…", "New group…"))
            .icon(gpui_kit::assets::IconName::FolderPlus)
            .on_click(move |_, _, app| {
                new_group_entity.update(app, |_, cx| {
                    // 新分组没有所属组 ID，Root 只路由到共享分组编辑器。
                    cx.emit(HostNavigationEvent::CreateGroupRequested);
                });
            })
    })
}

/// 固定容器沿用主机行密度并缩进到 SSH 父行下，选择和打开通过稳定 pin ID 分开发出。
/// 鼠标选择保留在同一行的键盘焦点，不能让 Enter 落入此前活动终端。
/// 详情与打开终端使用不同事件，让管理操作绑定已固定的宿主、运行时和容器。
/// @author kongweiguang
fn pinned_container_row(
    navigation: &mut HostNavigation,
    container: WorkspacePinnedContainer,
    theme: ThemeTokens,
    metrics: HostNavigationLayoutMetrics,
    window: &mut Window,
    cx: &mut Context<HostNavigation>,
) -> impl IntoElement + 'static {
    let stable_id = container.stable_id();
    let focus_handle = window
        .use_keyed_state(
            format!("host-navigation-container-focus-{stable_id}"),
            cx,
            |_, cx| cx.focus_handle(),
        )
        .read(cx)
        .clone();
    let name = container.name.clone();
    let description = container.description.clone();
    let selected = navigation.selected_machine_id.as_deref() == Some(stable_id.as_str());
    // 固定容器的文件操作经 SSH 执行；SSH 禁用时该动作必然失败，直接从菜单隐藏，
    // 避免可点击的错误入口。containers 单元不在此模块可见，保留 Root 集中防御。
    let ssh_enabled = navigation.hosts.protocol_enabled(RemoteProtocol::Ssh);
    let click_id = stable_id.clone();
    let keyboard_id = stable_id.clone();
    let open_entity = cx.entity().clone();
    let open_id = stable_id.clone();
    let remove_entity = cx.entity().clone();
    let remove_id = stable_id.clone();
    let details_entity = cx.entity().clone();
    let details_id = stable_id.clone();
    let files_entity = cx.entity().clone();
    let files_id = stable_id.clone();
    let row = navigation_row_button(
        format!("host-navigation-container-{stable_id}"),
        selected,
        theme,
        metrics,
    )
    .track_focus(&focus_handle)
    .child(
        host_row_icon_container(selected, true, theme, metrics)
            .child(Icon::new(gpui_kit::assets::IconName::Box).size(theme.metrics.icon_size)),
    )
    .child(navigation_row_text_stack(
        name.clone(),
        description,
        false,
        theme.subtle,
        theme,
    ))
    .accessibility_label(crate::locale::text(
        format!("容器：{name}，单击选择，按 Enter 或双击打开终端"),
        format!(
            "Container: {name}; click to select, press Enter or double-click to open a terminal"
        ),
    ))
    .on_click(
        cx.listener(move |navigation, event: &ClickEvent, window, cx| {
            if is_open_gesture(event) {
                navigation.request_open_pinned_container(click_id.clone(), cx);
            } else if event.click_count() == 1 {
                window.focus(&focus_handle, cx);
                navigation.select_pinned_container(click_id.clone(), cx);
            }
        }),
    )
    .on_key_down(
        cx.listener(move |navigation, event: &KeyDownEvent, window, cx| {
            if event.keystroke.key.eq_ignore_ascii_case("enter")
                && !event.keystroke.modifiers.modified()
            {
                window.prevent_default();
                cx.stop_propagation();
                navigation.request_open_pinned_container(keyboard_id.clone(), cx);
            }
        }),
    )
    .context_menu(move |menu, _, _| {
        let open_entity = open_entity.clone();
        let open_id = open_id.clone();
        let remove_entity = remove_entity.clone();
        let remove_id = remove_id.clone();
        let details_entity = details_entity.clone();
        let details_id = details_id.clone();
        let files_entity = files_entity.clone();
        let files_id = files_id.clone();
        let menu = menu.item(
            PopupMenuItem::new(crate::locale::text(
                "打开容器终端",
                "Open container terminal",
            ))
            .icon(IconName::SquareTerminal)
            .on_click(move |_, _, app| {
                open_entity.update(app, |navigation, cx| {
                    navigation.request_open_pinned_container(open_id.clone(), cx)
                });
            }),
        );
        let menu = menu.item(
            PopupMenuItem::new(crate::locale::text("查看容器详情", "Container details"))
                .icon(gpui_kit::assets::IconName::Info)
                .on_click(move |_, _, app| {
                    details_entity.update(app, |navigation, cx| {
                        navigation.request_pinned_container_details(details_id.clone(), cx);
                    });
                }),
        );
        let menu = if ssh_enabled {
            menu.item(
                PopupMenuItem::new(crate::locale::text("打开文件", "Open files"))
                    .icon(gpui_kit::assets::IconName::FolderOpen)
                    .on_click(move |_, _, app| {
                        files_entity.update(app, |navigation, cx| {
                            navigation.request_pinned_container_files(files_id.clone(), cx);
                        });
                    }),
            )
        } else {
            menu
        };
        menu.separator().item(
            PopupMenuItem::new(crate::locale::text("从侧栏移除", "Remove from sidebar"))
                .danger()
                .icon(gpui_kit::assets::IconName::Trash)
                .on_click(move |_, _, app| {
                    remove_entity.update(app, |navigation, cx| {
                        navigation.request_remove_pinned_container(remove_id.clone(), cx)
                    });
                }),
        )
    });

    div().w_full().pl_4().child(row)
}

/// 整行一次性构造连接行；右键按协议提供连接、文件与配置动作，始终绑定此行主机。
/// 外层按钮占满可用宽度，选中与悬停色沿用主题令牌，协议动作仍绑定稳定 HostId。
/// 键盘确认与鼠标双击共享明确连接意图，鼠标单击只更新目录选中态。
/// 行焦点按 HostId 保持，点击后的 Enter 不依赖 Kit 默认禁止的鼠标聚焦行为。
/// 状态点依附图标绘制，未打开会话用中性色，不占用名称或右侧列宽。
/// @author kongweiguang
fn host_row(
    navigation: &mut HostNavigation,
    host: ManagedHost,
    theme: ThemeTokens,
    metrics: HostNavigationLayoutMetrics,
    window: &mut Window,
    cx: &mut Context<HostNavigation>,
) -> impl IntoElement + 'static {
    let host_id = host.id.clone();
    let dom_id = host_id.as_str().to_owned();
    let focus_handle = window
        .use_keyed_state(
            format!("host-navigation-host-focus-{dom_id}"),
            cx,
            |_, cx| cx.focus_handle(),
        )
        .read(cx)
        .clone();
    let protocol = host.protocol;
    // 插件启停只影响可用动作；行、名称和端点继续完整列出，配置仍可查看和编辑。
    let protocol_enabled = navigation.hosts.protocol_enabled(protocol);
    let sftp_enabled = navigation.hosts.protocol_enabled(RemoteProtocol::Sftp);
    let ssh_enabled = navigation.hosts.protocol_enabled(RemoteProtocol::Ssh);
    // SSH 主机打开文件/新传输标签仍复用 SSH 连接单元，SFTP 单元单独启用不足以放行。
    let sftp_action_enabled = sftp_enabled && (protocol != RemoteProtocol::Ssh || protocol_enabled);
    let base_actions = host_context_menu_actions(&host);
    let menu_actions = HostContextMenuActions {
        show_primary: protocol_enabled
            && base_actions.show_primary
            && (protocol != RemoteProtocol::Sftp || sftp_enabled),
        show_open_files: base_actions.show_open_files && sftp_action_enabled,
        show_transfer_tab: base_actions.show_transfer_tab && sftp_action_enabled,
    };
    let can_copy_network_address =
        protocol != RemoteProtocol::Serial && !host.endpoint.host.trim().is_empty();
    let endpoint = if protocol_enabled {
        host_endpoint_label(&host)
    } else {
        crate::locale::text(
            format!(
                "{} · {} 已禁用",
                host_endpoint_label(&host),
                host_protocol_label(protocol)
            ),
            format!(
                "{} · {} disabled",
                host_endpoint_label(&host),
                host_protocol_label(protocol)
            ),
        )
    };
    let name = host.name.clone();
    let selected = navigation.selected_host.as_ref() == Some(&host_id);
    let pending = navigation
        .pending_host_move
        .as_ref()
        .is_some_and(|pending| pending.host_id == host_id);
    let session_status = navigation.session_projection.get(&host_id).copied();
    let readonly = navigation.recovery.mode == ConfigurationMode::ReadOnlyRecovery;
    let groups = navigation.groups.clone();
    let current_group = effective_navigation_group(host.group_id.as_deref(), &groups);
    let click_id = host_id.clone();
    let menu_entity = cx.entity().clone();
    let menu_id = host_id.clone();
    let open_label = if !protocol_enabled {
        crate::locale::text(
            format!("{} 已禁用", host_protocol_label(protocol)),
            format!("{} disabled", host_protocol_label(protocol)),
        )
    } else if menu_actions.show_primary {
        host_primary_action_label(protocol)
    } else {
        crate::locale::text("SFTP 已禁用", "SFTP is disabled")
    };
    let menu_open_label = open_label.clone();
    let primary_action = primary_host_action(protocol);
    let rdp_alternate =
        (protocol == RemoteProtocol::Rdp).then_some(match host.rdp_display.client_mode {
            RdpClientMode::Embedded => RdpClientMode::External,
            RdpClientMode::External => RdpClientMode::Embedded,
        });
    let menu_group_id = current_group.clone();
    let can_drag = !readonly
        && navigation.pending_host_move.is_none()
        && !navigation.loading
        && navigation.status.is_none();
    let drag = HostNavigationDrag {
        source_navigation: cx.entity_id(),
        host_id: host_id.clone(),
        revision: host.revision.clone(),
    };
    let drag_entity = cx.entity().clone();
    let preview_title: gpui_kit::SharedString = name.clone().into();

    let row = navigation_row_button(
        format!("host-navigation-host-{dom_id}"),
        selected,
        theme,
        metrics,
    )
    .track_focus(&focus_handle)
    .min_w(px(0.))
    .custom(navigation_row_variant(selected, theme, cx))
    .child(
        host_row_icon_container(selected, protocol_enabled, theme, metrics)
            .relative()
            .child(host_icon(HostIconKind::Remote(protocol)).size(theme.metrics.icon_size))
            .child(session_status_dot(session_status, selected, theme)),
    )
    .child(navigation_row_text_stack(
        name.clone(),
        endpoint,
        true,
        if protocol_enabled {
            theme.subtle
        } else {
            theme.muted
        },
        theme,
    ))
    .child(navigation_row_pending_slot(pending, theme))
    .accessibility_label({
        let label = if !protocol_enabled {
            crate::locale::text(
                format!(
                    "{name}，{} 已禁用，可查看或编辑配置",
                    host_protocol_label(protocol)
                ),
                format!(
                    "{name}; {} is disabled; configuration can still be viewed or edited",
                    host_protocol_label(protocol)
                ),
            )
        } else if menu_actions.show_primary {
            crate::locale::text(
                format!("{name}，单击选择，双击或按 Enter {open_label}"),
                format!("{name}; click to select, double-click or press Enter to {open_label}"),
            )
        } else {
            crate::locale::text(
                format!("{name}，SFTP 已禁用"),
                format!("{name}; SFTP is disabled"),
            )
        };
        if can_drag {
            crate::locale::text(
                format!("{label}，可拖动到分组"),
                format!("{label}; drag to a group"),
            )
        } else {
            label
        }
    })
    .tooltip(session_status_label(session_status))
    .on_click(
        cx.listener(move |navigation, event: &ClickEvent, window, cx| {
            if is_open_gesture(event) {
                navigation.request_connect(click_id.clone(), cx);
            } else if event.click_count() == 1 {
                window.focus(&focus_handle, cx);
                navigation.select_host(click_id.clone(), cx);
            }
        }),
    )
    .context_menu(move |menu, window, cx| {
        let mut menu = menu;
        if menu_actions.show_primary {
            let action_entity = menu_entity.clone();
            let action_id = menu_id.clone();
            let action_label = menu_open_label.clone();
            menu = menu.item(
                PopupMenuItem::new(action_label)
                    .icon(remote_protocol_icon_name(protocol))
                    .on_click(move |_, _, app| {
                        action_entity.update(app, |navigation, cx| match primary_action {
                            HostPrimaryAction::Connect => {
                                navigation.request_connect(action_id.clone(), cx)
                            }
                            HostPrimaryAction::OpenSftp => {
                                navigation.request_open_sftp(action_id.clone(), cx)
                            }
                        });
                    }),
            );
        }
        if menu_actions.show_primary
            && let Some(mode) = rdp_alternate
        {
            let action_entity = menu_entity.clone();
            let action_id = menu_id.clone();
            let label = match mode {
                RdpClientMode::External => {
                    crate::locale::text("使用外部客户端打开", "Open with external client")
                }
                RdpClientMode::Embedded => {
                    crate::locale::text("使用内置客户端打开", "Open with built-in client")
                }
            };
            let icon = match mode {
                RdpClientMode::External => gpui_kit::assets::IconName::ExternalLink,
                RdpClientMode::Embedded => remote_protocol_icon_name(RemoteProtocol::Rdp),
            };
            menu = menu.item(
                PopupMenuItem::new(label)
                    .icon(icon)
                    .on_click(move |_, _, app| {
                        action_entity.update(app, |navigation, cx| {
                            navigation.request_rdp_client_override(action_id.clone(), mode, cx);
                        });
                    }),
            );
        }
        if menu_actions.show_open_files {
            let files_entity = menu_entity.clone();
            let files_id = menu_id.clone();
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text("打开文件", "Open files"))
                    .icon(gpui_kit::assets::IconName::FolderOpen)
                    .on_click(move |_, _, app| {
                        files_entity.update(app, |navigation, cx| {
                            navigation.request_open_sftp(files_id.clone(), cx)
                        });
                    }),
            );
        }
        if menu_actions.show_transfer_tab {
            menu = menu.separator();
            let transfer_entity = menu_entity.clone();
            let transfer_id = menu_id.clone();
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text("新建传输标签", "New transfer tab"))
                    .icon(gpui_kit::assets::IconName::ArrowLeftRight)
                    .on_click(move |_, _, app| {
                        transfer_entity.update(app, |navigation, cx| {
                            navigation.request_create_sftp_transfer_tab(transfer_id.clone(), cx)
                        });
                    }),
            );
        }
        if !readonly {
            let group_entity = menu_entity.clone();
            let group_id = menu_group_id.clone();
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text(
                    "添加同组连接…",
                    "Add connection to this group…",
                ))
                .icon(gpui_kit::assets::IconName::FolderPlus)
                .on_click(move |_, _, app| {
                    group_entity.update(app, |navigation, cx| {
                        navigation.request_create_host(group_id.clone(), true, cx)
                    });
                }),
            );
        }
        if can_copy_network_address {
            let address_entity = menu_entity.clone();
            let address_id = menu_id.clone();
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text(
                    "复制主机 IP / 主机名",
                    "Copy host IP / hostname",
                ))
                .icon(gpui_kit::assets::IconName::Copy)
                .on_click(move |_, _, app| {
                    address_entity.update(app, |navigation, cx| {
                        navigation.request_copy_host_address(address_id.clone(), cx)
                    });
                }),
            );
        }

        if !readonly {
            menu = menu.separator();
            let edit_entity = menu_entity.clone();
            let edit_id = menu_id.clone();
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text("编辑…", "Edit…"))
                    .icon(gpui_kit::assets::IconName::Pencil)
                    .on_click(move |_, _, app| {
                        edit_entity.update(app, |navigation, cx| {
                            navigation.request_host_action(edit_id.clone(), HostAction::Edit, cx)
                        });
                    }),
            );
            let copy_entity = menu_entity.clone();
            let copy_id = menu_id.clone();
            menu = menu.item(
                PopupMenuItem::new(crate::locale::text(
                    "复制主机配置…",
                    "Copy host configuration…",
                ))
                .icon(gpui_kit::assets::IconName::Copy)
                .on_click(move |_, _, app| {
                    copy_entity.update(app, |navigation, cx| {
                        navigation.request_host_action(copy_id.clone(), HostAction::Copy, cx)
                    });
                }),
            );
            // 转换副本仍以 SSH 为保存协议；SSH 单元禁用时入口不可用，不能靠复制绕过门禁。
            if protocol == RemoteProtocol::Sftp && ssh_enabled {
                let copy_entity = menu_entity.clone();
                let copy_id = menu_id.clone();
                menu = menu.item(
                    PopupMenuItem::new(crate::locale::text(
                        "复制为 SSH 主机…",
                        "Duplicate as SSH host…",
                    ))
                    .icon(gpui_kit::assets::IconName::Copy)
                    .on_click(move |_, _, app| {
                        copy_entity.update(app, |navigation, cx| {
                            navigation.request_host_action(
                                copy_id.clone(),
                                HostAction::CopyAsSsh,
                                cx,
                            );
                        });
                    }),
                );
            }
            menu = append_host_move_menu(
                menu,
                menu_entity.clone(),
                menu_id.clone(),
                host.revision.clone(),
                window,
                cx,
            );
            let delete_entity = menu_entity.clone();
            let delete_id = menu_id.clone();
            menu = menu.separator().item(
                PopupMenuItem::new(crate::locale::text("删除连接…", "Delete connection…"))
                    .danger()
                    .icon(gpui_kit::assets::IconName::Trash)
                    .on_click(move |_, _, app| {
                        delete_entity.update(app, |navigation, cx| {
                            navigation.request_host_action(
                                delete_id.clone(),
                                HostAction::Delete,
                                cx,
                            )
                        });
                    }),
            );
        }
        menu
    });
    if can_drag {
        div()
            .id(format!("host-navigation-host-drag-{dom_id}"))
            .w_full()
            .on_drag(drag, move |drag, cursor_offset, window, app| {
                drag_entity.update(app, |navigation, cx| {
                    navigation.begin_host_drag(drag.clone(), window, cx);
                });
                app.new(|_| HostDragPreview {
                    title: preview_title.clone(),
                    icon: host_icon(HostIconKind::Remote(protocol)),
                    cursor_offset,
                })
            })
            .child(row)
            .into_any_element()
    } else {
        row.into_any_element()
    }
}

/// 统一连接与本地主机的空目录提示，并与搜索无匹配状态区分，避免误报为加载失败。
/// 空状态只回答“现在能做什么”：标题给出状态，短提示在默认窄栏内保留入口位置，避免孤字换行；
/// 安全说明属于设置页内容，不在空列表里重复占位。
/// @author kongweiguang
fn empty_state(is_first_empty: bool, read_only: bool, theme: ThemeTokens) -> impl IntoElement {
    div()
        .w_full()
        .p_4()
        .flex()
        .flex_col()
        .items_center()
        .gap_2()
        .text_color(theme.muted)
        .child(
            div()
                .p_2()
                .rounded_md()
                .bg(theme.secondary)
                .text_color(theme.accent)
                .child(if is_first_empty {
                    gpui_kit::assets::IconName::Server
                } else {
                    gpui_kit::assets::IconName::Search
                }),
        )
        .child(
            div()
                .text_size(theme.text_sm)
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .child(if is_first_empty {
                    crate::locale::text("还没有连接", "No connections yet")
                } else {
                    crate::locale::text("没有匹配的连接", "No matching connections")
                }),
        )
        .when(is_first_empty, |empty| {
            empty.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.subtle)
                    .text_center()
                    .child(if read_only {
                        crate::locale::text("配置处于只读恢复模式。", "Configuration is read-only.")
                    } else {
                        crate::locale::text(
                            "点下方 + 添加或导入主机",
                            "Use + below to add or import.",
                        )
                    }),
            )
        })
}

/// 指针命中主机树上下边缘时按比例推进；这些是实测命中容差与计时步长，不是产品间距。
///
/// @author kongweiguang
fn next_host_drag_scroll_offset(
    pointer: Point<Pixels>,
    viewport: Bounds<Pixels>,
    current_offset: Point<Pixels>,
    max_offset: Point<Pixels>,
) -> Option<Point<Pixels>> {
    const EDGE_ZONE: f32 = 28.;
    const MAX_STEP: f32 = 8.;
    if !viewport.contains(&pointer) {
        return None;
    }
    let distance_from_top = (pointer.y - viewport.top()).as_f32();
    let distance_from_bottom = (viewport.bottom() - pointer.y).as_f32();
    let mut next = current_offset;
    if (0.0..EDGE_ZONE).contains(&distance_from_top) {
        next.y += px(MAX_STEP * (1.0 - distance_from_top / EDGE_ZONE));
    } else if (0.0..EDGE_ZONE).contains(&distance_from_bottom) {
        next.y -= px(MAX_STEP * (1.0 - distance_from_bottom / EDGE_ZONE));
    } else {
        return None;
    }
    next.y = next.y.clamp(-max_offset.y, px(0.));
    (next != current_offset).then_some(next)
}

/// 紧凑预览只显示主机身份；主题在每帧读取，抵消抓取偏移避免遮住落点。
///
/// @author kongweiguang
struct HostDragPreview {
    title: gpui_kit::SharedString,
    icon: Icon,
    cursor_offset: Point<Pixels>,
}

impl Render for HostDragPreview {
    /// 根布局忽略自身相对定位，因此在子节点抵消整行抓取偏移。
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx).for_workbench();
        div().child(
            div()
                .relative()
                .left(self.cursor_offset.x)
                .top(self.cursor_offset.y)
                .debug_selector(|| "host-navigation-drag-preview".into())
                .ml_3()
                .mt_3()
                .px_3()
                .py_2()
                .max_w(gpui_kit::rems(16.0))
                .flex()
                .items_center()
                .gap_2()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .bg(theme.panel)
                .text_color(theme.foreground)
                .child(self.icon.clone().size_4())
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .whitespace_nowrap()
                        .child(self.title.clone()),
                ),
        )
    }
}

/// 主机、本地 Profile、插件主机与置顶容器共用统一图标容器。
/// 未选中时使用克制中性底色避免满屏彩色块和状态绿误用；选中时改用面板底与强调色反衬，防止图标融进选中行背景。
///
/// @author kongweiguang
fn host_row_icon_container(
    selected: bool,
    enabled: bool,
    theme: ThemeTokens,
    metrics: HostNavigationLayoutMetrics,
) -> gpui_kit::Div {
    let background = if selected {
        theme.panel
    } else {
        theme.secondary
    };
    let border = if selected {
        theme.accent.opacity(0.35)
    } else {
        theme.border.opacity(0.45)
    };
    let foreground = if !enabled {
        theme.muted
    } else if selected {
        theme.accent
    } else {
        theme.foreground
    };
    div()
        .size(px(metrics.icon_size))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme.control_radius)
        .border_1()
        .border_color(border)
        .bg(background)
        .text_color(foreground)
}

/// 点只反映工作区会话而非网络在线探测；外切环随选中态匹配真实行底色，避免选中行上露出一圈侧栏底色。
/// @author kongweiguang
fn session_status_dot(
    status: Option<HostSessionStatus>,
    selected: bool,
    theme: ThemeTokens,
) -> impl IntoElement {
    let color = match status {
        Some(HostSessionStatus::Opening) => theme.warning,
        Some(HostSessionStatus::Ready) => theme.success,
        Some(HostSessionStatus::Failed) => theme.error,
        None => theme.subtle,
    };
    let cutout = if selected {
        theme.selected
    } else {
        theme.sidebar
    };
    div()
        .absolute()
        .top(px(-4.))
        .right(px(-4.))
        .size(px(14.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(cutout)
        .child(div().size(px(10.)).rounded_full().bg(color))
}

/// 提示仅描述当前工作区会话，避免将灰点解释为主机不可达。
/// @author kongweiguang
fn session_status_label(status: Option<HostSessionStatus>) -> gpui_kit::SharedString {
    match status {
        Some(HostSessionStatus::Opening) => {
            crate::locale::text("当前工作区正在连接此主机", "A workspace session is opening")
        }
        Some(HostSessionStatus::Ready) => {
            crate::locale::text("此主机当前有就绪会话", "This host has a ready session")
        }
        Some(HostSessionStatus::Failed) => crate::locale::text(
            "此主机的会话打开失败",
            "A session for this host failed to open",
        ),
        None => crate::locale::text("当前没有打开的会话", "No open workspace session"),
    }
}

/// 主机地址行优先显示登录名，同时在所有协议下保留明确的端口信息。
fn host_endpoint_label(host: &ManagedHost) -> gpui_kit::SharedString {
    let endpoint = &host.endpoint;
    if endpoint.username.trim().is_empty() {
        format!("{}:{}", endpoint.host, endpoint.port).into()
    } else {
        format!("{}@{}:{}", endpoint.username, endpoint.host, endpoint.port).into()
    }
}

/// 只匹配主机配置文档；其它设置变更更新恢复门禁但不触发无关目录 I/O。
fn is_navigation_configuration_path(path: &str) -> bool {
    let path = path.replace('\\', "/");
    path == "hosts/groups.toml"
        || (path.starts_with("hosts/") && path.ends_with(".toml"))
        || (path.starts_with("profiles/") && path.ends_with(".toml"))
        || path.starts_with("profile-transactions/")
}

/// 错误文案只使用应用层公开信息并提供英文语义，避免在导航中泄漏路径或 source。
fn load_error_message(error: &kerminal_application::AppError) -> String {
    let message = error.public_message();
    let english = match error.public_code() {
        kerminal_application::PublicErrorCode::ConfigurationCorrupt => {
            "Host configuration needs recovery"
        }
        kerminal_application::PublicErrorCode::Cancelled => "Loading the host list was cancelled",
        _ => "Could not load the host list",
    };
    crate::locale::text(message, english).to_string()
}

impl Drop for HostNavigation {
    /// 关闭左栏时停止仅属于此面板的配置事件等待任务。
    fn drop(&mut self) {
        self.configuration_watch_cancellation.cancel();
        self.host_drag_task = None;
    }
}

/// 多个 pane 指向同一主机时优先显示 Ready，其次 Opening，避免失败 pane 遮住可用会话。
fn merge_session_status(left: HostSessionStatus, right: HostSessionStatus) -> HostSessionStatus {
    match (left, right) {
        (HostSessionStatus::Ready, _) | (_, HostSessionStatus::Ready) => HostSessionStatus::Ready,
        (HostSessionStatus::Opening, _) | (_, HostSessionStatus::Opening) => {
            HostSessionStatus::Opening
        }
        _ => HostSessionStatus::Failed,
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/host_navigation.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/host_navigation_drag.rs"]
mod drag_tests;
