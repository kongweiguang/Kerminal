//! Interrupted downloads only involve writing to the private temporary file. Ultimately, the decision of whether to trust the download or not still depends on the size and digest of the signature directory.
//!
//! The network boundary is managed by the `network.rs` file in the same directory. This file
//! ensures that URL authorization, comprehensive DNS classification, and fixed addresses are
//! performed before requests are sent. Redirection is handled at each step, and DNS settings,
//! request data, and the body of the request are all tied to a single absolute deadline. This
//! module remains a private entry point for `pub(super)`; it only accepts assets that have passed
//! the signature verification process. Any ability to download content through external URLs is not
//! available. The completion of transmission does not mean that the integrity of the data has been
//! confirmed yet: the size of the file and its SHA-256 hash are still verified by the installer
//! before the file is unpacked.
//!
//! @author kongweiguang

use kerminal_core::{
    AppError, AppResult,
    extensions::{CatalogAsset, InstallProgress},
};
use reqwest::header::{CONTENT_RANGE, ETAG, HeaderMap, HeaderValue, IF_RANGE, RANGE};
use std::{future::Future, io::SeekFrom, path::Path, time::Duration};
use tokio::{
    fs::OpenOptions,
    io::{AsyncSeekExt, AsyncWriteExt},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// By embedding private sub-modules within the existing network infrastructure, it’s possible to avoid the need for a separate set of URL/DNS/routing policies.
#[path = "network.rs"]
mod network;

use network::{AssetNetworkError, AssetNetworkSession};

/// All retries share the same absolute deadline. In the old implementation, the timing was based on individual requests, which could potentially lead to a total time extension of up to four times the original deadline.
///
/// The overall budget is set at four times the previous maximum single-time limit. This ensures
/// that normal packages still have enough time to complete their tasks, while minimizing delays
/// compared to the old implementation. Additionally, it prevents re-requesting for tasks whose
/// deadlines have already been reached.
const DOWNLOAD_DEADLINE: Duration = Duration::from_secs(480);

/// Retain the four-try limit of the old implementation; policy rejection, cancellation, and timeout will not trigger the retry branch.
const MAX_ATTEMPTS: usize = 4;

/// Install a unified link entry point; the absolute deadline is fixed here at once. Test by
/// injecting a shorter time limit to verify the timeout path, thereby avoiding the need to actually
/// wait for the entire download process. `download_until`
pub(super) async fn download(
    asset: &CatalogAsset,
    path: &Path,
    _allow_loopback: bool,
    progress: &tokio::sync::watch::Sender<InstallProgress>,
    cancellation: &CancellationToken,
) -> AppResult<()> {
    download_until(
        asset,
        path,
        progress,
        cancellation,
        Instant::now() + DOWNLOAD_DEADLINE,
    )
    .await
}

/// The actual download implementation with a deadline; the test case uses it to inject a short time limit to verify the timeout path.
///
/// `_allow_loopback` only retains the parameter positions from old call points: The asset has been
/// authorized by the signature directory. Local area networks or loopback initial sources must
/// remain available; no old allowlist can be used to reject requests again. The actual boundaries
/// are determined by `AssetNetworkSession` before the request is made. Redirection still needs to
/// be reviewed individually.
pub(super) async fn download_until(
    asset: &CatalogAsset,
    path: &Path,
    progress: &tokio::sync::watch::Sender<InstallProgress>,
    cancellation: &CancellationToken,
    deadline: Instant,
) -> AppResult<()> {
    // Canceled downloads should not continue even with checks for address verification and temporary storage. This helps prevent cancellations from being masked by subsequent policy errors.
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("插件下载已取消"));
    }
    // First, use the pure syntax-based authorization for network modules. This ensures that
    // “invalid addresses” are not considered related to any temporary storage status. Even if the
    // temporary storage is complete and no further requests are needed, an invalid asset address
    // cannot be considered as a successful download.
    network::validate_asset_url(&asset.url).map_err(AssetNetworkError::into_app_error)?;
    // Explicitly reject links to Windows re-resolution points using symlink_metadata: The
    // downloader does not follow the link for staging purposes, preventing the staging path from
    // being replaced with entries pointing to other locations. This check determines only the
    // initial transfer length; all subsequent writes are performed through open_verified_staging's
    // no-follow mechanism and handle-level verification. The replacement between name-based
    // checking and name-based opening is handled by the evidence from the opened handle in the
    // fallback case.
    let metadata = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if is_reparse_or_symlink(&metadata) => {
            return Err(AppError::invalid("插件下载暂存路径不安全"));
        }
        Ok(metadata) if metadata.is_file() => Some(metadata),
        Ok(_) => return Err(AppError::invalid("插件下载暂存路径不安全")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(AppError::infrastructure_with_source(
                "检查插件下载暂存失败",
                e,
            ));
        }
    };
    // Both retrying and falling back to 200 will rewrite the offset. The entry length is first
    // recorded according to symlink_metadata. When opening, it is necessary to distinguish between
    // cases where the entry did not exist originally and cases where the entry existed but then
    // disappeared. In the former case, a new regular temporary file can be created exclusively (for
    // common scenarios during initial installation). In the latter case, the operation must fail,
    // and no reconstruction will occur.
    let entry_staging_exists = metadata.is_some();
    let mut offset = metadata.as_ref().map_or(0, std::fs::Metadata::len);
    // When opened, it is used to verify the expected value of the handle length: The length
    // confirmed at the entry is uniquely reliable within this session. A fallback of 200 will reset
    // the offset to zero, but the file will still have the original length at that moment.
    // Therefore, it is necessary to save it temporarily to avoid misjudging the existing file as
    // being replaced after the offset is reset.
    let entry_offset = offset;
    if offset > asset.size {
        return Err(AppError::invalid("插件暂存超过目录大小"));
    }
    progress.send_replace(InstallProgress::Downloading {
        received: offset,
        total: asset.size,
    });
    if offset == asset.size {
        // The complete cache found at the entry point is a remnant from the previous session. This
        // path does not send any network requests; the completion of transmission does not indicate
        // confirmation of integrity. The size and SHA-256 hash are finally verified by the
        // installer. Disk synchronization is executed by a blocking thread pool, and cannot be
        // canceled. Cancellations and deadlines can only be intercepted before the call is made,
        // and rechecked after the return. The wall-clock time is not guaranteed to be bounded, and
        // ongoing OS thread I/O operations will not be discarded mid-process. Synchronization
        // itself will complete completely, and the results will only be accepted or rejected after
        // the recheck point.
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件下载已取消"));
        }
        if Instant::now() >= deadline {
            return Err(AppError::timeout("插件下载"));
        }
        // During the sync waiting period, the token may have been canceled, and the absolute
        // deadline may have expired. Disk calls cannot be canceled; therefore, they must be
        // reviewed after completion to ensure success. This helps prevent canceling or timeout
        // issues from being overlooked.
        await_sync_then_verify(
            sync_verified_complete(path, asset.size),
            cancellation,
            deadline,
        )
        .await?;
        return Ok(());
    }
    // The same session can reuse its PIN between successive retries. DNS rebinding cannot be
    // circumvented through re-resolution; the fixed addresses used for redirection also cease to be
    // valid after this download.
    let mut session = AssetNetworkSession::system();
    // The cleanup of the handle is delayed until the first actual write operation. Race conditions,
    // invalid responses, cancellations, and exceeding limits all return before the handle is
    // opened. Failed downloads do not leave any empty temporary files; the remnants of "half
    // downloaded" in production semantics can only come from actual writes. Once the handle is
    // opened, it remains held across all retries and cleanup operations, and will never be reopened
    // by name after checking. Reopening by name is the way to replace race conditions (switching
    // files or links between checks). No-follow opening, followed by immediate review of
    // type/length, and exclusive sharing mode ensure that "check first, then truncate" is converted
    // into a determination based on the same handle.
    let mut staging: Option<tokio::fs::File> = None;
    // The ETag value type is explicitly set to HeaderValue: None. In initializations, the element
    // type cannot be determined from subsequent inserts or comparison operations. According to
    // E0282, the element type must be specified at the time of declaration.
    let mut strong_etag: Option<HeaderValue> = None;
    let mut last_error = None;
    for _ in 0..MAX_ATTEMPTS {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件下载已取消"));
        }
        progress.send_replace(InstallProgress::Downloading {
            received: offset,
            total: asset.size,
        });
        let mut headers = HeaderMap::new();
        // Only strong ETags confirmed within the same download session are allowed for range-based
        // resume. The server is completely legitimate in returning 206 for range requests without
        // the If-Range header. However, the old cache may contain a version with the same length
        // prefix. Direct concatenation of these two versions could result in mixing of the two
        // versions. When there is no verifiable strong ETag, the entire package is re-fetched. The
        // old cache remains intact until it receives a 200 response and confirms the rewrite. It
        // will not be destroyed in case of cancellation or failure.
        let mut resume_requested = false;
        if let Some(etag) = strong_etag.as_ref().filter(|_| offset > 0) {
            headers.insert(
                RANGE,
                HeaderValue::from_str(&format!("bytes={offset}-"))
                    .map_err(|_| AppError::invalid("插件续传范围无效"))?,
            );
            headers.insert(IF_RANGE, etag.clone());
            resume_requested = true;
        }
        // The request, redirection, and body share the same absolute deadline for each retry. It is
        // intentional not to time each individual attempt separately: otherwise, a slow but still
        // progressing download would be interrupted at the retry limit. On the other hand, if it is
        // treated as an ordinary transmission error retry, the contract of “timeout must be raised”
        // would be ignored.
        let mut response = match session
            .get(&asset.url, headers, deadline, cancellation)
            .await
        {
            Ok(response) => response,
            // Only clear transmission errors during the connection/request phase will be retried.
            // Policy-based rejections, cancellations, and exhausted deadlines must be thrown
            // directly, and cannot be treated as ordinary retries.
            Err(error) if retryable_transport(&error) => {
                last_error = Some(error.into_app_error());
                continue;
            }
            Err(error) => return Err(error.into_app_error()),
        };
        let response_etag = match classify_etag(response.headers()) {
            EtagPresence::Strong(value) => Some(value.clone()),
            // When dealing with values that are weak, abnormal, or multi-valued ETags for the first
            // time, they cannot be used as an anchor point for resending the request. In such
            // cases, simply set the If-Range field to correspond to invalid conditions, thereby
            // forcing the server to determine the version based on those invalid criteria. It’s not
            // necessary to retry the entire request due to this failure.
            _ => None,
        };
        let mut response_end = asset.size;
        let append = if offset == 0 {
            if response.status() != reqwest::StatusCode::OK {
                return Err(AppError::invalid("插件下载响应无效"));
            }
            false
        } else if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
            // In this round, only when the Range+If-Range condition is satisfied can we obtain
            // valid prefix semantics. If the server returns a 206 status code, it indicates that
            // the server’s behavior does not match the request requirements. Therefore, the
            // remaining segments cannot be combined into an unverified old prefix.
            if !resume_requested {
                return Err(AppError::invalid("插件续传响应无效"));
            }
            let expected_prefix = format!("bytes {offset}-");
            let range = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| AppError::invalid("插件续传范围缺失"))?;
            let tail = range
                .strip_prefix(&expected_prefix)
                .and_then(|value| value.split_once('/'))
                .ok_or_else(|| AppError::invalid("插件续传范围无效"))?;
            let end = tail
                .0
                .parse::<u64>()
                .map_err(|_| AppError::invalid("插件续传范围无效"))?;
            let total = tail
                .1
                .parse::<u64>()
                .map_err(|_| AppError::invalid("插件续传范围无效"))?;
            if total != asset.size || end < offset || end >= total {
                return Err(AppError::invalid("插件续传范围不匹配"));
            }
            // The legitimate 206 responses sent with Range+If-Range do not need to include the ETag
            // header. Mismatches are considered mismatched, but the range verification and the
            // final SHA/size of the installer are still subject to fallback measures. However, as
            // long as an ETag header is provided, it must be a single valid strong value that
            // matches the anchor point of the subsequent request. Weak values, abnormal values,
            // multiple values, or mismatches indicate suspicious response status, and such requests
            // should be rejected. The classification rules for reuse are the same as those for the
            // 200 anchor point, to avoid inconsistencies in standards between the two scenarios.
            match classify_etag(response.headers()) {
                EtagPresence::Absent => {}
                EtagPresence::Strong(value) => {
                    if Some(value) != strong_etag.as_ref() {
                        return Err(AppError::invalid("插件续传版本标识不匹配"));
                    }
                }
                EtagPresence::Suspicious => {
                    return Err(AppError::invalid("插件续传版本标识不匹配"));
                }
            }
            response_end = end + 1;
            true
        } else if response.status() == reqwest::StatusCode::OK {
            // The continuation request was rejected by the server, as it exceeded the maximum size
            // of 200 bytes per request. This occurs when the version changes or if Range
            // functionality is not supported temporarily. In such cases, the old prefixes must be
            // abandoned, and everything needs to be rewritten from scratch, to prevent unverified
            // old data from remaining in the cache.
            offset = 0;
            false
        } else {
            return Err(AppError::invalid("插件续传响应无效"));
        };
        if !append {
            strong_etag = response_etag;
        }
        // The entire response is rejected if it exceeds the declared length, to prevent the loading
        // of significantly large bodies into the cache. The length specified in a 206 response
        // refers only to the remaining portion of the data, and cannot be used to compare with the
        // total size of the directory. Therefore, only those branches that have been written from
        // scratch are checked.
        if !append
            && response
                .content_length()
                .is_some_and(|length| length > asset.size)
        {
            return Err(AppError::invalid("插件下载超过目录大小"));
        }
        // Only when the gate passes the response check and the length is valid, it is necessary to
        // write the handle. Only then does the creation follow the entrance status. If the entrance
        // does not exist originally (the pkg.kplugin installed for the first time has not been
        // created yet), only create_new is allowed. Concurrently created objects will cause the
        // creation to fail, and unknown content will never be overwritten. If the entrance already
        // exists, it must be opened as it is. Any deletions or replacements after checking will be
        // clearly failed, and no reconstruction will occur. Reconstructing will rebind the
        // downloaded results to suspicious paths. Creation itself is a side-effect operation, so
        // cancel/cancellation deadlines must be reviewed before and after opening. Cancels or
        // timeouts during the waiting period will not continue with subsequent truncation.
        let mut file = match staging.take() {
            Some(file) => file,
            None => {
                let create = if entry_staging_exists {
                    StagingCreate::Existing
                } else {
                    StagingCreate::Fresh
                };
                // The length confirmed at the entry point is unique and reliable within the
                // session. When creating a new file with Fresh, the value must be 0. A fallback of
                // 200 will reset the offset, so it is not possible to use the original offset to
                // verify existing files.
                let expected = if matches!(create, StagingCreate::Fresh) {
                    0
                } else {
                    entry_offset
                };
                guard_staging_side_effect(
                    cancellation,
                    deadline,
                    open_verified_staging(path, expected, create),
                )
                .await?
            }
        };
        // Only write verified handles; never open again by name. The truncation occurs after the
        // handle is reviewed (200 fallback) or when the length is already constrained during
        // opening (206 resume). No alternative window exists between checking and writing.
        // Rewriting from scratch involves truncating to 0 first, then seeking back to the starting
        // point of writing, ensuring that the length and position remain consistent. The set_len
        // function of tokio File does not change the handle. When the handle is discarded due to an
        // error path returning early, the caller decides whether to clean up the temporary storage
        // or leave it in a half-open state. Truncation is a potentially harmful operation, and
        // cancellation/cancellation must be checked before and after execution: once cancellation
        // is received, existing prefixes cannot be destroyed anymore. OS-truncated operations that
        // have already been executed cannot be atomically undone; only accurate reports can be
        // provided.
        if !append {
            guard_staging_side_effect(cancellation, deadline, async {
                file.set_len(0)
                    .await
                    .map_err(|e| AppError::infrastructure_with_source("重置插件下载暂存失败", e))
            })
            .await?;
        }
        file.seek(SeekFrom::Start(offset))
            .await
            .map_err(|e| AppError::infrastructure_with_source("定位插件下载暂存失败", e))?;
        let mut interrupted = false;
        // Cancel/termination of the writing loop and the boundary of in-transit writing
        // (implemented based on Locking Tokio 1.53.1 `fs/file.rs`):
        // - `write_all` returns after handing the buffer to the blocking thread pool (poll_write
        // first spawns_mandatory_blocking, then sets State::Busy). This return does not prove that
        // the OS write operation has been completed. The handle drop also does not wait for the
        // ongoing tasks—the blocking tasks hold `Arc<std::fs::File>` and complete silently in the
        // background, with any write errors being lost. Therefore, any premature return must first
        // `flush()` emptying the ongoing writes. Otherwise, the state of “unknown success or
        // failure of disk writing” will be left behind for the caller.
        // - `flush()` only waits for the ongoing operations to complete before performing any fsync
        // operations. The overhead is acceptable. If there is a failure during the writing process,
        // the error will be reported as an io::Error (or will be reported upon returning from
        // write_all). The system will not silently ignore any errors that occur during this
        // process.
        // - All early returns are processed through [`drain_inflight`]: It waits unconditionally
        // for the writing operation to complete (emptying the buffer is not a new side effect;
        // canceling or expiration cannot be skipped). Write errors are prioritized for processing,
        // followed by rechecking. Only real new side effects (such as creation, truncation, or next
        // write_all) undergo pre-checking before execution. In this loop, the pre-checking involves
        // calling drain before each write operation—this process also handles both “emptying the
        // previous buffer” and checking whether new writes are allowed.”
        loop {
            let chunk = match response.chunk().await {
                Ok(chunk) => chunk,
                // Only single body transmission errors are allowed to be retried; timeout,
                // cancelation, and policy-related errors will be terminated here and cannot be
                // considered as ordinary network jitter in the next attempt. Emptying the in-flight
                // write operations is prioritized over transmission errors: ignoring actual IO
                // errors can misattribute bad disks as network jitter.
                Err(error) if retryable_transport(&error) => {
                    drain_inflight(&mut file, cancellation, deadline).await?;
                    last_error = Some(error.into_app_error());
                    interrupted = true;
                    break;
                }
                // For transmission errors that cannot be retried, the data in transit is first
                // cleared, and then the network error is raised as a fault. If there is a failure
                // to write to the disk, it will be reported along with a detailed description of
                // the actual IO error, as described in the previous line.
                Err(error) => {
                    drain_inflight(&mut file, cancellation, deadline).await?;
                    return Err(error.into_app_error());
                }
            };
            let Some(chunk) = chunk else {
                // A normal EOF may also return with the ongoing task from the last `write_all`
                // operation. When the server closes the connection before the declared length is
                // reached, an EOF does not guarantee that the disk has been fully filled. The
                // persistence of data ensures that any subsequent mismatches in length are based on
                // information known from the persist to disk process.
                drain_inflight(&mut file, cancellation, deadline).await?;
                break;
            };
            if chunk.len() as u64 > response_end.saturating_sub(offset) {
                // Before the rejection due to exceeding the limit, the in-transit writes are also
                // emptied: The rejected chunk must be persisted to disk. Whether the persistence is
                // successful or not cannot be determined; in-transit tasks cannot be returned
                // without it.
                drain_inflight(&mut file, cancellation, deadline).await?;
                return Err(AppError::invalid("插件下载超过目录大小"));
            }
            // Chunks that have been obtained but not yet written to: A pre-checkpoint before
            // starting new side effects. Canceled or expired budgets cannot be written to again;
            // in-progress writes belong to already started side effects. First, flush and wait for
            // them to complete truly (without discarding or pretending to reclaim them). If it
            // fails, prioritize raising the issue as a disk write error. Then, report the
            // cancelation/cancellation deadline—the order is consistent with the “result-first,
            // review-later” contract for cleanup, to avoid canceling real bad disks and pretending
            // they are “user cancellation successes”.
            drain_inflight(&mut file, cancellation, deadline).await?;
            file.write_all(&chunk)
                .await
                .map_err(|e| AppError::infrastructure_with_source("写入插件下载失败", e))?;
            offset += chunk.len() as u64;
            progress.send_replace(InstallProgress::Downloading {
                received: offset,
                total: asset.size,
            });
        }
        if interrupted {
            if offset == asset.size {
                // When cleanup is performed due to transmission errors, even if all declared bytes
                // have been transmitted, the completion cannot be claimed. The lack of a clean EOF
                // may indicate that the frame structure has been truncated or altered. In such
                // cases, real-time transmission errors are raised. The temporary files are retained
                // at this function level; however, the production and installation processes will
                // clean up any temporary files that fail to download. When the cleanup results are
                // unknown, no success is claimed. Therefore, the claim that "bytes can be reused
                // after failure" is only a minimum commitment made by this function to the caller,
                // and should not be considered a general guarantee for the installation process.
                return Err(last_error
                    .take()
                    .unwrap_or_else(|| AppError::infrastructure("插件下载中断，重试次数已用尽")));
            }
            // Only those interruptions that have not yet been fully processed are allowed to proceed to the next round. Whether to continue the transfer or retrieve the entire package depends on the value of the ETag.
        } else if offset != response_end {
            // Length mismatch rejection: The EOF outlet is empty. In-flight writing and review have
            // been canceled/cancelled. When returning here, there are no unknown states in the
            // handle.
            return Err(AppError::invalid("插件下载响应长度不匹配"));
        }
        progress.send_replace(InstallProgress::Downloading {
            received: offset,
            total: asset.size,
        });
        if offset == asset.size {
            // The cleanup for a normal download is also performed by the blocking thread pool, and
            // it cannot be canceled. Any cancellations that occur during the waiting period or
            // expiration times must be reviewed; otherwise, the last network attempt will be
            // swallowed up by sync, causing the user’s cancellations to be ignored. Sync still uses
            // the same verified handle, and does not open files based on their names.
            await_sync_then_verify(
                async {
                    file.sync_all()
                        .await
                        .map_err(|e| AppError::infrastructure_with_source("同步插件下载失败", e))
                },
                cancellation,
                deadline,
            )
            .await?;
            return Ok(());
        }
        // This round is not completed yet: The handle is returned to its original position. In the
        // next round, the same handle will be used for continued transmission or retrying. Both EOF
        // and transmission error exits have been cleared: Even if the connection/header
        // verification fails in the next round, no discarded handles will be left in transit.
        staging = Some(file);
    }
    // If the number of retries reaches zero, a real failure must be reported. The reason for the
    // last failed attempt is retained for internal troubleshooting purposes. This information’s URL
    // has been masked by the network firewall, so it cannot be accessed through any interfaces or
    // logged in any systems.
    Err(last_error.unwrap_or_else(|| AppError::infrastructure("插件下载中断，重试次数已用尽")))
}

