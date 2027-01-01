//! The name, permissions, and deletion dialog for the compact file panel are managed by FilesPane and FileService. The actual data manipulation is still handled by these components.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, FocusHandle, IntoElement, StatefulInteractiveElement as _,
    Window,
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        input::Input,
    },
    div,
    prelude::*,
    px, relative,
};
use kerminal_core::model::files::{ConflictPolicy, FileEndpoint, FileEntry, FileEntryKind};

use crate::{locale, theme::ThemeTokens};

use super::{FileTargetNameState, FilesPane, NameAction, TransferConflictKind};

/// The displayed values are presented with readable names, while the full identity information is kept as a hint. Both of these values come from the same frozen endpoint.
struct TransferConflictPreview {
    source: (String, String),
    destination: (String, String),
    kind: TransferConflictKind,
}

impl FilesPane {
    /// The file dialog box follows the same 576 logical pixels limit as used in the main SFTP `max-w-xl` interface. The surface styling is handled by the root frame.
    ///
    /// @author kongweiguang
    pub(crate) fn global_dialog_max_width(&self) -> f32 {
        if self.pending_transfer_conflict_count().is_some() {
            672.0
        } else {
            576.0
        }
    }

    /// When creating new directories, renaming, editing permissions, confirming deletions, and
    /// handling transmission conflicts, the process should be conducted through the Root modal
    /// dialog in the right rail, rather than on the transmission interface. This ensures that there
    /// are no independent bottom bars left over from the wide workspace, thereby avoiding double
    /// interactions or leaking excess separator lines during operations.
    ///
    /// @author kongweiguang
    pub(crate) fn pending_global_dialog(&self) -> bool {
        self.pending_transfer_conflict_count().is_some()
            || self.delete_confirmation.is_some()
            || self.permission_dialog_target.is_some()
            || self.name_action.is_some()
    }

    /// The main handle is initially focused on the title bar close button. Explicitly holding the same handle prevents reliance on nested elements within the Button component.
    ///
    /// @author kongweiguang
    pub(crate) fn global_dialog_focus_handle(&mut self, cx: &mut Context<Self>) -> FocusHandle {
        self.global_dialog_close_focus
            .get_or_insert_with(|| cx.focus_handle())
            .clone()
    }

