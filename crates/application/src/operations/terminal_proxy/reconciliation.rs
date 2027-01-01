//! Read the proxy application's state using the token stored in the terminal. No side effects from apply/restore operations will be recreated.
//!
//! @author kongweiguang

use std::time::Duration;

use kerminal_domain::{
    connections::RemoteShellDialect,
    identity::SessionId,
    sessions::{SessionInfo, SessionLifecycle, SessionOwner, SessionTarget},
};
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use super::{
    CurrentTerminalProxyRequest, TerminalProxyApplication, TerminalProxyUnavailableReason,
    clean_prompt_reason,
    policy::{
        ProxyApplicationKey, ProxyApplicationResolution, ReconciliationReservation,
        StoredProxyApplication,
    },
};
use crate::{
    AppError, AppResult, PublicErrorCode,
    sessions::{
        ShellCommandOutcome, ShellCommandRequest, ShellCommandUnknownReason,
        TerminalCommandContext, UiSessionBinding,
    },
};

const RECONCILIATION_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const RECONCILIATION_PROMPT_WAIT: Duration = Duration::from_secs(2);

/// The read-back confirmation is accurately linked to the original forwarding, session, and transport generation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalProxyReconcileResult {
    pub forward_id: String,
    pub session_id: SessionId,
    pub session_generation: u64,
    pub outcome: TerminalProxyReconcileOutcome,
}

/// The read-back only returns a definite result when the comparison between the shell marker and the environment indicates a valid state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalProxyReconcileOutcome {
    Applied,
    AppliedWithChanges,
    Restored,
    PartiallyRestored,
    NotApplied,
    NoTrackedState,
    SessionGenerationEnded,
    Busy,
    Unknown {
        reason: ShellCommandUnknownReason,
    },
    ProbeFailed {
        exit_code: i32,
    },
    NotAvailable {
        reason: TerminalProxyUnavailableReason,
    },
}

