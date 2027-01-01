//! The regression of the sending status covers the initiation of operations, target switching, the
//! migration of old receipts, and the complete state transfer of new operations. Additionally, the
//! reading of receipts only settles the states that have been written by oneself; it cannot erase
//! the target switching or operation results that the user has just seen.
//!
//! @author kongweiguang

use super::send_state::{SendOperationKind, SendOperationState};
use super::{ReadStatusSlot, settle_panel_load_status};

/// The switch between sessions causes the old tokens to become invalid. The busy state of the new commands cannot be resolved due to their delayed completion.
///
/// @author kongweiguang
#[test]
fn stale_completion_after_session_switch_keeps_the_new_send_active() {
    let mut state = SendOperationState::default();
    let old_command = state
        .begin(SendOperationKind::Command)
        .expect("the first command should acquire the send slot");

    state.invalidate();
    let new_command = state
        .begin(SendOperationKind::Command)
        .expect("the new session should accept another command");

    assert!(!state.finish(old_command));
    assert!(state.active.is_some());
    assert!(state.finish(new_command));
    assert!(state.active.is_none());
}

/// When reconnecting to the same session, the in-transit write lock is retained. The old acknowledgment is first settled, and then the new generation can be committed.
///
/// @author kongweiguang
#[test]
fn reconnect_keeps_the_old_write_busy_until_its_receipt() {
    let mut state = SendOperationState::default();
    let old_command = state
        .begin(SendOperationKind::Command)
        .expect("the command should acquire the send slot");

    assert!(state.begin(SendOperationKind::Command).is_none());
    assert!(state.finish(old_command));
    let reconnected_command = state
        .begin(SendOperationKind::Command)
        .expect("a new binding can submit after the old writer receipt converges");
    assert!(state.finish(reconnected_command));
}

/// Normal commands and broadcasts cannot occur simultaneously. This ensures that the busy status of one operation does not hide the cancel status of another operation.
///
/// @author kongweiguang
#[test]
fn command_and_broadcast_cannot_own_the_send_slot_together() {
    let mut state = SendOperationState::default();
    let command = state
        .begin(SendOperationKind::Command)
        .expect("the command should acquire an idle send slot");

    assert!(state.begin(SendOperationKind::Broadcast).is_none());
    assert!(state.finish(command));

    let broadcast = state
        .begin(SendOperationKind::Broadcast)
        .expect("broadcast should start after the command receipt");
    assert!(state.begin(SendOperationKind::Command).is_none());
    assert!(state.finish(broadcast));
    assert!(state.active.is_none());
}

/// Regression: After writing “The results of the old command may be unknown, and the draft is
/// retained”, immediately reload_panel. If the entire page is successfully read, it should not be
/// overwritten with None or cause configuration conflicts. Otherwise, users will not be able to see
/// the risks associated with the old target.
///
/// @author kongweiguang
#[test]
fn panel_load_success_keeps_the_target_switch_warning() {
    let mut status = Some("终端目标已切换；旧命令结果可能未知，草稿已保留".to_owned());
    let mut slot = ReadStatusSlot::default();

    settle_panel_load_status(&mut status, Vec::new(), None, &mut slot);

    assert_eq!(
        status.as_deref(),
        Some("终端目标已切换；旧命令结果可能未知，草稿已保留"),
        "a successful read must not erase the warning the switch just published"
    );
}

/// After the new interface takes over control of the status bar, any previously retrieved delayed acknowledgments cannot be cleared anymore. The same rule applies to the sequence A→B→A.
///
/// @author kongweiguang
#[test]
fn late_panel_success_does_not_clear_a_newer_operation_status() {
    let mut status = None;
    let mut slot = ReadStatusSlot::default();
    // The first attempt at reading failed, and ownership was not acquired.
    settle_panel_load_status(&mut status, vec!["读取失败".to_owned()], None, &mut slot);
    assert_eq!(status.as_deref(), Some("读取失败"));

    // The target has been switched from A to B, and the status bar has been updated accordingly. Subsequently, when the target is switched back from B to A, a new switch notification will be displayed.
    status = Some("终端目标已切换，旧广播已请求取消".to_owned());
    // The prompt for reading data from A to B ensures that it actually takes control of the status bar. This also prevents consecutive assignments from causing the first write operation to be lost.
    assert_eq!(
        status.as_deref(),
        Some("终端目标已切换，旧广播已请求取消"),
        "the first switch must publish its own prompt before the return switch replaces it"
    );
    status = Some("终端目标已切换；旧命令结果可能未知，草稿已保留".to_owned());
    settle_panel_load_status(&mut status, Vec::new(), None, &mut slot);
    assert_eq!(
        status.as_deref(),
        Some("终端目标已切换；旧命令结果可能未知，草稿已保留"),
        "neither read may overwrite the newest switch feedback"
    );
}

