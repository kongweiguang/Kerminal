//! The tag tools are kept active along with the workspace. Container navigation is retained in the Root directory, following the host/runtime scope defined in main.
//!
//! @author kongweiguang

use std::collections::{BTreeMap, HashSet};

use gpui_kit::{AppContext as _, Context, Entity, Subscription, Window};
use kerminal_application::preferences::ToolRailToolId;

use crate::features::{
    commands::{
        CommandsView, LogsView, SnippetCurrentCommandRequested, SnippetEditorVisibilityChanged,
        SnippetHostMoveRequested,
    },
    files::FilesPane,
    operations::{OperationsView, proxy_panel::ProxyApplicationPanel},
};

use super::{AppServices, RootView, snippet_editor, workspace_files};

#[derive(Default)]
pub(super) struct RetainedTabToolContents {
    commands_view: Option<Entity<CommandsView>>,
    snippet_editor_subscription: Option<Subscription>,
    snippet_fill_subscription: Option<Subscription>,
    snippet_current_command_subscription: Option<Subscription>,
    snippet_host_move_subscription: Option<Subscription>,
    logs_view: Option<Entity<LogsView>>,
    logs_fill_subscription: Vec<Subscription>,
    sftp_panel: Option<Entity<FilesPane>>,
    sftp_panel_subscription: Option<workspace_files::FilesPaneSubscriptions>,
    operations_views: BTreeMap<ToolRailToolId, Entity<OperationsView>>,
    operations_subscriptions: BTreeMap<ToolRailToolId, Subscription>,
    proxy_panels: BTreeMap<ToolRailToolId, Entity<ProxyApplicationPanel>>,
    proxy_subscriptions: BTreeMap<ToolRailToolId, Subscription>,
}

impl RetainedTabToolContents {
    /// When exiting a tag, first release it and disable reading. The container entity remains in the Root directory to prevent losing project navigation due to conflicts with the host's files.
    ///
    /// @author kongweiguang
    fn take_from_root(
        root: &mut RootView,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) -> Self {
        // Switching between tabs does not mean closing the draft mode, nor it can restore the focus of the old popover to the new tab in the next frame.
        root.snippet_editor_modal_return_focus = None;
        snippet_editor::sync_visibility(root, false, false, window, cx);
        if let Some(commands) = root.commands_view.clone() {
            commands.update(cx, |view, cx| {
                view.cancel_pending_snippet_command_request(cx)
            });
        }
        if let Some(view) = root.logs_view.clone() {
            view.update(cx, |view, cx| view.set_active(false, cx));
        }
        if let Some(panel) = root.sftp_panel.clone() {
            // The cache panel associated with the old Tab is no longer visible. Its ability to send frames and make requests has been disabled. However, the processes related to directory reading and transmission remain unchanged.
            panel.update(cx, |panel, cx| panel.set_active(false, cx));
            root.sync_file_delete_root_confirmation(panel, false, window, cx);
        }
        let mut operations_views = std::mem::take(&mut root.tool_rail_operations_views);
        for view in operations_views.values() {
            view.update(cx, |view, cx| view.set_active(false, cx));
            root.sync_operations_root_confirmation(view.clone(), false, window, cx);
        }
        let mut operations_subscriptions =
            std::mem::take(&mut root._tool_rail_operations_subscriptions);
        // The switch collection is still updated using the Tab key. Whether the container details are reset or not depends on the decisions made by the subsequent host/runtime projections.
        if let Some(containers) = operations_views.remove(&ToolRailToolId::Containers) {
            root.tool_rail_operations_views
                .insert(ToolRailToolId::Containers, containers);
        }
        if let Some(subscription) = operations_subscriptions.remove(&ToolRailToolId::Containers) {
            root._tool_rail_operations_subscriptions
                .insert(ToolRailToolId::Containers, subscription);
        }

        Self {
            commands_view: root.commands_view.take(),
            snippet_editor_subscription: root._snippet_editor_visibility_subscription.take(),
            snippet_fill_subscription: root._snippet_terminal_fill_subscription.take(),
            snippet_current_command_subscription: root._snippet_current_command_subscription.take(),
            snippet_host_move_subscription: root._snippet_host_move_subscription.take(),
            logs_view: root.logs_view.take(),
            logs_fill_subscription: std::mem::take(&mut root._logs_fill_subscription),
            sftp_panel: root.sftp_panel.take(),
            sftp_panel_subscription: root._sftp_panel_subscriptions.take(),
            operations_views,
            operations_subscriptions,
            proxy_panels: std::mem::take(&mut root.tool_rail_proxy_panels),
            proxy_subscriptions: std::mem::take(&mut root._tool_rail_proxy_panel_subscriptions),
        }
    }

