//! The file editor’s right-click menu utilizes the GPUI Kit PopupMenu, ensuring consistent themes and keyboard interactions across different contexts.
//!
//! @author kongweiguang

use gpui_kit::component::{
    input::{Copy, Cut, Paste, Redo, SelectAll, Undo},
    menu::{PopupMenu, PopupMenuItem},
};
use gpui_kit::{Entity, FocusHandle};
use kerminal_core::model::files::FileEndpoint;
use kerminal_core::model::files::editor::SaveResolution;

use super::workspace::FileEditorWorkspace;
use crate::{locale, theme::ThemeTokens};

/// A menu item with a read-only gate is added to the editing area. The actions are still distributed to the original editor to maintain the cursor and selection.
///
/// @author kongweiguang
pub(super) fn editor_context_menu(
    menu: PopupMenu,
    theme: ThemeTokens,
    editor_focus: FocusHandle,
    workspace: Entity<FileEditorWorkspace>,
    can_edit: bool,
    can_save: bool,
) -> PopupMenu {
    let shortcut_prefix = if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl+"
    };
    let find_label = locale::text(
        format!("查找（{shortcut_prefix}F）"),
        format!("Find ({shortcut_prefix}F)"),
    );
    let replace_label = locale::text(
        format!("查找并替换（{shortcut_prefix}H）"),
        format!("Find and replace ({shortcut_prefix}H)"),
    );
    let save_label = locale::text(
        format!("保存（{shortcut_prefix}S）"),
        format!("Save ({shortcut_prefix}S)"),
    );
    let find_workspace = workspace.clone();
    let replace_workspace = workspace.clone();
    let save_workspace = workspace;

    crate::ui_popup::context_menu(menu, theme, None)
        .action_context(editor_focus)
        .item(
            PopupMenuItem::new(locale::text("撤销", "Undo"))
                .action(Box::new(Undo))
                .disabled(!can_edit),
        )
        .item(
            PopupMenuItem::new(locale::text("重做", "Redo"))
                .action(Box::new(Redo))
                .disabled(!can_edit),
        )
        .separator()
        .item(
            PopupMenuItem::new(locale::text("剪切", "Cut"))
                .action(Box::new(Cut))
                .disabled(!can_edit),
        )
        .item(PopupMenuItem::new(locale::text("复制", "Copy")).action(Box::new(Copy)))
        .item(
            PopupMenuItem::new(locale::text("粘贴（Shift+Insert）", "Paste (Shift+Insert)"))
                .action(Box::new(Paste))
                .disabled(!can_edit),
        )
        .item(PopupMenuItem::new(locale::text("全选", "Select all")).action(Box::new(SelectAll)))
        .separator()
        .item(
            PopupMenuItem::new(find_label).on_click(move |_, window, cx| {
                find_workspace.update(cx, |workspace, cx| {
                    workspace.show_find_search(window, cx);
                });
            }),
        )
        .item(
            PopupMenuItem::new(replace_label)
                .disabled(!can_edit)
                .on_click(move |_, window, cx| {
                    replace_workspace.update(cx, |workspace, cx| {
                        workspace.show_replace_search(window, cx);
                    });
                }),
        )
        .separator()
        .item(
            PopupMenuItem::new(save_label)
                .disabled(!can_save)
                .on_click(move |_, _, cx| {
                    save_workspace.update(cx, |workspace, cx| {
                        workspace.save_active(SaveResolution::CompareRevision, false, false, cx);
                    });
                }),
        )
}

/// Provide paths for internal file tags in the editor, as well as features for safe reloading. The target is determined by capturing the endpoint when right-clicking.
///
/// @author kongweiguang
pub(crate) fn editor_tab_context_menu(
    menu: PopupMenu,
    theme: ThemeTokens,
    workspace: Entity<FileEditorWorkspace>,
    endpoint: FileEndpoint,
    load_generation: u64,
) -> PopupMenu {
    let copy_workspace = workspace.clone();
    let copy_endpoint = endpoint.clone();
    crate::ui_popup::context_menu(menu, theme, None)
        .item(
            PopupMenuItem::new(locale::text("复制完整路径", "Copy full path")).on_click(
                move |_, _, cx| {
                    copy_workspace.update(cx, |workspace, cx| {
                        workspace.copy_file_path_for_generation(
                            copy_endpoint.clone(),
                            load_generation,
                            cx,
                        );
                    });
                },
            ),
        )
        .item(
            PopupMenuItem::new(locale::text("重新加载", "Reload")).on_click(move |_, _, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.request_user_reload(endpoint.clone(), Some(load_generation), cx);
                });
            }),
        )
}
