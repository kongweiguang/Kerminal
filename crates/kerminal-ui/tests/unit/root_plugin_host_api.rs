//! The bridging port only accepts data from the original instance and transmits cancel and close signals to the corresponding window.
//!
//! @author kongweiguang

use super::*;
use std::task::{Context as TaskContext, Waker};

/// Only those results that are known to not require waiting time are synchronized. This helps avoid creating additional runtime processes for port testing.
fn ready<F: Future>(future: F) -> F::Output {
    let mut future = Box::pin(future);
    let mut context = TaskContext::from_waker(Waker::noop());
    match future.as_mut().poll(&mut context) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("future should already be ready"),
    }
}

/// The test identity explicitly includes the instance generation, so that when reopening, it will not inherit the old requests.
fn identity(plugin: &PluginId, generation: u64) -> PluginViewIdentity {
    PluginViewIdentity {
        plugin: plugin.clone(),
        view: "panel".to_owned(),
        instance: "one".to_owned(),
        generation,
    }
}

/// The “bridge” tool’s main window can only be acquired once, to prevent multiple windows from overlapping each other.
#[test]
fn main_window_receiver_can_be_taken_only_once() {
    let bridge = PluginUiBridge::new().unwrap();
    let _receiver = bridge.take_receiver().unwrap();
    assert!(bridge.take_receiver().is_err());
}

/// If the plugin identifier sent by the application does not match that of the instance, the request should be immediately rejected. No other plugins should be allowed to access the window queue.
#[test]
fn mismatched_plugin_and_instance_are_rejected_before_enqueue() {
    let bridge = PluginUiBridge::new().unwrap();
    let plugin = PluginId::parse("acme.notes").unwrap();
    let other = PluginId::parse("acme.other").unwrap();
    let instance = identity(&other, 1);
    let _guard = bridge.register_instance(instance.clone()).unwrap();
    let result = ready(bridge.invoke(
        &plugin,
        Some(&instance),
        "ui.notify",
        json!({"level": "info", "message": "hello"}),
        CancellationToken::new(),
    ));
    assert_eq!(result.unwrap_err().code, error_code::INVALID_PARAMS);
}

/// When an instance is closed, the caller will be awakened, and the old requests will become invalid and cannot be forwarded to the new generation.
#[test]
fn closing_an_instance_cancels_its_pending_request() {
    let bridge = PluginUiBridge::new().unwrap();
    let plugin = PluginId::parse("acme.notes").unwrap();
    let instance = identity(&plugin, 1);
    let mut guard = bridge.register_instance(instance.clone()).unwrap();
    let mut receiver = bridge.take_receiver().unwrap();
    let mut call = bridge.invoke(
        &plugin,
        Some(&instance),
        "ui.notify",
        json!({"level": "info", "message": "hello"}),
        CancellationToken::new(),
    );
    let mut context = TaskContext::from_waker(Waker::noop());
    assert!(matches!(call.as_mut().poll(&mut context), Poll::Pending));
    let request = ready(receiver.next()).unwrap().unwrap();
    guard.close();
    assert_eq!(ready(call).unwrap_err().code, error_code::STALE);
    assert!(request.is_cancelled());
    assert!(!request.complete_with(|| Ok(json!({}))));

    let _next = bridge.register_instance(identity(&plugin, 2)).unwrap();
    let old = ready(bridge.invoke(
        &plugin,
        Some(&instance),
        "ui.notify",
        json!({"level": "info", "message": "late"}),
        CancellationToken::new(),
    ));
    assert_eq!(old.unwrap_err().code, error_code::STALE);
}

/// After the caller cancels the request, the requests held by the window will also become invalid, preventing late submissions.
#[test]
fn token_cancellation_reaches_the_window_request() {
    let bridge = PluginUiBridge::new().unwrap();
    let plugin = PluginId::parse("acme.notes").unwrap();
    let mut receiver = bridge.take_receiver().unwrap();
    let token = CancellationToken::new();
    let mut call = bridge.invoke(
        &plugin,
        None,
        "ui.notify",
        json!({"level": "info", "message": "hello"}),
        token.clone(),
    );
    let mut context = TaskContext::from_waker(Waker::noop());
    assert!(matches!(call.as_mut().poll(&mut context), Poll::Pending));
    let request = ready(receiver.next()).unwrap().unwrap();
    token.cancel();
    assert_eq!(ready(call).unwrap_err().code, error_code::CANCELLED);
    assert!(request.is_cancelled());
    assert!(!request.complete_with(|| Ok(json!({}))));
}

/// Implicit binding of functionality that requires user interaction cannot be implemented using non-visual calls. This means that such functionalities cannot be seamlessly integrated into the current window without requiring additional user interaction.
#[test]
fn interactive_methods_require_an_explicit_instance() {
    let bridge = PluginUiBridge::new().unwrap();
    let plugin = PluginId::parse("acme.notes").unwrap();
    for method in ["ui.confirm", "ui.prompt", "ui.pickFile", "terminal.paste"] {
        let result =
            ready(bridge.invoke(&plugin, None, method, json!({}), CancellationToken::new()));
        assert_eq!(result.unwrap_err().code, error_code::INVALID_PARAMS);
    }
}

/// The clipboard text must maintain the order of empty strings and multiple pieces of text. Empty sections cannot be treated as having no text at all.
#[test]
fn clipboard_read_preserves_empty_and_multiple_text_entries() {
    assert_eq!(clipboard_text(None), None);
    assert_eq!(
        clipboard_text(Some(ClipboardItem::new_string(String::new()))),
        Some(String::new())
    );
    let item = ClipboardItem {
        entries: vec![
            ClipboardEntry::String(gpui_kit::ClipboardString::new("a".to_owned())),
            ClipboardEntry::String(gpui_kit::ClipboardString::new("中".to_owned())),
        ],
    };
    assert_eq!(clipboard_text(Some(item)), Some("a中".to_owned()));
}

/// File lists are not considered to be text data. Therefore, it’s important to avoid exposing local file paths as clipboard strings implicitly.
#[test]
fn clipboard_read_does_not_project_file_paths_as_text() {
    let item = ClipboardItem {
        entries: vec![ClipboardEntry::ExternalPaths(gpui_kit::ExternalPaths(
            vec![std::path::PathBuf::from("private.txt")].into(),
        ))],
    };
    assert_eq!(clipboard_text(Some(item)), None);
}