/// The probe inside the shell only returns a boolean exit code, and does not print any environment variables or backup values to the terminal.
pub(super) struct ProxyProbeScripts {
    pub restore_full: String,
    pub restore_partial: String,
    pub active: String,
    pub applied: String,
    pub backups_complete: String,
    pub values_match: String,
    pub clear_restore_marker: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ProbeResult {
    Value(bool),
    Unknown(ShellCommandUnknownReason),
    NotAvailable(TerminalProxyUnavailableReason),
    Failed(i32),
}

pub(super) enum ReconcileDecision {
    Keep(TerminalProxyReconcileOutcome),
    Remove(TerminalProxyReconcileOutcome),
}

impl TerminalProxyApplication {
    /// Read-back the unknown operation through the same managed exec channel; handle the brief interval between completion and the next prompt by waiting for the probe, without re-writing the data.
    pub async fn reconcile_current(
        &self,
        request: CurrentTerminalProxyRequest,
        cancellation: CancellationToken,
    ) -> AppResult<TerminalProxyReconcileResult> {
        let binding = request.binding;
        let session_id = binding.session_id.clone();
        let generation = binding.session_generation;
        let result = |outcome| TerminalProxyReconcileResult {
            forward_id: request.forward_id.clone(),
            session_id: session_id.clone(),
            session_generation: generation,
            outcome,
        };
        let Some(session) = self.session_info(&session_id).await? else {
            self.future_policy.discard_session_applications(&session_id);
            return Ok(result(
                TerminalProxyReconcileOutcome::SessionGenerationEnded,
            ));
        };
        if matches!(
            session.lifecycle,
            SessionLifecycle::Exited | SessionLifecycle::Closed | SessionLifecycle::Failed
        ) {
            self.future_policy.discard_session_applications(&session_id);
            return Ok(result(
                TerminalProxyReconcileOutcome::SessionGenerationEnded,
            ));
        }
        if session.lifecycle != SessionLifecycle::Running {
            return Ok(result(TerminalProxyReconcileOutcome::NotAvailable {
                reason: TerminalProxyUnavailableReason::SessionNotRunning,
            }));
        }
        if !matches!(binding.owner, SessionOwner::Ui { .. }) || session.owner != binding.owner {
            return Ok(result(TerminalProxyReconcileOutcome::NotAvailable {
                reason: TerminalProxyUnavailableReason::SessionBindingMismatch,
            }));
        }
        if !matches!(&session.target, SessionTarget::Ssh(_)) {
            return Ok(result(TerminalProxyReconcileOutcome::NotAvailable {
                reason: TerminalProxyUnavailableReason::TargetNotSsh,
            }));
        }
        let context = match self
            .sessions
            .terminal_command_context(session_id.clone())
            .await
        {
            Ok(context) => context,
            Err(error)
                if matches!(
                    error.public_code(),
                    PublicErrorCode::CapabilityNotSupported | PublicErrorCode::Unsupported
                ) =>
            {
                return Ok(result(TerminalProxyReconcileOutcome::NotAvailable {
                    reason: TerminalProxyUnavailableReason::ShellIntegrationUnavailable,
                }));
            }
            Err(error) => return Err(error),
        };
        if context.session_generation > generation {
            self.future_policy
                .discard_older_session_generations(&session_id, context.session_generation);
            return Ok(result(
                TerminalProxyReconcileOutcome::SessionGenerationEnded,
            ));
        }
        if context.session_id != session_id
            || context.owner != binding.owner
            || context.session_generation != generation
        {
            return Ok(result(TerminalProxyReconcileOutcome::NotAvailable {
                reason: TerminalProxyUnavailableReason::SessionBindingMismatch,
            }));
        }
        if let Some(reason) = clean_prompt_reason(&context)
            && reason != TerminalProxyUnavailableReason::PromptNotReady
        {
            return Ok(result(TerminalProxyReconcileOutcome::NotAvailable {
                reason,
            }));
        }

        let key = ProxyApplicationKey {
            session_id: session_id.clone(),
            session_generation: generation,
            forward_id: request.forward_id.clone(),
        };
        let application = match self.future_policy.begin_reconciliation(&key) {
            ReconciliationReservation::Acquired(application) => application,
            ReconciliationReservation::Busy => {
                return Ok(result(TerminalProxyReconcileOutcome::Busy));
            }
            ReconciliationReservation::Missing => {
                return Ok(result(TerminalProxyReconcileOutcome::NoTrackedState));
            }
        };
        let decision = self
            .reconcile_application(&session, &context, &binding, &application, cancellation)
            .await;
        match decision {
            Ok(ReconcileDecision::Keep(outcome)) => {
                let resolution = match outcome {
                    TerminalProxyReconcileOutcome::Applied
                    | TerminalProxyReconcileOutcome::AppliedWithChanges => {
                        ProxyApplicationResolution::ReadyToRestore
                    }
                    _ => ProxyApplicationResolution::NeedsReconciliation,
                };
                self.future_policy.finish_reconciliation(&key, resolution);
                Ok(result(outcome))
            }
            Ok(ReconcileDecision::Remove(outcome)) => {
                self.future_policy
                    .finish_reconciliation(&key, ProxyApplicationResolution::Remove);
                Ok(result(outcome))
            }
            Err(error) => {
                self.future_policy
                    .finish_reconciliation(&key, ProxyApplicationResolution::NeedsReconciliation);
                Err(error)
            }
        }
    }

    /// Verifies the just-completed restore command marker; exit 0 alone is not proof of full or partial recovery.
    pub(super) async fn verify_restore(
        &self,
        session: &SessionInfo,
        context: &TerminalCommandContext,
        binding: &UiSessionBinding,
        application: &StoredProxyApplication,
        cancellation: CancellationToken,
    ) -> AppResult<ReconcileDecision> {
        self.reconcile_application(session, context, binding, application, cancellation)
            .await
    }

