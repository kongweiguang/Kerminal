//! Cleanup entry for terminals that have left the workspace layout but are still held by the SessionService.
//!
//! The panel only projects the WorkspaceRuntime's single authoritative owner; close intents and receipts always use the original SessionId.
//!
//! @author kongweiguang

use std::future::Future;

use gpui_kit::{
    ClickEvent, Context, EventEmitter, IntoElement, Render, SharedString, Window,
    component::{
        Disableable as _,
        button::{Button, ButtonVariants as _},
        scroll::ScrollableElement as _,
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::sessions::{DEFAULT_SESSION_CLOSE_BUDGET, SessionDeadline};
use kerminal_domain::identity::{PaneId, SessionId, TabId};

use super::{RootView, workspace_runtime::WorkspaceRuntime};
use crate::theme::ThemeTokens;

const ORPHAN_CLEANUP_PAGE_SIZE: usize = 8;

/// Orphan list rows are generated from the Runtime owner and store neither target credentials nor a second copy of cleanup state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct WorkspaceOrphanCleanupItem {
    pub session_id: SessionId,
    pub tab_id: TabId,
    pub pane_id: PaneId,
    pub status: SharedString,
    pub cleanup_in_flight: bool,
}

/// The panel only expresses retrying by the original SessionId; batch events are executed by Root in sequence under one absolute deadline.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum WorkspaceOrphanCleanupEvent {
    Retry(SessionId),
    RetryAll,
}

/// The cleanup panel holds no resource owner; list scroll state is held per identity by the Kit's Scrollable element.
pub(super) struct WorkspaceOrphanCleanupPanel {
    items: Vec<WorkspaceOrphanCleanupItem>,
    page: usize,
}

impl EventEmitter<WorkspaceOrphanCleanupEvent> for WorkspaceOrphanCleanupPanel {}

impl WorkspaceOrphanCleanupPanel {
    /// Creates the panel without business state; real cleanup records are only injected by Root from the WorkspaceRuntime.
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            page: 0,
        }
    }

    /// Replaces the Runtime projection while preserving scroll position, so the display layer never becomes a second orphan-resource registry.
    pub fn set_items(
        &mut self,
        mut items: Vec<WorkspaceOrphanCleanupItem>,
        cx: &mut Context<Self>,
    ) {
        items.sort_by(|left, right| left.session_id.cmp(&right.session_id));
        self.items = items;
        let page_count = self.items.len().div_ceil(ORPHAN_CLEANUP_PAGE_SIZE).max(1);
        self.page = self.page.min(page_count - 1);
        cx.notify();
    }

    /// Tells Root whether the panel should occupy the global cleanup area, so an empty state leaves no meaningless banner.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Paints a bounded scrolling list from the real owner projection; failed cleanup items keep their retryable identity throughout.
    fn render_items(
        &self,
        theme: ThemeTokens,
        start: usize,
        cx: &mut Context<Self>,
    ) -> Vec<gpui_kit::AnyElement> {
        self.items
            .iter()
            .skip(start)
            .take(ORPHAN_CLEANUP_PAGE_SIZE)
            .map(|item| {
                let session_id = item.session_id.clone();
                let status = item.status.clone();
                let session_label = SharedString::from(item.session_id.as_str());
                let origin = crate::locale::text(
                    format!("原标签 {} · pane {}", item.tab_id, item.pane_id),
                    format!("Original tab {} · pane {}", item.tab_id, item.pane_id),
                );
                let retry_label = if item.cleanup_in_flight {
                    crate::locale::text("正在清理…", "Cleaning…")
                } else {
                    crate::locale::text("重试", "Retry")
                };
                div()
                    .id(format!("orphan-session-{}", item.session_id))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(theme.background)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme.muted)
                                    .child(origin),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme.foreground)
                                    .child(session_label),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(if item.cleanup_in_flight {
                                        theme.muted
                                    } else {
                                        theme.error
                                    })
                                    .child(status),
                            ),
                    )
                    .child(
                        Button::new(format!("retry-orphan-{}", item.session_id))
                            .compact()
                            .ghost()
                            .disabled(item.cleanup_in_flight)
                            .label(retry_label)
                            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                cx.emit(WorkspaceOrphanCleanupEvent::Retry(session_id.clone()));
                            })),
                    )
                    .into_any_element()
            })
            .collect()
    }
}

impl Default for WorkspaceOrphanCleanupPanel {
    /// Keeps GPUI entity assembly lightweight, with an initially empty projection and no inference of old resource state.
    fn default() -> Self {
        Self::new()
    }
}

impl Render for WorkspaceOrphanCleanupPanel {
    /// The cleanup panel follows the Kit global light/dark theme, with controlled list height and visible row count.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let count = self.items.len();
        let page_count = count.div_ceil(ORPHAN_CLEANUP_PAGE_SIZE).max(1);
        let page = self.page.min(page_count - 1);
        let can_retry_all = self.items.iter().any(|item| !item.cleanup_in_flight);
        let items = self.render_items(theme, page * ORPHAN_CLEANUP_PAGE_SIZE, cx);

