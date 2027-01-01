//! A simple, lightweight S3-compatible synchronization backend, based on `reqwest` + pure Rust-based AWS Signature V4 technology.
//!
//! It is compatible with Cloudflare R2, AWS S3, Alibaba Cloud OSS, Tencent Cloud COS, Backblaze B2,
//! and self-built MinIO storage systems. It utilizes only the three standard object interfaces:
//! `HEAD`/`GET`/`PUT`/`DELETE`. No dependencies on third-party cloud vendor SDKs are required.
//!
//! @author kongweiguang

use async_trait::async_trait;
use chrono::Utc;
use hmac::{Hmac, KeyInit, Mac};
use kerminal_application::{AppError, AppResult, configuration_sync::S3BackendConfig};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{
    Client, Method, StatusCode,
    header::{ETAG, HeaderMap, HeaderName, HeaderValue},
};
use sha2::Sha256;
use tokio_util::sync::CancellationToken;
use url::Url;
use zeroize::Zeroizing;

use crate::configuration_sync::crypto::sha256_hex;

use super::{
    HTTP_CONNECT_TIMEOUT, HTTP_REQUEST_TIMEOUT, PutOutcome, PutPrecondition, RemoteObject,
    SyncBackend, run_cancellable, validate_object_key,
};

type HmacSha256 = Hmac<Sha256>;

/// AWS SigV4 URI encoding rules: Only `A-Z a-z 0-9 - _ . ~` should be retained.
const AWS_URI_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// A minimalistic S3-compatible object storage client.
pub(crate) struct S3Backend {
    client: Client,
    config: S3BackendConfig,
    secret_access_key: Zeroizing<String>,
}

impl S3Backend {
    /// Created an S3 client. Verified that the endpoint URL is valid and contains a proper hostname.
    pub(crate) fn new(
        config: S3BackendConfig,
        secret_access_key: Zeroizing<String>,
    ) -> AppResult<Self> {
        let parsed = Url::parse(&config.endpoint_url)
            .map_err(|_| AppError::invalid("S3 Endpoint 地址格式无效"))?;
        if parsed.host_str().is_none() {
            return Err(AppError::invalid("S3 Endpoint 缺少主机名"));
        }
        crate::ensure_rustls_ring_provider();
        let client = Client::builder()
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .timeout(HTTP_REQUEST_TIMEOUT)
            .build()
            .map_err(|source| {
                AppError::infrastructure_with_source("初始化 S3 客户端失败", source)
            })?;
        Ok(Self {
            client,
            config,
            secret_access_key,
        })
    }