    /// Proceed with the sequential query of restore, active, backup, and environment matching markers. Any uncertainties will immediately interrupt the subsequent probe process, while the recovery state will be retained.
    async fn reconcile_application(
        &self,
        session: &SessionInfo,
        context: &TerminalCommandContext,
        binding: &UiSessionBinding,
        application: &StoredProxyApplication,
        cancellation: CancellationToken,
    ) -> AppResult<ReconcileDecision> {
        let probes = build_probe_scripts(
            &application.proxy_url,
            application.dialect,
            &application.token,
        )?;
        for (script, outcome) in [
            (
                probes.restore_full.as_str(),
                TerminalProxyReconcileOutcome::Restored,
            ),
            (
                probes.restore_partial.as_str(),
                TerminalProxyReconcileOutcome::PartiallyRestored,
            ),
        ] {
            match self
                .run_proxy_probe(session, context, binding, script, cancellation.clone())
                .await?
            {
                ProbeResult::Value(true) => {
                    match self
                        .run_proxy_probe(
                            session,
                            context,
                            binding,
                            &probes.clear_restore_marker,
                            cancellation.clone(),
                        )
                        .await?
                    {
                        ProbeResult::Value(true) => {
                            return Ok(ReconcileDecision::Remove(outcome));
                        }
                        cleanup => return Ok(keep_probe_result(cleanup)),
                    }
                }
                ProbeResult::Value(false) => {}
                other => return Ok(keep_probe_result(other)),
            }
        }

        let active = match self
            .run_proxy_probe(
                session,
                context,
                binding,
                &probes.active,
                cancellation.clone(),
            )
            .await?
        {
            ProbeResult::Value(active) => active,
            other => return Ok(keep_probe_result(other)),
        };
        let backups = match self
            .run_proxy_probe(
                session,
                context,
                binding,
                &probes.backups_complete,
                cancellation.clone(),
            )
            .await?
        {
            ProbeResult::Value(backups) => backups,
            other => return Ok(keep_probe_result(other)),
        };
        if !active && !backups {
            // A tracked token with no matching shell marker is ambiguous: the script may have
            // been interrupted or the user may have changed private shell variables. Keep the
            // token for later readback or generation-end cleanup instead of claiming no effect.
            return Ok(ReconcileDecision::Keep(
                TerminalProxyReconcileOutcome::Unknown {
                    reason: ShellCommandUnknownReason::MissingCompletion,
                },
            ));
        }
        if !active || !backups {
            return Ok(ReconcileDecision::Keep(
                TerminalProxyReconcileOutcome::Unknown {
                    reason: ShellCommandUnknownReason::MissingCompletion,
                },
            ));
        }
        let applied = self
            .run_proxy_probe(
                session,
                context,
                binding,
                &probes.applied,
                cancellation.clone(),
            )
            .await?;
        if let Some(decision) = unresolved_probe(applied.clone()) {
            return Ok(decision);
        }
        let applied = match applied {
            ProbeResult::Value(applied) => applied,
            other => return Ok(keep_probe_result(other)),
        };
        if !applied {
            return Ok(ReconcileDecision::Keep(
                TerminalProxyReconcileOutcome::Unknown {
                    reason: ShellCommandUnknownReason::MissingCompletion,
                },
            ));
        }
        let values_match = self
            .run_proxy_probe(
                session,
                context,
                binding,
                &probes.values_match,
                cancellation,
            )
            .await?;
        match values_match {
            ProbeResult::Value(true) => Ok(ReconcileDecision::Keep(
                TerminalProxyReconcileOutcome::Applied,
            )),
            ProbeResult::Value(false) => Ok(ReconcileDecision::Keep(
                TerminalProxyReconcileOutcome::AppliedWithChanges,
            )),
            other => Ok(keep_probe_result(other)),
        }
    }

