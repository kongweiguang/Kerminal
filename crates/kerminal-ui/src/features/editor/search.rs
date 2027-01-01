//! The editor handles the background coordination involved in finding and replacing text; processes such as re-scans, location determination, and replacement planning must not block the GPUI thread.
//!
//! @author kongweiguang

use std::{ops::Range, sync::Arc, time::Duration};

use gpui_kit::{
    AppContext as _, Context, Entity, HighlightStyle, Window,
    component::input::{EditorState, TextDecoration},
};
use kerminal_application::AppError;
use kerminal_domain::files::FileEndpoint;
use tokio_util::sync::CancellationToken;

use super::search_model::{
    EditorSearchIndex, EditorSearchMatcher, EditorSearchOption, SearchWorkError,
};
use super::workspace::{EditorStatus, FileEditorWorkspace};
use crate::{primitives::RequestTicket, theme::ThemeTokens};

const SEARCH_DEBOUNCE: Duration = Duration::from_millis(70);

/// Normal hits and current hits are distinguished by different color schemes: normal hits use one theme-colored alert indicator, while current hits use a highlighted color scheme. These color schemes directly affect the appearance of the matched characters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct SearchDecorationStyles {
    normal: HighlightStyle,
    active: HighlightStyle,
}

impl SearchDecorationStyles {
    /// Generates dual-color text styles based on the provided color palette. You can choose the foreground color according to your desired contrast settings. Changing colors doesn’t require re-scrolling the document or rebuilding the editor.
    pub(super) fn from_theme(theme: ThemeTokens) -> Self {
        let normal_background = theme.warning;
        let active_background = theme.accent;
        Self {
            normal: HighlightStyle {
                color: Some(theme.foreground_on(normal_background)),
                background_color: Some(normal_background),
                ..Default::default()
            },
            active: HighlightStyle {
                color: Some(theme.foreground_on(active_background)),
                background_color: Some(active_background),
                ..Default::default()
            },
        }
    }
}

/// The search bar provides feedback on the current unique backend operations, ensuring that scanning or replacement processes are not mistakenly marked as completed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum SearchActivity {
    #[default]
    Idle,
    Scanning,
    Locating,
    Replacing,
}

/// Search for fixed files of bills, read the text and query the generation. Asynchronous receipts cannot be written across generations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SearchTicket {
    endpoint: FileEndpoint,
    load_generation: u64,
    document_generation: u64,
    search_generation: u64,
}

/// The results of the active document only retain one snapshot of the main text, the exact number of items, and the bounded sparse index.
#[derive(Clone)]
pub(super) struct EditorSearchResults {
    ticket: SearchTicket,
    text: Arc<str>,
    matcher: EditorSearchMatcher,
    index: Arc<EditorSearchIndex>,
}

impl EditorSearchResults {
    /// The UI only displays precise counts, without revealing any information about sparse indexes or treating highlighted items as total hits.
    pub(super) fn total_matches(&self) -> usize {
        self.index.total_matches()
    }
}

/// The scan results are pre-processed to ensure that only relevant activities are executed. This helps prevent the need for re-scans of large documents during UI callbacks.
struct SearchScanOutput {
    text: Arc<str>,
    matcher: EditorSearchMatcher,
    index: EditorSearchIndex,
    selected_index: Option<usize>,
    selected_range: Option<Range<usize>>,
}

/// The current item replaces the complete UI snapshot of the receipt. Generation, matching sequence, and the editor must be reviewed as a single result.
///
/// @author kongweiguang
struct ReplaceCurrentCompletion {
    ticket: SearchTicket,
    operation_generation: u64,
    selected_index: usize,
    editor: Entity<EditorState>,
    result: Result<Result<Option<String>, SearchWorkError>, AppError>,
}

/// The full replacement confirmation email also includes information about the version ticket, editor, and target endpoint. This helps ensure that late results are not written to another document.
///
/// @author kongweiguang
struct ReplaceAllCompletion {
    ticket: SearchTicket,
    operation_generation: u64,
    editor: Entity<EditorState>,
    endpoint: FileEndpoint,
    result: Result<Result<(String, usize), SearchWorkError>, AppError>,
}

