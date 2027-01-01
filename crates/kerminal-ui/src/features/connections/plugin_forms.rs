//! The plugin form is managed by the connection panel, which handles all aspects related to draft submissions, asynchronous operations, and handling unknown submission results.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, sync::Arc};

use gpui_kit::{App, Context, Window};
use kerminal_core::model::{identity::HostId, preferences::ConfigRevision};
use kerminal_core::{
    AppError, PublicErrorCode,
    connections::host_types::{PluginHost, PluginHostDraft},
};
use tokio_util::sync::CancellationToken;

use crate::plugins::host_forms::{
    HostFormFactories, HostFormFactory, HostFormInstance, HostFormSeed,
};

use super::panel::{ConnectionsEvent, ConnectionsPanel};

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Idle,
    Testing,
    Saving,
    Unknown,
    Reading,
}

struct PendingSave {
    candidate: PluginHostDraft,
    baseline: Option<ConfigRevision>,
}

struct HostedForm {
    factory: Arc<dyn HostFormFactory>,
    instance: Box<dyn HostFormInstance>,
    original: Option<PluginHost>,
    host_id: HostId,
    generation: u64,
    phase: Phase,
    cancellation: Option<CancellationToken>,
    pending_save: Option<PendingSave>,
    readback: Option<Option<PluginHost>>,
}

/// One window can hold multiple types of drafts. Switching protocols does not cause the destruction of other plugins’ inputs.
#[derive(Default)]
pub(super) struct PluginHostForms {
    factories: Arc<HostFormFactories>,
    forms: BTreeMap<String, HostedForm>,
    active: Option<String>,
    loading: Option<HostId>,
    loading_error: Option<String>,
    generation: u64,
}

impl PluginHostForms {
    /// Both the loaded instances and the created instances are part of the editing tasks. The Root needs to maintain the same popover level.
    pub(super) fn is_open(&self) -> bool {
        self.loading.is_some() || !self.forms.is_empty()
    }

    /// The currently visible form is stored separately from other draft documents.
    pub(super) fn has_active(&self) -> bool {
        self.active.is_some()
    }

    /// Only the existing popovers are displayed during loading, and no unverified instances are created in advance.
    pub(super) fn is_loading(&self) -> bool {
        self.loading.is_some()
    }

    /// When a failure occurs, the original identity is retained. Only after a clear decision to retry will the record be reloaded again.
    pub(super) fn loading_error(&self) -> Option<&str> {
        self.loading_error.as_deref()
    }

    /// Saved records cannot be switched to another type using the protocol panel.
    pub(super) fn active_is_existing(&self) -> bool {
        self.active_form()
            .is_some_and(|form| form.original.is_some())
    }

    /// Unknown submissions prevent the completion, switching, and retrying of the entire editing process.
    pub(super) fn write_blocked(&self) -> bool {
        self.forms
            .values()
            .any(|form| matches!(form.phase, Phase::Saving | Phase::Unknown | Phase::Reading))
    }

    /// All unshown plugin drafts are also included in the process of confirmation for deletion.
    pub(super) fn is_dirty(&self, cx: &App) -> bool {
        self.forms.values().any(|form| form.instance.is_dirty(cx))
    }

    /// The explicit focus is returned to the plugin to avoid changing the user's focus during repainting.
    pub(super) fn focus_active(&mut self, window: &mut Window, cx: &mut App) -> bool {
        let Some(form) = self.active_form_mut() else {
            return false;
        };
        form.instance.focus(window, cx);
        true
    }

    /// When switching protocols, the current tests and instances will be canceled, and they will remain as drafts for the user to review later.
    pub(super) fn deactivate(&mut self) {
        if let Some(form) = self.active_form_mut()
            && let Some(cancel) = &form.cancellation
        {
            cancel.cancel();
        }
        self.active = None;
    }

    /// When it is closed, the cancel operation will be propagated, and any queued receipts will become invalid.
    pub(super) fn clear(&mut self) {
        for form in self.forms.values_mut() {
            if let Some(cancel) = form.cancellation.take() {
                cancel.cancel();
            }
        }
        self.forms.clear();
        self.active = None;
        self.loading = None;
        self.loading_error = None;
        self.generation = self.generation.wrapping_add(1);
    }

