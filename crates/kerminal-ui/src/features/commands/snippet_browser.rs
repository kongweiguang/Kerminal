//! Query of segment directory and popover lifecycle; all read and write operations are still handled by CommandsService and its application use cases.
//!
//! @author kongweiguang

use std::collections::HashSet;

use gpui_kit::{ClipboardItem, Context, IntoElement, Window};
#[cfg(feature = "right-rail-acceptance")]
use kerminal_application::sessions::UiSessionBinding;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    commands::{
        SnippetCatalogCursor, SnippetCatalogPageOutcome, SnippetCatalogPageRequest,
        SnippetCatalogRevision, SnippetCatalogSection, SnippetExecutionCatalogSnapshot,
        VersionedCommandDefinition,
    },
};
use kerminal_domain::commands::{
    SnippetCatalogItem, SnippetCatalogOrigin, SnippetDefaultAction, SnippetDefinition,
    SnippetPreference, SnippetPreferenceKey, SnippetRisk, SnippetScope, SnippetVariableKind,
};
use kerminal_domain::preferences::ConfigRevision;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroize;

use super::{
    CommandsSection, CommandsView, PanelReload, SnippetEditorVisibilityChanged,
    command_error_context, command_message, snippet_definition_from_catalog,
};

const SNIPPET_PAGE_SIZE: usize = 100;

/// The collection of receipts is only subject to the constraints of precise source and ID entry in
/// the gate. It is not affected by asynchronous directory queries or filtering of generations. In
/// case of success, the currently visible rows are updated first, to prevent users from submitting
/// incorrect target values based on the old starred status before the new directory page is
/// returned.
///
/// @author kongweiguang
fn finish_snippet_favorite_request(
    pending: &mut HashSet<SnippetPreferenceKey>,
    items: &mut [SnippetCatalogItem],
    key: &SnippetPreferenceKey,
    expected: bool,
    result: AppResult<SnippetPreference>,
) -> Option<AppResult<()>> {
    if !pending.remove(key) {
        return None;
    }
    Some(result.and_then(|preference| {
        if preference.key != *key || preference.favorite != expected {
            return Err(AppError::conflict(command_error_context(
                "收藏结果与请求不一致，请刷新后检查",
                "The favorite receipt does not match the request; refresh and check",
            )));
        }
        if let Some(item) = items
            .iter_mut()
            .find(|item| item.origin == key.origin && item.id == key.snippet_id)
        {
            item.favorite = preference.favorite;
        }
        Ok(())
    }))
}

/// Retries only corrects the error related to the deletion of the original segment. Retry operations are performed only when the status bar still displays an error message, thereby avoiding the removal of other relevant feedback messages.
///
/// @author kongweiguang
fn clear_snippet_favorite_error(
    errors: &mut Vec<(SnippetPreferenceKey, String)>,
    status: &mut Option<String>,
    key: &SnippetPreferenceKey,
) {
    let previous = errors
        .iter()
        .map(|(_, message)| message.as_str())
        .collect::<Vec<_>>()
        .join("；");
    errors.retain(|(failed_key, _)| failed_key != key);
    if !previous.is_empty() && status.as_deref() == Some(previous.as_str()) {
        *status = (!errors.is_empty()).then(|| {
            errors
                .iter()
                .map(|(_, message)| message.as_str())
                .collect::<Vec<_>>()
                .join("；")
        });
    }
}

/// Failed to add items to favorites simultaneously. It is necessary for these items to be visible at the same time. Any new errors related to the same item should overwrite the old errors, preventing duplicate entries from being created.
///
/// @author kongweiguang
fn record_snippet_favorite_error(
    errors: &mut Vec<(SnippetPreferenceKey, String)>,
    status: &mut Option<String>,
    key: SnippetPreferenceKey,
    message: String,
) {
    if let Some((_, existing)) = errors.iter_mut().find(|(failed_key, _)| failed_key == &key) {
        *existing = message;
    } else {
        errors.push((key, message));
    }
    *status = Some(
        errors
            .iter()
            .map(|(_, message)| message.as_str())
            .collect::<Vec<_>>()
            .join("；"),
    );
}

/// Sensitive commands can only be previewed or entered in the terminal, and cannot be copied to the system clipboard. The button and processing functions share this feature of the gate.
///
/// @author kongweiguang
pub(super) fn snippet_preview_copy_is_allowed(sensitive: bool) -> bool {
    !sensitive
}

/// Only the `/` section of the directory is accessed. The Ctrl/Cmd+F key combination is not used as a regular search entry. This prevents any confusion between this function and standard search mechanisms.
///
/// @author kongweiguang
pub(super) fn is_snippet_search_shortcut(
    key: &str,
    control: bool,
    platform: bool,
    alt: bool,
    shift: bool,
) -> bool {
    if alt || shift {
        return false;
    }
    let command_modifier = control || platform;
    (key == "/" && !command_modifier) || (key.eq_ignore_ascii_case("f") && command_modifier)
}

/// Before copying the content back to the background, it’s necessary to verify the revision numbers of the directories and ensure that the displayed content matches the actual state of the files. This helps prevent updating incorrect commands, thereby avoiding the risk of misplacing updated commands as part of the old content.
///
/// @author kongweiguang
fn snippet_copy_snapshot_matches(
    snapshot: &SnippetExecutionCatalogSnapshot,
    key: &SnippetPreferenceKey,
    definition: &SnippetDefinition,
    expected_revision: Option<&ConfigRevision>,
) -> bool {
    if &snapshot.key != key || &snapshot.definition != definition {
        return false;
    }
    match (&snapshot.revision, expected_revision, key.origin) {
        (SnippetCatalogRevision::User(actual), Some(expected), SnippetCatalogOrigin::User) => {
            actual == expected
        }
        (SnippetCatalogRevision::Builtin { .. }, None, SnippetCatalogOrigin::Builtin) => true,
        _ => false,
    }
}

/// When the saved results are unknown, it is necessary to retain the original source identity and the newly defined text. Only then can the candidates be verified later on.
///
/// @author kongweiguang
#[derive(Clone)]
pub(super) struct PendingBuiltinSnippetCopy {
    source_key: SnippetPreferenceKey,
    expected_definition: SnippetDefinition,
}

/// The list only records precise sources and loading feedback. Definitions, variable inputs, and execution plans are still exclusively managed by CommandsView.
///
/// @author kongweiguang
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) enum SnippetInlinePreview {
    #[default]
    Collapsed,
    Loading(SnippetPreferenceKey),
    Ready(SnippetPreferenceKey),
    Failed {
        key: SnippetPreferenceKey,
        message: String,
    },
}

/// The title action can only switch between inline projection, reuse current details, or precisely retrieve information from another directory entry.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SnippetPreviewToggleAction {
    Collapse,
    RevealSelected,
    LoadExact,
}

impl SnippetInlinePreview {
    /// After the query or loading fails, the old entry still cannot borrow the detailed data of the new entry.
    pub(super) fn matches_key(&self, key: &SnippetPreferenceKey) -> bool {
        match self {
            Self::Collapsed => false,
            Self::Loading(current) | Self::Ready(current) => current == key,
            Self::Failed { key: current, .. } => current == key,
        }
    }

