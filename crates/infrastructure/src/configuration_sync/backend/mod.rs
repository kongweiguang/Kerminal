//! 零服务端同步存储后端统一抽象：仅需 5 个原子对象操作原语。
//!
//! 任何提供按相对键读写字节与乐观并发条件写（ETag）的存储介质均可作为后端，
//! 彻底解耦同步合并逻辑与底层传输协议。
//!
//! @author kongweiguang

pub(crate) mod folder;
pub(crate) mod s3;
pub(crate) mod webdav;

use std::time::Duration;

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    configuration_sync::{SyncBackendConfig, SyncBackendCredentials},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::secrets::StoredSyncSecrets;

/// 单次网络请求的统一超时预算，避免网络黑洞永久挂死同步单飞门禁。
pub(crate) const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 写权限探测临时对象的清理超时预算，避免请求取消或远端异常时再额外阻塞 30 秒。
const WRITE_PROBE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

/// 从远端读取到的对象字节及可选版本标签（ETag 或 SHA-256）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RemoteObject {
    pub bytes: Vec<u8>,
    pub etag: Option<String>,
}

/// 乐观并发条件写预期。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PutPrecondition<'a> {
    /// 不附带条件（用于不可变内容寻址 Blob 或强制覆盖）。
    Unconditional,
    /// 仅当对象尚不存在时允许写入（用于首次初始化 `key-envelope.json` 或 `manifest.enc`）。
    IfNoneMatch,
    /// 仅当远端当前 ETag 匹配预期值时允许写入（用于无锁更新 `manifest.enc`）。
    IfMatch(&'a str),
}

/// 写入回执：将并发冲突（412 Precondition Failed）与真实错误分开，供引擎自动重合并重试。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PutOutcome {
    Written { etag: Option<String> },
    PreconditionFailed,
}

/// 同步存储后端最小原语端口；所有实现必须拒绝路径穿越并遵循 `CancellationToken`。
#[async_trait]
pub(crate) trait SyncBackend: Send + Sync {
    /// 检查连通性、凭据与路径有效性；不得创建 `blobs/` 子目录或修改任何远端业务对象。
    async fn probe(&self, cancellation: CancellationToken) -> AppResult<()>;

    /// 验证实际写权限；不创建 `blobs/` 业务子目录，也不残留临时探测对象。
    ///
    /// 默认按扁平对象存储处理，直接执行临时对象写删；需要预先确保基础目录存在的
    /// 后端（如 WebDAV、Folder）自行覆写本方法。
    async fn verify_write_access(&self, cancellation: CancellationToken) -> AppResult<()> {
        verify_object_write_access(self, cancellation).await
    }

    /// 仅在真实启用同步（`setup_and_enable`）时调用，用于创建含 `blobs/` 的完整目录结构。
    async fn ensure_namespace(&self, cancellation: CancellationToken) -> AppResult<()>;

    /// 读取相对键对象；不存在返回 `Ok(None)`。
    async fn get(
        &self,
        key: &str,
        cancellation: CancellationToken,
    ) -> AppResult<Option<RemoteObject>>;

    /// 写入相对键对象；支持条件写乐观并发控制。
    async fn put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        precondition: PutPrecondition<'_>,
        cancellation: CancellationToken,
    ) -> AppResult<PutOutcome>;

    /// 幂等删除相对键对象；对象已不存在视为成功。
    async fn delete(&self, key: &str, cancellation: CancellationToken) -> AppResult<()>;
}

/// 写入并按需清理无前导点临时对象以核实远端写权限。
///
/// 不调用 `ensure_namespace`，避免连通性测试提前创建 `blobs/` 业务子目录；
/// 仅在写入已落盘或结果不确定（超时/取消/`OutcomeUnknown`）时才在独立短超时内尝试清理，
/// 避免对 401/403 等明确拒绝写入的响应发出多余 `DELETE` 或在取消后再次长时间阻塞。
pub(super) async fn verify_object_write_access<B: SyncBackend + ?Sized>(
    backend: &B,
    cancellation: CancellationToken,
) -> AppResult<()> {
    let key = format!("kerminal-write-probe-{}.tmp", Uuid::new_v4());
    let written = backend
        .put(
            &key,
            b"kerminal".to_vec(),
            PutPrecondition::Unconditional,
            cancellation,
        )
        .await;
    let should_cleanup = matches!(&written, Ok(PutOutcome::Written { .. }))
        || matches!(
            &written,
            Err(error)
                if matches!(
                    error.public_code(),
                    PublicErrorCode::OutcomeUnknown
                        | PublicErrorCode::Cancelled
                        | PublicErrorCode::Timeout
                )
        );
    if should_cleanup {
        let _ = tokio::time::timeout(
            WRITE_PROBE_CLEANUP_TIMEOUT,
            backend.delete(&key, CancellationToken::new()),
        )
        .await;
    }
    match written? {
        PutOutcome::Written { .. } => Ok(()),
        PutOutcome::PreconditionFailed => Err(AppError::infrastructure("远端拒绝写入连接测试对象")),
    }
}

/// 校验并规范化远端对象相对键，阻止绝对路径、反斜杠或 `..` 路径穿越。
pub(crate) fn validate_object_key(key: &str) -> AppResult<Vec<&str>> {
    let trimmed = key.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(AppError::invalid("远端同步对象路径无效"));
    }
    let segments: Vec<&str> = trimmed.split('/').collect();
    if segments
        .iter()
        .any(|segment| segment.is_empty() || *segment == "." || *segment == "..")
    {
        return Err(AppError::invalid("远端同步对象路径包含非法段"));
    }
    Ok(segments)
}

/// 合并请求中显式提供的新凭据与本机已保存凭据，构造对应的运行时 `SyncBackend`。
///
/// @author kongweiguang
pub(crate) fn build_backend(
    config: &SyncBackendConfig,
    override_credentials: Option<&SyncBackendCredentials>,
    stored_secrets: Option<&StoredSyncSecrets>,
) -> AppResult<Box<dyn SyncBackend>> {
    match config {
        SyncBackendConfig::Folder(folder_cfg) => Ok(Box::new(folder::FolderBackend::new(
            &folder_cfg.directory_path,
        )?)),
        SyncBackendConfig::WebDav(dav_cfg) => {
            let password = match override_credentials {
                Some(SyncBackendCredentials::WebDav {
                    password: Some(pwd),
                }) => pwd.clone(),
                _ => stored_secrets
                    .and_then(|s| s.webdav_password.clone())
                    .ok_or_else(|| AppError::invalid("请输入 WebDAV 密码或应用专用密码"))?,
            };
            Ok(Box::new(webdav::WebDavBackend::new(
                dav_cfg.clone(),
                password,
            )?))
        }
        SyncBackendConfig::S3(s3_cfg) => {
            let secret_key = match override_credentials {
                Some(SyncBackendCredentials::S3 {
                    secret_access_key: Some(secret),
                }) => secret.clone(),
                _ => stored_secrets
                    .and_then(|s| s.s3_secret_access_key.clone())
                    .ok_or_else(|| AppError::invalid("请输入 S3 Secret Access Key"))?,
            };
            Ok(Box::new(s3::S3Backend::new(s3_cfg.clone(), secret_key)?))
        }
    }
}

/// 在异步网络调用上统一叠加取消信号，取消时立即中止等待并返回 `AppError::cancelled`。
pub(crate) async fn run_cancellable<T, F>(
    cancellation: &CancellationToken,
    future: F,
) -> AppResult<T>
where
    F: std::future::Future<Output = AppResult<T>>,
{
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(AppError::cancelled("已取消同步网络操作")),
        result = future => result,
    }
}
