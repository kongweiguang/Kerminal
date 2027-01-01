//! The status of the file editing workspace, asynchronous use case coordination, and shutdown protection.
//!
//! @author kongweiguang

use std::sync::Arc;

use super::{EditorQuitGate, evaluate_editor_quit_gate};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, EventEmitter, KeyDownEvent, ScrollHandle,
    Subscription, Task, Window,
    component::input::{EditorState, InputEvent, InputState, Paste, TextDecorationCollection},
};
use kerminal_core::model::files::editor::{
    CloseDecision, EditorPhase, EditorTransitionError, FileEditorSession, SaveResolution,
};
use kerminal_core::model::files::{ContainerRuntime, FileEndpoint};
use kerminal_core::{
    AppError, AppResult, ApplicationTaskExecutor, files::editor::FileEditorService,
};
use tokio_util::sync::CancellationToken;

use super::search::{EditorSearchResults, SearchActivity, SearchDecorationStyles};
use super::search_model::EditorSearchOptions;
use crate::features::files::{FileTargetNameLookup, FileTargetNameState};
use crate::theme::ThemeTokens;

/// The search panel clearly distinguishes between modes such as “Close”, “Search Only”, and “Search with Replacement”. The shortcut keys will not accidentally activate the Replacement section.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum SearchPanelMode {
    #[default]
    Closed,
    Find,
    Replace,
}

/// The status of the workspace distinguishes between normal feedback and successful save prompts that can be cleared when the last file is closed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum EditorStatus {
    Message(String),
    SaveCompleted,
}

impl SearchPanelMode {
    /// Use Ctrl/Cmd+F to select items in the compact search mode without any conditions. The selected items will not inherit the replaced lines from previous operations.
    pub(super) fn show_find(self) -> Self {
        Self::Find
    }

    /// Press Ctrl/Cmd+H to explicitly activate the replace mode, ensuring that the keyboard shortcut matches the functionality of the toolbar.
    pub(super) fn show_replace(self) -> Self {
        Self::Replace
    }

    /// Closing the entrance only changes the panel's state. The caller will then cancel the query and clear the decorations.
    pub(super) fn close(self) -> Self {
        Self::Closed
    }

    /// The search request receipt remains valid in any visible mode of the panel. It only becomes invalid when the generation is closed.
    pub(super) fn is_visible(self) -> bool {
        self != Self::Closed
    }

    /// The replacement of inputs and buttons is only applicable in the expanded mode. The search mode remains in a compact single-line layout.
    pub(super) fn shows_replace(self) -> bool {
        self == Self::Replace
    }
}

/// This event is sent after the workspace completes the decision-making regarding dirty files before exiting. The application will then continue to close windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileEditorWorkspaceEvent {
    QuitReady,
    QuitCancelled,
    /// When the display projection of the opened file changes, it notifies Root to read the latest snapshot with a monotonic version.
    WorkspaceProjectionChanged,
    WorkspaceTabCloseResolved {
        operation_id: String,
        endpoint: FileEndpoint,
        closed: bool,
    },
    /// The success status will only be reported after all documents in the group have been protected. The Root cannot remove labels based on individual approvals.
    WorkspaceGroupCloseResolved {
        operation_id: String,
        closed: bool,
    },
    /// The approval from all members within the group only indicates that the text can be safely discarded. However, the text must be released only after the Root closes the tool and submits the workspace.
    WorkspaceGroupClosePrepared {
        operation_id: String,
    },
}

/// A snapshot with read-only permissions is used for the file panel. This snapshot does not expose the GPUI entities or the text buffer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EditorWorkspaceProjection {
    pub(crate) revision: u64,
    pub(crate) tabs: Vec<EditorTabProjection>,
    pub(crate) active_endpoint: Option<FileEndpoint>,
}

/// A lightweight projection of an already opened file; the endpoint serves both as an identity key and as a basis for rechecking during root activation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EditorTabProjection {
    pub(crate) endpoint: FileEndpoint,
    pub(crate) title: String,
    pub(crate) dirty: bool,
    pub(crate) readonly: bool,
    pub(crate) loading: bool,
    pub(crate) active: bool,
}

/// The render of a single file tab and its business status; GPUI Rope exclusively allows editing of the main text, while domain aggregation only holds the saved baseline.
pub(super) struct EditorTab {
    pub(super) endpoint: FileEndpoint,
    pub(super) title: String,
    pub(super) session: Option<FileEditorSession>,
    pub(super) editor: Option<Entity<EditorState>>,
    pub(super) loading: bool,
    pub(super) load_generation: u64,
    /// Isolation of background search and replacement operations by generation. Late tasks cannot modify subsequent content.
    pub(super) document_generation: u64,
    /// The read task is held by the handle. When the handle is deleted, the task is discarded to trigger the cancellation of the collaboration.
    pub(super) load_task: Option<Task<()>>,
    /// The closure intention only applies to those readbacks that are initiated after the user has given consent. Regular retries cannot inherit this feature.
    pub(super) close_after_readback: ReadbackCloseIntent,
    pub(super) dirty: bool,
    /// The workspace file policy can only restrict editing permissions, and cannot override the read-only status of the file system itself.
    pub(super) workspace_readonly: bool,
    pub(super) error: Option<String>,
    pub(super) editor_subscription: Option<Subscription>,
    /// Each document has its own separate set of styling options. Switching between labels does not affect the other buffer instance at all.
    pub(super) search_decorations: Option<TextDecorationCollection>,
    /// Save the request and confirmation to the file and generation. Switching between activity tags will not change the cancelation status or completion result.
    pub(super) save_operation: Option<PendingEditorSave>,
}

/// The UI cancel function only notifies the same supervised task, and does not involve submitting a future state or creating fake final states.
pub(super) struct PendingEditorSave {
    endpoint: FileEndpoint,
    generation: u64,
    cancellation: CancellationToken,
    cancel_requested: bool,
    /// After a group is closed and preempted, the old save files still need to be processed, but the previous authorization will no longer be inherited.
    pub(super) workspace_group_generation: Option<u64>,
}

impl PendingEditorSave {
    /// The save intention is established after entering the “Saving” state. This ensures that the file’s identity matches the owner of the asynchronous results.
    ///
    /// @author kongweiguang
    pub(super) fn new(
        endpoint: FileEndpoint,
        generation: u64,
        cancellation: CancellationToken,
    ) -> Self {
        Self {
            endpoint,
            generation,
            cancellation,
            cancel_requested: false,
            workspace_group_generation: None,
        }
    }

    /// Only real save receipts for files and generations of the same type are accepted. Old tasks will be rejected, and no new buffers will be touched.
    pub(super) fn matches(&self, endpoint: &FileEndpoint, generation: u64) -> bool {
        self.endpoint == *endpoint && self.generation == generation
    }

    /// Canceling a request by clicking again will not change the already issued request, nor will it release the result owners who are still waiting for results.
    pub(super) fn request_cancel(&mut self) -> bool {
        if self.cancel_requested {
            return false;
        }
        self.cancel_requested = true;
        self.cancellation.cancel();
        true
    }

    /// The “Submit” button appears in the “Waiting for Confirmation” state, and the cancel request is not considered to have completed the save operation.
    pub(super) fn cancel_requested(&self) -> bool {
        self.cancel_requested
    }
}

/// The intention to close after the result is unknown is saved, to avoid consumption by subsequent normal loads due to failures or cancellations.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum ReadbackCloseIntent {
    #[default]
    None,
    AwaitingConfirmation,
    Reading {
        generation: u64,
    },
}

impl ReadbackCloseIntent {
    /// The system records that the user requests to read back after successful completion, but waits until confirmation of reloading before binding to a specific generation.
    pub(super) fn arm(&mut self) {
        *self = Self::AwaitingConfirmation;
    }

    /// The closing action will be bound to the read operation that has been confirmed to start. This prevents other endpoints or older responses from completing this action.
    pub(super) fn bind_to_load(&mut self, generation: u64) -> bool {
        if *self != Self::AwaitingConfirmation {
            return false;
        }
        *self = Self::Reading { generation };
        true
    }

    /// The tag is only disabled when the reading of the generation is successful. If the generation fails, the intention is cleared and the editor remains intact.
    pub(super) fn finish_load(&mut self, generation: u64, succeeded: bool) -> bool {
        if *self != (Self::Reading { generation }) {
            return false;
        }
        *self = Self::None;
        succeeded
    }

    /// Only the readback that was canceled by the user will be cancelled. The closing confirmation of other generations waiting for cancellation cannot be cleared.
    pub(super) fn cancel_load(&mut self, generation: u64) -> bool {
        self.finish_load(generation, false)
    }

    /// Cancel the confirmation that has not yet begun, or the cleanup of the completed read-back intentions.
    pub(super) fn clear(&mut self) {
        *self = Self::None;
    }

    /// Check whether there are still any acknowledgments for the closures, or whether readbacks have been confirmed.
    pub(super) fn is_pending(self) -> bool {
        self != Self::None
    }
}

