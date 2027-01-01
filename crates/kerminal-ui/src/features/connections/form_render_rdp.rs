//! RDP client mode, display settings, and sharing directory controls.
//!
//! @author kongweiguang

use super::*;
use gpui_kit::{base::TestSupportExt as _, component::tooltip::Tooltip};

/// The mode is held by the editor. When switching modes, any previous detections and possibly delayed notifications related to directory selections will be canceled.
/// @author kongweiguang
pub(super) fn render_rdp_client_mode(
    editor: &HostEditor,
    disabled: bool,
    theme: ThemeTokens,
    cx: &mut Context<ConnectionsPanel>,
) -> impl IntoElement {
    let scope = host_editor_scope(editor, "rdp-client-mode");
    let embedded = editor.rdp_client_mode == RdpClientMode::Embedded;
    let radio = RadioGroup::horizontal("host-rdp-client-mode")
        .w_full()
        .disabled(disabled)
        .selected_index(Some(usize::from(!embedded)))
        .children([
            Radio::new("embedded").label(crate::locale::text("内置客户端", "Built-in client")),
            Radio::new("external").label(crate::locale::text("外部客户端", "External client")),
        ])
        .on_change(cx.listener(|panel, index: &usize, _, cx| {
            if let Some(editor) = panel.editor.as_mut() {
                editor.rdp_client_mode = if *index == 0 {
                    RdpClientMode::Embedded
                } else {
                    RdpClientMode::External
                };
            }
            panel.invalidate_host_file_picker();
            panel.reset_connection_probe();
            cx.notify();
        }));
    let helper = if embedded {
        crate::locale::text(
            "在工作区标签页内直接连接远程桌面，自动复用保存的密码，支持跨平台。",
            "Open remote desktop inside a workspace tab with saved credentials across platforms.",
        )
    } else {
        crate::locale::text(
            "通过系统远程桌面客户端连接。",
            "Connect with a system remote desktop client.",
        )
    };
    let helper_tooltip = helper.clone();
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .child(field(
            crate::locale::text("连接方式", "Connection mode"),
            radio,
            theme,
            &scope,
        ))
        .child(
            div()
                .id("rdp-client-mode-helper")
                .test_support()
                .role(gpui_kit::Role::Label)
                .aria_label(helper.clone())
                .w_full()
                .max_w(rems(form_field_row_max_width_rems()))
                .text_xs()
                .text_color(theme.muted)
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .tooltip(move |window, cx| Tooltip::new(helper_tooltip.clone()).build(window, cx))
                .child(helper),
        )
}

/// Display mode is mutually exclusive; incorrect positioning of width and height. Full-screen mode disables the use of draft sizes. Pair verification still occurs at the application layer.
///
/// @author kongweiguang
pub(super) fn render_rdp_display(
    editor: &HostEditor,
    disabled: bool,
    theme: ThemeTokens,
    cx: &mut Context<ConnectionsPanel>,
) -> impl IntoElement {
    let field_scope = host_editor_scope(editor, "display");
    let embedded = editor.rdp_client_mode == RdpClientMode::Embedded;
    let display_mode = RadioGroup::horizontal("host-rdp-display-mode")
        .w_full()
        .disabled(disabled)
        .selected_index(Some(usize::from(!editor.rdp_fullscreen)))
        .children([
            Radio::new("fullscreen").label(if embedded {
                crate::locale::text("自适应窗口", "Fit window")
            } else {
                crate::locale::text("全屏", "Fullscreen")
            }),
            Radio::new("windowed").label(if embedded {
                crate::locale::text("固定分辨率", "Fixed resolution")
            } else {
                crate::locale::text("窗口", "Windowed")
            }),
        ])
        .on_change(cx.listener(|panel, index: &usize, _, cx| {
            if let Some(editor) = panel.editor.as_mut() {
                editor.rdp_fullscreen = *index == 0;
            }
            panel.reset_connection_probe();
            cx.notify();
        }));
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_3()
        .child(field(
            crate::locale::text("显示模式", "Display mode"),
            display_mode,
            theme,
            &field_scope,
        ))
        .child(with_validation_issue(
            network_option_input_field(
                crate::locale::text("窗口宽度（像素）", "Width (px)"),
                "",
                Input::new(&editor.inputs.rdp_width)
                    .disabled(disabled || editor.rdp_fullscreen)
                    .w_full(),
                theme,
                &field_scope,
            ),
            editor,
            HostEditorField::RdpWidth,
            theme,
        ))
        .child(with_validation_issue(
            network_option_input_field(
                crate::locale::text("窗口高度（像素）", "Height (px)"),
                "",
                Input::new(&editor.inputs.rdp_height)
                    .disabled(disabled || editor.rdp_fullscreen)
                    .w_full(),
                theme,
                &field_scope,
            ),
            editor,
            HostEditorField::RdpHeight,
            theme,
        ))
        .child(
            div()
                .max_w(rems(form_field_row_max_width_rems()))
                .text_xs()
                .text_color(theme.muted)
                .child(if embedded {
                    crate::locale::text(
                        "自适应随窗口调整；固定分辨率可留空使用默认尺寸。",
                        "Fit follows the window; leave both fixed dimensions blank for the default size.",
                    )
                } else {
                    crate::locale::text(
                        "宽、高同时留空时使用系统客户端默认尺寸。",
                        "Leave both dimensions blank to use the system client size.",
                    )
                }),
        )
        .when(embedded, |section| section.child(render_rdp_shared_folders(editor, disabled, theme, cx)))
}

