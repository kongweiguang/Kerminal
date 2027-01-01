//! 文件新建目录、重命名与批量删除用例及名称输入框管理。
//!
//! @author kongweiguang

use gpui_kit::{
    AppContext as _, Context, Window,
    component::input::{InputEvent, InputState},
};
use kerminal_application::{
    AppResult, files::FileService, platform::external_launch::ExternalTargetLease,
};
use kerminal_domain::files::{DeleteTargetKind, FileEndpoint, FileEntryKind};
use tokio_util::sync::CancellationToken;

use crate::locale;

use super::{
    FilesPane, NameAction, child_endpoint, create_directory_destination,
    directory_path_error_message, endpoint_name, localized_error, panel_refresh_target,
    parent_endpoint, valid_item_name, view_mode,
};
/// 冻结一次新建或重命名提交所需的身份快照，防止迟到回执修改新目标或新目录。
pub(super) struct NameActionContext {
    expected_action: NameAction,
    side: usize,
    generation: u64,
    directory: FileEndpoint,
    request_target: FileEndpoint,
    refresh_parent: Option<FileEndpoint>,
}

/// 删除批处理逐项确认结果；失败项留在列表中供用户重新检查和选择。
#[derive(Default)]
struct BatchDeleteOutcome {
    total: usize,
    deleted: usize,
    issues: Vec<String>,
    cancelled_remaining: usize,
}

/// 执行已经二次确认的删除批次，逐项取消并保留失败目标的错误原因。
///
/// @author kongweiguang
async fn delete_file_entries(
    files: FileService,
    cancellation: CancellationToken,
    items: Vec<(
        String,
        FileEndpoint,
        DeleteTargetKind,
        Option<ExternalTargetLease>,
    )>,
) -> BatchDeleteOutcome {
    let total = items.len();
    let mut outcome = BatchDeleteOutcome {
        total,
        ..BatchDeleteOutcome::default()
    };
    for (index, (name, endpoint, kind, lease)) in items.into_iter().enumerate() {
        if cancellation.is_cancelled() {
            outcome.cancelled_remaining = total.saturating_sub(index);
            break;
        }
        let _external_target_scope = lease;
        match files
            .delete(cancellation.child_token(), endpoint, kind)
            .await
        {
            Ok(()) => outcome.deleted += 1,
            Err(error) => outcome
                .issues
                .push(format!("{name}: {}", localized_error(&error))),
        }
    }
    outcome
}