    /// The render dialog box is displayed within the same mask. The conflicting preview only includes requests that have been confirmed by pre-checking, without affecting the frozen plans.
    ///
    /// @author kongweiguang
    pub(crate) fn render_global_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.pending_global_dialog() {
            return None;
        }
        let close_focus = self.global_dialog_focus_handle(cx);
        let theme = ThemeTokens::current(window, cx).for_tool_panel();
        if let Some(pending) = self.pending_transfer_conflict.as_ref() {
            let conflict_count = pending.conflicts.len();
            let previews = pending
                .conflict_items()
                .take(3)
                .map(|(request, kind)| TransferConflictPreview {
                    source: conflict_endpoint_preview(&request.source, &self.target_names),
                    destination: conflict_endpoint_preview(
                        &request.destination,
                        &self.target_names,
                    ),
                    kind,
                })
                .collect();
            return Some(render_transfer_conflict_dialog(
                conflict_count,
                previews,
                theme,
                &close_focus,
                cx,
            ));
        }
        if let Some(entries) = self.delete_confirmation.clone() {
            return Some(render_delete_dialog(entries, theme, &close_focus, cx));
        }
        if let Some(action) = self.name_action {
            return Some(render_name_dialog(self, action, theme, &close_focus, cx));
        }
        self.permission_dialog_target
            .clone()
            .map(|(side, endpoint)| {
                render_permission_dialog(self, side, &endpoint, theme, &close_focus, cx)
            })
    }

    /// Closing the pop-up window will only cancel those forms that have not been submitted yet, or delete those with confirmation processes still in progress. Files that have already been submitted will continue to be processed at the application level.
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_global_dialog(&mut self, cx: &mut Context<Self>) {
        if self.pending_transfer_conflict_count().is_some() {
            self.cancel_transfer_conflict(cx);
            return;
        }
        if self.name_action_busy || self.permissions.busy {
            return;
        }
        if self.delete_confirmation.is_some() {
            self.cancel_delete_confirmation(cx);
            return;
        }
        if self.name_action.take().is_some() {
            self.name_action_side = None;
            self.name_action_target = None;
            self.status = None;
            cx.notify();
            return;
        }
        if self.permission_dialog_target.take().is_some() {
            self.status = None;
            cx.notify();
        }
    }

    /// Confirmed the verification for the operation of reusing input files. The permission form will refuse to submit the old draft after the target is changed.
    ///
    /// @author kongweiguang
    pub(crate) fn confirm_global_dialog(&mut self, cx: &mut Context<Self>) {
        if self.name_action_busy || self.permissions.busy {
            return;
        }
        if self.delete_confirmation.is_some() {
            self.confirm_delete_confirmation(cx);
        } else if self.name_action.is_some() {
            self.commit_name_action(cx);
        } else if let Some((side, endpoint)) = self.permission_dialog_target.clone() {
            let selected = self
                .panels
                .get(side)
                .and_then(|panel| panel.selected.as_ref());
            if selected.is_some_and(|entry| entry.endpoint == endpoint) {
                self.active_side = side;
                self.apply_permissions(cx);
            } else {
                self.permission_dialog_target = None;
                self.status = Some(
                    locale::text(
                        "所选文件已变化，请重新打开权限编辑。",
                        "The selected item changed. Reopen its permissions to continue.",
                    )
                    .to_string(),
                );
                cx.notify();
            }
        }
    }

    /// Permission operations are initiated from the right-click menu of the file, and the row
    /// endpoint is frozen to match the single chmod dialog box of the main branch. Names or
    /// permission forms that have not been cleaned up are not replaced, ensuring that the old
    /// receipts do not lose their busy status due to the new operations.
    ///
    /// @author kongweiguang
    pub(super) fn prepare_permissions(
        &mut self,
        side: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.name_action_busy || self.permissions.busy {
            return;
        }
        let Some(entry) = self
            .panels
            .get(side)
            .and_then(|panel| panel.selected.clone())
        else {
            self.status = Some(
                locale::text("请先选择文件或目录。", "Select a file or folder first.").to_string(),
            );
            cx.notify();
            return;
        };
        if !self.permissions.can_show_editor(Some(&entry)) {
            self.status = Some(self.permissions.explanation(Some(&entry)));
            cx.notify();
            return;
        }
        self.permissions.ensure_input(window, cx);
        self.permissions.sync_selection(Some(&entry), window, cx);
        self.active_side = side;
        self.name_action = None;
        self.name_action_side = None;
        self.name_action_target = None;
        self.name_action_busy = false;
        self.delete_confirmation = None;
        self.permission_dialog_target = Some((side, entry.endpoint));
        self.status = None;
        cx.notify();
    }
}

