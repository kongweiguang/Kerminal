//! Create a unified blank draft baseline for new segments, reset the regression of uncategory segments, and delete the dirty drafts.
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc, sync::Arc};

use async_trait::async_trait;
use gpui_kit::{AppContext as _, TestAppContext};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor,
    commands::VersionedCommandDefinition,
    sessions::{
        CreateSessionRequest, PlainTextSnapshot, PlainTextSnapshotRequest, RenderSnapshot,
        RenderSnapshotRequest, ScrollRequest, SessionFilter, SessionRuntimeMetadata,
        SessionService, SessionSubscription, ShellCommandOutcome, ShellCommandRequest,
        TerminalCommandContext, TerminalInputEvent, TerminalPalette, TerminalSearchRequest,
        TerminalSearchResult, TerminalSelection, UiCommandLineRequest, UiSessionBinding,
    },
};
use kerminal_domain::{
    commands::{
        SnippetContextBinding, SnippetContextBindingKind, SnippetDefaultAction, SnippetDefinition,
        SnippetRisk, SnippetScope,
    },
    identity::SessionId,
    preferences::ConfigRevision,
    sessions::{SessionInfo, TerminalSize},
};
use tokio::runtime::Builder;
use tokio_util::sync::CancellationToken;

use super::{SnippetDraftSnapshot, snippet_definition_draft_matches_saved};
use crate::features::commands::{CommandsSection, CommandsView, SnippetDraftValues};
use crate::root_commands_service;

/// Create a form snapshot using fields that are consistent with those used in the wide workbench and compact right rail, as well as the install_new_snippet.
///
/// @author kongweiguang
fn blank_snapshot(is_new: bool) -> SnippetDraftSnapshot {
    SnippetDraftSnapshot {
        title: String::new(),
        command: String::new(),
        description: String::new(),
        tags: String::new(),
        category: String::new(),
        sort_order: if is_new { "0" } else { "" }.to_owned(),
        scope: SnippetScope::Any,
        risk: SnippetRisk::Unknown,
        default_action: SnippetDefaultAction::Insert,
        variable_count: 0,
        context_bindings: if is_new {
            vec![(
                SnippetContextBinding {
                    kind: SnippetContextBindingKind::Global,
                    target_id: None,
                },
                String::new(),
            )]
        } else {
            Vec::new()
        },
    }
}

/// When the reset-empty form is opened or deleted for the first time, it matches the default form
/// created by clicking "New". The migration between the right rail and the central workspace does
/// not disrupt the newly created blank baseline.
///
/// @author kongweiguang
#[test]
fn empty_catalog_and_new_snippet_defaults_match_clean_baseline() {
    assert!(blank_snapshot(false).matches_empty_baseline(false));
    assert!(blank_snapshot(true).matches_empty_baseline(true));
    assert!(!blank_snapshot(false).matches_empty_baseline(true));
    assert!(!blank_snapshot(true).matches_empty_baseline(false));
}

/// Whether it’s content, metadata, or invalidly sorted inputs, all of them deviate from the default baseline. As a result, they will still be protected by the original “dirty” validation mechanism.
///
/// @author kongweiguang
#[test]
fn edited_or_invalid_new_snippet_fields_leave_clean_baseline() {
    let mut edited = blank_snapshot(true);
    edited.command = "echo ready".to_owned();
    assert!(!edited.matches_empty_baseline(true));

    let mut edited_metadata = blank_snapshot(true);
    edited_metadata.category = "operations".to_owned();
    assert!(!edited_metadata.matches_empty_baseline(true));

    let mut edited_risk = blank_snapshot(true);
    edited_risk.risk = SnippetRisk::Change;
    assert!(!edited_risk.matches_empty_baseline(true));

    let mut edited_sort_order = blank_snapshot(true);
    edited_sort_order.sort_order = "11".to_owned();
    assert!(!edited_sort_order.matches_empty_baseline(true));

    let mut invalid_sort_order = blank_snapshot(false);
    invalid_sort_order.sort_order = "later".to_owned();
    assert!(!invalid_sort_order.matches_empty_baseline(false));
}

