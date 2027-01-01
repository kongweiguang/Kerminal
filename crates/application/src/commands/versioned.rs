//! Document the use cases that are revision-aware for both fragments and workflows.
//!
//! @author kongweiguang

use kerminal_domain::{
    commands::{
        CommandWorkflow, SnippetDefinition, WorkflowStepInput, WorkflowUpdateRequest,
        validate_workflow,
    },
    preferences::ConfigRevision,
};

use super::{AppError, AppResult, CommandsService, apply_workflow_update, validate_catalog_id};

/// The documented definitions are linked to the original content’s revisions. Any changes made by external users must result in conflicts with the old interface drafts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VersionedCommandDefinition<T> {
    pub definition: T,
    pub revision: Option<ConfigRevision>,
}

impl CommandsService {
    /// When the segment is opened, the original content along with its version number are sent to the interface, for subsequent writing by CAS.
    pub async fn get_user_snippet_versioned(
        &self,
        snippet_id: String,
    ) -> AppResult<Option<VersionedCommandDefinition<SnippetDefinition>>> {
        validate_catalog_id(&snippet_id)?;
        self.snippets.get_user_versioned(snippet_id).await
    }

    /// When the button is clicked, the revised version of the file will be saved. If the external editor makes changes to the file, a new version of the file will be retained, and a prompt will appear to reload the updated file.
    pub async fn save_snippet_versioned(
        &self,
        definition: SnippetDefinition,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedCommandDefinition<SnippetDefinition>> {
        validate_catalog_id(&definition.id)?;
        definition
            .validate()
            .map_err(|_| AppError::invalid("命令片段定义未通过校验"))?;
        self.snippets
            .save_user_versioned(definition, expected_revision)
            .await
    }

    /// Using the revision in which the segment was opened for deletion means that outdated segments will still remain, and the editor will not remove the files that have just been updated.
    pub async fn delete_snippet_versioned(
        &self,
        snippet_id: String,
        expected_revision: ConfigRevision,
    ) -> AppResult<bool> {
        validate_catalog_id(&snippet_id)?;
        self.snippets
            .delete_user_versioned(snippet_id, expected_revision)
            .await
    }

    /// When editing workflow, the file’s revision number is returned. This allows for detection of concurrent updates by the TOML editor during the saving process.
    pub async fn get_workflow_versioned(
        &self,
        workflow_id: String,
    ) -> AppResult<Option<VersionedCommandDefinition<CommandWorkflow>>> {
        validate_catalog_id(&workflow_id)?;
        self.workflows.get_versioned(workflow_id).await
    }

    /// After completing the definition, create or replace the workflow files using the desired revision.
    pub async fn save_workflow_versioned(
        &self,
        workflow: CommandWorkflow,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedCommandDefinition<CommandWorkflow>> {
        validate_catalog_id(&workflow.id)?;
        validate_workflow_definition(&workflow)?;
        self.workflows
            .save_versioned(workflow, expected_revision)
            .await
    }

    /// When updating the workflow, the verification steps remain unchanged from their initial definition. The actual execution of these steps occurs during the writing process.
    pub async fn update_workflow_versioned(
        &self,
        request: WorkflowUpdateRequest,
        expected_revision: ConfigRevision,
    ) -> AppResult<VersionedCommandDefinition<CommandWorkflow>> {
        validate_catalog_id(&request.id)?;
        validate_workflow(
            &request.title,
            request.description.as_deref(),
            &request.tags,
            &request.steps,
        )
        .map_err(|_| AppError::invalid("工作流定义未通过校验"))?;
        let current = self
            .workflows
            .get_versioned(request.id.clone())
            .await?
            .ok_or_else(|| AppError::not_found("工作流不存在"))?;
        if current.revision.as_ref() != Some(&expected_revision) {
            return Err(AppError::conflict(
                "工作流已被其它操作修改，请重新读取后保存",
            ));
        }
        if request.steps.iter().any(|input| {
            input
                .id
                .as_deref()
                .is_some_and(|id| !current.definition.steps.iter().any(|step| step.id == id))
        }) {
            return Err(AppError::invalid("工作流步骤标识不属于当前定义"));
        }
        let workflow = apply_workflow_update(current.definition, request)?;
        self.workflows
            .save_versioned(workflow, Some(expected_revision))
            .await
    }

    /// Only UI drafts with the same revision can be deleted from the existing workflow.
    pub async fn delete_workflow_versioned(
        &self,
        workflow_id: String,
        expected_revision: ConfigRevision,
    ) -> AppResult<bool> {
        validate_catalog_id(&workflow_id)?;
        self.workflows
            .delete_versioned(workflow_id, expected_revision)
            .await
    }
}

/// Apply workflow validation for tasks in the same domain, with versioning support for saved entries. This ensures that the UI rules are consistent with those of the old saving interface.
fn validate_workflow_definition(workflow: &CommandWorkflow) -> AppResult<()> {
    let steps = workflow
        .steps
        .iter()
        .map(|step| WorkflowStepInput {
            id: Some(step.id.clone()),
            title: step.title.clone(),
            command: step.command.clone(),
            description: step.description.clone(),
            scope: step.scope,
            requires_confirmation: step.requires_confirmation,
        })
        .collect::<Vec<_>>();
    validate_workflow(
        &workflow.title,
        workflow.description.as_deref(),
        &workflow.tags,
        &steps,
    )
    .map_err(|_| AppError::invalid("工作流定义未通过校验"))
}
