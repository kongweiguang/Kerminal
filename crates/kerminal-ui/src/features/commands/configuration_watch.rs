//! Monitors changes to external configuration files and protects the draft settings in the command panel before they are saved.
//!
//! @author kongweiguang

use gpui_kit::{Context, Window};
use kerminal_application::configuration_changes::{
    ConfigurationChangeMessage, ConfigurationChangeSubscription,
};
use kerminal_domain::commands::{
    SnippetCatalogOrigin, SnippetContextBinding, SnippetContextBindingKind, SnippetDefaultAction,
    SnippetDefinition, SnippetPreferenceKey, SnippetRisk, SnippetScope,
};

use super::{CommandsSection, CommandsView, PanelReload, SnippetDraftValues, command_message};

/// Save the segment form values from before parsing, which are used to identify the actual baseline for creating new entries.
///
/// Blank titles and templates are considered invalid when saved. However, they still represent the
/// normal initial state of an editable form. Therefore, the “dirty” check requires determining
/// whether the original form still matches the initial value. It’s not possible to rely solely on
/// the validation results after saving.
///
/// @author kongweiguang
struct SnippetDraftSnapshot {
    title: String,
    command: String,
    description: String,
    tags: String,
    category: String,
    sort_order: String,
    scope: SnippetScope,
    risk: SnippetRisk,
    default_action: SnippetDefaultAction,
    variable_count: usize,
    context_bindings: Vec<(SnippetContextBinding, String)>,
}

/// Changes to external files are processed before any decisions are made. The editor at the root level is not actively opened or closed during the reloading process.
#[derive(Clone, Debug, Eq, PartialEq)]
enum SnippetConfigurationRefreshAction {
    Ignore,
    PreserveDirtyDraft,
    ReloadExact {
        key: SnippetPreferenceKey,
        reopen_editor: bool,
    },
}

/// An empty "binding" has the same semantics as a single "Global binding" defined by the editor. It should not be used to trigger any validation or confirmation processes separately.
///
/// @author kongweiguang
fn snippet_context_bindings_match_draft(
    draft: &[SnippetContextBinding],
    saved: &[SnippetContextBinding],
) -> bool {
    let implicit_global = [SnippetContextBinding {
        kind: SnippetContextBindingKind::Global,
        target_id: None,
    }];
    (draft == saved)
        || (draft.is_empty() && saved == implicit_global.as_slice())
        || (saved.is_empty() && draft == implicit_global.as_slice())
}

/// Both Fill and external change detection use the same method for comparing definitions; however, the values of variables used in calculations cannot be saved as definitions.
///
/// @author kongweiguang
pub(super) fn snippet_definition_draft_matches_saved(
    saved: &SnippetDefinition,
    values: &SnippetDraftValues,
) -> bool {
    values.title == saved.title
        && values.command == saved.command
        && values.description == saved.description
        && values.tags == saved.tags
        && values.sort_order == saved.sort_order
        && values.scope == saved.scope
        && values.category == saved.category
        && values.risk == saved.risk
        && values.default_action == saved.default_action
        && values.variables == saved.variables
        && snippet_context_bindings_match_draft(&values.context_bindings, &saved.context_bindings)
}

/// Users can have the same ID as built-in directories. Whether a file’s revision is included in the definition determines its unique origin.
///
/// @author kongweiguang
fn selected_snippet_preference_key(
    snippet_id: &str,
    has_user_revision: bool,
) -> SnippetPreferenceKey {
    SnippetPreferenceKey {
        origin: if has_user_revision {
            SnippetCatalogOrigin::User
        } else {
            SnippetCatalogOrigin::Builtin
        },
        snippet_id: snippet_id.to_owned(),
    }
}

/// Only the affected user files are overwritten; the dirty copies remain as conflicting files. Files with the same ID cannot be replaced by user-generated files.
///
/// @author kongweiguang
fn snippet_configuration_refresh_action(
    key: SnippetPreferenceKey,
    paths: &[String],
    full_rescan: bool,
    dirty: bool,
) -> SnippetConfigurationRefreshAction {
    if key.origin != SnippetCatalogOrigin::User {
        return SnippetConfigurationRefreshAction::Ignore;
    }
    let path = format!("snippets/{}.toml", key.snippet_id);
    if !full_rescan && !paths.iter().any(|changed| changed == &path) {
        return SnippetConfigurationRefreshAction::Ignore;
    }
    if dirty {
        SnippetConfigurationRefreshAction::PreserveDirtyDraft
    } else {
        SnippetConfigurationRefreshAction::ReloadExact {
            key,
            // The editor remains in its original visible state. Any external changes will not cause the modal window, which has already been closed, to reappear.
            reopen_editor: false,
        }
    }
}