/// For user segments that have been saved without a `category`, the categorized output should be an
/// empty string (normalized as `None`). It is important to avoid misclassifying clean manuscripts
/// due to forced assignment of `"custom"`.
///
/// @author kongweiguang
#[test]
fn saved_snippet_without_category_stays_clean_when_category_field_is_empty() {
    let saved = SnippetDefinition {
        id: "user-no-category".to_owned(),
        title: "Check disk".to_owned(),
        command: "df -h".to_owned(),
        description: None,
        tags: Vec::new(),
        sort_order: 0,
        scope: SnippetScope::Any,
        category: None,
        risk: SnippetRisk::Inspect,
        default_action: SnippetDefaultAction::Insert,
        variables: Vec::new(),
        context_bindings: Vec::new(),
        derived_from: None,
    };
    let clean_draft = SnippetDraftValues {
        title: saved.title.clone(),
        command: saved.command.clone(),
        description: None,
        tags: Vec::new(),
        sort_order: 0,
        scope: SnippetScope::Any,
        category: None,
        risk: SnippetRisk::Inspect,
        default_action: SnippetDefaultAction::Insert,
        variables: Vec::new(),
        context_bindings: Vec::new(),
    };
    assert!(snippet_definition_draft_matches_saved(&saved, &clean_draft));

    let corrupted_draft = SnippetDraftValues {
        category: Some("custom".to_owned()),
        ..clean_draft
    };
    assert!(!snippet_definition_draft_matches_saved(
        &saved,
        &corrupted_draft
    ));
}

/// Only the empty session ports required by the CommandsView combination are satisfied; no terminal capabilities are forged.
///
/// @author kongweiguang
struct EmptySnippetSessionService;

#[async_trait]
impl SessionService for EmptySnippetSessionService {
    async fn create(&self, _request: CreateSessionRequest) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("test session create"))
    }

    async fn create_cancellable(
        &self,
        _request: CreateSessionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test session create cancelled"));
        }
        Err(AppError::unsupported("test session create"))
    }

    async fn list(&self, _filter: SessionFilter) -> AppResult<Vec<SessionInfo>> {
        Ok(Vec::new())
    }

    async fn runtime_metadata(&self, _session_id: SessionId) -> AppResult<SessionRuntimeMetadata> {
        Err(AppError::unsupported("test runtime metadata"))
    }

    async fn write(&self, _session_id: SessionId, _bytes: Vec<u8>) -> AppResult<()> {
        Err(AppError::unsupported("test terminal write"))
    }

    async fn write_input(
        &self,
        _session_id: SessionId,
        _event: TerminalInputEvent,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test terminal input event"))
    }

    async fn submit_ui_command_line(
        &self,
        _request: UiCommandLineRequest,
    ) -> AppResult<TerminalCommandContext> {
        Err(AppError::unsupported("test UI command line"))
    }

    async fn resize(&self, _session_id: SessionId, _size: TerminalSize) -> AppResult<()> {
        Err(AppError::unsupported("test terminal resize"))
    }

    async fn set_palette(
        &self,
        _session_id: SessionId,
        _palette: TerminalPalette,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test palette"))
    }

    async fn set_scrollback_limit(
        &self,
        _session_id: SessionId,
        _lines: usize,
    ) -> AppResult<usize> {
        Err(AppError::unsupported("test scrollback limit"))
    }

    async fn render_snapshot(
        &self,
        _session_id: SessionId,
        _request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        Err(AppError::unsupported("test render snapshot"))
    }

    async fn plaintext_snapshot(
        &self,
        _session_id: SessionId,
        _request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot> {
        Err(AppError::unsupported("test plaintext snapshot"))
    }

    async fn scroll(&self, _session_id: SessionId, _request: ScrollRequest) -> AppResult<()> {
        Err(AppError::unsupported("test scroll"))
    }

    async fn scroll_ui(
        &self,
        _binding: UiSessionBinding,
        _request: ScrollRequest,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test UI scroll"))
    }

    async fn set_selection(
        &self,
        _session_id: SessionId,
        _selection: Option<TerminalSelection>,
    ) -> AppResult<()> {
        Err(AppError::unsupported("test selection"))
    }

    async fn selected_text(&self, _session_id: SessionId) -> AppResult<Option<String>> {
        Ok(None)
    }

    async fn search(
        &self,
        _session_id: SessionId,
        _request: TerminalSearchRequest,
    ) -> AppResult<TerminalSearchResult> {
        Err(AppError::unsupported("test search"))
    }

    async fn reconnect_cancellable(
        &self,
        _session_id: SessionId,
        cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test reconnect cancelled"));
        }
        Err(AppError::unsupported("test reconnect"))
    }

    async fn close(&self, _session_id: SessionId) -> AppResult<()> {
        Err(AppError::not_found("session not found"))
    }

    async fn close_until(
        &self,
        session_id: SessionId,
        _deadline: tokio::time::Instant,
    ) -> AppResult<()> {
        self.close(session_id).await
    }

    async fn close_all(&self) -> AppResult<()> {
        Ok(())
    }

    async fn subscribe(&self, _session_id: SessionId) -> AppResult<SessionSubscription> {
        Err(AppError::unsupported("test subscribe"))
    }

    async fn execute_shell_command(
        &self,
        _request: ShellCommandRequest,
        cancellation: CancellationToken,
    ) -> AppResult<ShellCommandOutcome> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test shell command cancelled"));
        }
        Err(AppError::unsupported("test shell command"))
    }
}

