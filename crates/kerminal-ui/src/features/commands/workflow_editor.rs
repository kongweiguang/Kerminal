//! Editing workflow definitions and handling multiple lines of script content.
//!
//! @author kongweiguang

use gpui_kit::{
    AppContext as _, Context, Window,
    component::input::{InputState, TextareaState},
};
use kerminal_application::{AppError, commands::VersionedCommandDefinition};
use kerminal_domain::commands::{
    CommandWorkflow, CommandWorkflowStep, WorkflowRunState, WorkflowScope,
};

use super::{CommandsView, EditorTransition, PanelReload, WorkflowStepEditor};

impl CommandsView {
    /// The compact panel first enters the details section of the same editing draft. Repeated clicks on the same new draft do not trigger any implicit transitions between elements.
    ///
    /// @author kongweiguang
    pub(super) fn new_workflow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workflow_is_new && self.selected_workflow.is_none() {
            self.show_compact_detail(super::CommandsSection::Workflows, cx);
            return;
        }
        self.show_compact_detail(super::CommandsSection::Workflows, cx);
        self.request_workflow_transition(EditorTransition::New, window, cx);
    }

    /// Both the workflow draft and the actual running process use the same panel. Users need to
    /// approve the decisions through a unified lock mechanism before switching to edit the specific
    /// object. Newly created notes are displayed directly within the editor. There’s no need to
    /// maintain shared state across different sections, to avoid causing issues or wiping out
    /// actual results.
    ///
    /// @author kongweiguang
    fn install_new_workflow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.workflow_editor_generation = self.workflow_editor_generation.wrapping_add(1).max(1);
        self.selected_workflow = None;
        self.configuration_conflict = None;
        self.workflow_is_new = true;
        self.workflow_run = None;
        self.workflow_progress = None;
        self.workflow_binding = None;
        self.workflow_session_info = None;
        self.workflow_attempts.clear();
        self.workflow_control = None;
        self.workflow_running = false;
        self.pending_workflow_transition = None;
        self.pending_workflow_quick_run = None;
        self.confirm_workflow_delete = false;
        self.workflow_title
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.workflow_steps = vec![new_step_editor(
            CommandWorkflowStep {
                id: self.commands.new_definition_id(),
                title: super::command_message("步骤 1", "Step 1"),
                command: String::new(),
                description: None,
                scope: None,
                requires_confirmation: false,
                sort_order: 0,
                created_at: String::new(),
                updated_at: String::new(),
            },
            window,
            cx,
        )];
        cx.notify();
    }

    /// Determine whether there are any steps that need to be confirmed or executed during the current operation. This helps ensure that the confirmation window isn’t overwritten by any editing actions.
    pub(super) fn workflow_run_blocks_editor(&self) -> bool {
        self.workflow_running
            || self.workflow_run.as_ref().is_some_and(|run| {
                matches!(
                    run.state(),
                    WorkflowRunState::Running | WorkflowRunState::AwaitingConfirmation
                )
            })
    }

    /// It can continue to be considered for execution only if the same owner and generation as those captured during startup are still active targets.
    pub(super) fn workflow_binding_is_current(&self) -> bool {
        self.workflow_binding.as_ref().is_some_and(|binding| {
            self.session_id.as_ref() == Some(&binding.session_id)
                && self.ui_session_binding.as_ref() == Some(binding)
        })
    }

    /// The execution snapshot cannot be changed during the process of unified calculation form locking, pending confirmation, asynchronous reading/writing, deletion, or during the decision-making phase for dirty drafts.
    pub(super) fn workflow_editor_locked(&self) -> bool {
        self.workflow_run_blocks_editor()
            || self.workflow_saving
            || self.workflow_loading
            || self.workflow_deleting
            || self.pending_workflow_transition.is_some()
            || self.confirm_workflow_delete
    }

    /// Cancel the unified saving, discarding, or cancellation of dirty manuscripts, to avoid creating, opening, and deleting files that follow different protection paths.
    pub(super) fn request_workflow_transition(
        &mut self,
        transition: EditorTransition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workflow_run_blocks_editor()
            || self.workflow_saving
            || self.workflow_loading
            || self.workflow_deleting
            || self.pending_workflow_transition.is_some()
            || self.confirm_workflow_delete
        {
            self.status = Some(super::command_message(
                "请先完成或取消当前工作流运行与编辑操作",
                "Finish or cancel the current workflow run or editor operation first",
            ));
            cx.notify();
            return;
        }
        if matches!(transition, EditorTransition::Delete) && self.selected_workflow.is_none() {
            self.status = Some(super::command_message(
                "请选择一个已保存的工作流",
                "Select a saved workflow first",
            ));
            cx.notify();
            return;
        }
        if matches!(transition, EditorTransition::Delete)
            && self
                .selected_workflow
                .as_ref()
                .is_some_and(|saved| saved.revision.is_none())
        {
            self.status = Some(super::command_message(
                "工作流缺少 revision，已阻止不安全删除",
                "Workflow has no revision; unsafe deletion was blocked",
            ));
            cx.notify();
            return;
        }
        if self.workflow_draft_is_dirty(cx) {
            self.pending_workflow_transition = Some(transition);
            self.status = Some(super::command_message(
                "工作流草稿尚未保存，请选择保存、丢弃或取消切换",
                "The workflow draft has unsaved changes. Save, discard, or cancel the switch",
            ));
            cx.notify();
            return;
        }
        self.apply_workflow_transition(transition, window, cx);
    }

    /// The editing intent is only applied after the fragment has been explicitly discarded or saved. Fragment navigation does not convert into a workflow ID; deletions still require double confirmation.
    ///
    /// @author kongweiguang
    fn apply_workflow_transition(
        &mut self,
        transition: EditorTransition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match transition {
            EditorTransition::New => self.install_new_workflow(window, cx),
            EditorTransition::Open(id) => self.load_workflow(id, window, cx),
            EditorTransition::NewFromCommand(_)
            | EditorTransition::OpenKey(_)
            | EditorTransition::PreviewKey(_) => {
                // The source of the fragment cannot be accessed through the workflow navigation mechanism. This helps prevent errors in converting shared intents into workflow IDs for searching.
                self.status = Some(super::command_message(
                    "片段导航不能应用于工作流",
                    "A snippet navigation request cannot be applied to a workflow",
                ));
                cx.notify();
            }
            EditorTransition::Delete => {
                self.confirm_workflow_delete = true;
                self.status = Some(super::command_message(
                    "草稿已保存或丢弃；请再次确认删除工作流",
                    "The draft is saved or discarded. Confirm deletion of the workflow",
                ));
                cx.notify();
            }
        }
    }

    /// Discarding only removes the currently edited drafts, allowing for continued processing of the already saved typed navigation intentions.
    pub(super) fn discard_workflow_transition(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(transition) = self.pending_workflow_transition.take() else {
            return;
        };
        if matches!(transition, EditorTransition::Delete)
            && let Some(saved) = self.selected_workflow.clone()
        {
            self.install_workflow(saved, window, cx);
        }
        self.apply_workflow_transition(transition, window, cx);
    }

    /// Cancel the navigation and retain the current fields and revisions. Users can continue editing without losing their input.
    pub(super) fn cancel_workflow_transition(&mut self, cx: &mut Context<Self>) {
        self.pending_workflow_transition = None;
        self.pending_workflow_quick_run = None;
        self.status = None;
        cx.notify();
    }

    /// List row quick execution entry: Keep the protection against dirty drafts and unknown checks for the gate. Once you enter the details, immediately run the corresponding saved workflow.
    ///
    /// @author kongweiguang
    pub(super) fn quick_run_workflow(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workflow_editor_locked() {
            self.status = Some(super::command_message(
                "请先完成或取消当前工作流运行与编辑操作",
                "Finish or cancel the current workflow run or editor operation first",
            ));
            cx.notify();
            return;
        }
        self.show_compact_detail(super::CommandsSection::Workflows, cx);
        if self
            .selected_workflow
            .as_ref()
            .is_some_and(|saved| saved.definition.id == id)
        {
            self.pending_workflow_quick_run = None;
            self.run_workflow(cx);
            return;
        }
        self.pending_workflow_quick_run = Some(id.clone());
        self.request_workflow_transition(EditorTransition::Open(id), window, cx);
    }

    /// Saved items are read asynchronously based on unique IDs. Requests from earlier generations will be processed before those from later editors.
    fn load_workflow(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.workflow_editor_generation = self.workflow_editor_generation.wrapping_add(1).max(1);
        let generation = self.workflow_editor_generation;
        let service = self.commands.clone();
        let executor = self.executor.clone();
        self.workflow_loading = true;
        cx.spawn_in(window, async move |this, cx| {
            let loaded = executor
                .run(move |cancel| async move {
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled(super::command_error_context(
                            "命令工作流读取已取消",
                            "Workflow loading was cancelled",
                        )));
                    }
                    service.get_workflow_versioned(id).await?.ok_or_else(|| {
                        AppError::not_found(super::command_error_context(
                            "命令工作流定义不存在",
                            "Workflow definition no longer exists",
                        ))
                    })
                })
                .await;
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |view, cx| {
                    if view.workflow_editor_generation != generation {
                        return;
                    }
                    view.workflow_loading = false;
                    match loaded {
                        Ok(saved) => {
                            let loaded_id = saved.definition.id.clone();
                            let auto_run = view
                                .pending_workflow_quick_run
                                .take()
                                .is_some_and(|pending_id| pending_id == loaded_id);
                            view.install_workflow(saved, window, cx);
                            if auto_run {
                                view.run_workflow(cx);
                            }
                        }
                        Err(error) => {
                            view.pending_workflow_quick_run = None;
                            view.status = Some(error.public_message().to_owned());
                            cx.notify();
                        }
                    }
                });
            });
        })
        .detach();
    }

    /// When adding additional steps, use the same domain ID. Also, limit the maximum number of steps in a workflow.
    pub(super) fn add_workflow_step(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workflow_editor_locked() || self.workflow_steps.len() >= 40 {
            return;
        }
        let sort_order = self.workflow_steps.len() as i64;
        let definition = CommandWorkflowStep {
            id: self.commands.new_definition_id(),
            title: super::command_message(
                format!("步骤 {}", sort_order + 1),
                format!("Step {}", sort_order + 1),
            ),
            command: String::new(),
            description: None,
            scope: None,
            requires_confirmation: false,
            sort_order,
            created_at: String::new(),
            updated_at: String::new(),
        };
        self.workflow_steps
            .push(new_step_editor(definition, window, cx));
        cx.notify();
    }

    /// It is necessary to keep at least one empty step during the deletion process, to avoid creating invalid workflows due to insufficient steps in the UI configuration.
    pub(super) fn remove_workflow_step(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.workflow_editor_locked()
            || self.workflow_steps.len() <= 1
            || index >= self.workflow_steps.len()
        {
            return;
        }
        self.workflow_steps.remove(index);
        refresh_step_order(&mut self.workflow_steps);
        cx.notify();
    }

    /// Adjusting the order of steps only involves moving the edited entities. The multiple lines of script that the user is currently typing will not be re-parsed at all.
    pub(super) fn move_workflow_step(
        &mut self,
        index: usize,
        offset: isize,
        cx: &mut Context<Self>,
    ) {
        if self.workflow_editor_locked() || index >= self.workflow_steps.len() {
            return;
        }
        let destination = index as isize + offset;
        if !(0..self.workflow_steps.len() as isize).contains(&destination) {
            return;
        }
        self.workflow_steps.swap(index, destination as usize);
        refresh_step_order(&mut self.workflow_steps);
        cx.notify();
    }

    /// Use the explicit values requested by the controls to update the state, thereby avoiding unnecessary repaints or duplicate operations that could alter the state that the user has already selected.
    ///
    /// @author kongweiguang
    pub(super) fn set_workflow_step_confirmation(
        &mut self,
        index: usize,
        checked: bool,
        cx: &mut Context<Self>,
    ) {
        if self.workflow_editor_locked() {
            return;
        }
        let Some(step) = self.workflow_steps.get_mut(index) else {
            return;
        };
        if step.definition.requires_confirmation != checked {
            step.definition.requires_confirmation = checked;
            cx.notify();
        }
    }

    /// Request to open the workflow by ID and access the detailed layer; asynchronous reading is still protected by the editor generation.
    ///
    /// @author kongweiguang
    pub(super) fn open_workflow(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_workflow_quick_run = None;
        self.show_compact_detail(super::CommandsSection::Workflows, cx);
        if self
            .selected_workflow
            .as_ref()
            .is_some_and(|saved| saved.definition.id == id)
        {
            return;
        }
        self.request_workflow_transition(EditorTransition::Open(id), window, cx);
    }

    /// Collect independent titles and multi-line inputs. Keep track of the script’s bytes and step metadata, and ensure that all values adhere to proper size constraints.
    pub(super) fn collect_workflow_steps(
        &self,
        cx: &mut Context<Self>,
    ) -> Result<Vec<CommandWorkflowStep>, String> {
        if self.workflow_steps.is_empty() {
            return Err(super::command_message(
                "工作流至少需要一个步骤",
                "A workflow must have at least one step",
            ));
        }
        if self.workflow_steps.len() > 40 {
            return Err(super::command_message(
                "工作流最多支持 40 个步骤",
                "A workflow can have at most 40 steps",
            ));
        }
        self.workflow_steps
            .iter()
            .enumerate()
            .map(|(index, editor)| {
                let title = editor.title.read(cx).value().to_string();
                let command = editor
                    .command
                    .update(cx, |input, _| input.text().to_string());
                let title = title.trim();
                if title.is_empty() || title.chars().count() > 80 {
                    return Err(super::command_message(
                        "步骤标题不能为空，且最多 80 个字符",
                        "Step titles must contain 1 to 80 characters",
                    ));
                }
                if command.trim().is_empty() {
                    return Err(super::command_message(
                        "步骤命令不能为空",
                        "Step script cannot be empty",
                    ));
                }
                if command.chars().count() > 8_000 || command.len() > 32_000 {
                    return Err(super::command_message(
                        "单步脚本最多 8,000 个字符且最多 32,000 个 UTF-8 字节",
                        "Each script is limited to 8,000 characters and 32,000 UTF-8 bytes",
                    ));
                }
                if command
                    .chars()
                    .any(|character| matches!(character, '\r' | '\0' | '\u{1b}'))
                {
                    return Err(super::command_message(
                        "脚本不能包含 CR、NUL 或 ESC 控制字符",
                        "Scripts cannot contain CR, NUL, or ESC control characters",
                    ));
                }
                let mut definition = editor.definition.clone();
                definition.title = title.to_owned();
                definition.command = command;
                definition.sort_order = index as i64;
                Ok(definition)
            })
            .collect()
    }

    /// The run button only allows execution of already saved snapshots, to prevent inconsistencies between the content being edited and the definitions confirmed by users.
    pub(super) fn workflow_draft_matches_saved(&self, cx: &mut Context<Self>) -> bool {
        let Some(saved) = self.selected_workflow.as_ref() else {
            return false;
        };
        let title = self.workflow_title.read(cx).value().to_string();
        if title.trim() != saved.definition.title.as_str() {
            return false;
        }
        let Ok(steps) = self.collect_workflow_steps(cx) else {
            return false;
        };
        steps.len() == saved.definition.steps.len()
            && steps
                .iter()
                .zip(&saved.definition.steps)
                .all(|(draft, stored)| same_workflow_step_content(draft, stored))
    }

    /// Determine whether the saved template has been modified, or if a new blank template has been created. This information is used for confirmation purposes when opening, creating, or deleting shared templates.
    pub(super) fn workflow_draft_is_dirty(&self, cx: &mut Context<Self>) -> bool {
        if self.selected_workflow.is_some() {
            return !self.workflow_draft_matches_saved(cx);
        }
        if !self.workflow_is_new {
            return false;
        }
        let title_is_set = self
            .workflow_title
            .update(cx, |input, _| !input.value().trim().is_empty());
        if title_is_set || self.workflow_steps.len() != 1 {
            return true;
        }
        let step = &self.workflow_steps[0];
        let title = step.title.read(cx).value().to_string();
        let command = step.command.update(cx, |input, _| input.text().to_string());
        !matches!(title.as_str(), "步骤 1" | "Step 1")
            || !command.is_empty()
            || step.definition.requires_confirmation
    }

    /// Delete the dirty drafts first, then obtain explicit confirmation for the second time. This helps prevent accidental deletion or bypassing of version checks.
    pub(super) fn request_workflow_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.request_workflow_transition(EditorTransition::Delete, window, cx);
    }

    /// After the second confirmation, the user performs a CAS deletion using the revision at the time of opening. The asynchronous acknowledgment only updates the original editor generation.
    pub(super) fn confirm_delete_workflow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.confirm_workflow_delete
            || self.workflow_run_blocks_editor()
            || self.workflow_saving
            || self.workflow_loading
            || self.workflow_deleting
            || self.pending_workflow_transition.is_some()
        {
            return;
        }
        let Some(saved) = self.selected_workflow.clone() else {
            self.confirm_workflow_delete = false;
            self.status = Some(super::command_message(
                "请选择一个已保存的工作流",
                "Select a saved workflow first",
            ));
            cx.notify();
            return;
        };
        let Some(revision) = saved.revision else {
            self.confirm_workflow_delete = false;
            self.status = Some(super::command_message(
                "工作流缺少 revision，已阻止不安全删除",
                "Workflow has no revision; unsafe deletion was blocked",
            ));
            cx.notify();
            return;
        };

        self.workflow_delete_generation = self.workflow_delete_generation.wrapping_add(1).max(1);
        let delete_generation = self.workflow_delete_generation;
        self.workflow_editor_generation = self.workflow_editor_generation.wrapping_add(1).max(1);
        let editor_generation = self.workflow_editor_generation;
        self.confirm_workflow_delete = false;
        self.workflow_deleting = true;
        self.status = Some(super::command_message(
            "正在按当前 revision 删除工作流…",
            "Deleting workflow with its current revision…",
        ));
        let service = self.commands.clone();
        let executor = self.executor.clone();
        let id = saved.definition.id;
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .run(move |cancel| async move {
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled(super::command_error_context(
                            "命令工作流删除已取消",
                            "Workflow deletion was cancelled",
                        )));
                    }
                    service.delete_workflow_versioned(id, revision).await
                })
                .await;
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |view, cx| {
                    if view.workflow_editor_generation != editor_generation
                        || view.workflow_delete_generation != delete_generation
                    {
                        return;
                    }
                    view.workflow_deleting = false;
                    match result {
                        Ok(true) => {
                            view.install_new_workflow(window, cx);
                            if view.compact_layout {
                                view.compact_detail = None;
                            }
                            view.status = None;
                            view.reload_panel(PanelReload::Catalogs, cx);
                        }
                        Ok(false) => {
                            view.status = Some(super::command_message(
                                "工作流已不存在；草稿与 revision 已保留",
                                "Workflow no longer exists; the draft and revision were retained",
                            ));
                            cx.notify();
                        }
                        Err(error) => {
                            view.status = Some(error.public_message().to_owned());
                            cx.notify();
                        }
                    }
                });
            });
        })
        .detach();
    }

    /// Canceling the deletion confirmation only cancels the intention, without changing the selection, draft, or CAS revision.
    pub(super) fn cancel_workflow_delete(&mut self, cx: &mut Context<Self>) {
        self.confirm_workflow_delete = false;
        self.status = None;
        cx.notify();
    }

    /// The definition is updated using the revision CAS during saving process. The command text is written as it is, without any line breaking or heredoc escaping required.
    pub(super) fn save_workflow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workflow_run_blocks_editor()
            || self.workflow_saving
            || self.workflow_loading
            || self.workflow_deleting
            || self.confirm_workflow_delete
        {
            self.status = Some(super::command_message(
                "工作流执行期间不能保存定义",
                "Workflow definitions cannot be saved while a run is active",
            ));
            cx.notify();
            return;
        }
        let title = self.workflow_title.read(cx).value().to_string();
        if title.trim().is_empty() || title.chars().count() > 80 {
            self.pending_workflow_transition = None;
            self.status = Some(super::command_message(
                "工作流名称不能为空，且最多 80 个字符",
                "Workflow names must contain 1 to 80 characters",
            ));
            cx.notify();
            return;
        }
        let steps = match self.collect_workflow_steps(cx) {
            Ok(steps) => steps,
            Err(message) => {
                self.pending_workflow_transition = None;
                self.status = Some(message);
                cx.notify();
                return;
            }
        };
        let workflow = self
            .selected_workflow
            .as_ref()
            .map(|saved| saved.definition.clone());
        let (definition, revision) = match workflow {
            Some(mut workflow) => {
                workflow.title = title.trim().to_owned();
                workflow.steps = steps;
                (
                    workflow,
                    self.selected_workflow
                        .as_ref()
                        .and_then(|saved| saved.revision.clone()),
                )
            }
            None => (
                CommandWorkflow {
                    id: self.commands.new_definition_id(),
                    title: title.trim().to_owned(),
                    description: None,
                    tags: Vec::new(),
                    scope: WorkflowScope::Any,
                    steps,
                    sort_order: 0,
                    created_at: String::new(),
                    updated_at: String::new(),
                },
                None,
            ),
        };
        let service = self.commands.clone();
        let executor = self.executor.clone();
        self.workflow_editor_generation = self.workflow_editor_generation.wrapping_add(1).max(1);
        let generation = self.workflow_editor_generation;
        self.workflow_saving = true;
        self.status = Some(super::command_message(
            "正在保存工作流…",
            "Saving workflow…",
        ));
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    let saved = service
                        .save_workflow_versioned(definition, revision)
                        .await?;
                    if cancellation.is_cancelled() {
                        return Err(AppError::cancelled(super::command_error_context(
                            "命令工作流保存已取消",
                            "Workflow save was cancelled",
                        )));
                    }
                    Ok(saved)
                })
                .await;
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |view, cx| {
                    view.finish_workflow_save(generation, result, window, cx)
                });
            });
        })
        .detach();
    }

    /// The saved receipt only updates the CAS baseline of the matching generation. If it is successful, the navigation will be temporarily stored; if it fails, the draft remains intact.
    fn finish_workflow_save(
        &mut self,
        generation: u64,
        result: Result<VersionedCommandDefinition<CommandWorkflow>, AppError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if generation != self.workflow_editor_generation {
            return;
        }
        self.workflow_saving = false;
        match result {
            Ok(saved) => {
                let transition = self.pending_workflow_transition.take();
                self.install_workflow(saved, window, cx);
                self.workflow_is_new = false;
                self.reload_panel(PanelReload::Catalogs, cx);
                if let Some(transition) = transition {
                    self.apply_workflow_transition(transition, window, cx);
                } else {
                    self.status = None;
                }
            }
            Err(error) => {
                self.pending_workflow_transition = None;
                self.status = Some(error.public_message().to_owned());
            }
        }
        cx.notify();
    }

    /// Rebuild the standalone editor using the saved steps. This ensures that the original text of each script remains intact during loading and saving processes.
    pub(super) fn install_workflow(
        &mut self,
        saved: VersionedCommandDefinition<CommandWorkflow>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workflow_run_blocks_editor() {
            return;
        }
        self.workflow_editor_generation = self.workflow_editor_generation.wrapping_add(1).max(1);
        self.workflow_saving = false;
        self.workflow_loading = false;
        self.workflow_deleting = false;
        if let Some(control) = self.workflow_control.take() {
            control.cancel();
        }
        self.workflow_generation = self.workflow_generation.wrapping_add(1);
        self.workflow_run = None;
        self.workflow_progress = None;
        self.workflow_binding = None;
        self.workflow_session_info = None;
        self.workflow_attempts.clear();
        self.workflow_running = false;
        self.workflow_title.update(cx, |input, cx| {
            input.set_value(saved.definition.title.clone(), window, cx)
        });
        self.workflow_steps = saved
            .definition
            .steps
            .iter()
            .cloned()
            .map(|step| new_step_editor(step, window, cx))
            .collect();
        self.selected_workflow = Some(saved);
        self.workflow_is_new = false;
        self.pending_workflow_transition = None;
        self.pending_workflow_quick_run = None;
        self.confirm_workflow_delete = false;
        self.configuration_conflict = None;
        self.status = None;
        cx.notify();
    }
}