/// The unique checkpoint when disk calls cannot be canceled, after the sync returns.
///
/// Race conditions can only occur before a call is made, and rechecks can only happen after a
/// return. Sync blocks the OS threads on the thread pool during I/O operations. It cannot be
/// discarded or disguised as having been reclaimed during the waiting process. Therefore, the
/// wall-clock time is not guaranteed to be bounded. The function is extracted separately as
/// `pub(super)`, allowing tests to directly determine whether the parameters are canceled/expired,
/// without relying on unreliable race conditions.
pub(super) fn verify_still_live(
    cancellation: &CancellationToken,
    deadline: tokio::time::Instant,
) -> AppResult<()> {
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("插件下载已取消"));
    }
    if tokio::time::Instant::now() >= deadline {
        return Err(AppError::timeout("插件下载"));
    }
    Ok(())
}

/// Wait for the persist to disk future to complete, then review the cancel and deadline settings. This process is used for both production cleanup tasks.
///
/// The disk call cannot be canceled: Instead of discarding the still-running future, we continue to
/// wait for it to provide results (either successful or failed, it will be passed through as is).
/// Then, we can uniformly cancel/cancel the deadlines. Any cancellations or expiration times that
/// occur during the waiting period will not be swallowed by the cleanup process and will not be
/// marked as successful. The wall-clock time is not restricted by the disk call; deadlines can only
/// be reported after returning from the call. The post-checking process is centralized within a
/// function that is actually called by both production paths. Testing can be carried out by
/// injecting controlled futures under determined timing to determine whether
/// "cancelation/expiration during sync suspension" occurs. Emptying the in-transit writes
/// [`drain_inflight`] reuses the "result-first, check-later" principle of this function.
pub(super) async fn await_sync_then_verify(
    sync: impl Future<Output = AppResult<()>>,
    cancellation: &CancellationToken,
    deadline: Instant,
) -> AppResult<()> {
    sync.await?;
    verify_still_live(cancellation, deadline)
}

