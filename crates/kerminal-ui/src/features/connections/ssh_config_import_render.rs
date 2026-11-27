//! SSH Config 导入向导的布局、状态反馈与固定底栏。
//!
//! @author kongweiguang

use super::{Phase, SshConfigImportDialog};
use crate::theme::ThemeTokens;
use gpui_kit::{
    App, ClickEvent, Context, Entity, IntoElement, Render, Window,
    component::{
        Disableable as _,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        input::Input,
    },
    div,
    prelude::*,
    rems,
};

impl Render for SshConfigImportDialog {
    /// 保持路径、列表和操作区的固定结构；扫描与提交只改变按钮状态和结果摘要。
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let busy = self.phase != Phase::Idle || self.picking;
        let importing = self.phase == Phase::Importing;
        let preview = self.preview.clone().unwrap_or_default();
        let selected = self.selected.clone();
        let all_selected = !preview.candidates.is_empty()
            && preview
                .candidates
                .iter()
                .all(|entry| selected.contains(&entry.name));
        let show_details = self.details_expanded;
        let mut body = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap)
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .child(
                        Input::new(&self.path)
                            .flex_1()
                            .min_w_0()
                            .disabled(importing || self.unknown)
                            .bg(theme.field_surface())
                            .border_color(theme.strong_border())
                            .rounded(theme.control_radius)
                            .accessibility_id("ssh-config-import-path")
                            .aria_label(crate::locale::text("SSH Config 路径", "SSH Config path")),
                    )
                    .child(
                        Button::new("ssh-config-choose")
                            .debug_selector(|| "ssh-config-choose".into())
                            .compact()
                            .outline()
                            .label(crate::locale::text("选择文件…", "Choose file…"))
                            .disabled(importing || self.unknown || self.picking)
                            .on_click(
                                cx.listener(|dialog, _: &ClickEvent, _, cx| dialog.choose_file(cx)),
                            ),
                    )
                    .child(
                        Button::new("ssh-config-scan")
                            .debug_selector(|| "ssh-config-scan".into())
                            .compact()
                            .outline()
                            .label(crate::locale::text("扫描", "Scan"))
                            .loading(self.phase == Phase::Scanning)
                            .disabled(busy || self.unknown)
                            .on_click(cx.listener(|dialog, _: &ClickEvent, _, cx| dialog.scan(cx))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .child(div().text_size(theme.text_sm).child(crate::locale::text(
                        format!("可导入 {} 项", preview.candidates.len()),
                        format!("{} available", preview.candidates.len()),
                    )))
                    .child(
                        Button::new("ssh-config-select-all")
                            .compact()
                            .ghost()
                            .label(if all_selected {
                                crate::locale::text("取消全选", "Clear selection")
                            } else {
                                crate::locale::text("全选", "Select all")
                            })
                            .disabled(busy || self.unknown || preview.candidates.is_empty())
                            .on_click(cx.listener(move |dialog, _: &ClickEvent, _, cx| {
                                if all_selected {
                                    dialog.selected.clear();
                                } else if let Some(preview) = &dialog.preview {
                                    dialog.selected = preview
                                        .candidates
                                        .iter()
                                        .map(|entry| entry.name.clone())
                                        .collect();
                                }
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id("ssh-config-import-list")
                    .w_full()
                    .h(rems(14.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(preview.candidates.iter().map(|entry| {
                        let name = entry.name.clone();
                        let checked = selected.contains(&name);
                        let endpoint = format!(
                            "{}@{}:{}",
                            entry.endpoint.username, entry.endpoint.host, entry.endpoint.port
                        );
                        let badges = [
                            (!entry.jump_hosts.is_empty()).then_some("Jump"),
                            entry.forward_agent.then_some("Agent"),
                        ]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" · ");
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap)
                            .child(
                                Checkbox::new(format!("ssh-import-select-{name}"))
                                    .checked(checked)
                                    .disabled(busy || self.unknown)
                                    .accessibility_label(crate::locale::text(
                                        format!("选择 {}", name),
                                        format!("Select {}", name),
                                    ))
                                    .on_change(cx.listener(
                                        move |dialog, checked: &bool, _, cx| {
                                            if *checked {
                                                dialog.selected.insert(name.clone());
                                            } else {
                                                dialog.selected.remove(&name);
                                            }
                                            cx.notify();
                                        },
                                    )),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(div().truncate().child(entry.name.clone()))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(theme.text_xs)
                                            .text_color(theme.muted)
                                            .child(endpoint),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(badges),
                            )
                    })),
            );
        if !preview.conflicts.is_empty() || !preview.skipped.is_empty() {
            let count = preview.conflicts.len() + preview.skipped.len();
            body = body.child(
                Button::new("ssh-config-details")
                    .compact()
                    .ghost()
                    .label(crate::locale::text(
                        format!("冲突和忽略项（{count}）"),
                        format!("Conflicts and skipped ({count})"),
                    ))
                    .on_click(cx.listener(|dialog, _: &ClickEvent, _, cx| {
                        dialog.details_expanded = !dialog.details_expanded;
                        cx.notify();
                    })),
            );
            if show_details {
                body = body.child(
                    div()
                        .id("ssh-config-skipped-list")
                        .max_h(rems(7.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(preview.conflicts.iter().map(|item| {
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(format!("{}：{}", item.entry.name, item.reason))
                        }))
                        .children(preview.skipped.iter().map(|item| {
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(format!("{}：{}", item.name, item.reason))
                        })),
                );
            }
        }
        body = body
            .child(
                div()
                    .min_h(theme.metrics.control_height)
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(self.status.clone().unwrap_or_default()),
            )
            .when_some(self.error.clone(), |body, error| {
                body.child(
                    div()
                        .id("ssh-config-error-details")
                        .max_h(rems(5.))
                        .overflow_y_scroll()
                        .text_size(theme.text_xs)
                        .text_color(theme.error)
                        .child(error),
                )
            })
            .when(
                self.unknown && !self.unknown_unidentified && !self.unknown_targets.is_empty(),
                |body| {
                    body.child(
                        Button::new("ssh-config-readback")
                            .compact()
                            .outline()
                            .label(crate::locale::text("读回核对", "Read back"))
                            .disabled(busy)
                            .on_click(cx.listener(|dialog, _: &ClickEvent, _, cx| {
                                dialog.readback_unknown(cx)
                            })),
                    )
                },
            );
        body
    }
}

/// 底栏不参与正文滚动；读取同一实体状态以保持忙碌门禁与焦点行为一致。
/// @author kongweiguang
pub(super) fn render_dialog_footer(
    dialog: Entity<SshConfigImportDialog>,
    theme: ThemeTokens,
    app: &mut App,
) -> impl IntoElement {
    let state = dialog.read(app);
    let close_blocked = state.close_blocked();
    let importing = state.phase == Phase::Importing;
    let disabled =
        state.phase != Phase::Idle || state.picking || state.unknown || state.selected.is_empty();
    let close = dialog.clone();
    crate::ui_surface::dialog_actions(theme)
        .w_full()
        .child(
            Button::new("ssh-config-cancel")
                .debug_selector(|| "ssh-config-cancel".into())
                .compact()
                .outline()
                .label(crate::locale::text("关闭", "Close"))
                .disabled(close_blocked)
                .on_click(move |_, window, app| {
                    close.update(app, |dialog, cx| dialog.dismiss(window, cx))
                }),
        )
        .child(
            Button::new("ssh-config-import")
                .debug_selector(|| "ssh-config-import".into())
                .compact()
                .primary()
                .label(crate::locale::text("导入选中项", "Import selected"))
                .loading(importing)
                .disabled(disabled)
                .on_click(move |_, _, app| {
                    dialog.update(app, |dialog, cx| dialog.import_selected(cx))
                }),
        )
}