/// The file tab initiated by Root closes receipts, which are bound to operations, endpoints, and the generation level.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingWorkspaceClose {
    pub(super) operation_id: String,
    pub(super) endpoint: FileEndpoint,
    pub(super) load_generation: Option<u64>,
}

impl PendingWorkspaceClose {
    /// Only generate receipts for the original file and its generation generation. Ignore expiration events or other tag-related end events.
    pub(super) fn resolution(
        &self,
        endpoint: &FileEndpoint,
        generation: Option<u64>,
        closed: bool,
    ) -> Option<FileEditorWorkspaceEvent> {
        if &self.endpoint != endpoint || self.load_generation != generation {
            return None;
        }
        Some(FileEditorWorkspaceEvent::WorkspaceTabCloseResolved {
            operation_id: self.operation_id.clone(),
            endpoint: self.endpoint.clone(),
            closed,
        })
    }
}

/// Users must choose whether to keep dirty files after they are closed, during remote conflicts, or during explicit reloading processes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum EditorConfirmation {
    Close(FileEndpoint),
    Quit(FileEndpoint),
    Overwrite {
        endpoint: FileEndpoint,
        close_after_success: bool,
        quit_after_success: bool,
    },
    Reload {
        endpoint: FileEndpoint,
        continue_quit: bool,
        close_after_readback: bool,
    },
}

impl EditorTab {
    /// The effective permissions are determined by combining the file system permissions and the workspace access policies. This determination is shared among saving and editing controls.
    pub(super) fn is_readonly(&self) -> bool {
        self.session.as_ref().is_some_and(|session| {
            effective_readonly(session.is_readonly(), self.workspace_readonly)
        })
    }
}

/// A native editing area can accommodate multiple independent file tabs. It uses the existing FileService to read from/write to local files, SSH files, and container files.
pub struct FileEditorWorkspace {
    pub(super) service: FileEditorService,
    pub(super) executor: ApplicationTaskExecutor,
    /// All editor tabs share the same snapshot name, and the file path still uses the endpoint as the business identifier.
    pub(super) target_name_lookup: FileTargetNameLookup,
    pub(super) target_names: FileTargetNameState,
    pub(super) window_handle: AnyWindowHandle,
    pub(super) tabs: Vec<EditorTab>,
    pub(super) active_endpoint: Option<FileEndpoint>,
    /// The projection only increments when the visible content changes. Late requests from FilesPane cannot overwrite the newer pushed snapshots.
    pub(super) projection_revision: u64,
    /// The latest lightweight projection sent to Root was designed to prevent unnecessary broadcasts due to various factors such as user actions.
    last_published_projection: EditorWorkspaceProjection,
    /// GPUI scrolls the tab rows based on the boundaries of direct sub-items; the scrolling position is related to the view state and does not affect the data in the workspace.
    pub(super) tabs_scroll_handle: ScrollHandle,
    /// The width of the label rows measured in the layout of the latest frame, used to display the current label only when it needs to be condensed.
    pub(super) last_tabs_viewport_width: Option<f32>,
    /// For the latest automatic updates to ensure that tags remain visible, regular redraws will not cause manual scrolling positions to be reclaimed.
    pub(super) last_tabs_auto_revealed: Option<(FileEndpoint, usize)>,
    pub(super) find_input: Entity<InputState>,
    pub(super) replace_input: Entity<InputState>,
    _find_subscription: Subscription,
    _replace_subscription: Subscription,
    pub(super) confirmation: Option<EditorConfirmation>,
    pub(super) quit_flow: bool,
    pub(super) search_panel_mode: SearchPanelMode,
    /// The search settings are shared within the workspace, and document tags only carry their respective matching projections.
    pub(super) search_query: String,
    pub(super) search_options: EditorSearchOptions,
    /// Caches the current theme's paired colors. Asynchronous search notifications can still generate correct decorations, regardless of the operating system used.
    pub(super) search_decoration_styles: SearchDecorationStyles,
    pub(super) search_results: Option<Arc<EditorSearchResults>>,
    pub(super) search_current_range: Option<std::ops::Range<usize>>,
    pub(super) search_match_index: Option<usize>,
    pub(super) search_generation: u64,
    pub(super) search_gate: crate::primitives::RequestGate,
    pub(super) search_activity: SearchActivity,
    pub(super) search_operation_task: Option<Task<()>>,
    pub(super) search_error: Option<String>,
    pub(super) next_load_generation: u64,
    pub(super) next_save_generation: u64,
    pub(super) status: Option<EditorStatus>,
    /// The closure operation for the root resource remains suspended until confirmed in the editor. This prevents the removal of the workspace tab from occurring prematurely.
    pub(super) pending_workspace_close: Option<PendingWorkspaceClose>,
    /// When embedding the root workspace, only the outer navigation is rendered, while all the text remains held by the same entity.
    pub(super) embedded_navigation: bool,
    pub(super) pending_workspace_group_close:
        Option<super::group_close::PendingWorkspaceGroupClose>,
    pub(super) next_workspace_group_generation: u64,
}

