//! Shared async executor of the desktop and headless processes, reused by PTY, MCP, and transfer tasks.
//!
//! @author kongweiguang

use std::time::Duration;

use tokio::runtime::{Builder, Handle, Runtime};

/// Ownership handle of the application-level runtime; the UI thread never runs blocking IO through it.
pub struct ApplicationRuntime {
    runtime: Runtime,
}

impl ApplicationRuntime {
    /// Use a small fixed worker count and enable the drivers Tokio needs, avoiding per-service runtimes.
    pub fn new() -> Result<Self, std::io::Error> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("kerminal-runtime")
            .enable_all()
            .build()?;
        Ok(Self { runtime })
    }

    /// Clone a lightweight runtime handle; services hold only execution capability, not thread pool lifecycle ownership.
    pub fn handle(&self) -> Handle {
        self.runtime.handle().clone()
    }

    /// Run ordered cleanup futures after the GPUI event loop exits; blocking boundaries exist only on the process exit path.
    pub fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    /// Bounded wait for background tasks to end, avoiding hanging the process forever on exit and never called on the UI thread.
    pub fn shutdown(self) {
        self.runtime.shutdown_timeout(Duration::from_secs(5));
    }
}