    /// The render only borrows the current instance, without copying or reconstructing the GPUI entity.
    fn active_form(&self) -> Option<&HostedForm> {
        self.forms.get(self.active.as_ref()?)
    }

    /// The status change only applies to the currently selected plugin type.
    fn active_form_mut(&mut self) -> Option<&mut HostedForm> {
        self.forms.get_mut(self.active.as_ref()?)
    }

    /// The protocol column uses the stable order and names provided by the registry.
    pub(super) fn options(&self) -> Vec<(String, gpui_kit::SharedString)> {
        self.factories
            .iter()
            .map(|factory| (factory.type_id().to_owned(), factory.display_name()))
            .collect()
    }

    /// It’s important to use the same type of identities for both display and selection purposes, rather than relying solely on tags for judgment.
    pub(super) fn active_type(&self) -> Option<&str> {
        self.active.as_deref()
    }

    /// Draw the view handle retained by the plugin.
    pub(super) fn view(&self) -> Option<gpui_kit::AnyView> {
        self.active_form().map(|form| form.instance.view())
    }

    /// The operations related to saving and detecting data can only be modified by the owner.
    pub(super) fn busy(&self) -> bool {
        self.active_form()
            .is_some_and(|form| form.phase != Phase::Idle)
    }

    /// Only when the outcome is unknown can a read-back operation be initiated or performed.
    pub(super) fn unknown(&self) -> bool {
        self.active_form()
            .is_some_and(|form| matches!(form.phase, Phase::Unknown | Phase::Reading))
    }

    /// Prevents concurrent checks from occurring on the same host during the read-back process.
    pub(super) fn reading(&self) -> bool {
        self.active_form()
            .is_some_and(|form| form.phase == Phase::Reading)
    }

    /// Users can access the persistent state only after the data is successfully read back.
    pub(super) fn has_readback(&self) -> bool {
        self.active_form()
            .is_some_and(|form| form.readback.is_some())
    }

    /// The status of the test button is determined by both the capabilities of the instance and its actual operating conditions.
    pub(super) fn supports_test(&self) -> bool {
        self.active_form()
            .is_some_and(|form| form.instance.supports_test())
    }

    /// Canceling detection and saving have different meanings, and it is not allowed to interrupt any potentially submitted writes.
    pub(super) fn testing(&self) -> bool {
        self.active_form()
            .is_some_and(|form| form.phase == Phase::Testing)
    }
}

impl ConnectionsPanel {
    /// The combined root is injected into the verified factory; forms will not receive the Root or configuration storage handle.
    pub fn with_host_form_factories(mut self, factories: Arc<HostFormFactories>) -> Self {
        self.plugin_forms.factories = factories;
        self
    }

    /// The new entry retains the existing protocol draft. Select the original instance and the focus again to restore the previous settings.
    pub(super) fn activate_plugin_form(
        &mut self,
        type_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.plugin_forms.write_blocked()
            || self.editor_protocol_locked()
            || self.refuse_conflict_reload_mutation(cx)
        {
            return;
        }
        if self.plugin_forms.active_type() == Some(type_id) {
            return;
        }
        if !self.plugin_forms.forms.contains_key(type_id) {
            let Some(factory) = self.plugin_forms.factories.by_type(type_id) else {
                return;
            };
            let seed = HostFormSeed {
                original: None,
                default_group: self
                    .editor
                    .as_ref()
                    .and_then(|editor| editor.selected_group.clone()),
            };
            let mut instance = match factory.create(&seed, window, cx) {
                Ok(instance) => instance,
                Err(error) => {
                    self.status = Some(error.public_message().to_owned());
                    cx.notify();
                    return;
                }
            };
            instance.set_enabled(
                self.recovery.mode
                    != kerminal_core::model::preferences::ConfigurationMode::ReadOnlyRecovery,
                window,
                cx,
            );
            self.plugin_forms.generation = self.plugin_forms.generation.wrapping_add(1);
            self.plugin_forms.forms.insert(
                type_id.to_owned(),
                HostedForm {
                    factory,
                    instance,
                    original: None,
                    host_id: HostId::new(),
                    generation: self.plugin_forms.generation,
                    phase: Phase::Idle,
                    cancellation: None,
                    pending_save: None,
                    readback: None,
                },
            );
        }
        self.reset_connection_probe();
        self.cancel_local_host_background_requests();
        self.invalidate_host_file_picker();
        self.plugin_forms.deactivate();
        self.plugin_forms.active = Some(type_id.to_owned());
        self.status = None;
        self.plugin_forms.focus_active(window, cx);
        cx.notify();
    }

