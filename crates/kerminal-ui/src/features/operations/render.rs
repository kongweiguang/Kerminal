//! 运维工作台各区块的原生交互绘制。
//!
//! @author kongweiguang

use gpui_kit::{
    App, ClickEvent, Context, Hsla, IntoElement, KeyDownEvent, Pixels, Render, RenderOnce,
    SharedString, Window,
    assets::IconName,
    base::Selectable as _,
    component::{
        ActiveTheme as _, Disableable,
        button::{Button, ButtonVariants},
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px, relative,
};
use std::time::Instant;
use unicode_segmentation::UnicodeSegmentation;

use crate::theme::ThemeTokens;

use super::{OperationsSection, OperationsView, state::SectionPhase};

mod compose_yaml;
pub(super) mod container_panel;
mod forwarding;
pub(super) mod server;
pub(super) mod tmux;

impl Render for OperationsView {
    /// 固定 Rail 工具使用各自的 main 页头，避免容器宿主卡片上重复绘制完整运维工作台标题。
    /// 完整工作台保留公共导航与材质；紧凑工具使用 main 的独立面板表面，不能覆盖宿主为工作台底色。
    /// 两种宿主共享数据与请求生命周期；中性右栏配色只使用局部令牌副本，不修改全局主题。
    /// 紧凑容器详情已消费结构化回执，不再追加完整工作台的同一份原始输出卡。
    /// 固定运维工具由共享密度提供边距，避免各面板缩放时出现不同的内容起点。
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.self_entity.is_none() {
            self.self_entity = Some(cx.entity().downgrade());
        }
        self.ensure_inputs(window, cx);
        if self.proxy_panel_observer.is_none()
            && let Some(panel) = self.proxy_panel.clone()
        {
            // 行内代理按钮读取子实体快照；父视图需随真实回执重绘以更新资格和状态。
            self.proxy_panel_observer = Some(cx.observe(&panel, |_, _, cx| cx.notify()));
        }
        if !self.initialized {
            self.initialized = true;
            if self.active {
                self.start_visible_services(cx);
                self.reload_non_server(cx);
            }
        }
        // 固定 tmux 的 Root 同步顺序会先更新目标再绑定 pane，中途可能清理 status；
        // 在每次绘制前补投一次当前目标尚未消费的写回执，保证迟到结果不会因步骤交错丢失。
        // 提示在本帧正文构建前写入 status，因此无需再额外请求一帧。
        if self.active
            && self.section_selection.is_fixed()
            && self.section_selection.active() == OperationsSection::Tmux
        {
            self.restore_deferred_tmux_feedback();
        }
        // 固定右栏只为正在播放的短入场请求帧；完整工作台、隐藏面板和减少动效不空转。
        let entrance_now = Instant::now();
        if self.section_selection.is_fixed() {
            if cx.reduce_motion() {
                self.settle_fixed_data_entrance();
            } else if self.active && self.fixed_data_entrance_is_running(entrance_now) {
                window.request_animation_frame();
            }
        }
        let theme = ThemeTokens::current(window, cx);
        let theme = if self.compact_layout {
            theme.for_tool_panel()
        } else {
            theme
        };
        let dedicated_header = self.section_selection.is_fixed();
        let fill_compose_yaml = self.compact_layout
            && self.section_selection.active() == OperationsSection::Containers
            && matches!(
                self.container_host.page(),
                container_panel::ContainerHostPage::ComposeProject { .. }
            )
            && self.container_host.project_tab() == container_panel::ComposeProjectTab::Yaml;
        let mut section_content = div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .when(self.compact_layout, |body| body.gap_2())
            .when(fill_compose_yaml, |body| body.h_full().min_h_0());
        let scroll_handle = self.operations_scroll.clone();
        match self.section_selection.active() {
            OperationsSection::ServerInfo => {
                section_content = section_content.child(self.render_server(theme, cx));
            }
            OperationsSection::Containers => {
                section_content = section_content.child(self.render_containers(theme, window, cx));
            }
            OperationsSection::Tmux => {
                section_content = section_content.child(self.render_tmux(theme, cx));
            }
            OperationsSection::PortForwards => {
                section_content = section_content.child(self.render_forwards(theme, window, cx));
            }
        }
        let body = div()
            .id("operations-scroll-content")
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .when(self.compact_layout, |body| {
                body.flex_1()
                    .min_h_0()
                    .gap_2()
                    .track_scroll(&scroll_handle)
                    .when(fill_compose_yaml, |body| body.overflow_hidden())
                    .when(!fill_compose_yaml, |body| body.overflow_y_scroll())
            })
            .child(section_content)
            .when_some(
                self.status
                    .as_ref()
                    .filter(|_| {
                        !self.compact_layout
                            && !self.status_is_success
                            && self.section_selection.active() != OperationsSection::ServerInfo
                    })
                    .map(|message| self.dismissible_error_banner(message, theme)),
                |view, banner| view.child(banner),
            )
            .when(
                self.container_output.has_state()
                    && !(self.compact_layout
                        && self.section_selection.active() == OperationsSection::Containers)
                    && !matches!(
                        self.container_panel_context,
                        Some(super::ContainerPanelContext::ContainerInfo { .. })
                    ),
                |view| {
                    let mut output = div().w_full().flex().flex_col().gap_1();
                    if self.container_output.phase() == super::DetailReadPhase::Loading {
                        output = output.child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(crate::locale::text("正在读取…", "Loading…")),
                        );
                    }
                    if let Some(message) = self.container_output.feedback() {
                        output = output.child(error_row(message, theme));
                    }
                    if let Some(snapshot) = self.container_output.data() {
                        output = output.child(
                            div()
                                .w_full()
                                .text_size(theme.text_sm)
                                .child(snapshot.display_text()),
                        );
                    }
                    let title = self
                        .container_output_target_label
                        .clone()
                        .unwrap_or_else(|| crate::locale::text("输出", "Output").to_string());
                    view.child(section(title, output, theme, self.compact_layout))
                },
            );
        let mut root = div()
            .id("operations-view")
            .size_full()
            .flex()
            .flex_col()
            .bg(if self.compact_layout {
                theme.tool_panel_surface
            } else {
                theme.materials.shell
            })
            .text_color(theme.foreground)
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                let modifiers = event.keystroke.modifiers;
                if !modifiers.control
                    && !modifiers.platform
                    && !modifiers.alt
                    && !modifiers.shift
                    && event.keystroke.key.eq_ignore_ascii_case("escape")
                    && view.handle_container_escape(window, cx)
                {
                    cx.stop_propagation();
                }
            }));
        if self.compact_layout {
            root = root
                .gap_2()
                .overflow_hidden()
                .p(theme.metrics.panel_padding)
                .when(!dedicated_header, |root| {
                    root.child(self.render_header(theme, cx))
                })
                .when(!self.section_selection.is_fixed(), |view| {
                    view.child(self.render_section_navigation(cx))
                })
                .child(body);
        } else {
            root = root
                .gap_3()
                .overflow_y_scroll()
                .track_scroll(&scroll_handle)
                .p_4()
                .when(!dedicated_header, |root| {
                    root.child(self.render_header(theme, cx))
                })
                .when(!self.section_selection.is_fixed(), |view| {
                    view.child(self.render_section_navigation(cx))
                })
                .child(body);
        }
        root
    }
}

