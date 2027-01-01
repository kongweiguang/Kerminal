//! v1 file format and domain model mapping for `workflows/*.toml`.
//!
//! @author kongweiguang

use std::path::Path;

use async_trait::async_trait;
use kerminal_core::model::commands::{
    CommandWorkflow, CommandWorkflowStep, WorkflowListRequest, WorkflowScope,
};
use kerminal_core::model::preferences::ConfigRevision;
use kerminal_core::{
    AppError, AppResult,
    commands::{VersionedCommandDefinition, WorkflowRepository},
};
use serde::{Deserialize, Serialize};

use super::catalog::{FileCommandCatalogRepository, document_id};

const SCHEMA_VERSION: u32 = 1;

/// The workflow on-disk structure keeps the v1 snake_case schema, separated from the UI's internal camelCase DTO.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkflowTomlDocument {
    schema_version: u32,
    id: String,
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    scope: WorkflowScope,
    #[serde(default)]
    steps: Vec<WorkflowStepTomlDocument>,
    #[serde(default)]
    sort_order: i64,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
}

/// Workflow steps independently preserve identity and order; editing titles or commands never generates new step IDs.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkflowStepTomlDocument {
    id: String,
    title: String,
    #[serde(default)]
    description: Option<String>,
    command: String,
    #[serde(default)]
    scope: Option<WorkflowScope>,
    #[serde(default)]
    requires_confirmation: bool,
    #[serde(default)]
    sort_order: i64,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
}

impl FileCommandCatalogRepository {
    /// Parse and validate the whole directory under the shared lock; corrupt entries explicitly block incomplete lists.
    fn list_workflows(&self, request: WorkflowListRequest) -> AppResult<Vec<CommandWorkflow>> {
        let _lock = self.lock()?;
        let paths = self.list_paths("workflows")?;
        let mut workflows = paths
            .iter()
            .map(|path| {
                self.read_workflow(path)
                    .map(|item| item.map(|(workflow, _)| workflow))
            })
            .collect::<AppResult<Vec<_>>>()?
            .into_iter()
            .flatten()
            .filter(|workflow| workflow_matches(workflow, &request))
            .collect::<Vec<_>>();
        workflows.sort_by(|left, right| {
            left.sort_order
                .cmp(&right.sort_order)
                .then_with(|| left.title.to_lowercase().cmp(&right.title.to_lowercase()))
                .then_with(|| left.id.cmp(&right.id))
        });
        workflows.truncate(100);
        Ok(workflows)
    }

    /// Read a specific definition and its raw-content revision; when file name and document ID disagree, rebinding is refused.
    fn get_workflow(
        &self,
        id: &str,
    ) -> AppResult<
        Option<(
            CommandWorkflow,
            kerminal_core::model::preferences::ConfigRevision,
        )>,
    > {
        let _lock = self.lock()?;
        let path = self.document_path("workflows", id)?;
        self.read_workflow(&path)
    }

    /// Parse the v1 DTO and reuse the domain validator; abnormal files stay untouched and never produce partial-success results.
    fn read_workflow(
        &self,
        path: &Path,
    ) -> AppResult<
        Option<(
            CommandWorkflow,
            kerminal_core::model::preferences::ConfigRevision,
        )>,
    > {
        let Some((source, revision)) = self.read_document(path)? else {
            return Ok(None);
        };
        let document: WorkflowTomlDocument = toml::from_str(&source)
            .map_err(|source| AppError::infrastructure_with_source("工作流文件格式无效", source))?;
        if document.schema_version != SCHEMA_VERSION || document.id != document_id(path)? {
            return Err(AppError::conflict(
                "工作流版本或文件标识不匹配，原文件已保留",
            ));
        }
        let workflow = to_workflow(document);
        let inputs = workflow
            .steps
            .iter()
            .map(|step| kerminal_core::model::commands::WorkflowStepInput {
                id: Some(step.id.clone()),
                title: step.title.clone(),
                command: step.command.clone(),
                description: step.description.clone(),
                scope: step.scope,
                requires_confirmation: step.requires_confirmation,
            })
            .collect::<Vec<_>>();
        kerminal_core::model::commands::validate_workflow(
            &workflow.title,
            workflow.description.as_deref(),
            &workflow.tags,
            &inputs,
        )
        .map_err(|_| AppError::invalid("工作流定义未通过校验"))?;
        Ok(Some((workflow, revision)))
    }

