//! Quick Open and the command palette share dynamic directory queries, stable target identity, and a unified cancellation boundary.
//!
//! @author kongweiguang

mod model;
mod view;

pub use model::{
    QuickOpenEntry, QuickOpenEvent, QuickOpenMode, QuickOpenOpenContext, QuickOpenPluginCommand,
    QuickOpenSelection, QuickOpenTerminalTarget,
};
pub use view::QuickOpenView;

#[cfg(test)]
#[path = "../../../tests/unit/quick_open.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/quick_open_interaction.rs"]
mod interaction_tests;