        div()
            .id("workspace-orphan-cleanup")
            .w_full()
            .max_h(px(280.))
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded_md()
            .bg(theme.panel)
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.))
                            .text_color(theme.foreground)
                            .child(crate::locale::text(
                                format!("有 {count} 个终端等待清理"),
                                format!("{count} orphan terminals need cleanup"),
                            )),
                    )
                    .child(
                        Button::new("retry-all-orphan-sessions")
                            .compact()
                            .primary()
                            .disabled(!can_retry_all)
                            .label(crate::locale::text("重试全部", "Retry all"))
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                cx.emit(WorkspaceOrphanCleanupEvent::RetryAll);
                            })),
                    )
                    .child(div().text_size(px(11.)).text_color(theme.muted).child(
                        crate::locale::text(
                            format!("第 {} / {} 页", page + 1, page_count),
                            format!("Page {} / {}", page + 1, page_count),
                        ),
                    ))
                    .child(
                        Button::new("workspace-orphan-cleanup-previous")
                            .compact()
                            .ghost()
                            .disabled(page == 0)
                            .label("‹")
                            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                panel.page = panel.page.saturating_sub(1);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("workspace-orphan-cleanup-next")
                            .compact()
                            .ghost()
                            .disabled(page + 1 >= page_count)
                            .label("›")
                            .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                                panel.page = (panel.page + 1).min(page_count - 1);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id("workspace-orphan-cleanup-list")
                    .w_full()
                    .max_h(px(224.))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .overflow_y_scrollbar()
                    .children(items),
            )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct OrphanCleanupTicket {
    session_id: SessionId,
    generation: u64,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum OrphanCleanupCompletion {
    Removed,
    Retryable,
    Stale,
}

/// Only applies an explicit close ACK matching the in-flight generation to the owner; both failure and cancellation keep the original owner.
/// Returns the original owner so the single teardown entry can release attached resources — late or duplicate ACKs never produce release credentials.
///
/// @author kongweiguang
fn apply_orphan_cleanup_result(
    runtime: &mut WorkspaceRuntime,
    ticket: &OrphanCleanupTicket,
    result: Result<(), String>,
    failure_status: SharedString,
) -> (
    OrphanCleanupCompletion,
    Option<super::workspace_runtime::OrphanCleanupSession>,
) {
    match result {
        Ok(()) => match runtime.finish_orphan_cleanup(&ticket.session_id, ticket.generation) {
            Some(owner) => (OrphanCleanupCompletion::Removed, Some(owner)),
            None => (OrphanCleanupCompletion::Stale, None),
        },
        Err(_) => {
            if runtime.fail_orphan_cleanup(&ticket.session_id, ticket.generation, failure_status) {
                (OrphanCleanupCompletion::Retryable, None)
            } else {
                (OrphanCleanupCompletion::Stale, None)
            }
        }
    }
}

/// Executes batch closes serially; single concurrency and one shared absolute deadline bound the pre-exit cleanup occupation.
async fn close_orphan_cleanup_batch<F, Fut>(
    tickets: Vec<OrphanCleanupTicket>,
    deadline: SessionDeadline,
    mut close_one: F,
) -> Vec<(OrphanCleanupTicket, Result<(), String>)>
where
    F: FnMut(SessionId, SessionDeadline) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let mut results = Vec::with_capacity(tickets.len());
    for ticket in tickets {
        let result = close_one(ticket.session_id.clone(), deadline).await;
        results.push((ticket, result));
    }
    results
}

/// The root view synchronizes orphan owner projections through this helper, while all business facts still come from the Runtime.
pub(super) fn orphan_cleanup_items(runtime: &WorkspaceRuntime) -> Vec<WorkspaceOrphanCleanupItem> {
    runtime
        .orphan_cleanup_sessions()
        .map(|(_, owner)| WorkspaceOrphanCleanupItem {
            session_id: owner.session_id.clone(),
            tab_id: owner.tab_id.clone(),
            pane_id: owner.pane_id.clone(),
            status: owner.status.clone(),
            cleanup_in_flight: owner.cleanup_in_flight,
        })
        .collect()
}