/// The conflict strategy is immediately applied to the frozen batch; a limited preview height is
/// set to prevent multiple conflicts from squeezing into the small decision-making window. The
/// listener has already borrowed the FilesPane, and the callback uses this borrowed resource
/// directly. It cannot reenter through Entity::update again.
///
/// @author kongweiguang
fn render_transfer_conflict_dialog(
    conflict_count: usize,
    previews: Vec<TransferConflictPreview>,
    theme: ThemeTokens,
    close_focus: &FocusHandle,
    cx: &mut Context<FilesPane>,
) -> AnyElement {
    let options = [
        (
            "files-transfer-conflict-overwrite",
            ConflictPolicy::Overwrite,
            locale::text("覆盖目标", "Overwrite target"),
            locale::text("替换目标项目。", "Replace the destination item."),
        ),
        (
            "files-transfer-conflict-rename",
            ConflictPolicy::Rename,
            locale::text("自动重命名", "Rename automatically"),
            locale::text("生成新名称。", "Generate a new name."),
        ),
        (
            "files-transfer-conflict-skip",
            ConflictPolicy::Skip,
            locale::text("跳过冲突", "Skip conflicts"),
            locale::text("跳过冲突项目。", "Skip conflicting items."),
        ),
    ];
    dialog_surface(theme)
        .id("files-transfer-conflict-dialog")
        .child(dialog_header(
            locale::text("处理传输冲突", "Resolve transfer conflicts"),
            locale::text(
                "请选择冲突处理方式。",
                "Choose how to handle the conflicts.",
            ),
            dialog_close_button(false, close_focus, theme, cx),
            theme,
        ))
        .child(
            dialog_body(theme)
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_size(theme.text_sm)
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(theme.warning)
                                .child(gpui_kit::assets::IconName::CircleAlert)
                                .child(locale::text(
                                    format!("检测到 {conflict_count} 个目标冲突"),
                                    format!("Detected {conflict_count} target conflicts"),
                                )),
                        )
                        .child(
                            div()
                                .pl_6()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(locale::text(
                                    "策略会应用到本次队列的所有冲突。",
                                    "The selected policy applies to every conflict in this batch.",
                                )),
                        ),
                )
                .child(render_transfer_conflict_previews(
                    conflict_count,
                    previews,
                    theme,
                ))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .children(options.into_iter().map(|(id, policy, label, description)| {
                            Button::new(id)
                                .small()
                                .outline()
                                .when(policy == ConflictPolicy::Overwrite, Button::danger)
                                .rounded(theme.radius_sm)
                                .w_full()
                                .h(theme.metrics.control_height * 1.5)
                                .justify_start()
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .flex_col()
                                        .items_start()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_size(theme.text_sm)
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(
                                                    if policy == ConflictPolicy::Overwrite {
                                                        theme.error
                                                    } else {
                                                        theme.foreground
                                                    },
                                                )
                                                .child(label),
                                        )
                                        .child(
                                            div()
                                                .text_size(theme.text_xs)
                                                .text_color(theme.muted)
                                                .child(description),
                                        ),
                                )
                                .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| {
                                    pane.resolve_transfer_conflict(policy, cx);
                                }))
                        })),
                ),
        )
        .child(
            crate::ui_surface::dialog_actions(theme)
                .w_full()
                .border_t_1()
                .border_color(theme.border)
                .px(theme.metrics.dialog_padding)
                .py(theme.metrics.section_gap)
                .child(
                    dialog_button_label(
                        Button::new("files-transfer-conflict-cancel")
                            .compact()
                            .ghost(),
                        locale::text("取消", "Cancel"),
                    )
                    .on_click(cx.listener(|pane, _: &ClickEvent, _, cx| {
                        pane.cancel_transfer_conflict(cx);
                    })),
                ),
        )
        .into_any_element()
}

/// The file name and short target name are used for identification purposes. The full path and identity remain in the prompt, ensuring that long parent directories do not obscure the actual objects.
///
/// @author kongweiguang
fn conflict_endpoint_preview(
    endpoint: &FileEndpoint,
    target_names: &FileTargetNameState,
) -> (String, String) {
    (
        format!(
            "{} · {}",
            super::endpoint_name(endpoint).unwrap_or_else(|| endpoint_path_label(endpoint)),
            target_names.display(endpoint).compact
        ),
        target_names.endpoint_detail(endpoint),
    )
}