/// Cancel the ongoing write operations: First, wait unconditionally for the flush to complete/fail, then recheck and cancel the operations.
///
/// Cleanup is not a new side effect of disk writing; it simply waits for the initiated I/O
/// operations to complete. Therefore, **no pre-checking of side effects is performed**: Even if the
/// token is canceled or the budget has expired, it is necessary to wait for the results of the
/// cleanup and handle any real errors before canceling or reporting a timeout. Otherwise, the
/// pre-checking will skip the cleanup process, leaving the previously initiated writes behind in
/// the background (the task will be silently completed after the handle is dropped, resulting in
/// lost errors). Disk writing errors take precedence over cancellations/timouts: faulty disks
/// cannot be falsely reported as “user cancellation” or “timeout”. The implementation follows
/// `await_sync_then_verify` (results are prioritized, with review coming later). This approach
/// ensures that the production path is completely consistent with the verified cleanup processes,
/// without creating parallel implementations. All returns from the write loop (including
/// retry/non-retry for transmission errors, limit exceeded, EOF exits, and pre-write checks per
/// chunk) pass through this entry point.
///
/// The parameter has been generalized to `AsyncWrite + Unpin` instead of the specific
/// `tokio::fs::File`: The production behavior remains unchanged. The flush operation in tokio files
/// simply waits for the ongoing write operations on the internal blocking pool to be completed. The
/// generalization is only to allow tests to pass through AsyncWrite stubs that trigger the
/// production entry directly. This helps to catch potential regressions that may occur when
/// preconditions are rechecked at a later stage. It is not intended to create an additional entry
/// for testing purposes.
#[inline]
pub(super) async fn drain_inflight<W: tokio::io::AsyncWrite + Unpin + ?Sized>(
    file: &mut W,
    cancellation: &CancellationToken,
    deadline: Instant,
) -> AppResult<()> {
    await_sync_then_verify(
        async {
            file.flush()
                .await
                .map_err(|e| AppError::infrastructure_with_source("写入插件下载失败", e))
        },
        cancellation,
        deadline,
    )
    .await
}

