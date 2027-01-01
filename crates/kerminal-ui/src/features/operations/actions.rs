//! Call the application use case through the operation button and apply the receipt according to the target generation.
//!
//! @author kongweiguang

use gpui_kit::Context;
use kerminal_application::{
    AppError, PublicErrorCode,
    operations::{
        ContainerLogs, ManagedPortForwardSnapshot, PortForwardDefinition, ServerInfoQuery,
        ServerInfoTier, TmuxCapability, TmuxCreateRequest,
    },
};
use kerminal_domain::files::{FileEndpoint, RemotePath};
use kerminal_domain::identity::HostId;
use kerminal_domain::operations::{
    ComposeAction, ComposeProjectTarget, ContainerListQuery, ContainerRuntime, ContainerTarget,
    ForwardState, PortForwardConfig, ServerInfoSnapshot, ServerInfoTarget, TmuxMutationReceipt,
    TmuxTarget,
};
use tokio_util::sync::CancellationToken;

use super::{
    ContainerPanelContext, ContainerReadKind, OperationsEvent, OperationsSection, OperationsView,
    TmuxDetailState,
    container_mutation::{ContainerOperation, ContainerOperationOutcome},
    container_panel::ContainerPanelActionTicket,
    forms::{ForwardFormTransition, container_command, forward_config, next_forward_form_open},
    state::{
        ContainerMutationRequest, LoadTicket, TmuxKilledDetailGuard, TmuxMutationIdentity,
        run_cancellable_request, run_section_request,
    },
};

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct ServerMonitorTierRequest {
    ticket: LoadTicket,
    target: ServerInfoTarget,
    tier: ServerInfoTier,
    operations: std::sync::Arc<kerminal_application::operations::OperationsService>,
    executor: kerminal_application::ApplicationTaskExecutor,
}

/// The write operation freezes the host where the form is stored, as well as the editing baseline. After the target is switched, results can only be reported to the same form.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ForwardFormIdentity {
    host_id: HostId,
    edit_expected: Option<PortForwardDefinition>,
    transient_id: Option<String>,
}

/// If the original form is still available, it will be given priority for feedback. If the form has been closed, only the results of the current target can be entered into the workspace.
///
/// @author kongweiguang
fn forward_save_error_is_relevant(
    original_form_matches: bool,
    another_form_open: bool,
    original_target_active: bool,
) -> bool {
    original_form_matches || (!another_form_open && original_target_active)
}

/// When saving an unknown item, first verify the original ID. Only if the verification still fails will a prompt be displayed. This prevents retaining expired errors after successful read-back.
///
/// @author kongweiguang
fn report_forward_save_error_immediately(code: PublicErrorCode) -> bool {
    code != PublicErrorCode::OutcomeUnknown
}

impl OperationsView {
    /// Errors are only sent to the workspace that still displays the original target. Late acknowledgments do not represent the operation results of the new host.
    ///
    /// @author kongweiguang
    fn notify_forward_error(&self, message: String, generation: u64, cx: &mut Context<Self>) {
        if self.active && self.target_generation == generation {
            cx.emit(OperationsEvent::ForwardError { message });
        }
    }

    /// During periods of high activity, the form cannot be reopened. The original host and the edited baseline together determine which versions of the form are visible during this time.
    ///
    /// @author kongweiguang
    fn forward_form_identity(&self) -> Option<ForwardFormIdentity> {
        if !self.is_forward_form_open() {
            return None;
        }
        Some(ForwardFormIdentity {
            host_id: self.forward_form_host_id()?,
            edit_expected: self.forward_edit_expected.clone(),
            transient_id: self.forward_edit_transient_id.clone(),
        })
    }

    /// There is an error in the operation: the target form cannot be switched without hiding the currently open form. Additionally, old feedback forms cannot be transferred to the new form.
    ///
    /// @author kongweiguang
    fn notify_forward_save_error(
        &self,
        message: String,
        generation: u64,
        original_form_matches: bool,
        cx: &mut Context<Self>,
    ) {
        if forward_save_error_is_relevant(
            original_form_matches,
            self.is_forward_form_open(),
            self.active && self.target_generation == generation,
        ) {
            cx.emit(OperationsEvent::ForwardError { message });
        }
    }
    /// The new write operation first clears the old feedback, and then creates a cancel token held by the view. Errors cannot be masked by previous successful notifications.
    ///
    /// @author kongweiguang
    fn begin_operation_mutation(&mut self) -> CancellationToken {
        self.status = None;
        self.status_is_success = false;
        let cancellation = CancellationToken::new();
        self.mutation_cancellation = Some(cancellation.clone());
        cancellation
    }

    /// The busy state is only released after the use case returns a result or confirms the cancelation, to prevent users from mistakenly thinking that the remote command has stopped.
    ///
    /// @author kongweiguang
    fn finish_operation_mutation(&mut self) {
        self.mutation_cancellation = None;
        self.busy = false;
    }

    /// Successfully resolved the unified writing error issue. The notification has been cleared, and the corresponding status flag has been updated. This prevents the failure notification from being affected by previous successful states.
    ///
    /// @author kongweiguang
    fn set_error_status(&mut self, message: impl Into<String>) {
        self.status = Some(message.into());
        self.status_is_success = false;
    }