/// The source and target fields are separated by a newline, ensuring that both entities are properly identified. The preview section scales automatically with the density of the data, and can be scrolled horizontally. The full information is displayed in prompts that are constrained by the viewport size.
///
/// @author kongweiguang
fn render_transfer_conflict_previews(
    conflict_count: usize,
    previews: Vec<TransferConflictPreview>,
    theme: ThemeTokens,
) -> impl IntoElement {
    let hidden_count = conflict_count.saturating_sub(previews.len());
    div()
        .id("files-transfer-conflict-previews")
        .w_full()
        .max_h(theme.metrics.control_height * 2.)
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap_1()
        .children(previews.into_iter().enumerate().map(|(index, preview)| {
            let paths = [
                ("source", locale::text("来源", "From"), preview.source),
                (
                    "destination",
                    locale::text("目标", "To"),
                    preview.destination,
                ),
            ];
            div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap_1()
                .px_3()
                .py_2()
                .rounded_md()
                .bg(theme.secondary)
                .text_size(theme.text_xs)
                .line_height(relative(1.5))
                .children(paths.into_iter().map(|(part, label, (value, full))| {
                    div()
                        .w_full()
                        .flex()
                        .items_start()
                        .gap_2()
                        .child(div().flex_shrink_0().text_color(theme.muted).child(label))
                        .child(
                            div()
                                .id(format!("files-transfer-conflict-{index}-{part}"))
                                .min_w_0()
                                .flex_1()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .tooltip(move |window, cx| {
                                    let width = px((window.viewport_size().width.as_f32() - 64.)
                                        .clamp(160., 520.));
                                    let detail = full.clone();
                                    gpui_kit::component::tooltip::Tooltip::element(move |_, _| {
                                        div().w(width).whitespace_normal().child(detail.clone())
                                    })
                                    .max_w(width + px(16.))
                                    .build(window, cx)
                                })
                                .child(value),
                        )
                }))
                .when(preview.kind == TransferConflictKind::Repeated, |item| {
                    item.child(div().text_color(theme.warning).child(locale::text(
                        "本批次中目标重名",
                        "Duplicate destination in this batch",
                    )))
                })
        }))
        .when(hidden_count > 0, |list| {
            list.child(
                div()
                    .px_3()
                    .py_1()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(locale::text(
                        format!("还有 {hidden_count} 个冲突未显示。"),
                        format!("{hidden_count} more conflicts are not shown."),
                    )),
            )
        })
}

/// A unified descriptor for the name and permissions input fields. This eliminates the need for two almost identical form elements, including input areas, error messages, and footers.
struct InputDialogSpec<'a> {
    id: &'static str,
    title: gpui_kit::SharedString,
    detail: String,
    readonly_field: Option<(&'static str, gpui_kit::SharedString, String)>,
    field_label: gpui_kit::SharedString,
    confirm_label: gpui_kit::SharedString,
    input: Option<&'a gpui_kit::Entity<gpui_kit::component::input::InputState>>,
    busy: bool,
    error: Option<String>,
}

