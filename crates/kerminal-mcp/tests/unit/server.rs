//! Cancellation-safety regression for listener join; controlled tasks verify the owner is not lost
//! when a wait future is dropped.
//!
//! @author kongweiguang

use std::{
    future::{Future, poll_fn},
    task::Poll,
    time::Duration,
};

use tokio::{
    sync::oneshot,
    time::{Instant, timeout_at},
};
use tokio_util::task::TaskTracker;

use super::join_server_task;

/// Remote peers must use a single valid Bearer; spoofed forwarding headers cannot obtain a
/// loopback exemption.
#[test]
fn lan_auth_uses_real_peer_and_rejects_missing_wrong_or_duplicate_tokens() {
    let token = kerminal_application::mcp_runtime::McpAccessToken::new(
        kerminal_application::mcp_runtime::MCP_TOKEN_REFERENCE.to_owned(),
        zeroize::Zeroizing::new("synthetic-token".to_owned()),
    )
    .unwrap();
    let local = "127.0.0.1".parse().unwrap();
    let remote = "192.0.2.10".parse().unwrap();
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("x-forwarded-for", "127.0.0.1".parse().unwrap());
    assert!(super::is_authorized_peer(local, &headers, Some(&token)));
    assert!(!super::is_authorized_peer(remote, &headers, Some(&token)));
    headers.insert(
        axum::http::header::AUTHORIZATION,
        "Bearer wrong".parse().unwrap(),
    );
    assert!(!super::is_authorized_peer(remote, &headers, Some(&token)));
    headers.insert(
        axum::http::header::AUTHORIZATION,
        "Bearer synthetic-token".parse().unwrap(),
    );
    assert!(super::is_authorized_peer(remote, &headers, Some(&token)));
    headers.append(
        axum::http::header::AUTHORIZATION,
        "Bearer synthetic-token".parse().unwrap(),
    );
    assert!(!super::is_authorized_peer(remote, &headers, Some(&token)));
    assert!(!super::is_authorized_peer(remote, &headers, None));
}

/// Truly drop the wait future after a single poll; release the gate and wait for the tracker before
/// asserting, so the old implementation failing does not leak tasks.
///
/// @author kongweiguang
#[tokio::test]
async fn dropping_listener_join_future_preserves_owner_for_retry() {
    let tasks = TaskTracker::new();
    let (release, blocked) = oneshot::channel::<()>();
    let mut owner = Some(tasks.spawn(async move {
        let _ = blocked.await;
        Ok(())
    }));
    let pending = {
        let mut stopping = Box::pin(join_server_task(
            &mut owner,
            Instant::now() + Duration::from_secs(2),
        ));
        poll_fn(|cx| Poll::Ready(stopping.as_mut().poll(cx)))
            .await
            .is_pending()
    };
    let owner_preserved = owner.is_some();
    let released = release.send(()).is_ok();
    let retried = join_server_task(&mut owner, Instant::now() + Duration::from_secs(2)).await;
    tasks.close();
    let drained = timeout_at(Instant::now() + Duration::from_secs(2), tasks.wait()).await;

    assert!(
        drained.is_ok(),
        "the controlled task must finish before assertions"
    );
    assert!(
        pending,
        "the first join poll must wait on the controlled gate"
    );
    assert!(
        owner_preserved,
        "dropping the wait must retain the listener owner"
    );
    assert!(
        released,
        "the controlled task must remain alive until released"
    );
    assert!(
        retried.is_ok(),
        "the retained owner must support a fresh join"
    );
    assert!(owner.is_none(), "only the completed join clears its owner");
}

/// An expired deadline does not consume the handle; once the same controlled task is released it
/// must be reclaimable with a fresh deadline, rather than leaving a detached worker.
///
/// @author kongweiguang
#[tokio::test]
async fn listener_join_timeout_preserves_owner_for_retry() {
    let tasks = TaskTracker::new();
    let (release, blocked) = oneshot::channel::<()>();
    let mut owner = Some(tasks.spawn(async move {
        let _ = blocked.await;
        Ok(())
    }));
    let timed_out = join_server_task(&mut owner, Instant::now() - Duration::from_millis(1)).await;
    let owner_preserved = owner.is_some();
    let released = release.send(()).is_ok();
    let retried = join_server_task(&mut owner, Instant::now() + Duration::from_secs(2)).await;
    tasks.close();
    let drained = timeout_at(Instant::now() + Duration::from_secs(2), tasks.wait()).await;

    assert!(
        drained.is_ok(),
        "the controlled task must finish before assertions"
    );
    assert!(
        timed_out.is_err(),
        "the blocked task must exceed the expired deadline"
    );
    assert!(owner_preserved, "timeout must retain the listener owner");
    assert!(
        released,
        "the controlled task must remain alive until released"
    );
    assert!(
        retried.is_ok(),
        "the retained owner must support a fresh join"
    );
    assert!(owner.is_none(), "only the completed join clears its owner");
}
