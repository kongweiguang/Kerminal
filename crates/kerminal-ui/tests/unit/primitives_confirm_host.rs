//! 验证 `ConfirmHost` 防连击堆叠与令牌 CAS 释放语义。
//!
//! @author kongweiguang

use gpui_kit::{SharedString, component::button::ButtonVariant};

use super::{ConfirmHost, ConfirmRequest};

/// 确认请求默认危险语义并保留对象键与业务代次。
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

/// 活跃期间拒绝第二个确认请求，旧令牌无法释放新确认框。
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

    // 防连击堆叠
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

    // 外部绕过 dismiss_if_active 关闭后可通过 reset_active 恢复协调器状态。
    assert_eq!(host.reset_active(), Some(second));
    assert!(!host.is_open());
    assert_eq!(host.reset_active(), None);
}
