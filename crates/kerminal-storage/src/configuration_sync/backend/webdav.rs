//! A simple WebDAV synchronization backend based on `reqwest` (compatible with NutzCloud, QNAP/FlyBird NAS, NextCloud, etc.).
//!
//! It relies solely on standard HTTP/WebDAV primitives (`PROPFIND/HEAD`, `MKCOL`, `GET`, `PUT`,
//! `DELETE`). This eliminates the need for complex XML parsing or directory enumeration processes.
//! Additionally, `If-Match`/`If-None-Match` are used to ensure concurrent write protection.
//!
//! @author kongweiguang

use async_trait::async_trait;
use kerminal_application::{AppError, AppResult, configuration_sync::WebDavBackendConfig};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use reqwest::{
    Client, Method, StatusCode,
    header::{ETAG, HeaderValue, IF_MATCH, IF_NONE_MATCH},
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use super::{
    HTTP_CONNECT_TIMEOUT, HTTP_REQUEST_TIMEOUT, PutOutcome, PutPrecondition, RemoteObject,
    SyncBackend, run_cancellable, validate_object_key, verify_object_write_access,
};

/// URL path segment encoding character set (includes all characters except those marked as reserved in RFC 3986).
const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'/')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'<')
    .add(b'>');

/// It is a WebDAV-based object storage client. The authentication password is stored in a zeroized string.
pub(crate) struct WebDavBackend {
    client: Client,
    endpoint_url: String,
    remote_prefix_segments: Vec<String>,
    username: String,
    password: Zeroizing<String>,
}

impl WebDavBackend {
    /// Build a reusable HTTPS/HTTP client, with connection and request timeout protection enabled by default.
    pub(crate) fn new(config: WebDavBackendConfig, password: Zeroizing<String>) -> AppResult<Self> {
        crate::ensure_rustls_ring_provider();
        let client = Client::builder()
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .timeout(HTTP_REQUEST_TIMEOUT)
            .build()
            .map_err(|source| {
                AppError::infrastructure_with_source("初始化 WebDAV 客户端失败", source)
            })?;
        let remote_prefix_segments = config
            .remote_path
            .split('/')
            .filter(|segment| !segment.is_empty())
            .map(str::to_owned)
            .collect();
        Ok(Self {
            client,
            endpoint_url: config.endpoint_url.trim_end_matches('/').to_owned(),
            remote_prefix_segments,
            username: config.username,
            password,
        })
    }

    /// Construct the complete URL corresponding to the specified relative path segment.
    fn build_url(&self, extra_segments: &[&str]) -> String {
        let mut url = self.endpoint_url.clone();
        for segment in &self.remote_prefix_segments {
            url.push('/');
            url.push_str(&utf8_percent_encode(segment, PATH_SEGMENT_ENCODE_SET).to_string());
        }
        for segment in extra_segments {
            url.push('/');
            url.push_str(&utf8_percent_encode(segment, PATH_SEGMENT_ENCODE_SET).to_string());
        }
        url
    }

