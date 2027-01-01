//! Window-thread projection of validated native views; dynamic values only read host-held data snapshots.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, sync::Arc};

use kerminal_plugin_protocol::native::{NativeNode, NativeView};
use serde_json::Value;

use super::state::{BindingPath, ViewState, ViewStateError};

/// Static nodes and per-instance dynamic data are separated, so remote updates never replace drafts being edited.
pub struct NativeViewProjection {
    view: Arc<NativeView>,
    state: ViewState,
    translations: Arc<BTreeMap<String, BTreeMap<String, String>>>,
    locale: String,
}

impl NativeViewProjection {
    /// View structure must be validated upfront; each opened instance owns independent draft and pagination caches.
    pub fn new(view: Arc<NativeView>, generation: u64) -> Self {
        let state = ViewState::new(Value::Object(view.data.clone()), generation);
        Self {
            view,
            state,
            translations: Arc::new(BTreeMap::new()),
            locale: "en".to_owned(),
        }
    }

    /// Assets are injected only after being frozen in the background; language switches keep reusing the view and user drafts.
    pub fn with_translations(
        mut self,
        translations: Arc<BTreeMap<String, BTreeMap<String, String>>>,
        locale: impl Into<String>,
    ) -> Self {
        self.translations = translations;
        self.locale = locale.into();
        self
    }

    /// Dev reload only replaces the validated static tree; instance drafts and remote data remain held by the original state.
    pub fn replace_view(
        &mut self,
        view: Arc<NativeView>,
        translations: Arc<BTreeMap<String, BTreeMap<String, String>>>,
    ) {
        self.view = view;
        self.translations = translations;
    }

    /// Language changes only alter copy lookup order without recreating entities or input state.
    pub fn set_locale(&mut self, locale: impl Into<String>) {
        self.locale = locale.into();
    }

    /// Only borrows the frozen structure; the plugin asset directory and runtime process are never read during rendering.
    pub fn view(&self) -> &NativeView {
        &self.view
    }

    /// Input, actions and pagination share one instance state, avoiding divergence between the view and submitted data.
    pub fn state(&self) -> &ViewState {
        &self.state
    }

    /// Mutations are window-thread only; background results must first be verified against instance and process generation.
    pub fn state_mut(&mut self) -> &mut ViewState {
        &mut self.state
    }

    /// Visibility only accepts booleans; missing or wrongly typed values hide the node to avoid accidental exposure.
    pub fn is_visible(&self, node: &NativeNode) -> bool {
        node.visible.as_deref().is_none_or(|binding| {
            BindingPath::parse(binding)
                .ok()
                .and_then(|path| self.state.value(&path))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
    }

    /// Text bindings resolve object keys only, never evaluate expressions, and never render missing fields as JSON null.
    pub fn text(&self, text: &str) -> String {
        if let Some(binding) = text.strip_prefix('$') {
            return BindingPath::parse(binding)
                .ok()
                .and_then(|path| self.state.value(&path))
                .map(display_value)
                .unwrap_or_default();
        }
        let Some(key) = text
            .strip_prefix('%')
            .and_then(|text| text.strip_suffix('%'))
        else {
            return text.to_owned();
        };
        self.translations
            .get(&self.locale)
            .and_then(|messages| messages.get(key))
            .or_else(|| {
                self.translations
                    .get("en")
                    .and_then(|messages| messages.get(key))
            })
            .cloned()
            .unwrap_or_else(|| text.to_owned())
    }

    /// Partial updates reuse the state layer's RFC 7386 merge rules, preserving conflicting user drafts.
    pub fn apply_patch(&mut self, patch: &Value) -> Result<(), ViewStateError> {
        self.state.apply_patch(patch)
    }
}

/// Once the plugin is enabled, the open-link capability is unrestricted; still only HTTPS targets without user credentials are accepted,
/// avoiding handing custom protocols, local files or credentialed URLs to the system browser.
pub fn allowed_external_url(url: &str) -> Option<url::Url> {
    let url = url::Url::parse(url).ok()?;
    (url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

/// The UI presents values as natural scalar text; compound structures stay valid JSON without executing plugin content.
pub fn display_value(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/external_native_view.rs"]
mod tests;