/// Canceling asynchronous operations with side effects: Pre-check and cancel before starting, re-review after returning.
///
/// The `chunk()` response only observes cancellations and deadlines during its own polling. In
/// contrast, the `session.get()` returns to the state before the first write operation, including
/// stages such as creating temporary files and truncating them. Await: If the token or deadline
/// occurs within this window, pre-checking will prevent the creation of empty files or the
/// termination of existing prefixes. Only after that can the body read the cancellation
/// information. Pre-checking ensures that “cancelled/expired” states are terminated before the side
/// effects start; post-checking ensures that cancellations/timeouts that occur during the waiting
/// period are still reported accurately, rather than being swallowed up by successful opening or
/// truncation operations, leading to continued writing.
///
/// The boundary must be honest: once the operation actually starts, the side effects of the OS
/// (CREATE_NEW, set_len) cannot be atomically revoked. No running futures are discarded, and files
/// are not deleted or restored to pretend to be reclaimed. The handle is closed within the scope of
/// the caller, and the state of the side effects is retained for re-determination in the next
/// session. Similar to `await_sync_then_verify`, the failure of the operation itself is passed
/// through unchanged; only whether the operation can be accepted is determined during review.
pub(super) async fn guard_staging_side_effect<T>(
    cancellation: &CancellationToken,
    deadline: Instant,
    operation: impl Future<Output = AppResult<T>>,
) -> AppResult<T> {
    verify_still_live(cancellation, deadline)?;
    let value = operation.await?;
    verify_still_live(cancellation, deadline)?;
    Ok(value)
}

