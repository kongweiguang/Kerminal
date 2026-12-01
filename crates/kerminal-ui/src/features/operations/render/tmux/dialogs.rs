//! tmux 创建、重命名与结束会话弹框渲染；渲染期只读输入状态，非就绪或待核对时提供显式恢复入口。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, IntoElement, Pixels, SharedString,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable,
        button::{Button, ButtonVariants},
        input::{Input, InputState},
    },
    div,
    prelude::*,
    px, relative,
};

use super::super::{OperationsView, SectionPhase};
use super::tmux_session_name;
use crate::theme::ThemeTokens;

/// 完整运维页弹框内容区宽度预算。
const TMUX_DIALOG_MAX_WIDTH: Pixels = px(448.);
/// 固定右栏弹框内容区宽度预算，与根模态 `root_confirmation_max_width` 对齐。
const TMUX_PANEL_DIALOG_MAX_WIDTH: Pixels = px(576.);
/// 弹框动作区窄窗纵向堆叠断点。
const TMUX_DIALOG_STACK_BREAKPOINT: f32 = 340.;

impl OperationsView {
    /// Root 统一拥有遮罩、焦点与关闭语义；此方法只从既有 tmux 意图投影紧凑内容，
    /// 让失败继续留在同一输入草稿中，并让结束确认使用根层冻结目标的提交门禁。
    ///
    /// @author kongweiguang
    pub(in crate::features::operations) fn render_tmux_dialog(
        &self,
        theme: ThemeTokens,
        available_width: f32,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.section_selection.is_fixed() {
            return self.render_tmux_panel_dialog(theme, available_width, cx);
        }

        if let Some(session_id) = self.tmux_pending_kill.as_deref() {
            let session_name = self.tmux_dialog_session_display_name(session_id);
            return Some(
                tmux_dialog_frame(
                    "tmux-end-session-dialog",
                    TmuxDialogCopy {
                        title: crate::locale::text("结束 tmux 会话", "End tmux session"),
                        message: crate::locale::text(
                            format!(
                                "会话：{session_name}\n\n结束后会断开所有客户端并停止会话内正在运行的任务。此操作无法撤销。"
                            ),
                            format!(
                                "Session: {session_name}\n\nEnding it disconnects all clients and stops tasks running in the session. This cannot be undone."
                            ),
                        ),
                    },
                    self.status.clone(),
                    true,
                    theme,
                    available_width,
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .when(available_width < TMUX_DIALOG_STACK_BREAKPOINT, |row| {
                            row.flex_col().items_stretch()
                        })
                        .when(available_width >= TMUX_DIALOG_STACK_BREAKPOINT, |row| {
                            row.items_center().justify_end()
                        })
                        .gap(theme.metrics.gap)
                        .child(tmux_dialog_refresh_button(
                            self.busy,
                            self.tmux.phase() == SectionPhase::Loading,
                            theme,
                            cx,
                        ))
                        .child(tmux_dialog_cancel_button(self, cx))
                        .child(
                            Button::new("tmux-end-session-confirm")
                                .compact()
                                .danger()
                                .icon(IconName::Trash)
                                .label(crate::locale::text("结束会话", "End session"))
                                .disabled(!self.tmux_dialog_submission_enabled())
                                .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                    view.confirm_root_confirmation(cx)
                                })),
                        ),
                )
                .into_any_element(),
            );
        }

        if let Some(session_id) = self.tmux_rename_target.as_deref() {
            let Some(inputs) = self.inputs.as_ref() else {
                return Some(
                    tmux_dialog_frame(
                        "tmux-rename-dialog",
                        TmuxDialogCopy {
                            title: crate::locale::text("重命名 tmux 会话", "Rename tmux session"),
                            message: crate::locale::text(
                                "输入状态尚未初始化。关闭对话框后重新打开即可恢复。",
                                "The input state is unavailable. Close this dialog and reopen it to retry.",
                            ),
                        },
                        None,
                        false,
                        theme,
                        available_width,
                        div()
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap)
                            .child(tmux_dialog_refresh_button(
                                self.busy,
                                self.tmux.phase() == SectionPhase::Loading,
                                theme,
                                cx,
                            ))
                            .child(tmux_dialog_cancel_button(self, cx)),
                    )
                    .into_any_element(),
                );
            };
            let current_name = self.tmux_dialog_session_display_name(session_id);
            let name_is_empty = inputs.tmux_rename.read(cx).value().trim().is_empty();
            let feedback = self.status.clone();
            let content = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(theme.metrics.gap * 1.5)
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(crate::locale::text(
                            format!("当前名称：{current_name}。重命名不会关闭会话。"),
                            format!(
                                "Current name: {current_name}. Renaming does not close the session."
                            ),
                        )),
                )
                .child(Input::new(&inputs.tmux_rename).w_full())
                .when_some(feedback, |content, message| {
                    content.child(tmux_dialog_feedback(message, theme))
                })
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .when(available_width < TMUX_DIALOG_STACK_BREAKPOINT, |row| {
                            row.flex_col().items_stretch()
                        })
                        .when(available_width >= TMUX_DIALOG_STACK_BREAKPOINT, |row| {
                            row.items_center().justify_end()
                        })
                        .gap(theme.metrics.gap)
                        .child(tmux_dialog_refresh_button(
                            self.busy,
                            self.tmux.phase() == SectionPhase::Loading,
                            theme,
                            cx,
                        ))
                        .child(tmux_dialog_cancel_button(self, cx))
                        .child(
                            Button::new("tmux-rename-confirm")
                                .compact()
                                .primary()
                                .icon(IconName::Check)
                                .label(crate::locale::text("保存名称", "Save name"))
                                .disabled(name_is_empty || !self.tmux_dialog_submission_enabled())
                                .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                    view.rename_tmux_session(cx)
                                })),
                        ),
                );
            return Some(
                tmux_dialog_card(
                    "tmux-rename-dialog",
                    crate::locale::text("重命名 tmux 会话", "Rename tmux session"),
                    content,
                    theme,
                )
                .into_any_element(),
            );
        }

        if self.tmux_create_form_open {
            let Some(inputs) = self.inputs.as_ref() else {
                return Some(
                    tmux_dialog_frame(
                        "tmux-create-dialog",
                        TmuxDialogCopy {
                            title: crate::locale::text("新建 tmux 会话", "Create tmux session"),
                            message: crate::locale::text(
                                "输入状态尚未初始化。关闭对话框后重新打开即可恢复。",
                                "The input state is unavailable. Close this dialog and reopen it to retry.",
                            ),
                        },
                        None,
                        false,
                        theme,
                        available_width,
                        div()
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap)
                            .child(tmux_dialog_refresh_button(
                                self.busy,
                                self.tmux.phase() == SectionPhase::Loading,
                                theme,
                                cx,
                            ))
                            .child(tmux_dialog_cancel_button(self, cx)),
                    )
                    .into_any_element(),
                );
            };
            let name_is_empty = inputs.tmux_name.read(cx).value().trim().is_empty();
            let create_enabled = super::super::super::actions::tmux_session_creation_enabled(
                self.busy,
                self.tmux_target_available(),
                self.tmux.data().map(|snapshot| &snapshot.capability),
            );
            let feedback = self.status.clone();
            let content = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(theme.metrics.gap * 1.5)
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(crate::locale::text(
                            "会话将在当前目标上创建；名称必填，工作目录可选。",
                            "The session will be created on the current target. Name is required; working directory is optional.",
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme.metrics.gap / 2.)
                        .child(tmux_dialog_field_label(
                            crate::locale::text("名称", "Name"),
                            theme,
                        ))
                        .child(Input::new(&inputs.tmux_name).w_full()),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme.metrics.gap / 2.)
                        .child(tmux_dialog_field_label(
                            crate::locale::text("工作目录（可选）", "Working directory (optional)"),
                            theme,
                        ))
                        .child(Input::new(&inputs.tmux_working_directory).w_full()),
                )
                .when_some(feedback, |content, message| {
                    content.child(tmux_dialog_feedback(message, theme))
                })
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .when(available_width < TMUX_DIALOG_STACK_BREAKPOINT, |row| {
                            row.flex_col().items_stretch()
                        })
                        .when(available_width >= TMUX_DIALOG_STACK_BREAKPOINT, |row| {
                            row.items_center().justify_end()
                        })
                        .gap(theme.metrics.gap)
                        .child(tmux_dialog_refresh_button(
                            self.busy,
                            self.tmux.phase() == SectionPhase::Loading,
                            theme,
                            cx,
                        ))
                        .child(tmux_dialog_cancel_button(self, cx))
                        .child(
                            Button::new("tmux-create-confirm")
                                .compact()
                                .primary()
                                .icon(IconName::Plus)
                                .label(crate::locale::text("创建会话", "Create session"))
                                .disabled(
                                    name_is_empty
                                        || !self.tmux_dialog_submission_enabled()
                                        || !create_enabled,
                                )
                                .on_click(cx.listener(|view, _: &ClickEvent, _, cx| {
                                    view.create_tmux_session(cx)
                                })),
                        ),
                );
            return Some(
                tmux_dialog_card(
                    "tmux-create-dialog",
                    crate::locale::text("新建 tmux 会话", "Create tmux session"),
                    content,
                    theme,
                )
                .into_any_element(),
            );
        }

        None
    }

    /// 固定右栏弹框只读访问输入状态，并在快照非就绪或待核对时显式提供「重新核对」入口解除死胡同。
    ///
    /// @author kongweiguang
    fn render_tmux_panel_dialog(
        &self,
        theme: ThemeTokens,
        available_width: f32,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let submission_enabled = self.tmux_dialog_submission_enabled();
        let show_recheck = tmux_panel_dialog_needs_recheck(
            self.tmux.phase(),
            self.status.is_some(),
            submission_enabled,
            self.busy,
        );
        let loading = self.tmux.phase() == SectionPhase::Loading;

        if let Some(session_id) = self.tmux_pending_kill.as_deref() {
            let session_name = self.tmux_dialog_session_display_name(session_id);
            let confirm = Button::new("tmux-panel-end-session-confirm")
                .compact()
                .danger()
                .icon(IconName::Trash)
                .label(crate::locale::text("结束会话", "End session"))
                .disabled(!submission_enabled)
                .on_click(
                    cx.listener(|view, _: &ClickEvent, _, cx| view.confirm_root_confirmation(cx)),
                );
            let content = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(theme.metrics.gap * 1.5)
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(crate::locale::text(
                            "会话中的运行任务会一并停止，且无法从 Kerminal 恢复。",
                            "Running tasks in this session will stop, and Kerminal cannot restore it.",
                        )),
                )
                .when_some(self.status.clone(), |content, message| {
                    content.child(tmux_dialog_feedback(message, theme))
                });
            let actions = tmux_panel_dialog_actions(
                available_width,
                theme,
                show_recheck.then(|| tmux_dialog_recheck_button(self.busy, loading, cx)),
                tmux_dialog_cancel_button(self, cx),
                confirm,
            );
            return Some(
                tmux_panel_dialog_shell(
                    "tmux-panel-end-session-dialog",
                    crate::locale::text("结束 tmux 会话", "End tmux session"),
                    Some(crate::locale::text(
                        format!("将结束会话“{session_name}”。"),
                        format!("End session “{session_name}”."),
                    )),
                    content,
                    actions,
                    tmux_panel_dialog_close_button(self, theme, cx),
                    theme,
                )
                .into_any_element(),
            );
        }

        if self.tmux_rename_target.is_some() {
            let Some(inputs) = self.inputs.as_ref() else {
                return Some(
                    tmux_panel_input_unavailable_dialog(
                        "tmux-panel-rename-dialog",
                        crate::locale::text("重命名 tmux 会话", "Rename tmux session"),
                        self,
                        theme,
                        cx,
                    )
                    .into_any_element(),
                );
            };
            let name_is_empty = inputs.tmux_rename.read(cx).value().trim().is_empty();
            let save = Button::new("tmux-panel-rename-confirm")
                .compact()
                .primary()
                .icon(IconName::Check)
                .label(crate::locale::text("保存", "Save"))
                .disabled(name_is_empty || !submission_enabled)
                .on_click(cx.listener(|view, _: &ClickEvent, _, cx| view.rename_tmux_session(cx)));
            let content = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(theme.metrics.gap / 2.)
                .child(tmux_panel_dialog_field_label(
                    crate::locale::text("会话名称", "Session name"),
                    theme,
                ))
                .child(tmux_panel_dialog_input(
                    &inputs.tmux_rename,
                    theme,
                    cx.theme().font_family.clone(),
                ))
                .when_some(self.status.clone(), |content, message| {
                    content.child(tmux_dialog_feedback(message, theme))
                });
            let actions = tmux_panel_dialog_actions(
                available_width,
                theme,
                show_recheck.then(|| tmux_dialog_recheck_button(self.busy, loading, cx)),
                tmux_dialog_cancel_button(self, cx),
                save,
            );
            return Some(
                tmux_panel_dialog_shell(
                    "tmux-panel-rename-dialog",
                    crate::locale::text("重命名 tmux 会话", "Rename tmux session"),
                    None,
                    content,
                    actions,
                    tmux_panel_dialog_close_button(self, theme, cx),
                    theme,
                )
                .into_any_element(),
            );
        }

        if self.tmux_create_form_open {
            let Some(inputs) = self.inputs.as_ref() else {
                return Some(
                    tmux_panel_input_unavailable_dialog(
                        "tmux-panel-create-dialog",
                        crate::locale::text("新建 tmux 会话", "Create tmux session"),
                        self,
                        theme,
                        cx,
                    )
                    .into_any_element(),
                );
            };
            let name_is_empty = inputs.tmux_name.read(cx).value().trim().is_empty();
            let create_enabled = super::super::super::actions::tmux_session_creation_enabled(
                self.busy,
                self.tmux_target_available(),
                self.tmux.data().map(|snapshot| &snapshot.capability),
            );
            let create = Button::new("tmux-panel-create-confirm")
                .compact()
                .primary()
                .icon(IconName::Check)
                .label(crate::locale::text("创建", "Create"))
                .disabled(name_is_empty || !submission_enabled || !create_enabled)
                .on_click(cx.listener(|view, _: &ClickEvent, _, cx| view.create_tmux_session(cx)));
            let content = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(theme.metrics.gap / 2.)
                .child(tmux_panel_dialog_field_label(
                    crate::locale::text("会话名称", "Session name"),
                    theme,
                ))
                .child(tmux_panel_dialog_input(
                    &inputs.tmux_name,
                    theme,
                    cx.theme().font_family.clone(),
                ))
                .when_some(self.status.clone(), |content, message| {
                    content.child(tmux_dialog_feedback(message, theme))
                });
            let actions = tmux_panel_dialog_actions(
                available_width,
                theme,
                show_recheck.then(|| tmux_dialog_recheck_button(self.busy, loading, cx)),
                tmux_dialog_cancel_button(self, cx),
                create,
            );
            return Some(
                tmux_panel_dialog_shell(
                    "tmux-panel-create-dialog",
                    crate::locale::text("新建 tmux 会话", "Create tmux session"),
                    None,
                    content,
                    actions,
                    tmux_panel_dialog_close_button(self, theme, cx),
                    theme,
                )
                .into_any_element(),
            );
        }

        None
    }

    /// 弹框文案优先读取打开时冻结的会话快照，其次回退当前列表与稳定 ID。
    ///
    /// @author kongweiguang
    fn tmux_dialog_session_display_name(&self, session_id: &str) -> String {
        self.tmux_dialog_session
            .as_ref()
            .filter(|session| session.id == session_id)
            .map(tmux_session_name)
            .or_else(|| {
                self.tmux.data().and_then(|snapshot| {
                    snapshot
                        .sessions
                        .iter()
                        .find(|session| session.id == session_id)
                        .map(tmux_session_name)
                })
            })
            .unwrap_or_else(|| session_id.to_owned())
    }
}