impl RootView {
    /// All three close receipts share the owner retirement gate; only success of the current generation cleans tools and refreshes the original container target.
    /// The original owner is first retrieved from the Runtime, so a current pane or layout operation generation cannot wrongly clean up new resources.
    ///
    /// @author kongweiguang
    pub(super) fn apply_workspace_orphan_cleanup_result(
        &mut self,
        session_id: &SessionId,
        generation: u64,
        result: Result<(), String>,
        cx: &mut Context<RootView>,
    ) -> OrphanCleanupCompletion {
        let failure_status = result
            .as_ref()
            .err()
            .map(|message| {
                crate::locale::text(
                    format!("关闭未确认，资源仍保留，可重试：{message}"),
                    format!(
                        "Close was not confirmed; the resource is retained for retry: {message}"
                    ),
                )
            })
            .unwrap_or_else(|| crate::locale::text("清理完成。", "Cleanup complete."));
        let ticket = OrphanCleanupTicket {
            session_id: session_id.clone(),
            generation,
        };
        let (completion, removed_owner) = apply_orphan_cleanup_result(
            &mut self.workspace_runtime,
            &ticket,
            result,
            failure_status,
        );
        if let Some(owner) = removed_owner {
            let cancelled_split_operation = self
                .workspace_resource_operations
                .get(&owner.pane_id)
                .filter(|entry| entry.cancel_requested())
                .map(|entry| entry.operation_id().to_owned());
            self.mark_container_exec_target_dirty(&owner.pane_id, cx);
            if let Some(tools) = self.workspace_tools.remove(&owner.session_id) {
                self.terminal_tools_runtime.cancel_source(tools.entity_id());
            }
            self.workspace_tool_subscriptions.remove(&owner.session_id);
            if matches!(&completion, OrphanCleanupCompletion::Removed)
                && let Some(operation_id) = cancelled_split_operation
            {
                self.schedule_cancelled_workspace_split_finalize(
                    &owner.tab_id,
                    &owner.pane_id,
                    &operation_id,
                    cx,
                );
            }
        }
        completion
    }

    /// Retry events received through the panel subscription look up the unique Runtime owner by explicit session ID only.
    /// Receipts and layout closes share the retirement entry, and failed or expired results always keep the owner and its attached resources.
    ///
    /// @author kongweiguang
    pub(super) fn handle_workspace_orphan_cleanup_event(
        &mut self,
        event: WorkspaceOrphanCleanupEvent,
        cx: &mut Context<RootView>,
    ) {
        let session_ids = match event {
            WorkspaceOrphanCleanupEvent::Retry(session_id) => vec![session_id],
            WorkspaceOrphanCleanupEvent::RetryAll => self
                .workspace_runtime
                .orphan_cleanup_sessions()
                .map(|(session_id, _)| session_id.clone())
                .collect(),
        };
        let mut tickets = Vec::new();
        for session_id in session_ids {
            let generation = self.workspace_runtime.begin_orphan_cleanup(
                &session_id,
                crate::locale::text(
                    "正在关闭；资源 owner 保留到确认完成。",
                    "Closing; the resource owner stays until confirmed.",
                ),
            );
            if let Ok(generation) = generation {
                tickets.push(OrphanCleanupTicket {
                    session_id,
                    generation,
                });
            }
        }
        for ticket in &tickets {
            self.cancel_workspace_session_input_for_close(&ticket.session_id, cx);
            if let Some(watcher) = self.session_watch_cancellations.remove(&ticket.session_id) {
                watcher.cancel();
            }
            self.terminal_tools_runtime
                .cancel_session(&ticket.session_id);
        }
        self.refresh_workspace_orphan_cleanup(cx);
        if tickets.is_empty() {
            return;
        }

        let close_deadline = SessionDeadline::now() + DEFAULT_SESSION_CLOSE_BUDGET;
        let completion_tickets = tickets.clone();
        let services = self.services.clone();
        let session_service = services.sessions.clone();
        let executor = services.executor.clone();
        cx.spawn(async move |this, cx| {
            let results = executor
                .run(move |_cancellation| async move {
                    Ok(close_orphan_cleanup_batch(
                        tickets,
                        close_deadline,
                        move |session_id, deadline| {
                            let sessions = session_service.clone();
                            async move {
                                sessions
                                    .close_until(session_id, deadline)
                                    .await
                                    .map_err(|error| error.public_message().to_owned())
                            }
                        },
                    )
                    .await)
                })
                .await;
            let results = match results {
                Ok(results) => results,
                Err(error) => completion_tickets
                    .into_iter()
                    .map(|ticket| (ticket, Err(error.public_message().to_owned())))
                    .collect(),
            };
            let _ = this.update(cx, |root, cx| {
                for (ticket, result) in results {
                    root.apply_workspace_orphan_cleanup_result(
                        &ticket.session_id,
                        ticket.generation,
                        result,
                        cx,
                    );
                }
                root.refresh_workspace_orphan_cleanup(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Only refreshes the real orphan projection; Root decides whether the empty panel is hidden from the global position.
    pub(super) fn refresh_workspace_orphan_cleanup(&mut self, cx: &mut Context<RootView>) {
        let items = orphan_cleanup_items(&self.workspace_runtime);
        if let Some(panel) = self.workspace_orphan_cleanup_panel.as_ref() {
            panel.update(cx, |panel, cx| panel.set_items(items, cx));
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_workspace_orphan_cleanup.rs"]
mod tests;