/// The handle-level review and synchronization of the complete temporary storage are carried out here. This is where the decision points for race conditions are determined.
///
/// Open with `Existing` semantics (complete temporary storage must be observed at the entry point):
/// Open immediately in no-follow and exclusive sharing mode. After opening, verify based on the
/// type and length of the **handle itself**, rather than using the old metadata checked at the
/// entry point. If the path is deleted during the process, the operation fails directly; no
/// zero-byte file will be recreated. A false success will be reported; if the handle is replaced by
/// files of different sizes, a clear failure will be indicated based on the handle's evidence.
/// `pub(super)` aims to expose the race condition as the minimum injection point for testing,
/// allowing direct judgment based on the confirmed state after deletion/replacement.
pub(super) async fn sync_verified_complete(path: &Path, expected_size: u64) -> AppResult<()> {
    let file = open_verified_staging(path, expected_size, StagingCreate::Existing).await?;
    file.sync_all()
        .await
        .map_err(|e| AppError::infrastructure_with_source("同步插件下载失败", e))?;
    Ok(())
}

/// The creation semantics of temporary objects is determined by the **existence observed at the entrance point**, rather than being inferred based on the moment of activation.
///
/// During the first installation, the installer only creates the stage directory; the `pkg.kplugin`
/// does not exist yet. The downloader must be able to create temporary files. If the temporary
/// files that are already present during the installation disappear after checking, it indicates
/// that the path has been modified by third parties. Rebuilding will reattach the download results
/// to the suspicious objects. Both situations can be distinguished based on the result of
/// `symlink_metadata` in the entry file. This approach does not rely on the heuristic principle of
/// creating new files when they don’t exist.
#[derive(Clone, Copy)]
pub(super) enum StagingCreate {
    /// The entry has been confirmed to exist. It can only be opened as it is; attempts to remove it, replace it, or add an alternative alias are unsuccessful, and the entry will not be recreated.
    Existing,
    /// Confirmation shows that the entry does not exist: `create_new` is being used for exclusive creation. Any objects that appear concurrently will cause the creation to fail.
    Fresh,
}