impl OperationsView {
    /// 目标切换或重置读取时清空 tmux 会话展开集，防止旧目标展开状态串入新目标。
    ///
    /// @author kongweiguang
    pub(super) fn clear_expanded_tmux_sessions(&mut self) {
        self.tmux_panel.expanded_session_ids.clear();
    }

    /// 权威会话列表刷新后仅保留仍存在的会话展开状态，避免已删除会话残留 ID。
    ///
    /// @author kongweiguang
    pub(super) fn retain_expanded_tmux_sessions(
        &mut self,
        sessions: &[kerminal_domain::operations::TmuxSession],
    ) {
        self.tmux_panel
            .expanded_session_ids
            .retain(|id| sessions.iter().any(|session| &session.id == id));
    }

    /// 容器面板响应无修饰 `Escape` 按层级逐级回退：
    /// `Compose YAML → 来源页/原页签`，`容器详情 → 来源项目或列表`，`Compose 项目 → 列表`，
    /// `列表有非空搜索词 → 清空搜索词`；顶层无搜索词或存在活动确认框时放行冒泡。
    ///
    /// @author kongweiguang
    pub(super) fn handle_container_escape(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.section_selection.active() != OperationsSection::Containers
            || self.root_confirmation_active()
            || !matches!(
                self.container_panel_context,
                None | Some(super::ContainerPanelContext::Host { .. })
                    | Some(super::ContainerPanelContext::WorkspaceHost { .. })
            )
        {
            return false;
        }
        match self.container_host.page().clone() {
            container_panel::ContainerHostPage::ComposeProject { .. }
                if self.container_host.project_tab()
                    == container_panel::ComposeProjectTab::Yaml =>
            {
                self.return_from_compose_yaml(cx);
                true
            }
            container_panel::ContainerHostPage::Container { .. } => {
                if let Some(origin) = self.container_host.container_origin().cloned() {
                    self.container_host.return_to_project(origin);
                    self.restore_container_project_scroll();
                } else {
                    self.back_to_container_list();
                }
                cx.notify();
                true
            }
            container_panel::ContainerHostPage::ComposeProject { .. } => {
                self.back_to_container_list();
                cx.notify();
                true
            }
            container_panel::ContainerHostPage::List => {
                if self.container_search.is_empty()
                    || self
                        .inputs
                        .as_ref()
                        .is_some_and(|inputs| inputs.container_search.read(cx).is_composing())
                {
                    return false;
                }
                self.container_search.clear();
                if let Some(inputs) = self.inputs.as_ref() {
                    inputs.container_search.update(cx, |input, cx| {
                        input.set_value(String::new(), window, cx);
                    });
                }
                cx.notify();
                true
            }
        }
    }