/// Real CommandsView Regression: 1) No `category` user segments should be loaded without proper
/// validation to avoid errors in dirty drafts; 2) New blank segments should be moved between the
/// compact right rail and the wide workspace without damaging the clean baseline; 3) After deleting
/// convergent calls involving `reset_snippet_editor_draft`, close the popover and clear all input
/// drafts.
///
/// @author kongweiguang
#[gpui_kit::test]
fn commands_view_no_category_host_migration_and_delete_reset_stay_clean(app: &mut TestAppContext) {
    app.update(gpui_kit::init);
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    let (commands, _) = root_commands_service::empty_commands_service_with_calls(Arc::new(
        EmptySnippetSessionService,
    ));
    let commands = Arc::new(commands);

    let mounted = Rc::new(RefCell::new(None));
    let mounted_view = mounted.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let view = cx.new(|cx| CommandsView::new(commands, executor, window, cx));
        *mounted_view.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let view = mounted
        .borrow_mut()
        .take()
        .expect("CommandsView window fixture mounted");

    let saved_without_category = VersionedCommandDefinition {
        definition: SnippetDefinition {
            id: "user-no-category".to_owned(),
            title: "Check disk".to_owned(),
            command: "df -h".to_owned(),
            description: None,
            tags: Vec::new(),
            sort_order: 0,
            scope: SnippetScope::Any,
            category: None,
            risk: SnippetRisk::Inspect,
            default_action: SnippetDefaultAction::Insert,
            variables: Vec::new(),
            context_bindings: Vec::new(),
            derived_from: None,
        },
        revision: Some(ConfigRevision::from_sha256("rev-1".to_owned())),
    };

    visual.update(|window, app| {
        view.update(app, |view, cx| {
            // P0-3a: No user segments of category P0-3a should be marked as "custom" or incorrectly identified as "dirty".
            view.set_compact_layout(true, window, cx);
            view.install_snippet(saved_without_category, window, cx);
            assert!(
                view.snippet_category.read(cx).value().is_empty(),
                "category None must stay empty in editor input"
            );
            assert!(
                !view.snippet_draft_is_dirty(cx),
                "opening a saved snippet without category must not mark draft dirty"
            );

            // P0-2: Simulate the editing process, then proceed to confirmation of deletion. After deletion, it is necessary to turn off the popover and clear all draft inputs.
            view.compact_detail = Some(CommandsSection::Snippets);
            view.set_snippet_editor_open(true, cx);
            view.snippet_title
                .update(cx, |input, cx| input.set_value("Edited title", window, cx));
            view.snippet_command
                .update(cx, |input, cx| input.set_value("ls -la", window, cx));
            view.confirm_snippet_delete = true;
            assert!(view.snippet_draft_is_dirty(cx));

            view.reset_snippet_editor_draft(window, cx);
            assert!(!view.snippet_editor_open());
            assert!(view.selected_snippet.is_none());
            assert!(!view.confirm_snippet_delete);
            assert!(view.compact_detail.is_none());
            assert!(view.snippet_title.read(cx).value().is_empty());
            assert!(view.snippet_command.read(cx).text().to_string().is_empty());
            assert!(view.snippet_category.read(cx).value().is_empty());
            assert!(
                !view.snippet_draft_is_dirty(cx),
                "reset_snippet_editor_draft must return form to clean empty baseline"
            );

            // P0-3b: After creating a new empty segment in the compact state, it should be migrated to the wide state. It is not allowed to destroy the empty segment during this process.
            view.install_new_snippet(None, window, cx);
            assert!(!view.snippet_draft_is_dirty(cx));
            view.set_compact_layout(false, window, cx);
            assert!(
                !view.snippet_draft_is_dirty(cx),
                "migrating host layout must keep blank new snippet clean"
            );
        });
    });
}
