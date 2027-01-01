//! The Context Inspector offers customized displays and read-only navigation features.
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, IntoElement, Window,
    component::{Disableable, button::Button},
    div,
    prelude::*,
    px,
};

use super::rdp::target_rows;
use crate::theme::ThemeTokens;

mod sections;

/// Only this stable machine ID can be safely translated into a name that is familiar to users.
pub(super) const LOCAL_MACHINE_ID: &str = "machine-local";

/// Only the local machine’s identity is translated; identities of unknown or remote machines remain unchanged to prevent speculation about the host name.
///
/// @author kongweiguang
pub(super) fn machine_display_label(machine_id: &str) -> gpui_kit::SharedString {
    if machine_id == LOCAL_MACHINE_ID {
        crate::locale::text("本机", "Local machine")
    } else {
        machine_id.to_owned().into()
    }
}

use super::{
    ContextAgentIndexState, ContextAgentLifecycle, ContextArtifactCategory,
    ContextArtifactIndexState, ContextConnectionKind, ContextConnectionStatus,
    ContextDiagnosticSeverity, ContextLocationConfidence, ContextLocationSource,
    ContextNavigationTarget, ContextPanel, ContextPanelEvent, ContextProjectionStatus,
    ContextSection, ContextSourceStatus,
};

impl ContextPanel {
    /// The right rail uses a shell material to display the right rail wallpaper. The internal content and status are still carried by an opaque card.
    ///
    /// @author kongweiguang
    pub(super) fn render_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let projection = self.projection.clone();
        let mut body = div()
            .id("context-inspector-body")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .p_3();

        body = body.child(self.render_target_section(theme, cx));
        body = body.child(self.render_workspace_section(theme, cx));
        body = body.child(self.render_location_section(theme, cx));
        body = body.child(self.render_resources_section(theme, cx));
        body = body.child(self.render_agent_section(theme, cx));
        body = body.child(self.render_discoveries_section(theme, cx));
        body = body.child(render_sources(theme, &projection.sources));
        body = body.child(render_diagnostics(theme, &projection.diagnostics));

        div()
            .id("context-inspector")
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.materials.shell)
            .text_color(theme.foreground)
            .child(self.render_header(theme, cx))
            .child(body)
    }

    /// Display the context status and provide manual updates that do not affect the target binding.
    ///
    /// @author kongweiguang
    fn render_header(&mut self, theme: ThemeTokens, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = matches!(&self.agent_state, ContextAgentIndexState::Loading);
        div()
            .id("context-inspector-header")
            .w_full()
            .h(px(48.))
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .bg(theme.panel)
            .child(
                div()
                    .flex_1()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(crate::locale::text("上下文", "Context")),
            )
            .child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(projection_status_label(self.projection.status)),
            )
            .child(
                Button::new("context-inspector-refresh")
                    .compact()
                    .label(if busy {
                        crate::locale::text("同步中…", "Refreshing…")
                    } else {
                        crate::locale::text("刷新", "Refresh")
                    })
                    .disabled(self.agents.is_none())
                    .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| panel.refresh(cx))),
            )
    }

    /// The first screen displays the current actual target. When there is a failure or the target is missing, the status can be clearly distinguished.
    fn render_target_section(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let collapsed = self.section_collapsed(ContextSection::Target);
        let mut section = section_container("context-target", theme).child(section_header(
            ContextSection::Target,
            crate::locale::text("当前目标", "Current target"),
            collapsed,
            cx,
        ));
        if !collapsed {
            section = section.child(section_content(
                "context-target-content",
                theme,
                render_target_card(self, theme, cx),
            ));
        }
        section
    }
}

/// For fixed partition titles, native buttons are used. The folding mechanism only affects the display aspect; no actual application services are recreated as a result.
fn section_header(
    section: ContextSection,
    title: gpui_kit::SharedString,
    collapsed: bool,
    cx: &mut Context<ContextPanel>,
) -> Button {
    Button::new(format!("context-section-{section:?}"))
        .w_full()
        .compact()
        .label(if collapsed {
            crate::locale::text(format!("▸ {title}"), format!("▸ {title}"))
        } else {
            crate::locale::text(format!("▾ {title}"), format!("▾ {title}"))
        })
        .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
            panel.toggle_section(section, cx);
        }))
}

/// All partitions will have the same background color, spacing, and rounded corners. This ensures that both light and dark themes are rendered using semantic tokens.
fn section_container(id: &'static str, theme: ThemeTokens) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .p_2()
        .rounded_md()
        .bg(theme.panel)
}