    /// Execute `MKCOL` at the hierarchical level. This method is compatible with WebDAV servers that do not support recursive directory creation (such as NutzCloud/Nextcloud).
    async fn ensure_collection(&self, extra_segments: &[&str]) -> AppResult<()> {
        let mut current = self.endpoint_url.clone();
        for segment in self
            .remote_prefix_segments
            .iter()
            .map(String::as_str)
            .chain(extra_segments.iter().copied())
        {
            current.push('/');
            current.push_str(&utf8_percent_encode(segment, PATH_SEGMENT_ENCODE_SET).to_string());
            let collection_url = format!("{current}/");
            let method = Method::from_bytes(b"MKCOL")
                .map_err(|_| AppError::infrastructure("构造 WebDAV MKCOL 方法失败"))?;
            let response = self
                .client
                .request(method, &collection_url)
                .basic_auth(&self.username, Some(self.password.as_str()))
                .send()
                .await
                .map_err(|source| map_network_error("创建 WebDAV 目录失败", source))?;
            match response.status() {
                // 201 Created successfully. Errors like 405/301/409/200 indicate that the directory already exists in various WebDAV implementations, such as Nutanix Cloud Storage and QNAP.
                StatusCode::CREATED
                | StatusCode::OK
                | StatusCode::NO_CONTENT
                | StatusCode::METHOD_NOT_ALLOWED
                | StatusCode::MOVED_PERMANENTLY
                | StatusCode::CONFLICT => {}
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    return Err(AppError::invalid("WebDAV 认证失败或无目录写入权限"));
                }
                status => {
                    return Err(AppError::infrastructure(map_http_status_message(
                        "创建 WebDAV 目录失败",
                        status,
                    )));
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl SyncBackend for WebDavBackend {
    async fn probe(&self, cancellation: CancellationToken) -> AppResult<()> {
        run_cancellable(&cancellation, async {
            let propfind = Method::from_bytes(b"PROPFIND")
                .map_err(|_| AppError::infrastructure("构造 WebDAV PROPFIND 方法失败"))?;
            let target = self.build_url(&[]);
            let response = self
                .client
                .request(propfind, &target)
                .basic_auth(&self.username, Some(self.password.as_str()))
                .header("Depth", "0")
                .send()
                .await
                .map_err(|source| map_network_error("连接 WebDAV 服务器失败", source))?;
            match response.status() {
                StatusCode::OK | StatusCode::MULTI_STATUS | StatusCode::NO_CONTENT => Ok(()),
                StatusCode::NOT_FOUND => {
                    // The remote synchronization sub-directory has not been created yet. It is still in the normal state of a new space. Please try detecting the root endpoint again to confirm that the authentication is valid.
                    let root_resp = self
                        .client
                        .request(
                            Method::from_bytes(b"PROPFIND").unwrap_or(Method::HEAD),
                            &self.endpoint_url,
                        )
                        .basic_auth(&self.username, Some(self.password.as_str()))
                        .header("Depth", "0")
                        .send()
                        .await
                        .map_err(|source| map_network_error("连接 WebDAV 根地址失败", source))?;
                    if root_resp.status() == StatusCode::UNAUTHORIZED
                        || root_resp.status() == StatusCode::FORBIDDEN
                    {
                        return Err(AppError::invalid("WebDAV 用户名或密码不正确"));
                    }
                    if root_resp.status().is_success()
                        || root_resp.status() == StatusCode::MULTI_STATUS
                    {
                        Ok(())
                    } else {
                        Err(AppError::infrastructure(map_http_status_message(
                            "WebDAV 端点响应异常",
                            root_resp.status(),
                        )))
                    }
                }
                StatusCode::METHOD_NOT_ALLOWED => {
                    // Some lightweight WebDAV implementations do not allow the execution of PROPFIND operations on directories. Instead, they use OPTIONS requests to verify connectivity and perform authentication.
                    let opt_resp = self
                        .client
                        .request(Method::OPTIONS, &self.endpoint_url)
                        .basic_auth(&self.username, Some(self.password.as_str()))
                        .send()
                        .await
                        .map_err(|source| map_network_error("连接 WebDAV 服务器失败", source))?;
                    if opt_resp.status() == StatusCode::UNAUTHORIZED
                        || opt_resp.status() == StatusCode::FORBIDDEN
                    {
                        Err(AppError::invalid("WebDAV 用户名或密码不正确，或无访问权限"))
                    } else if opt_resp.status().is_success() {
                        Ok(())
                    } else {
                        Err(AppError::infrastructure(map_http_status_message(
                            "WebDAV 连接测试失败",
                            opt_resp.status(),
                        )))
                    }
                }
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    Err(AppError::invalid("WebDAV 用户名或密码不正确，或无访问权限"))
                }
                status => Err(AppError::infrastructure(map_http_status_message(
                    "WebDAV 连接测试失败",
                    status,
                ))),
            }
        })
        .await
    }

    /// Only the `remote_path` base collection is created as needed. The `blobs/` collection is not created. Subsequently, a probe for writing or deleting temporary objects without a leading dot is performed.
    async fn verify_write_access(&self, cancellation: CancellationToken) -> AppResult<()> {
        run_cancellable(&cancellation, self.ensure_collection(&[])).await?;
        verify_object_write_access(self, cancellation).await
    }

    async fn ensure_namespace(&self, cancellation: CancellationToken) -> AppResult<()> {
        run_cancellable(&cancellation, async {
            self.ensure_collection(&[]).await?;
            self.ensure_collection(&["blobs"]).await
        })
        .await
    }

    async fn get(
        &self,
        key: &str,
        cancellation: CancellationToken,
    ) -> AppResult<Option<RemoteObject>> {
        let segments = validate_object_key(key)?;
        let url = self.build_url(&segments);
        run_cancellable(&cancellation, async {
            let response = self
                .client
                .get(&url)
                .basic_auth(&self.username, Some(self.password.as_str()))
                .send()
                .await
                .map_err(|source| map_network_error("读取 WebDAV 同步对象失败", source))?;
            match response.status() {
                StatusCode::OK => {
                    let etag = extract_etag(response.headers());
                    let bytes = response
                        .bytes()
                        .await
                        .map_err(|source| map_network_error("下载 WebDAV 对象正文失败", source))?
                        .to_vec();
                    Ok(Some(RemoteObject { bytes, etag }))
                }
                StatusCode::NOT_FOUND => Ok(None),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    Err(AppError::invalid("WebDAV 认证已失效或无读取权限"))
                }
                status => Err(AppError::infrastructure(map_http_status_message(
                    "读取 WebDAV 对象失败",
                    status,
                ))),
            }
        })
        .await
    }

    async fn put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        precondition: PutPrecondition<'_>,
        cancellation: CancellationToken,
    ) -> AppResult<PutOutcome> {
        let segments = validate_object_key(key)?;
        let url = self.build_url(&segments);
        let precondition_header = match precondition {
            PutPrecondition::Unconditional => None,
            PutPrecondition::IfNoneMatch => Some((IF_NONE_MATCH, HeaderValue::from_static("*"))),
            PutPrecondition::IfMatch(tag) => {
                let value = HeaderValue::from_str(tag)
                    .map_err(|_| AppError::invalid("无效的 ETag 条件头"))?;
                Some((IF_MATCH, value))
            }
        };
        run_cancellable(&cancellation, async {
            let mut request = self
                .client
                .put(&url)
                .basic_auth(&self.username, Some(self.password.as_str()))
                .header("Content-Type", "application/octet-stream")
                .body(bytes);
            if let Some((name, value)) = precondition_header {
                request = request.header(name, value);
            }
            let response = request
                .send()
                .await
                .map_err(|source| map_write_network_error("上传 WebDAV 对象失败", source))?;
            match response.status() {
                StatusCode::OK | StatusCode::CREATED | StatusCode::NO_CONTENT => {
                    Ok(PutOutcome::Written {
                        etag: extract_etag(response.headers()),
                    })
                }
                StatusCode::PRECONDITION_FAILED => Ok(PutOutcome::PreconditionFailed),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    Err(AppError::invalid("WebDAV 认证失败或无写入权限"))
                }
                status => Err(AppError::infrastructure(map_http_status_message(
                    "上传 WebDAV 对象失败",
                    status,
                ))),
            }
        })
        .await
    }

