//! Native interface designs for each section of the operation and maintenance workspace.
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
    relative,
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
    /// The fixed right rail tools use their respective main headers, preventing the need to
    /// repeatedly display the full operation and maintenance dashboard title on the container host
    /// cards. The full dashboard retains the common navigation and materials; the compact tools use
    /// the independent panel surfaces of the main interface, without covering the background color
    /// of the host. Both types of hosts share data and request lifecycle management; the neutral
    /// right rail color scheme uses only local token copies, without modifying the global theme.
    /// The details of the compact containers already contain structured receipts, so there is no
    /// need to add the same original output card for the full dashboard. The fixed operation and
    /// maintenance tools are provided with shared margins, ensuring that the content starts at the
    /// same point when each panel is scaled.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_inputs(window, cx);
        if self.proxy_panel_observer.is_none()
            && let Some(panel) = self.proxy_panel.clone()
        {
            // The in-row proxy button reads the snapshot of the sub-entity; the parent view needs to be redrawn to update its status and qualifications.
            self.proxy_panel_observer = Some(cx.observe(&panel, |_, _, cx| cx.notify()));
        }
        if !self.initialized {
            self.initialized = true;
            if self.active {
                self.start_visible_services(cx);
                self.reload_non_server(cx);
            }
        }
        // The synchronization order for fixing the tmux root involves first updating the target,
        // then binding it to the pane. During this process, the status may be cleared temporarily.
        // Before each drawing operation, a write acknowledgment for the currently unprocessed
        // targets is sent again, ensuring that late results are not lost due to interleaved steps.
        // It should be noted that writing the status before constructing the current frame is
        // sufficient; therefore, no additional requests for frames are necessary.
        if self.active
            && self.section_selection.is_fixed()
            && self.section_selection.active() == OperationsSection::Tmux
        {
            self.restore_deferred_tmux_feedback();
        }
        // The right rail is only fixed for the short entry request frames that are currently playing; the full workbench, hidden panels, and reduced animations do not loop indefinitely.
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
                    .map(|message| self.dismissible_error_banner(message, theme, cx)),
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
    /// When switching or resetting the target, clear the tmux session expansion set to prevent the old session expansion state from being transferred to the new target.
    ///
    /// @author kongweiguang
    pub(super) fn clear_expanded_tmux_sessions(&mut self) {
        self.tmux_panel.expanded_session_ids.clear();
    }

    /// After the authoritative session list is refreshed, only those sessions that are still active will be retained, to avoid leaving any residual IDs of deleted sessions.
    ///
    /// @author kongweiguang
    pub(super) fn retain_expanded_tmux_sessions(
        &mut self,
        sessions: &[kerminal_core::model::operations::TmuxSession],
    ) {
        self.tmux_panel
            .expanded_session_ids
            .retain(|id| sessions.iter().any(|session| &session.id == id));
    }

    /// The containers panel unwinds one level per unmodified `Escape`:
    /// `Compose YAML -> source page/previous tab`, `container detail -> source project or list`, `Compose project -> list`,
    /// `non-empty list filter -> clear filter`; lets the key bubble when at the top level with no filter or when a confirmation dialog is active.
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

    /// The error/verification feedback message can be disabled. Clicking the “Disable” button will immediately reset the current status, preventing the red text from occupying the screen permanently.
    ///
    /// @author kongweiguang
    fn dismissible_error_banner(
        &self,
        message: &str,
        theme: ThemeTokens,
        cx: &Context<Self>,
    ) -> gpui_kit::AnyElement {
        let weak = cx.entity().downgrade();
        div()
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
            )
            .child(
                Button::new("operations-feedback-dismiss")
                    .compact()
                    .ghost()
                    .icon(IconName::Close)
                    .accessibility_label(crate::locale::text("关闭提示", "Dismiss notice"))
                    .on_click(move |_: &ClickEvent, _, cx| {
                        let _ = weak.update(cx, |view, cx| view.clear_status(cx));
                    }),
            )
            .into_any_element()
    }

    /// The feedback in the right rail belongs to the main text of the current tool. This information is not rendered in the read-only system monitoring area. Errors and messages that need verification can be manually disabled.
    ///
    /// @author kongweiguang
    fn compact_operation_feedback(
        &self,
        theme: ThemeTokens,
        cx: &Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        if !self.compact_layout
            || self.status_is_success
            || self.section_selection.active() == OperationsSection::ServerInfo
        {
            return None;
        }
        self.status
            .as_ref()
            .map(|message| self.dismissible_error_banner(message, theme, cx))
    }

    /// Each sector is displayed as a distinct navigation item. The status of an activity does not
    /// affect the lifecycle of its shared requests and connections. The partitioning of navigation
    /// functions is considered a view-switching action, rather than a default submission mechanism.
    /// The “ghost + selected” style is used to indicate selected items, thereby avoiding
    /// competition with the submission buttons within the panel.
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

    /// The target is explicitly provided by the connection navigation mechanism. The tickets and pages of fixed containers are frozen during rendering. Late callbacks cannot be changed to a new target.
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

    /// The Fixed Container panel only consumes the typed context injected by the Root component. If there is no context available, it will clearly indicate that the panel is unavailable.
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