    /// 可关闭的错误/待核验反馈条；点击关闭按钮立即清除当前状态，避免红字永久占屏。
    ///
    /// @author kongweiguang
    fn dismissible_error_banner(&self, message: &str, theme: ThemeTokens) -> gpui_kit::AnyElement {
        let weak = self.self_entity.clone();
        let mut row = div()
            .id("operations-dismissible-feedback")
            .w_full()
            .min_w_0()
            .flex()
            .items_start()
            .justify_between()
            .gap_2()
            .px_2()
            .py_1()
            .rounded(theme.radius_sm)
            .bg(theme.error.opacity(0.08))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(theme.text_xs)
                    .text_color(theme.error)
                    .child(message.to_owned()),
            );
        if let Some(weak) = weak {
            row = row.child(
                Button::new("operations-feedback-dismiss")
                    .compact()
                    .ghost()
                    .icon(IconName::Close)
                    .accessibility_label(crate::locale::text("关闭提示", "Dismiss notice"))
                    .on_click(move |_: &ClickEvent, _, cx| {
                        let _ = weak.update(cx, |view, cx| view.clear_status(cx));
                    }),
            );
        }
        row.into_any_element()
    }

    /// 右栏反馈属于当前工具正文，只读系统监控区不渲染此条；错误与待核验消息支持手动关闭。
    ///
    /// @author kongweiguang
    fn compact_operation_feedback(&self, theme: ThemeTokens) -> Option<gpui_kit::AnyElement> {
        if !self.compact_layout
            || self.status_is_success
            || self.section_selection.active() == OperationsSection::ServerInfo
        {
            return None;
        }
        self.status
            .as_ref()
            .map(|message| self.dismissible_error_banner(message, theme))
    }

    /// 将各领域区块作为明确导航项展示，活动状态不影响其共享的请求与连接生命周期。
    /// 分区导航属于视图切换而非默认提交动作，使用 ghost + selected 柔和选中态避免与面板内提交按钮竞争。
    ///
    /// @author kongweiguang
    fn render_section_navigation(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_section = self.section_selection.active();
        let nav_button =
            |id: &'static str,
             label: SharedString,
             section: OperationsSection,
             cx: &mut Context<Self>| {
                let active = active_section == section;
                Button::new(id)
                    .compact()
                    .ghost()
                    .selected(active)
                    .toggled(active)
                    .label(label)
                    .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                        view.select_section(section, cx)
                    }))
            };
        let server_info = nav_button(
            "operations-section-server-info",
            crate::locale::text("服务器", "Server"),
            OperationsSection::ServerInfo,
            cx,
        );
        let tmux = nav_button(
            "operations-section-tmux",
            "tmux".into(),
            OperationsSection::Tmux,
            cx,
        );
        let forwards = nav_button(
            "operations-section-port-forwards",
            crate::locale::text("端口转发", "Port forwards"),
            OperationsSection::PortForwards,
            cx,
        );

        div()
            .id("operations-section-navigation")
            .w_full()
            .flex()
            .flex_wrap()
            .gap_2()
            .child(server_info)
            .child(tmux)
            .child(forwards)
    }

    /// 目标只由连接导航显式提供；固定容器刷新的票据和分页在绘制时冻结，迟到回调不能改绑新目标。
    ///
    /// @author kongweiguang
    fn render_header(&self, theme: ThemeTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let title = match self.section_selection.active() {
            OperationsSection::ServerInfo => crate::locale::text("服务器信息", "Server info"),
            OperationsSection::Containers => crate::locale::text("容器", "Containers"),
            OperationsSection::Tmux => crate::locale::text("tmux", "tmux"),
            OperationsSection::PortForwards => crate::locale::text("端口转发", "Port forwards"),
        };
        let icon = section_icon(self.section_selection.active());
        let refresh_label = if self.section_selection.is_fixed() {
            crate::locale::text("刷新", "Refresh")
        } else {
            crate::locale::text("刷新全部", "Refresh all")
        };
        let container_refresh = (self.section_selection.is_fixed()
            && self.section_selection.active() == OperationsSection::Containers)
            .then(|| {
                let target = match self.container_panel_context.as_ref() {
                    Some(super::ContainerPanelContext::ContainerInfo { target, .. }) => {
                        Some(target.clone())
                    }
                    _ => None,
                };
                let info_refresh = target
                    .clone()
                    .map(|target| (target, self.container_info_tab));
                (
                    self.runtime,
                    self.container_action_ticket(target),
                    info_refresh,
                )
            });
        let refresh = Button::new("operations-refresh")
            .compact()
            .ghost()
            .label(refresh_label)
            .on_click(cx.listener({
                let container_refresh = container_refresh.clone();
                move |view, _: &ClickEvent, _, cx| {
                    if let Some((_, ticket, Some((target, kind)))) = container_refresh.as_ref() {
                        if view.container_info_tab == *kind {
                            view.request_container_read(target.clone(), *kind, ticket, cx);
                        }
                    } else if let Some((runtime, ticket, None)) = container_refresh.as_ref() {
                        view.request_container_panel_refresh(*runtime, ticket, cx);
                    } else {
                        view.reload(cx);
                    }
                }
            }));
        let target_label = self.host_target.as_ref().map_or_else(
            || crate::locale::text("本机", "Local").to_string(),
            |host| server::operations_target_label(host, &self.host_display_names),
        );
        let mut target_label_element = div()
            .id("operations-target-label")
            .min_w_0()
            .flex_1()
            .text_size(theme.text_xs)
            .text_color(theme.muted)
            .truncate()
            .child(target_label.clone());
        if let Some(host_id) = self.host_target.as_ref() {
            let id = host_id.as_str();
            let target_tooltip =
                crate::locale::text(format!("主机 ID：{id}"), format!("Host ID: {id}"));
            target_label_element = target_label_element
                .tooltip(move |window, cx| Tooltip::new(target_tooltip.clone()).build(window, cx))
                .aria_label(crate::locale::text(
                    format!("{target_label}，主机 ID：{id}"),
                    format!("{target_label}; Host ID: {id}"),
                ));
        }
        div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .p_2()
            .rounded_md()
            .bg(theme.materials.chrome)
            .when(!self.compact_layout, |header| {
                header.child(
                    div()
                        .flex_1()
                        .text_size(theme.text_title)
                        .font_weight(gpui_kit::FontWeight::BOLD)
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(gpui_kit::component::Icon::new(icon).text_color(theme.muted))
                        .child(if self.section_selection.is_fixed() {
                            title.clone()
                        } else {
                            crate::locale::text("运维工作台", "Operations")
                        }),
                )
            })
            .when(
                self.compact_layout && self.section_selection.is_fixed(),
                |header| {
                    header.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(theme.text_sm)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(gpui_kit::component::Icon::new(icon).text_color(theme.muted))
                            .child(title.clone()),
                    )
                },
            )
            .child(target_label_element)
            .child(refresh)
            .when_some(
                self.mutation_cancellation.as_ref(),
                |header, cancellation| {
                    let cancel_requested = cancellation.is_cancelled();
                    header.child(
                        Button::new("operations-cancel-current-mutation")
                            .compact()
                            .ghost()
                            .label(if cancel_requested {
                                crate::locale::text("正在取消…", "Cancelling…")
                            } else {
                                crate::locale::text("取消操作", "Cancel operation")
                            })
                            .disabled(cancel_requested)
                            .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                view.cancel_operation_mutation(cx)
                            })),
                    )
                },
            )
    }

    /// 固定容器面板只消费 Root 注入的类型化上下文；无上下文时明确展示不可用状态。
    ///
    /// @author kongweiguang
    fn render_containers(
        &mut self,
        theme: ThemeTokens,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let context = self.container_panel_context.clone().unwrap_or(
            super::ContainerPanelContext::Unavailable {
                reason: super::ContainerPanelUnavailableReason::NoTerminal,
            },
        );
        container_panel::render(self, &context, theme, cx)
    }
}

