//! The state between container writes and authoritative updates is not represented by button clicks or command responses. The final list is not derived from these mechanisms.
//!
//! @author kongweiguang

use kerminal_core::model::{
    identity::HostId,
    operations::{
        ComposeAction, ComposeProjectTarget, ContainerAction, ContainerRuntime, ContainerTarget,
    },
};

/// Record actions for complete objects to avoid misplacing feedback due to projects with the same name or switching hosts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ContainerOperation {
    Container {
        target: ContainerTarget,
        action: ContainerAction,
    },
    Compose {
        target: ComposeProjectTarget,
        action: ComposeAction,
    },
}

impl ContainerOperation {
    /// A read-back of the host list can verify all changes to hosts and containers during operation.
    ///
    /// @author kongweiguang
    fn matches_scope(&self, host: &Option<HostId>, runtime: ContainerRuntime) -> bool {
        match self {
            Self::Container { target, .. } => &target.host_id == host && target.runtime == runtime,
            Self::Compose { target, .. } => &target.host_id == host && target.runtime == runtime,
        }
    }
}

/// Unknown results should always prevent further writes to the same host before refreshing, to avoid unexpected re-executions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ContainerOperationOutcome {
    Applied,
    NoChange,
    Failed(String),
    Unknown(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OperationPhase {
    Executing,
    Refreshing,
    NeedsRefresh,
}

#[derive(Clone, Debug)]
struct PendingOperation {
    operation: ContainerOperation,
    phase: OperationPhase,
    outcome: Option<ContainerOperationOutcome>,
}

/// Different hosts can retain the results to be verified separately; the same host still follows the existing busy policy in a serial manner.
#[derive(Default)]
pub(super) struct ContainerMutationTracker {
    pending: Vec<PendingOperation>,
}

impl ContainerMutationTracker {
    /// The same host does not accept new write operations before the last result is checked, to avoid repeated executions based on outdated states.
    ///
    /// @author kongweiguang
    pub(super) fn begin(&mut self, operation: ContainerOperation) -> bool {
        let blocked = match &operation {
            ContainerOperation::Container { target, .. } => {
                self.blocks_scope(&target.host_id, target.runtime)
            }
            ContainerOperation::Compose { target, .. } => {
                self.blocks_scope(&target.host_id, target.runtime)
            }
        };
        if blocked {
            return false;
        }
        self.pending.push(PendingOperation {
            operation,
            phase: OperationPhase::Executing,
            outcome: None,
        });
        true
    }

    /// After the command is returned, the object remains retained until its host list is read-back. Canceling and exceptions cannot directly unlock and retry.
    ///
    /// @author kongweiguang
    pub(super) fn complete(
        &mut self,
        operation: &ContainerOperation,
        outcome: ContainerOperationOutcome,
    ) {
        if let Some(pending) = self
            .pending
            .iter_mut()
            .find(|pending| &pending.operation == operation)
        {
            pending.phase = OperationPhase::Refreshing;
            pending.outcome = Some(outcome);
        }
    }

    /// Writing to the same host may affect the project and its containers. Therefore, the host and runtime are considered as serial boundaries.
    ///
    /// @author kongweiguang
    pub(super) fn blocks_scope(&self, host: &Option<HostId>, runtime: ContainerRuntime) -> bool {
        self.pending
            .iter()
            .any(|pending| pending.operation.matches_scope(host, runtime))
    }

    /// The read-back must be initiated after the command acknowledgment. Any read requests sent earlier cannot be verified even if they are delayed.
    ///
    /// @author kongweiguang
    pub(super) fn needs_refresh(&self, host: &Option<HostId>, runtime: ContainerRuntime) -> bool {
        self.pending.iter().any(|pending| {
            pending.phase != OperationPhase::Executing
                && pending.operation.matches_scope(host, runtime)
        })
    }

    /// Only the execution and waiting for the read-back phase to display animations are required. The static prompts after failure allow users to refresh manually.
    ///
    /// @author kongweiguang
    pub(super) fn container_loading(&self, target: &ContainerTarget) -> bool {
        self.pending.iter().any(|pending| {
            pending.phase != OperationPhase::NeedsRefresh
                && matches!(&pending.operation, ContainerOperation::Container { target: current, .. } if current == target)
        })
    }

    /// The cancel function can only be used on objects that are still being executed. Wait tokens cannot be borrowed from other hosts.
    ///
    /// @author kongweiguang
    pub(super) fn container_executing(&self, target: &ContainerTarget) -> bool {
        self.pending.iter().any(|pending| {
            pending.phase == OperationPhase::Executing
                && matches!(&pending.operation, ContainerOperation::Container { target: current, .. } if current == target)
        })
    }

    /// The project animation binds to the entire Compose identity, without relying on the displayed name for inference.
    ///
    /// @author kongweiguang
    pub(super) fn compose_loading(&self, target: &ComposeProjectTarget) -> bool {
        self.pending.iter().any(|pending| {
            pending.phase != OperationPhase::NeedsRefresh
                && matches!(&pending.operation, ContainerOperation::Compose { target: current, .. } if current == target)
        })
    }

    /// The cancel button is only bound to commands that have not yet been returned from the original project. There are no write operations that can be canceled during the refresh phase.
    ///
    /// @author kongweiguang
    pub(super) fn compose_executing(&self, target: &ComposeProjectTarget) -> bool {
        self.pending.iter().any(|pending| {
            pending.phase == OperationPhase::Executing
                && matches!(&pending.operation, ContainerOperation::Compose { target: current, .. } if current == target)
        })
    }

    /// Only consume data after the command returns, and read it from the host's authoritative data. If there is a failure, retain the gate information and the original result.
    ///
    /// @author kongweiguang
    pub(super) fn finish_refresh(
        &mut self,
        host: &Option<HostId>,
        runtime: ContainerRuntime,
        success: bool,
    ) -> Option<(ContainerOperationOutcome, bool)> {
        let index = self.pending.iter().position(|pending| {
            pending.phase != OperationPhase::Executing
                && pending.operation.matches_scope(host, runtime)
        })?;
        if success {
            let pending = self.pending.remove(index);
            pending.outcome.map(|outcome| (outcome, true))
        } else {
            let pending = &mut self.pending[index];
            pending.phase = OperationPhase::NeedsRefresh;
            pending.outcome.clone().map(|outcome| (outcome, false))
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/operations_container_mutation.rs"]
mod tests;
