//! GPUI SFTP 设置页：采用统一限宽表单原语，保留基础并发与可折叠的高级传输参数。
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, Entity, IntoElement, SharedString, Window, component::input::InputState,
    div, prelude::*, px,
};

use crate::theme::ThemeTokens;

use super::{
    layout::{
        settings_block, settings_disclosure, settings_field, settings_group, settings_group_body,
        settings_page_header, settings_readable_width, settings_scroll_page,
        settings_section_heading,
    },
    panel::PreferencesPanel,
};

impl PreferencesPanel {
    /// 搜索命中高级参数时先展开折叠区，避免焦点落在不可见控件上。
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn reveal_sftp_advanced(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if !self.sftp_advanced_open {
            self.sftp_advanced_open = true;
            cx.notify();
        }
    }

    /// 复用原输入实体保留数字编辑中间态；按随 `rem` 缩放的真实可读宽度决策 1/2/3 列网格，
    /// 并允许只读恢复或冲突态下继续展开查看高级参数（内部输入框仍按 `locked` 禁用）。
    ///
    /// @author kongweiguang
    pub(super) fn render_sftp(
        &mut self,
        theme: ThemeTokens,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return self.render_settings_loading(theme).into_any_element();
        };
        let locked = self.settings_controls_locked();
        let rem = window.rem_size().as_f32().max(12.0);
        let readable_width = settings_readable_width(&self.content_scroll, window);
        let concurrency_cols = if readable_width >= rem * 30.0 { 2 } else { 1 };
        let advanced_cols = if readable_width >= rem * 41.0 {
            3
        } else if readable_width >= rem * 30.0 {
            2
        } else {
            1
        };
        let sftp = settings.sftp;
        let timeout_summary = format_idle_timeout_summary(sftp.idle_timeout_seconds);
        let has_issues = !self.settings_issues.is_empty() || !self.settings_input_errors.is_empty();

        let advanced_body = div()
            .w_full()
            .min_w(px(0.))
            .grid()
            .grid_cols(advanced_cols)
            .gap(theme.metrics.gap * 1.5)
            .child(
                div()
                    .id("sftp-pipeline-depth")
                    .min_w(px(0.))
                    .child(sftp_number_setting(
                        crate::locale::text("流水线深度", "Pipeline depth"),
                        &self.settings_inputs.sftp_pipeline_depth,
                        None,
                        Some(crate::locale::text(
                            "提高吞吐，也增加压力。",
                            "Higher throughput increases load.",
                        )),
                        locked,
                        theme,
                    )),
            )
            .child(
                div()
                    .id("sftp-packet-bytes")
                    .min_w(px(0.))
                    .child(sftp_number_setting(
                        crate::locale::text("最大包大小", "Maximum packet size"),
                        &self.settings_inputs.sftp_packet_bytes,
                        Some("M".into()),
                        Some(crate::locale::text(
                            "单位 M；0.25 = 256K。",
                            "Unit M; 0.25 = 256K.",
                        )),
                        locked,
                        theme,
                    )),
            )
            .child(
                div()
                    .id("sftp-idle-timeout")
                    .min_w(px(0.))
                    .child(sftp_number_setting(
                        crate::locale::text("无进度超时", "No-progress timeout"),
                        &self.settings_inputs.sftp_idle_timeout,
                        Some(crate::locale::text("秒", "sec")),
                        Some(crate::locale::text(
                            "仅在连续无数据时停止，不限制文件大小或总时长。",
                            "Stops only after a period without data; file size and total duration are unlimited.",
                        )),
                        locked,
                        theme,
                    )),
            )
            .into_any_element();