/// The failure prompts for this fallback can be cleared after a successful retry. However, clearing these prompts does not automatically clear the fallback prompts related to configuration conflicts.
///
/// @author kongweiguang
#[test]
fn panel_retry_clears_only_its_own_failure_and_restores_the_conflict_fallback() {
    let mut status = None;
    let mut slot = ReadStatusSlot::default();
    settle_panel_load_status(&mut status, vec!["读取失败".to_owned()], None, &mut slot);
    settle_panel_load_status(&mut status, Vec::new(), None, &mut slot);
    assert_eq!(status, None, "the retry owns the failure it replaces");

    settle_panel_load_status(
        &mut status,
        Vec::new(),
        Some("配置冲突".to_owned()),
        &mut slot,
    );
    assert_eq!(
        status.as_deref(),
        Some("配置冲突"),
        "a clean load must still surface the panel's own conflict notice"
    );
    // The conflict prompt will be set back to the fallback state. If it is successfully processed later, it can be retained instead of being cleared.
    settle_panel_load_status(
        &mut status,
        Vec::new(),
        Some("配置冲突".to_owned()),
        &mut slot,
    );
    assert_eq!(status.as_deref(), Some("配置冲突"));
}

/// The failure to read the data is the actual result of the current target. It is necessary to override and take control of any switching warnings that occur during this process. Even if there is a success later on, the old warnings cannot be restored.
///
/// @author kongweiguang
#[test]
fn panel_failure_replaces_the_switch_warning_and_keeps_ownership() {
    let mut status = Some("终端目标已切换；旧命令结果可能未知".to_owned());
    let mut slot = ReadStatusSlot::default();
    settle_panel_load_status(
        &mut status,
        vec!["历史读取失败".to_owned()],
        None,
        &mut slot,
    );
    assert_eq!(status.as_deref(), Some("历史读取失败"));

    settle_panel_load_status(&mut status, Vec::new(), None, &mut slot);
    assert_eq!(
        status, None,
        "after the failure is retried away the stale switch warning must not return"
    );
}

/// Only those historical reads that were successful are considered valid. Any messages related to sending, broadcasting, processing workflows, or deleting/cleaning recently written data must be retained.
///
/// @author kongweiguang
#[test]
fn history_read_success_preserves_send_and_broadcast_confirmations() {
    for confirmation in [
        "命令已提交；终端退出状态未跟踪",
        "广播结束：1 个已发送，0 个失败",
        "工作流已完成",
        "历史记录已删除",
        "已清理 3 条历史记录",
    ] {
        let mut status = Some(confirmation.to_owned());
        let mut slot = ReadStatusSlot::default();
        slot.settle(&mut status, None);
        assert_eq!(
            status.as_deref(),
            Some(confirmation),
            "a history refresh must not hide the operation result that triggered it"
        );
    }
}

/// Even if the historical records show failures during read operations, those failures will still be displayed. After successful retries, such failed operations will be cleared, but any new operations performed thereafter will remain intact.
///
/// @author kongweiguang
#[test]
fn history_read_settles_its_own_failure_only() {
    let mut status = None;
    let mut slot = ReadStatusSlot::default();
    slot.publish(&mut status, "命令历史查询失败".to_owned());
    assert_eq!(status.as_deref(), Some("命令历史查询失败"));

    slot.settle(&mut status, None);
    assert_eq!(status, None);

    status = Some("历史记录已删除".to_owned());
    slot.settle(&mut status, None);
    assert_eq!(status.as_deref(), Some("历史记录已删除"));
}

/// User-initiated searches are still considered new interactions, allowing for the replacement of old prompts. Automatic read-back cannot clear target switching warnings through the same successful path.
///
/// @author kongweiguang
#[test]
fn explicit_history_search_replaces_status_but_automatic_reload_does_not() {
    let mut status = Some("终端目标已切换；旧命令结果可能未知".to_owned());
    let mut slot = ReadStatusSlot::default();
    slot.replace(&mut status);
    assert_eq!(
        status, None,
        "a user-initiated search may dismiss the previous prompt"
    );

    let mut switch_status = Some("终端目标已切换；旧命令结果可能未知".to_owned());
    let mut settle_slot = ReadStatusSlot::default();
    settle_slot.settle(&mut switch_status, None);
    assert_eq!(
        switch_status.as_deref(),
        Some("终端目标已切换；旧命令结果可能未知"),
        "automatic reloads must keep the switch warning visible"
    );
}

/// The entire page can be read successfully, but only if the configuration conflicts are handled in a fallback manner. Configuration conflicts are indicated by the panel itself and cannot be cleared simply by successful reading of the page.
///
/// @author kongweiguang
#[test]
fn panel_conflict_fallback_is_not_cleared_by_a_clean_read() {
    let mut status = Some("配置冲突".to_owned());
    let mut slot = ReadStatusSlot {
        owned: Some("配置冲突".to_owned()),
    };

    settle_panel_load_status(
        &mut status,
        Vec::new(),
        Some("配置冲突".to_owned()),
        &mut slot,
    );

    assert_eq!(
        status.as_deref(),
        Some("配置冲突"),
        "a clean read must keep the panel's own conflict notice"
    );
}