/// Unified render single-text input dialog boxes (for creating new directories, renaming, and modifying permissions). Ensure that the focus, busy status, and error display are consistent.
///
/// @author kongweiguang
fn render_input_dialog(
    spec: InputDialogSpec<'_>,
    theme: ThemeTokens,
    close_focus: &FocusHandle,
    cx: &mut Context<FilesPane>,
) -> AnyElement {
    let system_font = cx.theme().font_family.clone();
    let mono_font = cx.theme().mono_font_family.clone();
    let has_input = spec.input.is_some();
    let input = spec
        .input
        .map(|input| dialog_text_input(input, theme, system_font));
    dialog_surface(theme)
        .id(spec.id)
        .child(dialog_header(
            spec.title,
            spec.detail,
            dialog_close_button(spec.busy, close_focus, theme, cx),
            theme,
        ))
        .child(
            dialog_body(theme)
                .when_some(spec.readonly_field, |body, (id, label, value)| {
                    body.child(dialog_readonly_field(id, label, value, theme, mono_font))
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(dialog_field_label(spec.field_label, theme))
                        .when_some(input, |field, input| field.child(input)),
                )
                .children(spec.error.map(|error| dialog_error(error, theme))),
        )
        .child(dialog_footer(
            dialog_cancel_button(spec.busy, cx),
            dialog_confirm_button(
                false,
                spec.busy || !has_input,
                if spec.busy {
                    locale::text("处理中…", "Working…")
                } else {
                    spec.confirm_label
                },
                gpui_kit::assets::IconName::Check,
                cx,
            ),
            theme,
        ))
        .into_any_element()
}

/// Create and rename shared restricted names, with clear distinctions between the two actions:
/// titles and frozen targets. The button continues to use the unique entity borrowing provided by
/// the listener, ensuring that the mouse click and the Enter key in the input box use the same
/// operation interface.
///
/// @author kongweiguang
fn render_name_dialog(
    pane: &mut FilesPane,
    action: NameAction,
    theme: ThemeTokens,
    close_focus: &FocusHandle,
    cx: &mut Context<FilesPane>,
) -> AnyElement {
    let detail = pane
        .name_action_target
        .as_ref()
        .map(endpoint_path_label)
        .unwrap_or_default();
    let (title, field_label, confirm_label) = match action {
        NameAction::CreateDirectory => (
            locale::text("新建目录", "New folder"),
            locale::text("文件夹名称", "Folder name"),
            locale::text("创建", "Create"),
        ),
        NameAction::Rename => (
            locale::text("重命名", "Rename"),
            locale::text("新名称", "New name"),
            locale::text("重命名", "Rename"),
        ),
    };
    let busy = pane.name_action_busy;
    render_input_dialog(
        InputDialogSpec {
            id: "files-global-name-dialog",
            title,
            detail,
            readonly_field: None,
            field_label,
            confirm_label,
            input: pane.name_input.as_ref(),
            busy,
            error: (!busy).then(|| pane.status.clone()).flatten(),
        },
        theme,
        close_focus,
        cx,
    )
}

/// POSIX mode displays the path and actual permissions in a dialog box, without disguising Windows
/// ACLs or missing metadata as octal values. The listener directly operates on the current pane,
/// preventing buttons from reentering their original state when clicked.
///
/// @author kongweiguang
fn render_permission_dialog(
    pane: &mut FilesPane,
    side: usize,
    endpoint: &FileEndpoint,
    theme: ThemeTokens,
    close_focus: &FocusHandle,
    cx: &mut Context<FilesPane>,
) -> AnyElement {
    let mode = pane
        .panels
        .get(side)
        .and_then(|panel| panel.selected.as_ref())
        .filter(|entry| entry.endpoint == *endpoint)
        .and_then(|entry| entry.permissions)
        .map(super::permissions::format_octal_mode)
        .unwrap_or_default();
    let busy = pane.permissions.busy;
    render_input_dialog(
        InputDialogSpec {
            id: "files-global-permissions-dialog",
            title: locale::text("修改权限", "Change permissions"),
            detail: endpoint_path_label(endpoint),
            readonly_field: Some((
                "files-global-dialog-mode",
                locale::text("当前权限", "Current mode"),
                if mode.is_empty() {
                    locale::text("不可用", "Unavailable").to_string()
                } else {
                    mode
                },
            )),
            field_label: locale::text("权限模式", "Permission mode"),
            confirm_label: locale::text("保存权限", "Save permissions"),
            input: pane.permissions.input.as_ref(),
            busy,
            error: (!busy).then(|| pane.status.clone()).flatten(),
        },
        theme,
        close_focus,
        cx,
    )
}

/// Delete the pop-up window and freeze the target type. Describe the action with a short title. The
/// full object path and recursive range remain in the main text. The length of the file name is not
/// controlled by the interface, so it is not included in the title to avoid lines of text being
/// squeezed together in narrow windows or interfering with the main operations. Click to reuse the
/// current borrow from the callback listener. No further nested updates will be performed on the
/// same FilesPane.
///
/// @author kongweiguang
fn render_delete_dialog(
    entries: Vec<FileEntry>,
    theme: ThemeTokens,
    close_focus: &FocusHandle,
    cx: &mut Context<FilesPane>,
) -> AnyElement {
    let total = entries.len();
    let directory_count = entries
        .iter()
        .filter(|entry| entry.kind == FileEntryKind::Directory)
        .count();
    let summary = if total == 1 {
        let entry = &entries[0];
        let kind = if entry.kind == FileEntryKind::Directory {
            locale::text("目录", "folder")
        } else {
            locale::text("文件", "file")
        };
        format!(
            "{} {}：{}",
            locale::text("将删除", "Delete"),
            kind,
            endpoint_path_label(&entry.endpoint)
        )
    } else {
        locale::text(
            format!("将删除 {total} 项，其中 {directory_count} 个目录。"),
            format!("Delete {total} items, including {directory_count} folders."),
        )
        .to_string()
    };
    let title = if let [entry] = entries.as_slice() {
        if entry.kind == FileEntryKind::Directory {
            locale::text("删除目录？", "Delete folder?")
        } else {
            locale::text("删除文件？", "Delete file?")
        }
    } else {
        locale::text(
            format!("删除 {total} 项？"),
            format!("Delete {total} items?"),
        )
    };
    let description = delete_dialog_description(&entries);
    let labels = entries
        .iter()
        .take(8)
        .map(|entry| entry.name.clone())
        .collect::<Vec<_>>();
    let hidden_count = total.saturating_sub(labels.len());
    dialog_surface(theme)
        .id("files-global-delete-dialog")
        .child(dialog_header(
            title,
            description,
            dialog_close_button(false, close_focus, theme, cx),
            theme,
        ))
        .child(
            dialog_body(theme)
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(summary),
                )
                .when(total > 1, |body| {
                    body.child(
                        div()
                            .id("files-global-delete-targets")
                            .max_h(px(160.))
                            .min_h_0()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .children(labels.into_iter().map(|label| {
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .px_3()
                                    .py_2()
                                    .rounded_md()
                                    .bg(theme.secondary)
                                    .text_size(theme.text_xs)
                                    .child(label)
                            }))
                            .when(hidden_count > 0, |list| {
                                list.child(
                                    div()
                                        .px_3()
                                        .py_1()
                                        .text_size(theme.text_xs)
                                        .text_color(theme.muted)
                                        .child(locale::text(
                                            format!("还有 {hidden_count} 项未显示。"),
                                            format!("{} more items are not shown.", hidden_count),
                                        )),
                                )
                            }),
                    )
                })
                .when(directory_count > 0, |body| {
                    body.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.error)
                    .child(locale::text(
                        "目录会递归删除，包含其中所有文件和子目录。",
                        "Folders are deleted recursively, including all files and subfolders.",
                    )),
                    )
                }),
        )
        .child(dialog_footer(
            dialog_cancel_button(false, cx),
            dialog_confirm_button(
                true,
                false,
                if total > 1 {
                    locale::text(format!("删除 {total} 项"), format!("Delete {total} items"))
                } else {
                    locale::text("删除", "Delete")
                },
                gpui_kit::assets::IconName::Trash,
                cx,
            ),
            theme,
        ))
        .into_any_element()
}