    /// Builds `(full URL, Host header, Canonical URI)` for the target object or bucket according to `force_path_style`.
    fn build_target(
        &self,
        object_segments: Option<&[&str]>,
    ) -> AppResult<(String, String, String)> {
        let parsed = Url::parse(&self.config.endpoint_url)
            .map_err(|_| AppError::invalid("S3 Endpoint 地址格式无效"))?;
        let scheme = parsed.scheme();
        let base_host = parsed
            .host_str()
            .ok_or_else(|| AppError::invalid("S3 Endpoint 缺少主机名"))?;
        let port_suffix = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
        let base_path_segments: Vec<&str> = parsed
            .path()
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect();

        let mut uri_segments: Vec<String> = base_path_segments
            .into_iter()
            .map(aws_encode_segment)
            .collect();
        let host_header = if self.config.force_path_style {
            uri_segments.push(aws_encode_segment(&self.config.bucket));
            format!("{base_host}{port_suffix}")
        } else {
            format!("{}.{base_host}{port_suffix}", self.config.bucket)
        };

        if let Some(segments) = object_segments {
            for prefix_seg in self
                .config
                .prefix
                .split('/')
                .filter(|segment| !segment.is_empty())
            {
                uri_segments.push(aws_encode_segment(prefix_seg));
            }
            for seg in segments {
                uri_segments.push(aws_encode_segment(seg));
            }
        }

        let canonical_uri = if uri_segments.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", uri_segments.join("/"))
        };
        let url = format!("{scheme}://{host_header}{canonical_uri}");
        Ok((url, host_header, canonical_uri))
    }

    /// Use the standard AWS Signature V4 method to generate a signature header for each S3 request, and send it along with the request.
    async fn send_signed(
        &self,
        method: Method,
        object_segments: Option<&[&str]>,
        body: Vec<u8>,
        extra_headers: Vec<(&'static str, String)>,
        error_context: &'static str,
        is_write: bool,
    ) -> AppResult<reqwest::Response> {
        let (url, host_header, canonical_uri) = self.build_target(object_segments)?;
        let now = Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();
        let payload_hash = sha256_hex(&body);

        let mut canonical_headers: Vec<(String, String)> = vec![
            ("host".to_owned(), host_header.clone()),
            ("x-amz-content-sha256".to_owned(), payload_hash.clone()),
            ("x-amz-date".to_owned(), amz_date.clone()),
        ];
        for (name, value) in &extra_headers {
            canonical_headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
        }
        canonical_headers.sort_by(|a, b| a.0.cmp(&b.0));

        let canonical_headers_str: String = canonical_headers
            .iter()
            .map(|(k, v)| format!("{k}:{v}\n"))
            .collect();
        let signed_headers: String = canonical_headers
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>()
            .join(";");

        let canonical_request = format!(
            "{}\n{}\n\n{}\n{}\n{}",
            method.as_str(),
            canonical_uri,
            canonical_headers_str,
            signed_headers,
            payload_hash
        );
        let credential_scope = format!("{date_stamp}/{}/s3/aws4_request", self.config.region);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
            sha256_hex(canonical_request.as_bytes())
        );

        let signature = compute_sigv4_signature(
            self.secret_access_key.as_str(),
            &date_stamp,
            &self.config.region,
            &string_to_sign,
        );
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
            self.config.access_key_id
        );

        let mut headers = HeaderMap::new();
        if let Ok(val) = HeaderValue::from_str(&amz_date) {
            headers.insert(HeaderName::from_static("x-amz-date"), val);
        }
        if let Ok(val) = HeaderValue::from_str(&payload_hash) {
            headers.insert(HeaderName::from_static("x-amz-content-sha256"), val);
        }
        if let Ok(val) = HeaderValue::from_str(&authorization) {
            headers.insert(reqwest::header::AUTHORIZATION, val);
        }
        for (name, value) in extra_headers {
            if let (Ok(hname), Ok(hval)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(&value),
            ) {
                headers.insert(hname, hval);
            }
        }

        let mut req = self.client.request(method, &url).headers(headers);
        if !body.is_empty() {
            req = req.body(body);
        }
        req.send().await.map_err(|source| {
            if is_write {
                map_s3_write_error(error_context, source)
            } else {
                map_s3_network_error(error_context, source)
            }
        })
    }
}

#[async_trait]
impl SyncBackend for S3Backend {
    async fn probe(&self, cancellation: CancellationToken) -> AppResult<()> {
        run_cancellable(&cancellation, async {
            let response = self
                .send_signed(
                    Method::HEAD,
                    None,
                    Vec::new(),
                    Vec::new(),
                    "连接 S3 存储失败",
                    false,
                )
                .await?;
            match response.status() {
                StatusCode::OK | StatusCode::NO_CONTENT => Ok(()),
                StatusCode::MOVED_PERMANENTLY | StatusCode::TEMPORARY_REDIRECT => Err(
                    AppError::invalid("S3 Region、Endpoint 或路径风格配置与目标 Bucket 不匹配"),
                ),
                StatusCode::NOT_FOUND => Err(AppError::invalid("指定的 S3 Bucket 不存在")),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(AppError::invalid(
                    "S3 Access Key 或 Secret Key 无效，或无 Bucket 权限（阿里云 OSS 请关闭路径风格访问）",
                )),
                _ => Err(AppError::infrastructure("S3 存储连接测试失败")),
            }
        })
        .await
    }

    async fn ensure_namespace(&self, _cancellation: CancellationToken) -> AppResult<()> {
        // CSP uses a flat key space structure, eliminating the need to create explicit prefix directories.
        Ok(())
    }

