//! Serialize commands from the same terminal to avoid overlapping between workflows, segments, and broadcasts.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

use kerminal_domain::identity::SessionId;
use tokio::sync::{Mutex, OwnedMutexGuard};

/// The session command mutex table only holds weak references. The locks of idle sessions are reclaimed during the next access.
#[derive(Clone, Default)]
pub(super) struct SessionCommandCoordinator {
    locks: Arc<Mutex<HashMap<SessionId, Weak<Mutex<()>>>>>,
}

impl SessionCommandCoordinator {
    /// Commands within the same session are executed serially, while commands from different sessions can be executed concurrently.
    pub(super) async fn acquire(&self, session_id: &SessionId) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().await;
            locks.retain(|_, lock| lock.strong_count() > 0);
            match locks.get(session_id).and_then(Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(Mutex::new(()));
                    locks.insert(session_id.clone(), Arc::downgrade(&lock));
                    lock
                }
            }
        };
        lock.lock_owned().await
    }
}