/// The same surface and spacing are used for all global actions. This ensures that the Root mask is responsible only for handling window-level interactions.
///
/// @author kongweiguang
fn dialog_surface(theme: ThemeTokens) -> gpui_kit::Div {
    div()
        .w_full()
        .flex()
        .flex_col()
        .text_color(theme.foreground)
}

/// The title, path, and close action reuse the same theme font size and popover spacing; The Root element contains both the surface and the mask.
///
/// @author kongweiguang
fn dialog_header(
    title: impl IntoElement,
    description: impl IntoElement,
    close: Button,
    theme: ThemeTokens,
) -> impl IntoElement {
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
                .child(
                    div()
                        .text_size(theme.text_heading)
                        .line_height(relative(1.25))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(
                    div()
                        .mt_1()
                        .text_size(theme.text_xs)
                        .line_height(relative(1.5))
                        .text_color(theme.muted)
                        .child(description),
                ),
        )
        .child(close)
}

/// The cancel button reuses the existing cancel path and shared control slots. It is disabled during form submission to avoid ineffective cancel actions.
///
/// @author kongweiguang
fn dialog_close_button(
    busy: bool,
    close_focus: &FocusHandle,
    theme: ThemeTokens,
    cx: &mut Context<FilesPane>,
) -> Button {
    let label = locale::text("关闭弹框", "Close dialog");
    Button::new("files-global-dialog-close")
        .track_focus(close_focus)
        .size(theme.metrics.control_height)
        .flex_shrink_0()
        .ghost()
        .icon(gpui_kit::assets::IconName::X)
        .accessibility_label(label.clone())
        .tooltip(label)
        .disabled(busy)
        .on_click(cx.listener(|pane, _: &ClickEvent, _, cx| {
            pane.cancel_global_dialog(cx);
        }))
}