    async fn get(
        &self,
        key: &str,
        cancellation: CancellationToken,
    ) -> AppResult<Option<RemoteObject>> {
        let segments = validate_object_key(key)?;
        run_cancellable(&cancellation, async {
            let response = self
                .send_signed(
                    Method::GET,
                    Some(&segments),
                    Vec::new(),
                    Vec::new(),
                    "读取 S3 同步对象失败",
                    false,
                )
                .await?;
            match response.status() {
                StatusCode::OK => {
                    let etag = response
                        .headers()
                        .get(ETAG)
                        .and_then(|v| v.to_str().ok())
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned);
                    let bytes = response
                        .bytes()
                        .await
                        .map_err(|source| map_s3_network_error("下载 S3 对象正文失败", source))?
                        .to_vec();
                    Ok(Some(RemoteObject { bytes, etag }))
                }
                StatusCode::NOT_FOUND => Ok(None),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    Err(AppError::invalid("S3 凭据无效或无读取权限"))
                }
                _ => Err(AppError::infrastructure("读取 S3 同步对象失败")),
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
        let mut extra_headers = vec![("content-type", "application/octet-stream".to_owned())];
        match precondition {
            PutPrecondition::Unconditional => {}
            PutPrecondition::IfNoneMatch => {
                extra_headers.push(("if-none-match", "*".to_owned()));
            }
            PutPrecondition::IfMatch(tag) => {
                extra_headers.push(("if-match", tag.to_owned()));
            }
        }
        run_cancellable(&cancellation, async {
            let response = self
                .send_signed(
                    Method::PUT,
                    Some(&segments),
                    bytes,
                    extra_headers,
                    "上传 S3 同步对象失败",
                    true,
                )
                .await?;
            match response.status() {
                StatusCode::OK | StatusCode::CREATED | StatusCode::NO_CONTENT => {
                    let etag = response
                        .headers()
                        .get(ETAG)
                        .and_then(|v| v.to_str().ok())
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned);
                    Ok(PutOutcome::Written { etag })
                }
                StatusCode::PRECONDITION_FAILED | StatusCode::CONFLICT => {
                    Ok(PutOutcome::PreconditionFailed)
                }
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    Err(AppError::invalid("S3 凭据无效或无写入权限"))
                }
                _ => Err(AppError::infrastructure("上传 S3 同步对象失败")),
            }
        })
        .await
    }

    async fn delete(&self, key: &str, cancellation: CancellationToken) -> AppResult<()> {
        let segments = validate_object_key(key)?;
        run_cancellable(&cancellation, async {
            let response = self
                .send_signed(
                    Method::DELETE,
                    Some(&segments),
                    Vec::new(),
                    Vec::new(),
                    "删除 S3 过期对象失败",
                    false,
                )
                .await?;
            match response.status() {
                StatusCode::OK | StatusCode::NO_CONTENT | StatusCode::NOT_FOUND => Ok(()),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    Err(AppError::invalid("S3 无对象删除权限"))
                }
                _ => Err(AppError::infrastructure("删除 S3 过期对象失败")),
            }
        })
        .await
    }
}

/// Derive the signature key based on Date/Region/Service/aws4_request in accordance with the AWS SigV4 specifications, and then output the hexadecimal representation of the signature.
pub(crate) fn compute_sigv4_signature(
    secret_key: &str,
    date_stamp: &str,
    region: &str,
    string_to_sign: &str,
) -> String {
    let k_date = hmac_sha256(
        format!("AWS4{secret_key}").as_bytes(),
        date_stamp.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let sig = hmac_sha256(&k_signing, string_to_sign.as_bytes());
    crate::configuration_sync::crypto::hex_encode(&sig)
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn aws_encode_segment(segment: &str) -> String {
    utf8_percent_encode(segment, AWS_URI_ENCODE_SET).to_string()
}

fn map_s3_network_error(message: &'static str, source: reqwest::Error) -> AppError {
    if source.is_timeout() {
        AppError::timeout(message)
    } else {
        AppError::infrastructure_with_source(message, source)
    }
}

fn map_s3_write_error(message: &'static str, source: reqwest::Error) -> AppError {
    if source.is_timeout() || source.is_body() || source.is_decode() {
        AppError::outcome_unknown_with_source(message, source)
    } else {
        AppError::infrastructure_with_source(message, source)
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/configuration_sync_s3.rs"]
mod tests;