/// 快照非就绪、存在待核对反馈或非忙碌状态下提交门禁受阻时，弹框显式展示「重新核对」按钮避免死胡同。
///
/// @author kongweiguang
pub(in crate::features::operations::render) fn tmux_panel_dialog_needs_recheck(
    phase: SectionPhase,
    has_status: bool,
    submission_enabled: bool,
    busy: bool,
) -> bool {
    phase != SectionPhase::Ready || (!submission_enabled && !busy) || has_status
}

/// 将标题和说明作为同一文案投影传入，避免参数增长同时保持两种语言的内容配对。
///
/// @author kongweiguang
struct TmuxDialogCopy {
    title: SharedString,
    message: SharedString,
}

/// Root 提供遮罩和窗口级焦点；内容壳只约束宽度并按短栏宽度折叠操作按钮。
///
/// @author kongweiguang
fn tmux_dialog_frame(
    id: &'static str,
    copy: TmuxDialogCopy,
    feedback: Option<String>,
    warning: bool,
    theme: ThemeTokens,
    available_width: f32,
    actions: impl IntoElement,
) -> impl IntoElement {
    let TmuxDialogCopy { title, message } = copy;
    tmux_dialog_card(
        id,
        title,
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap * 1.5)
            .child(
                div()
                    .text_size(theme.text_sm)
                    .text_color(if warning { theme.warning } else { theme.muted })
                    .child(message),
            )
            .when_some(feedback, |content, message| {
                content.child(tmux_dialog_feedback(message, theme))
            })
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .when(available_width < TMUX_DIALOG_STACK_BREAKPOINT, |row| {
                        row.flex_col().items_stretch()
                    })
                    .when(available_width >= TMUX_DIALOG_STACK_BREAKPOINT, |row| {
                        row.items_center().justify_end()
                    })
                    .gap(theme.metrics.gap)
                    .child(actions),
            ),
        theme,
    )
}