/// Details are organized by the common fields of the main generation and the independent chips. The tags inspected this time are not concatenated from other generations.
///
/// @author kongweiguang
fn container_inspect(
    details: &kerminal_core::model::operations::ContainerInspect,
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
        kerminal_core::model::operations::ContainerRuntime::Docker => "docker",
        kerminal_core::model::operations::ContainerRuntime::Podman => "podman",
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
                .gap(theme.metrics.gap * 0.75)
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

/// For regular fields, we continue to use the 11px and 12px values from the main section. The same spacing convention is also applied on resource pages.
///
/// @author kongweiguang
fn container_detail_row(
    label: impl Into<String>,
    value: impl Into<String>,
    theme: ThemeTokens,
) -> impl IntoElement + 'static {
    container_detail_value(label, value, false, theme.for_inspector())
}

/// Read the uniform font token from the current GPUI theme. This eliminates the need for hard-coded `"monospace"` values, while still maintaining the original caller’s signature.
///
/// @author kongweiguang
#[derive(IntoElement)]
struct MonoDetailText {
    text: String,
    size: Pixels,
    color: Hsla,
}

impl RenderOnce for MonoDetailText {
    /// The delay is until the render stage, where system-width character sets are obtained from `cx.theme()`.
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

/// For the complete ID, use the theme-based font size alone; for other values, use a uniform body
/// text font size. Empty strings and default values in the read snapshot are displayed with a
/// hyphen. Blank spaces are not mistaken as being in the loading state, nor are container users
/// guessed.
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
        .gap(theme.metrics.gap * 0.25)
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

/// Each multi-value field retains its own indentation and line break boundaries, ensuring that ports, argv, or tags are not combined into a meaningless string of text.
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

/// Only long continuous words are treated by inserting zero-width breaks. This ensures that GPUI wraps to the next line while still maintaining the original text structure.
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

/// Generate the "owned" tag based on the global application language, ensuring that the returned elements do not borrow temporary values from the locale.
fn localized_text(zh_cn: &str, en_us: &str) -> String {
    crate::locale::text(zh_cn, en_us).to_string()
}

/// The incorrect lines are displayed using paired theme colors to represent common error messages in applications.
fn error_row(message: &str, theme: ThemeTokens) -> impl IntoElement {
    div()
        .text_size(theme.text_xs)
        .text_color(theme.error)
        .child(message.to_owned())
}

/// In the Section card sharing panel, the narrow panel’s space is reduced to leave enough room for the text to be displayed.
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

/// Fixed the header title of the panel reuse page; removed the second layer of cards from the narrow fixed sidebar, to prevent the toolbar content from being displayed repeatedly.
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

/// The YAML preview requires a clear indication of the height of each element. Other operational
/// lists continue to scroll down based on their content’s height. The shell only defines the
/// geometric layout; the background color is determined by the content within, thereby avoiding any
/// accumulation of transparency effects.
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

/// The fixed narrow column already has a separate title bar and a refresh button. There is no need to add another panel card for the text content.
///
/// @author kongweiguang
fn is_fixed_compact_operations_panel(compact: bool, fixed: bool) -> bool {
    compact && fixed
}

/// The chapter icons are perfectly aligned with `plugins/tools.rs::builtin_presentation`, ensuring that the right rail matches the visual layout of the workbench.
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

/// When access is allowed, it does not affect the main text; when access is restricted, it differentiates between situations where the terminal is missing and those where the target does not match the actual situation. This helps prevent the disclosure of sensitive internal information.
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

/// Both log and pane captions are limited in the number of characters they can contain. Characters are truncated using Unicode encoding to prevent exceeding the UTF-8 character limit.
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