    /// The editing process always reads the configuration again based on the host ID, to avoid generating write candidates from old navigation snapshots.
    pub fn begin_edit_plugin_host(
        &mut self,
        host_id: HostId,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editor_open() || self.refuse_host_editor_replacement(cx) {
            return;
        }
        self.start_plugin_host_load(host_id, cx);
    }

    /// If the read operation fails, keep the same target unchanged. This helps prevent changes in navigation choices during retries.
    pub(super) fn retry_plugin_host_load(&mut self, cx: &mut Context<Self>) {
        if self.plugin_forms.loading_error.is_none() {
            return;
        }
        if let Some(host_id) = self.plugin_forms.loading.clone() {
            self.start_plugin_host_load(host_id, cx);
        }
    }

    /// Each time a read operation is performed, a new generation of results is used. Old results cannot be accepted after they have been closed or tried again.
    fn start_plugin_host_load(&mut self, host_id: HostId, cx: &mut Context<Self>) {
        self.plugin_forms.generation = self.plugin_forms.generation.wrapping_add(1);
        let generation = self.plugin_forms.generation;
        self.plugin_forms.loading = Some(host_id.clone());
        self.plugin_forms.loading_error = None;
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let target = host_id.clone();
            let result = executor.run(move |_| async move { hosts.load_plugin_host(&target).await }).await;
            let _ = this.update_in(cx, |panel, window, cx| {
                if panel.plugin_forms.generation != generation || panel.plugin_forms.loading.as_ref() != Some(&host_id) { return; }
                let result = result.and_then(|host| host.ok_or_else(|| AppError::not_found("插件主机不存在")));
                match result {
                    Ok(host) if host.is_available() => {
                        if let Some(factory) = panel.plugin_forms.factories.get(&host.provider_id, &host.type_id) {
                            let seed = HostFormSeed { original: Some(host.clone()), default_group: host.group_id.clone() };
                            match factory.create(&seed, window, cx) {
                                Ok(mut instance) => {
                                    instance.set_enabled(
                                        panel.recovery.mode != kerminal_core::model::preferences::ConfigurationMode::ReadOnlyRecovery,
                                        window,
                                        cx,
                                    );
                                    let type_id = host.type_id.clone();
                                    panel.plugin_forms.forms.insert(type_id.clone(), HostedForm {
                                        factory, instance, original: Some(host), host_id,
                                        generation, phase: Phase::Idle, cancellation: None,
                                        pending_save: None, readback: None,
                                    });
                                    panel.plugin_forms.loading = None;
                                    panel.plugin_forms.active = Some(type_id);
                                    panel.status = None;
                                    panel.plugin_forms.focus_active(window, cx);
                                }
                                Err(error) => panel.plugin_forms.loading_error = Some(error.public_message().to_owned()),
                            }
                        } else {
                            panel.plugin_forms.loading_error = Some(crate::locale::text("插件主机表单不可用。", "The plugin host form is unavailable.").to_string());
                        }
                    }
                    Ok(_) => panel.plugin_forms.loading_error = Some(crate::locale::text("插件主机配置不可用。", "The plugin host configuration is unavailable.").to_string()),
                    Err(error) => panel.plugin_forms.loading_error = Some(error.public_message().to_owned()),
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    /// The test uses unsaved inputs and cancels them. It is not allowed to overwrite the fields of this instance before completion.
    pub(super) fn test_plugin_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(type_id) = self.plugin_forms.active.clone() else {
            return;
        };
        let Some(form) = self.plugin_forms.forms.get_mut(&type_id) else {
            return;
        };
        if form.phase == Phase::Testing {
            if let Some(cancel) = &form.cancellation {
                cancel.cancel();
            }
            return;
        }
        if form.phase != Phase::Idle || !form.instance.supports_test() {
            return;
        }
        let operation = match form.instance.begin_test(cx) {
            Ok(operation) => operation,
            Err(error) => {
                self.status = Some(error.public_message().to_owned());
                cx.notify();
                return;
            }
        };
        let generation = form.generation;
        let cancel = CancellationToken::new();
        form.cancellation = Some(cancel.clone());
        form.phase = Phase::Testing;
        form.instance.set_enabled(false, window, cx);
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor.run_cancellable(cancel.clone(), operation).await;
            let _ = this.update_in(cx, |panel, window, cx| {
                let is_active = panel.plugin_forms.active.as_deref() == Some(type_id.as_str());
                let Some(form) = panel.plugin_forms.forms.get_mut(&type_id) else {
                    return;
                };
                if form.generation != generation || form.phase != Phase::Testing {
                    return;
                }
                form.phase = Phase::Idle;
                form.cancellation = None;
                form.instance.set_enabled(true, window, cx);
                if is_active {
                    panel.status = Some(if cancel.is_cancelled() {
                        crate::locale::text("测试已取消。", "Test cancelled.").to_string()
                    } else {
                        match result {
                            Ok(()) => {
                                crate::locale::text("测试成功。", "Test succeeded.").to_string()
                            }
                            Err(error) => {
                                kerminal_core::plugin_ports::plugin_business_error(&error)
                                    .map(|business| business.message().to_owned())
                                    .unwrap_or_else(|| error.public_message().to_owned())
                            }
                        }
                    });
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Pre-allocate an ID and freeze the candidate objects before executing the CAS operation. For unknown results, keep the original candidate for precise recovery.
    pub(super) fn save_plugin_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving
            || self.plugin_forms.write_blocked()
            || self.recovery.mode
                == kerminal_core::model::preferences::ConfigurationMode::ReadOnlyRecovery
        {
            return;
        }
        let Some(type_id) = self.plugin_forms.active.clone() else {
            return;
        };
        let Some(form) = self.plugin_forms.forms.get_mut(&type_id) else {
            return;
        };
        if form.phase != Phase::Idle {
            return;
        }
        let mut draft = match form.instance.snapshot(cx) {
            Ok(draft) => draft,
            Err(error) => {
                self.status = Some(error.public_message().to_owned());
                cx.notify();
                return;
            }
        };
        if draft.provider_id != form.factory.provider_id()
            || draft.type_id != form.factory.type_id()
            || draft.id.as_ref().is_some_and(|id| id != &form.host_id)
        {
            self.status = Some(
                crate::locale::text(
                    "插件表单返回的主机身份不匹配。",
                    "The plugin form returned an invalid host identity.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        draft.id = Some(form.host_id.clone());
        let prepare = match form.instance.begin_prepare(cx) {
            Ok(prepare) => prepare,
            Err(error) => {
                self.status = Some(error.public_message().to_owned());
                cx.notify();
                return;
            }
        };
        let baseline = form.original.as_ref().map(|host| host.revision.clone());
        let generation = form.generation;
        form.pending_save = Some(PendingSave {
            candidate: draft.clone(),
            baseline: baseline.clone(),
        });
        form.readback = None;
        form.phase = Phase::Saving;
        form.instance.set_enabled(false, window, cx);
        self.saving = true;
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move {
                    let draft = prepare(draft, cancel).await?;
                    let result = hosts.save_plugin_host(draft.clone(), baseline).await;
                    Ok((draft, result))
                })
                .await;
            let _ = this.update_in(cx, |panel, window, cx| {
                let Some(form) = panel.plugin_forms.forms.get_mut(&type_id) else {
                    return;
                };
                if form.generation != generation || form.phase != Phase::Saving {
                    return;
                }
                panel.saving = false;
                let result = match result {
                    Ok((candidate, result)) => {
                        if let Some(pending) = form.pending_save.as_mut() {
                            pending.candidate = candidate;
                        }
                        result
                    }
                    Err(error) => Err(error),
                };
                match result {
                    Ok(host)
                        if host.id == form.host_id
                            && host.provider_id == form.factory.provider_id()
                            && host.type_id == type_id =>
                    {
                        form.phase = Phase::Idle;
                        form.pending_save = None;
                        panel.finish_plugin_form_save(host, window, cx);
                    }
                    Ok(_) => {
                        form.phase = Phase::Unknown;
                        panel.status = Some(
                            crate::locale::text(
                                "保存回执身份异常，请读回核对。",
                                "The save receipt identity is invalid. Read back the host.",
                            )
                            .to_string(),
                        );
                    }
                    Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
                        form.phase = Phase::Unknown;
                        panel.status = Some(
                            crate::locale::text(
                                "保存结果未知，请按原主机读回核对。",
                                "The save outcome is unknown. Read back the original host.",
                            )
                            .to_string(),
                        );
                    }
                    Err(error) => {
                        form.phase = Phase::Idle;
                        form.pending_save = None;
                        form.instance.set_enabled(true, window, cx);
                        panel.status = Some(error.public_message().to_owned());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Only after confirming the receipt will the form be closed, and notifications will be sent to update the navigation interface. This ensures that the acceptance of the request is recognized as complete before the action is saved.
    fn finish_plugin_form_save(
        &mut self,
        host: PluginHost,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host_id = host.id;
        self.close_unified_editor(window, cx);
        cx.emit(ConnectionsEvent::PluginHostSaved { host_id });
        self.reload(cx);
    }

    /// The unknown result can only read the original ID; the corresponding gate will be automatically removed only when it matches the candidate or is confirmed to be the baseline.
    pub(super) fn readback_plugin_form(&mut self, cx: &mut Context<Self>) {
        let Some(type_id) = self.plugin_forms.active.clone() else {
            return;
        };
        let Some(form) = self.plugin_forms.forms.get_mut(&type_id) else {
            return;
        };
        if form.phase != Phase::Unknown {
            return;
        }
        form.phase = Phase::Reading;
        form.readback = None;
        let generation = form.generation;
        let host_id = form.host_id.clone();
        let hosts = self.hosts.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor.run(move |_| async move { hosts.load_plugin_host(&host_id).await }).await;
            let _ = this.update_in(cx, |panel, window, cx| {
                let Some(form) = panel.plugin_forms.forms.get_mut(&type_id) else { return; };
                if form.generation != generation || form.phase != Phase::Reading { return; }
                form.phase = Phase::Unknown;
                match result {
                    Ok(readback) => {
                        let Some(pending) = form.pending_save.as_ref() else { return; };
                        let same_as_candidate = readback.as_ref().is_some_and(|host| plugin_readback_matches(host, &pending.candidate, pending.baseline.as_ref()));
                        let same_as_baseline = match (&readback, &pending.baseline) {
                            (None, None) => true,
                            (Some(host), Some(baseline)) => &host.revision == baseline,
                            _ => false,
                        };
                        if same_as_candidate {
                            form.phase = Phase::Idle;
                            form.pending_save = None;
                            if let Some(host) = readback { panel.finish_plugin_form_save(host, window, cx); }
                        } else if same_as_baseline {
                            form.phase = Phase::Idle;
                            form.pending_save = None;
                            form.instance.set_enabled(true, window, cx);
                            panel.status = Some(crate::locale::text("读回仍为保存前状态，可以重试。", "The stored host is unchanged; retry is available.").to_string());
                        } else {
                            form.readback = Some(readback);
                            panel.status = Some(crate::locale::text("读回配置与保存候选不同，可采用当前存储状态。", "The stored host differs from the candidate. You can adopt the stored state.").to_string());
                        }
                    }
                    Err(error) => panel.status = Some(error.public_message().to_owned()),
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    /// Users can now choose to read the data back directly, thereby avoiding any unnecessary processing for unknown submissions. When the type of submission changes, the old form should be closed to prevent new configurations from being applied in the wrong way.
    pub(super) fn use_plugin_readback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(type_id) = self.plugin_forms.active.clone() else {
            return;
        };
        let Some(form) = self.plugin_forms.forms.get_mut(&type_id) else {
            return;
        };
        if form.phase != Phase::Unknown {
            return;
        }
        let Some(readback) = form.readback.take() else {
            return;
        };
        if let Some(host) = readback {
            if host.provider_id != form.factory.provider_id()
                || host.type_id != type_id
                || !host.is_available()
            {
                form.phase = Phase::Idle;
                form.pending_save = None;
                self.finish_plugin_form_save(host, window, cx);
                self.status = Some(
                    crate::locale::text(
                        "已采用当前存储状态。主机类型或提供方已变化，可从列表重新打开。",
                        "The stored state was adopted. The host type or provider changed; reopen it from the list.",
                    )
                    .to_string(),
                );
                cx.notify();
                return;
            }
            let seed = HostFormSeed {
                original: Some(host.clone()),
                default_group: host.group_id.clone(),
            };
            match form.factory.create(&seed, window, cx) {
                Ok(mut instance) => {
                    instance.set_enabled(
                        self.recovery.mode
                            != kerminal_core::model::preferences::ConfigurationMode::ReadOnlyRecovery,
                        window,
                        cx,
                    );
                    form.instance = instance;
                    form.original = Some(host);
                    form.phase = Phase::Idle;
                    form.pending_save = None;
                    self.status = None;
                }
                Err(error) => {
                    form.phase = Phase::Idle;
                    form.pending_save = None;
                    self.finish_plugin_form_save(host, window, cx);
                    self.status = Some(error.public_message().to_owned());
                }
            }
        } else {
            form.phase = Phase::Idle;
            form.pending_save = None;
            self.close_unified_editor(window, cx);
        }
        cx.notify();
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/plugin_host_form_recovery.rs"]
mod tests;

/// The readback must match the host identity, common fields, and decoded configurations. It cannot rely solely on the “revision” field to determine whether a candidate has been successfully submitted.
fn plugin_readback_matches(
    host: &PluginHost,
    draft: &PluginHostDraft,
    baseline: Option<&ConfigRevision>,
) -> bool {
    draft.id.as_ref() == Some(&host.id)
        && host.provider_id == draft.provider_id
        && host.type_id == draft.type_id
        && host.name == draft.name.trim()
        && host.group_id == draft.group_id
        && host.sort_order == draft.sort_order
        && host.configuration_version == draft.configuration_version
        && host.configuration.as_ref() == Some(&draft.configuration)
        && baseline != Some(&host.revision)
}

#[cfg(feature = "right-rail-acceptance")]
impl ConnectionsPanel {
    /// For native acceptance, the plugin host type needs to be selected. Use the same production entry point as used in the protocol section; do not create a separate form entry directly.
    pub fn acceptance_activate_plugin_form(
        &mut self,
        type_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.activate_plugin_form(type_id, window, cx);
    }

    /// Returns the identity of the activity form, its stage, control values, and panel text. If the form is not open, it returns an empty value.
    pub fn acceptance_plugin_form_snapshot(&self, cx: &App) -> Option<serde_json::Value> {
        let type_id = self.plugin_forms.active.as_ref()?;
        let form = self.plugin_forms.forms.get(type_id)?;
        let phase = match form.phase {
            Phase::Idle => "idle",
            Phase::Testing => "testing",
            Phase::Saving => "saving",
            Phase::Unknown => "unknown",
            Phase::Reading => "reading",
        };
        Some(serde_json::json!({
            "typeId": type_id,
            "hostId": form.host_id.as_str(),
            "phase": phase,
            "writeBlocked": self.plugin_forms.write_blocked(),
            "status": self.status,
            "form": form.instance.acceptance_snapshot(cx).unwrap_or(serde_json::Value::Null),
        }))
    }

    /// Write to active forms using the schema pointer. By default, all requests are rejected; only those forms that meet acceptance criteria will be accepted.
    pub fn acceptance_plugin_form_set_field(
        &mut self,
        path: &str,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> kerminal_core::AppResult<()> {
        let Some(type_id) = self.plugin_forms.active.clone() else {
            return Err(AppError::not_found("插件主机表单未打开"));
        };
        let form = self
            .plugin_forms
            .forms
            .get_mut(&type_id)
            .ok_or_else(|| AppError::not_found("插件主机表单实例不存在"))?;
        form.instance.acceptance_set_field(path, value, window, cx)
    }

    /// Click the “Production Testing” button through the same interface. Asynchronous notifications are confirmed by the panel status and the frozen controls involved.
    pub fn acceptance_plugin_form_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.test_plugin_form(window, cx);
    }

    /// By clicking the “Production and Storage” button, the processes related to Vault preparation and CAS management will still be handled by the official service.
    pub fn acceptance_plugin_form_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_plugin_form(window, cx);
    }
}