/// The action-related text has been assigned to Kit Button for formatting. This ensures that the font size, icon spacing, and user interface aspects remain consistent across different scales.
///
/// @author kongweiguang
fn dialog_button_label(button: Button, label: impl Into<gpui_kit::SharedString>) -> Button {
    let label = label.into();
    button.accessibility_label(label.clone()).label(label)
}

/// The text and headings share the popover space; each field group handles its own label spacing.
///
/// @author kongweiguang
fn dialog_body(theme: ThemeTokens) -> gpui_kit::Div {
    div()
        .w_full()
        .min_h_0()
        .flex()
        .flex_col()
        .gap(theme.metrics.panel_padding)
        .px(theme.metrics.dialog_padding)
        .py(theme.metrics.section_gap)
}

/// Keep the input entities and focus, and use the system font and theme font size. This ensures that the dialog fields and the workspace use the same text scale.
///
/// @author kongweiguang
fn dialog_text_input(
    input: &gpui_kit::Entity<gpui_kit::component::input::InputState>,
    theme: ThemeTokens,
    system_font_family: gpui_kit::SharedString,
) -> impl IntoElement {
    let input = gpui_kit::Styled::h(Input::new(input).w_full(), theme.metrics.control_height);
    let input = gpui_kit::Styled::px(input, theme.metrics.panel_padding);
    let input = gpui_kit::Styled::text_size(input, theme.text_sm);
    let input = gpui_kit::Styled::line_height(input, relative(1.5));
    let input = gpui_kit::Styled::font_weight(input, gpui_kit::FontWeight::NORMAL);
    let input = gpui_kit::Styled::font_family(input, system_font_family);
    let input = gpui_kit::Styled::bg(input, theme.field_surface());
    let input = gpui_kit::Styled::border_color(input, theme.strong_border());
    gpui_kit::Styled::text_color(input, theme.foreground)
}

/// Tags use theme-based contextual text scaling, ensuring that long texts and interface elements remain consistent when enlarged.
///
/// @author kongweiguang
fn dialog_field_label(label: impl IntoElement, theme: ThemeTokens) -> impl IntoElement {
    div()
        .text_size(theme.text_xs)
        .line_height(relative(4. / 3.))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(theme.muted)
        .child(label)
}

/// Read-only fields are represented using secondary surfaces to indicate the current state. Equal-width text is retrieved from topic tokens, while the execution of tasks remains handled by the frozen endpoint.
///
/// @author kongweiguang
fn dialog_readonly_field(
    id: &'static str,
    label: impl IntoElement,
    value: String,
    theme: ThemeTokens,
    mono_font_family: gpui_kit::SharedString,
) -> impl IntoElement {
    let tooltip_value = value.clone();
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(dialog_field_label(label, theme))
        .child(
            div()
                .id(id)
                .w_full()
                .min_w_0()
                .px_3()
                .py_2()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary)
                .text_size(theme.text_xs)
                .line_height(relative(4. / 3.))
                .font_family(mono_font_family)
                .overflow_hidden()
                .text_ellipsis()
                .tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(tooltip_value.clone())
                        .build(window, cx)
                })
                .child(value),
        )
}

