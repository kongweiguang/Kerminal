//! Builds deterministic Bash probe state for reader tests.
//!
//! @author kongweiguang

use super::*;

impl BashProbeGate {
    /// Sets probe state directly so reader tests do not depend on a real handshake or writer.
    pub(in crate::sessions) fn bash_for_test(pending: bool) -> Self {
        Self::bash_for_test_with_deadline(pending, false)
    }

    /// Keeps an expired probe record, simulating a timeout that fired before cleanup.
    pub(in crate::sessions) fn bash_with_expired_probe_for_test() -> Self {
        Self::bash_for_test_with_deadline(true, true)
    }

    /// Uses the current instant as the deadline to represent expiry, avoiding reliance on real timers.
    fn bash_for_test_with_deadline(pending: bool, expired: bool) -> Self {
        let mut editing = EditingRuntime::new(1, Some("test-nonce".to_owned()));
        editing.status = EditingStatus::Installed {
            shell: EditingShell::Bash,
            version: "5.1.0".to_owned(),
        };
        if pending {
            let (reply, _receiver) = oneshot::channel();
            let now = tokio::time::Instant::now();
            editing.pending = Some(PendingProbe {
                id: 1,
                binding: UiSessionBinding {
                    session_id: kerminal_core::model::identity::SessionId::new(),
                    owner: SessionOwner::Mcp,
                    session_generation: 1,
                },
                context: TerminalCommandContextVersion {
                    session_generation: 1,
                    prompt_epoch: 0,
                    input_generation: 0,
                },
                deadline: if expired { now } else { now + PROBE_TIMEOUT },
                reply: Some(reply),
            });
        }
        Self::new(Arc::new(StdMutex::new(editing)), 1)
    }
}