    async fn delete(&self, key: &str, cancellation: CancellationToken) -> AppResult<()> {
        let segments = validate_object_key(key)?;
        let url = self.build_url(&segments);
        run_cancellable(&cancellation, async {
            let response = self
                .client
                .delete(&url)
                .basic_auth(&self.username, Some(self.password.as_str()))
                .send()
                .await
                .map_err(|source| map_network_error("删除 WebDAV 过期对象失败", source))?;
            match response.status() {
                StatusCode::OK | StatusCode::NO_CONTENT | StatusCode::NOT_FOUND => Ok(()),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    Err(AppError::invalid("WebDAV 无删除权限"))
                }
                status => Err(AppError::infrastructure(map_http_status_message(
                    "删除 WebDAV 对象失败",
                    status,
                ))),
            }
        })
        .await
    }
}

fn extract_etag(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn map_network_error(message: &'static str, source: reqwest::Error) -> AppError {
    if source.is_timeout() {
        AppError::timeout(message)
    } else {
        AppError::infrastructure_with_source(message, source)
    }
}

/// When the write request times out or is interrupted midway, the server may have already submitted the data. In such cases, `OutcomeUnknown` will be returned to prevent blind replay of the data.
fn map_write_network_error(message: &'static str, source: reqwest::Error) -> AppError {
    if source.is_timeout() || source.is_body() || source.is_decode() {
        AppError::outcome_unknown_with_source(message, source)
    } else {
        AppError::infrastructure_with_source(message, source)
    }
}

fn map_http_status_message(prefix: &'static str, status: StatusCode) -> &'static str {
    match status {
        StatusCode::TOO_MANY_REQUESTS => "远端同步服务请求过于频繁，请稍后重试",
        StatusCode::INSUFFICIENT_STORAGE => "远端存储空间不足，无法继续同步",
        StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT => {
            "远端同步服务暂时不可用，请稍后重试"
        }
        _ => prefix,
    }
}