/// Unify the whitespace within each section to prevent detailed fields from overlapping in the dense right rail.
fn section_content(
    id: &'static str,
    theme: ThemeTokens,
    content: impl IntoElement,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .px_2()
        .py_1()
        .bg(theme.panel)
        .child(content)
}

/// Limit the layout width when displaying labels and values, and allow long paths to wrap automatically.
///
/// @author kongweiguang
fn detail_row(
    label: gpui_kit::SharedString,
    value: impl IntoElement,
    theme: ThemeTokens,
) -> gpui_kit::Div {
    div()
        .w_full()
        .flex()
        .items_start()
        .gap_2()
        .child(
            div()
                .w(px(92.))
                .flex_shrink_0()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(theme.text_xs)
                .text_color(theme.foreground)
                .child(value),
        )
}

/// It is important to clearly indicate the empty status, while still retaining information about the source of the data. Failure to do so could lead to results being marked as “no result”.
///
/// @author kongweiguang
fn empty_note(zh: &'static str, en: &'static str, theme: ThemeTokens) -> gpui_kit::Div {
    div()
        .w_full()
        .px_2()
        .py_1()
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(crate::locale::text(zh, en))
}

/// The host navigation on the Target card only displays results when there is an accurate HostId available. Connections are not matched based on the name of the host.
///
/// @author kongweiguang
fn render_target_card(
    panel: &mut ContextPanel,
    theme: ThemeTokens,
    cx: &mut Context<ContextPanel>,
) -> gpui_kit::AnyElement {
    let target = panel.projection.active_target.clone();
    let Some(target) = target else {
        return empty_note("当前没有可用目标。", "No target is available.", theme)
            .into_any_element();
    };
    if let Some(rdp) = target.rdp.as_ref() {
        let mut card = div()
            .id("context-rdp-target")
            .w_full()
            .flex()
            .flex_col()
            .gap_1();
        for (label, value) in target_rows(rdp) {
            card = card.child(detail_row(label, value, theme));
        }
        return card.into_any_element();
    }
    let mut card = div()
        .id("context-target-card")
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .child(detail_row(
            crate::locale::text("类型", "Kind"),
            crate::locale::text(
                connection_kind_label(target.kind),
                connection_kind_label_en(target.kind),
            ),
            theme,
        ))
        .child(detail_row(
            crate::locale::text("名称", "Name"),
            target.label.clone(),
            theme,
        ));
    if let Some(host_id) = target.host_id.clone() {
        let navigation = ContextNavigationTarget::Host(host_id.clone());
        card = card.child(
            Button::new(format!("context-host-{}", host_id.as_str()))
                .w_full()
                .compact()
                .label(crate::locale::text(
                    format!("主机：{}", host_id.as_str()),
                    format!("Host: {}", host_id.as_str()),
                ))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.emit(ContextPanelEvent::Navigate(navigation.clone()));
                })),
        );
    }
    if let Some(container_id) = target.container_id.as_ref() {
        card = card.child(detail_row(
            crate::locale::text("容器", "Container"),
            container_id.clone(),
            theme,
        ));
    }
    if target.reference.is_some() {
        card = card.child(detail_row(
            crate::locale::text("引用", "Reference"),
            target.reference.clone().unwrap_or_default(),
            theme,
        ));
    }
    card.into_any_element()
}

/// The display of each status uses fixed Chinese-English strings. Lower-level errors and unknown enums are not displayed in the debug mode.
fn projection_status_label(status: ContextProjectionStatus) -> gpui_kit::SharedString {
    match status {
        ContextProjectionStatus::NoWorkspace => crate::locale::text("无工作区", "No workspace"),
        ContextProjectionStatus::Restoring => crate::locale::text("恢复中", "Restoring"),
        ContextProjectionStatus::Ready => crate::locale::text("就绪", "Ready"),
        ContextProjectionStatus::Partial => crate::locale::text("部分数据", "Partial data"),
        ContextProjectionStatus::Unavailable => crate::locale::text("不可用", "Unavailable"),
    }
}

/// The Agent’s status query distinguishes clearly between results that have not been assembled yet, those that are currently being loaded, empty results, and any errors that occur.
fn agent_index_label(state: &ContextAgentIndexState) -> gpui_kit::SharedString {
    match state {
        ContextAgentIndexState::Unavailable => crate::locale::text("不可用", "Unavailable"),
        ContextAgentIndexState::Loading => crate::locale::text("读取中", "Loading"),
        ContextAgentIndexState::Fresh => crate::locale::text("已刷新", "Up to date"),
        ContextAgentIndexState::Failed => crate::locale::text("读取失败", "Read failed"),
    }
}

