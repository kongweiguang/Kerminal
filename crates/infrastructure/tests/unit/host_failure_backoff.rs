//! 命令建议主机级指数失败退避单元测试。
//!
//! @author kongweiguang

use super::*;

/// 冷却窗到期后立即再次失败必须沿用上一轮连续失败次数指数升级，不能在过期检查时被提前删除重置。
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

    // 紧随到期后再次失败应升级到第 2 档 60ms，而不是重置回 30ms。
    backoff.mark_failure("host-a", false).await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        backoff.is_backing_off("host-a").await,
        "第二次失败冷却必须指数升级至 60ms 档"
    );

    backoff.clear("host-a").await;
    assert!(!backoff.is_backing_off("host-a").await);
}