    /// Creating a workflow only occupies a nonexistent ID, so legacy non-versioned calls cannot overwrite external edits.
    fn create_workflow(&self, workflow: CommandWorkflow) -> AppResult<CommandWorkflow> {
        validate_workflow_definition(&workflow)?;
        let _lock = self.lock()?;
        let path = self.document_path("workflows", &workflow.id)?;
        if self.read_document(&path)?.is_some() {
            return Err(AppError::conflict("工作流已存在，请先读取 revision 再更新"));
        }
        let document = WorkflowTomlDocument::new(workflow.clone(), None);
        let source = toml::to_string_pretty(&document)
            .map_err(|source| AppError::infrastructure_with_source("序列化工作流失败", source))?;
        self.write_document(&path, &source, None)?;
        Ok(workflow)
    }

    /// Atomically save workflows per the open-time revision; updates preserve definition creation time and overall ordering.
    fn save_workflow_versioned(
        &self,
        workflow: CommandWorkflow,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedCommandDefinition<CommandWorkflow>> {
        self.ensure_writable()?;
        validate_workflow_definition(&workflow)?;
        let _lock = self.lock()?;
        let path = self.document_path("workflows", &workflow.id)?;
        let previous = self.read_workflow(&path)?;
        match (&expected_revision, previous.as_ref()) {
            (None, None) => {}
            (Some(expected), Some((_, actual))) if expected == actual => {}
            _ => {
                return Err(AppError::conflict(
                    "工作流已被其它操作修改，请重新读取后保存",
                ));
            }
        }
        let previous_document = if previous.is_some() {
            self.read_document(&path)?
                .map(|(source, _)| {
                    toml::from_str::<WorkflowTomlDocument>(&source).map_err(|source| {
                        AppError::infrastructure_with_source("工作流文件格式无效", source)
                    })
                })
                .transpose()?
        } else {
            None
        };
        let document = WorkflowTomlDocument::new(workflow.clone(), previous_document.as_ref());
        let source = toml::to_string_pretty(&document)
            .map_err(|source| AppError::infrastructure_with_source("序列化工作流失败", source))?;
        let revision = self.write_document(&path, &source, expected_revision.as_ref())?;
        Ok(VersionedCommandDefinition {
            definition: workflow,
            revision: Some(revision),
        })
    }

    /// Delete user workflows; runtime state is managed by application aggregation, never faked as terminal when definition files are deleted.
    fn remove_workflow(&self, id: &str) -> AppResult<bool> {
        self.ensure_writable()?;
        let _lock = self.lock()?;
        let path = self.document_path("workflows", id)?;
        let revision = self.read_workflow(&path)?.map(|(_, revision)| revision);
        self.delete_document(&path, revision.as_ref())
    }

    /// Delete only when the original workflow revision is unchanged, avoiding old UIs deleting external new content.
    fn remove_workflow_versioned(
        &self,
        id: &str,
        expected_revision: &ConfigRevision,
    ) -> AppResult<bool> {
        self.ensure_writable()?;
        let _lock = self.lock()?;
        let path = self.document_path("workflows", id)?;
        let Some((_, current_revision)) = self.read_workflow(&path)? else {
            return Ok(false);
        };
        if &current_revision != expected_revision {
            return Err(AppError::conflict(
                "工作流已被其它操作修改，请重新读取后删除",
            ));
        }
        self.delete_document(&path, Some(expected_revision))
    }
}

#[async_trait]
impl WorkflowRepository for FileCommandCatalogRepository {
    /// Enumerate and parse user workflows through the blocking pool, keeping UI and network runtimes free of synchronous file I/O.
    async fn list(&self, request: WorkflowListRequest) -> AppResult<Vec<CommandWorkflow>> {
        let repository = self.clone();
        tokio::task::spawn_blocking(move || repository.list_workflows(request))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("工作流列表任务意外终止", source)
            })?
    }

    /// Read a single stable ID, never falling back to the first definition for invalid targets.
    async fn get(&self, workflow_id: String) -> AppResult<Option<CommandWorkflow>> {
        let repository = self.clone();
        tokio::task::spawn_blocking(move || {
            repository
                .get_workflow(&workflow_id)
                .map(|item| item.map(|(workflow, _)| workflow))
        })
        .await
        .map_err(|source| AppError::infrastructure_with_source("工作流读取任务意外终止", source))?
    }

    /// Non-versioned save only creates new definitions; existing workflows must go through the CAS update use case.
    async fn save(&self, workflow: CommandWorkflow) -> AppResult<CommandWorkflow> {
        let repository = self.clone();
        tokio::task::spawn_blocking(move || repository.create_workflow(workflow))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("工作流保存任务意外终止", source)
            })?
    }

    /// Delete the specified definition by stable ID and return the deletion fact.
    async fn delete(&self, workflow_id: String) -> AppResult<bool> {
        let repository = self.clone();
        tokio::task::spawn_blocking(move || repository.remove_workflow(&workflow_id))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("工作流删除任务意外终止", source)
            })?
    }

    /// Return the parsed workflow and its raw-content revision.
    async fn get_versioned(
        &self,
        workflow_id: String,
    ) -> AppResult<Option<VersionedCommandDefinition<CommandWorkflow>>> {
        let repository = self.clone();
        tokio::task::spawn_blocking(move || {
            repository.get_workflow(&workflow_id).map(|item| {
                item.map(|(definition, revision)| VersionedCommandDefinition {
                    definition,
                    revision: Some(revision),
                })
            })
        })
        .await
        .map_err(|source| AppError::infrastructure_with_source("工作流读取任务意外终止", source))?
    }

    /// Commit CAS file updates inside a blocking thread, so serialization or fsync never stalls the async runtime.
    async fn save_versioned(
        &self,
        workflow: CommandWorkflow,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedCommandDefinition<CommandWorkflow>> {
        let repository = self.clone();
        tokio::task::spawn_blocking(move || {
            repository.save_workflow_versioned(workflow, expected_revision)
        })
        .await
        .map_err(|source| AppError::infrastructure_with_source("工作流保存任务意外终止", source))?
    }

    /// Deletion re-verifies the revision inside a blocking thread, ensuring other command config operations cannot rewrite the file concurrently.
    async fn delete_versioned(
        &self,
        workflow_id: String,
        expected_revision: ConfigRevision,
    ) -> AppResult<bool> {
        let repository = self.clone();
        tokio::task::spawn_blocking(move || {
            repository.remove_workflow_versioned(&workflow_id, &expected_revision)
        })
        .await
        .map_err(|source| AppError::infrastructure_with_source("工作流删除任务意外终止", source))?
    }
}

