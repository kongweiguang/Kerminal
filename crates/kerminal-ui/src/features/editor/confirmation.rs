//! 脏文件关闭、冲突覆盖和重载确认视图。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, IntoElement,
    component::button::{Button, ButtonVariants as _},
    div,
    prelude::*,
};

use crate::theme::ThemeTokens;

use super::workspace::{EditorConfirmation, FileEditorWorkspace, endpoint_title};

impl FileEditorWorkspace {
    /// 仅把原 Entity 持有的确认内容交给根遮罩；不重新解析活动标签或复制保存状态机。
    /// @author kongweiguang
    pub(crate) fn render_root_confirmation(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let confirmation = self.confirmation().cloned()?;
        Some(
            self.render_confirmation(confirmation, theme, cx)
                .into_any_element(),
        )
    }

    /// 确认动作始终绑定原文件，按取消、丢弃、保存排序；未知结果读回不冒充可重试写入。
    /// @author kongweiguang
    pub(super) fn render_confirmation(
        &mut self,
        confirmation: EditorConfirmation,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        match confirmation {
            EditorConfirmation::Close(endpoint) => {
                let title = endpoint_title(&endpoint);
                let save_endpoint = endpoint.clone();
                let discard_endpoint = endpoint;
                confirm_shell(
                    "file-editor-confirm-close",
                    crate::locale::text(
                        format!("“{title}”有未保存修改。"),
                        format!("“{title}” has unsaved changes."),
                    ),
                    theme,
                    vec![
                        cancel_button(cx),
                        confirm_button(
                            "file-editor-discard-close",
                            "file-editor-discard-close",
                            crate::locale::text("丢弃修改", "Discard changes"),
                            true,
                        )
                        .on_click(cx.listener(
                            move |workspace, _: &ClickEvent, _, cx| {
                                workspace.confirm_discard_and_close(
                                    discard_endpoint.clone(),
                                    false,
                                    cx,
                                );
                            },
                        )),
                        confirm_button(
                            "file-editor-save-close",
                            "file-editor-save-close",
                            crate::locale::text("保存并关闭", "Save and close"),
                            false,
                        )
                        .on_click(cx.listener(
                            move |workspace, _: &ClickEvent, _, cx| {
                                workspace.confirm_save_and_close(save_endpoint.clone(), false, cx);
                            },
                        )),
                    ],
                )
            }
            EditorConfirmation::Quit(endpoint) => {
                let title = endpoint_title(&endpoint);
                let save_endpoint = endpoint.clone();
                let discard_endpoint = endpoint;
                confirm_shell(
                    "file-editor-confirm-quit",
                    crate::locale::text(
                        format!("“{title}”有未保存修改。"),
                        format!("“{title}” has unsaved changes."),
                    ),
                    theme,
                    vec![
                        cancel_button(cx),
                        confirm_button(
                            "file-editor-discard-continue-quit",
                            "file-editor-discard-continue-quit",
                            crate::locale::text("丢弃并继续退出", "Discard and quit"),
                            true,
                        )
                        .on_click(cx.listener(
                            move |workspace, _: &ClickEvent, _, cx| {
                                workspace.confirm_discard_and_close(
                                    discard_endpoint.clone(),
                                    true,
                                    cx,
                                );
                            },
                        )),
                        confirm_button(
                            "file-editor-save-continue-quit",
                            "file-editor-save-continue-quit",
                            crate::locale::text("保存并继续退出", "Save and quit"),
                            false,
                        )
                        .on_click(cx.listener(
                            move |workspace, _: &ClickEvent, _, cx| {
                                workspace.confirm_save_and_close(save_endpoint.clone(), true, cx);
                            },
                        )),
                    ],
                )
            }
            EditorConfirmation::Overwrite {
                endpoint,
                close_after_success,
                quit_after_success,
            } => {
                let title = endpoint_title(&endpoint);
                confirm_shell(
                    "file-editor-confirm-overwrite",
                    crate::locale::text(
                        format!("覆盖“{title}”将替换文件当前内容。"),
                        format!("Overwriting “{title}” replaces its current contents."),
                    ),
                    theme,
                    vec![
                        cancel_button(cx),
                        confirm_button(
                            "file-editor-overwrite-confirm",
                            "file-editor-overwrite-confirm",
                            crate::locale::text("覆盖文件", "Overwrite file"),
                            true,
                        )
                        .on_click(cx.listener(
                            move |workspace, _: &ClickEvent, _, cx| {
                                workspace.confirm_overwrite(
                                    endpoint.clone(),
                                    close_after_success,
                                    quit_after_success,
                                    cx,
                                );
                            },
                        )),
                    ],
                )
            }
            EditorConfirmation::Reload {
                endpoint,
                continue_quit,
                close_after_readback,
            } => {
                let title = endpoint_title(&endpoint);
                let (description, label) = if continue_quit {
                    (
                        crate::locale::text(
                            format!(
                                "“{title}”的保存结果待确认。读回后继续退出，不会自动重试保存。"
                            ),
                            format!(
                                "The save result for “{title}” is unknown. Read it back before quitting; the save will not be retried."
                            ),
                        ),
                        crate::locale::text("读取并继续退出", "Read back and quit"),
                    )
                } else if close_after_readback {
                    (
                        crate::locale::text(
                            format!(
                                "先读回“{title}”确认当前内容；读取成功后关闭此标签，读取失败会保留原内容。"
                            ),
                            format!(
                                "Read “{title}” back first. This tab closes only after a successful read; a failed read keeps the current contents."
                            ),
                        ),
                        crate::locale::text("读回并关闭文件", "Read back and close file"),
                    )
                } else {
                    (
                        crate::locale::text(
                            format!("重新加载“{title}”将丢弃本地未保存内容，并读取文件最新版本。"),
                            format!(
                                "Reloading “{title}” discards local unsaved changes and reads the latest version."
                            ),
                        ),
                        crate::locale::text(
                            "丢弃本地修改并重载",
                            "Discard local changes and reload",
                        ),
                    )
                };
                confirm_shell(
                    "file-editor-confirm-reload",
                    description,
                    theme,
                    vec![
                        cancel_button(cx),
                        confirm_button(
                            "file-editor-reload-confirm",
                            "rr-file-editor-reload-confirm",
                            label,
                            !(continue_quit || close_after_readback),
                        )
                        .on_click(cx.listener(
                            move |workspace, _: &ClickEvent, _, cx| {
                                workspace.confirm_reload(
                                    endpoint.clone(),
                                    continue_quit,
                                    close_after_readback,
                                    cx,
                                );
                            },
                        )),
                    ],
                )
            }
        }
    }
}