/// 创建、改名和结束共用同一内容布局；Root 承载唯一表面，避免嵌套边框和圆角。
///
/// @author kongweiguang
fn tmux_dialog_card(
    id: &'static str,
    title: SharedString,
    content: impl IntoElement,
    theme: ThemeTokens,
) -> impl IntoElement {
    div()
        .id(id)
        .w_full()
        .max_w(TMUX_DIALOG_MAX_WIDTH)
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap * 1.5)
        .px(theme.metrics.dialog_padding)
        .py(theme.metrics.section_gap)
        .text_color(theme.foreground)
        .child(
            div()
                .text_size(theme.text_heading)
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .child(title),
        )
        .child(content)
}

/// 标题、正文和动作共享弹框的密度与文字尺度；Root 仍提供唯一表面和视口约束。
///
/// @author kongweiguang
fn tmux_panel_dialog_shell(
    id: &'static str,
    title: SharedString,
    description: Option<SharedString>,
    content: impl IntoElement,
    actions: impl IntoElement,
    close: Button,
    theme: ThemeTokens,
) -> impl IntoElement {
    div()
        .id(id)
        .w_full()
        .max_w(TMUX_PANEL_DIALOG_MAX_WIDTH)
        .min_w_0()
        .flex()
        .flex_col()
        .text_color(theme.foreground)
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .items_start()
                .justify_between()
                .gap(theme.metrics.section_gap)
                .border_b_1()
                .border_color(theme.border)
                .px(theme.metrics.dialog_padding)
                .py(theme.metrics.section_gap)
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(theme.metrics.gap / 2.)
                        .child(
                            div()
                                .text_size(theme.text_heading)
                                .line_height(relative(1.5))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(title),
                        )
                        .when_some(description, |heading, description| {
                            heading.child(
                                div()
                                    .text_size(theme.text_sm)
                                    .line_height(relative(1.5))
                                    .text_color(theme.muted)
                                    .child(description),
                            )
                        }),
                )
                .child(close),
        )
        .child(
            div()
                .w_full()
                .min_h_0()
                .flex()
                .flex_col()
                .px(theme.metrics.dialog_padding)
                .py(theme.metrics.section_gap)
                .child(content),
        )
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .border_t_1()
                .border_color(theme.border)
                .px(theme.metrics.dialog_padding)
                .py(theme.metrics.section_gap)
                .child(actions),
        )
}