/// 详情按 main 的普通字段与独立 chip 分组；本次 inspect 的标签不从其它代次列表拼接。
///
/// @author kongweiguang
fn container_inspect(
    details: &kerminal_domain::operations::ContainerInspect,
    theme: ThemeTokens,
) -> impl IntoElement {
    let theme = theme.for_inspector();
    let command = details
        .entrypoint
        .iter()
        .chain(details.command.iter())
        .cloned()
        .collect::<Vec<_>>();
    let runtime = match details.target.runtime {
        kerminal_domain::operations::ContainerRuntime::Docker => "docker",
        kerminal_domain::operations::ContainerRuntime::Podman => "podman",
    };
    let container_id = details.id.clone();
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(container_detail_row(
                    &localized_text("镜像", "Image"),
                    details.image.clone(),
                    theme,
                ))
                .child(container_detail_row(
                    &localized_text("状态", "Status"),
                    details.status.clone(),
                    theme,
                ))
                .child(container_detail_row(
                    &localized_text("运行时", "Runtime"),
                    runtime,
                    theme,
                ))
                .child(container_detail_value(
                    &localized_text("完整 ID", "Full ID"),
                    container_id,
                    true,
                    theme,
                ))
                .child(container_detail_row(
                    &localized_text("工作目录", "Working directory"),
                    details.working_dir.as_deref().unwrap_or("-"),
                    theme,
                ))
                .child(container_detail_row(
                    &localized_text("用户", "User"),
                    details.user.as_deref().unwrap_or("-"),
                    theme,
                )),
        )
        .child(container_detail_chips(
            &localized_text("端口", "Ports"),
            &details.ports,
            theme,
        ))
        .child(container_detail_chips(
            &localized_text("网络", "Networks"),
            &details.networks,
            theme,
        ))
        .child(container_detail_chips(
            &localized_text("命令", "Command"),
            &command,
            theme,
        ))
        .when(!details.labels.is_empty(), |view| {
            let values = details
                .labels
                .iter()
                .take(6)
                .map(|(key, value)| format!("{key} = {value}"))
                .collect::<Vec<_>>();
            view.child(container_detail_chips("Labels", &values, theme))
        })
}