impl SnippetDraftSnapshot {
    /// Unify the identification of empty forms and newly created default baselines, to avoid misidentifying blank drafts as dirty drafts when the host switches between the right rail and the central workspace.
    ///
    /// @author kongweiguang
    fn matches_empty_baseline(&self, is_new: bool) -> bool {
        let context_bindings_match = match (is_new, self.context_bindings.as_slice()) {
            (false, []) => true,
            (true, [(binding, target)]) => {
                binding.kind == SnippetContextBindingKind::Global
                    && binding.target_id.is_none()
                    && target.is_empty()
            }
            _ => false,
        };
        let sort_order = if is_new { "0" } else { "" };

        self.title.is_empty()
            && self.command.is_empty()
            && self.description.is_empty()
            && self.tags.is_empty()
            && self.category.is_empty()
            && self.sort_order == sort_order
            && self.scope == SnippetScope::Any
            && self.risk == SnippetRisk::Unknown
            && self.default_action == SnippetDefaultAction::Insert
            && self.variable_count == 0
            && context_bindings_match
    }
}

impl CommandsView {
    /// Use the tracked executor to wait for the shared watcher. The subscription will be terminated when the page or application closes.
    pub(super) fn watch_configuration_changes(
        &mut self,
        subscription: ConfigurationChangeSubscription,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let executor = self.executor.clone();
        cx.spawn_in(window, async move |this, cx| {
            let mut subscription = subscription;
            loop {
                let result = executor
                    .run(move |cancellation| async move {
                        let message = subscription.recv(cancellation).await;
                        Ok((subscription, message))
                    })
                    .await;
                let (next_subscription, message) = match result {
                    Ok(result) => result,
                    Err(_) => break,
                };
                subscription = next_subscription;
                if matches!(
                    &message,
                    ConfigurationChangeMessage::Cancelled | ConfigurationChangeMessage::Closed
                ) {
                    break;
                }
                let _ = cx.update(|window, app| {
                    let _ = this.update(app, |view, cx| {
                        view.apply_configuration_change(message, window, cx);
                    });
                });
            }
        })
        .detach();
    }

    /// It only responds to changes in fragment and workflow configurations. The raw version remains unchanged and continues to be protected by the old CAS mechanism.
    ///
    /// @author kongweiguang
    fn apply_configuration_change(
        &mut self,
        message: ConfigurationChangeMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (paths, full_rescan) = match message {
            ConfigurationChangeMessage::Changed(event) => {
                (event.relative_paths, event.full_rescan_required)
            }
            ConfigurationChangeMessage::RescanRequired => (Vec::new(), true),
            ConfigurationChangeMessage::Cancelled | ConfigurationChangeMessage::Closed => return,
        };
        let paths = paths
            .into_iter()
            .map(|path| path.replace('\\', "/"))
            .collect::<Vec<_>>();
        let snippets_changed =
            full_rescan || paths.iter().any(|path| path.starts_with("snippets/"));
        let workflows_changed =
            full_rescan || paths.iter().any(|path| path.starts_with("workflows/"));
        if !snippets_changed && !workflows_changed {
            return;
        }

        if workflows_changed {
            // Full-page reloading is only performed when there are changes in the workflow. When there are only partial changes, the entire directory is not reloaded, and no full-page synchronization notifications are displayed.
            self.reload_panel(PanelReload::Catalogs, cx);
        }
        if snippets_changed {
            // It’s the changes made to the fragment files that cause the directory to become outdated. When the entire page is reread, there are no more fragment pages involved. However, if the workflow is adjusted, the directory must not be restarted during that process.
            self.refresh_snippet_page(cx);
        }
        match self.section {
            CommandsSection::Snippets if snippets_changed => {
                let Some(key) = self.selected_snippet.as_ref().map(|selected| {
                    selected_snippet_preference_key(
                        &selected.definition.id,
                        selected.revision.is_some(),
                    )
                }) else {
                    return;
                };
                let is_dirty = !self.snippet_draft_matches_saved(cx);
                match snippet_configuration_refresh_action(key, &paths, full_rescan, is_dirty) {
                    SnippetConfigurationRefreshAction::Ignore => {}
                    SnippetConfigurationRefreshAction::PreserveDirtyDraft => {
                        let conflict = command_message(
                            "片段文件已在外部修改；本地草稿已保留，保存时会检查原 revision。",
                            "The snippet changed outside Kerminal. Your draft is preserved and save will check its original revision.",
                        );
                        self.configuration_conflict = Some(conflict.clone());
                        self.status = Some(conflict);
                        cx.notify();
                    }
                    SnippetConfigurationRefreshAction::ReloadExact { key, reopen_editor } => {
                        self.configuration_conflict = None;
                        // The exact repetition of the same source is maintained. The “false” state remains closed, and it does not affect the visibility of any opened modal windows.
                        self.load_snippet_key(key, reopen_editor, false, window, cx);
                    }
                }
            }
            CommandsSection::Workflows if workflows_changed => {
                let Some(id) = self
                    .selected_workflow
                    .as_ref()
                    .map(|selected| selected.definition.id.clone())
                else {
                    return;
                };
                let changed = full_rescan
                    || paths
                        .iter()
                        .any(|path| path == &format!("workflows/{id}.toml"));
                if !changed {
                    return;
                }
                let is_dirty = !self.workflow_draft_matches_saved(cx);
                if is_dirty {
                    let conflict = command_message(
                        "工作流文件已在外部修改；本地草稿已保留，保存时会检查原 revision。",
                        "The workflow changed outside Kerminal. Your draft is preserved and save will check its original revision.",
                    );
                    self.configuration_conflict = Some(conflict.clone());
                    self.status = Some(conflict);
                    cx.notify();
                    return;
                }
                self.configuration_conflict = None;
                self.open_workflow(id, window, cx);
            }
            _ => {}
        }
    }