/// Shared directories maintain their ownership based on their names. Changing the status to “read-only” or removing a directory will directly update the current draft protocol.
/// @author kongweiguang
fn render_rdp_shared_folders(
    editor: &HostEditor,
    disabled: bool,
    theme: ThemeTokens,
    cx: &mut Context<ConnectionsPanel>,
) -> impl IntoElement {
    let mut section = div()
        .w_full()
        .max_w(rems(form_field_row_max_width_rems()))
        .flex()
        .flex_col()
        .gap_2()
        .child(div().child(crate::locale::text("共享本地目录", "Shared local folders")));
    for folder in &editor.rdp_shared_folders {
        let toggle_name = folder.name.clone();
        let remove_name = folder.name.clone();
        let id = folder.name.clone();
        let full_name = folder.name.clone();
        let full_path = folder.path.to_string_lossy().into_owned();
        let displayed_path = full_path.clone();
        let read_only = Checkbox::new(format!("rdp-folder-readonly-{id}"))
            .label(crate::locale::text("只读", "Read-only"))
            .accessibility_label(crate::locale::text(
                format!("{} 只读", folder.name),
                format!("{} read-only", folder.name),
            ))
            .checked(folder.read_only)
            .disabled(disabled)
            .on_change(cx.listener(move |panel, value: &bool, _, cx| {
                if let Some(folder) = panel.editor.as_mut().and_then(|editor| {
                    editor
                        .rdp_shared_folders
                        .iter_mut()
                        .find(|folder| folder.name == toggle_name)
                }) {
                    folder.read_only = *value;
                }
                panel.reset_connection_probe();
                cx.notify();
            }));
        let remove = Button::new(format!("rdp-folder-remove-{id}"))
            .compact()
            .label(crate::locale::text("移除", "Remove"))
            .accessibility_label(crate::locale::text(
                format!("移除 {}", folder.name),
                format!("Remove {}", folder.name),
            ))
            .disabled(disabled)
            .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                if let Some(editor) = panel.editor.as_mut() {
                    editor
                        .rdp_shared_folders
                        .retain(|folder| folder.name != remove_name);
                }
                panel.reset_connection_probe();
                cx.notify();
            }));
        section = section.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .id(format!("rdp-folder-name-{id}"))
                                .text_ellipsis()
                                .tooltip(move |window, cx| {
                                    Tooltip::new(full_name.clone()).build(window, cx)
                                })
                                .child(folder.name.clone()),
                        )
                        .child(
                            div()
                                .id(format!("rdp-folder-path-{id}"))
                                .text_xs()
                                .text_color(theme.muted)
                                .text_ellipsis()
                                .tooltip(move |window, cx| {
                                    Tooltip::new(full_path.clone()).build(window, cx)
                                })
                                .child(displayed_path),
                        ),
                )
                .child(read_only)
                .child(remove),
        );
    }
    section.child(
        Button::new("host-rdp-add-folder")
            .compact()
            .label(crate::locale::text("添加目录…", "Add folder…"))
            .disabled(disabled || editor.rdp_shared_folders.len() >= 16)
            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                panel.request_host_file_picker(HostFilePickerTarget::RdpSharedFolder, cx);
            })),
    )
}