/// 普通字段沿用 main 的 11px 标签与 12px 值，资源页也复用同一间距契约。
///
/// @author kongweiguang
fn container_detail_row(
    label: impl Into<String>,
    value: impl Into<String>,
    theme: ThemeTokens,
) -> impl IntoElement + 'static {
    container_detail_value(label, value, false, theme.for_inspector())
}

/// 从当前 GPUI 主题读取等宽字体令牌，消除裸 `"monospace"` 硬编码且不改动调用方签名。
///
/// @author kongweiguang
#[derive(IntoElement)]
struct MonoDetailText {
    text: String,
    size: Pixels,
    color: Hsla,
}

impl RenderOnce for MonoDetailText {
    /// 延迟到渲染阶段从 `cx.theme()` 获取系统等宽字族。
    ///
    /// @author kongweiguang
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mono_font = cx.theme().mono_font_family.clone();
        div()
            .w_full()
            .min_w_0()
            .font_family(mono_font)
            .text_size(self.size)
            .line_height(relative(1.4))
            .text_color(self.color)
            .child(self.text)
    }
}

/// 完整 ID 单独使用主题等宽字族；其它值使用统一正文语义字号。
/// 已读快照中的空字符串与缺省值统一显示短横线，不把空白误作加载中，也不猜测容器用户。
///
/// @author kongweiguang
fn container_detail_value(
    label: impl Into<String>,
    value: impl Into<String>,
    mono: bool,
    theme: ThemeTokens,
) -> impl IntoElement + 'static {
    let label = label.into();
    let value: String = value.into();
    let display_value = if value.trim().is_empty() {
        "-".to_owned()
    } else {
        add_container_detail_soft_breaks(&value)
    };
    let value_element = if mono {
        MonoDetailText {
            text: display_value,
            size: theme.text_xs,
            color: theme.foreground,
        }
        .into_any_element()
    } else {
        div()
            .w_full()
            .min_w_0()
            .text_size(theme.text_sm)
            .line_height(relative(1.4))
            .text_color(theme.foreground)
            .child(display_value)
            .into_any_element()
    };
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .w_full()
                .min_w_0()
                .text_size(theme.text_xs)
                .line_height(relative(1.4))
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(theme.muted)
                .child(label),
        )
        .child(value_element)
}