    /// The same segment can only be changed in its expanded state; during runtime, variables and definitions still belong to the current entity, and do not exit the gate.
    ///
    /// @author kongweiguang
    fn toggle_action(
        &self,
        key: &SnippetPreferenceKey,
        selected_key_matches: bool,
    ) -> SnippetPreviewToggleAction {
        if self.matches_key(key) {
            SnippetPreviewToggleAction::Collapse
        } else if selected_key_matches {
            SnippetPreviewToggleAction::RevealSelected
        } else {
            SnippetPreviewToggleAction::LoadExact
        }
    }

    /// Asynchronous preview is only available when there are still messages waiting to be processed from the same source. After the preview is dismissed or replaced, any old notifications cannot be restored.
    ///
    /// @author kongweiguang
    pub(super) fn is_loading_key(&self, key: &SnippetPreferenceKey) -> bool {
        matches!(self, Self::Loading(current) if current == key)
    }

    /// The successful loading requires the data to come from the current exact key. Postponed receipts that have been folded or switched will not be re-rendered in preview mode.
    ///
    /// @author kongweiguang
    fn finish_loading(&mut self, key: &SnippetPreferenceKey, result: Result<(), String>) -> bool {
        if !matches!(self, Self::Loading(current) if current == key) {
            return false;
        }
        *self = match result {
            Ok(()) => Self::Ready(key.clone()),
            Err(message) => Self::Failed {
                key: key.clone(),
                message,
            },
        };
        true
    }

    /// Successfully read the details of the selected updates. If the current item has been switched, then the forms that do not match the criteria will be hidden.
    ///
    /// @author kongweiguang
    pub(super) fn reconcile_loaded_key(&mut self, loaded_key: &SnippetPreferenceKey) {
        match self {
            Self::Collapsed => {}
            Self::Loading(key) if key == loaded_key => {
                *self = Self::Ready(loaded_key.clone());
            }
            Self::Ready(key) | Self::Failed { key, .. } if key != loaded_key => {
                *self = Self::Collapsed;
            }
            Self::Loading(_) | Self::Ready(_) | Self::Failed { .. } => {}
        }
    }
}

/// An immutable ticket for a single directory request; the old receipt must match both the query and the page generation.
#[derive(Clone)]
struct SnippetPageRequestTicket {
    page_generation: u64,
    query_generation: u64,
    cancellation: CancellationToken,
}

/// Create a request ticket for replacing queries or continuations; replacement will cancel the old request, while loading more will reject concurrency.
///
/// @author kongweiguang
fn begin_snippet_page_request(
    page_generation: &mut u64,
    query_generation: u64,
    loading: &mut bool,
    active_cancellation: &mut Option<CancellationToken>,
    append: bool,
) -> Option<SnippetPageRequestTicket> {
    if append && *loading {
        return None;
    }
    if let Some(previous) = active_cancellation.take() {
        previous.cancel();
    }
    *loading = false;
    *page_generation = page_generation.wrapping_add(1).max(1);
    let cancellation = CancellationToken::new();
    *active_cancellation = Some(cancellation.clone());
    *loading = true;
    Some(SnippetPageRequestTicket {
        page_generation: *page_generation,
        query_generation,
        cancellation,
    })
}

/// Old page receipts cannot be cleared, nor can new requests’ loading processes be replaced.
///
/// @author kongweiguang
fn is_current_snippet_page_request(
    ticket: &SnippetPageRequestTicket,
    page_generation: u64,
    query_generation: u64,
) -> bool {
    ticket.page_generation == page_generation
        && ticket.query_generation == query_generation
        && !ticket.cancellation.is_cancelled()
}

/// The completed receipt only releases the request slots that match the current generation.
///
/// @author kongweiguang
fn finish_snippet_page_request(
    ticket: &SnippetPageRequestTicket,
    page_generation: u64,
    query_generation: u64,
    loading: &mut bool,
    active_cancellation: &mut Option<CancellationToken>,
) -> bool {
    if !is_current_snippet_page_request(ticket, page_generation, query_generation) {
        return false;
    }
    *loading = false;
    *active_cancellation = None;
    true
}

/// Pagination can only be continued or the previous cursor can be reused, if the current filter matches the most recent successful results.
///
/// @author kongweiguang
pub(super) fn snippet_page_matches_filter(
    loaded_section: Option<SnippetCatalogSection>,
    loaded_query: Option<&str>,
    section: SnippetCatalogSection,
    query: &str,
) -> bool {
    loaded_section == Some(section) && loaded_query == Some(query)
}

/// If the query fails to successfully overwrite the currently filtered rows, those rows that remain should be marked as “invalid” or “no longer usable”.
///
/// @author kongweiguang
pub(super) fn snippet_page_is_stale(
    loaded_section: Option<SnippetCatalogSection>,
    loaded_query: Option<&str>,
    section: SnippetCatalogSection,
    query: &str,
    has_error: bool,
    retrying_continuation: bool,
) -> bool {
    !snippet_page_matches_filter(loaded_section, loaded_query, section, query)
        || (has_error && !retrying_continuation)
}

/// Only for empty pages after successful queries will the message “No matches found” be displayed. In case of a failed request, it’s necessary to display an indication of loading or error status.
///
/// @author kongweiguang
pub(super) fn should_show_snippet_empty_state(
    item_count: usize,
    loading: bool,
    has_error: bool,
    loaded_filter_matches: bool,
) -> bool {
    item_count == 0 && !loading && !has_error && loaded_filter_matches
}

/// The new success page has been completely replaced or added to the system. Additionally, all cursors, filtering conditions, and error messages have been updated in one go.
///
/// @author kongweiguang
/// The list of pages that require updating for successful notifications needs to be organized properly. It’s important to group similar views together to avoid long chains of parameters.
///
/// @author kongweiguang
struct SnippetPageSuccessState<'a, T> {
    items: &'a mut Vec<T>,
    total_count: &'a mut usize,
    next_cursor: &'a mut Option<SnippetCatalogCursor>,
    loaded_section: &'a mut Option<SnippetCatalogSection>,
    loaded_query: &'a mut Option<String>,
    page_error: &'a mut Option<String>,
    retry_cursor: &'a mut Option<SnippetCatalogCursor>,
}

/// The page values are saved together with the filtering identities when a request is initiated. Late pages will not borrow the current filtering conditions.
///
/// @author kongweiguang
struct SnippetPageSuccess<T> {
    items: Vec<T>,
    total: usize,
    next_cursor: Option<SnippetCatalogCursor>,
    section: SnippetCatalogSection,
    query: String,
    append: bool,
}

/// According to the information from the original request page, additional pages should be added, and the first page should be replaced. Only the feedback status of that page needs to be cleared.
///
/// @author kongweiguang
fn apply_snippet_page_success<T>(
    state: SnippetPageSuccessState<'_, T>,
    page: SnippetPageSuccess<T>,
) {
    if page.append {
        state.items.extend(page.items);
    } else {
        *state.items = page.items;
    }
    *state.total_count = page.total;
    *state.next_cursor = page.next_cursor;
    *state.loaded_section = Some(page.section);
    *state.loaded_query = Some(page.query);
    *state.page_error = None;
    *state.retry_cursor = None;
}

/// Falls only update error messages and precise retry locations. The directory pages that have been successfully displayed will continue to be retained.
///
/// @author kongweiguang
fn record_snippet_page_failure(
    page_error: &mut Option<String>,
    retry_cursor: &mut Option<SnippetCatalogCursor>,
    message: String,
    failed_cursor: Option<SnippetCatalogCursor>,
) {
    *page_error = Some(message);
    *retry_cursor = failed_cursor;
}