/// If the system incorrectly uses the semantic description related to the “main” state, and this information is still retained in the form, users can simply correct it and try again.
///
/// @author kongweiguang
fn dialog_error(error: String, theme: ThemeTokens) -> impl IntoElement {
    div()
        .w_full()
        .rounded_md()
        .border_1()
        .border_color(theme.error.opacity(0.2))
        .bg(theme.error.opacity(0.1))
        .px_3()
        .py_2()
        .text_size(theme.text_sm)
        .text_color(theme.error)
        .child(error)
}

/// For deletion instructions, please refer to the affected file systems indicated by the target endpoint. These instructions correspond to the remote and local processes respectively.
///
/// @author kongweiguang
fn delete_dialog_description(entries: &[FileEntry]) -> String {
    let (zh_scope, en_scope) = entries
        .first()
        .map(|entry| match &entry.endpoint {
            FileEndpoint::Local { .. } => ("本机文件系统", "the local file system"),
            FileEndpoint::Remote { .. } => ("远程文件系统", "the remote file system"),
            FileEndpoint::Container { .. } => ("容器文件系统", "the container file system"),
        })
        .unwrap_or(("文件系统", "the file system"));
    if entries.len() > 1 {
        locale::text(
            format!("此操作会直接修改{zh_scope}：{} 项。", entries.len()),
            format!(
                "This action directly modifies {en_scope}: {} items.",
                entries.len()
            ),
        )
        .to_string()
    } else {
        locale::text(
            format!("此操作会直接修改{zh_scope}。"),
            format!("This action directly modifies {en_scope}."),
        )
        .to_string()
    }
}

/// The button sequence is fixed as cancel followed by confirm. When the window is narrow or the font size is enlarged, line breaking is allowed, and both operations can be performed simultaneously.
///
/// @author kongweiguang
fn dialog_footer(cancel: Button, confirm: Button, theme: ThemeTokens) -> impl IntoElement {
    crate::ui_surface::dialog_actions(theme)
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .px(theme.metrics.dialog_padding)
        .py(theme.metrics.section_gap)
        .child(cancel)
        .child(confirm)
}

/// The cancel button is shared among the pop-ups for naming, permissions, and deletion. It is disabled during the submission process.
///
/// @author kongweiguang
fn dialog_cancel_button(busy: bool, cx: &mut Context<FilesPane>) -> Button {
    dialog_button_label(
        Button::new("files-global-dialog-cancel").compact().ghost(),
        locale::text("取消", "Cancel"),
    )
    .disabled(busy)
    .on_click(cx.listener(|pane, _: &ClickEvent, _, cx| {
        pane.cancel_global_dialog(cx);
    }))
}

/// The confirmation button is shared among the pop-ups for displaying names, permissions, and deletion options. The semantics are differentiated based on whether the operation is dangerous or not.
///
/// @author kongweiguang
fn dialog_confirm_button(
    destructive: bool,
    disabled: bool,
    label: impl Into<gpui_kit::SharedString>,
    icon: gpui_kit::assets::IconName,
    cx: &mut Context<FilesPane>,
) -> Button {
    dialog_button_label(
        Button::new("files-global-dialog-confirm")
            .compact()
            .when(destructive, Button::danger)
            .when(!destructive, Button::primary)
            .icon(icon),
        label,
    )
    .disabled(disabled)
    .on_click(cx.listener(|pane, _: &ClickEvent, _, cx| {
        pane.confirm_global_dialog(cx);
    }))
}

/// The file dialog box displays just the path, just like the main interface. The execution of the target is still controlled by the frozen endpoint.
///
/// @author kongweiguang
fn endpoint_path_label(endpoint: &FileEndpoint) -> String {
    super::render::browser::endpoint_path(endpoint)
}