impl WorkflowTomlDocument {
    /// Updates reuse original creation time and ordering; whether new step metadata is reused is decided by step IDs.
    fn new(workflow: CommandWorkflow, previous: Option<&Self>) -> Self {
        let now = now_unix_millis();
        let steps = workflow
            .steps
            .into_iter()
            .enumerate()
            .map(|(index, step)| {
                let old = previous
                    .and_then(|document| document.steps.iter().find(|item| item.id == step.id));
                WorkflowStepTomlDocument {
                    id: step.id,
                    title: step.title,
                    description: step.description,
                    command: step.command,
                    scope: step.scope,
                    requires_confirmation: step.requires_confirmation,
                    sort_order: index as i64,
                    created_at: old.map_or_else(|| now.clone(), |item| item.created_at.clone()),
                    updated_at: now.clone(),
                }
            })
            .collect();
        Self {
            schema_version: SCHEMA_VERSION,
            id: workflow.id,
            title: workflow.title,
            description: workflow.description,
            tags: workflow.tags,
            scope: workflow.scope,
            steps,
            sort_order: previous.map_or(workflow.sort_order, |document| document.sort_order),
            created_at: previous
                .map_or_else(|| now.clone(), |document| document.created_at.clone()),
            updated_at: now,
        }
    }
}