impl FileEditorWorkspace {
    /// Reuse the file services injected into the workspace, and keep the tag scrolling state visible in the workspace view. This prevents the introduction of a second tag index state.
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        service: FileEditorService,
        executor: ApplicationTaskExecutor,
        target_name_lookup: FileTargetNameLookup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_decoration_styles =
            SearchDecorationStyles::from_theme(ThemeTokens::current(window, cx));
        let find_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text("查找文本", "Find text"))
        });
        let replace_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::locale::text("替换为", "Replace with"))
        });
        let find_subscription = cx.subscribe(&find_input, |workspace, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                workspace.sync_search_query(input.read(cx).value().to_string(), cx);
            }
        });
        let replace_subscription = cx.subscribe(&replace_input, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });

        Self {
            service,
            executor,
            target_name_lookup,
            target_names: FileTargetNameState::default(),
            window_handle: window.window_handle(),
            tabs: Vec::new(),
            active_endpoint: None,
            projection_revision: 0,
            last_published_projection: EditorWorkspaceProjection {
                revision: 0,
                tabs: Vec::new(),
                active_endpoint: None,
            },
            tabs_scroll_handle: ScrollHandle::new(),
            last_tabs_viewport_width: None,
            last_tabs_auto_revealed: None,
            find_input,
            replace_input,
            _find_subscription: find_subscription,
            _replace_subscription: replace_subscription,
            confirmation: None,
            quit_flow: false,
            search_panel_mode: SearchPanelMode::Closed,
            search_query: String::new(),
            search_options: EditorSearchOptions::default(),
            search_decoration_styles,
            search_results: None,
            search_current_range: None,
            search_match_index: None,
            search_generation: 0,
            search_gate: crate::primitives::RequestGate::new(),
            search_activity: SearchActivity::Idle,
            search_operation_task: None,
            search_error: None,
            next_load_generation: 1,
            next_save_generation: 1,
            status: None,
            pending_workspace_close: None,
            embedded_navigation: false,
            pending_workspace_group_close: None,
            next_workspace_group_generation: 1,
        }
    }

    /// When switching languages, only the prompts for the already created search boxes are updated. The text of the query, the focus, and the currently edited document remain unchanged.
    ///
    /// @author kongweiguang
    pub fn refresh_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find_input.update(cx, |input, cx| {
            input.set_placeholder(crate::locale::text("查找文本", "Find text"), window, cx)
        });
        self.replace_input.update(cx, |input, cx| {
            input.set_placeholder(crate::locale::text("替换为", "Replace with"), window, cx)
        });
        cx.notify();
    }

    /// The query name is used only for searching purposes related to the currently active tag. When a tag is closed or re-enabled, old receipts are discarded due to issues with the key+generation mechanism.
    ///
    /// @author kongweiguang
    pub(super) fn sync_target_name_requests(&mut self, cx: &mut Context<Self>) {
        let endpoints = self
            .tabs
            .iter()
            .map(|tab| tab.endpoint.clone())
            .collect::<Vec<_>>();
        let requests = self
            .target_names
            .synchronize(endpoints, &self.target_name_lookup);
        for request in requests {
            let lookup = self.target_name_lookup.clone();
            let executor = self.executor.clone();
            let key = request.key;
            let query_key = key.clone();
            let generation = request.generation;
            cx.spawn(async move |this, cx| {
                let result = executor
                    .run_cancellable(
                        request.cancellation,
                        move |operation_cancellation| async move {
                            lookup.resolve(query_key, operation_cancellation).await
                        },
                    )
                    .await;
                let _ = this.update(cx, |workspace, cx| {
                    if workspace.target_names.complete(&key, generation, result) {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    /// The save operation uses a monotonously changing local generation. Late receipts cannot be rewritten for files in the same path after reopening.
    pub(super) fn reserve_save_generation(&mut self) -> u64 {
        let generation = self.next_save_generation;
        self.next_save_generation = self.next_save_generation.wrapping_add(1).max(1);
        generation
    }

    /// The same path reuses an existing tab; when the active item or loading status changes, version projections are released. Late queries for files are still isolated by their respective generations.
    ///
    /// @author kongweiguang
    pub fn open_file(&mut self, endpoint: FileEndpoint, cx: &mut Context<Self>) {
        self.open_file_with_activation(endpoint, true, cx);
    }

    /// Backend restoration only involves buffering, and cannot handle temporary changes in active files. Otherwise, the Root system may mistakenly assume that a user has switched between menus.
    ///
    /// @author kongweiguang
    fn open_file_with_activation(
        &mut self,
        endpoint: FileEndpoint,
        activate: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.tabs.iter().position(|tab| tab.endpoint == endpoint) {
            if activate {
                self.active_endpoint = Some(endpoint.clone());
            }
            self.publish_workspace_projection_if_changed(cx);
            self.sync_target_name_requests(cx);
            let should_retry = self.tabs[index].session.is_none() && !self.tabs[index].loading;
            if should_retry {
                self.start_load(endpoint, false, cx);
            } else if activate {
                let query = self.current_search_query(cx);
                self.sync_search_query(query, cx);
                cx.notify();
            }
            return;
        }

        if activate {
            self.clear_search_projection(cx);
        }
        let generation = self.reserve_load_generation();
        let title = endpoint_title(&endpoint);
        self.tabs.push(EditorTab {
            endpoint: endpoint.clone(),
            title,
            session: None,
            editor: None,
            loading: true,
            load_generation: generation,
            document_generation: 0,
            load_task: None,
            close_after_readback: ReadbackCloseIntent::None,
            dirty: false,
            workspace_readonly: false,
            error: None,
            editor_subscription: None,
            search_decorations: None,
            save_operation: None,
        });
        if activate {
            self.active_endpoint = Some(endpoint.clone());
        }
        self.sync_target_name_requests(cx);
        self.spawn_load(endpoint, generation, cx);
        self.publish_workspace_projection_if_changed(cx);
        cx.notify();
    }

    /// Workspace files are organized based on persistent titles and aggregated permissions. Backend restoration does not affect the state of active buffers, and read-only aliases cannot be used to unlock shared documents.
    ///
    /// @author kongweiguang
    pub fn open_workspace_file(
        &mut self,
        endpoint: FileEndpoint,
        title: String,
        readonly: bool,
        activate: bool,
        cx: &mut Context<Self>,
    ) -> AppResult<()> {
        if !self.tabs.iter().any(|tab| tab.endpoint == endpoint) {
            self.open_file_with_activation(endpoint.clone(), activate, cx);
        }

        let Some(index) = self.tabs.iter().position(|tab| tab.endpoint == endpoint) else {
            return Err(AppError::not_found("工作区文件标签未创建"));
        };
        let tab = &mut self.tabs[index];
        if readonly && !tab.workspace_readonly && tab.dirty {
            return Err(AppError::conflict(
                "文件已有未保存修改，不能在保留修改的同时切为工作区只读状态",
            ));
        }

        tab.workspace_readonly = readonly;
        if !title.trim().is_empty() {
            tab.title = title;
        }
        if activate {
            self.active_endpoint = Some(endpoint);
        }
        if let (Some(editor), Some(session)) = (&tab.editor, &tab.session) {
            let readonly = effective_readonly(session.is_readonly(), tab.workspace_readonly);
            editor.update(cx, |state, cx| state.set_readonly(readonly, cx));
        }
        self.publish_workspace_projection_if_changed(cx);
        cx.notify();
        Ok(())
    }

    /// Before read-only tightening, the original workspace policy should be read. The file system's read-only feature cannot replace this value. The in-transit saved files and actual dirty drafts must be processed first.
    ///
    /// @author kongweiguang
    pub(crate) fn workspace_file_readonly_before_restriction(
        &self,
        endpoint: &FileEndpoint,
        cx: &gpui_kit::App,
    ) -> AppResult<Option<bool>> {
        let Some(tab) = self.tabs.iter().find(|tab| &tab.endpoint == endpoint) else {
            return Ok(None);
        };
        if tab.save_operation.is_some()
            || tab
                .session
                .as_ref()
                .is_some_and(|session| session.phase() == EditorPhase::Saving)
        {
            return Err(AppError::conflict("文件正在保存，完成后才能切换为只读"));
        }
        let buffer_dirty = match (&tab.session, &tab.editor) {
            (Some(session), Some(editor)) => session.is_dirty(&editor.read(cx).text().to_string()),
            _ => false,
        };
        if tab.dirty || buffer_dirty {
            return Err(AppError::conflict(
                "文件已有未保存修改，请先保存或放弃修改再以只读方式打开",
            ));
        }
        Ok(Some(tab.workspace_readonly))
    }

    /// Multiple Workspace tabs can be mapped to the same document. Read-only projections are only synchronized after any actual changes in permissions have been identified.
    ///
    /// @author kongweiguang
    pub fn set_workspace_file_readonly(
        &mut self,
        endpoint: &FileEndpoint,
        readonly: bool,
        cx: &mut Context<Self>,
    ) -> AppResult<()> {
        let Some(tab) = self.tabs.iter_mut().find(|tab| &tab.endpoint == endpoint) else {
            return Err(AppError::not_found("工作区文件标签不存在"));
        };
        if readonly && !tab.workspace_readonly && tab.dirty {
            return Err(AppError::conflict(
                "文件已有未保存修改，不能在保留修改的同时切为工作区只读状态",
            ));
        }
        tab.workspace_readonly = readonly;
        if let (Some(editor), Some(session)) = (&tab.editor, &tab.session) {
            let effective_readonly = effective_readonly(session.is_readonly(), readonly);
            editor.update(cx, |state, cx| state.set_readonly(effective_readonly, cx));
        }
        self.publish_workspace_projection_if_changed(cx);
        cx.notify();
        Ok(())
    }

    /// The outer navigation only changes the display layout, without migrating the text content, search functions, save operations, or confirmation status. Independent use cases will retain the old navigation by default.
    ///
    /// @author kongweiguang
    pub fn set_embedded_navigation(&mut self, embedded: bool, cx: &mut Context<Self>) {
        if self.embedded_navigation != embedded {
            self.embedded_navigation = embedded;
            cx.notify();
        }
    }

    /// The host should use this to ensure that the internal tags are unique, so that the editor doesn’t have to create another file tag below the toolbar.
    ///
    /// @author kongweiguang
    pub(crate) fn is_embedded_navigation(&self) -> bool {
        self.embedded_navigation
    }

    /// Confirmation and asynchronous read-back operations are associated with endpoints/generations. Single-file requests can explicitly preempt the entire transaction without losing its ownership.
    ///
    /// @author kongweiguang
    pub fn request_close(&mut self, endpoint: FileEndpoint, cx: &mut Context<Self>) {
        self.cancel_workspace_group_close(cx);
        self.request_close_impl(endpoint, cx);
    }

    /// Within the group, the same protection procedures are used for all processes. However, internal decisions regarding individual files should not be misinterpreted as external priorities that need to be prioritized.
    ///
    /// @author kongweiguang
    pub(super) fn request_close_impl(&mut self, endpoint: FileEndpoint, cx: &mut Context<Self>) {
        let load_generation = self
            .tabs
            .iter()
            .find(|tab| tab.endpoint == endpoint)
            .map(|tab| tab.load_generation);
        if self
            .confirmation
            .as_ref()
            .is_some_and(|confirmation| confirmation_endpoint(confirmation) != &endpoint)
        {
            self.status = Some(EditorStatus::Message(
                crate::locale::text(
                    "请先完成当前文件的关闭确认。",
                    "Resolve the current file confirmation before closing another file.",
                )
                .to_string(),
            ));
            self.resolve_workspace_close(&endpoint, load_generation, false, cx);
            cx.notify();
            return;
        }
        let Some(index) = self.tabs.iter().position(|tab| tab.endpoint == endpoint) else {
            self.resolve_workspace_close(&endpoint, None, true, cx);
            return;
        };
        let (tab_generation, loading_existing_session, outcome_unknown) = {
            let tab = &self.tabs[index];
            (
                tab.load_generation,
                tab.loading && tab.session.is_some(),
                tab.session
                    .as_ref()
                    .is_some_and(|session| session.phase() == EditorPhase::OutcomeUnknown),
            )
        };
        if loading_existing_session {
            self.status = Some(EditorStatus::Message(
                crate::locale::text(
                    "正在重新读取文件，完成后再关闭",
                    "The file is being reloaded. Close it after the read finishes.",
                )
                .to_string(),
            ));
            self.resolve_workspace_close(&endpoint, Some(tab_generation), false, cx);
            cx.notify();
            return;
        }
        if outcome_unknown {
            self.tabs[index].close_after_readback.arm();
            self.confirmation = Some(EditorConfirmation::Reload {
                endpoint,
                continue_quit: false,
                close_after_readback: true,
            });
            self.status = None;
            cx.notify();
            return;
        }

        let decision = self
            .tabs
            .iter()
            .find(|tab| tab.endpoint == endpoint)
            .and_then(|tab| {
                Some(
                    tab.session.as_ref()?.close_decision(
                        &tab.editor
                            .as_ref()?
                            .update(cx, |state, _| state.text().to_string()),
                    ),
                )
            });

        match decision {
            None | Some(CloseDecision::CloseNow) => self.remove_tab(&endpoint, cx),
            Some(CloseDecision::ConfirmUnsavedChanges) => {
                self.confirmation = Some(EditorConfirmation::Close(endpoint));
            }
            Some(CloseDecision::WaitForSave) => {
                self.status = Some(EditorStatus::Message(
                    crate::locale::text(
                        "保存完成前无法关闭此文件",
                        "Wait for the save to finish before closing this file.",
                    )
                    .to_string(),
                ));
                self.resolve_workspace_close(&endpoint, Some(tab_generation), false, cx);
            }
        }
        cx.notify();
    }

    /// Keep the Root operation owner, and use the current generation as the matching boundary for closing acknowledgments; settle the group owner for individual requests first.
    ///
    /// @author kongweiguang
    pub fn request_workspace_close(
        &mut self,
        endpoint: FileEndpoint,
        operation_id: String,
        cx: &mut Context<Self>,
    ) {
        self.cancel_workspace_group_close(cx);
        if let Some(pending_close) = &self.pending_workspace_close {
            let duplicate =
                pending_close.operation_id == operation_id && pending_close.endpoint == endpoint;
            if !duplicate {
                cx.emit(FileEditorWorkspaceEvent::WorkspaceTabCloseResolved {
                    operation_id,
                    endpoint,
                    closed: false,
                });
            }
            return;
        }
        self.pending_workspace_close = Some(PendingWorkspaceClose {
            operation_id,
            endpoint: endpoint.clone(),
            load_generation: self
                .tabs
                .iter()
                .find(|tab| tab.endpoint == endpoint)
                .map(|tab| tab.load_generation),
        });
        self.request_close(endpoint, cx);
    }

    /// Only those that match the original endpoint and the load generation criteria will be considered for submission of results. Any failed attempts will result in the cancellation of all related operations.
    ///
    /// @author kongweiguang
    pub(super) fn resolve_workspace_close(
        &mut self,
        endpoint: &FileEndpoint,
        generation: Option<u64>,
        closed: bool,
        cx: &mut Context<Self>,
    ) {
        if !closed && self.workspace_group_close_matches(endpoint, generation) {
            self.cancel_workspace_group_close(cx);
        }
        let Some(event) = take_workspace_close_resolution(
            &mut self.pending_workspace_close,
            endpoint,
            generation,
            closed,
        ) else {
            return;
        };
        cx.emit(event);
    }

    /// To exit, it is necessary to close the original workspace and close the owner’s account
    /// first, so as to avoid losing the original receipt after switching to another file. Only the
    /// intention to close should be revoked, while keeping the text, dirty status, and ongoing
    /// tasks intact. Then, process each file individually along with the existing exit gate.
    ///
    /// @author kongweiguang
    pub fn request_quit(&mut self, cx: &mut Context<Self>) -> bool {
        self.cancel_workspace_group_close(cx);
        if let Some(event) = take_workspace_close_cancellation(&mut self.pending_workspace_close) {
            if let FileEditorWorkspaceEvent::WorkspaceTabCloseResolved { endpoint, .. } = &event {
                if self
                    .confirmation
                    .as_ref()
                    .is_some_and(|confirmation| confirmation_endpoint(confirmation) == endpoint)
                {
                    self.confirmation = None;
                }
                if let Some(tab) = self.tabs.iter_mut().find(|tab| &tab.endpoint == endpoint) {
                    tab.close_after_readback.clear();
                }
            }
            cx.emit(event);
        }
        if self.quit_gate() == EditorQuitGate::Ready {
            self.clear_search_projection(cx);
            self.tabs.clear();
            self.active_endpoint = None;
            self.publish_workspace_projection_if_changed(cx);
            self.confirmation = None;
            self.quit_flow = false;
            cx.notify();
            return true;
        }
        self.quit_flow = true;
        self.advance_quit(cx);
        cx.notify();
        false
    }

    /// Querying for unsaved tags for use in the application root blocking process; loading and saving operations will be handled separately during the “quit” process.
    pub fn has_unsaved_changes(&self) -> bool {
        self.tabs.iter().any(|tab| tab.dirty)
    }

    /// Wait in order for the loading, saving, and unknown read-back operations to complete. Then, proceed to decide on each dirty file individually.
    ///
    /// @author kongweiguang
    pub(super) fn advance_quit(&mut self, cx: &mut Context<Self>) {
        match self.quit_gate() {
            EditorQuitGate::WaitingForLoad => {
                self.status = Some(EditorStatus::Message(
                    crate::locale::text(
                        "正在读取文件，完成后继续退出",
                        "Reading files. The app will quit when loading finishes.",
                    )
                    .to_string(),
                ));
                return;
            }
            EditorQuitGate::WaitingForSave => {
                self.status = Some(EditorStatus::Message(
                    crate::locale::text(
                        "正在保存文件，完成后继续退出",
                        "Saving files. The app will quit when saving finishes.",
                    )
                    .to_string(),
                ));
                return;
            }
            EditorQuitGate::ReadbackRequired => {
                if let Some(endpoint) = self
                    .tabs
                    .iter()
                    .find(|tab| {
                        tab.session
                            .as_ref()
                            .is_some_and(|session| session.phase() == EditorPhase::OutcomeUnknown)
                    })
                    .map(|tab| tab.endpoint.clone())
                {
                    self.confirmation = Some(EditorConfirmation::Reload {
                        endpoint,
                        continue_quit: true,
                        close_after_readback: false,
                    });
                    self.status = None;
                    cx.notify();
                    return;
                }
            }
            EditorQuitGate::ConfirmUnsaved => {
                if let Some(endpoint) = self
                    .tabs
                    .iter()
                    .find(|tab| tab.dirty)
                    .map(|tab| tab.endpoint.clone())
                {
                    self.confirmation = Some(EditorConfirmation::Quit(endpoint));
                    self.status = None;
                    cx.notify();
                    return;
                }
            }
            EditorQuitGate::Ready => {}
        }

        self.clear_search_projection(cx);
        self.tabs.clear();
        self.active_endpoint = None;
        self.publish_workspace_projection_if_changed(cx);
        self.confirmation = None;
        self.quit_flow = false;
        cx.emit(FileEditorWorkspaceEvent::QuitReady);
        cx.notify();
    }

    /// Cancel the current task first, then delete the task and close the owner. For tasks with
    /// existing text, simply cancel them without affecting the status, to avoid errors that could
    /// disrupt the text. When reading for the first time and there is no text available, retain a
    /// retry option for the error entry. Do not mark the cancel as a successful operation.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_load(&mut self, endpoint: FileEndpoint, cx: &mut Context<Self>) {
        let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.endpoint == endpoint && tab.loading)
        else {
            return;
        };
        let cancelled_generation = self.tabs[index].load_generation;
        let generation = self.reserve_load_generation();
        let tab = &mut self.tabs[index];

        let cancelled_task = tab.load_task.take();
        tab.load_generation = generation;
        tab.loading = false;
        tab.close_after_readback.cancel_load(cancelled_generation);
        let message = crate::locale::text(
            "文件读取已取消；当前内容没有被替换。",
            "File loading was cancelled. The current contents were kept.",
        )
        .to_string();
        tab.error = (tab.editor.is_none() || tab.session.is_none()).then(|| message.clone());
        if let (Some(editor), Some(session)) = (&tab.editor, &tab.session) {
            let readonly = effective_readonly(session.is_readonly(), tab.workspace_readonly);
            editor.update(cx, |state, cx| state.set_readonly(readonly, cx));
        }
        drop(cancelled_task);

        self.resolve_workspace_close(&endpoint, Some(cancelled_generation), false, cx);

        if self.active_endpoint.as_ref() == Some(&endpoint) && self.search_visible() {
            let query = self.current_search_query(cx);
            self.sync_search_query(query, cx);
        }

        self.status = Some(EditorStatus::Message(message));
        if self.quit_flow {
            self.quit_flow = false;
            self.confirmation = None;
            cx.emit(FileEditorWorkspaceEvent::QuitCancelled);
        }
        self.publish_workspace_projection_if_changed(cx);
        cx.notify();
    }

    /// Delete the specified endpoint and only close the owner of its current generation. If there are no files, only clean up the save prompts with semantic markers set to successful.
    ///
    /// @author kongweiguang
    pub(super) fn remove_tab(&mut self, endpoint: &FileEndpoint, cx: &mut Context<Self>) {
        if self.approve_workspace_group_tab(endpoint, false, cx) {
            return;
        }
        let was_active = self.active_endpoint.as_ref() == Some(endpoint);
        if was_active {
            self.clear_search_projection(cx);
        }
        let load_generation = self
            .tabs
            .iter()
            .find(|tab| &tab.endpoint == endpoint)
            .map(|tab| tab.load_generation);
        self.tabs.retain(|tab| &tab.endpoint != endpoint);
        if self.active_endpoint.as_ref() == Some(endpoint) {
            self.active_endpoint = self.tabs.last().map(|tab| tab.endpoint.clone());
        }
        self.sync_target_name_requests(cx);
        if self
            .confirmation
            .as_ref()
            .is_some_and(|confirmation| confirmation_endpoint(confirmation) == endpoint)
        {
            self.confirmation = None;
        }
        self.resolve_workspace_close(endpoint, load_generation, true, cx);
        if was_active && self.tabs.is_empty() {
            // The search results are still stored in the same entity. You can continue using them by opening the file later. Only those controls without any targets have been closed here.
            self.search_panel_mode = SearchPanelMode::Closed;
            if matches!(self.status.as_ref(), Some(EditorStatus::SaveCompleted)) {
                self.status = None;
            }
        } else if was_active && self.search_visible() {
            let query = self.current_search_query(cx);
            self.sync_search_query(query, cx);
        }
        self.publish_workspace_projection_if_changed(cx);
    }

    /// Summarize asynchronous tasks and dirty states, ensuring that both closing fast paths and waiting for processes use the same priority level.
    fn quit_gate(&self) -> EditorQuitGate {
        evaluate_editor_quit_gate(
            self.tabs.iter().any(|tab| tab.loading),
            self.tabs.iter().any(|tab| {
                tab.session
                    .as_ref()
                    .is_some_and(|session| session.phase() == EditorPhase::Saving)
            }),
            self.tabs.iter().any(|tab| {
                tab.session
                    .as_ref()
                    .is_some_and(|session| session.phase() == EditorPhase::OutcomeUnknown)
            }),
            self.has_unsaved_changes(),
        )
    }

    /// Returns a read-only reference to the current tab, which can be used for saving, searching, and rendering, with the same active endpoint being used for decision-making.
    pub(super) fn active_tab(&self) -> Option<&EditorTab> {
        let endpoint = self.active_endpoint.as_ref()?;
        self.tabs.iter().find(|tab| &tab.endpoint == endpoint)
    }

    /// After the tool is hidden, only the focused active text will be displayed. The cursor and selection remain intact. The focus will not be restored to open or read the file again.
    ///
    /// @author kongweiguang
    pub(crate) fn focus_active_editor(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(editor) = self.active_tab().and_then(|tab| tab.editor.as_ref()) else {
            return false;
        };
        editor.update(cx, |state, cx| state.focus(window, cx));
        true
    }

    /// Return the currently searched entity for use in the render sub-module, thereby facilitating the creation of GPUI Kit Input.
    pub(super) fn find_input(&self) -> &Entity<InputState> {
        &self.find_input
    }

    /// Return the currently replaced input entity, which will be used by the render module to construct the GPUI Kit Input.
    pub(super) fn replace_input(&self) -> &Entity<InputState> {
        &self.replace_input
    }

    /// Return the set of tags for the render sub-module to be drawn in one go. The business status is still held by the workspace.
    pub(super) fn tabs(&self) -> &[EditorTab] {
        &self.tabs
    }

    /// Projections of the actual file identity and status are synchronized to Files by the Root; the main content or editor handles are not copied.
    ///
    /// @author kongweiguang
    pub(crate) fn workspace_projection(&self) -> EditorWorkspaceProjection {
        let active_endpoint = self.active_endpoint.clone();
        let tabs = self
            .tabs
            .iter()
            .map(|tab| EditorTabProjection {
                endpoint: tab.endpoint.clone(),
                title: tab.title.clone(),
                dirty: tab.dirty,
                readonly: tab.is_readonly(),
                loading: tab.loading,
                active: active_endpoint.as_ref() == Some(&tab.endpoint),
            })
            .collect();

        EditorWorkspaceProjection {
            revision: self.projection_revision,
            tabs,
            active_endpoint,
        }
    }

    /// Check the read-only status of the buffer and domain stage. Avoid mistakenly assuming that a file has been successfully read, simply because it shows as “visible”.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn right_rail_acceptance_file_ready(
        &self,
        endpoint: &FileEndpoint,
        expected_content: &str,
        cx: &gpui_kit::App,
    ) -> bool {
        self.active_endpoint.as_ref() == Some(endpoint)
            && self
                .tabs
                .iter()
                .find(|tab| &tab.endpoint == endpoint)
                .is_some_and(|tab| {
                    !tab.loading
                        && !tab.is_readonly()
                        && tab.error.is_none()
                        && tab
                            .session
                            .as_ref()
                            .is_some_and(|session| session.phase() == EditorPhase::Ready)
                        && tab
                            .editor
                            .as_ref()
                            .is_some_and(|editor| editor.read(cx).text() == expected_content)
                })
    }

    /// Confirm that the editor uses the exact revision from the remote server, to avoid assuming that a save is successful based solely on the “Ready” status or text indications.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn right_rail_acceptance_file_revision_matches(
        &self,
        endpoint: &FileEndpoint,
        revision: &kerminal_core::model::files::FileRevision,
    ) -> bool {
        self.active_endpoint.as_ref() == Some(endpoint)
            && self
                .tabs
                .iter()
                .find(|tab| &tab.endpoint == endpoint)
                .is_some_and(|tab| {
                    !tab.loading
                        && !tab.dirty
                        && tab.session.as_ref().is_some_and(|session| {
                            session.phase() == EditorPhase::Ready && session.revision() == revision
                        })
                })
    }

    /// At the same time, observe the confirmation of popover loading for both the conflict text and the specified file, to avoid false acceptance due to other popovers or incomplete states.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn right_rail_acceptance_file_conflict(
        &self,
        endpoint: &FileEndpoint,
        expected_content: &str,
        reload_confirmation: bool,
        cx: &gpui_kit::App,
    ) -> bool {
        let confirmation_matches = if reload_confirmation {
            matches!(
                self.confirmation.as_ref(),
                Some(EditorConfirmation::Reload {
                    endpoint: actual,
                    continue_quit: false,
                    close_after_readback: false,
                }) if actual == endpoint
            )
        } else {
            self.confirmation.is_none()
        };
        self.active_endpoint.as_ref() == Some(endpoint)
            && confirmation_matches
            && self
                .tabs
                .iter()
                .find(|tab| &tab.endpoint == endpoint)
                .is_some_and(|tab| {
                    !tab.loading
                        && tab.dirty
                        && tab
                            .session
                            .as_ref()
                            .is_some_and(|session| session.phase() == EditorPhase::Conflict)
                        && tab
                            .editor
                            .as_ref()
                            .is_some_and(|editor| editor.read(cx).text() == expected_content)
                })
    }

    /// The editor can be used only after the writable documentation related to the isolated fixture is ready. The regular modification chain remains intact, and the dirty state is still calculated based on the production subscription.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn right_rail_acceptance_replace_file(
        &mut self,
        endpoint: &FileEndpoint,
        content: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.active_endpoint.as_ref() != Some(endpoint) || self.confirmation.is_some() {
            return false;
        }
        let Some(tab) = self.tabs.iter().find(|tab| &tab.endpoint == endpoint) else {
            return false;
        };
        if tab.loading
            || tab.is_readonly()
            || tab.save_operation.is_some()
            || tab.error.is_some()
            || tab
                .session
                .as_ref()
                .is_none_or(|session| session.phase() != EditorPhase::Ready)
        {
            return false;
        }
        let Some(editor) = tab.editor.clone() else {
            return false;
        };
        editor.update(cx, |state, cx| state.replace_all(content, window, cx));
        true
    }

    /// Reads the loaded document without a typed mutation context so Root can verify the same readonly editor entity.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn right_rail_acceptance_readonly_file_ready(
        &self,
        endpoint: &FileEndpoint,
        expected_content: &str,
        cx: &gpui_kit::App,
    ) -> bool {
        if self.active_endpoint.as_ref() != Some(endpoint) {
            return false;
        }
        self.tabs
            .iter()
            .find(|tab| &tab.endpoint == endpoint)
            .is_some_and(|tab| {
                if tab.loading || tab.dirty || !tab.is_readonly() {
                    return false;
                }
                let Some(session) = tab.session.as_ref() else {
                    return false;
                };
                let Some(editor) = tab.editor.as_ref() else {
                    return false;
                };
                session.phase() == EditorPhase::Ready && editor.read(cx).text() == expected_content
            })
    }

    /// It will only be pushed when there are changes to the file’s ownership, activity status, read-only status, or its state due to corrupted data. Searches and cursor updates do not require broadcasting.
    ///
    /// @author kongweiguang
    pub(super) fn publish_workspace_projection_if_changed(&mut self, cx: &mut Context<Self>) {
        let current = self.workspace_projection();
        if !workspace_projection_content_changed(&self.last_published_projection, &current) {
            return;
        }
        self.projection_revision = self.projection_revision.saturating_add(1);
        self.last_published_projection = self.workspace_projection();
        cx.emit(FileEditorWorkspaceEvent::WorkspaceProjectionChanged);
    }

    /// Return to the current endpoint for the render sub-module to determine which tabs are active.
    pub(super) fn active_endpoint(&self) -> Option<&FileEndpoint> {
        self.active_endpoint.as_ref()
    }

    /// The root layer only reads the status that needs to be confirmed. The actual content, save operations, and exit intentions are still managed by the same editor entity.
    /// @author kongweiguang
    pub(crate) fn root_confirmation_active(&self) -> bool {
        self.confirmation.is_some()
    }

    /// For the “Escape” or “Mask” actions, only the original confirmation intentions are revoked. The existing handling mechanisms for exiting the workspace or closing it are still used.
    /// @author kongweiguang
    pub(crate) fn cancel_root_confirmation(&mut self, cx: &mut Context<Self>) {
        self.cancel_confirmation(cx);
    }

    /// Return a immutable snapshot of the confirmed state to prevent the render layer from directly changing the business state.
    pub(super) fn confirmation(&self) -> Option<&EditorConfirmation> {
        self.confirmation.as_ref()
    }

    /// The localization is only successful during the render process. For normal errors and warnings, the user-friendly language text used during writing remains applicable.
    ///
    /// @author kongweiguang
    pub(super) fn status(&self) -> Option<String> {
        match self.status.as_ref()? {
            EditorStatus::Message(message) => Some(message.clone()),
            EditorStatus::SaveCompleted => {
                Some(crate::locale::text("保存完成", "Saved").to_string())
            }
        }
    }

    /// The directory page should not allow save or search operations to affect hidden documents. Only the active references are removed; buffered and pending saves remain intact.
    /// @author kongweiguang
    pub(crate) fn deactivate_document(&mut self, cx: &mut Context<Self>) {
        if self.active_endpoint.is_none() {
            return;
        }
        self.clear_search_projection(cx);
        self.active_endpoint = None;
        self.publish_workspace_projection_if_changed(cx);
        cx.notify();
    }

    /// After switching to the active tag, the search range of the document is recreated, and the snapshots of the active items are synchronized.
    ///
    /// @author kongweiguang
    pub(super) fn activate(&mut self, endpoint: FileEndpoint, cx: &mut Context<Self>) {
        self.active_endpoint = Some(endpoint);
        let query = self.current_search_query(cx);
        self.sync_search_query(query, cx);
        self.publish_workspace_projection_if_changed(cx);
        cx.notify();
    }

    /// The outer document tags reuse the generation gate of the original menu. The main content is not copied, and no files with the same path are opened again using the old menu operations.
    /// @author kongweiguang
    pub(crate) fn load_generation_for(&self, endpoint: &FileEndpoint) -> Option<u64> {
        self.tabs
            .iter()
            .find(|tab| &tab.endpoint == endpoint)
            .map(|tab| tab.load_generation)
    }

    /// Only those file labels that still exist are activated. Clicking on the “Root” row does not implicitly reopen or read back closed files.
    ///
    /// @author kongweiguang
    pub(crate) fn activate_open_file(
        &mut self,
        endpoint: FileEndpoint,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.tabs.iter().any(|tab| tab.endpoint == endpoint) {
            return false;
        }
        self.activate(endpoint, cx);
        true
    }

    /// Ctrl/Cmd+F only activates the search function for the currently active editor. If no target is found, the search remains active without changing the focus of the interface.
    ///
    /// @author kongweiguang
    pub(super) fn show_find_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.active_tab().is_some_and(|tab| tab.editor.is_some()) {
            return;
        }
        let opening = !self.search_panel_mode.is_visible();
        self.search_panel_mode = self.search_panel_mode.show_find();
        if opening {
            let query = self.current_search_query(cx);
            self.sync_search_query(query, cx);
        }
        self.find_input
            .update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    /// Ctrl/Cmd+H only activates the replacement toolbar for the currently loaded editor. If there is no target to replace, the focus will not be transferred to the hidden input field.
    ///
    /// @author kongweiguang
    pub(super) fn show_replace_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.active_tab().is_some_and(|tab| tab.editor.is_some()) {
            return;
        }
        let opening = !self.search_panel_mode.is_visible();
        self.search_panel_mode = self.search_panel_mode.show_replace();
        if opening {
            let query = self.current_search_query(cx);
            self.sync_search_query(query, cx);
        }
        self.replace_input
            .update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    /// When the search is disabled, the background query for generations becomes ineffective, and the scope is cleared. This prevents late results from being displayed again after the search is stopped.
    pub(super) fn close_search(&mut self, cx: &mut Context<Self>) {
        if !self.search_panel_mode.is_visible() {
            return;
        }
        self.search_panel_mode = self.search_panel_mode.close();
        self.clear_search_projection(cx);
        cx.notify();
    }

    /// The display status of the panel is used by the rendering sub-module to determine whether to show the search and replace controls or not.
    pub(super) fn search_visible(&self) -> bool {
        self.search_panel_mode.is_visible()
    }

    /// The option to replace input lines is only available during explicit expansion or using Ctrl/Cmd+H.
    pub(super) fn replace_visible(&self) -> bool {
        self.search_panel_mode.shows_replace()
    }

    /// Share the initialization of the gate for loading, permissions, and editors, to avoid inconsistencies between button states and processor decisions.
    pub(super) fn can_replace_active(&self) -> bool {
        self.active_tab()
            .is_some_and(|tab| can_replace(tab.loading, tab.is_readonly(), tab.editor.is_some()))
    }

    /// The replace button is only available when the data is fully loaded, writable, and there are valid matches available.
    pub(super) fn can_replace_match(&self) -> bool {
        self.can_replace_active()
            && self.search_error.is_none()
            && self.search_activity == SearchActivity::Idle
            && self.search_current_range.is_some()
            && self
                .search_results
                .as_ref()
                .is_some_and(|results| results.total_matches() > 0)
    }

    /// When waiting to confirm the action, use the shortcut key to intercept the main text. In other cases, use Shift+Insert to paste the content, while keeping the input method still active.
    ///
    /// @author kongweiguang
    pub(super) fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.keystroke.modifiers;
        let key = event.keystroke.key.to_ascii_lowercase();
        // The main focus trap cannot execute the text shortcut before mounting; it is confirmed that it only takes over Escape.
        if self.confirmation.is_some() {
            if key == "escape" {
                self.cancel_confirmation(cx);
            }
            cx.stop_propagation();
            return;
        }
        if is_shift_insert_paste(event) {
            let can_paste = self.active_tab().is_some_and(|tab| {
                !tab.loading
                    && !tab.is_readonly()
                    && tab.session.as_ref().is_some_and(|session| {
                        !matches!(
                            session.phase(),
                            EditorPhase::Conflict | EditorPhase::OutcomeUnknown
                        )
                    })
                    && tab.editor.is_some()
            });
            if can_paste {
                window.dispatch_action(Box::new(Paste), cx);
            }
            cx.stop_propagation();
        } else if modifiers.secondary(cx) {
            match key.as_str() {
                "s" => {
                    self.save_active(SaveResolution::CompareRevision, false, false, cx);
                    cx.stop_propagation();
                }
                "f" => {
                    self.show_find_search(window, cx);
                    cx.stop_propagation();
                }
                "h" => {
                    self.show_replace_search(window, cx);
                    cx.stop_propagation();
                }
                _ => {}
            }
        } else if key == "escape" && self.search_visible() {
            self.close_search(cx);
            cx.stop_propagation();
        }
    }

    /// After receiving the save options from the confirmation box, save the file according to the specified revision. Only after successful saving can we close the process and proceed with the overall exit mechanism.
    pub(super) fn confirm_save_and_close(
        &mut self,
        endpoint: FileEndpoint,
        quit: bool,
        cx: &mut Context<Self>,
    ) {
        if self.tabs.iter().any(|tab| {
            tab.endpoint == endpoint
                && tab
                    .session
                    .as_ref()
                    .is_some_and(|session| session.phase() == EditorPhase::Conflict)
        }) {
            self.confirmation = Some(EditorConfirmation::Overwrite {
                endpoint,
                close_after_success: true,
                quit_after_success: quit,
            });
            cx.notify();
            return;
        }
        self.confirmation = None;
        self.active_endpoint = Some(endpoint.clone());
        self.publish_workspace_projection_if_changed(cx);
        self.save_endpoint(endpoint, SaveResolution::CompareRevision, true, quit, cx);
    }

    /// Only the current revision can be discarded within the group. The actual text content will not be cleared in advance. Only after all conditions are met can the entire group be removed.
    ///
    /// @author kongweiguang
    pub(super) fn confirm_discard_and_close(
        &mut self,
        endpoint: FileEndpoint,
        quit: bool,
        cx: &mut Context<Self>,
    ) {
        self.confirmation = None;
        if self.approve_workspace_group_tab(&endpoint, true, cx) {
            cx.notify();
            return;
        }
        self.remove_tab(&endpoint, cx);
        if quit || self.quit_flow {
            self.advance_quit(cx);
        }
        cx.notify();
    }

    /// Overwriting while continuing to quit must be confirmed separately; the normal Save button is never treated as overwrite authorization.
    pub(super) fn confirm_overwrite(
        &mut self,
        endpoint: FileEndpoint,
        close_after_success: bool,
        quit_after_success: bool,
        cx: &mut Context<Self>,
    ) {
        self.confirmation = None;
        self.active_endpoint = Some(endpoint.clone());
        self.publish_workspace_projection_if_changed(cx);
        self.save_endpoint(
            endpoint,
            SaveResolution::OverwriteAfterConflict,
            close_after_success,
            quit_after_success,
            cx,
        );
    }

    /// Only when confirmed by the user, can the “read-back” operation be used to disable generation. Normal retries will not carry over this setting.
    pub(super) fn confirm_reload(
        &mut self,
        endpoint: FileEndpoint,
        continue_quit: bool,
        close_after_readback: bool,
        cx: &mut Context<Self>,
    ) {
        self.confirmation = None;
        if continue_quit {
            self.quit_flow = true;
        }
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.endpoint == endpoint) {
            if close_after_readback {
                tab.close_after_readback.arm();
            } else {
                tab.close_after_readback.clear();
            }
        }
        self.active_endpoint = Some(endpoint.clone());
        self.start_load(endpoint, close_after_readback, cx);
    }

    /// The overload confirmation only indicates the intentions that have not yet been completed in the current document. Any previous intentions that failed will not be restored after this operation.
    pub(super) fn request_reload(&mut self, endpoint: FileEndpoint, cx: &mut Context<Self>) {
        let close_after_readback = self
            .tabs
            .iter()
            .find(|tab| tab.endpoint == endpoint)
            .is_some_and(|tab| tab.close_after_readback.is_pending());
        self.confirmation = Some(EditorConfirmation::Reload {
            endpoint,
            continue_quit: self.quit_flow,
            close_after_readback,
        });
        cx.notify();
    }

    /// The tag menu reload only submits requests to the existing confirmed streams. Explicit
    /// generations are used to reject late right-click actions from the internal editor tab. None
    /// is only available for Root-verified persistent WorkspaceFile targets; unknown writes are not
    /// automatically saved or retried. Any pending saves of any tags may request
    /// cancellation/overwrite confirmation in the receipt, and new reloads cannot occupy the same
    /// confirmation slot. Only tags with a clean buffer and a Ready baseline can skip the “discard
    /// modification” confirmation; otherwise, the existing confirmation is retained.
    ///
    /// @author kongweiguang
    pub(crate) fn request_user_reload(
        &mut self,
        endpoint: FileEndpoint,
        expected_generation: Option<u64>,
        cx: &mut Context<Self>,
    ) -> bool {
        let tab_state = self
            .tabs
            .iter()
            .find(|tab| tab.endpoint == endpoint)
            .map(|tab| {
                (
                    tab.load_generation,
                    tab.loading,
                    tab.dirty,
                    tab.editor.is_some(),
                    tab.session.as_ref().map(|session| session.phase()),
                    tab.close_after_readback.is_pending(),
                )
            });
        let Some((generation, tab_loading, tab_dirty, has_editor, phase, close_readback_pending)) =
            tab_state
        else {
            self.status = Some(EditorStatus::Message(
                crate::locale::text(
                    "文件标签已关闭；请重新打开后重试。",
                    "The file tab is closed. Reopen it and try again.",
                )
                .to_string(),
            ));
            cx.notify();
            return false;
        };
        if expected_generation
            .is_some_and(|expected| !editor_tab_generation_matches(Some(generation), expected))
        {
            self.status = Some(EditorStatus::Message(
                crate::locale::text(
                    "文件标签已重新读取或重开；请从当前标签重试。",
                    "The file tab was reloaded or reopened. Retry from the current tab.",
                )
                .to_string(),
            ));
            cx.notify();
            return false;
        }
        if !user_reload_request_is_available(
            self.confirmation.is_some(),
            self.pending_workspace_close.is_some()
                || self.pending_workspace_group_close.is_some()
                || self.quit_flow,
            tab_loading,
            self.tabs
                .iter()
                .map(|tab| tab.session.as_ref().map(|session| session.phase())),
        ) {
            self.status = Some(EditorStatus::Message(
                crate::locale::text(
                    "编辑器正忙或已有确认未完成；请先完成当前操作。",
                    "The editor is busy or another confirmation is pending. Finish it first.",
                )
                .to_string(),
            ));
            cx.notify();
            return false;
        }
        if clean_tab_can_reload_without_confirmation(
            phase,
            tab_dirty,
            has_editor,
            tab_loading,
            close_readback_pending,
        ) {
            // The read-back execution path after reuse confirmation; the previous generations and all owners/pending guards remain valid.
            self.confirm_reload(endpoint, false, false, cx);
        } else {
            // Session that are dirty, conflicting, unknown, or incomplete should be explicitly confirmed by the original mode. They will not be written to the database, nor will they be retried automatically.
            self.request_reload(endpoint, cx);
        }
        true
    }

    /// Only the endpoint path of the files from the generation when the menu was opened is copied. This prevents issues where actions performed after reopening the same path may mistakenly target the new files.
    ///
    /// @author kongweiguang
    pub(super) fn copy_file_path_for_generation(
        &mut self,
        endpoint: FileEndpoint,
        generation: u64,
        cx: &mut Context<Self>,
    ) -> bool {
        let current_generation = self
            .tabs
            .iter()
            .find(|tab| tab.endpoint == endpoint)
            .map(|tab| tab.load_generation);
        if !editor_tab_generation_matches(current_generation, generation) {
            self.status = Some(EditorStatus::Message(
                crate::locale::text(
                    "文件标签已变化；请从当前标签重新打开菜单。",
                    "The file tab changed. Reopen the menu on the current tab.",
                )
                .to_string(),
            ));
            cx.notify();
            return false;
        }
        let Some(path) = editor_file_full_path(&endpoint) else {
            self.status = Some(EditorStatus::Message(
                crate::locale::text(
                    "此本地路径无法无损转换为剪贴板文本。",
                    "This local path cannot be represented losslessly as clipboard text.",
                )
                .to_string(),
            ));
            cx.notify();
            return false;
        };
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(path));
        self.status = Some(EditorStatus::Message(
            crate::locale::text("已复制文件完整路径。", "Copied the full file path.").to_string(),
        ));
        cx.notify();
        true
    }

    /// When canceling the confirmation, the corresponding read-back intent will be cleared, and only the Root close owner of the same endpoint/generation will be terminated.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_confirmation(&mut self, cx: &mut Context<Self>) {
        self.cancel_workspace_group_close(cx);
        let cancelled_readback_close = match self.confirmation.as_ref() {
            Some(EditorConfirmation::Reload {
                endpoint,
                close_after_readback: true,
                ..
            }) => Some(endpoint.clone()),
            _ => None,
        };
        let cancelled_quit = self.quit_flow
            || matches!(
                self.confirmation,
                Some(EditorConfirmation::Quit(_))
                    | Some(EditorConfirmation::Overwrite {
                        quit_after_success: true,
                        ..
                    })
            );
        if cancelled_quit {
            self.quit_flow = false;
            cx.emit(FileEditorWorkspaceEvent::QuitCancelled);
        }
        if let Some(endpoint) = cancelled_readback_close
            && let Some(tab) = self.tabs.iter_mut().find(|tab| tab.endpoint == endpoint)
        {
            tab.close_after_readback.clear();
        }
        let cancelled_workspace_close =
            self.pending_workspace_close
                .as_ref()
                .is_some_and(|pending_close| {
                    self.confirmation.as_ref().is_some_and(|confirmation| {
                        confirmation_endpoint(confirmation) == &pending_close.endpoint
                    })
                });
        if cancelled_workspace_close
            && let Some(pending_close) = self.pending_workspace_close.as_ref()
        {
            let endpoint = pending_close.endpoint.clone();
            let generation = pending_close.load_generation;
            self.resolve_workspace_close(&endpoint, generation, false, cx);
        }
        self.confirmation = None;
        cx.notify();
    }

    /// After a conflict occurs, it’s necessary to display a confirmation message indicating that the remote content will be replaced.
    pub(super) fn request_overwrite(&mut self, endpoint: FileEndpoint, cx: &mut Context<Self>) {
        self.confirmation = Some(EditorConfirmation::Overwrite {
            endpoint,
            close_after_success: false,
            quit_after_success: false,
        });
        cx.notify();
    }
}

