//! CommandsView 建议查询的协作取消边界（基于共享原语 `AsyncSlot<()>`）。
//!
//! @author kongweiguang

use super::AsyncSlot;

/// 释放 view 所有的请求时必须通知 provider 并清空槽位，避免旧代次仍占用资源。
#[test]
fn cancelling_owned_request_notifies_provider_and_releases_slot() {
    let mut slot: AsyncSlot<()> = AsyncSlot::new();
    let ticket = slot.begin();
    let provider = ticket.clone_token();

    slot.cancel();

    assert!(provider.is_cancelled());
    assert!(!slot.is_busy());
    assert!(!slot.finish_ok(&ticket, ()));
}
