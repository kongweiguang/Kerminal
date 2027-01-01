//! These commands are intended only for isolation verification purposes. They involve accessing the production directory, Fill function, and Run path.
//!
//! @author kongweiguang

use std::future::Future;

use gpui_kit::{App, Context, Focusable as _, Window};
use kerminal_application::commands::SnippetCatalogSection;
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::commands::{SnippetCatalogOrigin, SnippetPreferenceKey};

use super::{CommandsSection, CommandsView, snippet_transfer_ui::SnippetImportPhase};

const CANCELLED_RUN_SNIPPET_ID: &str = "snippet.builtin.core.find_large_files";
const PING_SNIPPET_ID: &str = "snippet.builtin.core.ping_host";

impl CommandsView {
    /// It is designed only for native acceptance to read the layout of the current entity and the actual search focus, without changing the user's view state.
    ///
    /// @author kongweiguang
    pub(crate) fn plugin_acceptance_layout_and_focus(
        &self,
        window: &Window,
        cx: &App,
    ) -> (bool, bool) {
        (
            self.compact_layout,
            self.snippet_query
                .read(cx)
                .focus_handle(cx)
                .is_focused(window),
        )
    }

    /// The native acceptance only reads the preview stage from the exact source, and does not assume that the selected items have been successfully loaded or canceled.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_snippet_preview_phase(
        &self,
        binding: &UiSessionBinding,
        snippet_id: &str,
    ) -> Result<&'static str, String> {
        if self.ui_session_binding.as_ref() != Some(binding) {
            return Err("片段预览的 fixture 绑定已变化".to_owned());
        }
        let key = SnippetPreferenceKey {
            origin: SnippetCatalogOrigin::Builtin,
            snippet_id: snippet_id.to_owned(),
        };
        use super::snippet_browser::SnippetInlinePreview;
        match &self.snippet_inline_preview {
            SnippetInlinePreview::Loading(current) if current == &key => {
                if self.status.is_some() {
                    return Err("详情加载不应插入全局状态提示".to_owned());
                }
                Ok("loading")
            }
            SnippetInlinePreview::Ready(current) if current == &key => Ok("ready"),
            SnippetInlinePreview::Failed {
                key: current,
                message,
            } if current == &key => Err(message.clone()),
            _ => Ok("collapsed"),
        }
    }

    /// After the acceptance process is completed, the directory can be restored through the production query and classification interfaces. Any remaining test results should not be retained in the screenshots for the next topic.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_restore_snippet_catalog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_snippet_query(String::new(), window, cx);
        self.select_snippet_catalog_section(SnippetCatalogSection::Common, window, cx);
    }

    /// After verifying that the imported samples match those in the isolated database, only one confirmation process for the existing production data and one batch submission process will be triggered.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_confirm_snippet_import(
        &mut self,
        expected_file_name: &str,
        expected_title: &str,
        expected_command: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.snippet_transfer_busy {
            return Err("片段导入仍有在途操作，不能重复提交验收样本".to_owned());
        }
        let Some(review) = self.snippet_import_review.as_ref() else {
            return Err("片段导入预览已关闭，拒绝提交过期样本".to_owned());
        };
        if review.file_name != expected_file_name
            || review.phase != SnippetImportPhase::Reviewing
            || !review.issues.is_empty()
            || review.candidates.len() != 1
            || review.selected_count() != 1
        {
            return Err("片段导入预览与隔离验收条件不一致".to_owned());
        }
        let candidate = &review.candidates[0];
        if candidate.title != expected_title
            || candidate.command != expected_command
            || !candidate.selected
        {
            return Err("片段导入候选与隔离验收样本不一致".to_owned());
        }
        self.confirm_snippet_import(cx);
        if !self.snippet_transfer_busy {
            return Err("生产片段导入确认没有启动批次提交".to_owned());
        }
        Ok(())
    }

    /// The UI can be refreshed only after the mining queries related to the original fixture panel are completed, and after the import preview has been cleared.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_snippet_import_page_ready(
        &self,
        binding: &UiSessionBinding,
        expected_file_name: &str,
        cx: &gpui_kit::App,
    ) -> Result<bool, String> {
        if self.ui_session_binding.as_ref() != Some(binding) {
            return Ok(false);
        }
        if self.snippet_transfer_busy {
            return Ok(false);
        }
        if let Some(review) = self.snippet_import_review.as_ref() {
            if review.file_name != expected_file_name {
                return Err("片段导入验收期间出现了其它文件预览".to_owned());
            }
            if matches!(
                review.phase,
                SnippetImportPhase::NotCommitted | SnippetImportPhase::OutcomeUnknown
            ) {
                return Err(review
                    .status
                    .clone()
                    .unwrap_or_else(|| "片段导入没有完成提交".to_owned()));
            }
            return Ok(false);
        }
        Ok(self.snippet_catalog_section == SnippetCatalogSection::Mine
            && self.right_rail_acceptance_snippet_directory_ready(binding, cx))
    }

    /// Export the actual user directories using CommandsService. Ensure that all inputs are properly processed, and avoid capturing any view references. Verify that the unique titles match those of the original commands.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_read_imported_snippet(
        &self,
        expected_title: String,
        expected_command: String,
    ) -> impl Future<Output = Result<bool, String>> + 'static + use<> {
        let commands = self.commands.clone();
        let executor = self.executor.clone();
        async move {
            match executor
                .run(move |_| async move { commands.export_user_snippets().await })
                .await
            {
                Ok(source) => {
                    let document = serde_json::from_str::<serde_json::Value>(&source)
                        .map_err(|_| "片段存储导出回读格式无效".to_owned())?;
                    let matches = document
                        .get("snippets")
                        .and_then(serde_json::Value::as_array)
                        .map(|snippets| {
                            snippets
                                .iter()
                                .filter(|snippet| {
                                    snippet.get("title").and_then(serde_json::Value::as_str)
                                        == Some(expected_title.as_str())
                                        && snippet
                                            .get("command")
                                            .and_then(serde_json::Value::as_str)
                                            == Some(expected_command.as_str())
                                })
                                .count()
                                == 1
                        })
                        .unwrap_or(false);
                    Ok(matches)
                }
                Err(error) => Err(error.public_message().to_owned()),
            }
        }
    }

    /// Limit the test targets to the current fixture panel, and use the production library to load the specified built-in segments.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_prepare_snippet_catalog(
        &mut self,
        binding: &UiSessionBinding,
        snippet_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        if self.ui_session_binding.as_ref() != Some(binding) {
            return Err("Commands 当前终端绑定与 fixture pane 不一致".to_owned());
        }
        self.select_snippets(cx);
        if self.section != CommandsSection::Snippets {
            return Err("Commands 仍处于未关闭的片段编辑状态".to_owned());
        }
        self.select_snippet_catalog_section(SnippetCatalogSection::Library, window, cx);
        self.set_snippet_query(snippet_id.to_owned(), window, cx);
        Ok(true)
    }

    /// The directory must contain the production pages that have been successfully loaded under the current fixture binding, and these pages must precisely include the specified built-in elements.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_snippet_catalog_ready(
        &self,
        binding: &UiSessionBinding,
        snippet_id: &str,
        cx: &gpui_kit::App,
    ) -> bool {
        self.right_rail_acceptance_snippet_directory_ready(binding, cx)
            && self
                .snippet_page_items
                .iter()
                .any(|item| item.origin == SnippetCatalogOrigin::Builtin && item.id == snippet_id)
    }

    /// Only proceeds to read the actual details after the precise directory entries are ready, to avoid any attempts at falsifying segment definitions or revisions during the acceptance process.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_open_snippet(
        &mut self,
        binding: &UiSessionBinding,
        snippet_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        if self.ui_session_binding.as_ref() != Some(binding) {
            return Err("Commands 当前终端绑定与 fixture pane 不一致".to_owned());
        }
        if !self.right_rail_acceptance_snippet_catalog_ready(binding, snippet_id, cx) {
            return Ok(false);
        }
        self.open_snippet_key(
            SnippetPreferenceKey {
                origin: SnippetCatalogOrigin::Builtin,
                snippet_id: snippet_id.to_owned(),
            },
            window,
            cx,
        );
        Ok(true)
    }

    /// All details are ready. Now, please select the source, directory items, and pane generation. No other operations can be performed for targets that have delayed responses.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_snippet_ready(
        &self,
        binding: &UiSessionBinding,
        snippet_id: &str,
        cx: &gpui_kit::App,
    ) -> bool {
        let key = SnippetPreferenceKey {
            origin: SnippetCatalogOrigin::Builtin,
            snippet_id: snippet_id.to_owned(),
        };
        self.ui_session_binding.as_ref() == Some(binding)
            && self.right_rail_acceptance_snippet_catalog_ready(binding, snippet_id, cx)
            && self.selected_snippet_matches_key(&key)
    }

    /// Only those variables that are not sensitive or have already been loaded can be declared for the current fixture segments. Production interpolation and validation processes remain unchanged.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_set_snippet_variable(
        &mut self,
        binding: &UiSessionBinding,
        snippet_id: &str,
        variable_name: &str,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        if !self.right_rail_acceptance_snippet_ready(binding, snippet_id, cx) {
            return Ok(false);
        }
        let Some(field) = self
            .snippet_variables
            .iter()
            .find(|field| field.variable.name == variable_name)
        else {
            return Err("验收片段缺少请求的变量".to_owned());
        };
        if field.variable.sensitive
            || field.variable.kind == kerminal_domain::commands::SnippetVariableKind::Secret
        {
            return Err("验收不允许填写敏感片段变量".to_owned());
        }
        field.input.update(cx, |input, cx| {
            input.set_value(value.to_owned(), window, cx)
        });
        Ok(true)
    }

    /// Fill still calls the production use case used in the right rail; the changes prove that the request has indeed passed through the synchronization admission.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_fill_snippet(
        &mut self,
        binding: &UiSessionBinding,
        snippet_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        if !self.right_rail_acceptance_snippet_ready(binding, snippet_id, cx) {
            return Ok(false);
        }
        let generation = self.snippet_fill_generation;
        self.fill_snippet_terminal(window, cx);
        Ok(self.snippet_fill_generation != generation)
    }

    /// The “Run” command still invokes the production confirmation mechanism. The return value only indicates that the pop-up window has been suspended or that the operation has been successfully completed, but it does not indicate that the shell process is actually finished.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_request_snippet_run(
        &mut self,
        binding: &UiSessionBinding,
        snippet_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        if !self.right_rail_acceptance_snippet_ready(binding, snippet_id, cx) {
            return Ok(false);
        }
        let generation = self.snippet_fill_generation;
        self.request_snippet_run_terminal(window, cx);
        Ok(self.pending_snippet_run.is_some() || self.snippet_fill_generation != generation)
    }

    /// The waiter only accepts the pending acknowledgments related to the current target. There is no need to reveal the command text or any variable acknowledgment plans.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_snippet_confirmation_pending(
        &self,
        binding: &UiSessionBinding,
        snippet_id: &str,
        cx: &gpui_kit::App,
    ) -> bool {
        self.right_rail_acceptance_snippet_ready(binding, snippet_id, cx)
            && self.pending_snippet_run.is_some()
    }

    /// Cancel the read-back requirement, ensuring that the original binding and the selected segments remain active. Also, confirm that the Dialog on-close has been cleared from the pending runs list.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_snippet_confirmation_cancelled(
        &self,
        binding: &UiSessionBinding,
        snippet_id: &str,
        cx: &gpui_kit::App,
    ) -> bool {
        self.right_rail_acceptance_snippet_ready(binding, snippet_id, cx)
            && self.pending_snippet_run.is_none()
            && !self.snippet_terminal_fill_in_flight()
    }

    /// It only cancels the reuse of the “abandon and continue” transformation for the built-in intent that has been canceled due to high IO requirements.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_discard_cancelled_run_transition_to_ping(
        &mut self,
        binding: &UiSessionBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        if self.ui_session_binding.as_ref() != Some(binding) {
            return Err("Commands 当前终端绑定与 fixture pane 不一致".to_owned());
        }
        let cancelled_source = SnippetPreferenceKey {
            origin: SnippetCatalogOrigin::Builtin,
            snippet_id: CANCELLED_RUN_SNIPPET_ID.to_owned(),
        };
        if !self.selected_snippet_matches_key(&cancelled_source) {
            return Err("拒绝丢弃非已取消验收片段的运行变量".to_owned());
        }
        if self.pending_snippet_run.is_some() || self.snippet_terminal_fill_in_flight() {
            return Err("已取消验收片段仍有未完成的终端 Run".to_owned());
        }
        let expected_transition = super::EditorTransition::OpenKey(SnippetPreferenceKey {
            origin: SnippetCatalogOrigin::Builtin,
            snippet_id: PING_SNIPPET_ID.to_owned(),
        });
        if self.pending_snippet_transition.as_ref() != Some(&expected_transition) {
            return Err("拒绝丢弃非 ping builtin 的片段切换意图".to_owned());
        }

        self.discard_snippet_transition(window, cx);
        Ok(self.pending_snippet_transition.is_none())
    }

    /// The waiting for the reply is based on the original pane and segment identifiers. Unknown or late results will not be unlocked for verification with another target.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_snippet_action_idle(
        &self,
        binding: &UiSessionBinding,
        snippet_id: &str,
        cx: &gpui_kit::App,
    ) -> bool {
        self.right_rail_acceptance_snippet_ready(binding, snippet_id, cx)
            && !self.snippet_terminal_fill_in_flight()
    }
}