/// Only the Shift+Insert combination is handled by this interface. Combinations involving AltGr/IME or other modifier keys are still processed by GPUI’s default mechanisms.
///
/// @author kongweiguang
fn is_shift_insert_paste(event: &KeyDownEvent) -> bool {
    let modifiers = event.keystroke.modifiers;
    !event.prefer_character_input
        && event.keystroke.key.eq_ignore_ascii_case("insert")
        && modifiers.shift
        && !modifiers.control
        && !modifiers.alt
        && !modifiers.platform
        && !modifiers.function
}

#[cfg(test)]
#[path = "../../../tests/unit/editor_shift_insert.rs"]
mod shift_insert_tests;

impl EventEmitter<FileEditorWorkspaceEvent> for FileEditorWorkspace {}

/// File system permissions and the read-only intention of the workspace can only intersect with each other. This helps to prevent the workspace permissions from relaxing the restrictions imposed by the provider.
pub(super) fn effective_readonly(file_readonly: bool, workspace_readonly: bool) -> bool {
    file_readonly || workspace_readonly
}

/// The text can be replaced only if the reading process is complete, the text is editable, and the GPUI editor is active.
pub(super) fn can_replace(loading: bool, readonly: bool, has_editor: bool) -> bool {
    !loading && !readonly && has_editor
}