impl FileEditorWorkspace {
    /// The theme changes only refresh the existing bounded decorations; search indexes and asynchronous tasks are still managed by the original generation.
    pub(super) fn update_search_decoration_theme(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) {
        let styles = SearchDecorationStyles::from_theme(theme);
        if self.search_decoration_styles == styles {
            return;
        }
        self.search_decoration_styles = styles;
        self.apply_search_decorations(cx);
    }

    /// Only initiate background scanning for generations when input or active files change. The GPUI thread does not process the actual strings.
    pub(super) fn sync_search_query(&mut self, query: String, cx: &mut Context<Self>) {
        self.search_query = query;
        self.start_search(true, cx);
        cx.notify();
    }

    /// Read the query from the input entity to avoid consuming old values that have not yet been synchronized to the workspace fields due to tag switching.
    pub(super) fn current_search_query(&self, cx: &mut Context<Self>) -> String {
        self.find_input
            .update(cx, |state, _| state.value().to_string())
    }

    /// After switching the options, recompiling the same rule ensures that the semantics of search, navigation, and replacement functions remain consistent.
    pub(super) fn toggle_search_option(
        &mut self,
        option: EditorSearchOption,
        cx: &mut Context<Self>,
    ) {
        match option {
            EditorSearchOption::MatchCase => {
                self.search_options.match_case = !self.search_options.match_case
            }
            EditorSearchOption::WholeWord => {
                self.search_options.whole_word = !self.search_options.whole_word
            }
            EditorSearchOption::Regex => self.search_options.regex = !self.search_options.regex,
        }
        let query = self
            .find_input
            .update(cx, |state, _| state.value().to_string());
        self.sync_search_query(query, cx);
    }

    /// The generation of this document has been updated due to changes in the editing content. After the old snapshot becomes invalid in the backend, the calculation is re performed on the new snapshot without moving the cursor.
    pub(super) fn refresh_search_document(
        &mut self,
        endpoint: &FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.iter_mut().find(|tab| &tab.endpoint == endpoint) else {
            return;
        };
        tab.document_generation = tab.document_generation.wrapping_add(1).max(1);
        if self.active_endpoint.as_ref() == Some(endpoint) && self.search_visible() {
            self.start_search(false, cx);
        }
        cx.notify();
    }

    /// Cancel all operations and clear the decorations when canceling the search, to avoid delaying the recovery of the canceled results.
    pub(super) fn clear_search_projection(&mut self, cx: &mut Context<Self>) {
        self.search_generation = next_generation(self.search_generation);
        self.cancel_search_operation();
        self.search_results = None;
        self.search_current_range = None;
        self.search_match_index = None;
        self.search_error = None;
        self.clear_search_decorations(cx);
    }

