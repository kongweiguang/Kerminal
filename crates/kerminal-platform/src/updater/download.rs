//! Cancelable asynchronous update packets can be transmitted, and this feature is compatible with cargo-packager for signature verification.
//!
//! @author kongweiguang

use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use cargo_packager_updater::{Update, reqwest};
use kerminal_application::{AppError, AppResult, UpdateProgress};
use minisign_verify::{PublicKey, Signature};
use reqwest::{
    Certificate, Client, Url,
    header::{ACCEPT, AUTHORIZATION, COOKIE, HeaderMap, PROXY_AUTHORIZATION, USER_AGENT},
    redirect::Policy,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// If the SDK does not declare a timeout, the update download will still be protected for a limited period of time.
const DEFAULT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);
const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Limit the number of redirects to prevent circular paths or overly long links caused by controlled download endpoints.
const MAX_REDIRECTS: usize = 10;

/// The SDK includes specifications for downloading metadata and handling local transmission limitations. These specifications help prevent errors in passing parameters during private download processes.
///
/// @author kongweiguang
struct VerifiedDownloadRequest<'a> {
    url: Url,
    public_key: String,
    signature: String,
    headers: HeaderMap,
    timeout: Option<Duration>,
    max_bytes: u64,
    additional_trust_roots: &'a [Certificate],
}

/// The cancel token and the progress receiver jointly describe the operation control of a download, without changing any transmission strategies.
///
/// @author kongweiguang
struct DownloadControl {
    cancellation: CancellationToken,
    progress: watch::Sender<UpdateProgress>,
}

/// Download requests are obtained from the candidate SDK configurations. The additional root
/// certificate is only injected during private testing conducted by the crate team. Execution
/// processes are grouped separately to minimize the risk of incorrect parameter values due to
/// high-dimensional parameters.
///
/// @author kongweiguang
pub(super) async fn download_update(
    update: &Update,
    cancellation: CancellationToken,
    progress: watch::Sender<UpdateProgress>,
    max_bytes: u64,
    additional_trust_roots: &[Certificate],
) -> AppResult<Vec<u8>> {
    let request = VerifiedDownloadRequest {
        url: update.download_url.clone(),
        public_key: update.config.pubkey.clone(),
        signature: update.signature.clone(),
        headers: update.headers.clone(),
        timeout: update.timeout,
        max_bytes,
        additional_trust_roots,
    };
    let control = DownloadControl {
        cancellation,
        progress,
    };
    download_verified(request, control).await
}

/// The total timeout protection is used to download resources. If the read timeout occurs, the connection will be terminated without any progress. Only complete and successfully verified bytes can be temporarily stored.
///
/// @author kongweiguang
async fn download_verified(
    request: VerifiedDownloadRequest<'_>,
    control: DownloadControl,
) -> AppResult<Vec<u8>> {
    let VerifiedDownloadRequest {
        url,
        public_key,
        signature,
        mut headers,
        timeout,
        max_bytes,
        additional_trust_roots,
    } = request;
    let DownloadControl {
        cancellation,
        progress,
    } = control;
    ensure_not_cancelled(&cancellation)?;
    if max_bytes == 0 || !is_safe_url(&url) {
        return Err(AppError::invalid("更新下载地址或大小限制无效"));
    }
    let (public_key, signature) = decode_signature_material(&public_key, &signature)?;
    let has_sensitive_headers = [AUTHORIZATION, COOKIE, PROXY_AUTHORIZATION]
        .into_iter()
        .any(|header| headers.contains_key(header));
    if !headers.contains_key(ACCEPT) {
        headers.insert(
            ACCEPT,
            "application/octet-stream"
                .parse()
                .map_err(|_| AppError::infrastructure("更新下载请求头无效"))?,
        );
    }
    if !headers.contains_key(USER_AGENT) {
        headers.insert(
            USER_AGENT,
            "cargo-packager-updater"
                .parse()
                .map_err(|_| AppError::infrastructure("更新下载请求头无效"))?,
        );
    }

    let redirect_policy = Policy::custom(move |attempt| {
        if redirect_allowed(attempt.previous(), attempt.url(), has_sensitive_headers) {
            attempt.follow()
        } else {
            attempt.stop()
        }
    });
    kerminal_storage::ensure_rustls_ring_provider();
    let mut builder = Client::builder();
    for certificate in additional_trust_roots {
        builder = builder.add_root_certificate(certificate.clone());
    }
    let request_timeout = timeout.unwrap_or(DEFAULT_DOWNLOAD_TIMEOUT);
    let client = builder
        .redirect(redirect_policy)
        .read_timeout(DOWNLOAD_IDLE_TIMEOUT.min(request_timeout))
        .build()
        .map_err(|error| AppError::infrastructure_with_source("无法初始化更新下载连接", error))?;
    let response = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Err(AppError::cancelled("更新下载已取消")),
        response = client
            .get(url)
            .headers(headers)
            .timeout(request_timeout)
            .send() => response.map_err(|error| {
                transfer_error("更新包下载失败", error)
            })?,
    };
    ensure_not_cancelled(&cancellation)?;
    if !response.status().is_success() {
        return Err(AppError::infrastructure("更新服务器未能提供安装包"));
    }
    if !is_safe_url(response.url()) {
        return Err(AppError::infrastructure("更新下载跳转地址不安全"));
    }

    let total_bytes = response.content_length();
    if total_bytes.is_some_and(|total| total > max_bytes) {
        return Err(AppError::invalid("更新包超过允许的大小限制"));
    }
    progress.send_replace(UpdateProgress {
        received_bytes: 0,
        total_bytes,
    });

    let mut stream_verifier = match public_key.verify_stream(&signature) {
        Ok(verifier) => Some(verifier),
        Err(minisign_verify::Error::UnsupportedLegacyMode) => None,
        Err(error) => return Err(signature_error(error)),
    };
    let mut response = response;
    let mut bytes = Vec::new();
    let mut received_bytes = 0_u64;
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("更新下载已取消")),
            chunk = response.chunk() => chunk
                .map_err(|error| {
                    transfer_error("更新包下载中断", error)
                })?,
        };
        let Some(chunk) = chunk else {
            break;
        };
        let chunk_bytes = u64::try_from(chunk.len())
            .map_err(|_| AppError::invalid("更新包超过允许的大小限制"))?;
        received_bytes = received_bytes
            .checked_add(chunk_bytes)
            .ok_or_else(|| AppError::invalid("更新包超过允许的大小限制"))?;
        if received_bytes > max_bytes {
            return Err(AppError::invalid("更新包超过允许的大小限制"));
        }
        bytes
            .try_reserve(chunk.len())
            .map_err(|_| AppError::infrastructure("无法为更新包分配缓存"))?;
        if let Some(verifier) = stream_verifier.as_mut() {
            verifier.update(&chunk);
        }
        bytes.extend_from_slice(&chunk);
        progress.send_replace(UpdateProgress {
            received_bytes,
            total_bytes,
        });
    }
    ensure_not_cancelled(&cancellation)?;
    if bytes.is_empty() {
        return Err(AppError::infrastructure("更新服务器返回了空安装包"));
    }
    if total_bytes.is_some_and(|total| total != received_bytes) {
        return Err(AppError::infrastructure("更新包长度与服务器声明不一致"));
    }

    if let Some(mut verifier) = stream_verifier {
        verifier.finalize().map_err(signature_error)?;
        ensure_not_cancelled(&cancellation)?;
        return Ok(bytes);
    }

    let verification = tokio::task::spawn_blocking(move || {
        public_key
            .verify(&bytes, &signature, true)
            .map(|()| bytes)
            .map_err(signature_error)
    })
    .await
    .map_err(|_| AppError::infrastructure("更新签名验证任务异常退出"))?;
    ensure_not_cancelled(&cancellation)?;
    verification
}