/// Only the target path is displayed, while the connection configuration and credentials are kept secret. The container’s file shows the product name during runtime.
///
/// @author kongweiguang
pub(super) fn endpoint_label(endpoint: &FileEndpoint) -> String {
    match endpoint {
        FileEndpoint::Local { path } => format!(
            "{} · {}",
            crate::locale::text("本机", "Local"),
            path.display()
        ),
        FileEndpoint::Remote { path, .. } => format!("SSH · {}", path.as_str()),
        FileEndpoint::Container {
            runtime,
            container_id,
            path,
            ..
        } => format!(
            "{} · {container_id} · {}",
            container_runtime_label(*runtime),
            path.as_str()
        ),
    }
}

/// Map the container runtime enumeration values to product names, so that the editor’s descriptions do not depend on the debugging format.
///
/// @author kongweiguang
pub(super) fn container_runtime_label(runtime: ContainerRuntime) -> String {
    match runtime {
        ContainerRuntime::Docker => crate::locale::text("Docker", "Docker").to_string(),
        ContainerRuntime::Podman => crate::locale::text("Podman", "Podman").to_string(),
    }
}

/// It is recommended to use the file name as the tag title to avoid long local or remote absolute paths taking up space in the workspace.
pub(super) fn endpoint_title(endpoint: &FileEndpoint) -> String {
    let name = match endpoint {
        FileEndpoint::Local { path } => path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned()),
        FileEndpoint::Remote { path, .. } | FileEndpoint::Container { path, .. } => path
            .as_str()
            .rsplit('/')
            .find(|part| !part.is_empty())
            .map(str::to_owned),
    };
    name.unwrap_or_else(|| endpoint_label(endpoint))
}

