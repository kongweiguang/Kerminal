//! Built-in RDP tab, canvas, and input boundaries.
//!
//! @author kongweiguang

mod canvas;
pub mod content;
pub(crate) mod fullscreen;
#[allow(dead_code)]
// Keeps the complete stage-3A encoding contract for later input adaptation and test reuse.
pub(crate) mod input;
mod password;
mod pointer;
mod toolbar;
mod toolbar_controls;
pub(crate) use toolbar::phase_label;
pub mod view;
