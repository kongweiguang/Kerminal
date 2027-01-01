//! Adaptive update metadata with bounded, cancelable updates; installation is still performed by cargo-packager-updater.
//!
//! The placeholder for the endpoint follows the fixed dependency `cargo-packager-updater 0.2.3` and
//! does not replicate its implementation. This dependency is declared as Apache-2.0 or MIT. The
//! metadata uses the public RemoteRelease type provided by the SDK.
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use cargo_packager_updater::{RemoteRelease, Update, reqwest};
use kerminal_application::{AppError, AppResult};
use reqwest::{
    Certificate, Client, ClientBuilder, Response, Url,
    header::{ACCEPT, HeaderValue},
    redirect::Policy,
};
use semver::Version;
use tokio_util::sync::CancellationToken;

use super::settings::UpdaterSettings;

/// A single release manifest is sufficient to describe all supported platforms. Infinite lengths of JSON responses are not accepted.
const MAX_METADATA_BODY_BYTES: u64 = 1024 * 1024;

/// GitHub Releases requires cross-domain redirection. The time limit for single cancelations still remains the same.
const METADATA_CHECK_DEADLINE: Duration = Duration::from_secs(15);

/// Limit the number of redirections, and prevent access from HTTPS feeds to insecure addresses.
const MAX_METADATA_REDIRECTS: usize = 10;

/// Read the endpoint according to the current target rules of the SDK, and distinguish between timeout errors and ordinary source errors, so that the interface can indicate the reasons for retrying.
pub(super) async fn check(
    settings: &UpdaterSettings,
    cancellation: CancellationToken,
    additional_trust_roots: &[Certificate],
) -> AppResult<Option<Update>> {
    let deadline = Instant::now() + METADATA_CHECK_DEADLINE;
    let (target, json_target, arch) = current_target()?;
    let client = build_client(additional_trust_roots)?;
    let current_version = settings.current_version().clone();
    let mut last_error = None;

    for endpoint in settings.endpoints() {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("检查更新已取消"));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let endpoint = resolve_endpoint(endpoint, &current_version, &target, &arch)?;
        let response = fetch_release(
            &client,
            endpoint,
            remaining,
            cancellation.clone(),
            MAX_METADATA_BODY_BYTES,
        )
        .await;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("检查更新已取消"));
        }
        if deadline.saturating_duration_since(Instant::now()).is_zero() {
            return Err(AppError::timeout("检查更新"));
        }

        let release = match response {
            Ok(Some(release)) => release,
            Ok(None) => return Ok(None),
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        if !release_is_newer(&current_version, &release) {
            return Ok(None);
        }

        return update_from_release(settings, release, current_version, &target, &json_target)
            .map(Some);
    }

    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("检查更新已取消"));
    }
    match last_error {
        Some(error) => Err(error),
        None => Err(AppError::timeout("检查更新")),
    }
}

/// Reuse client access metadata, and establish clear boundaries regarding status codes, declaration lengths, and each response block.
async fn fetch_release(
    client: &Client,
    url: Url,
    timeout: Duration,
    cancellation: CancellationToken,
    max_bytes: u64,
) -> AppResult<Option<RemoteRelease>> {
    if !is_safe_metadata_url(&url) || max_bytes == 0 {
        return Err(AppError::invalid("更新 metadata 地址或大小限制无效"));
    }
    let response = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Err(AppError::cancelled("检查更新已取消")),
        response = client
            .get(url)
            .header(ACCEPT, HeaderValue::from_static("application/json"))
            .timeout(timeout)
            .send() => response.map_err(|error| {
                AppError::infrastructure_with_source("更新源暂时无法访问", error)
            })?,
    };
    ensure_not_cancelled(&cancellation)?;
    read_release_response(response, cancellation, max_bytes).await
}

/// Before reading the SDK manifest, check the maximum size of the response body to prevent unbounded allocation by the reqwest JSON helper library.
async fn read_release_response(
    response: Response,
    cancellation: CancellationToken,
    max_bytes: u64,
) -> AppResult<Option<RemoteRelease>> {
    if !is_safe_metadata_url(response.url()) {
        return Err(AppError::infrastructure("更新源重定向地址不安全"));
    }
    read_release_body(response, cancellation, max_bytes).await
}