    /// Compare the draft of the complete segment with the snapshot when it is opened, and detect any local modifications to titles, scripts, and variable definitions.
    pub(super) fn snippet_draft_matches_saved(&self, cx: &mut Context<Self>) -> bool {
        let Some(saved) = self.selected_snippet.as_ref() else {
            return false;
        };
        let Ok(values) = self.collect_snippet_draft_values(cx) else {
            return false;
        };
        let runtime_values_unchanged = self.snippet_variables.iter().all(|field| {
            let value = field.input.update(cx, |input, _| input.value().to_string());
            value == field.variable.default_value.as_deref().unwrap_or_default()
        });
        snippet_definition_draft_matches_saved(&saved.definition, &values)
            && runtime_values_unchanged
    }

    /// The values of variables during runtime also belong to the “draft” category, and will be discarded once the variable is no longer needed, even if the variable’s definition has not been modified at all.
    ///
    /// @author kongweiguang
    pub(super) fn snippet_draft_is_dirty(&self, cx: &mut Context<Self>) -> bool {
        if self.selected_snippet.is_some() {
            return !self.snippet_draft_matches_saved(cx);
        }
        let snapshot = self.snippet_draft_snapshot(cx);
        if snapshot.matches_empty_baseline(self.snippet_is_new) {
            return false;
        }
        let Ok(values) = self.collect_snippet_draft_values(cx) else {
            return true;
        };
        let default_binding = SnippetContextBinding {
            kind: SnippetContextBindingKind::Global,
            target_id: None,
        };
        let values_changed = !values.title.is_empty()
            || !values.command.is_empty()
            || values.description.is_some()
            || !values.tags.is_empty()
            || values.sort_order != 0
            || values.scope != SnippetScope::Any
            || values.category.is_some()
            || values.risk != SnippetRisk::Unknown
            || values.default_action != SnippetDefaultAction::Insert
            || !values.variables.is_empty()
            || (!values.context_bindings.is_empty()
                && values.context_bindings.as_slice() != std::slice::from_ref(&default_binding));
        let runtime_value_changed = self.snippet_variables.iter().any(|field| {
            !field
                .input
                .update(cx, |input, _| input.value().to_string())
                .is_empty()
        });
        values_changed || runtime_value_changed
    }

    /// Unnormalized fields are read into the system. Since empty drafts cannot be generated during the title/command validation phase, such data cannot be saved as DTOs.
    ///
    /// @author kongweiguang
    fn snippet_draft_snapshot(&self, cx: &mut Context<Self>) -> SnippetDraftSnapshot {
        SnippetDraftSnapshot {
            title: self
                .snippet_title
                .update(cx, |input, _| input.value().to_string()),
            command: self
                .snippet_command
                .update(cx, |input, _| input.text().to_string()),
            description: self
                .snippet_description
                .update(cx, |input, _| input.value().to_string()),
            tags: self
                .snippet_tags
                .update(cx, |input, _| input.value().to_string()),
            category: self
                .snippet_category
                .update(cx, |input, _| input.value().to_string()),
            sort_order: self
                .snippet_sort_order
                .update(cx, |input, _| input.value().to_string()),
            scope: self.snippet_scope,
            risk: self.snippet_risk,
            default_action: self.snippet_default_action,
            variable_count: self.snippet_variables.len(),
            context_bindings: self
                .snippet_context_bindings
                .iter()
                .map(|binding| {
                    (
                        binding.binding.clone(),
                        binding
                            .target_id
                            .update(cx, |input, _| input.value().to_string()),
                    )
                })
                .collect(),
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/commands_snippet_configuration_watch.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/commands_snippet_draft.rs"]
mod draft_tests;