/// Open the temporary storage with no-follow, review the type and length of the handle, and return the verified write handle.
///
/// Semantic constraints:
/// - For details on the creation mode, see [`StagingCreate`]: Only when the entry confirms that the
///   object does not exist, `create_new(true)` is executed (Unix: `O_CREAT|O_EXCL`, Windows:
///   `CREATE_NEW`). If the path is already occupied (including symbolic links or re-parse points),
///   the operation fails. Unknown objects will never be followed, truncated, or overwritten. When the
///   object is confirmed to exist, `create(false)` is used. If the file disappears, only a failure
///   occurs, and no attempt is made to recreate it.
/// - In Windows, the final component is opened using `FILE_FLAG_OPEN_REPARSE_POINT` (0x0020_0000).
///   For symbolic links, only the link itself is obtained (the re-resolution properties are visible),
///   not the target file. This approach allows for rejecting the link/re-resolution points before
///   writing them. Without this flag, the link is opened by its name, and the target handle is
///   obtained. The metadata at the handle level cannot be accessed, and the review process becomes
///   ineffective. For regular files, this flag has no side effects, and the normal opening process
///   proceeds as expected.
/// - In Unix, `O_NOFOLLOW` is used to achieve the same effect of preventing certain components from
///   being followed. However, the protection provided by openat for ancestor directories goes beyond
///   what this file can handle. Therefore, any remaining risks are declared as such.
/// - The exclusive sharing mode (Windows `share_mode(0)`) allows concurrent name-based replacement.
///   However, even if this is successful, it cannot be opened and written simultaneously with this
///   handle. This reduces the attack window. In Unix, there is no corresponding sharing semantics; it
///   relies on directory permissions at the layout layer.
/// - Upon opening, it must be checked against the specified handle immediately: the file must be a
///   regular file, not a link or redirection point, and its length must match the expected value. For
///   Fresh files, the length must be 0; for Existing files, it must be the prefix length confirmed
///   during entry. Any discrepancies will be rejected, and no creation will be allowed.
/// - Rejection occurs when the number of hard links exceeds 1. This means that one name points to
///   the same inode, allowing external parties to access the download result through other paths.
///   Downloaders do not support such aliases.
pub(super) async fn open_verified_staging(
    path: &Path,
    expected_offset: u64,
    create: StagingCreate,
) -> AppResult<tokio::fs::File> {
    let fresh = matches!(create, StagingCreate::Fresh);
    let mut options = OpenOptions::new();
    options.write(true);
    if fresh {
        options.create_new(true);
    } else {
        options.create(false);
    }
    #[cfg(unix)]
    {
        // `custom_flags` is an inherent method of tokio `OpenOptions` (Unix block, signature: i32).
        // Inherent methods take precedence over the standard `OpenOptionsExt` trait methods.
        // Therefore, importing the standard trait will be considered unused. Both branches only
        // need to call the Tokio API; there is no need for any standard extension traits, thereby
        // avoiding issues with Clippy `-D warnings`.
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        // 0x0020_0000 = FILE_FLAG_OPEN_REPARSE_POINT: See the description in the above document
        // regarding the “no-follow” semantics. Both `custom_flags` and `share_mode` are inherent
        // methods of tokio `OpenOptions` (for Windows platforms); no additional standard extension
        // traits are required.
        options.custom_flags(0x0020_0000).share_mode(0);
    }
    let file = match options.open(path).await {
        Ok(file) => file,
        // In the fresh mode, the path is already occupied (including concurrent creation/linking
        // replacement). This is not an accident: refusing to create is the correct approach. It
        // cannot be reverted to allowing overwrite based on the name.
        Err(error) if fresh && error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(AppError::invalid("插件下载暂存被并发创建"));
        }
        Err(error) => {
            return Err(AppError::infrastructure_with_source(
                "打开插件下载暂存失败",
                error,
            ));
        }
    };
    let opened = file
        .metadata()
        .await
        .map_err(|e| AppError::infrastructure_with_source("读取插件下载暂存失败", e))?;
    let expected = if fresh { 0 } else { expected_offset };
    if is_reparse_or_symlink(&opened) || !opened.is_file() || opened.len() != expected {
        return Err(AppError::invalid("插件下载暂存在检查后被替换"));
    }
    if !ensure_single_link(&file, &opened).await {
        return Err(AppError::invalid("插件下载暂存被多路径引用"));
    }
    Ok(file)
}