/// Caches are organized based on the `origin+id` identifier, to prevent conflicts between built-in segments with the same name and user-generated content. This ensures consistent data management across different sources.
impl CommandsView {
    /// After various operations such as configuration changes, data imports, segment
    /// saving/deletion, and confirmation of built-in copies are completed, the cursor is reset
    /// uniformly, and the current query is replaced. This prevents old pages from overwriting new
    /// directories. For regular terminal switches, this process is skipped to avoid rereading
    /// directories that have nothing to do with the current session.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_snippet_page(&mut self, cx: &mut Context<Self>) {
        self.snippet_inline_preview = SnippetInlinePreview::Collapsed;
        self.snippet_focused_index = None;
        self.snippet_query_generation = self.snippet_query_generation.wrapping_add(1).max(1);
        self.snippet_next_cursor = None;
        self.snippet_page_retry_cursor = None;
        self.snippet_page_error = None;
        self.load_snippet_page(None, cx);
    }

    /// The input change will cancel the ongoing page requests and start filtering from the first page again. Late results will be discarded by the generation.
    ///
    /// @author kongweiguang
    pub(super) fn schedule_snippet_query(&mut self, query: String, cx: &mut Context<Self>) {
        let current_query = self.snippet_query.read(cx).value().to_string();
        if current_query != query {
            return;
        }
        self.snippet_inline_preview = SnippetInlinePreview::Collapsed;
        self.snippet_focused_index = None;
        self.snippet_query_generation = self.snippet_query_generation.wrapping_add(1).max(1);
        self.snippet_next_cursor = None;
        self.snippet_page_retry_cursor = None;
        self.snippet_page_error = None;
        self.load_snippet_page(None, cx);
    }

    /// Program assignment does not generate InputEvent::Change, so after the value changes, the
    /// generation and cancel paths are explicitly reused. The same value is returned directly to
    /// avoid clearing or external synchronization causing the same request to restart repeatedly.
    ///
    /// @author kongweiguang
    pub fn set_snippet_query(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_query.read(cx).value().as_ref() == query {
            return;
        }
        self.snippet_query
            .update(cx, |input, cx| input.set_value(query.clone(), window, cx));
        self.schedule_snippet_query(query, cx);
    }

    /// When switching between directory sections, any ongoing operations are canceled, and any unfinished creation efforts are also aborted. The application layer will perform a full search across all directories for queries that still have data to be processed.
    ///
    /// @author kongweiguang
    pub fn select_snippet_catalog_section(
        &mut self,
        section: SnippetCatalogSection,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_catalog_section == section {
            return;
        }
        self.cancel_pending_snippet_command_request(cx);
        self.snippet_inline_preview = SnippetInlinePreview::Collapsed;
        self.snippet_focused_index = None;
        self.snippet_query_generation = self.snippet_query_generation.wrapping_add(1).max(1);
        self.snippet_catalog_section = section;
        self.snippet_next_cursor = None;
        self.snippet_page_retry_cursor = None;
        self.snippet_page_error = None;
        self.load_snippet_page(None, cx);
    }

    /// Request the generation to verify the right rail directory; errors encountered during reading are only reported once within the directory, and do not occupy the global status bar.
    ///
    /// @author kongweiguang
    pub(super) fn load_snippet_page(
        &mut self,
        cursor: Option<SnippetCatalogCursor>,
        cx: &mut Context<Self>,
    ) {
        let append = cursor.is_some();
        // Continuation can only be loaded serially. The first page must replace the old filter requests, and cannot be blocked by the loading lock.
        let Some(ticket) = begin_snippet_page_request(
            &mut self.snippet_page_generation,
            self.snippet_query_generation,
            &mut self.snippet_page_loading,
            &mut self.snippet_page_cancellation,
            append,
        ) else {
            return;
        };
        let request_cancel = ticket.cancellation.clone();
        let query = self.snippet_query.read(cx).value().to_string();
        let request_section = self.snippet_catalog_section;
        let request_query = query.clone();
        let request = SnippetCatalogPageRequest {
            section: request_section,
            query: (!query.trim().is_empty()).then_some(query),
            scope: None,
            page_size: SNIPPET_PAGE_SIZE,
            cursor: cursor.clone(),
        };
        let commands = self.commands.clone();
        let executor = self.executor.clone();
        let completion_ticket = ticket.clone();
        let failed_cursor = cursor.clone();

        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(request_cancel.clone(), move |cancellation| async move {
                    if cancellation.is_cancelled() {
                        return Err(super::cancelled_error(
                            "片段目录查询已取消",
                            "Snippet catalog query was cancelled",
                        ));
                    }
                    commands.list_snippet_page(request).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !is_current_snippet_page_request(
                    &completion_ticket,
                    view.snippet_page_generation,
                    view.snippet_query_generation,
                ) || !finish_snippet_page_request(
                    &completion_ticket,
                    view.snippet_page_generation,
                    view.snippet_query_generation,
                    &mut view.snippet_page_loading,
                    &mut view.snippet_page_cancellation,
                ) {
                    return;
                }
                match result {
                    Ok(SnippetCatalogPageOutcome::Page(page)) => {
                        apply_snippet_page_success(
                            SnippetPageSuccessState {
                                items: &mut view.snippet_page_items,
                                total_count: &mut view.snippet_total_count,
                                next_cursor: &mut view.snippet_next_cursor,
                                loaded_section: &mut view.snippet_page_loaded_section,
                                loaded_query: &mut view.snippet_page_loaded_query,
                                page_error: &mut view.snippet_page_error,
                                retry_cursor: &mut view.snippet_page_retry_cursor,
                            },
                            SnippetPageSuccess {
                                items: page.items,
                                total: page.total,
                                next_cursor: page.next_cursor,
                                section: request_section,
                                query: request_query,
                                append,
                            },
                        );
                        // The right rail displays the complete directory; pagination is used for sequential reading, and no I/O is initiated from the render process.
                        if view.compact_layout
                            && let Some(next) = view.snippet_next_cursor.clone()
                            && Some(&next) != failed_cursor.as_ref()
                        {
                            view.load_snippet_page(Some(next), cx);
                        }
                    }
                    Ok(SnippetCatalogPageOutcome::StaleCursor) => {
                        view.snippet_next_cursor = None;
                        view.snippet_page_retry_cursor = None;
                        let message = command_message(
                            "片段目录已变化，正在重新读取第一页",
                            "The snippet catalog changed; reloading the first page",
                        );
                        record_snippet_page_failure(
                            &mut view.snippet_page_error,
                            &mut view.snippet_page_retry_cursor,
                            message,
                            None,
                        );
                        if append {
                            view.load_snippet_page(None, cx);
                        }
                    }
                    Err(error) => {
                        let message = error.public_message().to_owned();
                        record_snippet_page_failure(
                            &mut view.snippet_page_error,
                            &mut view.snippet_page_retry_cursor,
                            message,
                            failed_cursor,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// It will only be added if there is still content continuing on the current page. Repeated clicks will not cause the same page to be read concurrently.
    ///
    /// @author kongweiguang
    pub fn load_more_snippets(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.snippet_page_loading || self.snippet_page_error.is_some() {
            return;
        }
        let query = self.snippet_query.read(cx).value().to_string();
        if !snippet_page_matches_filter(
            self.snippet_page_loaded_section,
            self.snippet_page_loaded_query.as_deref(),
            self.snippet_catalog_section,
            &query,
        ) {
            return;
        }
        let Some(cursor) = self.snippet_next_cursor.clone() else {
            return;
        };
        self.load_snippet_page(Some(cursor), cx);
    }

    /// Only those true directory pages that successfully override the current filters under the current pane binding will be accepted as valid results. Even empty pages that meet the criteria are considered valid results.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn right_rail_acceptance_snippet_directory_ready(
        &self,
        binding: &UiSessionBinding,
        cx: &gpui_kit::App,
    ) -> bool {
        let query = self.snippet_query.read(cx).value().to_string();
        self.ui_session_binding.as_ref() == Some(binding)
            && !self.snippet_page_loading
            && self.snippet_page_error.is_none()
            && snippet_page_matches_filter(
                self.snippet_page_loaded_section,
                self.snippet_page_loaded_query.as_deref(),
                self.snippet_catalog_section,
                &query,
            )
    }

    /// Retries failed queries. If the failure occurs during the execution of a continuation, only that particular cursor will be retried, without canceling any successfully processed pages.
    ///
    /// @author kongweiguang
    pub fn retry_snippet_page(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.snippet_page_loading {
            return;
        }
        let query = self.snippet_query.read(cx).value().to_string();
        let page_matches = snippet_page_matches_filter(
            self.snippet_page_loaded_section,
            self.snippet_page_loaded_query.as_deref(),
            self.snippet_catalog_section,
            &query,
        );
        let retry_cursor = if page_matches {
            self.snippet_page_retry_cursor.take()
        } else {
            None
        };
        if retry_cursor.is_none() {
            self.snippet_next_cursor = None;
        }
        self.snippet_page_error = None;
        self.status = None;
        self.load_snippet_page(retry_cursor, cx);
    }

    /// Copies the displayed detailed template definitions. During read-back operations, revisions
    /// are verified to ensure that the new version from the backend is not mistakenly used as the
    /// current content of the row. For normal operations, no additional notifications will be
    /// displayed in the bottom status bar.
    ///
    /// @author kongweiguang
    pub(super) fn copy_snippet(&mut self, key: SnippetPreferenceKey, cx: &mut Context<Self>) {
        let Some(selected) = self.selected_snippet.as_ref() else {
            self.status = Some(command_message(
                "请先展开片段详情，再复制命令模板",
                "Expand a snippet detail before copying its command template",
            ));
            cx.notify();
            return;
        };
        let selected_origin = if selected.revision.is_some() {
            SnippetCatalogOrigin::User
        } else {
            SnippetCatalogOrigin::Builtin
        };
        if selected.definition.id != key.snippet_id || selected_origin != key.origin {
            self.status = Some(command_message(
                "片段来源已变化，未复制命令模板",
                "The snippet source changed; no command template was copied",
            ));
            cx.notify();
            return;
        }
        let expected_definition = selected.definition.clone();
        let expected_revision = selected.revision.clone();
        let ticket = self.begin_snippet_copy();
        let commands = self.commands.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(ticket.clone_token(), move |operation_cancel| async move {
                    let snapshot = commands
                        .get_snippet_execution_snapshot(key.clone())
                        .await?
                        .ok_or_else(|| {
                            AppError::not_found(command_error_context(
                                "指定来源的片段不存在",
                                "The snippet from that source no longer exists",
                            ))
                        })?;
                    if !snippet_copy_snapshot_matches(
                        &snapshot,
                        &key,
                        &expected_definition,
                        expected_revision.as_ref(),
                    ) {
                        return Err(AppError::conflict(command_error_context(
                            "片段内容或 revision 已变化，请重新展开后复制",
                            "The snippet content or revision changed; reopen it before copying",
                        )));
                    }
                    if operation_cancel.is_cancelled() {
                        return Err(super::cancelled_error(
                            "片段复制已取消",
                            "Snippet copy was cancelled",
                        ));
                    }
                    Ok(snapshot.definition.command)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if !view.snippet_copy_request.finish_ok(&ticket, ()) {
                    return;
                }
                match result {
                    Ok(template) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(template));
                    }
                    Err(error) => view.status = Some(error.public_message().to_owned()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The copy operation preserves the semantics of the template. No preview is generated or cached for future use.
    ///
    /// @author kongweiguang
    pub(super) fn copy_snippet_inline_preview(
        &mut self,
        key: SnippetPreferenceKey,
        cx: &mut Context<Self>,
    ) {
        self.copy_snippet(key, cx);
    }

    /// The replication only expands those commands in the current form that are not sensitive. The
    /// processing function checks variables and identifies sensitive states to prevent any attempts
    /// to bypass these restrictions. For normal operations, there is no need for additional
    /// notifications; errors are only reported on the surface level that is currently visible.
    ///
    /// @author kongweiguang
    pub(super) fn copy_snippet_preview(
        &mut self,
        key: SnippetPreferenceKey,
        cx: &mut Context<Self>,
    ) {
        let selected_matches = self.selected_snippet.as_ref().is_some_and(|selected| {
            !self.snippet_is_new
                && selected.definition.id == key.snippet_id
                && selected.revision.is_some() == (key.origin == SnippetCatalogOrigin::User)
        });
        if !selected_matches {
            self.set_snippet_feedback(
                command_message(
                    "片段详情已变化，未复制命令",
                    "The selected snippet changed; no command was copied",
                ),
                cx,
            );
            return;
        }
        if !self.ensure_snippet_variables_valid(cx) {
            return;
        }
        let Some(mut rendered) = super::snippet_fill::render_selected_snippet_direct(self, cx)
        else {
            self.set_snippet_feedback(
                command_message("请先选择片段", "Select a snippet first"),
                cx,
            );
            return;
        };
        if rendered.command.trim().is_empty() {
            self.set_snippet_feedback(
                command_message("命令片段内容为空", "Snippet command is empty"),
                cx,
            );
            return;
        }
        if !snippet_preview_copy_is_allowed(rendered.sensitive) {
            rendered.command.zeroize();
            self.set_snippet_feedback(
                command_message(
                    "含敏感值的命令不能复制",
                    "Commands with sensitive values cannot be copied",
                ),
                cx,
            );
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(rendered.command));
        cx.notify();
    }
    /// Save the current read-only built-in definitions as new user-defined definitions. Create CAS structures and ensure precise readbacks to avoid overwriting or unnecessary retries.
    ///
    /// @author kongweiguang
    pub(super) fn save_builtin_snippet_as_user(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_saving
            || self.confirm_snippet_delete
            || self.pending_snippet_transition.is_some()
        {
            self.set_snippet_feedback(
                command_message(
                    "请先完成当前片段操作，再保存到我的",
                    "Finish the current snippet operation before saving a copy",
                ),
                cx,
            );
            return;
        }
        let Some(selected) = self.selected_snippet.as_ref() else {
            self.set_snippet_feedback(
                command_message(
                    "请先打开内置片段详情",
                    "Open a built-in snippet before saving a copy",
                ),
                cx,
            );
            return;
        };
        if self.snippet_is_new || selected.revision.is_some() {
            self.set_snippet_feedback(
                command_message(
                    "只有内置片段可以另存到我的",
                    "Only a built-in snippet can be saved as a user copy",
                ),
                cx,
            );
            return;
        }
        let source = selected.definition.clone();
        let source_key = SnippetPreferenceKey {
            origin: SnippetCatalogOrigin::Builtin,
            snippet_id: source.id.clone(),
        };
        if let Some(pending) = self.pending_builtin_copy.clone() {
            if !pending_builtin_copy_matches_source(&pending, &source_key) {
                self.set_snippet_feedback(
                    command_message(
                        "另一个内置片段的保存结果仍待核对；请先打开原片段再核对，不会重新创建",
                        "A copy of another built-in snippet still needs reconciliation; reopen that source to check it. No new copy will be created",
                    ),
                    cx,
                );
                return;
            }
            self.reconcile_builtin_snippet_copy(pending, window, cx);
            return;
        }
        let values = match self.collect_snippet_draft_values(cx) {
            Ok(values) => values,
            Err(message) => {
                self.set_snippet_feedback(message, cx);
                return;
            }
        };
        let new_id = self.commands.new_definition_id();
        let definition = copy_builtin_definition_to_user(&source, values, new_id);
        let pending_copy = PendingBuiltinSnippetCopy {
            source_key,
            expected_definition: definition,
        };
        let expected_definition = pending_copy.expected_definition.clone();
        let service = self.commands.clone();
        let readback_service = service.clone();
        let executor = self.executor.clone();
        cancel_snippet_copy(self);
        self.snippet_generation = self.snippet_generation.wrapping_add(1).max(1);
        let generation = self.snippet_generation;
        self.pending_builtin_copy = Some(pending_copy);
        self.snippet_saving = true;
        self.snippet_editor_status = None;
        cx.spawn_in(window, async move |this, cx| {
            let save_definition = expected_definition.clone();
            let save_result = executor
                .run(move |cancellation| async move {
                    if cancellation.is_cancelled() {
                        return Err(AppError::cancelled(command_error_context(
                            "片段另存已取消",
                            "Saving the snippet copy was cancelled",
                        )));
                    }
                    service.save_snippet_versioned(save_definition, None).await
                })
                .await;
            // When the executor receives a panic from the task or receives unknown responses from the port, it can only retrieve the fixed ID. It cannot reissue the creation request.
            let result = if let Err(error) = save_result {
                if error.public_code() == PublicErrorCode::OutcomeUnknown {
                    let readback_expected = expected_definition.clone();
                    match executor
                        .run(move |cancellation| async move {
                            if cancellation.is_cancelled() {
                                return Err(AppError::cancelled(command_error_context(
                                    "片段另存结果核对已取消",
                                    "Checking the snippet copy result was cancelled",
                                )));
                            }
                            let saved = readback_service
                                .get_user_snippet_versioned(readback_expected.id.clone())
                                .await?;
                            match saved {
                                Some(saved)
                                    if is_exact_user_snippet_copy(&readback_expected, &saved) =>
                                {
                                    Ok(saved)
                                }
                                _ => Err(AppError::outcome_unknown(command_error_context(
                                    "片段另存结果仍无法确认；保留原 ID 待再次核对",
                                    "The snippet copy result is still unknown; its original ID is retained for another check",
                                ))),
                            }
                        })
                        .await
                    {
                        Ok(saved) => Ok(saved),
                        Err(_) => Err(error),
                    }
                } else {
                    Err(error)
                }
            } else {
                save_result
            };
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |view, cx| {
                    view.finish_builtin_snippet_copy(generation, result, window, cx);
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// Only the ID of the reserved resource is read, as well as the information related to the receipt of the request. This branch will never be used again to create new ports.
    ///
    /// @author kongweiguang
    fn reconcile_builtin_snippet_copy(
        &mut self,
        pending: PendingBuiltinSnippetCopy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let service = self.commands.clone();
        let executor = self.executor.clone();
        let expected = pending.expected_definition.clone();
        self.snippet_generation = self.snippet_generation.wrapping_add(1).max(1);
        let generation = self.snippet_generation;
        self.snippet_saving = true;
        self.snippet_editor_status = None;
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    if cancellation.is_cancelled() {
                        return Err(AppError::cancelled(command_error_context(
                            "片段另存结果核对已取消",
                            "Checking the snippet copy result was cancelled",
                        )));
                    }
                    let saved = service
                        .get_user_snippet_versioned(expected.id.clone())
                        .await?;
                    match saved {
                        Some(saved) if is_exact_user_snippet_copy(&expected, &saved) => Ok(saved),
                        _ => Err(AppError::outcome_unknown(command_error_context(
                            "尚未读到完全匹配的用户副本；原 ID 保留，不会重新创建",
                            "No exact user copy was found yet; the original ID is retained and will not be recreated",
                        ))),
                    }
                })
                .await;
            let _ = cx.update(|_, app| {
                let _ = this.update(app, |view, cx| {
                    if view.snippet_generation != generation {
                        return;
                    }
                    view.snippet_saving = false;
                    match result {
                        Ok(_) => {
                            view.pending_builtin_copy = None;
                            view.set_snippet_feedback(
                                command_message(
                                    "已确认用户副本存在；当前内置详情和运行变量保持不变",
                                    "The user copy is confirmed. The current built-in detail and runtime variables were kept",
                                ),
                                cx,
                            );
                            view.reload_panel(PanelReload::Session, cx);
                            // The user copy has been confirmed, and the directory entries have changed. The entire page is read again, and no more fragments are overwritten.
                            view.refresh_snippet_page(cx);
                        }
                        Err(error) => {
                            if builtin_copy_failure_may_have_created_item(error.public_code()) {
                                // The copy may have been created, but it has not yet been read. The directory needs to display the actual status. Cancellations/deterministic failures will not be retried.
                                view.refresh_snippet_page(cx);
                            }
                            // Whether the read operation fails or not doesn’t necessarily mean that the original submission was unsuccessful. Therefore, the ID should be kept for future reference.
                            view.set_snippet_feedback(error.public_message().to_owned(), cx);
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// The created result must have the same ID, identical text content, and include the user’s file revision. Only in this case can it be removed from the unknown state list.
    ///
    /// @author kongweiguang
    fn finish_builtin_snippet_copy(
        &mut self,
        generation: u64,
        result: Result<VersionedCommandDefinition<SnippetDefinition>, AppError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_generation != generation {
            return;
        }
        match result {
            Ok(saved)
                if self.pending_builtin_copy.as_ref().is_some_and(|pending| {
                    is_exact_user_snippet_copy(&pending.expected_definition, &saved)
                }) =>
            {
                self.pending_builtin_copy = None;
                self.finish_snippet_save(generation, Ok(saved), window, cx);
            }
            Ok(_) => {
                self.snippet_saving = false;
                self.set_snippet_feedback(
                    command_message(
                        "保存回执与预留的副本不一致；原 ID 已保留待核对",
                        "The save receipt does not match the reserved copy; its original ID is retained for reconciliation",
                    ),
                    cx,
                );
                // The receipt indicates that there is already one copy available. The directory status is based on the actual situation.
                self.refresh_snippet_page(cx);
            }
            Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                self.snippet_saving = false;
                self.set_snippet_feedback(
                    command_message(
                        "另存结果未知。再次点击“查询保存结果”只核对原 ID，不会重新创建",
                        "The copy result is unknown. Clicking “Check save result” again only checks the original ID and will not create another copy",
                    ),
                    cx,
                );
                // When the result is unknown, the copy may have been written to. The actual state of the directory needs to be determined by reading-back the data.
                self.refresh_snippet_page(cx);
            }
            Err(error) => {
                self.pending_builtin_copy = None;
                self.snippet_saving = false;
                self.set_snippet_feedback(error.public_message().to_owned(), cx);
                if builtin_copy_failure_may_have_created_item(error.public_code()) {
                    // The infrastructure/timeout may also have been written to the replica; only the directory is read-back, and the creation is not replayed.
                    self.refresh_snippet_page(cx);
                }
            }
        }
    }

    /// It is recommended that the render layer mark the unknown acknowledgment actions as "verified" to prevent users from mistakenly thinking that a second copy will be created.
    ///
    /// @author kongweiguang
    pub(super) fn builtin_copy_requires_reconciliation(&self) -> bool {
        self.pending_builtin_copy.is_some()
    }

    /// Cancel the old task when replacing the copy request, to prevent late results from overwriting more recent user choices.
    ///
    /// @author kongweiguang
    fn begin_snippet_copy(&mut self) -> crate::primitives::RequestTicket {
        self.snippet_copy_request.begin()
    }

    /// For saved items, duplicates are identified based on the combination of “origin” and “ID”.
    /// After the process is completed, the current filter settings will be refreshed. No real
    /// receipts will be discarded due to changes in query conditions. Successful receipts will be
    /// marked with a special icon within the row; failed requests will only be cleared, with any
    /// available feedback remaining intact. No fake success notifications will be generated.
    ///
    /// @author kongweiguang
    pub fn set_snippet_favorite(
        &mut self,
        key: SnippetPreferenceKey,
        favorite: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.snippet_favorite_pending.insert(key.clone()) {
            return;
        }
        let title = self
            .snippet_page_items
            .iter()
            .find(|item| item.origin == key.origin && item.id == key.snippet_id)
            .map(|item| item.title.clone())
            .unwrap_or_else(|| key.snippet_id.clone());
        clear_snippet_favorite_error(&mut self.snippet_favorite_errors, &mut self.status, &key);
        let commands = self.commands.clone();
        let executor = self.executor.clone();
        let completion_key = key.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move {
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled(command_error_context(
                            "片段收藏更新已取消",
                            "Snippet favorite update was cancelled",
                        )));
                    }
                    commands.set_snippet_favorite(key, favorite).await
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                let Some(result) = finish_snippet_favorite_request(
                    &mut view.snippet_favorite_pending,
                    &mut view.snippet_page_items,
                    &completion_key,
                    favorite,
                    result,
                ) else {
                    return;
                };
                if let Err(error) = result {
                    let message = command_message(
                        format!("更新收藏“{title}”：{}", error.public_message()),
                        format!("Updating favorite “{title}”: {}", error.public_message()),
                    );
                    record_snippet_favorite_error(
                        &mut view.snippet_favorite_errors,
                        &mut view.status,
                        completion_key,
                        message,
                    );
                }
                view.snippet_next_cursor = None;
                view.snippet_page_retry_cursor = None;
                view.snippet_page_error = None;
                view.load_snippet_page(None, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Open the details precisely based on the source; keep the complete key of the dirty draft gate and re-display the editor, so that the decisions made after closing the popover can still be seen.
    ///
    /// @author kongweiguang
    pub fn open_snippet_key(
        &mut self,
        key: SnippetPreferenceKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_saving || self.confirm_snippet_delete {
            self.status = Some(command_message(
                "片段编辑操作尚未完成，当前无法切换",
                "Finish the current snippet operation before switching",
            ));
            cx.notify();
            return;
        }
        cancel_snippet_copy(self);
        self.show_compact_detail(CommandsSection::Snippets, cx);
        if self.selected_snippet.as_ref().is_some_and(|selected| {
            let origin = if selected.revision.is_some() {
                SnippetCatalogOrigin::User
            } else {
                SnippetCatalogOrigin::Builtin
            };
            selected.definition.id == key.snippet_id && origin == key.origin
        }) {
            self.set_snippet_editor_open(true, cx);
            return;
        }
        if self.snippet_draft_is_dirty(cx) {
            self.pending_snippet_transition = Some(super::EditorTransition::OpenKey(key));
            self.set_snippet_editor_open(true, cx);
            self.status = Some(command_message(
                "片段草稿尚未保存，请选择保存、丢弃或取消切换",
                "The snippet draft has unsaved changes. Save, discard, or cancel the switch",
            ));
            cx.notify();
            return;
        }
        self.load_snippet_key(key, true, false, window, cx);
    }

    /// The title is used to preview the list; editing the form still involves explicit actions. The dirty drafts continue to follow the original save/cancel gate rules.
    ///
    /// @author kongweiguang
    pub(super) fn toggle_snippet_preview(
        &mut self,
        key: SnippetPreferenceKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_saving || self.confirm_snippet_delete {
            self.status = Some(command_message(
                "片段编辑操作尚未完成，当前无法切换",
                "Finish the current snippet operation before switching",
            ));
            cx.notify();
            return;
        }

        let selected_key_matches = self.selected_snippet_matches_key(&key);
        match self
            .snippet_inline_preview
            .toggle_action(&key, selected_key_matches)
        {
            SnippetPreviewToggleAction::Collapse => {
                self.snippet_inline_preview = SnippetInlinePreview::Collapsed;
                cx.notify();
                return;
            }
            SnippetPreviewToggleAction::RevealSelected => {
                self.snippet_inline_preview = SnippetInlinePreview::Ready(key);
                self.status = None;
                cx.notify();
                return;
            }
            SnippetPreviewToggleAction::LoadExact => {}
        }

        if self.snippet_draft_is_dirty(cx) {
            self.pending_snippet_transition = Some(super::EditorTransition::PreviewKey(key));
            self.set_snippet_editor_open(true, cx);
            self.status = Some(command_message(
                "片段草稿尚未保存，请选择保存、丢弃或取消切换",
                "The snippet draft has unsaved changes. Save, discard, or cancel the switch",
            ));
            cx.notify();
            return;
        }

        self.snippet_inline_preview = SnippetInlinePreview::Loading(key.clone());
        self.status = None;
        self.load_snippet_key(key, false, true, window, cx);
    }

    /// In case of failure, only the original source key will be retried. The currently selected item or other sources will not be considered as alternative results.
    ///
    /// @author kongweiguang
    pub(super) fn retry_snippet_preview(
        &mut self,
        key: SnippetPreferenceKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(
            &self.snippet_inline_preview,
            SnippetInlinePreview::Failed { key: failed, .. } if failed == &key
        ) {
            return;
        }
        if self.snippet_draft_is_dirty(cx) {
            self.pending_snippet_transition = Some(super::EditorTransition::PreviewKey(key));
            self.set_snippet_editor_open(true, cx);
            self.status = Some(command_message(
                "片段草稿尚未保存，请选择保存、丢弃或取消切换",
                "The snippet draft has unsaved changes. Save, discard, or cancel the switch",
            ));
            cx.notify();
            return;
        }
        self.snippet_inline_preview = SnippetInlinePreview::Loading(key.clone());
        self.load_snippet_key(key, false, true, window, cx);
    }

    /// The Inline action must still point to the same origin+id. The selected target cannot be changed due to identical names in the directory or changes in the loading results.
    ///
    /// @author kongweiguang
    pub(super) fn selected_snippet_matches_key(&self, key: &SnippetPreferenceKey) -> bool {
        self.selected_snippet.as_ref().is_some_and(|selected| {
            selected.definition.id == key.snippet_id
                && (selected.revision.is_some() == (key.origin == SnippetCatalogOrigin::User))
        })
    }

    /// The loading of exact catalog identities is performed automatically. Inline previews only
    /// receive notifications during the loading process, ensuring that late-generated content does
    /// not overwrite selected items. User-defined items continue to use file revisions, while
    /// built-in items remain read-only. Reading progress is indicated by icons at the end of each
    /// line. If the preview fails, the original line will be used for retrying, preventing the same
    /// error from appearing multiple times in the status bar.
    ///
    /// @author kongweiguang
    pub(super) fn load_snippet_key(
        &mut self,
        key: SnippetPreferenceKey,
        open_after_load: bool,
        preview_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let commands = self.commands.clone();
        let executor = self.executor.clone();
        let completion_key = key.clone();
        self.snippet_generation = self.snippet_generation.wrapping_add(1).max(1);
        let generation = self.snippet_generation;
        cx.spawn_in(window, async move |this, cx| {
            let loaded = executor
                .run(move |cancel| async move {
                    let item = commands
                        .get_snippet_catalog_item(key.clone())
                        .await?
                        .ok_or_else(|| {
                            AppError::not_found(command_error_context(
                                "指定来源的片段不存在",
                                "The snippet from that source no longer exists",
                            ))
                        })?;
                    if item.origin != key.origin || item.id != key.snippet_id {
                        return Err(AppError::not_found(command_error_context(
                            "片段目录身份已变化",
                            "The snippet catalog identity changed",
                        )));
                    }
                    let definition = if key.origin == SnippetCatalogOrigin::User {
                        commands
                            .get_user_snippet_versioned(key.snippet_id.clone())
                            .await?
                            .ok_or_else(|| {
                                AppError::not_found(command_error_context(
                                    "用户片段定义不存在",
                                    "User snippet definition no longer exists",
                                ))
                            })?
                    } else {
                        VersionedCommandDefinition {
                            definition: snippet_definition_from_catalog(item.clone()),
                            revision: None,
                        }
                    };
                    if cancel.is_cancelled() {
                        return Err(super::cancelled_error(
                            "片段读取已取消",
                            "Snippet loading was cancelled",
                        ));
                    }
                    Ok((definition, item.sensitive))
                })
                .await;
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |view, cx| {
                    if view.snippet_generation != generation {
                        return;
                    }
                    if preview_only && !view.snippet_inline_preview.is_loading_key(&completion_key) {
                        return;
                    }
                    match loaded {
                        Ok((definition, sensitive)) => {
                            if !open_after_load
                                && view.selected_snippet.is_some()
                                && !view.snippet_draft_matches_saved(cx)
                            {
                                let conflict = command_message(
                                    "刷新期间片段草稿发生变化；本地内容已保留。",
                                    "The snippet draft changed during refresh; the local draft was preserved.",
                                );
                                view.configuration_conflict = Some(conflict.clone());
                                view.status = Some(conflict);
                                if view.snippet_inline_preview.matches_key(&completion_key) {
                                    view.snippet_inline_preview = SnippetInlinePreview::Collapsed;
                                }
                                cx.notify();
                                return;
                            }
                            view.install_snippet(definition, window, cx);
                            view.selected_snippet_sensitive = sensitive;
                            view.show_compact_detail(CommandsSection::Snippets, cx);
                            if open_after_load {
                                view.set_snippet_editor_open(true, cx);
                            }
                        }
                        Err(error) => {
                            let message = error.public_message().to_owned();
                            view.snippet_inline_preview
                                .finish_loading(&completion_key, Err(message.clone()));
                            if !preview_only {
                                view.status = Some(message);
                            }
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// The root-level popover only reports changes in visibility. When it is turned off, unfinished
    /// command previews are also canceled, preventing late results from reopening the editor.
    /// Draft, revision, and input entities always remain in the same CommandsView.
    ///
    /// @author kongweiguang
    pub(super) fn set_snippet_editor_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.set_snippet_editor_open_with_focus(open, false, cx);
    }

    /// Visibility events carry instructions related to focusing on specific elements, thereby preventing the focus from remaining fixed on hidden variable input fields after the modal window is closed.
    ///
    /// @author kongweiguang
    fn set_snippet_editor_open_with_focus(
        &mut self,
        open: bool,
        focus_command_draft: bool,
        cx: &mut Context<Self>,
    ) {
        if !open {
            self.cancel_pending_snippet_command_request(cx);
        } else if self.snippet_library_manager_open {
            return;
        }
        if self.snippet_editor_open == open {
            return;
        }
        self.snippet_editor_open = open;
        self.snippet_editor_status = None;
        self.snippet_editor_generation = self.snippet_editor_generation.wrapping_add(1).max(1);
        cx.emit(SnippetEditorVisibilityChanged {
            open: self.snippet_overlay_open(),
            focus_command_draft,
        });
        cx.notify();
    }

    /// Read the popover switch in the same entity, and do not save the second edit state from the Root.
    ///
    /// @author kongweiguang
    pub fn snippet_editor_open(&self) -> bool {
        self.snippet_editor_open
    }

    /// The root workspace only displays this existing editing form; no additional input forms or modal versions are created.
    ///
    /// @author kongweiguang
    pub(crate) fn render_snippet_editor_modal(
        &mut self,
        theme: crate::theme::ThemeTokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        self.render_snippet_dialog_content(theme, window, cx)
    }

    /// After the popover opens, the title can be focused on in one go; the terminal focus is not reclaimed every time it is redrawn.
    ///
    /// @author kongweiguang
    pub fn focus_snippet_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.snippet_editor_open() || self.snippet_library_manager_open {
            return;
        }
        let editable_title = self.snippet_is_new
            || self
                .selected_snippet
                .as_ref()
                .is_some_and(|snippet| snippet.revision.is_some());
        if editable_title {
            self.snippet_title
                .update(cx, |input, cx| input.focus(window, cx));
        } else if let Some(variable) = self.snippet_variables.first() {
            variable
                .input
                .update(cx, |input, cx| input.focus(window, cx));
        }
    }

    /// After filling, the focus will only be on the selected items in the history area when the editor is closed.
    ///
    /// @author kongweiguang
    pub(crate) fn focus_command_draft(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.section != CommandsSection::History || self.snippet_editor_open {
            return false;
        }
        self.command_input
            .update(cx, |input, cx| input.focus(window, cx));
        true
    }

    /// The Escape function is used to dispatch the top-level pop-up window. The imported submission gate cannot be bypassed by the editor.
    ///
    /// @author kongweiguang
    pub fn handle_snippet_editor_escape(&mut self, cx: &mut Context<Self>) {
        if self.snippet_import_review.is_some() {
            self.cancel_snippet_import_review(cx);
        } else if self.snippet_library_manager_open {
            self.close_snippet_library_manager(cx);
        } else {
            self.close_snippet_editor(cx);
        }
    }

    /// Only the editor is hidden; it is not possible to bypass the existing state machine when saving, deleting, confirming decisions, or switching between them.
    ///
    /// @author kongweiguang
    pub fn close_snippet_editor(&mut self, cx: &mut Context<Self>) {
        self.close_snippet_editor_with_focus(false, cx);
    }

    /// When the gate is closed, the same save/delete/switch gate mechanism is used, but the focus is transferred back to the history command input box.
    ///
    /// @author kongweiguang
    pub(super) fn close_snippet_editor_for_fill(&mut self, cx: &mut Context<Self>) {
        self.close_snippet_editor_with_focus(true, cx);
    }

    /// When the focus is normally set back to its original state, only in cases where a Fill request is made does the focus intention change to the command draft.
    ///
    /// @author kongweiguang
    fn close_snippet_editor_with_focus(
        &mut self,
        focus_command_draft: bool,
        cx: &mut Context<Self>,
    ) {
        if snippet_editor_close_blocked(
            self.snippet_saving,
            self.confirm_snippet_delete,
            self.pending_snippet_transition.is_some(),
        ) {
            self.snippet_editor_status = Some(command_message(
                "请先完成当前片段确认，再关闭编辑器",
                "Finish the pending snippet decision before closing the editor",
            ));
            cx.notify();
            return;
        }
        self.set_snippet_editor_open_with_focus(false, focus_command_draft, cx);
    }

    /// Move the cursor up and down on the keyboard to select a row in the directory list; clear the focus when the list is empty.
    ///
    /// @author kongweiguang
    pub(super) fn move_snippet_list_focus(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.snippet_page_items.len();
        if len == 0 {
            if self.snippet_focused_index.take().is_some() {
                cx.notify();
            }
            return;
        }
        let next = match self.snippet_focused_index {
            Some(current) => {
                let current = current.min(len - 1) as isize;
                (current + delta).rem_euclid(len as isize) as usize
            }
            None => {
                if delta < 0 {
                    len - 1
                } else {
                    0
                }
            }
        };
        self.snippet_focused_index = Some(next);
        cx.notify();
    }

    /// Press the Enter key to activate the currently focused list row: Switch between preview rows without skipping expired filter checks.
    ///
    /// @author kongweiguang
    pub(super) fn activate_focused_snippet(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(index) = self.snippet_focused_index else {
            return false;
        };
        let Some(item) = self.snippet_page_items.get(index) else {
            return false;
        };
        let query = self.snippet_query.read(cx).value().to_string();
        if snippet_page_is_stale(
            self.snippet_page_loaded_section,
            self.snippet_page_loaded_query.as_deref(),
            self.snippet_catalog_section,
            &query,
            self.snippet_page_error.is_some(),
            self.snippet_page_retry_cursor.is_some(),
        ) {
            return false;
        }
        let key = SnippetPreferenceKey {
            origin: item.origin,
            snippet_id: item.id.clone(),
        };
        self.toggle_snippet_preview(key, window, cx);
        true
    }

    /// Write feedback for the segments associated with the currently opened surface, to avoid errors in editing popovers contaminating the main panel footer.
    ///
    /// @author kongweiguang
    pub(super) fn set_snippet_feedback(&mut self, message: String, cx: &mut Context<Self>) {
        if self.snippet_editor_open {
            self.snippet_editor_status = Some(message);
        } else {
            self.status = Some(message);
        }
        cx.notify();
    }

    /// The modal sub-view only delegates to the same form renderer as C, preventing the toolbar slots from being tied to both the root popover and the input entities.
    ///
    /// @author kongweiguang
    pub fn handle_snippet_editor_modal_escape(&mut self, cx: &mut Context<Self>) {
        self.handle_snippet_editor_escape(cx);
    }
}

/// The editor's gate and the top button share the same determination mechanism. This ensures that neither the compact nor the wide mode will experience a deadlock due to the hidden confirmation bar.
///
/// @author kongweiguang
pub(super) fn snippet_editor_close_blocked(
    saving: bool,
    confirm_delete: bool,
    pending_transition: bool,
) -> bool {
    saving || confirm_delete || pending_transition
}

#[cfg(test)]
#[path = "../../../tests/unit/commands_snippet_browser.rs"]
mod tests;

/// When generating user copies, the currently defined complete definitions and draft metadata are used. However, any default values of sensitive variables will not be persisted.
///
/// @author kongweiguang
fn copy_builtin_definition_to_user(
    source: &SnippetDefinition,
    values: super::SnippetDraftValues,
    new_id: String,
) -> SnippetDefinition {
    let mut definition = source.clone();
    definition.id = new_id;
    definition.title = values.title;
    definition.command = values.command;
    definition.description = values.description;
    definition.tags = values.tags;
    definition.sort_order = values.sort_order;
    definition.scope = values.scope;
    definition.category = values.category;
    definition.risk = values.risk;
    definition.default_action = values.default_action;
    definition.context_bindings = values.context_bindings;
    definition.variables = values
        .variables
        .into_iter()
        .map(|mut variable| {
            if variable.sensitive || variable.kind == SnippetVariableKind::Secret {
                variable.sensitive = true;
                variable.kind = SnippetVariableKind::Secret;
                variable.default_value = None;
                variable.suggestions.clear();
            }
            variable
        })
        .collect();
    definition.derived_from = Some(source.id.clone());
    definition
}

/// Unknown reply emails can only be verified by the original built-in system. It is not possible to assign IDs that need confirmation to other entries.
///
/// @author kongweiguang
fn pending_builtin_copy_matches_source(
    pending: &PendingBuiltinSnippetCopy,
    source_key: &SnippetPreferenceKey,
) -> bool {
    &pending.source_key == source_key
}

/// Only when the exact text including the user’s file revision is read back, can the confirmation be considered successful.
///
/// @author kongweiguang
fn is_exact_user_snippet_copy(
    expected: &SnippetDefinition,
    saved: &VersionedCommandDefinition<SnippetDefinition>,
) -> bool {
    saved.revision.is_some() && &saved.definition == expected
}

/// Only failures that have potentially been written to the remote copy require read-back of the
/// directory. Canceling and deterministic rejections do not generate entries. Unknown,
/// infrastructure-related, and timeout issues may still leave copies before the request is
/// interrupted. The directory should reflect the actual state.
///
/// @author kongweiguang
fn builtin_copy_failure_may_have_created_item(code: PublicErrorCode) -> bool {
    matches!(
        code,
        PublicErrorCode::OutcomeUnknown
            | PublicErrorCode::Infrastructure
            | PublicErrorCode::Timeout
    )
}

/// When the panel is released, the request for the unique directory page is canceled. The application executor continues to track the background tasks until they are completed.
pub(super) fn cancel_snippet_page_request(cancellation: &mut Option<CancellationToken>) {
    if let Some(cancellation) = cancellation.take() {
        cancellation.cancel();
    }
}

/// Cancel the already started replication and advance the generation, causing the queued clipboard operations to become ineffective.
///
/// @author kongweiguang
pub(super) fn cancel_snippet_copy(view: &mut CommandsView) {
    view.snippet_copy_request.cancel();
}

impl gpui_kit::EventEmitter<SnippetEditorVisibilityChanged> for CommandsView {}

impl CommandsView {
    /// By using explicit options to define user-defined fields, it’s possible to avoid coupling the selection state in dropdowns with the cycling buttons.
    ///
    /// @author kongweiguang
    pub fn set_snippet_scope(&mut self, scope: SnippetScope, cx: &mut Context<Self>) {
        if self.snippet_scope != scope {
            self.snippet_scope = scope;
            cx.notify();
        }
    }

    /// The risk level directly reflects the user's choice; cases with unknown levels can still be saved and require running the use case for confirmation.
    ///
    /// @author kongweiguang
    pub fn set_snippet_risk(&mut self, risk: SnippetRisk, cx: &mut Context<Self>) {
        if self.snippet_risk != risk {
            self.snippet_risk = risk;
            cx.notify();
        }
    }

    /// The default action is to save the defined metadata. Updates to this metadata do not automatically trigger the execution of any segments.
    ///
    /// @author kongweiguang
    pub fn set_snippet_default_action(
        &mut self,
        action: SnippetDefaultAction,
        cx: &mut Context<Self>,
    ) {
        if self.snippet_default_action != action {
            self.snippet_default_action = action;
            cx.notify();
        }
    }
}