        settings_scroll_page("preferences-sftp", &self.content_scroll, theme)
            .child(
                settings_block()
                    .gap(theme.metrics.section_gap)
                    .child(settings_page_header(
                        crate::locale::text("SFTP", "SFTP"),
                        Some(crate::locale::text(
                            "控制文件传输并发、吞吐与超时策略；参数仅影响新任务。",
                            "Control transfer concurrency, throughput, and timeouts. Settings apply to new transfers only.",
                        )),
                        None,
                        theme,
                    ))
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(theme.metrics.gap)
                            .child(settings_section_heading(
                                crate::locale::text("并发控制", "Concurrency"),
                                None,
                                theme,
                            ))
                            .child(
                                settings_group(theme).child(
                                    settings_group_body(theme).child(
                                        div()
                                            .w_full()
                                            .min_w(px(0.))
                                            .grid()
                                            .grid_cols(concurrency_cols)
                                            .gap(theme.metrics.gap * 1.5)
                                            .child(
                                                div()
                                                    .id("sftp-global-transfers")
                                                    .min_w(px(0.))
                                                    .child(sftp_number_setting(
                                                        crate::locale::text(
                                                            "全局传输并发",
                                                            "Global transfers",
                                                        ),
                                                        &self.settings_inputs.sftp_global_transfers,
                                                        None,
                                                        Some(crate::locale::text(
                                                            "所有任务共享。",
                                                            "Shared by all transfers.",
                                                        )),
                                                        locked,
                                                        theme,
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .id("sftp-host-transfers")
                                                    .min_w(px(0.))
                                                    .child(sftp_number_setting(
                                                        crate::locale::text(
                                                            "单主机并发",
                                                            "Per-host transfers",
                                                        ),
                                                        &self.settings_inputs.sftp_host_transfers,
                                                        None,
                                                        Some(crate::locale::text(
                                                            "限制单机压力。",
                                                            "Limits load on one host.",
                                                        )),
                                                        locked,
                                                        theme,
                                                    )),
                                            ),
                                    ),
                                ),
                            ),
                    ),
            )
            .child(settings_block().child(settings_disclosure(
                super::layout::SettingsDisclosureSpec {
                    button_id: "preferences-sftp-advanced".into(),
                    title: crate::locale::text("高级传输参数", "Advanced transfer settings"),
                    summary: Some(timeout_summary),
                    expanded: self.sftp_advanced_open,
                    disabled: false,
                },
                cx.listener(|panel, _: &ClickEvent, _, cx| {
                    panel.sftp_advanced_open = !panel.sftp_advanced_open;
                    cx.notify();
                }),
                Some(advanced_body),
                theme,
                cx,
            )))
            .when(has_issues, |page| {
                page.child(
                    settings_block()
                        .gap(theme.metrics.gap / 2.)
                        .children(
                            self.settings_issues
                                .iter()
                                .map(|issue| super::render_settings::settings_issue_row(issue, theme)),
                        )
                        .children(
                            self.settings_input_errors
                                .values()
                                .map(|message| super::render_settings::issue_row(message, theme)),
                        ),
                )
            })
            .child(settings_block().child(self.render_save_notice(theme)))
            .into_any_element()
    }
}

/// 普通单行 Input 复用既有 InputState 订阅与统一控件高度，保留原始文本、校验和自动保存边界。
///
/// @author kongweiguang
fn sftp_number_setting(
    label: SharedString,
    input: &Entity<InputState>,
    suffix: Option<SharedString>,
    help: Option<SharedString>,
    disabled: bool,
    theme: ThemeTokens,
) -> impl IntoElement {
    let field = super::render_settings::settings_input(input, theme)
        .disabled(disabled)
        .aria_label(label.clone())
        .when_some(suffix, |field, suffix| {
            field.suffix(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(suffix),
            )
        });
    let field = gpui_kit::Styled::h(field, theme.metrics.control_height).w_full();

    settings_field(label, field, help, theme)
}

/// 用“无进度保护”描述 idle timeout，避免被误解为限制传输总时长。
///
/// @author kongweiguang
fn format_idle_timeout_summary(seconds: u16) -> SharedString {
    let (zh, en) = if seconds.is_multiple_of(60) {
        (
            format!("{} 分钟无进度保护", seconds / 60),
            format!("{} min no-progress protection", seconds / 60),
        )
    } else {
        (
            format!("{seconds} 秒无进度保护"),
            format!("{seconds} sec no-progress protection"),
        )
    };
    crate::locale::text(
        format!("总时长不限 · {zh}"),
        format!("No total duration limit · {en}"),
    )
}