/// Map file DTOs into domain definitions, ordering steps by explicit sort_order.
fn to_workflow(mut document: WorkflowTomlDocument) -> CommandWorkflow {
    document.steps.sort_by_key(|step| step.sort_order);
    CommandWorkflow {
        id: document.id,
        title: document.title,
        description: document.description,
        tags: document.tags,
        scope: document.scope,
        steps: document.steps.into_iter().map(to_step).collect(),
        sort_order: document.sort_order,
        created_at: document.created_at,
        updated_at: document.updated_at,
    }
}

/// Convert one on-disk step into an independent domain value, preserving optional scope and confirmation constraints.
fn to_step(step: WorkflowStepTomlDocument) -> CommandWorkflowStep {
    CommandWorkflowStep {
        id: step.id,
        title: step.title,
        command: step.command,
        description: step.description,
        scope: step.scope,
        requires_confirmation: step.requires_confirmation,
        sort_order: step.sort_order,
        created_at: step.created_at,
        updated_at: step.updated_at,
    }
}

/// Only write definitions with non-empty fields, valid field lengths and complete steps into TOML.
fn validate_workflow_definition(workflow: &CommandWorkflow) -> AppResult<()> {
    let mut ids = std::collections::HashSet::with_capacity(workflow.steps.len());
    if workflow.steps.iter().any(|step| {
        step.id.is_empty()
            || step.id.chars().count() > 160
            || step.id.chars().any(char::is_control)
            || !ids.insert(step.id.as_str())
    }) {
        return Err(AppError::invalid("工作流步骤标识无效或重复"));
    }
    let inputs = workflow
        .steps
        .iter()
        .map(|step| kerminal_core::model::commands::WorkflowStepInput {
            id: Some(step.id.clone()),
            title: step.title.clone(),
            command: step.command.clone(),
            description: step.description.clone(),
            scope: step.scope,
            requires_confirmation: step.requires_confirmation,
        })
        .collect::<Vec<_>>();
    kerminal_core::model::commands::validate_workflow(
        &workflow.title,
        workflow.description.as_deref(),
        &workflow.tags,
        &inputs,
    )
    .map_err(|_| AppError::invalid("工作流定义未通过校验"))
}

/// Combine keyword, scope and tag into a case-insensitive stable definition filter.
fn workflow_matches(workflow: &CommandWorkflow, request: &WorkflowListRequest) -> bool {
    if request.scope.is_some_and(|scope| workflow.scope != scope)
        || request.tag.as_deref().is_some_and(|tag| {
            !workflow
                .tags
                .iter()
                .any(|item| item.eq_ignore_ascii_case(tag))
        })
    {
        return false;
    }
    request.query.as_deref().is_none_or(|query| {
        let query = query.to_lowercase();
        workflow.title.to_lowercase().contains(&query)
            || workflow
                .description
                .as_deref()
                .is_some_and(|text| text.to_lowercase().contains(&query))
            || workflow
                .tags
                .iter()
                .any(|tag| tag.to_lowercase().contains(&query))
            || workflow.steps.iter().any(|step| {
                step.title.to_lowercase().contains(&query)
                    || step.command.to_lowercase().contains(&query)
            })
    })
}

/// Maintain file audit fields using millisecond epoch, never panicking on system clock anomalies.
fn now_unix_millis() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string()
}