/// Each step utilizes the multi-line state entities provided by the GPUI Kit, ensuring that any edited content is not lost during the rendering process.
fn new_step_editor(
    definition: CommandWorkflowStep,
    window: &mut Window,
    cx: &mut Context<CommandsView>,
) -> WorkflowStepEditor {
    let title_value = definition.title.clone();
    let command_value = definition.command.clone();
    WorkflowStepEditor {
        definition,
        title: cx.new(|cx| InputState::new(window, cx).default_value(title_value)),
        command: cx.new(|cx| {
            // The render layer fixes the height of the step script using `.h(px(120.))`, removes
            // `auto_grow` to prevent the content from overflowing and covering subsequent fields,
            // and turns off `tab_indent` to maintain the focus navigation of form elements `Tab` /
            // `Shift-Tab`.
            TextareaState::new(window, cx)
                .placeholder(crate::locale::text(
                    "完整 shell 脚本；保留换行、引号和 heredoc",
                    "Full shell script; preserves newlines, quotes, and heredocs",
                ))
                .default_value(command_value)
                .tab_indent(false)
        }),
    }
}

/// After deleting or moving a step, the sort_order is immediately synchronized so that the persistent order matches the order displayed on the interface.
fn refresh_step_order(steps: &mut [WorkflowStepEditor]) {
    for (index, step) in steps.iter_mut().enumerate() {
        step.definition.sort_order = index as i64;
    }
}

/// It’s important to distinguish between editable scripts and defined metadata. Avoid mistakenly assuming that persistent sorting numbers or update times represent actual user modifications to the data.
fn same_workflow_step_content(left: &CommandWorkflowStep, right: &CommandWorkflowStep) -> bool {
    left.id == right.id
        && left.title == right.title
        && left.command == right.command
        && left.description == right.description
        && left.scope == right.scope
        && left.requires_confirmation == right.requires_confirmation
}
