//! 工作台模态路由与根确认协调模块：统一连接编辑器、外部认证提示与危险操作确认的焦点边界与代次。
//!
//! 设计约束：
//! - 每次打开/关闭模态均递增单调代次并撤销旧异步焦点意图，防止迟到帧回调抢走当前输入焦点；
//! - 正在进行的认证提示与退出准备始终高于普通表单模态，不被后台刷新覆盖；
//! - 只协调焦点与遮罩生命周期，业务草稿与保存/撤销门禁仍归各自 feature 实体持有。
//!
//! @author kongweiguang

use gpui_kit::{Context, Entity, Window};

use super::{
    RootConfirmationOwner, RootView, logical_input_modal_blocked, terminal_input_modal_blocked,
};
use crate::features::editor::FileEditorWorkspace;

impl RootView {
    /// 打开或从设置挂起恢复主机编辑模态；若更高优先级确认或认证提示正在展示则拒绝抢占。
    ///
    /// @author kongweiguang
    pub(super) fn prepare_connection_editor_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(panel) = self.connections_panel.clone() else {
            return false;
        };
        if self.connections_modal_open
            && self.connections_modal_suspended_for_preferences
            && !self.connection_prompt_modal_open
            && self.root_confirmation_owner.is_none()
        {
            if self.compact_host_drawer_open {
                self.close_compact_drawer(window, cx);
            }
            self.connections_modal_suspended_for_preferences = false;
            self.preferences_panel
                .update(cx, |panel, cx| panel.set_return_to_host_editor(false, cx));
            self.clear_pending_pane_focus();
            self.clear_keybinding_chord();
            self.pending_key_commits.clear();
            let focus_handle = self.connections_modal_focus_handle.clone();
            window.focus(&focus_handle, cx);
            self.cancel_unfocused_pane_compositions(window, cx);
            self.focus_connection_editor(window, cx);
            self.status = Some(crate::locale::text(
                "已恢复此前未保存的主机编辑表单。",
                "Restored the previously suspended host editor form.",
            ));
            cx.notify();
            return false;
        }
        if self.connections_modal_open
            || self.connection_prompt_modal_open
            || self.root_confirmation_owner.is_some()
        {
            return false;
        }
        if self.compact_host_drawer_open {
            // 仅在获准打开编辑模态时收起紧凑主机抽屉，确保返回焦点落回原工作区而非已卸载抽屉。
            self.close_compact_drawer(window, cx);
        }

        // 模态曾经打开即失效旧异步焦点请求，不能仅依赖最终句柄是否相同。
        self.clear_pending_pane_focus();
        self.connections_modal_return_focus = window.focused(cx);
        self.connections_modal_open = true;
        self.connections_modal_generation = self.connections_modal_generation.wrapping_add(1);
        self.clear_keybinding_chord();
        self.pending_key_commits.clear();
        let generation = self.connections_modal_generation;
        let focus_handle = self.connections_modal_focus_handle.clone();
        window.focus(&focus_handle, cx);
        self.cancel_unfocused_pane_compositions(window, cx);
        cx.notify();