    /// Restore the existing entity of the tag and retain the container entity of Root, ensuring that switching between the same host/runtime is consistent with the stable mount of main.
    ///
    /// @author kongweiguang
    fn restore_into_root(
        self,
        root: &mut RootView,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) {
        root.commands_view = self.commands_view;
        root._snippet_editor_visibility_subscription = self.snippet_editor_subscription;
        root._snippet_terminal_fill_subscription = self.snippet_fill_subscription;
        root._snippet_current_command_subscription = self.snippet_current_command_subscription;
        root._snippet_host_move_subscription = self.snippet_host_move_subscription;
        root.logs_view = self.logs_view;
        root._logs_fill_subscription = self.logs_fill_subscription;
        if root.commands_view.is_none() {
            root.commands_view = RootView::create_commands_view(&root.services, window, cx);
            (
                root._snippet_editor_visibility_subscription,
                root._snippet_terminal_fill_subscription,
                root._snippet_current_command_subscription,
                root._snippet_host_move_subscription,
            ) = RootView::subscribe_commands_view(root.commands_view.as_ref(), window, cx);
        }
        if root.logs_view.is_none() {
            root.logs_view = RootView::create_logs_view(&root.services, window, cx);
            root._logs_fill_subscription =
                RootView::subscribe_logs_view(root.logs_view.as_ref(), window, cx);
        }
        root.sftp_panel = self.sftp_panel;
        root._sftp_panel_subscriptions = self.sftp_panel_subscription;
        root.tool_rail_operations_views
            .extend(self.operations_views);
        root._tool_rail_operations_subscriptions
            .extend(self.operations_subscriptions);
        root.tool_rail_proxy_panels = self.proxy_panels;
        root._tool_rail_proxy_panel_subscriptions = self.proxy_subscriptions;

        if let Some(panel) = root.sftp_panel.clone() {
            let density = super::preferences::current_interface_density(root);
            panel.update(cx, |panel, cx| {
                panel.set_interface_density(density, cx);
                panel.refresh_locale(window, cx);
            });
        }
        let theme_mode = root.theme_mode;
        if let Some(view) = root.commands_view.clone() {
            view.update(cx, |view, cx| {
                view.set_theme_mode(theme_mode, cx);
                view.refresh_locale(window, cx);
            });
            snippet_editor::sync_visibility(
                root,
                view.read(cx).snippet_overlay_open(),
                false,
                window,
                cx,
            );
        }
        if let Some(view) = root.logs_view.clone() {
            view.update(cx, |view, cx| {
                view.set_theme_mode(theme_mode, cx);
                view.refresh_locale(window, cx);
            });
        }
        let operation_views = root
            .tool_rail_operations_views
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for view in operation_views {
            view.update(cx, |view, cx| {
                view.set_theme_mode(theme_mode, cx);
                view.refresh_locale(window, cx);
            });
        }
        root.refresh_proxy_panel(cx);
    }
}