/// 四个编辑器确认弹框共用同一外框、说明文字容器和动作区排布，避免布局与内边距各自漂移。
///
/// @author kongweiguang
fn confirm_shell(
    id: &'static str,
    description: gpui_kit::SharedString,
    theme: ThemeTokens,
    actions: Vec<Button>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .w_full()
        .p(theme.metrics.dialog_padding)
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme.metrics.section_gap)
        .bg(theme.panel)
        .child(div().w_full().min_w_0().child(description))
        .child(
            crate::ui_surface::dialog_actions(theme)
                .w_full()
                .children(actions),
        )
}

/// 统一确认主按钮的紧凑尺寸、不折行与语义色，避免危险和主提交样式在多处手写。
///
/// @author kongweiguang
fn confirm_button(
    id: &'static str,
    selector: &'static str,
    label: gpui_kit::SharedString,
    destructive: bool,
) -> Button {
    Button::new(id)
        .debug_selector(move || selector.to_owned())
        .compact()
        .flex_shrink_0()
        .when(destructive, Button::danger)
        .when(!destructive, Button::primary)
        .label(label)
}

/// 给所有确认框使用一致的取消按钮，避免隐藏确认后继续执行旧选择。
/// @author kongweiguang
fn cancel_button(cx: &mut Context<FileEditorWorkspace>) -> Button {
    Button::new("file-editor-confirm-cancel")
        .debug_selector(|| "file-editor-confirm-cancel".to_owned())
        .compact()
        .flex_shrink_0()
        .label(crate::locale::text("取消", "Cancel"))
        .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
            workspace.cancel_confirmation(cx);
        }))
}