    /// Unify the lifecycle of Compose change tasks: shared cancellation tokens, dirty target registration, acknowledgment convergence, and post-write refreshing.
    ///
    /// @author kongweiguang
    fn spawn_container_mutation<T, F, Fut, M>(
        &mut self,
        operation: ContainerOperation,
        target_host: Option<HostId>,
        target_runtime: ContainerRuntime,
        run: F,
        map_outcome: M,
        cx: &mut Context<Self>,
    ) where
        T: Send + 'static,
        F: FnOnce(
                std::sync::Arc<kerminal_application::operations::OperationsService>,
                CancellationToken,
            ) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = Result<T, AppError>> + Send + 'static,
        M: FnOnce(Result<T, AppError>, bool) -> ContainerOperationOutcome + 'static,
    {
        self.busy = true;
        let request_cancellation = self.begin_operation_mutation();
        let cancellation_status = request_cancellation.clone();
        let operations = self.operations.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(request_cancellation, move |cancel| run(operations, cancel))
                .await;
            let cancellation_requested = cancellation_status.is_cancelled();
            cx.update(|app| {
                let _ = this.update(app, |view, cx| {
                    view.finish_operation_mutation();
                    let current_host = view.host_target.clone();
                    let current_runtime = view.runtime;
                    let target_is_current = view.dirty_targets.container_mutation_completed(
                        target_host.clone(),
                        target_runtime,
                        &current_host,
                        current_runtime,
                    );
                    let outcome = map_outcome(result, cancellation_requested);
                    view.container_mutations.complete(&operation, outcome);
                    view.refresh_container_after_mutation(
                        target_is_current,
                        target_host,
                        target_runtime,
                        cx,
                    );
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// Unified orchestration of tmux write operation lifecycle: Freeze the complete target and view generations. Requests are delivered according to the target's ownership or stored in bounded storage.
    ///
    /// @author kongweiguang
    fn spawn_tmux_mutation<T, F, Fut, A>(
        &mut self,
        frozen_target: TmuxTarget,
        identity: TmuxMutationIdentity,
        run: F,
        apply_result: A,
        cx: &mut Context<Self>,
    ) where
        T: Send + 'static,
        F: FnOnce(
                std::sync::Arc<kerminal_application::operations::OperationsService>,
                TmuxTarget,
                CancellationToken,
            ) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = Result<T, AppError>> + Send + 'static,
        A: FnOnce(
                &mut Self,
                &Result<T, AppError>,
                bool,
                bool,
                &mut Context<Self>,
            ) -> Option<String>
            + 'static,
    {
        self.busy = true;
        let request_cancellation = self.begin_operation_mutation();
        let cancellation_status = request_cancellation.clone();
        let task_target = frozen_target.clone();
        let tmux_view_generation = self.tmux_view_generation;
        let operations = self.operations.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(request_cancellation, move |cancel| {
                    run(operations, task_target, cancel)
                })
                .await;
            let cancellation_requested = cancellation_status.is_cancelled();
            cx.update(|app| {
                let _ = this.update(app, |view, cx| {
                    view.finish_operation_mutation();
                    let current_target = view.tmux_target();
                    let current_view_generation = view.tmux_view_generation;
                    let disposition = view.dirty_targets.tmux_mutation_completed(
                        frozen_target.clone(),
                        &current_target,
                        tmux_view_generation,
                        current_view_generation,
                    );
                    let receipt = apply_result(
                        view,
                        &result,
                        cancellation_requested,
                        disposition.update_current_view,
                        cx,
                    );
                    view.apply_tmux_mutation_receipt(&frozen_target, identity, receipt);
                    if disposition.refresh_current_target {
                        view.load_tmux(cx);
                    }
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// Unified orchestration of container details/logs/resources read-only requests: sharing the same host generation, panel context, request tickets, and cleanup processes.
    ///
    /// @author kongweiguang
    fn spawn_container_detail_read<T, F, Fut, A>(
        &mut self,
        ticket: super::state::LatestRequestTicket,
        is_inspect: bool,
        run: F,
        apply_result: A,
        cx: &mut Context<Self>,
    ) where
        T: Send + 'static,
        F: FnOnce(
                std::sync::Arc<kerminal_application::operations::OperationsService>,
                CancellationToken,
            ) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = kerminal_application::AppResult<T>> + Send + 'static,
        A: FnOnce(&mut Self, kerminal_application::AppResult<Option<T>>) + 'static,
    {
        let host_generation = self.target_generation;
        let container_generation = self.container_generation;
        let panel_context = self.container_panel_context.clone();
        let operation_cancellation = ticket.cancellation.clone();
        let operations = self.operations.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |app_cancel| {
                    run_cancellable_request(app_cancel, operation_cancellation, move |cancel| {
                        run(operations, cancel)
                    })
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |view, cx| {
                    let request_state = if is_inspect {
                        &mut view.container_inspect_request
                    } else {
                        &mut view.container_output_request
                    };
                    if view.target_generation != host_generation
                        || view.container_generation != container_generation
                        || !super::container_panel::same_read_context_scope(
                            view.container_panel_context.as_ref(),
                            panel_context.as_ref(),
                        )
                        || !request_state.is_current(&ticket)
                    {
                        return;
                    }
                    request_state.complete(&ticket);
                    apply_result(view, result);
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// Unify the scheduling of tmux windows/split pane read-only requests: Use the same `tmux_details.generation` gate, cancel tokens, and handle errors during cleanup.
    ///
    /// @author kongweiguang
    fn spawn_tmux_detail_read<T, F, Fut, A>(
        &mut self,
        generation: u64,
        cancellation: CancellationToken,
        run: F,
        apply_result: A,
        cx: &mut Context<Self>,
    ) where
        T: Send + 'static,
        F: FnOnce(
                std::sync::Arc<kerminal_application::operations::OperationsService>,
                TmuxTarget,
                CancellationToken,
            ) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = kerminal_application::AppResult<T>> + Send + 'static,
        A: FnOnce(&mut Self, kerminal_application::AppResult<Option<T>>) + 'static,
    {
        let target = self.tmux_target();
        let operations = self.operations.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |app_cancel| {
                    run_cancellable_request(app_cancel, cancellation, move |cancel| {
                        run(operations, target, cancel)
                    })
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |view, cx| {
                    if view.tmux_details.generation != generation {
                        return;
                    }
                    view.tmux_details.cancellation = None;
                    apply_result(view, result);
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// Unify the scheduling of port forwarding operations such as start, stop, retry, and deletion: share cancel tokens, reset error types, and refresh after writing lists.
    ///
    /// @author kongweiguang
    fn spawn_forward_action<T, F, Fut, M>(&mut self, run: F, map_outcome: M, cx: &mut Context<Self>)
    where
        T: Send + 'static,
        F: FnOnce(
                std::sync::Arc<kerminal_application::operations::OperationsService>,
                CancellationToken,
            ) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = Result<T, AppError>> + Send + 'static,
        M: FnOnce(Result<T, AppError>, bool) -> Result<String, String> + 'static,
    {
        self.busy = true;
        let cancellation = self.begin_operation_mutation();
        let target_generation = self.target_generation;
        let cancellation_status = cancellation.clone();
        let operations = self.operations.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |cancel| run(operations, cancel))
                .await;
            let cancellation_requested = cancellation_status.is_cancelled();
            cx.update(|app| {
                let _ = this.update(app, |view, cx| {
                    view.finish_operation_mutation();
                    match map_outcome(result, cancellation_requested) {
                        Ok(message) => view.set_forward_success_notice(message),
                        Err(message) => {
                            view.set_error_status(message.clone());
                            view.notify_forward_error(message, target_generation, cx);
                        }
                    }
                    view.load_forwards(cx);
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// Normal successes are directly reflected in the list row status, and no permanent success cards are inserted at the bottom or in the main text to disrupt the layout.
    ///
    /// @author kongweiguang
    fn set_forward_success_notice(&mut self, _message: String) {
        self.status = None;
        self.status_is_success = false;
    }

    /// Cancel only sends collaboration requests; when the command result has no acknowledgment, it is still necessary to read the original target to confirm the actual status.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_operation_mutation(&mut self, cx: &mut Context<Self>) {
        let Some(cancellation) = self.mutation_cancellation.as_ref() else {
            return;
        };
        cancellation.cancel();
        self.status = Some(
            crate::locale::text(
                "已请求取消；命令完成状态尚未确认，正在等待回执。",
                "Cancellation requested; waiting for the command result to confirm its state.",
            )
            .to_string(),
        );
        self.status_is_success = false;
        cx.notify();
    }

    /// Keep using a single serial backend driver; pass the actual `Option<Instant>` value to the
    /// detector. Avoid causing permanent changes in the sampled state due to boolean inversion. For
    /// continuous failures, implement an exponential backoff mechanism: 3 seconds, 6 seconds, 12
    /// seconds, 30 seconds. After manual refreshing by the user, reset the sampling timer to
    /// prevent sudden encounters with periodic ticks.
    ///
    /// @author kongweiguang
    pub(super) fn start_server_monitor(&mut self, cx: &mut Context<Self>) {
        if self.server_monitor_started || !self.active || !self.server_section_visible() {
            return;
        }
        self.server_monitor_started = true;
        let cancellation = self.server_monitor_cancellation.clone();
        cx.spawn(async move |this, cx| {
            let mut observed_revision = None;
            let mut observed_generation = None;
            let mut observed_immediate_revision = None;
            let mut observed_manual_refresh_revision = None;
            let mut observed_panel_active = false;
            let mut observed_section_visible = false;
            let mut last_sampled: Option<Instant> = None;
            loop {
                let Some(configuration) = this
                    .update(cx, |view, _| view.server_monitor_configuration())
                    .ok()
                else {
                    break;
                };
                if cancellation.is_cancelled() {
                    break;
                }
                if configuration.manual_refresh_revision != 0
                    && observed_manual_refresh_revision
                        != Some(configuration.manual_refresh_revision)
                {
                    observed_manual_refresh_revision = Some(configuration.manual_refresh_revision);
                    observed_revision = Some(configuration.revision);
                    observed_generation = Some(configuration.server_generation);
                    observed_immediate_revision = Some(configuration.immediate_revision);
                    observed_panel_active = configuration.panel_active;
                    observed_section_visible = configuration.server_section_visible;
                    last_sampled = Some(Instant::now());
                } else if observed_revision != Some(configuration.revision) {
                    observed_revision = Some(configuration.revision);
                    if last_sampled.is_some() {
                        last_sampled = Some(Instant::now());
                    }
                }
                let immediate = server_sample_is_immediate(
                    &configuration,
                    observed_generation,
                    observed_immediate_revision,
                    observed_panel_active,
                    observed_section_visible,
                    last_sampled,
                );
                let interval = configuration
                    .interval
                    .period(configuration.panel_active)
                    .and_then(|base| {
                        server_monitor_backoff_delay(base, configuration.consecutive_failures)
                    });
                let due = immediate
                    || interval.is_some_and(|interval| {
                        last_sampled.map_or(configuration.panel_active, |sampled| {
                            sampled.elapsed() >= interval
                        })
                    });

                if due && configuration.server_section_visible {
                    let tiers = this
                        .update(cx, |view, _| {
                            view.server_monitor_tiers(
                                configuration.server_generation,
                                configuration.revision,
                            )
                        })
                        .ok()
                        .flatten();
                    if let Some(tiers) = tiers {
                        for tier in tiers {
                            let request = this
                                .update(cx, |view, _| {
                                    view.begin_server_monitor_tier(
                                        configuration.server_generation,
                                        configuration.revision,
                                        tier,
                                    )
                                })
                                .ok()
                                .flatten();
                            let Some(request) = request else {
                                break;
                            };
                            let ticket = request.ticket.clone();
                            let result = run_server_tier_request(request).await;
                            let continue_sampling = matches!(&result, Ok(Some(_)));
                            let _ = this.update(cx, |view, cx| {
                                view.apply_server_tier_result(ticket, result, cx);
                            });
                            if !continue_sampling {
                                break;
                            }
                        }
                    }
                    observed_generation = Some(configuration.server_generation);
                    observed_immediate_revision = Some(configuration.immediate_revision);
                    observed_panel_active = configuration.panel_active;
                    observed_section_visible = configuration.server_section_visible;
                    last_sampled = Some(Instant::now());
                    continue;
                }

                observed_generation = Some(configuration.server_generation);
                observed_immediate_revision = Some(configuration.immediate_revision);
                observed_panel_active = configuration.panel_active;
                observed_section_visible = configuration.server_section_visible;
                let wait = if !configuration.server_section_visible || interval.is_none() {
                    Duration::from_secs(24 * 60 * 60)
                } else {
                    interval
                        .unwrap_or(Duration::from_secs(24 * 60 * 60))
                        .saturating_sub(
                            last_sampled
                                .map(|sampled| sampled.elapsed())
                                .unwrap_or(Duration::ZERO),
                        )
                };
                let wake = configuration.wake.clone();
                let timer = cx.background_executor().timer(wait);
                match cancellation
                    .run_until_cancelled(wake.run_until_cancelled(timer))
                    .await
                {
                    None => break,
                    Some(None) => continue,
                    Some(Some(())) => {}
                }
            }
        })
        .detach();
    }

    /// Target switching and automatic sampling are processed independently for each server generation. When there is no snapshot for the first time, it is combined into a single full collection, avoiding three consecutive connections.
    ///
    /// @author kongweiguang
    fn server_monitor_tiers(&self, generation: u64, revision: u64) -> Option<Vec<ServerInfoTier>> {
        if self.server_monitor_revision != revision
            || !self.server_section_visible()
            || self.server_generation != generation
            || self.server.is_loading()
        {
            return None;
        }
        Some(plan_server_monitor_tiers(self.server.data(), unix_now_ms()))
    }

    /// Review the targets and in-transit status before starting each level. When there are existing snapshots, use the background silent refresh function to avoid flashing the status indicator as “Loading”.
    ///
    /// @author kongweiguang
    fn begin_server_monitor_tier(
        &mut self,
        generation: u64,
        revision: u64,
        tier: ServerInfoTier,
    ) -> Option<ServerMonitorTierRequest> {
        if self.server_monitor_revision != revision
            || !self.server_section_visible()
            || self.server_generation != generation
            || self.server.is_loading()
        {
            return None;
        }
        Some(ServerMonitorTierRequest {
            ticket: self.server.begin_background(generation),
            target: self.server_info_target.clone(),
            tier,
            operations: self.operations.clone(),
            executor: self.executor.clone(),
        })
    }

    /// Merge the real-time sampling levels together, and only accept results from the current server target tickets. If successful, reset the retry counter; if failed, increment it.
    ///
    /// @author kongweiguang
    fn apply_server_tier_result(
        &mut self,
        ticket: LoadTicket,
        result: kerminal_application::AppResult<Option<ServerInfoSnapshot>>,
        cx: &mut Context<Self>,
    ) {
        if self.server_generation != ticket.target_generation || !self.server.is_current(&ticket) {
            return;
        }
        match result {
            Ok(Some(snapshot)) => {
                let merged = merge_server_info_snapshot(self.server.data().cloned(), snapshot);
                if !self
                    .server_history
                    .complete_if_current(&mut self.server, &ticket, merged)
                {
                    return;
                }
                self.server_consecutive_failures = 0;
                self.complete_fixed_data_entrance(OperationsSection::ServerInfo, cx);
            }
            Ok(None) => {
                self.server.cancel(&ticket);
            }
            Err(error) => {
                self.server_consecutive_failures = next_server_monitor_failure_count(
                    self.server_consecutive_failures,
                    error.public_code(),
                );
                self.server
                    .complete(&ticket, Err(error.public_message().to_owned()));
            }
        }
        cx.notify();
    }

    /// The user actively refreshes all levels of caches and explicitly enters the loading state. After this, the timing of the driver’s operations is reset accordingly.
    ///
    /// @author kongweiguang
    pub(super) fn load_server(&mut self, cx: &mut Context<Self>) {
        if !self.active || !self.server_section_visible() {
            return;
        }
        let ticket = self.server.begin(self.server_generation);
        let cancel_request = ticket.cancellation.clone();
        let generation = self.server_generation;
        let target = self.server_info_target.clone();
        let operations = self.operations.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = run_section_request(executor, cancel_request, move |cancel| async move {
                operations.server_info.invalidate(&target).await;
                operations
                    .server_info
                    .snapshot(
                        ServerInfoQuery {
                            target,
                            tier: ServerInfoTier::Full,
                        },
                        cancel,
                    )
                    .await
            })
            .await;
            cx.update(|app| {
                let _ = this.update(app, |view, cx| {
                    if view.server_generation != generation || !view.server.is_current(&ticket) {
                        return;
                    }
                    match result {
                        Ok(Some(snapshot)) => {
                            if !view.server_history.complete_if_current(
                                &mut view.server,
                                &ticket,
                                snapshot,
                            ) {
                                return;
                            }
                            view.server_consecutive_failures = 0;
                            view.notify_server_manual_refresh_completed();
                            view.complete_fixed_data_entrance(OperationsSection::ServerInfo, cx);
                        }
                        Ok(None) => {
                            view.server.cancel(&ticket);
                            cx.notify();
                            return;
                        }
                        Err(error) => {
                            view.server_consecutive_failures = next_server_monitor_failure_count(
                                view.server_consecutive_failures,
                                error.public_code(),
                            );
                            view.server
                                .complete(&ticket, Err(error.public_message().to_owned()));
                            view.notify_server_manual_refresh_completed();
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// The Docker/Podman list is updated independently, and whether the old details are still valid is determined based on the entire target. If there are any failures, the original list remains intact.
    /// @author kongweiguang
    /// The host mode is the only mode that reads the full list; ContainerInfo and unavailable contexts do not trigger host queries.
    ///
    /// @author kongweiguang
    pub(super) fn load_containers(&mut self, cx: &mut Context<Self>) {
        if !self.active
            || matches!(
                self.container_panel_context.as_ref(),
                Some(ContainerPanelContext::Unavailable { .. })
                    | Some(ContainerPanelContext::ContainerInfo { .. })
            )
            || matches!(
                self.container_panel_context.as_ref(),
                Some(ContainerPanelContext::Host { host_id, .. }) if host_id != &self.host_target
            )
            || matches!(
                self.container_panel_context.as_ref(),
                Some(ContainerPanelContext::WorkspaceHost { host_id, .. })
                    if Some(host_id) != self.host_target.as_ref()
            )
        {
            return;
        }
        let ticket = self.containers.begin(self.container_generation);
        let include_stopped = self.container_host.include_stopped();
        let cancel_request = ticket.cancellation.clone();
        let generation = self.container_generation;
        let target_host = self.host_target.clone();
        let runtime = self.runtime;
        let verifies_mutation = self
            .container_mutations
            .needs_refresh(&target_host, runtime);
        let panel_context = self.container_panel_context.clone();
        let query_host = target_host.clone();
        let operations = self.operations.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = run_section_request(executor, cancel_request, move |cancel| async move {
                let rows = operations
                    .containers
                    .list(
                        ContainerListQuery {
                            host_id: query_host.clone(),
                            runtime,
                            include_stopped,
                        },
                        cancel,
                    )
                    .await?;
                let projects = operations
                    .containers
                    .known_compose_projects(&query_host, runtime)?;
                Ok((rows, projects))
            })
            .await;
            cx.update(|app| {
                let _ = this.update(app, |view, cx| {
                    if view.container_generation != generation
                        || !super::container_panel::same_read_context_scope(
                            view.container_panel_context.as_ref(),
                            panel_context.as_ref(),
                        )
                    {
                        return;
                    }
                    match result {
                        Ok(Some((rows, projects))) => {
                            let inspect_target_missing =
                                view.container_inspect.target().is_some_and(|target| {
                                    !rows.iter().any(|row| &row.target == target)
                                });
                            let output_target_missing =
                                view.container_output.target().is_some_and(|target| {
                                    !rows.iter().any(|row| row.target == target.target)
                                });
                            if view.containers.complete(&ticket, Ok(rows)) {
                                view.complete_fixed_data_entrance(
                                    OperationsSection::Containers,
                                    cx,
                                );
                                view.compose_projects = projects;
                                if inspect_target_missing {
                                    view.container_inspect_request.cancel_pending();
                                    view.container_inspect.reset();
                                }
                                if output_target_missing {
                                    view.container_output_request.cancel_pending();
                                    view.container_output.reset();
                                    view.container_output_target_label = None;
                                }
                                if verifies_mutation
                                    || !view.container_mutations.blocks_scope(&target_host, runtime)
                                {
                                    view.dirty_targets
                                        .container_refreshed(&target_host, runtime);
                                }
                                if verifies_mutation {
                                    view.finish_container_mutation_refresh(
                                        &target_host,
                                        runtime,
                                        true,
                                    );
                                }
                            }
                        }
                        Ok(None) => {
                            if view.containers.cancel(&ticket) && verifies_mutation {
                                view.finish_container_mutation_refresh(
                                    &target_host,
                                    runtime,
                                    false,
                                );
                            }
                            cx.notify();
                            return;
                        }
                        Err(error) => {
                            if view
                                .containers
                                .complete(&ticket, Err(error.public_message().to_owned()))
                                && verifies_mutation
                            {
                                view.finish_container_mutation_refresh(
                                    &target_host,
                                    runtime,
                                    false,
                                );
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

    /// The receipt belongs to the original host. If it can still be read currently, check it immediately. Otherwise, keep it in a pending state until the user returns.
    ///
    /// @author kongweiguang
    fn refresh_container_after_mutation(
        &mut self,
        target_is_current: bool,
        host_id: Option<kerminal_domain::identity::HostId>,
        runtime: ContainerRuntime,
        cx: &mut Context<Self>,
    ) {
        if target_is_current
            && self.active
            && !matches!(
                self.container_panel_context,
                Some(
                    ContainerPanelContext::Unavailable { .. }
                        | ContainerPanelContext::ContainerInfo { .. }
                )
            )
        {
            self.load_containers(cx);
        } else {
            self.remember_container_feedback(
                host_id,
                runtime,
                crate::locale::text(
                    "容器操作结果待核对；返回原宿主后将刷新状态。",
                    "The container operation needs verification; its original host will be refreshed when you return.",
                ).to_string(),
            );
        }
    }

    /// Only after a successful read-back will the write operation to the gate be lifted; failures
    /// and unknown results will retain their original semantics and be refreshed separately. After
    /// verification is completed, the corresponding temporary feedback should be cleared, and no
    /// more permanent green success messages will be displayed.
    ///
    /// @author kongweiguang
    fn finish_container_mutation_refresh(
        &mut self,
        host_id: &Option<kerminal_domain::identity::HostId>,
        runtime: ContainerRuntime,
        success: bool,
    ) {
        let Some((outcome, refreshed)) = self
            .container_mutations
            .finish_refresh(host_id, runtime, success)
        else {
            return;
        };
        self.clear_deferred_container_feedback(host_id, runtime);
        let (message, is_error) = container_operation_refresh_feedback(outcome, refreshed);
        if is_error {
            self.status = Some(message);
            self.status_is_success = false;
        } else {
            self.status = None;
            self.status_is_success = false;
        }
    }

    /// Only the snapshots that actually execute `list_sessions` are considered authoritative. When
    /// detection is not available, only the version capability is returned. An empty collection
    /// cannot be read as it does not contain any data, and cannot be used after writing to it.
    /// Otherwise, the opportunity for verification after restoring the capability will be lost. A
    /// successful empty list can still be effectively read; therefore, this target should be
    /// cleared of any dirty data.
    ///
    /// @author kongweiguang
    pub(super) fn tmux_snapshot_confirms_refresh(snapshot: &super::TmuxSnapshot) -> bool {
        snapshot.capability.available
    }

    /// After the attach/detach process is completed in the terminal, a gentle refresh operation is performed. If the system is busy or loading, this operation will be skipped to avoid interrupting any other changes that are currently happening.
    ///
    /// @author kongweiguang
    pub(crate) fn refresh_tmux_if_idle(&mut self, cx: &mut Context<Self>) {
        if self.busy
            || !self.tmux_target_available()
            || self.tmux.phase() == super::state::SectionPhase::Loading
        {
            return;
        }
        self.load_tmux(cx);
    }

    /// The detection and session query functions of tmux only affect the tmux area. When tmux is
    /// not installed, it shows the reasons for the failure instead of indicating a successful
    /// operation. Only when the real session list is successfully read will the data become “dirty”
    /// after writing. Unusable detections do not retain the opportunity for verification after
    /// recovery. After accepting a new snapshot, the identity of the sessions to be confirmed needs
    /// to be rechecked. Sessions that have been exited or recreated must be reselected.
    ///
    /// @author kongweiguang
    pub(super) fn load_tmux(&mut self, cx: &mut Context<Self>) {
        if !self.tmux_target_available() {
            return;
        }
        let ticket = self.tmux.begin(self.target_generation);
        let cancel_request = ticket.cancellation.clone();
        let generation = self.target_generation;
        let target = self.tmux_target();
        // The completed receipt must completely clear the “dirty” status of all targets involved in this operation. It’s not allowed to simply clear certain profiles/sockets without affecting the rest of the targets.
        let refreshed_target = target.clone();
        let operations = self.operations.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = run_section_request(executor, cancel_request, move |cancel| async move {
                let capability = operations
                    .tmux
                    .probe(target.clone(), cancel.child_token())
                    .await?;
                let sessions = if capability.available {
                    operations.tmux.list_sessions(target, cancel).await?
                } else {
                    Vec::new()
                };
                Ok(super::TmuxSnapshot {
                    capability,
                    sessions,
                })
            })
            .await;
            cx.update(|app| {
                let _ = this.update(app, |view, cx| {
                    if view.target_generation != generation {
                        return;
                    }
                    match result {
                        Ok(Some(snapshot)) => {
                            // The “dirty” state can only be consumed after the real session list is
                            // successfully read. Unavailable detections only indicate a lack of
                            // capabilities. However, opportunities for verification after writing
                            // still remain, allowing for reconfirmation during recovery.
                            let list_confirmed = Self::tmux_snapshot_confirms_refresh(&snapshot);
                            // The empty sessions in the snapshot when the detection is not available
                            // are just placeholders, and do not indicate that `list_sessions` has been
                            // executed. If these empty sessions are considered as authoritative
                            // information, they will be cleared after a failed capability detection,
                            // resulting in the loss of verification materials after recovery.
                            let selected_session_missing = list_confirmed
                                && view.tmux_details.session_id.as_ref().is_some_and(
                                    |session_id| {
                                        !snapshot
                                            .sessions
                                            .iter()
                                            .any(|session| &session.id == session_id)
                                    },
                                );
                            if view.tmux.complete(&ticket, Ok(snapshot)) {
                                if selected_session_missing {
                                    view.tmux_details.cancel_pending_reads();
                                    let generation =
                                        view.tmux_details.generation.wrapping_add(1).max(1);
                                    view.tmux_details = TmuxDetailState {
                                        generation,
                                        ..TmuxDetailState::default()
                                    };
                                }
                                if list_confirmed {
                                    view.tmux_snapshot_generation =
                                        view.tmux_snapshot_generation.wrapping_add(1).max(1);
                                    if let Some(latest) = view.tmux.data() {
                                        let sessions = latest.sessions.clone();
                                        view.retain_expanded_tmux_sessions(&sessions);
                                        cx.emit(OperationsEvent::TmuxSnapshotUpdated {
                                            target: refreshed_target.clone(),
                                            snapshot_generation: view.tmux_snapshot_generation,
                                            sessions,
                                        });
                                    }
                                    view.dirty_targets.tmux_refreshed(&refreshed_target);
                                    // The target entry is only consumed when the real session list is
                                    // successfully available. If the probe-only method is unavailable or
                                    // fails, the system will wait for the first valid result after the issue
                                    // is resolved.
                                    view.complete_fixed_data_entrance(OperationsSection::Tmux, cx);
                                }
                                view.reconcile_tmux_dialog_session(cx);
                            }
                        }
                        Ok(None) => {
                            view.tmux.cancel(&ticket);
                            cx.notify();
                            return;
                        }
                        Err(error) => {
                            view.tmux
                                .complete(&ticket, Err(error.public_message().to_owned()));
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// The list is organized by generation and separated by invoices. Faults are only reported when they reach the “Failed” status. Repeated refreshes do not cause the screen to become cluttered.
    ///
    /// @author kongweiguang
    pub(super) fn load_forwards(&mut self, cx: &mut Context<Self>) {
        if !self.active || !self.section_selection.watches_forwards() {
            return;
        }
        if !self.forward_watch_started {
            self.start_forward_watch(cx);
        }
        let ticket = self.forwards.begin(self.target_generation);
        let cancel_request = ticket.cancellation.clone();
        let generation = self.target_generation;
        let operations = self.operations.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = run_section_request(executor, cancel_request, move |_| async move {
                operations.port_forwards.list_managed().await
            })
            .await;
            cx.update(|app| {
                let _ = this.update(app, |view, cx| {
                    if view.target_generation != generation {
                        return;
                    }
                    match result {
                        Ok(Some(rows)) => {
                            if view.forwards.is_current(&ticket) {
                                let message = new_forward_failure_message(
                                    view.forwards.data().map(Vec::as_slice),
                                    &rows,
                                    view.section_selection.is_fixed(),
                                    view.host_target.as_ref(),
                                );
                                if view.forwards.complete(&ticket, Ok(rows)) {
                                    view.complete_fixed_data_entrance(
                                        OperationsSection::PortForwards,
                                        cx,
                                    );
                                    view.sync_proxy_forward_projection(cx);
                                    if let Some(message) = message {
                                        view.notify_forward_error(message, generation, cx);
                                    }
                                }
                            }
                        }
                        Ok(None) => {
                            view.forwards.cancel(&ticket);
                            cx.notify();
                            return;
                        }
                        Err(error) => {
                            let message = error.public_message().to_owned();
                            if view.forwards.complete(&ticket, Err(message.clone())) {
                                view.notify_forward_error(message, generation, cx);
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

    /// Subscribe to forwarding revisions; for fault notifications, only those still valid Watchers will be reported, thereby avoiding the possibility of hidden errors due to delayed notifications.
    ///
    /// @author kongweiguang
    pub(super) fn start_forward_watch(&mut self, cx: &mut Context<Self>) {
        if !self.active || !self.section_selection.watches_forwards() || self.forward_watch_started
        {
            return;
        }
        self.forward_watch_started = true;
        self.forward_watch_generation = self.forward_watch_generation.wrapping_add(1).max(1);
        let watch_generation = self.forward_watch_generation;
        let mut changes = self.operations.port_forwards.subscribe_changes();
        let cancellation = self.forward_watch_cancellation.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let task_cancellation = cancellation.clone();
                let mut pending_changes = changes;
                let next = executor
                    .clone()
                    .run(move |application_cancellation| async move {
                        let changed = application_cancellation
                            .run_until_cancelled(
                                task_cancellation.run_until_cancelled(pending_changes.changed()),
                            )
                            .await;
                        match changed {
                            Some(Some(Ok(()))) => {
                                let _ = pending_changes.borrow_and_update();
                                Ok(pending_changes)
                            }
                            Some(Some(Err(error))) => Err(AppError::infrastructure_with_source(
                                "端口转发状态订阅已关闭",
                                error,
                            )),
                            _ => Err(AppError::cancelled("端口转发状态订阅已取消")),
                        }
                    })
                    .await;
                match next {
                    Ok(receiver) => changes = receiver,
                    Err(error) => {
                        if !cancellation.is_cancelled() {
                            let message = error.public_message().to_owned();
                            cx.update(|app| {
                                let _ = this.update(app, |view, cx| {
                                    if view.forward_watch_generation == watch_generation
                                        && view.active
                                        && view.section_selection.watches_forwards()
                                    {
                                        view.forward_watch_started = false;
                                        view.forward_watch_cancellation.cancel();
                                        view.forward_watch_cancellation = CancellationToken::new();
                                        view.forward_watch_generation =
                                            view.forward_watch_generation.wrapping_add(1).max(1);
                                        view.status = Some(message.clone());
                                        view.notify_forward_error(
                                            message,
                                            view.target_generation,
                                            cx,
                                        );
                                        cx.notify();
                                    }
                                });
                            });
                        }
                        break;
                    }
                }
                let updated = cx.update(|app| {
                    this.update(app, |view, cx| {
                        if view.forward_watch_generation == watch_generation
                            && view.active
                            && view.section_selection.watches_forwards()
                        {
                            view.load_forwards(cx);
                        }
                    })
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// When the forwarding zone is hidden or abandoned, the watcher function is canceled. A new round of activation will use a new token and resume subscription operations.
    pub(super) fn stop_forward_watch(&mut self) {
        self.forward_watch_cancellation.cancel();
        self.forward_watch_cancellation = CancellationToken::new();
        self.forward_watch_started = false;
        self.forward_watch_generation = self.forward_watch_generation.wrapping_add(1).max(1);
    }

    /// The Runtime only affects the container section; tmux, server information, and forwarding
    /// retain their respective snapshots and requests. The reuse of a unified runtime reset logic
    /// is completely consistent with `submit_container_refresh_for_context`.
    ///
    /// @author kongweiguang
    pub(super) fn select_runtime(&mut self, runtime: ContainerRuntime, cx: &mut Context<Self>) {
        if !self.active
            || matches!(
                self.container_panel_context.as_ref(),
                Some(ContainerPanelContext::Unavailable { .. })
                    | Some(ContainerPanelContext::ContainerInfo { .. })
            )
            || self.runtime == runtime
        {
            return;
        }
        self.reset_container_runtime_state(runtime, cx);
        self.load_containers(cx);
    }

    /// The in-line write operation of the fixed container tool first freezes the context, and then enters the application use case through the Root live-context gate.
    ///
    /// @author kongweiguang
    pub(super) fn request_container_mutation(
        &mut self,
        request: ContainerMutationRequest,
        ticket: &ContainerPanelActionTicket,
        cx: &mut Context<Self>,
    ) {
        if !self.container_action_ticket_is_current(ticket, Some(&request.target))
            || !self.container_mutation_allowed(&request.target)
        {
            return;
        }
        if let Some(context) = self.container_panel_context.clone() {
            cx.emit(OperationsEvent::ContainerMutationRequested { context, request });
        } else {
            self.mutate_container(request, cx);
        }
    }

    /// The project menu freezes the entire identity. For now, Down will first check the root level to ensure everything is correct. All other actions will be reviewed by Root in the current context.
    ///
    /// @author kongweiguang
    pub(super) fn request_compose_mutation(
        &mut self,
        target: ComposeProjectTarget,
        action: ComposeAction,
        ticket: &ContainerPanelActionTicket,
        cx: &mut Context<Self>,
    ) {
        if self.busy
            || self.root_confirmation_active()
            || !self.container_action_ticket_is_current(ticket, None)
            || !self.compose_mutation_allowed(&target)
        {
            return;
        }
        self.status = None;
        if action == ComposeAction::Down {
            self.compose_pending_down = Some(target);
            self.compose_pending_context = ticket.context.clone();
            self.confirmed_compose_down = None;
            cx.emit(OperationsEvent::RootConfirmationChanged);
        } else if let Some(context) = ticket.context.clone() {
            cx.emit(OperationsEvent::ComposeMutationRequested {
                context,
                target,
                action,
            });
        } else {
            self.execute_compose(target, action, cx);
        }
        cx.notify();
    }

    /// The right rail continues to use the host/profile verified by Root; the complete operation page only uses the hosts explicitly selected by the user.
    ///
    /// @author kongweiguang
    pub(super) fn tmux_target(&self) -> TmuxTarget {
        if self.is_fixed_tmux_view() {
            match self.tool_rail_target.as_ref() {
                Some(super::ToolRailOperationTarget::Ssh { host_id }) => {
                    if let Some(binding) = self
                        .tmux_attach_binding
                        .as_ref()
                        .filter(|binding| binding.target.host_id() == Some(host_id))
                    {
                        return binding.target.to_tmux_target();
                    }
                    return TmuxTarget {
                        host_id: Some(host_id.clone()),
                        ..TmuxTarget::default()
                    };
                }
                Some(super::ToolRailOperationTarget::Local) => {
                    if let Some(binding) = self
                        .tmux_attach_binding
                        .as_ref()
                        .filter(|binding| binding.target.host_id().is_none())
                    {
                        return binding.target.to_tmux_target();
                    }
                }
                Some(super::ToolRailOperationTarget::Unavailable) | None => {}
            }
        }
        TmuxTarget {
            host_id: self.host_target.clone(),
            ..TmuxTarget::default()
        }
    }

    /// The results of container writes always belong to the original host/runtime. Success is
    /// indicated by the refreshed list; only failed cases are retained with corresponding
    /// notifications. The force operation is frozen together with the target. After cancellation,
    /// wait for the command worker to send a confirmation before releasing the busy state.
    ///
    /// @author kongweiguang
    pub(super) fn mutate_container(
        &mut self,
        request: ContainerMutationRequest,
        cx: &mut Context<Self>,
    ) {
        if self.busy || !self.active || !self.container_mutation_allowed(&request.target) {
            return;
        }
        let ContainerMutationRequest {
            target,
            action,
            force,
        } = request;
        let operation = ContainerOperation::Container {
            target: target.clone(),
            action,
        };
        if !self.container_mutations.begin(operation.clone()) {
            return;
        }
        let target_host = target.host_id.clone();
        let target_runtime = target.runtime;
        self.container_delete_confirmation = None;
        self.spawn_container_mutation(
            operation,
            target_host,
            target_runtime,
            move |operations, cancel| async move {
                operations
                    .containers
                    .mutate_with_force(target, action, force, cancel)
                    .await
            },
            |result, cancellation_requested| match result {
                Ok(receipt) if receipt.applied => ContainerOperationOutcome::Applied,
                Ok(_) => ContainerOperationOutcome::NoChange,
                Err(error) => container_operation_error(error, cancellation_requested),
            },
            cx,
        );
    }

    /// Cancel the last successful projection based on the container’s identity. Retain identifiable data during refreshes, failures, or cancellations.
    ///
    /// @author kongweiguang
    pub(super) fn inspect_container(&mut self, target: ContainerTarget, cx: &mut Context<Self>) {
        if !self.active || !self.container_read_allowed(&target) {
            return;
        }
        let detail_target = target.clone();
        let ticket = self.container_inspect_request.begin();
        self.container_inspect.begin(detail_target.clone());
        self.spawn_container_detail_read(
            ticket,
            true,
            move |operations, cancel| async move {
                operations.containers.inspect(target, cancel).await
            },
            move |view, result| match result {
                Ok(Some(details)) => {
                    view.container_inspect.complete(&detail_target, Ok(details));
                }
                Ok(None) => {
                    view.container_inspect.cancel(
                        crate::locale::text(
                            "读取已取消，可再次点击“概览”重试。",
                            "Read cancelled; click Overview to retry.",
                        )
                        .to_string(),
                    );
                }
                Err(error) => {
                    view.container_inspect
                        .complete(&detail_target, Err(error.public_message().to_owned()));
                }
            },
            cx,
        );
    }

    /// Log and stats data are stored as snapshots based on the exact container and query type, to
    /// prevent incorrect objects from being displayed when switching types. The structure of
    /// resource receipts is preserved in the original JSON format. Formatting can only occur at the
    /// presentation layer to avoid losing metrics on the monitoring page.
    ///
    /// @author kongweiguang
    pub(super) fn inspect_container_output(
        &mut self,
        target: ContainerTarget,
        logs: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.active || !self.container_read_allowed(&target) {
            return;
        }
        let name = self
            .containers
            .data()
            .and_then(|containers| containers.iter().find(|item| item.target == target))
            .map(|container| container.name.as_str());
        self.container_output_target_label = Some(format!(
            "{} · {}",
            if logs {
                crate::locale::text("容器日志", "Container logs")
            } else {
                crate::locale::text("容器资源", "Container stats")
            },
            container_output_target_label(&target, name),
        ));
        let output_target = super::ContainerOutputTarget {
            target: target.clone(),
            kind: if logs {
                super::ContainerOutputKind::Logs
            } else {
                super::ContainerOutputKind::Stats
            },
        };
        let ticket = self.container_output_request.begin();
        self.container_output.begin(output_target.clone());
        self.spawn_container_detail_read(
            ticket,
            false,
            move |operations, cancel| async move {
                if logs {
                    let output: ContainerLogs =
                        operations.containers.logs(target, 200, cancel).await?;
                    let truncation = if output.truncated {
                        crate::locale::text("\n（日志输出已截断）", "\n(Log output truncated)")
                            .to_string()
                    } else {
                        String::new()
                    };
                    Ok(super::ContainerOutputData::Logs(
                        super::render::bounded_text(
                            &format!("{}\n{}{}", output.stdout, output.stderr, truncation),
                            24_000,
                        ),
                    ))
                } else {
                    let stats = operations.containers.stats(target, cancel).await?;
                    Ok(super::ContainerOutputData::Stats(stats))
                }
            },
            move |view, result| match result {
                Ok(Some(details)) => {
                    view.container_output.complete(&output_target, Ok(details));
                }
                Ok(None) => {
                    view.container_output.cancel(
                        crate::locale::text(
                            "读取已取消，可再次点击日志或资源按钮重试。",
                            "Read cancelled; click Logs or Resources to retry.",
                        )
                        .to_string(),
                    );
                }
                Err(error) => {
                    view.container_output
                        .complete(&output_target, Err(error.public_message().to_owned()));
                }
            },
            cx,
        );
    }

    /// The button/pagination-based data retrieval mechanism involves sending events via the container panel. After the Root updates the pane/session identity, the actual data retrieval is carried out.
    ///
    /// @author kongweiguang
    pub(super) fn request_container_read(
        &mut self,
        target: ContainerTarget,
        kind: ContainerReadKind,
        ticket: &ContainerPanelActionTicket,
        cx: &mut Context<Self>,
    ) {
        if !self.container_action_ticket_is_current(ticket, Some(&target))
            || !self.container_read_allowed(&target)
        {
            return;
        }
        if let Some(context) = self.container_panel_context.clone() {
            cx.emit(OperationsEvent::ContainerReadRequested {
                context,
                target,
                kind,
            });
        } else {
            self.submit_container_read(target, kind, cx);
        }
    }
    /// Cleanup should be performed on the original host/runtime. Only the root node can determine whether it is possible to reach the target. After canceling, wait for the worker to complete the cleanup and refresh the original target.
    /// @author kongweiguang
    pub(super) fn execute_compose(
        &mut self,
        target: ComposeProjectTarget,
        action: ComposeAction,
        cx: &mut Context<Self>,
    ) {
        if self.busy || !self.compose_mutation_allowed(&target) {
            return;
        }
        let operation = ContainerOperation::Compose {
            target: target.clone(),
            action,
        };
        if !self.container_mutations.begin(operation.clone()) {
            return;
        }
        let target_host = target.host_id.clone();
        let target_runtime = target.runtime;
        self.spawn_container_mutation(
            operation,
            target_host,
            target_runtime,
            move |operations, cancel| async move {
                operations
                    .containers
                    .compose_action(target, action, cancel)
                    .await
            },
            |result, cancellation_requested| match result {
                Ok(_) => ContainerOperationOutcome::Applied,
                Err(error) => container_operation_error(error, cancellation_requested),
            },
            cx,
        );
    }

    /// Open the Compose configuration file in the Central Read-Only Files tab; keep the `WorkspaceFileAccess::Readonly` policy for Root.
    ///
    /// @author kongweiguang
    pub(super) fn request_compose_config(
        &mut self,
        host_id: Option<kerminal_domain::identity::HostId>,
        path: String,
        working_directory: Option<String>,
        ticket: &ContainerPanelActionTicket,
        cx: &mut Context<Self>,
    ) {
        if !self.container_action_ticket_is_current(ticket, None)
            || !matches!(
                self.container_panel_context,
                None | Some(ContainerPanelContext::Host { .. })
                    | Some(ContainerPanelContext::WorkspaceHost { .. })
            )
            || self.host_target != host_id
        {
            return;
        }
        let Some((endpoint, selection_name)) =
            compose_config_endpoint(host_id, &path, working_directory.as_deref())
        else {
            self.status = Some(
                crate::locale::text(
                    "Compose 配置路径不是可定位的主机文件。",
                    "The Compose config path is not a resolvable host file.",
                )
                .to_string(),
            );
            self.status_is_success = false;
            cx.notify();
            return;
        };
        cx.emit(OperationsEvent::OpenComposeConfigRequested {
            container_panel_context: self.container_panel_context.clone(),
            endpoint,
            selection_name,
            root_path: working_directory.filter(|path| !path.is_empty()),
        });
    }

    /// Request to open the specified container’s file system directory in the shared files panel. This permission is only granted for the currently active and readable containers.
    ///
    /// @author kongweiguang
    pub(super) fn request_open_container_files(
        &mut self,
        target: ContainerTarget,
        path: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        if !self.active || !self.container_read_allowed(&target) {
            return;
        }
        let path = path.into();
        let path = if path.trim().is_empty() {
            "/".to_owned()
        } else {
            path
        };
        cx.emit(OperationsEvent::OpenContainerFilesRequested {
            container_panel_context: self.container_panel_context.clone(),
            target,
            path,
        });
    }

    /// Quickly check the pane owner/generation information, which requires confirmation from the
    /// root. The terminal itself will display normal output; only the actual error messages will be
    /// retained. The fact that an event is queued does not mean that the command has been
    /// successfully executed. Therefore, no permanent notifications indicating successful or
    /// pending corrections are generated.
    ///
    /// @author kongweiguang
    pub(super) fn send_tmux_quickref(
        &mut self,
        item: super::quickref::TmuxQuickrefItem,
        cx: &mut Context<Self>,
    ) {
        if !self.tmux_target_available() {
            return;
        }
        if item.kind == super::TmuxQuickrefKind::Shortcut && !self.tmux_detach_ready() {
            self.set_error_status(crate::locale::text(
                "当前终端未连接 tmux 会话，不能发送 tmux 快捷键。",
                "The active terminal is not attached to a tmux session; tmux shortcuts cannot be sent.",
            ));
            cx.notify();
            return;
        }
        let session_id = self.tmux_current_session_id.clone().unwrap_or_default();
        let Some(binding) = self.tmux_quickref_binding.clone() else {
            self.set_error_status(crate::locale::text(
                "没有已确认的 tmux 终端目标；可以复制内容后自行粘贴。",
                "No confirmed tmux pane is available; copy the item and paste it yourself.",
            ));
            cx.notify();
            return;
        };
        cx.emit(OperationsEvent::SendTmuxQuickrefRequested {
            pane_id: binding.pane_id,
            binding: binding.binding,
            target: self.tmux_target(),
            session_id,
            text: item.payload.to_owned(),
            kind: item.kind,
        });
        self.status = None;
        cx.notify();
    }

    /// The container names in the log request freeze list are matched with the target. When the Root opens the Log tab, the title is no longer inferred from the updated selection.
    /// @author kongweiguang
    pub(super) fn request_container_logs(
        &mut self,
        target: ContainerTarget,
        ticket: &ContainerPanelActionTicket,
        cx: &mut Context<Self>,
    ) {
        if self.container_action_ticket_is_current(ticket, Some(&target))
            && self.container_read_allowed(&target)
        {
            let name = self
                .containers
                .data()
                .and_then(|rows| rows.iter().find(|row| row.target == target))
                .map(|row| row.name.clone())
                .or_else(|| {
                    self.container_inspect
                        .data()
                        .filter(|details| details.target == target)
                        .map(|details| details.name.clone())
                })
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| target.container_id.clone());
            cx.emit(OperationsEvent::ContainerLogsRequested {
                container_panel_context: self.container_panel_context.clone(),
                target,
                name,
            });
        }
    }

    /// By default, the container exec process enters the container terminal using a structured `sh` format. The Root account is assigned the role of managing the UI for SessionService.
    ///
    /// @author kongweiguang
    pub(super) fn request_container_exec(
        &mut self,
        target: ContainerTarget,
        ticket: &ContainerPanelActionTicket,
        cx: &mut Context<Self>,
    ) {
        if !self.container_action_ticket_is_current(ticket, Some(&target))
            || !self.container_read_allowed(&target)
            || !matches!(
                self.container_panel_context,
                None | Some(ContainerPanelContext::Host { .. })
                    | Some(ContainerPanelContext::WorkspaceHost { .. })
            )
            || self.containers.data().is_some_and(|rows| {
                rows.iter().all(|row| {
                    row.target != target
                        || row.status != kerminal_domain::operations::ContainerStatus::Running
                })
            })
        {
            return;
        }
        match container_command("sh", Vec::new()) {
            Ok(command) => {
                self.status = None;
                self.status_is_success = false;
                cx.emit(OperationsEvent::ContainerExecRequested {
                    container_panel_context: self.container_panel_context.clone(),
                    target,
                    command,
                });
            }
            Err(error) => {
                self.status = Some(error.message().to_owned());
                self.status_is_success = false;
            }
        }
        cx.notify();
    }

    /// The new session only inherits the current directory value captured when the pop-up window opens. Even if the capture result is empty, the system will not read the directory from the subsequent panes during submission.
    ///
    /// @author kongweiguang
    pub(super) fn create_tmux_session(&mut self, cx: &mut Context<Self>) {
        if self.busy || !self.ensure_tmux_dialog_current(cx) {
            return;
        }
        let target_available = self.tmux_target_available();
        let capability = self.tmux.data().map(|snapshot| &snapshot.capability);
        if !tmux_session_creation_enabled(self.busy, target_available, capability) {
            if !self.busy && target_available {
                self.status = Some(
                    crate::locale::text(
                        "请先重新读取 tmux 并确认目标可用后再创建 session。",
                        "Reload tmux and confirm it is available before creating a session.",
                    )
                    .to_string(),
                );
                cx.notify();
            }
            return;
        }
        let Some(inputs) = self.inputs.as_ref() else {
            return;
        };
        let Some(frozen_working_directory) = self.tmux_create_cwd_snapshot.clone() else {
            self.status = Some(
                crate::locale::text(
                    "创建目标上下文已失效，请关闭后重新打开。",
                    "The create target context expired. Close and reopen the dialog.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        let name = self.input_value(&inputs.tmux_name, cx).trim().to_owned();
        let working_directory = self
            .input_value(&inputs.tmux_working_directory, cx)
            .trim()
            .to_owned();
        if name.is_empty() {
            self.status = Some(
                crate::locale::text("请填写 tmux session 名称。", "Enter a tmux session name.")
                    .to_string(),
            );
            cx.notify();
            return;
        }
        let working_directory = resolve_tmux_create_working_directory(
            &working_directory,
            frozen_working_directory.as_deref(),
        );
        // The write-back record is stored in the frozen TMUX session when the form is opened, rather than being stored in the host session at the time of completion.
        let frozen_target = self.tmux_target();
        self.spawn_tmux_mutation(
            frozen_target,
            TmuxMutationIdentity::Create,
            move |operations, target, cancel| async move {
                operations
                    .tmux
                    .create_session(
                        TmuxCreateRequest {
                            target,
                            name,
                            working_directory,
                        },
                        cancel,
                    )
                    .await
            },
            |view, result, cancellation_requested, update_current_view, cx| {
                if update_current_view && result.is_ok() {
                    view.clear_tmux_dialog();
                    cx.emit(OperationsEvent::RootConfirmationChanged);
                }
                tmux_mutation_feedback(result, cancellation_requested, view.compact_layout)
            },
            cx,
        );
    }

    /// In the same session, retrying will retain the existing windows, panes, and capture snapshots. Only when switching sessions will the old target data be cleared.
    ///
    /// @author kongweiguang
    pub(super) fn select_tmux_session(
        &mut self,
        session_id: String,
        session_name: String,
        cx: &mut Context<Self>,
    ) {
        if !self.tmux_target_available() {
            return;
        }
        let same_session = self.tmux_details.session_id.as_deref() == Some(session_id.as_str());
        self.tmux_details.cancel_pending_reads();
        if same_session {
            self.tmux_details.session_name = Some(session_name.clone());
        } else {
            let generation = self.tmux_details.generation.wrapping_add(1).max(1);
            self.tmux_details = TmuxDetailState {
                session_id: Some(session_id.clone()),
                session_name: Some(session_name),
                generation,
                ..TmuxDetailState::default()
            };
        }
        let generation = self.tmux_details.generation.wrapping_add(1).max(1);
        self.tmux_details.generation = generation;
        self.tmux_details.windows_loading = true;
        self.tmux_details.windows_error = None;
        let cancellation = CancellationToken::new();
        self.tmux_details.cancellation = Some(cancellation.clone());
        self.spawn_tmux_detail_read(
            generation,
            cancellation,
            move |operations, target, cancel| async move {
                operations.tmux.list_windows(target, session_id, cancel).await
            },
            |view, result| {
                view.tmux_details.windows_loading = false;
                match result {
                    Ok(Some(windows)) => {
                        let selected_window_exists = view
                            .tmux_details
                            .pane_target_window_id
                            .as_ref()
                            .is_none_or(|target_id| {
                                windows.iter().any(|window| &window.id == target_id)
                            });
                        if !selected_window_exists {
                            view.tmux_details.pane_target_window_id = None;
                            view.tmux_details.panes = None;
                            view.tmux_details.panes_error = None;
                            view.tmux_details.capture_target_pane_id = None;
                            view.tmux_details.capture = None;
                            view.tmux_details.capture_error = None;
                        }
                        view.tmux_details.windows = Some(windows);
                        view.tmux_details.windows_error = None;
                    }
                    Ok(None) => {
                        view.tmux_details.windows_error = Some(
                            crate::locale::text(
                                "读取已取消，可再次点击当前 session 的“窗口 / 分屏”重试。",
                                "Read cancelled; click this session's Windows / panes action to retry.",
                            )
                            .to_string(),
                        );
                    }
                    Err(error) => {
                        view.tmux_details.windows_error = Some(error.public_message().to_owned());
                    }
                }
            },
            cx,
        );
    }

    /// Retry saving the snapshot in the same window as last time; when the window changes, clear the old snapshot and bind a new window ID.
    ///
    /// @author kongweiguang
    pub(super) fn load_tmux_panes(&mut self, target_id: String, cx: &mut Context<Self>) {
        if !self.tmux_target_available() {
            return;
        }
        let same_window =
            self.tmux_details.pane_target_window_id.as_deref() == Some(target_id.as_str());
        self.tmux_details.cancel_pending_reads();
        if !same_window {
            self.tmux_details.panes = None;
            self.tmux_details.capture = None;
            self.tmux_details.capture_error = None;
            self.tmux_details.capture_target_pane_id = None;
        }
        let generation = self.tmux_details.generation.wrapping_add(1).max(1);
        self.tmux_details.generation = generation;
        self.tmux_details.pane_target_window_id = Some(target_id.clone());
        self.tmux_details.capture_request.cancel_pending();
        let cancellation = CancellationToken::new();
        self.tmux_details.cancellation = Some(cancellation.clone());
        self.tmux_details.panes_loading = true;
        self.tmux_details.panes_error = None;
        self.tmux_details.capture_loading = false;
        self.spawn_tmux_detail_read(
            generation,
            cancellation,
            move |operations, target, cancel| async move {
                operations.tmux.list_panes(target, target_id, cancel).await
            },
            |view, result| {
                view.tmux_details.panes_loading = false;
                match result {
                    Ok(Some(panes)) => {
                        let selected_pane_exists = view
                            .tmux_details
                            .capture_target_pane_id
                            .as_ref()
                            .is_none_or(|target_id| panes.iter().any(|pane| &pane.id == target_id));
                        if !selected_pane_exists {
                            view.tmux_details.capture_target_pane_id = None;
                            view.tmux_details.capture = None;
                            view.tmux_details.capture_error = None;
                        }
                        view.tmux_details.panes = Some(panes);
                    }
                    Ok(None) => {
                        view.tmux_details.panes_error = Some(
                            crate::locale::text(
                                "分屏读取已取消，可再次点击当前窗口重试。",
                                "Pane list cancelled; click the current window to retry.",
                            )
                            .to_string(),
                        );
                    }
                    Err(error) => {
                        view.tmux_details.panes_error = Some(error.public_message().to_owned());
                    }
                }
            },
            cx,
        );
    }

    /// Captures are not automatically resent. When the same panel is refreshed, the previous results are retained. Only when the panel is switched to a new one do the old outputs get removed.
    ///
    /// @author kongweiguang
    pub(super) fn capture_tmux_pane(&mut self, pane_id: String, cx: &mut Context<Self>) {
        if !self.tmux_target_available() {
            return;
        }
        let same_pane =
            self.tmux_details.capture_target_pane_id.as_deref() == Some(pane_id.as_str());
        if !same_pane {
            self.tmux_details.capture = None;
        }
        self.tmux_details.capture_target_pane_id = Some(pane_id.clone());
        let target = self.tmux_target();
        let operations = self.operations.clone();
        let executor = self.executor.clone();
        let generation = self.tmux_details.generation;
        let ticket = self.tmux_details.capture_request.begin();
        let operation_cancellation = ticket.cancellation.clone();
        let completed_ticket = ticket.clone();
        self.tmux_details.capture_loading = true;
        self.tmux_details.capture_error = None;
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |app_cancel| {
                    run_cancellable_request(
                        app_cancel,
                        operation_cancellation,
                        move |cancel| async move {
                            operations.tmux.capture_pane(target, pane_id, 200, cancel).await
                        },
                    )
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |view, cx| {
                    if view.tmux_details.generation != generation
                        || !view.tmux_details.capture_request.is_current(&completed_ticket)
                    {
                        return;
                    }
                    view.tmux_details.capture_request.complete(&completed_ticket);
                    view.tmux_details.capture_loading = false;
                    match result {
                        Ok(Some(capture)) => {
                            view.tmux_details.capture = Some(capture);
                            view.tmux_details.capture_error = None;
                        }
                        Ok(None) => {
                            view.tmux_details.capture_error = Some(crate::locale::text(
                                "捕获已取消，可再次点击该 pane 的“捕获 200 行”重试。",
                                "Capture cancelled; click this pane's Capture 200 lines action to retry.",
                            ).to_string());
                        }
                        Err(error) => {
                            view.tmux_details.capture_error =
                                Some(error.public_message().to_owned());
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }
    /// Target of the rename review window; closes only if successful. If failed, the input remains unchanged. Do not write back to the old prompt or draft when the pane generation changes.
    ///
    /// @author kongweiguang
    pub(super) fn rename_tmux_session(&mut self, cx: &mut Context<Self>) {
        if self.busy || !self.ensure_tmux_dialog_current(cx) {
            return;
        }
        let Some(session_id) = self.tmux_rename_target.clone() else {
            return;
        };
        let Some(inputs) = self.inputs.as_ref() else {
            return;
        };
        let name = self.input_value(&inputs.tmux_rename, cx).trim().to_owned();
        if name.is_empty() {
            self.status = Some(
                crate::locale::text(
                    "请输入新的 tmux session 名称。",
                    "Enter a new tmux session name.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let frozen_target = self.tmux_target();
        let renamed_session_id = session_id.clone();
        self.spawn_tmux_mutation(
            frozen_target,
            TmuxMutationIdentity::Rename {
                session_id: renamed_session_id.clone(),
            },
            move |operations, target, cancel| async move {
                operations
                    .tmux
                    .rename_session(target, session_id, name, cancel)
                    .await
            },
            move |view, result, cancellation_requested, update_current_view, cx| {
                if update_current_view
                    && result.is_ok()
                    && view.tmux_rename_target.as_deref() == Some(renamed_session_id.as_str())
                {
                    view.clear_tmux_dialog();
                    cx.emit(OperationsEvent::RootConfirmationChanged);
                }
                tmux_mutation_feedback(result, cancellation_requested, view.compact_layout)
            },
            cx,
        );
    }

    /// Read-back the fully frozen target and session identities; if failed, retain the
    /// confirmation. During the read-back process, duplicate submissions are prohibited. When
    /// switching panes with the same target, the receipt is not updated to a new view. However, the
    /// previously confirmed and still valid details will be cleared, preventing the list from
    /// refreshing and continuing to display windows and captures for completed sessions.
    ///
    /// @author kongweiguang
    pub(super) fn kill_tmux_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if self.busy
            || !self.ensure_tmux_dialog_current(cx)
            || self.tmux_pending_kill.as_deref() != Some(session_id.as_str())
        {
            return;
        }
        let frozen_target = self.tmux_target();
        let killed_session_id = session_id.clone();
        // When switching panes, the receipt cannot be written to the new view. However, the old
        // details that have been deleted still need to be cleared. The minimum identity gate is
        // frozen, and only the original session displayed during submission is cleared. The status,
        // confirmation, or subsequent choices of the new pane are not affected.
        let killed_detail_guard = TmuxKilledDetailGuard::freeze(
            &frozen_target,
            self.target_generation,
            &self.tmux_details,
            self.tmux_dialog_session.as_ref(),
        );
        self.spawn_tmux_mutation(
            frozen_target,
            TmuxMutationIdentity::Kill {
                session_id: killed_session_id,
            },
            move |operations, target, cancel| async move {
                operations
                    .tmux
                    .kill_session(target, session_id, cancel)
                    .await
            },
            move |view, result, cancellation_requested, update_current_view, cx| {
                let killed = matches!(result, Ok(true));
                // Even if the suppression of the status notification is enabled during a session
                // deletion, the old details of the original session can still be cleared when the
                // identity can still be verified. After the list refresh fails, it is no longer
                // possible to display the user's window/capture.
                let confirmed_killed_details = killed_detail_guard.as_ref().is_some_and(|guard| {
                    guard.can_clear(
                        killed,
                        &view.tmux_target(),
                        view.target_generation,
                        &view.tmux_details,
                        view.tmux
                            .data()
                            .map(|snapshot| snapshot.sessions.as_slice())
                            .unwrap_or(&[]),
                    )
                });
                if update_current_view && result.is_ok() {
                    view.clear_tmux_dialog();
                    cx.emit(OperationsEvent::RootConfirmationChanged);
                }
                if confirmed_killed_details {
                    // Only the details of old sessions confirmed by the gate are reset; the status,
                    // confirmation, and currently selected session list of the new pane remain
                    // unchanged. Quickly reselecting or creating new sessions with the same ID will
                    // be retained.
                    view.tmux_details.cancel_pending_reads();
                    let generation = view.tmux_details.generation.wrapping_add(1).max(1);
                    view.tmux_details = TmuxDetailState {
                        generation,
                        ..TmuxDetailState::default()
                    };
                }
                match result {
                    Ok(true) if view.compact_layout => None,
                    Ok(killed) => Some(kill_session_result_message(Ok(*killed))),
                    Err(error) => Some(mutation_error_message(
                        error.clone(),
                        cancellation_requested,
                    )),
                }
            },
            cx,
        );
    }

    /// The “detach” command only separates the clients associated with the selected session. It does not affect the state of any new panes, nor does it refresh the list of delayed acknowledgments for the queried targets.
    ///
    /// @author kongweiguang
    pub(super) fn detach_tmux_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if self.busy || !self.tmux_target_available() {
            return;
        }
        let frozen_target = self.tmux_target();
        let detached_session_id = session_id.clone();
        self.spawn_tmux_mutation(
            frozen_target,
            TmuxMutationIdentity::Detach {
                session_id: detached_session_id,
            },
            move |operations, target, cancel| async move {
                operations
                    .tmux
                    .detach_session(target, session_id, cancel)
                    .await
            },
            |view, result, cancellation_requested, _, _| match result {
                Ok(()) if view.compact_layout => None,
                Ok(()) => {
                    Some(crate::locale::text("客户端已分离。", "Client detached.").to_string())
                }
                Err(error) => Some(mutation_error_message(
                    error.clone(),
                    cancellation_requested,
                )),
            },
            cx,
        );
    }

    /// Historical rows are only for browsing purposes. The entrance checks the current available
    /// snapshot again to avoid keeping old clicks in the connection queue during refresh
    /// operations. Independent instantaneous attach tickets are registered, and thus do not trigger
    /// the query of `list_windows` details. The Root is still reviewed according to the original
    /// pane owner and current selection. Changes made during asynchronous processing will not be
    /// overwritten by late receipts.
    ///
    /// @author kongweiguang
    pub(super) fn request_tmux_attach(
        &mut self,
        session_id: String,
        session_name: String,
        cx: &mut Context<Self>,
    ) {
        let target = self.tmux_target();
        if !self.tmux_session_attach_allowed(&target, &session_id) || !self.tmux_attach_ready() {
            return;
        }
        let terminal = self.tmux_attach_binding.clone();
        self.tmux_pending_attach =
            terminal
                .as_ref()
                .map(|terminal| super::TmuxPendingAttachTicket {
                    target: target.clone(),
                    session_id: session_id.clone(),
                    terminal: terminal.clone(),
                });
        cx.emit(OperationsEvent::TmuxAttachRequested {
            target,
            session_id,
            session_name,
            terminal,
        });
    }

    /// After saving the definition, you can choose to start it. The target takes the frozen HostId
    /// as the reference. If the snapshot is not saved, only the original transaction needs to be
    /// verified. If the persistence to disk fails due to port conflicts, a pop-up will appear, and
    /// the saved definition will be written back to the edit baseline to avoid duplicate
    /// definitions.
    ///
    /// @author kongweiguang
    pub(super) fn save_forward(&mut self, start_after_save: bool, cx: &mut Context<Self>) {
        if self.busy || self.forward_save_pending.is_some() {
            return;
        }
        self.forward_form_error = None;
        if !self.can_save_forward() {
            let message = crate::locale::text(
                "转发表单没有固定的 SSH 主机；请取消后从明确的 SSH 主机重新打开。",
                "The forward form has no frozen SSH host. Cancel it and reopen from an explicit SSH host.",
            )
            .to_string();
            self.forward_form_error = Some(message.clone());
            self.status = Some(message.clone());
            self.status_is_success = false;
            self.notify_forward_error(message, self.target_generation, cx);
            cx.notify();
            return;
        }
        let form_identity = self.forward_form_identity();
        let Some(inputs) = self.inputs.as_ref() else {
            return;
        };
        let name = self.input_value(&inputs.forward_name, cx);
        let bind_host = self.input_value(&inputs.forward_bind_host, cx);
        let bind_port = self.input_value(&inputs.forward_bind_port, cx);
        let destination_host = self.input_value(&inputs.forward_destination_host, cx);
        let destination_port = self.input_value(&inputs.forward_destination_port, cx);
        let Some(form_host_id) = self.forward_form_host_id() else {
            return;
        };
        let mut config: PortForwardConfig = match forward_config(
            Some(form_host_id),
            &name,
            self.forward_kind,
            &bind_host,
            &bind_port,
            &destination_host,
            &destination_port,
        ) {
            Ok(config) => config,
            Err(error) => {
                let message = error.message();
                self.forward_form_error = Some(message.clone());
                self.status = Some(message.clone());
                self.status_is_success = false;
                self.notify_forward_save_error(
                    message,
                    self.target_generation,
                    form_identity.is_some(),
                    cx,
                );
                cx.notify();
                return;
            }
        };
        if let Some(expected) = self.forward_edit_expected.as_ref() {
            // This form does not allow editing of proxy application policies. Therefore, it is not possible to change the name or port without affecting the original intentions behind the configuration.
            config.proxy_apply_scope = expected.config.proxy_apply_scope;
        }
        let transient_edit = self.forward_edit_transient_id.is_some();
        let attempted = PortForwardDefinition {
            id: self
                .forward_edit_expected
                .as_ref()
                .filter(|_| !transient_edit)
                .map(|definition| definition.id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            config: config.clone(),
        };
        self.busy = true;
        let cancellation = self.begin_operation_mutation();
        let target_generation = self.target_generation;
        let cancellation_status = cancellation.clone();
        let expected = self.forward_edit_expected.clone();
        let new_id = attempted.id.clone();
        let operations = self.operations.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |cancel| async move {
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("保存转发定义已取消"));
                    }
                    let definition = match expected {
                        Some(expected) => {
                            // The main editing process will stop the existing tunnels and start using the new configuration. CAS will still prevent any definitions from being overwritten during the modification process.
                            operations.port_forwards.stop_definition_instance(&expected).await?;
                            if transient_edit {
                                operations.port_forwards.create_definition_with_id(new_id, config).await?
                            } else {
                                operations.port_forwards.update_definition(expected, config).await?
                            }
                        },
                        None => operations.port_forwards.create_definition_with_id(new_id, config).await?,
                    };
                    let start_result = if start_after_save {
                        Some(
                            operations
                                .port_forwards
                                .start_definition(&definition.id, cancel)
                                .await,
                        )
                    } else {
                        None
                    };
                    Ok((definition, start_result))
                })
                .await;
            let cancellation_requested = cancellation_status.is_cancelled();
            cx.update(|app| {
                let _ = this.update(app, |view, cx| {
                    view.finish_operation_mutation();
                    let mut failure_message = None;
                    let original_form_matches = form_identity.is_some()
                        && view.forward_form_identity() == form_identity;
                    let forward_form_was_open = view
                        .inputs
                        .as_ref()
                        .is_some_and(|inputs| inputs.forward_form_open);
                    match result {
                        Ok((definition, None)) => {
                            view.forward_edit_expected = None;
                            view.forward_edit_was_active = false;
                            view.forward_edit_transient_id = None;
                            view.forward_add_host_expected = None;
                            view.forward_form_error = None;
                            if let Some(inputs) = view.inputs.as_mut() {
                                inputs.reset_forward_drafts();
                                inputs.forward_form_open = next_forward_form_open(
                                    inputs.forward_form_open,
                                    ForwardFormTransition::CreateSucceeded,
                                );
                            }
                            view.set_forward_success_notice(crate::locale::text(
                                format!("已保存转发定义：{}", definition.config.name),
                                format!("Saved forward definition: {}", definition.config.name),
                            ).to_string());
                        }
                        Ok((definition, Some(Ok(snapshot)))) => {
                            view.forward_edit_expected = None;
                            view.forward_edit_was_active = false;
                            view.forward_edit_transient_id = None;
                            view.forward_add_host_expected = None;
                            view.forward_form_error = None;
                            if let Some(inputs) = view.inputs.as_mut() {
                                inputs.reset_forward_drafts();
                                inputs.forward_form_open = next_forward_form_open(
                                    inputs.forward_form_open,
                                    ForwardFormTransition::CreateSucceeded,
                                );
                            }
                            view.set_forward_success_notice(crate::locale::text(
                                format!("已启动 {}：{}", definition.config.name, snapshot.actual_bind),
                                format!("Started {}: {}", definition.config.name, snapshot.actual_bind),
                            ).to_string());
                        }
                        Ok((definition, Some(Err(error)))) => {
                            // Definition has been persisted to disk but the startup failed: A pop-up
                            // window is displayed, and the just saved definition is written back to
                            // the edit baseline. This allows users to modify the conflicting ports and
                            // update the original definition without having to create it again.
                            view.forward_edit_expected = Some(definition);
                            view.forward_edit_was_active = false;
                            view.forward_edit_transient_id = None;
                            view.forward_add_host_expected = None;
                            if let Some(inputs) = view.inputs.as_mut() {
                                inputs.forward_form_open = next_forward_form_open(
                                    inputs.forward_form_open,
                                    ForwardFormTransition::CreateFailed,
                                );
                            }
                            let message = crate::locale::text(
                                format!("定义已保存，但启动未完成：{}。可直接修改配置重试，或关闭后在列表中手动启动。", error.public_message()),
                                format!("Definition saved, but start did not complete: {}. Adjust settings and retry here, or close and start it from the list.", error.public_message()),
                            ).to_string();
                            view.forward_form_error = Some(message.clone());
                            view.status = Some(message.clone());
                            view.status_is_success = false;
                            failure_message = Some(message);
                        }
                        Err(error) => {
                            let error_code = error.public_code();
                            let outcome_unknown = error_code == PublicErrorCode::OutcomeUnknown;
                            if outcome_unknown {
                                view.forward_save_pending = Some(attempted);
                            }
                            if let Some(inputs) = view.inputs.as_mut() {
                                inputs.forward_form_open = next_forward_form_open(
                                    inputs.forward_form_open,
                                    ForwardFormTransition::CreateFailed,
                                );
                            }
                            let message = if cancellation_requested {
                                mutation_error_message(error, true)
                            } else {
                                error.public_message().to_owned()
                            };
                            view.forward_form_error = Some(message.clone());
                            view.status = Some(message.clone());
                            view.status_is_success = false;
                            if report_forward_save_error_immediately(error_code) {
                                failure_message = Some(message);
                            }
                        }
                    }
                    if let Some(message) = failure_message {
                        view.notify_forward_save_error(
                            message,
                            target_generation,
                            original_form_matches,
                            cx,
                        );
                    }
                    if forward_form_was_open
                        && view
                            .inputs
                            .as_ref()
                            .is_some_and(|inputs| !inputs.forward_form_open)
                    {
                        cx.emit(OperationsEvent::RootConfirmationChanged);
                    }
                    // The definition list and the running snapshot share the same global revision. After late writes are committed, the data is read from the repository.
                    view.load_forwards(cx);
                    // For unknown submissions, only the original ID will be automatically read-back. Continue using the existing save/cancel interface for processing, without adding any additional verification controls.
                    if view.forward_save_pending.is_some() {
                        view.reconcile_forward_save(cx);
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// When saving an unknown value, only the original ID will be read-back. Failure notifications are limited to the original target; no results will be automatically replayed after writing.
    /// @author kongweiguang
    pub(super) fn reconcile_forward_save(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(expected) = self.forward_save_pending.clone() else {
            return;
        };
        let form_identity = self.forward_form_identity();
        self.busy = true;
        let target_generation = self.target_generation;
        let operations = self.operations.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let id = expected.id.clone();
            let result = executor.run(move |_| async move {
                operations.port_forwards.get_definition(&id).await
            }).await;
            let _ = this.update(cx, |view, cx| {
                if view.forward_save_pending.as_ref() != Some(&expected) {
                    return;
                }
                view.busy = false;
                let original_form_matches = form_identity.is_some()
                    && view.forward_form_identity() == form_identity;
                let forward_form_was_open = view
                    .inputs
                    .as_ref()
                    .is_some_and(|inputs| inputs.forward_form_open);
                let mut failure_message = None;
                match result {
                    Ok(Some(actual)) if actual == expected => {
                        view.forward_save_pending = None;
                        view.forward_edit_expected = None;
                        view.forward_edit_was_active = false;
                        view.forward_edit_transient_id = None;
                        view.forward_add_host_expected = None;
                        view.forward_form_error = None;
                        if let Some(inputs) = view.inputs.as_mut() {
                            inputs.reset_forward_drafts();
                            inputs.forward_form_open = false;
                        }
                        view.status = Some(crate::locale::text(
                            "已核对：定义已保存。尚未自动启动，可在列表中显式启动。",
                            "Verified: the definition was saved. It was not started automatically; start it from the list.",
                        ).to_string());
                        view.status_is_success = true;
                    }
                    Ok(None) => {
                        view.forward_save_pending = None;
                        let message = crate::locale::text(
                            "已核对：原 ID 未保存。草稿已保留，可明确再次保存；未自动重试。",
                            "Verified: the original ID was not saved. The draft is retained; save again explicitly if needed. No automatic retry was made.",
                        )
                        .to_string();
                        view.forward_form_error = Some(message.clone());
                        view.status = Some(message.clone());
                        view.status_is_success = false;
                        failure_message = Some(message);
                    }
                    Ok(Some(_)) => {
                        let message = crate::locale::text(
                            "原 ID 的配置与提交内容不同。请返回列表核对并重新编辑，不要重复保存。",
                            "The saved content differs from this submission. Return to the list and review the current definition before editing again.",
                        )
                        .to_string();
                        view.forward_form_error = Some(message.clone());
                        view.status = Some(message.clone());
                        view.status_is_success = false;
                        failure_message = Some(message);
                    }
                    Err(error) => {
                        let message = crate::locale::text(
                            format!("保存结果尚未确认，核对失败：{}", error.public_message()),
                            format!("The save result is still unknown; verification failed: {}", error.public_message()),
                        ).to_string();
                        view.forward_form_error = Some(message.clone());
                        view.status = Some(message.clone());
                        view.status_is_success = false;
                        failure_message = Some(message);
                    }
                }
                if let Some(message) = failure_message {
                    view.notify_forward_save_error(
                        message,
                        target_generation,
                        original_form_matches,
                        cx,
                    );
                }
                if forward_form_was_open
                    && view
                        .inputs
                        .as_ref()
                        .is_some_and(|inputs| !inputs.forward_form_open)
                {
                    cx.emit(OperationsEvent::RootConfirmationChanged);
                }
                view.load_forwards(cx);
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    /// The manual verification process only archives the current draft. Unknown items are not
    /// marked as successfully processed, and no current disk definitions are overwritten.
    /// Additionally, the draft is reset after archiving, preventing any remaining drafts from
    /// causing permanent issues during window migration.
    ///
    /// @author kongweiguang
    pub(super) fn archive_forward_save_review(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.forward_save_pending.is_none() {
            return;
        }
        self.forward_save_pending = None;
        self.forward_edit_expected = None;
        self.forward_edit_was_active = false;
        self.forward_edit_transient_id = None;
        self.forward_add_host_expected = None;
        self.forward_form_error = None;
        let forward_form_was_open = self
            .inputs
            .as_ref()
            .is_some_and(|inputs| inputs.forward_form_open);
        if let Some(inputs) = self.inputs.as_mut() {
            inputs.reset_forward_drafts();
            inputs.forward_form_open = false;
        }
        if forward_form_was_open {
            cx.emit(OperationsEvent::RootConfirmationChanged);
        }
        self.status = Some(crate::locale::text(
            "已结束本次草稿核对，未确认保存成功；现有磁盘定义保持不变。",
            "The draft review was archived without confirming a successful save; current definitions were not modified.",
        ).to_string());
        self.status_is_success = false;
        self.load_forwards(cx);
        cx.notify();
    }

    /// Provide a clear mechanism for retrying forwarding operations when the system is in either
    /// `Failed` or `Stopped` state. If there are still failed records remaining in the running
    /// table, stop the cleanup process before restarting according to the original definition or
    /// configuration. This helps prevent conflicts and errors during operation.
    ///
    /// @author kongweiguang
    pub(super) fn retry_forward(&mut self, id: String, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let matched = self
            .forwards
            .data()
            .and_then(|rows| rows.iter().find(|row| row.forward.id == id))
            .cloned();
        let (persistent, transient_config, needs_stop) = match matched {
            Some(row) => (
                row.persistent,
                (!row.persistent).then_some(row.forward.config),
                row.forward.state == ForwardState::Failed,
            ),
            None => (true, None, true),
        };
        self.spawn_forward_action(
            move |operations, cancel| async move {
                if needs_stop
                    && let Err(error) = operations.port_forwards.stop(&id).await
                    && error.public_code() != PublicErrorCode::NotFound
                {
                    return Err(error);
                }
                if cancel.is_cancelled() {
                    return Err(AppError::cancelled("重试端口转发已取消"));
                }
                if persistent {
                    operations.port_forwards.start_definition(&id, cancel).await
                } else if let Some(config) = transient_config {
                    operations.port_forwards.start(config, cancel).await
                } else {
                    Err(AppError::not_found("端口转发定义不存在"))
                }
            },
            |result, cancellation_requested| match result {
                Ok(snapshot) => Ok(crate::locale::text(
                    format!("转发已重新启动：{}", snapshot.actual_bind),
                    format!("Forward restarted: {}", snapshot.actual_bind),
                )
                .to_string()),
                Err(error) => Err(mutation_error_message(error, cancellation_requested)),
            },
            cx,
        );
    }

    /// Use the original ID to start the process, and report errors at the target generation. The definition can still be explicitly retried after stopping the process.
    ///
    /// @author kongweiguang
    pub(super) fn start_saved_forward(&mut self, id: String, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.spawn_forward_action(
            move |operations, cancel| async move {
                operations.port_forwards.start_definition(&id, cancel).await
            },
            |result, cancellation_requested| match result {
                Ok(snapshot) => Ok(crate::locale::text(
                    format!("转发已启动：{}", snapshot.actual_bind),
                    format!("Forward started: {}", snapshot.actual_bind),
                )
                .to_string()),
                Err(error) => Err(mutation_error_message(error, cancellation_requested)),
            },
            cx,
        );
    }

    /// When deleting an entry, the currently visible persistent definitions and target generations must be frozen first. This action needs to be confirmed by the root mode.
    ///
    /// @author kongweiguang
    pub(super) fn request_delete_forward_definition(&mut self, id: String, cx: &mut Context<Self>) {
        if self.busy
            || !self.active
            || self.root_confirmation_active()
            || self.forwards.phase() != super::state::SectionPhase::Ready
        {
            return;
        }
        let Some(row) = self.forwards.data().and_then(|rows| {
            rows.iter().find(|row| {
                row.persistent
                    && row.forward.id == id
                    && (!self.section_selection.is_fixed()
                        || self.host_target.as_ref() == Some(&row.forward.config.host_id))
            })
        }) else {
            return;
        };
        self.forward_pending_delete = Some((
            PortForwardDefinition {
                id: row.forward.id.clone(),
                config: row.forward.config.clone(),
            },
            self.target_generation,
        ));
        self.status = None;
        cx.emit(OperationsEvent::RootConfirmationChanged);
        cx.notify();
    }

    /// After confirmation, re-check the freezing definition, target generation, and current authoritative list. The storage layer continues to use CAS for deletion.
    /// @author kongweiguang
    pub(super) fn delete_forward_definition(
        &mut self,
        expected: PortForwardDefinition,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        if !self.active
            || !forward_delete_confirmation_current(
                &expected,
                self.forward_pending_delete.as_ref(),
                self.target_generation,
                self.forwards.phase(),
                self.forwards.data().map(Vec::as_slice),
            )
        {
            self.forward_pending_delete = None;
            let message = crate::locale::text(
                "隧道目标或定义已变化，请刷新后重新选择。",
                "The tunnel target or definition changed. Refresh and select it again.",
            )
            .to_string();
            self.set_error_status(message.clone());
            self.notify_forward_error(message, self.target_generation, cx);
            cx.emit(OperationsEvent::RootConfirmationChanged);
            cx.notify();
            return;
        }
        self.forward_pending_delete = None;
        cx.emit(OperationsEvent::RootConfirmationChanged);
        self.spawn_forward_action(
            move |operations, _| async move {
                operations
                    .port_forwards
                    .stop_definition_instance(&expected)
                    .await?;
                operations.port_forwards.delete_definition(expected).await
            },
            |result, _| match result {
                Ok(_) => Ok(
                    crate::locale::text("转发定义已删除。", "Forward definition deleted.")
                        .to_string(),
                ),
                Err(error) => Err(error.public_message().to_owned()),
            },
            cx,
        );
    }

    /// Only the specified forwarding operations are stopped; an error is reported if the original destination still appears visible. Success is indicated by the status of the row.
    ///
    /// @author kongweiguang
    pub(super) fn stop_forward(&mut self, id: String, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.spawn_forward_action(
            move |operations, _| async move { operations.port_forwards.stop(&id).await },
            |result, _| match result {
                Ok(_) => Ok(
                    crate::locale::text("端口转发已关闭。", "Port forward stopped.").to_string(),
                ),
                Err(error) => Err(error.public_message().to_owned()),
            },
            cx,
        );
    }
}

/// Compare the authoritative snapshots of the same target. Only tunnels that fail to enter are prompted for new ones; old failed tunnels are not prompted again after being read repeatedly.
///
/// @author kongweiguang
fn new_forward_failure_message(
    previous: Option<&[ManagedPortForwardSnapshot]>,
    current: &[ManagedPortForwardSnapshot],
    fixed_host: bool,
    host_id: Option<&kerminal_domain::identity::HostId>,
) -> Option<String> {
    let previous_states: std::collections::HashMap<_, _> = previous
        .unwrap_or_default()
        .iter()
        .map(|row| (row.forward.id.as_str(), row.forward.state))
        .collect();
    let failures = current
        .iter()
        .filter(|row| {
            row.forward.state == ForwardState::Failed
                && (!fixed_host || host_id == Some(&row.forward.config.host_id))
                && previous_states.get(row.forward.id.as_str()) != Some(&ForwardState::Failed)
        })
        .collect::<Vec<_>>();
    let first = failures.first()?;
    if failures.len() > 1 {
        Some(
            crate::locale::text(
                format!(
                    "{} 等 {} 条隧道异常，请检查连接。",
                    first.forward.config.name,
                    failures.len()
                ),
                format!(
                    "{} and {} other tunnels failed. Check the connection.",
                    first.forward.config.name,
                    failures.len() - 1
                ),
            )
            .to_string(),
        )
    } else {
        Some(
            crate::locale::text(
                format!("隧道 {} 异常，请检查连接。", first.forward.config.name),
                format!(
                    "Tunnel {} failed. Check the connection.",
                    first.forward.config.name
                ),
            )
            .to_string(),
        )
    }
}

/// The create button and the corresponding action share the same fail-open decision. If neither of them is detected, or if they are considered unavailable, the user will be prompted to re-enter the information manually.
///
/// @author kongweiguang
pub(super) fn tmux_session_creation_enabled(
    busy: bool,
    target_available: bool,
    capability: Option<&TmuxCapability>,
) -> bool {
    !busy && target_available && capability.is_some_and(|capability| capability.available)
}

/// For empty inputs, the current working directory captured when the dialog box opens will be used. This method does not support live binding, so it’s important to avoid moving files to a new directory during submission.
///
/// @author kongweiguang
pub(super) fn resolve_tmux_create_working_directory(
    input_value: &str,
    frozen_working_directory: Option<&str>,
) -> Option<String> {
    let input_value = input_value.trim();
    if input_value.is_empty() {
        frozen_working_directory.map(str::to_owned)
    } else {
        Some(input_value.to_owned())
    }
}

/// Read a single level through the shared application task executor, maintaining its own cancelation ticket.
async fn run_server_tier_request(
    request: ServerMonitorTierRequest,
) -> kerminal_application::AppResult<Option<ServerInfoSnapshot>> {
    let ServerMonitorTierRequest {
        ticket,
        target,
        tier,
        operations,
        executor,
    } = request;
    run_section_request(executor, ticket.cancellation, move |cancel| async move {
        operations
            .server_info
            .snapshot(ServerInfoQuery { target, tier }, cancel)
            .await
    })
    .await
}

/// Retain the reconnection request for explicit edge cases; directly receive sampling times,
/// ensuring that “unsampled” can only be represented by `None` to avoid reversing the boolean
/// semantics at the call side. During consecutive failure-induced circuit breaker pauses, simply
/// folding/redisplaying panels or switching between partitions will no longer bypass the automatic
/// reconnection mechanism. When switching to a new target, manually refreshing, or reselecting an
/// automatic cycle, the failure count will first be cleared, and then immediate sampling will be
/// triggered as usual.
///
/// @author kongweiguang
fn server_sample_is_immediate(
    configuration: &super::ServerMonitorConfiguration,
    observed_generation: Option<u64>,
    observed_immediate_revision: Option<u64>,
    observed_panel_active: bool,
    observed_section_visible: bool,
    last_sampled: Option<Instant>,
) -> bool {
    configuration.server_section_visible
        && configuration.panel_active
        && !server_monitor_paused_after_failures(configuration.consecutive_failures)
        && (observed_immediate_revision != Some(configuration.immediate_revision)
            || observed_generation != Some(configuration.server_generation)
            || !observed_panel_active
            || !observed_section_visible
            || last_sampled.is_none())
}

/// Plan the levels required for this round of server monitoring. For the first time, no snapshot is
/// needed; a single `Full` request is sufficient. If there are existing snapshots, `Fast` will be
/// used by default. Additionally, `Slow` and `Static` will be retrieved based on the TTL.
///
/// @author kongweiguang
pub(super) fn plan_server_monitor_tiers(
    current: Option<&ServerInfoSnapshot>,
    now_unix_ms: u64,
) -> Vec<ServerInfoTier> {
    let Some(current) = current else {
        return vec![ServerInfoTier::Full];
    };
    let mut tiers = vec![ServerInfoTier::Fast];
    if sampled_tier_expired(
        current.sample_times.slow_at_unix_ms,
        now_unix_ms,
        Duration::from_secs(15),
    ) {
        tiers.push(ServerInfoTier::Slow);
    }
    if sampled_tier_expired(
        current.sample_times.static_info_at_unix_ms,
        now_unix_ms,
        Duration::from_secs(300),
    ) {
        tiers.push(ServerInfoTier::Static);
    }
    tiers
}

/// After the number of consecutive sampling failures reaches this threshold, the background automatic polling will be paused to prevent the creation of new SSH connections to faulty or throttled hosts.
pub(super) const SERVER_MONITOR_MAX_CONSECUTIVE_FAILURES: u32 = 5;

/// Determine whether monitoring has been automatically paused due to continuous failures. Users can restore normal operation by manually refreshing the status, selecting a different target, or choosing a different automatic cycle interval.
///
/// @author kongweiguang
pub(super) const fn server_monitor_paused_after_failures(consecutive_failures: u32) -> bool {
    consecutive_failures >= SERVER_MONITOR_MAX_CONSECUTIVE_FAILURES
}

/// Proceed with monitoring after consecutive failures based on error categories: deterministic
/// errors such as authentication failures, non-Linux/system incompatibilities, or invalid targets.
/// Trigger a circuit breaker immediately (set it to an upper limit), to avoid repeating retries
/// within 51 seconds, which could lead to fail2ban/pam_faillock bans, or meaningless connection
/// attempts to Windows/macOS SSH hosts. For transient network/timeout errors, maintain an
/// exponential backoff of 5 attempts.
///
/// @author kongweiguang
pub(super) const fn next_server_monitor_failure_count(
    current: u32,
    code: kerminal_application::PublicErrorCode,
) -> u32 {
    match code {
        kerminal_application::PublicErrorCode::AuthenticationFailed
        | kerminal_application::PublicErrorCode::Unsupported
        | kerminal_application::PublicErrorCode::CapabilityNotSupported
        | kerminal_application::PublicErrorCode::NotFound
        | kerminal_application::PublicErrorCode::Invalid
        | kerminal_application::PublicErrorCode::ConfigurationCorrupt => {
            if current >= SERVER_MONITOR_MAX_CONSECUTIVE_FAILURES {
                current.saturating_add(1)
            } else {
                SERVER_MONITOR_MAX_CONSECUTIVE_FAILURES
            }
        }
        _ => current.saturating_add(1),
    }
}

/// If continuous sampling fails, the system will experience exponential backoff: 3s, 6s, 12s, 30s
/// respectively. Once the number of consecutive failures reaches a certain threshold, `None` will
/// be returned, and automatic polling will be paused. Once sampling is successful, the backoff
/// counter will be reset, and the default interval will be restored.
///
/// @author kongweiguang
pub(super) fn server_monitor_backoff_delay(
    base_interval: Duration,
    consecutive_failures: u32,
) -> Option<Duration> {
    if server_monitor_paused_after_failures(consecutive_failures) {
        return None;
    }
    if consecutive_failures == 0 {
        return Some(base_interval);
    }
    let backoff_secs = match consecutive_failures {
        1 => 3,
        2 => 6,
        3 => 12,
        _ => 30,
    };
    Some(base_interval.max(Duration::from_secs(backoff_secs)))
}

/// Missing or future timestamps will be treated as expired, thereby preventing any layer from becoming unable to refresh for a long time due to clock differences.
fn sampled_tier_expired(sampled_at_unix_ms: Option<u64>, now_unix_ms: u64, ttl: Duration) -> bool {
    let Some(sampled_at_unix_ms) = sampled_at_unix_ms else {
        return true;
    };
    if sampled_at_unix_ms > now_unix_ms {
        return true;
    }
    now_unix_ms.saturating_sub(sampled_at_unix_ms) >= ttl.as_millis().min(u64::MAX as u128) as u64
}

/// Obtain the current Unix milliseconds on this machine, used solely for comparison with the actual sampling time in the snapshot.
fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// When merging certain levels, only those fields that were actually sampled during this round are covered. For Fast mode, any unknown uptime values are cleared to prevent the display of outdated information.
///
/// @author kongweiguang
fn merge_server_info_snapshot(
    previous: Option<ServerInfoSnapshot>,
    incoming: ServerInfoSnapshot,
) -> ServerInfoSnapshot {
    let Some(mut merged) = previous.filter(|previous| previous.target == incoming.target) else {
        return incoming;
    };
    let times = incoming.sample_times.clone();
    if times.fast_at_unix_ms.is_some() {
        merged.sample_times.fast_at_unix_ms = times.fast_at_unix_ms;
        merged.uptime_seconds = incoming.uptime_seconds;
        merged.cpu.usage_percent = incoming.cpu.usage_percent;
        merged.cpu.per_core_percent = incoming.cpu.per_core_percent;
        merged.cpu.load_average = incoming.cpu.load_average;
        merged.memory = incoming.memory;
        merged.network_counters = incoming.network_counters;
        merged.network_rates = incoming.network_rates;
        merged.network_probe_status = incoming.network_probe_status;
    }
    if times.slow_at_unix_ms.is_some() {
        merged.sample_times.slow_at_unix_ms = times.slow_at_unix_ms;
        merged.disks = incoming.disks;
        merged.process_count = incoming.process_count;
        merged.running_process_count = incoming.running_process_count;
        merged.processes = incoming.processes;
        merged.disk_probe_status = incoming.disk_probe_status;
        merged.process_probe_status = incoming.process_probe_status;
    }
    if times.static_info_at_unix_ms.is_some() {
        merged.sample_times.static_info_at_unix_ms = times.static_info_at_unix_ms;
        merged.hostname = incoming.hostname;
        merged.operating_system = incoming.operating_system;
        merged.architecture = incoming.architecture;
        merged.kernel = incoming.kernel;
        merged.cpu.model = incoming.cpu.model;
    }
    if times.gpu_at_unix_ms.is_some() {
        merged.sample_times.gpu_at_unix_ms = times.gpu_at_unix_ms;
        merged.gpus = incoming.gpus;
        merged.gpu_probe_status = incoming.gpu_probe_status;
    }
    if times.npu_at_unix_ms.is_some() {
        merged.sample_times.npu_at_unix_ms = times.npu_at_unix_ms;
        merged.npus = incoming.npus;
        merged.npu_probe_status = incoming.npu_probe_status;
    }
    merged.captured_at_unix_ms = incoming.captured_at_unix_ms;
    merged
}

/// Retain the unknown results distinguished at the application layer; canceling the confirmation does not mean that the remote side did not execute the operation. Therefore, it is necessary to read-back the original target.
///
/// @author kongweiguang
fn mutation_error_message(error: AppError, cancellation_requested: bool) -> String {
    match error.public_code() {
        PublicErrorCode::OutcomeUnknown => error.public_message().to_owned(),
        PublicErrorCode::Cancelled if cancellation_requested => crate::locale::text(
            "用例已返回取消结果；远端操作可能已生效，正在重新读取原目标。",
            "The use case returned a cancellation result; the remote action may have taken effect. Refreshing the original target.",
        )
        .to_string(),
        _ => error.public_message().to_owned(),
    }
}

/// Only persistent definitions from the same generation that are still in the latest list will be accepted during confirmation. This prevents asynchronous refreshes from overriding user intentions.
///
/// @author kongweiguang
fn forward_delete_confirmation_current(
    expected: &PortForwardDefinition,
    pending: Option<&(PortForwardDefinition, u64)>,
    generation: u64,
    phase: super::state::SectionPhase,
    rows: Option<&[kerminal_application::operations::ManagedPortForwardSnapshot]>,
) -> bool {
    phase == super::state::SectionPhase::Ready
        && pending.is_some_and(|(definition, saved_generation)| {
            definition == expected && *saved_generation == generation
        })
        && rows.is_some_and(|rows| {
            rows.iter().any(|row| {
                row.persistent
                    && row.forward.id == expected.id
                    && row.forward.config == expected.config
            })
        })
}

/// Canceling and the unknown read-back may still have changed the remote state. Only after the read-back can the user decide what to do next.
///
/// @author kongweiguang
fn container_operation_error(
    error: AppError,
    cancellation_requested: bool,
) -> ContainerOperationOutcome {
    let unknown = error.public_code() == PublicErrorCode::OutcomeUnknown
        || (error.public_code() == PublicErrorCode::Cancelled && cancellation_requested);
    let message = mutation_error_message(error, cancellation_requested);
    if unknown {
        ContainerOperationOutcome::Unknown(message)
    } else {
        ContainerOperationOutcome::Failed(message)
    }
}

/// It’s important to distinguish between command responses and actual refresh results. This helps prevent situations where a successful operation is misrepresented as a failure, or where blind retries are allowed despite the actual status of the operation.
///
/// @author kongweiguang
fn container_operation_refresh_feedback(
    outcome: ContainerOperationOutcome,
    refreshed: bool,
) -> (String, bool) {
    if !refreshed {
        let message = match outcome {
            ContainerOperationOutcome::Applied => crate::locale::text(
                "操作命令已完成，但状态刷新失败。请刷新并核对后再操作。",
                "The command completed, but refreshing the state failed. Refresh and verify before acting again.",
            ).to_string(),
            ContainerOperationOutcome::NoChange => crate::locale::text(
                "目标没有变更，但状态刷新失败。请刷新并核对后再操作。",
                "No change was applied, but refreshing failed. Refresh and verify before acting again.",
            ).to_string(),
            ContainerOperationOutcome::Failed(message) | ContainerOperationOutcome::Unknown(message) => format!(
                "{message}\n{}",
                crate::locale::text("状态刷新失败，请刷新并核对后再操作。", "Refreshing failed. Refresh and verify before acting again."),
            ),
        };
        return (message, true);
    }
    match outcome {
        ContainerOperationOutcome::Applied => (
            crate::locale::text(
                "操作命令已完成，容器列表已刷新。",
                "The command completed and the container list was refreshed.",
            )
            .to_string(),
            false,
        ),
        ContainerOperationOutcome::NoChange => (
            crate::locale::text(
                "目标没有变更，容器列表已刷新。",
                "No change was applied; the container list was refreshed.",
            )
            .to_string(),
            false,
        ),
        ContainerOperationOutcome::Failed(message) => (message, true),
        ContainerOperationOutcome::Unknown(message) => (
            format!(
                "{message}\n{}",
                crate::locale::text(
                    "已刷新列表，请核对当前状态后再操作。",
                    "The list was refreshed. Verify the current state before acting again."
                ),
            ),
            true,
        ),
    }
}

/// For application-related errors, a unified response is provided through the `masked_public_message` endpoint. When the operation is successful, information regarding whether further retries are needed is retained.
fn mutation_message<T>(result: Result<&T, &AppError>) -> String
where
    T: HasRefreshRequired,
{
    match result {
        Ok(receipt) if receipt.refresh_required() => crate::locale::text(
            "操作已完成；读取状态失败，可单独重试刷新。",
            "The action completed; refresh failed and can be retried separately.",
        )
        .to_string(),
        Ok(_) => crate::locale::text("操作已完成。", "Action completed.").to_string(),
        Err(error) => error.public_message().to_owned(),
    }
}

/// When the tmux right rail displays a session list indicating success, only those recovery prompts for failed refreshes, execution errors, and unknown results are retained.
fn tmux_mutation_feedback(
    result: &Result<TmuxMutationReceipt, AppError>,
    cancellation_requested: bool,
    compact: bool,
) -> Option<String> {
    match result {
        Ok(receipt) if compact && !receipt.refresh_required => None,
        Ok(receipt) => Some(mutation_message(Ok(receipt))),
        Err(error) => Some(mutation_error_message(
            error.clone(),
            cancellation_requested,
        )),
    }
}

/// Only used to create/renamed tmux sessions that require the use of refresh_required. This provides lightweight formatting constraints.
trait HasRefreshRequired {
    /// Returns whether the mutation receipt requires independent refresh of the retry status.
    fn refresh_required(&self) -> bool;
}

impl HasRefreshRequired for TmuxMutationReceipt {
    /// Read the tmux mutation receipt flag to avoid confusing successful mutation updates with failed writes.
    fn refresh_required(&self) -> bool {
        self.refresh_required
    }
}

/// If the "kill" command returns false, it means that the target no longer exists. In such cases, it’s not possible to report a “deletion successful” status.
fn kill_session_result_message(result: Result<bool, AppError>) -> String {
    match result {
        Ok(true) => crate::locale::text("tmux session 已结束。", "tmux session ended.").to_string(),
        Ok(false) => crate::locale::text(
            "tmux session 已不存在，未执行结束操作。",
            "The tmux session no longer exists; no kill was performed.",
        )
        .to_string(),
        Err(error) => error.public_message().to_owned(),
    }
}

/// Only explicit Compose host metadata can be used to create Local/Remote file targets. Ambiguous relative paths and paths without a unique filename are not allowed.
pub(super) fn compose_config_endpoint(
    host_id: Option<kerminal_domain::identity::HostId>,
    source_path: &str,
    working_directory: Option<&str>,
) -> Option<(FileEndpoint, String)> {
    let source_path = source_path.trim();
    if source_path.is_empty() || source_path.chars().any(char::is_control) {
        return None;
    }
    let working_directory = working_directory
        .map(str::trim)
        .filter(|dir| !dir.is_empty());
    match host_id {
        None => {
            let source = PathBuf::from(source_path);
            let path = if source.is_absolute() {
                source
            } else {
                let working_directory = PathBuf::from(working_directory?);
                if !working_directory.is_absolute() {
                    return None;
                }
                working_directory.join(source)
            };
            let selection_name = path.file_name()?.to_str()?.to_owned();
            Some((FileEndpoint::Local { path }, selection_name))
        }
        Some(host_id) => {
            let absolute_path = if source_path.starts_with('/') {
                source_path.to_owned()
            } else {
                let working_directory = working_directory?;
                if !working_directory.starts_with('/') {
                    return None;
                }
                format!("{}/{source_path}", working_directory.trim_end_matches('/'))
            };
            let path = RemotePath::parse(&absolute_path).ok()?;
            if !path.as_str().starts_with('/') {
                return None;
            }
            let selection_name = path.as_str().rsplit('/').next()?.to_owned();
            (!selection_name.is_empty())
                .then_some((FileEndpoint::Remote { host_id, path }, selection_name))
        }
    }
}

/// The output area displays the actual runtime environment, host ID, local/distant targets, container names, and complete IDs.
fn container_output_target_label(target: &ContainerTarget, container_name: Option<&str>) -> String {
    let host = target.host_id.as_ref().map_or_else(
        || crate::locale::text("本机 CLI", "local CLI").to_string(),
        |id| format!("host {id}"),
    );
    let name = container_name.unwrap_or("—");
    format!(
        "{} · {host} · {name} ({})",
        match target.runtime {
            ContainerRuntime::Docker => "Docker",
            ContainerRuntime::Podman => "Podman",
        },
        target.container_id,
    )
}

#[cfg(test)]
#[path = "../../../tests/unit/operations_actions.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/operations_monitor.rs"]
mod monitor_tests;