        let root_entity = cx.entity();
        window.on_next_frame(move |window, app| {
            root_entity.update(app, |root, cx| {
                if !root.connections_modal_open
                    || root.connections_modal_suspended_for_preferences
                    || root.connection_prompt_modal_open
                    || root.connections_modal_generation != generation
                {
                    return;
                }
                if panel.read(cx).editor_open() {
                    panel.update(cx, |panel, cx| {
                        panel.focus_editor_primary_input(window, cx);
                    });
                } else {
                    root.close_connection_editor_modal(window, cx);
                }
            });
        });
        true
    }

    /// 跟随 ConnectionsPanel 的草稿状态开关遮罩，直接由实体观察器调用而不轮询。
    /// 保存后的 SFTP 回投与外部认证排队等真实模态关闭再继续，不以渲染帧猜测表单何时收起。
    ///
    /// @author kongweiguang
    pub(super) fn sync_connection_editor_modal(
        &mut self,
        editor_open: bool,
        prompt_open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt_was_open = self.connection_prompt_modal_open;
        self.connection_prompt_modal_open = prompt_open;
        if editor_open {
            if !self.connections_modal_suspended_for_preferences {
                let _ = self.prepare_connection_editor_modal(window, cx);
            }
            if prompt_open && !prompt_was_open {
                self.focus_connection_prompt(window, cx);
            } else if !prompt_open
                && prompt_was_open
                && !self.connections_modal_suspended_for_preferences
            {
                self.focus_connection_editor(window, cx);
            }
        } else if prompt_open {
            let modal_was_open = self.connections_modal_open;
            let _ = self.prepare_connection_confirmation_modal(window, cx);
            if modal_was_open && !prompt_was_open {
                self.focus_connection_prompt(window, cx);
            }
        } else {
            self.close_connection_editor_modal(window, cx);
            self.resume_sftp_host_creation(window, cx);
            self.advance_file_sftp_selections(cx);
        }
        if !prompt_open {
            self.resume_queued_external_password_offer(cx);
        }
    }

    /// 危险确认固定发起它的 Entity；其它运维面板刷新不能关闭或替换当前目标。
    ///
    /// @author kongweiguang
    pub(super) fn sync_operations_root_confirmation(
        &mut self,
        operations: Entity<crate::features::operations::OperationsView>,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let owns_current = self.root_confirmation_owner == Some(RootConfirmationOwner::Operations)
            && self
                .root_confirmation_operations_view
                .as_ref()
                .is_some_and(|current| current.entity_id() == operations.entity_id());
        if active {
            if self.root_confirmation_owner.is_none() || owns_current {
                self.root_confirmation_operations_view = Some(operations);
                self.open_root_confirmation(RootConfirmationOwner::Operations, None, window, cx);
            }
        } else if owns_current {
            self.close_root_confirmation(RootConfirmationOwner::Operations, window, cx);
        }
    }

    /// 编辑器确认固定发起 Entity；切标签或恢复文件不能把原确认转向另一份文件实体。
    ///
    /// @author kongweiguang
    pub(super) fn sync_editor_root_confirmation(
        &mut self,
        editor: Entity<FileEditorWorkspace>,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let owns_current = self.root_confirmation_owner == Some(RootConfirmationOwner::Editor)
            && self
                .root_confirmation_editor
                .as_ref()
                .is_some_and(|current| current.entity_id() == editor.entity_id());
        if active {
            if self.root_confirmation_owner.is_none() || owns_current {
                self.root_confirmation_editor = Some(editor);
                self.open_root_confirmation(RootConfirmationOwner::Editor, None, window, cx);
                // 同一 Entity 可从关闭确认推进到覆盖或下一份退出确认，必须重绘而不重置焦点 owner。
                cx.notify();
            }
        } else if owns_current {
            self.close_root_confirmation(RootConfirmationOwner::Editor, window, cx);
        }
    }

    /// 被其它根确认暂挡的请求仍保留在原 feature；空闲后只提升一项，不重放业务操作。
    ///
    /// @author kongweiguang
    pub(super) fn sync_pending_root_confirmation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.root_confirmation_owner.is_some() {
            return;
        }
        let operations = self
            .operations_view
            .iter()
            .chain(self.tool_rail_operations_views.values())
            .find(|view| view.read(cx).root_confirmation_active())
            .cloned();
        if let Some(operations) = operations {
            self.sync_operations_root_confirmation(operations, true, window, cx);
            return;
        }
        let files = self
            .files_pane
            .iter()
            .chain(self.sftp_panel.iter())
            .cloned()
            .chain(self.workspace_files.files_panes())
            .find(|pane| pane.read(cx).pending_global_dialog());
        if let Some(pane) = files {
            self.sync_file_delete_root_confirmation(pane, true, window, cx);
            return;
        }
        if let Some(editor) = self.file_editor_workspace.clone()
            && editor.read(cx).root_confirmation_active()
        {
            self.sync_editor_root_confirmation(editor, true, window, cx);
        }
    }

    /// 文件弹框的目标 Entity 固定在发起操作的 pane；其它标签的刷新不能改写本次目标。
    ///
    /// @author kongweiguang
    pub(super) fn sync_file_delete_root_confirmation(
        &mut self,
        pane: Entity<crate::features::files::FilesPane>,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let owns_current = self.root_confirmation_owner == Some(RootConfirmationOwner::FileDelete)
            && self
                .root_confirmation_file_pane
                .as_ref()
                .is_some_and(|current| current.entity_id() == pane.entity_id());
        if active {
            if self.root_confirmation_owner.is_none() || owns_current {
                self.open_root_confirmation(
                    RootConfirmationOwner::FileDelete,
                    Some(pane),
                    window,
                    cx,
                );
            }
        } else if owns_current {
            self.close_root_confirmation(RootConfirmationOwner::FileDelete, window, cx);
        }
    }

    /// 新确认开始时撤销旧 pane 聚焦回执并冻结原焦点，避免关闭确认后旧回执抢焦点或按键穿透。
    ///
    /// @author kongweiguang
    pub(super) fn open_root_confirmation(
        &mut self,
        owner: RootConfirmationOwner,
        file_pane: Option<Entity<crate::features::files::FilesPane>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.root_confirmation_owner == Some(owner) {
            if file_pane.is_some() {
                self.root_confirmation_file_pane = file_pane;
            }
            return;
        }
        if self.root_confirmation_owner.is_some() {
            return;
        }
        self.clear_pending_pane_focus();
        self.root_confirmation_return_focus = window.focused(cx);
        self.root_confirmation_owner = Some(owner);
        self.root_confirmation_file_pane = file_pane;
        self.root_confirmation_generation = self.root_confirmation_generation.wrapping_add(1);
        self.clear_keybinding_chord();
        self.pending_key_commits.clear();
        self.cancel_unfocused_pane_compositions(window, cx);
        cx.notify();
        self.schedule_root_confirmation_focus(window, cx);
    }

    /// 关闭只发生在 feature 已消费/撤销待确认状态后；异步恢复焦点受代次和其它模态保护。
    ///
    /// @author kongweiguang
    pub(super) fn close_root_confirmation(
        &mut self,
        owner: RootConfirmationOwner,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.root_confirmation_owner != Some(owner) {
            return;
        }
        self.root_confirmation_owner = None;
        self.root_confirmation_operations_view = None;
        self.root_confirmation_file_pane = None;
        self.root_confirmation_editor = None;
        self.root_confirmation_generation = self.root_confirmation_generation.wrapping_add(1);
        let generation = self.root_confirmation_generation;
        let return_focus = self.root_confirmation_return_focus.take();
        let root_entity = cx.entity();
        cx.notify();
        window.on_next_frame(move |window, app| {
            root_entity.update(app, |root, cx| {
                if root.root_confirmation_generation != generation || window.has_active_prompt() {
                    return;
                }
                if root.root_confirmation_owner.is_some() {
                    root.focus_root_confirmation(window, cx);
                    return;
                }
                if root.connection_prompt_modal_open {
                    root.focus_connection_prompt(window, cx);
                    return;
                }
                if root.connections_modal_is_active() {
                    root.focus_connection_editor(window, cx);
                    return;
                }
                if root.snippet_editor_modal_open {
                    window.focus(&root.snippet_editor_modal_focus_handle, cx);
                    return;
                }
                if root.pending_quit_intent.is_some() {
                    return;
                }
                if let Some(focus) = return_focus {
                    if root.focus_handle.contains(&focus, window) {
                        window.focus(&focus, cx);
                    } else {
                        window.focus(&root.focus_handle, cx);
                    }
                } else {
                    window.focus(&root.focus_handle, cx);
                }
            });
        });
    }

    /// 延迟到 overlay 已挂载后聚焦；连接认证提示仍具有更高优先级。
    ///
    /// @author kongweiguang
    fn schedule_root_confirmation_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let owner = self.root_confirmation_owner;
        let generation = self.root_confirmation_generation;
        let root_entity = cx.entity();
        window.on_next_frame(move |window, app| {
            root_entity.update(app, |root, cx| {
                if root.root_confirmation_owner != owner
                    || root.root_confirmation_generation != generation
                    || root.connection_prompt_modal_open
                {
                    return;
                }
                root.focus_root_confirmation(window, cx);
            });
        });
    }

    /// 文件与运维共享根 trap，再按各自规则聚焦；文件先聚焦关闭按钮，运维保留表单焦点。
    ///
    /// @author kongweiguang
    pub(super) fn focus_root_confirmation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.connection_prompt_modal_open {
            return;
        }
        window.focus(&self.connections_modal_focus_handle, cx);
        if self.root_confirmation_owner == Some(RootConfirmationOwner::Operations)
            && let Some(operations) = self.root_confirmation_operations_view.clone()
        {
            operations.update(cx, |view, cx| view.focus_root_confirmation(window, cx));
        } else if self.root_confirmation_owner == Some(RootConfirmationOwner::FileDelete)
            && let Some(pane) = self.root_confirmation_file_pane.clone()
        {
            let focus = pane.update(cx, |pane, cx| pane.global_dialog_focus_handle(cx));
            window.focus(&focus, cx);
        }
    }

    /// Escape/遮罩取消只调用 feature 的撤销入口；正在消费或提交的危险操作不作伪取消。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_root_confirmation(&mut self, cx: &mut Context<Self>) {
        match self.root_confirmation_owner {
            Some(RootConfirmationOwner::Operations) => {
                if let Some(operations) = self.root_confirmation_operations_view.clone() {
                    operations.update(cx, |view, cx| view.cancel_root_confirmation(cx));
                }
            }
            Some(RootConfirmationOwner::FileDelete) => {
                if let Some(pane) = self.root_confirmation_file_pane.clone() {
                    pane.update(cx, |pane, cx| pane.cancel_global_dialog(cx));
                }
            }
            Some(RootConfirmationOwner::Editor) => {
                if let Some(editor) = self.root_confirmation_editor.clone() {
                    editor.update(cx, |editor, cx| editor.cancel_root_confirmation(cx));
                }
            }
            None => {}
        }
    }

    /// 单独出现的连接确认也提升为 Root 模态，避免它只遮住左栏而让工作区仍可操作；
    /// 更高优先级模态（设置页或全局退出确认）打开时拒绝抢走焦点到未渲染分支。
    ///
    /// @author kongweiguang
    pub(super) fn prepare_connection_confirmation_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.root_confirmation_owner.is_some() || self.host_shutdown_requested {
            return false;
        }
        if !self.connections_modal_open {
            self.clear_pending_pane_focus();
            self.connections_modal_return_focus = window.focused(cx);
            self.connections_modal_open = true;
            self.connections_modal_generation = self.connections_modal_generation.wrapping_add(1);
            self.clear_keybinding_chord();
            self.pending_key_commits.clear();
            cx.notify();
            self.focus_connection_prompt(window, cx);
        }
        true
    }

    /// 先聚焦 Root 的 trap，再下一帧把输入移交给一次性认证框；用户名/密码确认本身保留 trap 焦点。
    ///
    /// @author kongweiguang
    pub(super) fn focus_connection_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.connections_panel.clone() else {
            return;
        };
        let focus_handle = self.connections_modal_focus_handle.clone();
        window.focus(&focus_handle, cx);
        let generation = self.connections_modal_generation;
        let root_entity = cx.entity();
        window.on_next_frame(move |window, app| {
            root_entity.update(app, |root, cx| {
                if !root.connection_prompt_modal_open
                    || !root.connections_modal_open
                    || root.connections_modal_generation != generation
                {
                    return;
                }
                panel.update(cx, |panel, cx| {
                    panel.focus_root_confirmation(window, cx);
                });
            });
        });
        self.cancel_unfocused_pane_compositions(window, cx);
    }

    /// 确认提示关闭但编辑器仍开时恢复表单输入，不让焦点落回被遮罩的终端。
    ///
    /// @author kongweiguang
    pub(super) fn focus_connection_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.connections_panel.clone() else {
            return;
        };
        let generation = self.connections_modal_generation;
        let root_entity = cx.entity();
        window.on_next_frame(move |window, app| {
            root_entity.update(app, |root, cx| {
                if !root.connections_modal_open
                    || root.connections_modal_suspended_for_preferences
                    || root.connection_prompt_modal_open
                    || root.connections_modal_generation != generation
                {
                    return;
                }
                if root.root_confirmation_owner.is_some() {
                    root.focus_root_confirmation(window, cx);
                    return;
                }
                panel.update(cx, |panel, cx| panel.focus_editor_primary_input(window, cx));
            });
        });
    }

    /// 遮罩、Escape 和取消按钮共用 ConnectionsPanel 的保存/脏草稿门禁。
    ///
    /// @author kongweiguang
    pub(super) fn request_close_connection_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.connections_modal_open || self.connection_prompt_modal_open {
            return;
        }
        if let Some(panel) = self.connections_panel.clone() {
            panel.update(cx, |panel, cx| panel.request_editor_close(window, cx));
        } else {
            self.close_connection_editor_modal(window, cx);
        }
    }

    /// 只有编辑器已通过自身关闭门禁后才撤下模态；延迟恢复时让其它模态、Quick Open、退出流程和系统提示保有焦点。
    ///
    /// @author kongweiguang
    pub(super) fn close_connection_editor_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.connections_modal_open {
            return;
        }
        self.connections_modal_open = false;
        self.connections_modal_suspended_for_preferences = false;
        self.preferences_panel
            .update(cx, |panel, cx| panel.set_return_to_host_editor(false, cx));
        self.connections_modal_generation = self.connections_modal_generation.wrapping_add(1);
        let return_focus = self.connections_modal_return_focus.take();
        let generation = self.connections_modal_generation;
        let root_entity = cx.entity();
        cx.notify();
        window.on_next_frame(move |window, app| {
            root_entity.update(app, |root, cx| {
                if root.connections_modal_generation != generation || window.has_active_prompt() {
                    return;
                }
                if root.root_confirmation_owner.is_some() {
                    root.focus_root_confirmation(window, cx);
                    return;
                }
                if terminal_input_modal_blocked(
                    logical_input_modal_blocked(
                        root.connections_modal_is_active(),
                        root.snippet_editor_modal_open || root.custom_agent_manager.is_some(),
                        false,
                        root.pending_quit_intent.is_some(),
                    ),
                    root.quick_open_modal_open,
                ) {
                    return;
                }
                if let Some(focus_handle) = return_focus {
                    if root.focus_handle.contains(&focus_handle, window) {
                        window.focus(&focus_handle, cx);
                    } else {
                        window.focus(&root.focus_handle, cx);
                    }
                } else {
                    window.focus(&root.focus_handle, cx);
                }
                root.cancel_unfocused_pane_compositions(window, cx);
            });
        });
    }
}