/// 用较弱字号标注字段，输入仍由既有 InputState 保持 IME、焦点和校验生命周期。
///
/// @author kongweiguang
fn tmux_dialog_field_label(label: SharedString, theme: ThemeTokens) -> impl IntoElement {
    div()
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(label)
}

/// 右栏表单标签随主题文字缩放，保留与输入框的清晰层级。
///
/// @author kongweiguang
fn tmux_panel_dialog_field_label(label: SharedString, theme: ThemeTokens) -> impl IntoElement {
    div()
        .text_size(theme.text_xs)
        .line_height(relative(1.5))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(theme.muted)
        .child(label)
}

/// 单行输入使用共享控件尺度；保留 InputState/Kit 焦点行为与原字段表面。
///
/// @author kongweiguang
fn tmux_panel_dialog_input(
    input: &gpui_kit::Entity<InputState>,
    theme: ThemeTokens,
    system_font_family: SharedString,
) -> impl IntoElement {
    gpui_kit::Styled::h(Input::new(input).w_full(), theme.metrics.control_height)
        .px(theme.metrics.gap * 1.5)
        .rounded(theme.control_radius)
        .border_1()
        .border_color(theme.strong_border())
        .bg(theme.field_surface())
        .text_size(theme.text_sm)
        .line_height(relative(1.5))
        .font_weight(gpui_kit::FontWeight::NORMAL)
        .font_family(system_font_family)
        .text_color(theme.foreground)
        .hover_style(gpui_kit::StyleRefinement::default().bg(theme.field_hover_surface()))
}