/// Map the rejection of domain migration to a concise feedback message. Do not display any text related to Rust Debug or the underlying protocol details to the user.
pub(super) fn transition_message(error: EditorTransitionError) -> String {
    match error {
        EditorTransitionError::ReadOnly => crate::locale::text(
            "此文件为只读或内容不完整，不能保存",
            "This file is read-only or incomplete and cannot be saved.",
        )
        .to_string(),
        EditorTransitionError::ContentTooLarge => crate::locale::text(
            "文件超过 10 MiB 编辑上限，请使用其他工具修改",
            "The file exceeds the 10 MiB editing limit. Use another tool to modify it.",
        )
        .to_string(),
        EditorTransitionError::SaveInProgress => crate::locale::text(
            "文件正在保存，请等待完成",
            "This file is being saved. Wait for the save to finish.",
        )
        .to_string(),
        EditorTransitionError::NothingToSave => crate::locale::text(
            "文件没有未保存的修改",
            "There are no unsaved changes to save.",
        )
        .to_string(),
        EditorTransitionError::ConflictResolutionRequired => crate::locale::text(
            "文件已发生变化，请重载或确认覆盖",
            "The file has changed. Reload it or explicitly confirm an overwrite.",
        )
        .to_string(),
        EditorTransitionError::OutcomeUnknownRequiresReload => crate::locale::text(
            "上次保存结果尚未确认，请重新读取文件后再继续",
            "The previous save result is unknown. Reload the file before continuing.",
        )
        .to_string(),
        EditorTransitionError::OverwriteRequiresConflict => crate::locale::text(
            "只有 revision 冲突后才能显式覆盖",
            "Explicit overwrite is available only after a revision conflict.",
        )
        .to_string(),
        EditorTransitionError::MissingPendingSave => crate::locale::text(
            "保存结果与当前文件状态不匹配，请重新加载",
            "The save result does not match the current file state. Reload the file.",
        )
        .to_string(),
        EditorTransitionError::ReloadWhileSaving => crate::locale::text(
            "保存完成前不能重新加载文件",
            "Wait for the save to finish before reloading this file.",
        )
        .to_string(),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/editor_workspace_access.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/editor_workspace_close_readback.rs"]
mod readback_close_tests;

#[cfg(test)]
#[path = "../../../tests/unit/editor_search_panel.rs"]
mod search_panel_tests;

#[cfg(test)]
#[path = "../../../tests/unit/editor_workspace_projection.rs"]
mod projection_tests;

/// Return to the confirmation dialog box to specify the file to be used. Closing the event window will allow the expired dialog boxes to be cleared after the tab is removed.
///
/// @author kongweiguang
pub(super) fn confirmation_endpoint(confirmation: &EditorConfirmation) -> &FileEndpoint {
    match confirmation {
        EditorConfirmation::Close(endpoint)
        | EditorConfirmation::Quit(endpoint)
        | EditorConfirmation::Reload { endpoint, .. } => endpoint,
        EditorConfirmation::Overwrite { endpoint, .. } => endpoint,
    }
}

/// Right-clicking to reload only confirms the operation; it cannot overwrite other confirmations, saves, readbacks, or unfinished loads.
///
/// @author kongweiguang
fn user_reload_request_is_available(
    confirmation_pending: bool,
    close_or_quit_pending: bool,
    tab_loading: bool,
    tab_phases: impl IntoIterator<Item = Option<EditorPhase>>,
) -> bool {
    !confirmation_pending
        && !close_or_quit_pending
        && !tab_loading
        && !tab_phases
            .into_iter()
            .any(|phase| phase == Some(EditorPhase::Saving))
}

/// Only those Ready tags that have no editing buffers, are not loaded, and have no pending readbacks can be discarded without confirmation. The “phase” itself does not indicate whether the tag is “clean” or not.
///
/// @author kongweiguang
fn clean_tab_can_reload_without_confirmation(
    phase: Option<EditorPhase>,
    dirty: bool,
    has_editor: bool,
    loading: bool,
    close_readback_pending: bool,
) -> bool {
    phase == Some(EditorPhase::Ready) && !dirty && has_editor && !loading && !close_readback_pending
}

/// It only accepts the same generation of data that is captured when the right-click button is used. This prevents late menu actions due to reopening of tags in the same path, which could affect new documents.
///
/// @author kongweiguang
fn editor_tab_generation_matches(current_generation: Option<u64>, requested: u64) -> bool {
    current_generation == Some(requested)
}

/// Local paths that do not use UTF-8 are not allowed for lossless copying. Only the actual file paths in the endpoint are copied between the remote side and the container.
///
/// @author kongweiguang
fn editor_file_full_path(endpoint: &FileEndpoint) -> Option<String> {
    match endpoint {
        FileEndpoint::Local { path } => path.to_str().map(str::to_owned),
        FileEndpoint::Remote { path, .. } | FileEndpoint::Container { path, .. } => {
            Some(path.as_str().to_owned())
        }
    }
}

/// Only the tag snapshots displayed in the Files panel are compared, ensuring that version numbers themselves do not cause duplicate projection events.
///
/// @author kongweiguang
fn workspace_projection_content_changed(
    previous: &EditorWorkspaceProjection,
    current: &EditorWorkspaceProjection,
) -> bool {
    previous.tabs != current.tabs || previous.active_endpoint != current.active_endpoint
}

/// When quit preempts a close confirmation, report not-closed for the original owner rather than the current confirmation file; consume once without claiming the document was closed.
/// The original endpoint and read generation still pass shared receipt validation, so `Quit(A)` overwriting `Close(B)` does not lose B's operation identity.
///
/// @author kongweiguang
fn take_workspace_close_cancellation(
    pending_close: &mut Option<PendingWorkspaceClose>,
) -> Option<FileEditorWorkspaceEvent> {
    let owner = pending_close.as_ref()?;
    let endpoint = owner.endpoint.clone();
    let generation = owner.load_generation;
    take_workspace_close_resolution(pending_close, &endpoint, generation, false)
}

/// Only the receipt that matches exactly with the endpoint/generation is consumed. Late events will not trigger a new closure intention.
fn take_workspace_close_resolution(
    pending_close: &mut Option<PendingWorkspaceClose>,
    endpoint: &FileEndpoint,
    generation: Option<u64>,
    closed: bool,
) -> Option<FileEditorWorkspaceEvent> {
    let event = pending_close
        .as_ref()?
        .resolution(endpoint, generation, closed)?;
    *pending_close = None;
    Some(event)
}

#[cfg(test)]
#[path = "../../../tests/unit/editor_workspace_navigation.rs"]
mod workspace_navigation_tests;