/// Reading the response body is limited by chunk-based processing. It is the responsibility of the calling party to verify the URL used for communication with the server.
async fn read_release_body(
    mut response: Response,
    cancellation: CancellationToken,
    max_bytes: u64,
) -> AppResult<Option<RemoteRelease>> {
    if max_bytes == 0 {
        return Err(AppError::invalid("更新 metadata 大小限制无效"));
    }
    if response.status() == reqwest::StatusCode::NO_CONTENT {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(AppError::infrastructure("更新源未能提供版本信息"));
    }
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes)
    {
        return Err(AppError::invalid("更新 metadata 超过允许的大小限制"));
    }

    let mut body = Vec::new();
    let mut received_bytes = 0_u64;
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("检查更新已取消")),
            chunk = response.chunk() => chunk
                .map_err(|error| {
                    AppError::infrastructure_with_source("更新 metadata 读取中断", error)
                })?,
        };
        let Some(chunk) = chunk else {
            break;
        };
        let chunk_bytes = u64::try_from(chunk.len())
            .map_err(|_| AppError::invalid("更新 metadata 超过允许的大小限制"))?;
        received_bytes = received_bytes
            .checked_add(chunk_bytes)
            .ok_or_else(|| AppError::invalid("更新 metadata 超过允许的大小限制"))?;
        if received_bytes > max_bytes {
            return Err(AppError::invalid("更新 metadata 超过允许的大小限制"));
        }
        body.try_reserve(chunk.len())
            .map_err(|_| AppError::infrastructure("无法为更新 metadata 分配缓存"))?;
        body.extend_from_slice(&chunk);
    }
    ensure_not_cancelled(&cancellation)?;

    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|error| AppError::infrastructure_with_source("更新源版本信息无效", error))
}

/// The new version is compared with the default comparator used by the SDK. This prevents the introduction of another set of version sorting rules.
fn release_is_newer(current_version: &Version, release: &RemoteRelease) -> bool {
    &release.version > current_version
}

/// Install the same HTTPS redirect policy for both the default client devices used in production, as well as those used for private testing purposes.
fn build_client(additional_trust_roots: &[Certificate]) -> AppResult<Client> {
    build_client_from_builder(Client::builder(), additional_trust_roots)
}

/// Only the elements related to certificate trust are injected into the request. Requests, redirects, and final responses are still verified using a unified HTTPS policy.
fn build_client_from_builder(
    mut builder: ClientBuilder,
    additional_trust_roots: &[Certificate],
) -> AppResult<Client> {
    kerminal_storage::ensure_rustls_ring_provider();
    for certificate in additional_trust_roots {
        builder = builder.add_root_certificate(certificate.clone());
    }
    let redirect_policy = Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_METADATA_REDIRECTS
            || !is_safe_metadata_url(attempt.url())
            || attempt
                .previous()
                .iter()
                .any(|url| !is_safe_metadata_url(url))
        {
            attempt.stop()
        } else {
            attempt.follow()
        }
    });
    builder
        .redirect(redirect_policy)
        .build()
        .map_err(|error| AppError::infrastructure_with_source("无法初始化更新检查连接", error))
}

/// Construct three types of endpoint templates: one for the same OS, another for OS-ARCH, and a third for SemVer.
fn current_target() -> AppResult<(String, String, String)> {
    let json_target = cargo_packager_updater::target()
        .ok_or_else(|| AppError::unsupported("当前系统无法确定更新目标"))?;
    let (target, arch) = json_target
        .split_once('-')
        .ok_or_else(|| AppError::infrastructure("更新目标标识格式无效"))?;
    let target = target.to_owned();
    let arch = arch.to_owned();
    Ok((target, json_target, arch))
}

