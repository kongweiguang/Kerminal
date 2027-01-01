//! The content entry reuses GPUI's action propagation instead of introducing another plugin command bus.
//!
//! @author kongweiguang

/// Opening a central page always focuses the existing instance; pages carry no persistent tab restore state.
#[derive(Clone, Debug, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.content.openPage", no_json, no_register)]
pub struct OpenContentPage {
    pub content_id: String,
}

/// A new tab carries an explicit content version, and the host still decides through workspace transactions whether it may be committed.

#[derive(Clone, Debug, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.content.openTab", no_json, no_register)]
pub struct OpenContentTab {
    pub content_id: String,
    pub title: String,
    pub state_version: u32,
    pub state: serde_json::Value,
}