impl RootView {
    /// Use the Tab key to quickly check the current state of the system and whether any maintenance operations are needed. Avoid treating hidden drafts or unconfirmed changes as read-only cache entries.
    ///
    /// @author kongweiguang
    pub(super) fn window_transfer_tool_blocker(
        &self,
        tab_id: &kerminal_domain::identity::TabId,
        cx: &mut Context<Self>,
    ) -> Option<&'static str> {
        self.window_tool_blocker(Some(tab_id), cx)
    }

    /// The same query also takes care of preserving any panels that existed before the first tag was created. This helps prevent losing any drafts without any tags when the window is closed.
    ///
    /// @author kongweiguang
    pub(super) fn window_tool_blocker(
        &self,
        tab_id: Option<&kerminal_domain::identity::TabId>,
        cx: &mut Context<Self>,
    ) -> Option<&'static str> {
        let current = self.tab_tool_contents_tab_id.as_ref() == tab_id;
        let retained = self.retained_tab_tool_contents.get(&tab_id.cloned());
        let commands = if current {
            self.commands_view.clone()
        } else {
            retained.and_then(|contents| contents.commands_view.clone())
        };
        let files = if current {
            self.sftp_panel.clone()
        } else {
            retained.and_then(|contents| contents.sftp_panel.clone())
        };
        let operations = if current {
            self.tool_rail_operations_views
                .values()
                .cloned()
                .collect::<Vec<_>>()
        } else {
            retained
                .map(|contents| contents.operations_views.values().cloned().collect())
                .unwrap_or_default()
        };
        let proxies = if current {
            self.tool_rail_proxy_panels
                .values()
                .cloned()
                .collect::<Vec<_>>()
        } else {
            retained
                .map(|contents| contents.proxy_panels.values().cloned().collect())
                .unwrap_or_default()
        };
        if commands.is_some_and(|view| view.update(cx, |view, cx| view.window_transfer_blocked(cx)))
        {
            return Some("请先保存或处理此标签的片段、工作流和命令草稿。");
        }
        if files.is_some_and(|pane| pane.read(cx).window_transfer_blocked()) {
            return Some("请先完成此标签的文件操作或处理文件草稿。");
        }
        if operations
            .iter()
            .any(|view| view.read(cx).window_transfer_blocked(cx))
            || proxies
                .iter()
                .any(|panel| panel.read(cx).window_transfer_blocked())
        {
            return Some("请先完成此标签的运维操作或处理转发草稿。");
        }
        None
    }

    /// The Controller first submits the activity tags, after which the view becomes inactive. During this transition period, projecting the new target onto the old entities is not allowed.
    ///
    /// @author kongweiguang
    pub(super) fn tab_tool_contents_are_current(&self) -> bool {
        self.tab_tool_contents_tab_id
            == self
                .workspace_controller
                .as_ref()
                .and_then(|controller| controller.snapshot().active_tab_id.clone())
    }

    /// All tags use the same interface for interaction and application services. Query results, variables, and draft versions of edited content are stored separately, without any copying of business data being necessary.
    ///
    /// @author kongweiguang
    pub(super) fn create_commands_view(
        services: &AppServices,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<CommandsView>> {
        services.commands.clone().map(|commands| {
            let executor = services.executor.clone();
            let execution = kerminal_application::commands::SnippetExecutionService::new(
                commands.clone(),
                services.sessions.clone(),
            );
            cx.new(|cx| {
                let mut view = CommandsView::new(commands, executor, window, cx)
                    .with_snippet_execution_service(execution);
                if let Some(service) = services.configuration_validation.clone() {
                    view = view.with_configuration_validation(service);
                }
                if let Some(service) = services.configuration_directory.clone() {
                    view = view.with_configuration_directory(service);
                }
                if let Some(service) = services.snippet_transfer_files.clone() {
                    view = view.with_snippet_transfer_files(service);
                }
                view
            })
        })
    }

    /// Background tags can perform their own operations, but late-running events should not attempt to open the editor for the current tag or take control of the terminal’s focus.
    ///
    /// @author kongweiguang
    pub(super) fn subscribe_commands_view(
        view: Option<&Entity<CommandsView>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (
        Option<Subscription>,
        Option<Subscription>,
        Option<Subscription>,
        Option<Subscription>,
    ) {
        let Some(view) = view else {
            return (None, None, None, None);
        };
        let editor = cx.subscribe_in(
            view,
            window,
            |root, source, event: &SnippetEditorVisibilityChanged, window, cx| {
                if root.commands_view.as_ref() == Some(source) {
                    snippet_editor::sync_visibility(
                        root,
                        event.open,
                        event.focus_command_draft,
                        window,
                        cx,
                    );
                }
            },
        );
        let fill = cx.subscribe_in(view, window, |root, source, event, window, cx| {
            snippet_editor::focus_terminal_after_fill(root, source, event, window, cx);
        });
        let current_command = cx.subscribe_in(
            view,
            window,
            |root, source, event: &SnippetCurrentCommandRequested, window, cx| {
                if root.commands_view.as_ref() == Some(source) {
                    super::command_blocks::request_snippet_current_command(
                        root,
                        source.clone(),
                        event.clone(),
                        window,
                        cx,
                    );
                }
            },
        );
        let move_host = cx.subscribe_in(
            view,
            window,
            |root, source, target: &SnippetHostMoveRequested, window, cx| {
                if root.commands_view.as_ref() != Some(source)
                    || !root.tab_tool_contents_are_current()
                {
                    return;
                }
                if let Err(error) = root.move_snippets_host(*target, window, cx) {
                    root.status = Some(crate::locale::text(
                        format!("移动片段失败：{error}"),
                        format!("Could not move snippets: {error}"),
                    ));
                    cx.notify();
                }
            },
        );
        (
            Some(editor),
            Some(fill),
            Some(current_command),
            Some(move_host),
        )
    }

    /// The hidden navigation events related to being late cannot be switched using the shared editor, nor can they be activated through the root confirmation mechanism.
    ///
    /// @author kongweiguang
    pub(super) fn is_cached_sftp_panel(&self, pane: &Entity<FilesPane>) -> bool {
        self.retained_tab_tool_contents.values().any(|contents| {
            contents
                .sftp_panel
                .as_ref()
                .is_some_and(|current| current.entity_id() == pane.entity_id())
        })
    }

    /// When the workspace label changes, the existing entities will be reattached. Only the view cache of tags that have been closed will be cleared.
    ///
    /// @author kongweiguang
    pub(super) fn reconcile_tab_tool_contents(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(controller) = self.workspace_controller.as_ref() else {
            return;
        };
        let snapshot = controller.snapshot();
        let active_tab_id = snapshot.active_tab_id.clone();
        let live_tab_ids = snapshot
            .terminal_tabs
            .iter()
            .map(|tab| tab.id().clone())
            .collect::<HashSet<_>>();

        if self.tab_tool_contents_tab_id != active_tab_id {
            let outgoing = RetainedTabToolContents::take_from_root(self, window, cx);
            if self
                .tab_tool_contents_tab_id
                .as_ref()
                .is_none_or(|tab_id| live_tab_ids.contains(tab_id))
            {
                self.retained_tab_tool_contents
                    .insert(self.tab_tool_contents_tab_id.clone(), outgoing);
            }

            let incoming = self
                .retained_tab_tool_contents
                .remove(&active_tab_id)
                .unwrap_or_default();
            self.tab_tool_contents_tab_id = active_tab_id;
            incoming.restore_into_root(self, window, cx);
            self.refresh_commands_session(cx);
        }

        self.retained_tab_tool_contents
            .retain(|tab_id, _| tab_id.as_ref().is_none_or(|id| live_tab_ids.contains(id)));
    }
}