/// Review the number of handle-level hard links; platforms that cannot confirm the number of links must be rejected, and unknown links should not be considered verified.
///
/// Unix directly reads `nlink`; the Windows standard library does not expose the number of links,
/// so `nNumberOfLinks` is used instead of `GetFileInformationByHandle` (when
/// `Win32_Storage_FileSystem` is enabled in the workspace); for other platforms, these values are
/// treated as unverifiable and thus cannot be used.
async fn ensure_single_link(file: &tokio::fs::File, metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // The nlink function in Unix is fully described in the metadata. The handle parameter is
        // only shared with the Windows branch for signing purposes. Explicitly consuming it
        // prevents `-D warnings` from interpreting unused parameters across platforms as errors.
        let _ = file;
        metadata.nlink() == 1
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        // Reuse the unified handle-level hard link check for `layout::is_single_link_handle`, to
        // avoid duplicates and ensure non-blocking responses during single Win32 synchronization
        // queries, with nanosecond-level response times.
        kerminal_storage::plugin_store::layout::is_single_link_handle(file).unwrap_or(false)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, metadata);
        false
    }
}

/// According to the entity-tag syntax defined in RFC 9110, the ETag header contained in the response should be categorized systematically.
///
/// A valid **strong** validation value must begin with DQUOTE and end with DQUOTE. Within the
/// quotes, each byte must comply with the etagc format (`0x21`, `0x23..=0x7E`, `0x80..=0xFF`).
/// Commas are allowed within this range, so `"a,b"` is a valid strong value. Only internal DQUOTE
/// characters make forms like `"a","b"` invalid. Weak values like `W/"…"` are not considered valid
/// strong values and cannot be used as If-Range anchors. Direct verification of the raw bytes of
/// HeaderValue is necessary: valid obs-text values (0x80..=0xFF) do not need to undergo
/// UTF-8/visible ASCII conversion, thereby avoiding false rejects of valid values. Multiple ETags
/// or multiple values within a single header are also suspicious. The three states of
/// classification are shared by both production paths: during the 200 phase, only Strong values are
/// used as If-Range anchors (all other values are discarded without an anchor). During the 206
/// phase, Absent values are acceptable, Strong values must match the anchor value, and Suspicious
/// values are rejected entirely. These standards remain consistent across both phases.
fn classify_etag(headers: &HeaderMap) -> EtagPresence<'_> {
    let mut values = headers.get_all(ETAG).iter();
    let Some(first) = values.next() else {
        return EtagPresence::Absent;
    };
    // Repetitive headers (or multiple values in combined forms) lack clear semantic meaning. Such situations are considered suspicious, just like abnormal data structures.
    if values.next().is_some() {
        return EtagPresence::Suspicious;
    }
    let bytes = first.as_bytes();
    let strong = bytes.len() >= 2
        && bytes[0] == b'"'
        && bytes[bytes.len() - 1] == b'"'
        && bytes[1..bytes.len() - 1]
            .iter()
            .all(|byte| matches!(byte, 0x21 | 0x23..=0x7E | 0x80..=0xFF));
    if strong {
        EtagPresence::Strong(first)
    } else {
        EtagPresence::Suspicious
    }
}