/// 成功后 Root 会关闭对话框；失败状态留在表单中，因此只把既有回执作为反馈呈现。
///
/// @author kongweiguang
fn tmux_dialog_feedback(message: String, theme: ThemeTokens) -> impl IntoElement {
    div()
        .w_full()
        .text_size(theme.text_xs)
        .text_color(theme.error)
        .child(message)
}

/// 忙时仅请求取消并等待真实回执，已发出取消后锁住按钮；空闲时才关闭弹层意图。
///
/// @author kongweiguang
fn tmux_dialog_cancel_button(view: &OperationsView, cx: &mut Context<OperationsView>) -> Button {
    let cancellation_requested = view
        .mutation_cancellation
        .as_ref()
        .is_some_and(|cancellation| cancellation.is_cancelled());
    let label = if cancellation_requested {
        crate::locale::text("正在取消…", "Cancelling…")
    } else if view.busy {
        crate::locale::text("请求取消", "Request cancellation")
    } else {
        crate::locale::text("取消", "Cancel")
    };
    Button::new("tmux-dialog-cancel")
        .compact()
        .ghost()
        .label(label)
        .disabled(cancellation_requested)
        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| tmux_dialog_dismiss(view, cx)))
}

/// 标题栏关闭与底部取消共享忙碌策略，避免关闭动作绕过在途 tmux 操作的取消门禁。
///
/// @author kongweiguang
fn tmux_panel_dialog_close_button(
    view: &OperationsView,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> Button {
    let cancellation_requested = view
        .mutation_cancellation
        .as_ref()
        .is_some_and(|cancellation| cancellation.is_cancelled());
    let label = crate::locale::text("关闭弹框", "Close dialog");
    crate::ui_button::icon_button("tmux-panel-dialog-close", IconName::X, label.clone())
        .w(theme.metrics.control_height)
        .h(theme.metrics.control_height)
        .rounded(theme.control_radius)
        .tooltip(label)
        .disabled(cancellation_requested)
        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| tmux_dialog_dismiss(view, cx)))
}

