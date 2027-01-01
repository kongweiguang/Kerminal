//! The dedicated read entry for testing `plugins::tools`.
//!
//! These methods are only used for asserting the projection generation and the already saved
//! projections. They do not participate in production scheduling. They are placed in `tests/unit`
//! because this file is compiled as a sub-module of `tools`, allowing access to private fields of
//! the parent module. In `src`, only references to `#[cfg(test)] #[path] mod` are retained, to
//! avoid having test-only items in the production module.
//!
//! @author kongweiguang

use super::{PluginTools, ProjectionTicket, ToolProjection};

impl ProjectionTicket {
    /// Testing the read-only generation; production scheduling is determined by the current projection comparison, without exposing variable construction entries.
    ///
    /// @author kongweiguang
    pub(crate) fn generation(self) -> u64 {
        self.generation
    }
}

impl PluginTools {
    /// Test the generation that actually initiated the lifecycle; only observe, no participation in scheduling.
    ///
    /// @author kongweiguang
    pub(crate) fn attempted_projection_generations_for_test(&self) -> Vec<u64> {
        self.attempted_projection_generations.clone()
    }

    /// Tested the currently stored projection, used to create old-generation tickets with the same value. The production path does not expose the projection snapshot.
    ///
    /// @author kongweiguang
    pub(crate) fn current_projection_for_test(&self) -> Option<ToolProjection> {
        self.projection.clone()
    }
}