/// The location tag emphasizes the differences between snapshot and real-time shell states.
fn location_source_label(source: ContextLocationSource) -> gpui_kit::SharedString {
    match source {
        ContextLocationSource::LiveShellIntegration => {
            crate::locale::text("Shell 实时状态", "Live shell state")
        }
        ContextLocationSource::PersistedCurrentDirectory => {
            crate::locale::text("已保存的当前目录", "Persisted current directory")
        }
        ContextLocationSource::ConfiguredStartDirectory => {
            crate::locale::text("启动目录", "Configured start directory")
        }
        ContextLocationSource::WorkspaceFile => crate::locale::text("工作区文件", "Workspace file"),
        ContextLocationSource::Unavailable => crate::locale::text("未采集", "Not collected"),
    }
}

/// The credibility is presented as an independent status, ensuring that users do not treat old CWDs as valid information.
fn location_confidence_label(confidence: ContextLocationConfidence) -> gpui_kit::SharedString {
    match confidence {
        ContextLocationConfidence::High => crate::locale::text("高", "High"),
        ContextLocationConfidence::Medium => crate::locale::text("中", "Medium"),
        ContextLocationConfidence::Low => crate::locale::text("低", "Low"),
        ContextLocationConfidence::Unknown => crate::locale::text("未知", "Unknown"),
    }
}

/// The connection status is fixed and neutral; no abnormal messages or host credentials are displayed.
fn connection_status_label(status: ContextConnectionStatus) -> gpui_kit::SharedString {
    match status {
        ContextConnectionStatus::Ready => crate::locale::text("就绪", "Ready"),
        ContextConnectionStatus::Starting => crate::locale::text("启动中", "Starting"),
        ContextConnectionStatus::Restoring => crate::locale::text("恢复中", "Restoring"),
        ContextConnectionStatus::Closing => crate::locale::text("关闭中", "Closing"),
        ContextConnectionStatus::Failed => crate::locale::text("失败", "Failed"),
        ContextConnectionStatus::Offline => crate::locale::text("离线", "Offline"),
    }
}

/// The status of the list source ensures that “Stale” or “Error” entries are not mixed together with those that are still available.
fn source_status_label(status: ContextSourceStatus) -> gpui_kit::SharedString {
    match status {
        ContextSourceStatus::Available => crate::locale::text("可用", "Available"),
        ContextSourceStatus::Loading => crate::locale::text("读取中", "Loading"),
        ContextSourceStatus::Stale => crate::locale::text("已过期", "Stale"),
        ContextSourceStatus::Unavailable => crate::locale::text("未接入", "Unavailable"),
        ContextSourceStatus::Error => crate::locale::text("错误", "Error"),
    }
}

/// The sources of Runtime data are listed individually, to avoid assigning default values to those states that have not been collected yet.
fn render_sources(
    theme: ThemeTokens,
    sources: &[super::projection::ContextSourceSummary],
) -> impl IntoElement {
    let mut content = div()
        .id("context-sources")
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .p_3()
        .rounded_md()
        .bg(theme.panel)
        .child(
            div()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .child(crate::locale::text("数据新鲜度", "Data freshness")),
        );
    if sources.is_empty() {
        content = content.child(empty_note(
            "没有可报告的数据来源。",
            "No data sources are reported.",
            theme,
        ));
    } else {
        for source in sources {
            let updated = source.updated_at.as_deref().unwrap_or("—");
            content = content.child(detail_row(
                crate::locale::text(source.source.clone(), source.source.clone()),
                crate::locale::text(
                    format!("{} · {updated}", source_status_label(source.status)),
                    format!("{} · {updated}", source_status_label(source.status)),
                ),
                theme,
            ));
        }
    }
    content
}

/// Diagnoses are presented using a fixed severity scale. The summary information comes solely from the security classification descriptions related to the root element.
///
/// @author kongweiguang
fn render_diagnostics(
    theme: ThemeTokens,
    diagnostics: &[super::projection::ContextDiagnosticSummary],
) -> impl IntoElement {
    let mut content = div()
        .id("context-diagnostics")
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .p_3()
        .rounded_md()
        .bg(theme.panel)
        .child(
            div()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .child(crate::locale::text("诊断", "Diagnostics")),
        );
    if diagnostics.is_empty() {
        content = content.child(empty_note("没有诊断项。", "No diagnostics.", theme));
    } else {
        for diagnostic in diagnostics {
            let severity = match diagnostic.severity {
                ContextDiagnosticSeverity::Info => crate::locale::text("信息", "Info"),
                ContextDiagnosticSeverity::Warning => crate::locale::text("警告", "Warning"),
                ContextDiagnosticSeverity::Error => crate::locale::text("错误", "Error"),
            };
            content = content.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .px_2()
                    .py_1()
                    .text_size(theme.text_xs)
                    .text_color(if diagnostic.severity == ContextDiagnosticSeverity::Error {
                        theme.error
                    } else {
                        theme.foreground
                    })
                    .child(format!("{} · {}", severity, diagnostic.code))
                    .child(
                        div()
                            .min_w(px(0.))
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(diagnostic.summary.clone()),
                    ),
            );
        }
    }
    content
}