/// 忙时请求一次协作取消，空闲时释放根确认意图；取消回执仍由原提交流程收尾。
///
/// @author kongweiguang
fn tmux_dialog_dismiss(view: &mut OperationsView, cx: &mut Context<OperationsView>) {
    if view.busy {
        view.cancel_operation_mutation(cx);
    } else {
        view.cancel_root_confirmation(cx);
    }
}

/// 完整页弹窗提供轻图标核对入口；复用既有刷新动作且在途忙碌时不重复排队。
///
/// @author kongweiguang
fn tmux_dialog_refresh_button(
    busy: bool,
    loading: bool,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> Button {
    let label = crate::locale::text("重新核对会话状态", "Recheck session status");
    crate::ui_button::icon_button("tmux-dialog-refresh", IconName::RefreshCw, label.clone())
        .rounded(theme.control_radius)
        .loading_icon(IconName::RefreshCw)
        .loading(loading)
        .tooltip(label)
        .disabled(busy || loading)
        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| view.load_tmux(cx)))
}

/// 固定右栏弹窗在非 Ready 或待核对态显式展示带文案的「重新核对」按钮，解除提交禁用死胡同。
///
/// @author kongweiguang
fn tmux_dialog_recheck_button(
    busy: bool,
    loading: bool,
    cx: &mut Context<OperationsView>,
) -> Button {
    Button::new("tmux-dialog-refresh")
        .compact()
        .outline()
        .icon(IconName::RefreshCw)
        .loading_icon(IconName::RefreshCw)
        .loading(loading)
        .label(crate::locale::text("重新核对", "Recheck"))
        .disabled(busy || loading)
        .on_click(cx.listener(|view, _: &ClickEvent, _, cx| view.load_tmux(cx)))
}

