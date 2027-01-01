//! About information is taken directly from Cargo package metadata and the repository-root license, avoiding version and license copy drift.
//!
//! @author kongweiguang

use gpui_kit::Context;
use url::Url;

use super::UpdatesPanel;

/// The version of the UI package currently running; update candidate versions are still provided separately by UpdateService.
pub(super) const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// The SPDX identifier follows the current package metadata, so the About page never maintains a second license configuration.
pub(super) const LICENSE_SPDX: &str = env!("CARGO_PKG_LICENSE");
/// The project repository follows the current package metadata instead of copying the repository URL into UI copy.
pub(super) const PROJECT_REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
/// Embeds the repository-root license directly, so viewing it depends on neither the network nor the install directory layout.
pub(super) const LICENSE_TEXT: &str = include_str!("../../../../../LICENSE");

/// Hands only credential-less HTTPS repository URLs to the desktop opener, rejecting non-web URIs in build metadata.
pub(super) fn repository_url() -> Option<&'static str> {
    let repository = Url::parse(PROJECT_REPOSITORY).ok()?;
    if repository.scheme() != "https"
        || repository.host_str().is_none_or(str::is_empty)
        || !repository.username().is_empty()
        || repository.password().is_some()
    {
        return None;
    }
    Some(PROJECT_REPOSITORY)
}

impl UpdatesPanel {
    /// The license text expands inline as a collapsible section, so the About entry neither opens new windows nor disturbs update state.
    pub(super) fn toggle_about_license(&mut self, cx: &mut Context<Self>) {
        self.about_license_expanded = !self.about_license_expanded;
        cx.notify();
    }
}