/// The status of the security index is clearly stated in the description. Thus, the value “not connected” will not be misinterpreted as “empty after scanning”.
fn artifact_index_label(state: &ContextArtifactIndexState) -> gpui_kit::SharedString {
    match state {
        ContextArtifactIndexState::Available => crate::locale::text("可用", "Available"),
        ContextArtifactIndexState::Partial => crate::locale::text("部分结果", "Partial results"),
        ContextArtifactIndexState::Loading => crate::locale::text("读取中", "Loading"),
        ContextArtifactIndexState::Stale => crate::locale::text("已过期", "Stale"),
        ContextArtifactIndexState::NotConnected => crate::locale::text("未接入", "Not connected"),
        ContextArtifactIndexState::Unavailable => crate::locale::text("不可用", "Unavailable"),
    }
}

/// The safe discovery interface only displays categories and masked titles. The actual command text or terminal output is not included in the context information.
fn artifact_category_label(category: ContextArtifactCategory) -> &'static str {
    match category {
        ContextArtifactCategory::Link => "链接",
        ContextArtifactCategory::Command => "命令",
    }
}

/// The English-designed typography styles correspond precisely to the Chinese-label descriptions.
fn artifact_category_label_en(category: ContextArtifactCategory) -> &'static str {
    match category {
        ContextArtifactCategory::Link => "Link",
        ContextArtifactCategory::Command => "Command",
    }
}

/// The status of an agent’s lifecycle is separate from its association with a target. Therefore, the “target stale” status will not affect the CLI lifecycle settings.
fn agent_lifecycle_label(lifecycle: ContextAgentLifecycle) -> gpui_kit::SharedString {
    match lifecycle {
        ContextAgentLifecycle::Running => crate::locale::text("运行中", "Running"),
        ContextAgentLifecycle::ReadyToResume => crate::locale::text("可继续", "Ready to resume"),
        ContextAgentLifecycle::Exited => crate::locale::text("已退出", "Exited"),
        ContextAgentLifecycle::Stale => crate::locale::text("状态未知", "Stale"),
        ContextAgentLifecycle::RecoveryPending => crate::locale::text("待核对", "Recovery pending"),
        ContextAgentLifecycle::Archived => crate::locale::text("已归档", "Archived"),
    }
}

/// English Agent lifecycle labels are stable user-facing strings, not Debug output.
fn agent_lifecycle_label_en(lifecycle: ContextAgentLifecycle) -> &'static str {
    match lifecycle {
        ContextAgentLifecycle::Running => "Running",
        ContextAgentLifecycle::ReadyToResume => "Ready to resume",
        ContextAgentLifecycle::Exited => "Exited",
        ContextAgentLifecycle::Stale => "Stale",
        ContextAgentLifecycle::RecoveryPending => "Recovery pending",
        ContextAgentLifecycle::Archived => "Archived",
    }
}

/// Target type uses a fixed localized table and never derives labels from raw protocol values.
fn connection_kind_label(kind: ContextConnectionKind) -> &'static str {
    match kind {
        ContextConnectionKind::Terminal => "终端",
        ContextConnectionKind::Local => "本地",
        ContextConnectionKind::Ssh => "SSH",
        ContextConnectionKind::Rdp => "RDP",
        ContextConnectionKind::Telnet => "Telnet",
        ContextConnectionKind::Serial => "串口",
        ContextConnectionKind::Container => "容器",
        ContextConnectionKind::FileWorkspace => "文件工作区",
        ContextConnectionKind::Unsupported => "未支持",
    }
}

/// The labels now display the text associated with each identifier, allowing for a clearer separation between the text itself and the identifiers used during persistence.
fn connection_kind_label_en(kind: ContextConnectionKind) -> &'static str {
    match kind {
        ContextConnectionKind::Terminal => "Terminal",
        ContextConnectionKind::Local => "Local",
        ContextConnectionKind::Ssh => "SSH",
        ContextConnectionKind::Rdp => "RDP",
        ContextConnectionKind::Telnet => "Telnet",
        ContextConnectionKind::Serial => "Serial",
        ContextConnectionKind::Container => "Container",
        ContextConnectionKind::FileWorkspace => "File workspace",
        ContextConnectionKind::Unsupported => "Unsupported",
    }
}