/// 弹框动作使用共享密度；窄栏仍换成纵向布局并保持取消在前，按需插入重新核对动作。
///
/// @author kongweiguang
fn tmux_panel_dialog_actions(
    available_width: f32,
    theme: ThemeTokens,
    recheck: Option<Button>,
    cancel: Button,
    submit: Button,
) -> impl IntoElement {
    crate::ui_surface::dialog_actions(theme)
        .w_full()
        .when(available_width < TMUX_DIALOG_STACK_BREAKPOINT, |row| {
            row.flex_col().items_stretch()
        })
        .when(available_width >= TMUX_DIALOG_STACK_BREAKPOINT, |row| {
            row.items_center().justify_end()
        })
        .when_some(recheck, |row, button| {
            row.child(
                button
                    .h(theme.metrics.control_height)
                    .rounded(theme.control_radius),
            )
        })
        .child(
            cancel
                .h(theme.metrics.control_height)
                .rounded(theme.control_radius),
        )
        .child(
            submit
                .h(theme.metrics.control_height)
                .rounded(theme.control_radius),
        )
}

/// 输入实体暂不可用时仍保留关闭路径，并说明可通过重新打开恢复。
///
/// @author kongweiguang
fn tmux_panel_input_unavailable_dialog(
    id: &'static str,
    title: SharedString,
    view: &OperationsView,
    theme: ThemeTokens,
    cx: &mut Context<OperationsView>,
) -> impl IntoElement {
    let content = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap * 1.5)
        .child(
            div()
                .text_size(theme.text_sm)
                .text_color(theme.muted)
                .child(crate::locale::text(
                    "输入状态尚未初始化。关闭后重新打开即可恢复。",
                    "The input is unavailable. Close and reopen this dialog to retry.",
                )),
        );
    let actions = crate::ui_surface::dialog_actions(theme).w_full().child(
        tmux_dialog_cancel_button(view, cx)
            .h(theme.metrics.control_height)
            .rounded(theme.control_radius),
    );
    tmux_panel_dialog_shell(
        id,
        title,
        None,
        content,
        actions,
        tmux_panel_dialog_close_button(view, theme, cx),
        theme,
    )
}