    /// During the circular navigation process, the system maintains precise tracking of the total number of items. When the first batch of highlighted items is exceeded, the system uses backend sparse indexing to locate the desired items accordingly.
    ///
    /// @author kongweiguang
    pub(super) fn move_search(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.search_activity != SearchActivity::Idle {
            return;
        }
        let Some(results) = self.search_results.clone() else {
            return;
        };
        let count = results.index.total_matches();
        if count == 0 {
            return;
        }
        let target_index = match self.search_match_index {
            None if forward => 0,
            None => count - 1,
            Some(index) if forward => (index + 1) % count,
            Some(0) => count - 1,
            Some(index) => index - 1,
        };
        self.search_match_index = Some(target_index);
        if let Some(range) = results.index.highlights().get(target_index).cloned() {
            self.apply_search_range(&results.ticket, target_index, range, cx);
            return;
        }

        let (operation_generation, cancellation) =
            self.begin_search_operation(SearchActivity::Locating);
        self.search_current_range = None;
        self.apply_search_decorations(cx);
        let matcher = results.matcher.clone();
        let text = results.text.clone();
        let index = results.index.clone();
        let ticket = results.ticket.clone();
        let executor = self.executor.clone();
        let background = cx.background_executor().clone();
        let window_handle = self.window_handle;
        let task = cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation.clone(), move |work_cancellation| async move {
                    let result = background
                        .spawn(async move {
                            matcher.resolve_range_at(
                                &text,
                                &index,
                                target_index,
                                &work_cancellation,
                            )
                        })
                        .await;
                    Ok::<_, AppError>(result)
                })
                .await;
            let _ = cx.update_window(window_handle, |_, _, app| {
                let _ = this.update(app, |workspace, cx| {
                    workspace.finish_search_navigation(
                        ticket,
                        operation_generation,
                        target_index,
                        result,
                        cx,
                    );
                });
            });
        });
        self.search_operation_task = Some(task);
        cx.notify();
    }

    /// The current item is replaced in the thread pool. After returning to the UI, verify the file generation again, and edit it based on whether it is in a read-only state or not.
    ///
    /// @author kongweiguang
    pub(super) fn replace_current(
        &mut self,
        replacement: String,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_replace_match() {
            return;
        }
        let Some(results) = self.search_results.clone() else {
            return;
        };
        let Some(range) = self.search_current_range.clone() else {
            return;
        };
        let Some(editor) = self.active_tab().and_then(|tab| tab.editor.clone()) else {
            return;
        };
        let selected_index = self.search_match_index.unwrap_or(0);
        let (operation_generation, cancellation) =
            self.begin_search_operation(SearchActivity::Replacing);
        let matcher = results.matcher.clone();
        let text = results.text.clone();
        let ticket = results.ticket.clone();
        let executor = self.executor.clone();
        let background = cx.background_executor().clone();
        let window_handle = self.window_handle;
        let replacement_for_worker = replacement;
        let task = cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation.clone(), move |work_cancellation| async move {
                    let result = background
                        .spawn(async move {
                            matcher.replace_current(
                                &text,
                                &range,
                                &replacement_for_worker,
                                &work_cancellation,
                            )
                        })
                        .await;
                    Ok::<_, AppError>(result)
                })
                .await;
            let _ = cx.update_window(window_handle, |_, window, app| {
                let _ = this.update(app, |workspace, cx| {
                    workspace.finish_replace_current(
                        ReplaceCurrentCompletion {
                            ticket,
                            operation_generation,
                            selected_index,
                            editor,
                            result,
                        },
                        window,
                        cx,
                    );
                });
            });
        });
        self.search_operation_task = Some(task);
        cx.notify();
    }

    /// All text content is generated dynamically in the background. The UI is only submitted once, after the version and permissions have been reviewed. This reduces unnecessary operations and improves performance.
    ///
    /// @author kongweiguang
    pub(super) fn replace_all(
        &mut self,
        replacement: String,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_replace_match() {
            return;
        }
        let Some(results) = self.search_results.clone() else {
            return;
        };
        let Some(editor) = self.active_tab().and_then(|tab| tab.editor.clone()) else {
            return;
        };
        let (operation_generation, cancellation) =
            self.begin_search_operation(SearchActivity::Replacing);
        let matcher = results.matcher.clone();
        let text = results.text.clone();
        let ticket = results.ticket.clone();
        let endpoint = ticket.endpoint.clone();
        let executor = self.executor.clone();
        let background = cx.background_executor().clone();
        let window_handle = self.window_handle;
        let task = cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation.clone(), move |work_cancellation| async move {
                    let result = background
                        .spawn(async move {
                            matcher.replace_all(&text, &replacement, &work_cancellation)
                        })
                        .await;
                    Ok::<_, AppError>(result)
                })
                .await;
            let _ = cx.update_window(window_handle, |_, window, app| {
                let _ = this.update(app, |workspace, cx| {
                    workspace.finish_replace_all(
                        ReplaceAllCompletion {
                            ticket,
                            operation_generation,
                            editor,
                            endpoint,
                            result,
                        },
                        window,
                        cx,
                    );
                });
            });
        });
        self.search_operation_task = Some(task);
        cx.notify();
    }

    /// When starting a new query snapshot, first invalidate the old generation, and then move the Rope replicas and matchers into supervised background tasks.
    ///
    /// @author kongweiguang
    fn start_search(&mut self, select_first: bool, cx: &mut Context<Self>) {
        let previous_index = self.search_match_index.unwrap_or(0);
        self.search_generation = next_generation(self.search_generation);
        self.cancel_search_operation();
        self.search_results = None;
        self.search_current_range = None;
        self.search_match_index = None;
        self.search_error = None;
        self.clear_search_decorations(cx);

        if !self.search_visible() || self.search_query.is_empty() {
            return;
        }
        let query = self.search_query.clone();
        let options = self.search_options;
        let Some(tab) = self.active_tab() else {
            return;
        };
        let Some(editor) = tab.editor.clone() else {
            return;
        };
        let ticket = SearchTicket {
            endpoint: tab.endpoint.clone(),
            load_generation: tab.load_generation,
            document_generation: tab.document_generation,
            search_generation: self.search_generation,
        };
        let rope = editor.update(cx, |state, _| state.text().clone());
        let desired_index = if select_first { 0 } else { previous_index };
        let (operation_generation, cancellation) =
            self.begin_search_operation(SearchActivity::Scanning);
        let executor = self.executor.clone();
        let background = cx.background_executor().clone();
        let window_handle = self.window_handle;
        let task = cx.spawn(async move |this, cx| {
            background.timer(SEARCH_DEBOUNCE).await;
            let result = executor
                .run_cancellable(cancellation.clone(), move |work_cancellation| async move {
                    let result = background
                        .spawn(async move {
                            if work_cancellation.is_cancelled() {
                                return Err(SearchWorkError::Cancelled);
                            }
                            let matcher = EditorSearchMatcher::compile(&query, options)?
                                .ok_or(SearchWorkError::InvalidCapture)?;
                            if work_cancellation.is_cancelled() {
                                return Err(SearchWorkError::Cancelled);
                            }
                            let text: Arc<str> = Arc::from(rope.to_string());
                            let index = matcher.scan(&text, &work_cancellation)?;
                            let selected_index = (index.total_matches() > 0).then(|| {
                                desired_index.min(index.total_matches().saturating_sub(1))
                            });
                            let selected_range = match selected_index {
                                Some(match_index) => Some(
                                    matcher
                                        .resolve_range_at(
                                            &text,
                                            &index,
                                            match_index,
                                            &work_cancellation,
                                        )?
                                        .ok_or(SearchWorkError::InvalidCapture)?,
                                ),
                                None => None,
                            };
                            Ok::<_, SearchWorkError>(SearchScanOutput {
                                text,
                                matcher,
                                index,
                                selected_index,
                                selected_range,
                            })
                        })
                        .await;
                    Ok::<_, AppError>(result)
                })
                .await;
            let _ = cx.update_window(window_handle, |_, _, app| {
                let _ = this.update(app, |workspace, cx| {
                    workspace.finish_search_scan(
                        ticket,
                        editor,
                        operation_generation,
                        select_first,
                        result,
                        cx,
                    );
                });
            });
        });
        self.search_operation_task = Some(task);
    }

    /// Only scan results that still correspond to the activity tag, read version, text version, and query generation are accepted.
    fn finish_search_scan(
        &mut self,
        ticket: SearchTicket,
        editor: Entity<EditorState>,
        operation_generation: u64,
        select_first: bool,
        result: Result<Result<SearchScanOutput, SearchWorkError>, AppError>,
        cx: &mut Context<Self>,
    ) {
        if !self.search_ticket_is_current(&ticket)
            || !self.search_gate.matches(operation_generation)
        {
            return;
        }
        self.finish_search_operation();
        match result {
            Ok(Ok(output)) => {
                self.search_match_index = output.selected_index;
                self.search_current_range = output.selected_range.clone();
                self.search_results = Some(Arc::new(EditorSearchResults {
                    ticket,
                    text: output.text,
                    matcher: output.matcher,
                    index: Arc::new(output.index),
                }));
                self.apply_search_decorations(cx);
                if select_first && let Some(range) = output.selected_range {
                    editor.update(cx, |state, cx| state.set_selected_range(range, cx));
                }
            }
            Ok(Err(SearchWorkError::Cancelled)) | Err(AppError::Cancelled { .. }) => {}
            Ok(Err(error)) => {
                self.search_error = Some(search_work_error_message(&error, SearchErrorKind::Scan));
            }
            Err(error) => self.search_error = Some(error.to_string()),
        }
        cx.notify();
    }

    /// Long-distance navigation is only applicable when there are no changes in either the result list or the latest operation number.
    fn finish_search_navigation(
        &mut self,
        ticket: SearchTicket,
        operation_generation: u64,
        target_index: usize,
        result: Result<Result<Option<Range<usize>>, SearchWorkError>, AppError>,
        cx: &mut Context<Self>,
    ) {
        if !self.search_ticket_is_current(&ticket)
            || !self.search_gate.matches(operation_generation)
        {
            return;
        }
        self.finish_search_operation();
        match result {
            Ok(Ok(Some(range))) => self.apply_search_range(&ticket, target_index, range, cx),
            Ok(Ok(None)) | Ok(Err(SearchWorkError::InvalidCapture)) => {
                self.search_error = Some(
                    crate::locale::text(
                        "搜索索引已失效，请重新输入查询。",
                        "The search index is no longer valid. Re-enter the query.",
                    )
                    .to_string(),
                );
                self.search_results = None;
                self.search_current_range = None;
                self.search_match_index = None;
                self.clear_search_decorations(cx);
            }
            Ok(Err(SearchWorkError::Cancelled)) | Err(AppError::Cancelled { .. }) => {}
            Ok(Err(error)) => {
                self.search_error = Some(search_work_error_message(
                    &error,
                    SearchErrorKind::Navigation,
                ));
            }
            Err(error) => self.search_error = Some(error.to_string()),
        }
        cx.notify();
    }

    /// The current item must still point to the same matching record when it is replaced. The GPUI replace function will actually edit the record as if it were an undo operation.
    ///
    /// @author kongweiguang
    fn finish_replace_current(
        &mut self,
        completion: ReplaceCurrentCompletion,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ReplaceCurrentCompletion {
            ticket,
            operation_generation,
            selected_index,
            editor,
            result,
        } = completion;
        if !self.search_ticket_is_current(&ticket)
            || !self.search_gate.matches(operation_generation)
        {
            return;
        }
        self.finish_search_operation();
        match result {
            Ok(Ok(Some(expanded))) => {
                if self.can_replace_active()
                    && self.search_match_index == Some(selected_index)
                    && let Some(range) = self.search_current_range.clone()
                {
                    editor.update(cx, |state, cx| {
                        state.set_selected_range(range, cx);
                        state.replace(expanded, window, cx);
                    });
                    self.refresh_dirty(&ticket.endpoint, cx);
                    self.status = Some(EditorStatus::Message(
                        crate::locale::text("已替换 1 处", "Replaced 1 occurrence").to_string(),
                    ));
                } else {
                    self.start_search(false, cx);
                }
            }
            Ok(Ok(None)) => self.start_search(false, cx),
            Ok(Err(SearchWorkError::Cancelled)) | Err(AppError::Cancelled { .. }) => {}
            Ok(Err(error)) => {
                self.search_error = Some(search_work_error_message(
                    &error,
                    SearchErrorKind::ReplaceCurrent,
                ));
            }
            Err(error) => self.status = Some(EditorStatus::Message(error.to_string())),
        }
        cx.notify();
    }

    /// Full replacement is only applied when the original document is still editable. This approach ensures that all undo operations are recorded in one go by using GPUI.
    ///
    /// @author kongweiguang
    fn finish_replace_all(
        &mut self,
        completion: ReplaceAllCompletion,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ReplaceAllCompletion {
            ticket,
            operation_generation,
            editor,
            endpoint,
            result,
        } = completion;
        if !self.search_ticket_is_current(&ticket)
            || !self.search_gate.matches(operation_generation)
        {
            return;
        }
        self.finish_search_operation();
        match result {
            Ok(Ok((updated, count))) if self.can_replace_active() => {
                if count > 0 {
                    editor.update(cx, |state, cx| state.replace_all(updated, window, cx));
                    self.refresh_dirty(&endpoint, cx);
                }
                self.status = Some(EditorStatus::Message(
                    crate::locale::text(
                        format!("已替换 {count} 处"),
                        format!("Replaced {count} occurrence(s)"),
                    )
                    .to_string(),
                ));
            }
            Ok(Ok(_)) => self.start_search(false, cx),
            Ok(Err(SearchWorkError::Cancelled)) | Err(AppError::Cancelled { .. }) => {}
            Ok(Err(error)) => {
                self.search_error = Some(search_work_error_message(
                    &error,
                    SearchErrorKind::ReplaceAll,
                ));
            }
            Err(error) => self.status = Some(EditorStatus::Message(error.to_string())),
        }
        cx.notify();
    }

    /// The GPUI decoration collection can contain up to 256 items, including those from the initial batch of items, as well as the items currently in use. This ensures that frequent queries do not involve accessing unbounded ranges of data.
    ///
    /// @author kongweiguang
    fn apply_search_decorations(&self, cx: &mut Context<Self>) {
        let Some(results) = &self.search_results else {
            self.clear_search_decorations(cx);
            return;
        };
        let mut ranges = results.index.highlights().to_vec();
        if let Some(current) = &self.search_current_range
            && !ranges.contains(current)
        {
            if ranges.len() == 256 {
                ranges.pop();
            }
            ranges.push(current.clone());
        }
        ranges.sort_unstable_by_key(|range| (range.start, range.end));
        ranges.dedup();
        for tab in &self.tabs {
            if let Some(decorations) = &tab.search_decorations {
                if tab.endpoint == results.ticket.endpoint {
                    decorations.set(
                        search_decorations(
                            &ranges,
                            self.search_current_range.as_ref(),
                            self.search_decoration_styles,
                        ),
                        cx,
                    );
                } else {
                    decorations.set(Vec::new(), cx);
                }
            }
        }
    }

    /// The active area also affects the decoration options, editor selection features, and circular navigation counts.
    fn apply_search_range(
        &mut self,
        ticket: &SearchTicket,
        target_index: usize,
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) {
        if !self.search_ticket_is_current(ticket) {
            return;
        }
        self.cancel_search_operation();
        self.search_match_index = Some(target_index);
        self.search_current_range = Some(range.clone());
        self.search_activity = SearchActivity::Idle;
        self.search_operation_task = None;
        self.apply_search_decorations(cx);
        if let Some(editor) = self.active_tab().and_then(|tab| tab.editor.clone()) {
            editor.update(cx, |state, cx| state.set_selected_range(range, cx));
        }
        cx.notify();
    }

    /// Only the text of the currently valid query is projected to the backend, after which the activity tag identity and all document generations are verified.
    fn search_ticket_is_current(&self, ticket: &SearchTicket) -> bool {
        self.search_visible()
            && self.search_generation == ticket.search_generation
            && self.active_endpoint.as_ref() == Some(&ticket.endpoint)
            && self.tabs.iter().any(|tab| {
                tab.endpoint == ticket.endpoint
                    && tab.load_generation == ticket.load_generation
                    && tab.document_generation == ticket.document_generation
                    && tab.editor.is_some()
            })
    }

    /// The new operation cancels the old token through sharing `RequestGate` and advances the generation, ensuring that late acknowledgments cannot overwrite the new search.
    fn begin_search_operation(&mut self, activity: SearchActivity) -> (u64, CancellationToken) {
        self.search_operation_task = None;
        let ticket: RequestTicket = self.search_gate.begin();
        self.search_activity = activity;
        (ticket.generation(), ticket.clone_token())
    }

    /// Cancel the collaboration task without falsifying the completion status; the late results are invalid due to a mismatch in the `RequestGate` generation.
    fn cancel_search_operation(&mut self) {
        self.search_gate.cancel();
        self.search_operation_task = None;
        self.search_activity = SearchActivity::Idle;
    }

    /// The UI owner will be released after the current task is completed. ApplicationTaskExecutor still holds the background work that was carried out during the cancel/waiting period.
    fn finish_search_operation(&mut self) {
        self.search_operation_task = None;
        self.search_activity = SearchActivity::Idle;
    }

    /// When rebuilding or closing a search, all tabs’ decorations will be cleared to prevent leaving behind outdated information after switching documents.
    fn clear_search_decorations(&self, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            if let Some(decorations) = &tab.search_decorations {
                decorations.set(Vec::new(), cx);
            }
        }
    }

    /// Compared to direct editing, search and replace operations help prevent code paths from bypassing the saved baseline. This approach ensures that any changes made are properly validated before the code is saved.
    fn refresh_dirty(&mut self, endpoint: &FileEndpoint, cx: &mut Context<Self>) {
        let Some(index) = self.tabs.iter().position(|tab| &tab.endpoint == endpoint) else {
            return;
        };
        let content = self.tabs[index]
            .editor
            .as_ref()
            .map(|editor| editor.update(cx, |state, _| state.text().to_string()))
            .unwrap_or_default();
        self.update_dirty(endpoint, content, cx);
    }
}