/// ETag header classification results: No header, single valid strong values, or suspicious cases involving weak values, abnormal values, or multiple values.
enum EtagPresence<'a> {
    Absent,
    Strong(&'a HeaderValue),
    Suspicious,
}

/// A retryable decision-making mechanism that can be shared between the request and body phases.
///
/// Timeout, cancel, and policy rejection are categorized separately in `AssetNetworkError`; only
/// transmission layer failures are allowed here. reqwest categorizes interruptions during the
/// stream transmission under the decode category, rather than the body category. Since content
/// encoding is not enabled for downloads, a decode failure on the download path means the
/// transmission is interrupted. Only such interruptions are allowed to be resumed.
fn retryable_transport(error: &AssetNetworkError) -> bool {
    let AssetNetworkError::Transport { source, .. } = error else {
        return false;
    };
    error.is_retryable() || source.is_body() || source.is_decode()
}

/// Determine whether the temporary storage path metadata represents a link or a Windows redirection point.
///
/// For non-Windows platforms, the `is_symlink()` indicates a full determination. On Windows
/// systems, both symlinks and junction points carry the `FILE_ATTRIBUTE_REPARSE_POINT` (0x400)
/// flag. The `Metadata::is_symlink()` flag is used to identify only some of these types. Therefore,
/// the installer uses the same criteria with the `safe_metadata` flag to reject all potential
/// renames. This determination is based on the semantic meaning of attribute flags in platform
/// documentation. No claims are made regarding the applicability of this method to file system
/// formats that are not listed in the document.
fn is_reparse_or_symlink(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_type().is_symlink() || metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/plugin_install_download.rs"]
mod tests;