    /// The probe waits for the clean prompt of the original shell before and after, to prevent the caller from misinterpreting the terminal availability when the last D occurs earlier than B.
    async fn run_proxy_probe(
        &self,
        session: &SessionInfo,
        _context: &TerminalCommandContext,
        binding: &UiSessionBinding,
        command: &str,
        cancellation: CancellationToken,
    ) -> AppResult<ProbeResult> {
        if cancellation.is_cancelled() {
            return Ok(ProbeResult::Unknown(ShellCommandUnknownReason::Cancelled));
        }
        match self.wait_for_probe_prompt(binding, &cancellation).await {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => return Ok(ProbeResult::NotAvailable(reason)),
            Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
                return Ok(ProbeResult::Unknown(ShellCommandUnknownReason::Cancelled));
            }
            Err(error) => return Err(error),
        }
        let command_id = uuid::Uuid::new_v4().to_string();
        let request = ShellCommandRequest {
            session_id: session.session_id.clone(),
            expected_ui_binding: Some(binding.clone()),
            command_id: command_id.clone(),
            command: command.to_owned(),
            timeout: RECONCILIATION_COMMAND_TIMEOUT,
        };
        match self
            .sessions
            .execute_shell_command(request, cancellation.clone())
            .await
        {
            Ok(ShellCommandOutcome::Finished {
                exit_code: exit_code @ (0 | 1),
                ..
            }) => match self.wait_for_probe_prompt(binding, &cancellation).await {
                Ok(Ok(())) => Ok(ProbeResult::Value(exit_code == 0)),
                Ok(Err(reason)) => Ok(ProbeResult::NotAvailable(reason)),
                Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
                    Ok(ProbeResult::Unknown(ShellCommandUnknownReason::Cancelled))
                }
                Err(error) => Err(error),
            },
            Ok(ShellCommandOutcome::Finished { exit_code, .. }) => {
                Ok(ProbeResult::Failed(exit_code))
            }
            Ok(ShellCommandOutcome::Unknown { reason, .. }) => Ok(ProbeResult::Unknown(reason)),
            Err(error) => match error.public_code() {
                PublicErrorCode::CapabilityNotSupported | PublicErrorCode::Unsupported => {
                    Ok(ProbeResult::NotAvailable(
                        TerminalProxyUnavailableReason::ShellIntegrationUnavailable,
                    ))
                }
                PublicErrorCode::Conflict => Ok(ProbeResult::NotAvailable(
                    TerminalProxyUnavailableReason::PromptNotReady,
                )),
                PublicErrorCode::Cancelled => {
                    Ok(ProbeResult::Unknown(ShellCommandUnknownReason::Cancelled))
                }
                PublicErrorCode::Timeout => {
                    Ok(ProbeResult::Unknown(ShellCommandUnknownReason::TimedOut))
                }
                PublicErrorCode::OutcomeUnknown => Ok(ProbeResult::Unknown(
                    ShellCommandUnknownReason::MissingCompletion,
                )),
                _ => Err(error),
            },
        }
    }

    /// D indicates that the command has ended, while B may arrive later. After subscribing, check the original session to avoid missing prompts and overwriting user inputs during the waiting period.
    ///
    /// @author kongweiguang
    async fn wait_for_probe_prompt(
        &self,
        binding: &UiSessionBinding,
        cancellation: &CancellationToken,
    ) -> AppResult<Result<(), TerminalProxyUnavailableReason>> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("代理回读已取消"));
        }
        let first = self
            .sessions
            .terminal_command_context(binding.session_id.clone())
            .await?;
        if first.session_id != binding.session_id
            || first.owner != binding.owner
            || first.session_generation != binding.session_generation
        {
            return Ok(Err(TerminalProxyUnavailableReason::SessionBindingMismatch));
        }
        let Some(reason) = clean_prompt_reason(&first) else {
            return Ok(Ok(()));
        };
        if reason != TerminalProxyUnavailableReason::PromptNotReady || first.prompt_ready {
            return Ok(Err(reason));
        }

        let mut changes = self.sessions.subscribe(binding.session_id.clone()).await?;
        let deadline = Instant::now() + RECONCILIATION_PROMPT_WAIT;
        loop {
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("代理回读已取消"));
            }
            let current = self
                .sessions
                .terminal_command_context(binding.session_id.clone())
                .await?;
            if current.session_id != binding.session_id
                || current.owner != binding.owner
                || current.session_generation != binding.session_generation
            {
                return Ok(Err(TerminalProxyUnavailableReason::SessionBindingMismatch));
            }
            if current.input_generation != first.input_generation {
                return Ok(Err(TerminalProxyUnavailableReason::PromptNotReady));
            }
            match clean_prompt_reason(&current) {
                None => return Ok(Ok(())),
                Some(TerminalProxyUnavailableReason::PromptNotReady) if !current.prompt_ready => {}
                Some(reason) => return Ok(Err(reason)),
            }
            match timeout_at(deadline, changes.recv(cancellation)).await {
                Ok(Ok(Some(_))) => {}
                Ok(Ok(None)) => {
                    return Ok(Err(TerminalProxyUnavailableReason::SessionNotRunning));
                }
                Ok(Err(error)) => return Err(error),
                Err(_) => return Ok(Err(TerminalProxyUnavailableReason::PromptNotReady)),
            }
        }
    }
}