/// Only the three placeholders supported by the SDK need to be replaced. In valid SemVers, only the plus sign used in build metadata needs to be escaped.
fn resolve_endpoint(
    endpoint: &Url,
    current_version: &Version,
    target: &str,
    arch: &str,
) -> AppResult<Url> {
    let encoded_version = current_version.to_string().replace('+', "%2B");
    let endpoint = endpoint
        .to_string()
        .replace("%7B%7Bcurrent_version%7D%7D", &encoded_version)
        .replace("%7B%7Btarget%7D%7D", target)
        .replace("%7B%7Barch%7D%7D", arch)
        .replace("{{current_version}}", &encoded_version)
        .replace("{{target}}", target)
        .replace("{{arch}}", arch);
    Url::parse(&endpoint).map_err(|_| AppError::invalid("更新地址模板无效"))
}

/// Map the public SDK RemoteRelease to its public Update contract, and continue to call the SDK platform installer.
fn update_from_release(
    settings: &UpdaterSettings,
    release: RemoteRelease,
    current_version: Version,
    target: &str,
    json_target: &str,
) -> AppResult<Update> {
    let download_url = release
        .download_url(json_target)
        .map_err(|error| AppError::infrastructure_with_source("更新源缺少当前平台产物", error))?
        .clone();
    let signature = release
        .signature(json_target)
        .map_err(|error| AppError::infrastructure_with_source("更新源缺少当前平台签名", error))?
        .clone();
    let format = release
        .format(json_target)
        .map_err(|error| AppError::infrastructure_with_source("更新源缺少当前平台格式", error))?;
    let extract_path = current_install_path()?;

    Ok(Update {
        config: settings.config(),
        body: bounded_notes(release.notes),
        current_version: current_version.to_string(),
        version: release.version.to_string(),
        date: release.pub_date,
        target: target.to_owned(),
        extract_path,
        download_url,
        signature,
        timeout: Some(settings.download_timeout()),
        headers: reqwest::header::HeaderMap::new(),
        format,
    })
}

/// The installation targets for the current SDK on the specified platform remain unchanged. In terms of DEB, in-app updates have been disabled at the settings level.
fn current_install_path() -> AppResult<PathBuf> {
    #[cfg(target_os = "linux")]
    if let Some(appimage) = std::env::var_os("APPIMAGE") {
        return Ok(PathBuf::from(appimage));
    }

    let executable = std::env::current_exe()
        .map_err(|error| AppError::infrastructure_with_source("应用安装位置不可用", error))?;
    #[cfg(target_os = "macos")]
    {
        let executable_directory = executable
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| AppError::infrastructure("应用安装位置不可用"))?;
        let has_macos_bundle_layout = executable_directory
            .file_name()
            .is_some_and(|name| name == "MacOS")
            && executable_directory
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "Contents");
        if has_macos_bundle_layout {
            return executable_directory
                .parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .ok_or_else(|| AppError::infrastructure("应用安装位置不可用"));
        }
    }

    executable
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| AppError::infrastructure("应用安装位置不可用"))
}

/// Use SemVer to truncate long notes at the boundary, thereby limiting the length of text that can be displayed in GPUI cards.
fn bounded_notes(notes: Option<String>) -> Option<String> {
    notes.and_then(|mut value| {
        if value.is_empty() {
            return None;
        }
        const MAX_NOTES_BYTES: usize = 16 * 1024;
        if value.len() > MAX_NOTES_BYTES {
            let mut end = MAX_NOTES_BYTES;
            while !value.is_char_boundary(end) {
                end -= 1;
            }
            value.truncate(end);
        }
        Some(value)
    })
}

/// The synchronization check for update tasks responds with a cancel message before and after network operations, preventing canceled checks from continuing to create candidates.
fn ensure_not_cancelled(cancellation: &CancellationToken) -> AppResult<()> {
    if cancellation.is_cancelled() {
        Err(AppError::cancelled("检查更新已取消"))
    } else {
        Ok(())
    }
}

/// Both the metadata endpoint and the redirection process must use HTTPS without credentials, ensuring that transmission protection is provided beyond just signature verification.
fn is_safe_https_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

/// Metadata and redirection targets only support HTTPS without credentials. Local testing with a CA only affects the certificate trust chain.
fn is_safe_metadata_url(url: &Url) -> bool {
    is_safe_https_url(url)
}

#[cfg(test)]
#[path = "../../tests/support/updater_metadata_unit.rs"]
mod tests;