/// 多值字段各自保留 chip 和换行边界，避免把端口、argv 或标签合成不可辨识的一条文本。
///
/// @author kongweiguang
fn container_detail_chips(
    label: impl Into<String>,
    values: &[String],
    theme: ThemeTokens,
) -> impl IntoElement + 'static {
    let chips = values
        .iter()
        .map(|value| {
            div()
                .min_w_0()
                .max_w_full()
                .rounded_lg()
                .bg(theme.secondary)
                .px_2()
                .py_1()
                .child(MonoDetailText {
                    text: add_container_detail_soft_breaks(value),
                    size: theme.text_xs,
                    color: theme.subtle,
                })
        })
        .collect::<Vec<_>>();
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap)
        .child(
            div()
                .text_size(theme.text_xs)
                .line_height(relative(1.4))
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(theme.muted)
                .child(label.into()),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(chips)
                .when(values.is_empty(), |view| {
                    view.text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child("-")
                }),
        )
}

/// 只给过长的连续词插入零宽断点，让 GPUI 按当前槽宽折行且不改复制源文本。
///
/// @author kongweiguang
fn add_container_detail_soft_breaks(value: &str) -> String {
    const TOKEN_BREAK_INTERVAL: usize = 12;

    let mut display = String::with_capacity(
        value
            .len()
            .saturating_add(value.len() / TOKEN_BREAK_INTERVAL),
    );
    let mut token_graphemes = 0;
    let mut graphemes = value.graphemes(true).peekable();
    let is_natural_break = |grapheme: &str| {
        grapheme.chars().any(|character| {
            character.is_whitespace()
                || matches!(
                    character,
                    '/' | '\\' | '.' | ':' | '_' | '-' | '·' | ',' | ';' | '='
                )
        })
    };
    let is_soft_break_delimiter = |grapheme: &str| {
        grapheme.chars().any(|character| {
            matches!(
                character,
                '/' | '\\' | '.' | ':' | '_' | '-' | '·' | ',' | ';' | '='
            )
        })
    };
    while let Some(grapheme) = graphemes.next() {
        display.push_str(grapheme);
        if is_natural_break(grapheme) {
            token_graphemes = 0;
            if is_soft_break_delimiter(grapheme)
                && graphemes.peek().is_some_and(|next| !is_natural_break(next))
            {
                display.push('\u{200b}');
            }
        } else {
            token_graphemes += 1;
            if token_graphemes == TOKEN_BREAK_INTERVAL
                && graphemes.peek().is_some_and(|next| !is_natural_break(next))
            {
                display.push('\u{200b}');
                token_graphemes = 0;
            }
        }
    }
    display
}

/// 按全局应用语言生成 owned 标签，让返回的元素不借用 locale 临时值。
fn localized_text(zh_cn: &str, en_us: &str) -> String {
    crate::locale::text(zh_cn, en_us).to_string()
}

