//! Verified that `ConfirmHost` supports stacking multiple attacks and handles the semantics related to token release.
//!
//! @author kongweiguang

use gpui_kit::{SharedString, component::button::ButtonVariant};

use super::{ConfirmHost, ConfirmRequest};

/// Confirm the request with default dangerous semantics and retain the object keys along with the business generation.
#[test]
fn confirm_request_defaults_to_danger_variant() {
    let req = ConfirmRequest::new("删除主机？", "将移除主机配置。", "删除主机")
        .object_key("host-1")
        .generation(42);
    assert_eq!(req.key().as_ref(), "host-1");
    assert_eq!(req.request_generation(), 42);
    assert_eq!(req.ok_variant(), ButtonVariant::Danger);

    let non_destructive = req.destructive(false);
    assert_eq!(non_destructive.ok_variant(), ButtonVariant::Primary);
}

/// During the active period, second confirmation requests are rejected. As a result, the old token cannot be used to release the new confirmation box.
#[test]
fn confirm_host_blocks_reentrant_requests_and_validates_tokens() {
    let mut host = ConfirmHost::new();
    assert!(!host.is_open());

    let first = host
        .begin_request(SharedString::from("host-1"))
        .expect("first confirm accepted");
    assert!(host.is_open());
    assert_eq!(host.active_key().map(|s| s.as_ref()), Some("host-1"));
    assert!(host.matches_token(first));

    // Prevent consecutive attacks from stacking together.
    assert_eq!(host.begin_request(SharedString::from("host-2")), None);
    assert!(host.matches_token(first));
    assert!(!host.complete_token(first + 1));
    assert!(host.is_open());

    assert!(host.complete_token(first));
    assert!(!host.is_open());
    assert!(!host.complete_token(first));

    let second = host
        .begin_request(SharedString::from("host-2"))
        .expect("second confirm accepted after close");
    assert!(second > first);
    assert!(!host.matches_token(first));
    assert!(host.matches_token(second));

    // After the external bypass mechanism is disabled using dismiss_if_active, the coordinator’s state can be restored through reset_active.
    assert_eq!(host.reset_active(), Some(second));
    assert!(!host.is_open());
    assert_eq!(host.reset_active(), None);
}
