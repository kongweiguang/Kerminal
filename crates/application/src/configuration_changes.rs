//! Configure the port for external change notifications. This allows the desktop interface to be refreshed centrally, while still preserving each individual draft version of the changes made.
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_domain::preferences::ConfigurationRecoveryState;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Some merged configuration files have undergone changes. These changes relate to paths relative to the root configuration directory, and do not involve any modifications to the file contents or credentials.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigurationChangeEvent {
    pub relative_paths: Vec<String>,
    pub recovery_state: ConfigurationRecoveryState,
    pub full_rescan_required: bool,
}

/// The notification channel is shared by multiple panels. If the receiver lags behind, it is necessary to reread the entire configuration snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConfigurationChangeMessage {
    Changed(ConfigurationChangeEvent),
    RescanRequired,
    Cancelled,
    Closed,
}

/// The Infrastructure Watcher only publishes information regarding configuration changes that have been validated through root directory constraints and recovery checks.
pub trait ConfigurationChangeRepository: Send + Sync + 'static {
    /// Create separate cursors for each UI or external consumer, so that subscribers do not share events with each other.
    fn subscribe_changes(&self) -> broadcast::Receiver<ConfigurationChangeEvent>;

    /// Provides the latest version of the gate when subscriptions fall behind or when full refresh is requested. Consumers are not required to re-explore the file.
    fn recovery_state(&self) -> ConfigurationRecoveryState;
}

/// An application notification service that can be shared across pages. The subscription itself does not initiate any watchers or trigger any file reads.
#[derive(Clone)]
pub struct ConfigurationChangeService {
    repository: Arc<dyn ConfigurationChangeRepository>,
}

impl ConfigurationChangeService {
    /// The shared watcher resources have been injected into the desktop environment. The lifecycle of these watchers is now managed by the composition root.
    pub fn new(repository: Arc<dyn ConfigurationChangeRepository>) -> Self {
        Self { repository }
    }

    /// Return to the independent subscription mode. Subscribers should discard the receiver when their panel is closed or the application exits.
    pub fn subscribe(&self) -> ConfigurationChangeSubscription {
        ConfigurationChangeSubscription {
            receiver: self.repository.subscribe_changes(),
        }
    }

    /// Return to the current recovery state of the shared storage. Subscribers should update and write to the gate when processing `RescanRequired`.
    pub fn recovery_state(&self) -> ConfigurationRecoveryState {
        self.repository.recovery_state()
    }
}

/// A receiving cursor; explicitly requires a full read when there is a bounded channel overflow, to avoid silently missing external modifications.
pub struct ConfigurationChangeSubscription {
    receiver: broadcast::Receiver<ConfigurationChangeEvent>,
}

impl ConfigurationChangeSubscription {
    /// Wait for events and cancel signals simultaneously to ensure that the backend subscription to the future can exit properly after the page is destroyed.
    pub async fn recv(&mut self, cancellation: CancellationToken) -> ConfigurationChangeMessage {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => ConfigurationChangeMessage::Cancelled,
            result = self.receiver.recv() => match result {
                Ok(event) => ConfigurationChangeMessage::Changed(event),
                Err(broadcast::error::RecvError::Lagged(_)) => ConfigurationChangeMessage::RescanRequired,
                Err(broadcast::error::RecvError::Closed) => ConfigurationChangeMessage::Closed,
            },
        }
    }
}