/// Convert probe failures, cancellations, and capability deficiencies into read-back results that retain credentials.
fn keep_probe_result(result: ProbeResult) -> ReconcileDecision {
    let outcome = match result {
        ProbeResult::Unknown(reason) => TerminalProxyReconcileOutcome::Unknown { reason },
        ProbeResult::NotAvailable(reason) => TerminalProxyReconcileOutcome::NotAvailable { reason },
        ProbeResult::Failed(exit_code) => TerminalProxyReconcileOutcome::ProbeFailed { exit_code },
        ProbeResult::Value(_) => TerminalProxyReconcileOutcome::Unknown {
            reason: ShellCommandUnknownReason::MissingCompletion,
        },
    };
    ReconcileDecision::Keep(outcome)
}

/// Convert the execution results other than the probe values into a safe, retained state.
fn unresolved_probe(result: ProbeResult) -> Option<ReconcileDecision> {
    match result {
        ProbeResult::Value(_) => None,
        other => Some(keep_probe_result(other)),
    }
}

/// Generate commands for removing output checks and private restore markers, based on dialect information.
pub(super) fn build_probe_scripts(
    proxy_url: &str,
    dialect: RemoteShellDialect,
    token: &str,
) -> AppResult<ProxyProbeScripts> {
    if proxy_url.is_empty()
        || proxy_url.len() > 2_048
        || proxy_url.chars().any(char::is_control)
        || token.is_empty()
        || !token.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return Err(AppError::invalid("SOCKS 回读参数无效"));
    }
    let prefix = format!("__KERMINAL_PROXY_{token}");
    let names = [
        "ALL_PROXY_UPPER",
        "ALL_PROXY_LOWER",
        "NO_PROXY_UPPER",
        "NO_PROXY_LOWER",
    ]
    .map(|label| format!("{prefix}_{label}"));
    let (restore_full, restore_partial, active, applied, backups_complete, values_match, clear) =
        match dialect {
            RemoteShellDialect::Posix => {
                let full = posix_param(&format!("{prefix}_RESTORE_RESULT"), "");
                let active = posix_param(&format!("{prefix}_ACTIVE"), "");
                let applied = posix_param(&format!("{prefix}_APPLIED"), "");
                let backups = names
                    .iter()
                    .map(|name| {
                        format!("test \"{}\" = x", posix_param(&format!("{name}_SET"), "+x"))
                    })
                    .collect::<Vec<_>>()
                    .join(" && ");
                let values = ["ALL_PROXY", "all_proxy"]
                    .iter()
                    .map(|name| {
                        format!(
                            "test \"{}\" = {}",
                            posix_param(name, "-"),
                            posix_quote(proxy_url)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" && ");
                let clear_names = std::iter::once(format!("{prefix}_RESTORE_RESULT"))
                    .chain([
                        format!("{prefix}_ACTIVE"),
                        format!("{prefix}_APPLIED"),
                        format!("{prefix}_RESTORE"),
                    ])
                    .chain(
                        names
                            .iter()
                            .flat_map(|name| [format!("{name}_SET"), format!("{name}_VALUE")]),
                    )
                    .collect::<Vec<_>>();
                (
                    format!("test \"{full}\" = full"),
                    format!("test \"{full}\" = partial"),
                    format!("test \"{active}\" = {}", posix_quote(token)),
                    format!("test \"{applied}\" = {}", posix_quote(token)),
                    backups,
                    values,
                    format!("unset {}", clear_names.join(" ")),
                )
            }
            RemoteShellDialect::Fish => {
                let full = fish_var(&format!("{prefix}_RESTORE_RESULT"));
                let active = fish_var(&format!("{prefix}_ACTIVE"));
                let applied = fish_var(&format!("{prefix}_APPLIED"));
                let backups = names
                    .iter()
                    .map(|name| format!("set -q {name}_SET"))
                    .collect::<Vec<_>>()
                    .join("; and ");
                let values = ["ALL_PROXY", "all_proxy"]
                    .iter()
                    .map(|name| format!("test \"{}\" = {}", fish_var(name), fish_quote(proxy_url)))
                    .collect::<Vec<_>>()
                    .join("; and ");
                let clear_names = std::iter::once(format!("{prefix}_RESTORE_RESULT"))
                    .chain([
                        format!("{prefix}_ACTIVE"),
                        format!("{prefix}_APPLIED"),
                        format!("{prefix}_RESTORE"),
                    ])
                    .chain(
                        names
                            .iter()
                            .flat_map(|name| [format!("{name}_SET"), format!("{name}_VALUE")]),
                    )
                    .collect::<Vec<_>>();
                (
                    format!("test \"{full}\" = full"),
                    format!("test \"{full}\" = partial"),
                    format!("test \"{active}\" = {}", fish_quote(token)),
                    format!("test \"{applied}\" = {}", fish_quote(token)),
                    backups,
                    values,
                    format!("set -e {}", clear_names.join(" ")),
                )
            }
            RemoteShellDialect::PowerShell => {
                let full = format!("$global:{prefix}_RESTORE_RESULT -ceq 'full'");
                let partial = format!("$global:{prefix}_RESTORE_RESULT -ceq 'partial'");
                let active = format!("$global:{prefix}_ACTIVE -ceq {}", powershell_quote(token));
                let applied = format!("$global:{prefix}_APPLIED -ceq {}", powershell_quote(token));
                let backups = names
                    .iter()
                    .map(|name| format!("(Test-Path Variable:global:{name}_SET)"))
                    .collect::<Vec<_>>()
                    .join(" -and ");
                let values = ["ALL_PROXY", "all_proxy"]
                    .iter()
                    .map(|name| format!("$env:{name} -ceq {}", powershell_quote(proxy_url)))
                    .collect::<Vec<_>>()
                    .join(" -and ");
                let clear_names = std::iter::once(format!("{prefix}_RESTORE_RESULT"))
                    .chain([
                        format!("{prefix}_ACTIVE"),
                        format!("{prefix}_APPLIED"),
                        format!("{prefix}_RESTORE"),
                    ])
                    .chain(
                        names
                            .iter()
                            .flat_map(|name| [format!("{name}_SET"), format!("{name}_VALUE")]),
                    )
                    .collect::<Vec<_>>();
                (
                    powershell_bool(&full),
                    powershell_bool(&partial),
                    powershell_bool(&active),
                    powershell_bool(&applied),
                    powershell_bool(&backups),
                    powershell_bool(&values),
                    format!(
                        "Remove-Variable -Scope Global -Name {} -ErrorAction SilentlyContinue",
                        clear_names
                            .iter()
                            .map(|name| powershell_quote(name))
                            .collect::<Vec<_>>()
                            .join(",")
                    ),
                )
            }
            RemoteShellDialect::Unknown => {
                return Err(AppError::capability_not_supported(
                    "proxy shell dialect is unknown",
                ));
            }
        };
    Ok(ProxyProbeScripts {
        restore_full,
        restore_partial,
        active,
        applied,
        backups_complete,
        values_match,
        clear_restore_marker: clear,
    })
}

/// Use dynamic variable names to construct POSIX parameter expansions. The backup values will not be included in the command text.
fn posix_param(name: &str, suffix: &str) -> String {
    format!("${{{name}{suffix}}}")
}

/// Construct a Fish variable reference using the verified name.
fn fish_var(name: &str) -> String {
    format!("${name}")
}

/// Map the false value to a silent error state for the PowerShell boolean probe, so that it can be returned as an exit code by OSC 133 D.
fn powershell_bool(expression: &str) -> String {
    format!(
        "if ({expression}) {{ $global:LASTEXITCODE = $null; $null = $true }} else {{ $global:LASTEXITCODE = 1; Write-Error -Message 'probe-failed' -ErrorAction SilentlyContinue }}"
    )
}

/// Encode the proxy URL according to POSIX single quotes rules. It is not allowed for the value to affect the probe syntax.
fn posix_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Encode the proxy URL using Fish single-quote formatting rules.
fn fish_quote(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Encode the proxy URL using PowerShell single-quote formatting rules.
fn powershell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}