impl FilesPane {
    /// 首次取得真实 Window 后创建输入框；纯 Enter 提交当前名称动作，组合输入和修饰 Enter 留给 Input。
    ///
    /// @author kongweiguang
    pub(super) fn ensure_name_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.name_input.is_some() {
            return;
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(locale::text(
                "新文件夹名称 / 重命名",
                "Folder name / rename",
            ))
        });
        let subscription = cx.subscribe(&input, |pane, input, event, cx| match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter {
                secondary: false,
                shift: false,
            } if pane.name_action.is_some()
                && pane.delete_confirmation.is_none()
                && !input.read(cx).is_composing() =>
            {
                pane.confirm_global_dialog(cx);
            }
            InputEvent::PressEnter { .. } | InputEvent::Focus | InputEvent::Blur => {}
        });
        self.name_input = Some(input);
        self._name_subscription = Some(subscription);
    }

    /// 用户或完成通知刷新时保留正在导航的请求 endpoint；没有在途导航才回退到已提交目录。
    ///
    /// @author kongweiguang
    pub(super) fn refresh_panel(&mut self, side: usize, cx: &mut Context<Self>) {
        let panel = &self.panels[side];
        let Some(directory) = panel_refresh_target(
            &panel.endpoint,
            panel.requested_endpoint.as_ref(),
            panel.loading,
        )
        .cloned() else {
            return;
        };
        self.target_names.invalidate_endpoint(&directory);
        self.sync_target_name_requests(cx);
        self.permissions.clear_unsupported_in_directory(&directory);
        self.permissions.reset_selection();
        self.load_panel_at(side, directory, cx);
    }

    /// 开始创建目录并冻结目的目录；紧凑栏通过 Root 弹框提交，宽工作台保留原内联编辑。
    /// 页头已展示当前父目录，输入框默认预填短名称（仍支持相对子路径或绝对路径），减少重复长路径噪音。
    /// 名称和权限操作共用表单槽；原请求回执收尾前不能替换草稿或清除它的 busy 所有权。
    ///
    /// @author kongweiguang
    pub(crate) fn prepare_create_directory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.name_action_busy || self.permissions.busy {
            return;
        }
        self.ensure_name_input(window, cx);
        let side = self.active_side.min(1);
        let target = self.panels[side].endpoint.clone();
        if let Some(input) = &self.name_input {
            input.update(cx, |state, cx| {
                state.set_placeholder(
                    locale::text(
                        "文件夹名称（支持子路径）",
                        "Folder name (relative or full path)",
                    ),
                    window,
                    cx,
                );
                state.set_value("new-folder", window, cx);
            });
        }
        self.name_action = Some(NameAction::CreateDirectory);
        self.name_action_side = Some(side);
        self.name_action_target = Some(target);
        self.name_action_busy = false;
        self.permission_dialog_target = None;
        self.delete_confirmation = None;
        self.status = None;
        cx.notify();
    }

    /// 开始重命名时冻结所选 endpoint 并预填短名称，路径的父目录仍由 endpoint 类型保留。
    /// 已提交的文件表单保持独占，防止旧回执释放后来操作的 busy。
    ///
    /// @author kongweiguang
    pub(super) fn prepare_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.name_action_busy || self.permissions.busy {
            return;
        }
        self.ensure_name_input(window, cx);
        let side = self.active_side.min(1);
        let target = self.panels[side]
            .selected
            .as_ref()
            .map(|entry| entry.endpoint.clone());
        let name = target.as_ref().and_then(endpoint_name).unwrap_or_default();
        if let Some(input) = &self.name_input {
            input.update(cx, |state, cx| {
                state.set_placeholder(locale::text("新名称", "New name"), window, cx);
                state.set_value(name, window, cx);
            });
        }
        self.name_action = Some(NameAction::Rename);
        self.name_action_side = Some(side);
        self.name_action_target = target;
        self.name_action_busy = false;
        self.permission_dialog_target = None;
        self.delete_confirmation = None;
        self.status = None;
        cx.notify();
    }

    /// 验证名称为单一目录项后调用 FileService；成功由目录回读呈现，仅失败保留反馈，避免额外状态条。
    /// busy 独占该请求到真实完成；先释放操作所有权，再核验表单和目录代次，旧操作不打断新导航。
    ///
    /// @author kongweiguang
    pub(super) fn commit_name_action(&mut self, cx: &mut Context<Self>) {
        if self.name_action_busy {
            return;
        }
        let Some(action) = self.name_action else {
            return;
        };
        let Some(side) = self
            .name_action_side
            .filter(|side| *side < self.panels.len())
        else {
            return;
        };
        let Some(target) = self.name_action_target.clone() else {
            self.status = Some(
                locale::text(
                    "文件操作目标已失效。",
                    "The file action target is no longer available.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        let Some(input) = &self.name_input else {
            return;
        };
        let name = input.update(cx, |state, _| state.value().to_string());
        if action == NameAction::Rename && !valid_item_name(&name) {
            self.status = Some(
                locale::text(
                    "名称不能为空，且不能包含路径分隔符。",
                    "Enter a name without path separators.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let files = self.files.clone();
        let directory = self.panels[side].endpoint.clone();
        let generation = self.directory_navigation_generations[side];
        let external_target_lease = self.external_target_lease_for_endpoint(&target);
        match action {
            NameAction::CreateDirectory => {
                let destination = match create_directory_destination(&target, &name) {
                    Ok(destination) => destination,
                    Err(error) => {
                        self.status = Some(directory_path_error_message(error));
                        cx.notify();
                        return;
                    }
                };
                let created_parent = parent_endpoint(&destination);
                self.spawn_name_action(
                    NameActionContext {
                        expected_action: action,
                        side,
                        generation,
                        directory,
                        request_target: target,
                        refresh_parent: created_parent,
                    },
                    cx,
                    move |cancel| async move {
                        let _external_target_scope = external_target_lease;
                        files.create_directory(cancel, destination).await
                    },
                );
            }
            NameAction::Rename => {
                let source = target;
                let Some(parent) = parent_endpoint(&source) else {
                    self.status = Some(
                        locale::text("根路径不能重命名。", "The root path cannot be renamed.")
                            .to_string(),
                    );
                    cx.notify();
                    return;
                };
                let Some(destination) = child_endpoint(&parent, &name) else {
                    self.status = Some(
                        locale::text(
                            "目标名称不受当前文件系统支持。",
                            "The destination file system does not support that name.",
                        )
                        .to_string(),
                    );
                    cx.notify();
                    return;
                };
                let request_target = source.clone();
                self.spawn_name_action(
                    NameActionContext {
                        expected_action: action,
                        side,
                        generation,
                        directory,
                        request_target,
                        refresh_parent: Some(parent),
                    },
                    cx,
                    move |cancel| async move {
                        let _external_target_scope = external_target_lease;
                        files.rename(cancel, source, destination).await
                    },
                );
            }
        }
    }

    /// 统一新建目录与重命名的异步提交、代次校验与树/列表局部刷新路径。
    ///
    /// @author kongweiguang
    pub(super) fn spawn_name_action<F, Fut>(
        &mut self,
        ctx: NameActionContext,
        cx: &mut Context<Self>,
        operation: F,
    ) where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = AppResult<()>> + Send + 'static,
    {
        let executor = self.executor.clone();
        self.name_action_busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor.run(operation).await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    pane.name_action_busy = false;
                    if pane.name_action != Some(ctx.expected_action)
                        || pane.name_action_side != Some(ctx.side)
                        || pane.name_action_target.as_ref() != Some(&ctx.request_target)
                    {
                        cx.notify();
                        return;
                    }
                    if !pane.file_action_directory_is_current(
                        ctx.side,
                        ctx.generation,
                        &ctx.directory,
                    ) {
                        pane.name_action = None;
                        pane.name_action_side = None;
                        pane.name_action_target = None;
                        cx.notify();
                        return;
                    }
                    match result {
                        Ok(()) => {
                            pane.name_action = None;
                            pane.name_action_side = None;
                            pane.name_action_target = None;
                            pane.status = None;
                            let refreshed_tree = ctx
                                .refresh_parent
                                .filter(|parent| parent != &pane.panels[ctx.side].endpoint)
                                .is_some_and(|parent| {
                                    pane.refresh_tree_directory(ctx.side, parent, cx)
                                });
                            if !refreshed_tree {
                                pane.load_panel(ctx.side, cx);
                            }
                        }
                        Err(error) => pane.status = Some(localized_error(&error)),
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// 删除批次在真实回执前独占提交；确认后冻结项目与租约，目录是否可删仍由 FileService 判断。
    /// 首次触发直接打开模态确认框，不再同时向底部状态栏写入重复提示挤动布局；
    /// 树形模式下仅删除子目录项时优先局部刷新所属父节点，保留整树展开态。
    ///
    /// @author kongweiguang
    pub(super) fn delete_selected(&mut self, cx: &mut Context<Self>) {
        if self.delete_action_busy {
            return;
        }
        let side = self.active_side;
        let entries = if self.view_mode == view_mode::FilesViewMode::Tree {
            self.panels[side]
                .tree
                .selected_entries_postorder(self.show_hidden_files)
        } else {
            self.selected_entries(side)
        };
        if entries.is_empty() {
            self.status =
                Some(locale::text("请先选择要删除的项目。", "Select items to delete.").to_string());
            cx.notify();
            return;
        }
        let already_confirmed = self.delete_confirmation.as_ref().is_some_and(|confirmed| {
            confirmed.len() == entries.len()
                && confirmed
                    .iter()
                    .zip(&entries)
                    .all(|(left, right)| left.endpoint == right.endpoint)
        });
        if !already_confirmed {
            self.delete_confirmation = Some(entries);
            cx.notify();
            return;
        }

        let total = entries.len();
        let directory = self.panels[side].endpoint.clone();
        let generation = self.directory_navigation_generations[side];
        let mut affected_parents = Vec::<FileEndpoint>::new();
        for entry in &entries {
            if let Some(parent) = parent_endpoint(&entry.endpoint)
                && !affected_parents.contains(&parent)
            {
                affected_parents.push(parent);
            }
        }
        let items = entries
            .into_iter()
            .map(|entry| {
                let kind = if entry.kind == FileEntryKind::Directory {
                    DeleteTargetKind::Directory
                } else {
                    DeleteTargetKind::File
                };
                let lease = self.external_target_lease_for_endpoint(&entry.endpoint);
                (entry.name, entry.endpoint, kind, lease)
            })
            .collect::<Vec<_>>();
        self.delete_confirmation = None;
        self.delete_action_busy = true;
        let files = self.files.clone();
        let executor = self.executor.clone();
        self.status = Some(
            locale::text(
                format!("正在删除所选 {total} 项…"),
                format!("Deleting {total} selected items…"),
            )
            .to_string(),
        );
        cx.spawn(async move |this, cx| {
            let result =
                executor
                    .run(move |cancel| async move {
                        Ok(delete_file_entries(files, cancel, items).await)
                    })
                    .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    pane.delete_action_busy = false;
                    if !pane.file_action_directory_is_current(side, generation, &directory) {
                        cx.notify();
                        return;
                    }
                    pane.status = match result {
                        Ok(outcome)
                            if outcome.deleted == outcome.total
                                && outcome.cancelled_remaining == 0
                                && outcome.issues.is_empty() =>
                        {
                            None
                        }
                        Ok(outcome) => {
                            let mut message = locale::text(
                                format!("已删除 {}/{} 项。", outcome.deleted, outcome.total),
                                format!("Deleted {}/{} items.", outcome.deleted, outcome.total),
                            )
                            .to_string();
                            if outcome.cancelled_remaining > 0 {
                                message.push_str(&locale::text(
                                    format!(" 后续 {} 项已取消。", outcome.cancelled_remaining),
                                    format!(
                                        " {} remaining items were cancelled.",
                                        outcome.cancelled_remaining
                                    ),
                                ));
                            }
                            if !outcome.issues.is_empty() {
                                message.push_str(&format!(
                                    " {}: {}",
                                    locale::text("失败项", "Failed items"),
                                    outcome.issues.join(&locale::text("；", "; "))
                                ));
                            }
                            Some(message)
                        }
                        Err(error) => Some(localized_error(&error)),
                    };
                    let refresh_subtrees_only = pane.view_mode == view_mode::FilesViewMode::Tree
                        && !affected_parents.is_empty()
                        && affected_parents
                            .iter()
                            .all(|parent| parent != &pane.panels[side].endpoint);
                    if refresh_subtrees_only {
                        let mut fallback_to_root = false;
                        for parent in affected_parents {
                            if !pane.refresh_tree_directory(side, parent, cx) {
                                fallback_to_root = true;
                            }
                        }
                        if fallback_to_root {
                            pane.load_panel(side, cx);
                        }
                    } else {
                        pane.load_panel(side, cx);
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// 确认仍由原选择校验和原删除用例执行；选择变化后不会删除旧快照或其它目标。
    ///
    /// @author kongweiguang
    pub(crate) fn confirm_delete_confirmation(&mut self, cx: &mut Context<Self>) {
        if self.delete_confirmation.is_some() {
            self.delete_selected(cx);
        }
    }

    /// 关闭模态只撤销确认，不发送文件操作；原列表与选择可继续使用。
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_delete_confirmation(&mut self, cx: &mut Context<Self>) {
        if self.delete_confirmation.take().is_some() {
            self.status = None;
            cx.notify();
        }
    }
}
