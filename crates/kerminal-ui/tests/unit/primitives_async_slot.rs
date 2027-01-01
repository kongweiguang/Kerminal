//! 验证 `RequestGate` 与 `AsyncSlot<T>` 的代次 CAS、取消传播与刷新不丢旧值契约。
//!
//! @author kongweiguang

use super::{AsyncSlot, RequestGate};

/// 连续发起请求必须取消旧令牌并递增代次，且旧票据的成功/失败回调必须被拒绝。
#[test]
fn request_gate_cancels_previous_and_rejects_stale_tickets() {
    let mut gate = RequestGate::new();
    let first = gate.begin();
    assert_eq!(first.generation(), 1);
    assert!(first.is_current(&gate));
    assert!(!first.is_cancelled());
    assert!(gate.has_active());

    let second = gate.begin();
    assert_eq!(second.generation(), 2);
    assert!(first.is_cancelled());
    assert!(!first.is_current(&gate));
    assert!(!gate.accepts(&first));
    assert!(second.is_current(&gate));

    gate.cancel();
    assert!(second.is_cancelled());
    assert!(!gate.has_active());
    assert!(!gate.matches(0));
    assert!(!gate.matches(second.generation()));
}

/// 刷新期间必须保留上一份可读结果，`is_initial_loading()` 仅在首次无数据时为真。
#[test]
fn async_slot_preserves_readable_value_while_refreshing_or_failing() {
    let mut slot = AsyncSlot::<Vec<u32>>::new();
    assert!(!slot.is_busy());
    assert!(!slot.is_initial_loading());

    let first = slot.begin();
    assert!(slot.is_initial_loading());
    assert!(!slot.is_refreshing());
    assert!(slot.finish_ok(&first, vec![1, 2, 3]));
    assert!(!slot.is_busy());
    assert!(slot.has_succeeded());
    assert_eq!(slot.value(), Some(&vec![1, 2, 3]));
    // 同一票据已完成释放，重复提交成功或失败回执必须被拒绝。
    assert!(!slot.finish_ok(&first, vec![4, 5, 6]));
    assert!(!slot.finish_err(&first, "duplicate"));
    assert_eq!(slot.value(), Some(&vec![1, 2, 3]));
    assert_eq!(slot.error(), None);

    let refresh = slot.begin();
    assert!(!slot.is_initial_loading());
    assert!(slot.is_refreshing());
    assert_eq!(slot.value(), Some(&vec![1, 2, 3]));

    let stale_result = slot.finish_ok(&first, vec![99]);
    assert!(!stale_result);
    assert_eq!(slot.value(), Some(&vec![1, 2, 3]));

    assert!(slot.finish_err(&refresh, "timeout"));
    assert!(!slot.is_busy());
    assert_eq!(slot.value(), Some(&vec![1, 2, 3]));
    assert_eq!(slot.error().map(|s| s.as_ref()), Some("timeout"));

    let cancelled = slot.begin();
    assert!(slot.finish_cancelled(&cancelled));
    assert!(!slot.finish_cancelled(&cancelled));
    assert!(!slot.is_busy());
    assert_eq!(slot.error(), None);
    assert_eq!(slot.value(), Some(&vec![1, 2, 3]));

    // 直接取消克隆出的令牌后，同代次 finish_cancelled 仍须解除 busy，防止界面永久转圈。
    let externally_cancelled = slot.begin();
    externally_cancelled.clone_token().cancel();
    assert!(slot.finish_cancelled(&externally_cancelled));
    assert!(!slot.is_busy());
    assert_eq!(slot.error(), None);
    assert_eq!(slot.value(), Some(&vec![1, 2, 3]));

    // 旧代次取消回执不得解除新请求的 busy 状态。
    let next = slot.begin();
    assert!(!slot.finish_cancelled(&externally_cancelled));
    assert!(slot.is_busy());
    assert!(slot.finish_cancelled(&next));
    assert!(!slot.is_busy());

    slot.clear();
    assert_eq!(slot.value(), None);
    assert!(!slot.has_succeeded());
}

/// 宿主释放 `RequestGate` 时应立即取消在途令牌，防止后台任务继续滞留。
#[test]
fn dropping_request_gate_cancels_active_token() {
    let token = {
        let mut gate = RequestGate::new();
        gate.begin().clone_token()
    };
    assert!(token.is_cancelled());
}
