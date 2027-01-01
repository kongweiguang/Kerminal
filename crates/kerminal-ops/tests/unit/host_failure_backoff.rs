//! Unit tests for host-level exponential failure backoff in command suggestions.
//!
//! @author kongweiguang

use super::*;

/// Failing again right after the cooldown window expires must escalate exponentially from the previous consecutive-failure count, not be reset early by the expiry check.
///
/// @author kongweiguang
#[tokio::test]
async fn host_failure_backoff_escalates_across_expired_windows() {
    let backoff = HostFailureBackoff::new(
        8,
        Duration::from_millis(30),
        Duration::from_millis(200),
        Duration::from_millis(200),
    );
    backoff.mark_failure("host-a", false).await;
    assert!(backoff.is_backing_off("host-a").await);

    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !backoff.is_backing_off("host-a").await,
        "首轮 30ms 冷却应已到期"
    );

    // Failing immediately after expiry should escalate to tier 2 (60ms), not reset back to 30ms.
    backoff.mark_failure("host-a", false).await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        backoff.is_backing_off("host-a").await,
        "第二次失败冷却必须指数升级至 60ms 档"
    );

    backoff.clear("host-a").await;
    assert!(!backoff.is_backing_off("host-a").await);
}