/// It’s important to distinguish between scanning, navigation, individual replacements, and full replacements. This helps prevent the same error messages from being repeated in all four callbacks.
#[derive(Clone, Copy)]
enum SearchErrorKind {
    Scan,
    Navigation,
    ReplaceCurrent,
    ReplaceAll,
}

/// The errors caused by background searches/replacements are now displayed as visible messages. This helps to prevent issues such as exceeding limits, failed captures, or allocation failures from being hidden only in the task logs.
///
/// @author kongweiguang
fn search_work_error_message(error: &SearchWorkError, kind: SearchErrorKind) -> String {
    match error {
        SearchWorkError::InvalidPattern(message) => return message.clone(),
        SearchWorkError::ReplacementLimitExceeded => {
            return crate::locale::text(
                "替换结果超过编辑器 10 MiB 上限，正文未更改。",
                "The replacement would exceed the editor's 10 MiB limit. The document was not changed.",
            )
            .to_string();
        }
        SearchWorkError::OutputAllocationFailed => {
            return crate::locale::text(
                "无法为替换结果分配内存，正文未更改。",
                "Memory for the replacement result could not be allocated. The document was not changed.",
            )
            .to_string();
        }
        SearchWorkError::InvalidCapture => {
            let (zh, en) = match kind {
                SearchErrorKind::Scan => (
                    "搜索结果无法定位，请修改查询后重试。",
                    "A search result could not be located. Change the query and try again.",
                ),
                SearchErrorKind::Navigation => (
                    "搜索索引已失效，请重新输入查询。",
                    "The search index is no longer valid. Re-enter the query.",
                ),
                SearchErrorKind::ReplaceCurrent => (
                    "当前匹配已变化，请重新查找。",
                    "The selected match changed. Search again before replacing.",
                ),
                SearchErrorKind::ReplaceAll => (
                    "替换计划无效，正文保持不变。",
                    "The replacement plan was invalid. The document was not changed.",
                ),
            };
            return crate::locale::text(zh, en).to_string();
        }
        SearchWorkError::Cancelled => {}
    }
    crate::locale::text(
        "替换失败，正文未更改。",
        "Replacement failed. The document was not changed.",
    )
    .to_string()
}

/// Increase the non-zero generation to avoid returning to the "not started" initial state.
fn next_generation(generation: u64) -> u64 {
    generation.wrapping_add(1).max(1)
}

/// The highlighting feature only creates UTF-8 text ranges for bounded sets of matching items. The entire search results are not copied into the UI.
fn search_decorations(
    matches: &[Range<usize>],
    active_match: Option<&Range<usize>>,
    styles: SearchDecorationStyles,
) -> Vec<TextDecoration> {
    matches
        .iter()
        .map(|range| {
            let style = if active_match.is_some_and(|active| active == range) {
                styles.active
            } else {
                styles.normal
            };
            TextDecoration::new(range.clone(), style)
        })
        .collect()
}

#[cfg(test)]
#[path = "../../../tests/unit/editor_search_decorations.rs"]
mod decoration_tests;