/// For timeout issues, follow the existing timeout feedback procedures. For other network errors, keep the internal cause chain intact.
fn transfer_error(context: &'static str, error: reqwest::Error) -> AppError {
    if error.is_timeout() {
        AppError::timeout("下载更新")
    } else {
        AppError::infrastructure_with_source(context, error)
    }
}

/// Just like the SDK, the outer Base64 encoding is decoded and sent to minisign-verify for processing. No password algorithms or format compatibility layers are implemented.
///
/// @author kongweiguang
fn decode_signature_material(
    public_key: &str,
    signature: &str,
) -> AppResult<(PublicKey, Signature)> {
    let public_key_text = decode_base64_text(public_key)?;
    let public_key = PublicKey::decode(&public_key_text).map_err(signature_error)?;
    let signature_text = decode_base64_text(signature)?;
    let signature = Signature::decode(&signature_text).map_err(signature_error)?;
    Ok((public_key, signature))
}

/// Restore the Base64-encoded trust configuration of the SDK to its plain text format. The error message should remain unchanged to prevent the disclosure of metadata.
///
/// @author kongweiguang
fn decode_base64_text(value: &str) -> AppResult<String> {
    let decoded = STANDARD.decode(value).map_err(signature_error)?;
    String::from_utf8(decoded).map_err(signature_error)
}

/// The error related to third-party signature verification has been resolved as a fixed public issue. The diagnostic information related to the source of the error remains within the application’s error chain.
fn signature_error<E>(error: E) -> AppError
where
    E: std::error::Error + Send + Sync + 'static,
{
    AppError::infrastructure("更新包签名校验失败").with_source(error)
}

/// It only accepts HTTPS addresses that have no credentials, no segments, and contain a hostname. Testing with the root certificate will not change this requirement.
fn is_safe_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

/// Interception and degradation mechanisms are available for sensitive requests. Additionally, cross-source redirections involving sensitive headers can be controlled. HTTPS CDN redirections without credentials are also supported.
fn redirect_allowed(previous: &[Url], target: &Url, has_sensitive_headers: bool) -> bool {
    if previous.len() >= MAX_REDIRECTS || !is_safe_url(target) {
        return false;
    }
    if previous.iter().any(|url| !is_safe_url(url)) {
        return false;
    }
    !has_sensitive_headers || previous.iter().all(|url| same_origin(url, target))
}

/// Use a complete scheme, host, and standard port to identify the origin server, thereby preventing cross-origin redirections that may involve authentication headers.
fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host() == right.host()
        && left.port_or_known_default() == right.port_or_known_default()
}

/// Prioritize checking for collaborative cancellations at each network boundary to ensure that no client is created or connection is established when no request is required.
fn ensure_not_cancelled(cancellation: &CancellationToken) -> AppResult<()> {
    if cancellation.is_cancelled() {
        Err(AppError::cancelled("更新下载已取消"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/support/updater_download_unit.rs"]
mod tests;