/// 错误行使用成对主题颜色显示 application 公共错误信息。
fn error_row(message: &str, theme: ThemeTokens) -> impl IntoElement {
    div()
        .text_size(theme.text_xs)
        .text_color(theme.error)
        .child(message.to_owned())
}

/// Section 卡片共用面板令牌，窄面板缩小留白以给正文保留可用宽度。
///
/// @author kongweiguang
fn section(
    title: impl Into<SharedString>,
    content: impl IntoElement,
    theme: ThemeTokens,
    compact: bool,
) -> impl IntoElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_2()
        .when(compact, |section| section.gap_1().p_2())
        .when(!compact, |section| section.p_3())
        .rounded_md()
        .bg(theme.content_surface())
        .child(
            div()
                .text_size(theme.text_body)
                .font_weight(gpui_kit::FontWeight::BOLD)
                .child(title.into()),
        )
        .child(content)
}

/// 固定面板复用页头标题；窄固定栏去掉第二层卡片，避免工具栏内容被重复包壳。
///
/// @author kongweiguang
fn section_page(
    title: impl Into<SharedString>,
    content: impl IntoElement,
    theme: ThemeTokens,
    compact: bool,
    fixed: bool,
) -> impl IntoElement {
    section_page_with_fill(title, content, theme, compact, fixed, false)
}

/// YAML 预览需要明确的高度链；其它运维列表继续按内容高度滚动。
/// 外壳仅约束几何，阅读底色由内部内容区域绘制，避免嵌套透明度累加。
///
/// @author kongweiguang
fn section_page_with_fill(
    title: impl Into<SharedString>,
    content: impl IntoElement,
    theme: ThemeTokens,
    compact: bool,
    fixed: bool,
    fill_height: bool,
) -> impl IntoElement {
    let title = title.into();
    let flattened = is_fixed_compact_operations_panel(compact, fixed);
    let mut page = div()
        .w_full()
        .flex()
        .flex_col()
        .gap_2()
        .when(fill_height, |page| page.h_full().min_h_0());
    if !flattened {
        page = page
            .when(compact, |page| page.gap_1().p_2())
            .when(!compact, |page| page.p_3())
            .rounded_md();
    }
    if !fixed {
        page = page.child(
            div()
                .text_size(if compact {
                    theme.text_sm
                } else {
                    theme.text_heading
                })
                .font_weight(gpui_kit::FontWeight::BOLD)
                .child(title),
        );
    }
    page.child(content)
}

/// 固定窄栏已有独立标题和刷新栏，正文不再重复增加一张面板卡片。
///
/// @author kongweiguang
fn is_fixed_compact_operations_panel(compact: bool, fixed: bool) -> bool {
    compact && fixed
}

/// 章节图标与 `plugins/tools.rs::builtin_presentation` 完全对齐，确保右栏与工作台视觉一致。
///
/// @author kongweiguang
fn section_icon(section: OperationsSection) -> IconName {
    match section {
        OperationsSection::ServerInfo => IconName::Activity,
        OperationsSection::Containers => IconName::Container,
        OperationsSection::Tmux => IconName::PanelsTopLeft,
        OperationsSection::PortForwards => IconName::Network,
    }
}

/// 正常可接入时不占正文；受限时区分缺少终端和目标不匹配，避免泄漏内部状态术语。
///
/// @author kongweiguang
fn tmux_attach_guidance(
    attach_ready: bool,
    has_binding: bool,
) -> Option<(&'static str, &'static str)> {
    if attach_ready {
        None
    } else if has_binding {
        Some((
            "当前终端与列表目标不一致，请切换到对应终端。",
            "The focused terminal does not match this list; switch to the matching terminal.",
        ))
    } else {
        Some((
            "请聚焦当前目标对应的终端，再连接会话。",
            "Focus a terminal for this target to attach.",
        ))
    }
}

/// 日志和 pane capture 限制展示字符数，并按 Unicode 字符截断避免越过 UTF-8 边界。
///
/// @author kongweiguang
pub(super) fn bounded_text(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_owned();
    }
    let mut result = value.chars().take(limit).collect::<String>();
    result.push_str(crate::locale::text("\n…（界面已截断）", "\n… (truncated in UI)").as_ref());
    result
}

#[cfg(test)]
#[path = "../../../tests/unit/operations_render_tmux.rs"]
mod tmux_tests;
