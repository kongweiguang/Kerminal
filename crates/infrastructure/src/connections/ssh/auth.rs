//! SSH 单跳认证流程：统一绝对预算、取消门禁、凭据解析与 RSA SHA-2 签名算法协商。
//!
//! @author kongweiguang

use std::{future::Future, sync::Arc};

use kerminal_application::{
    AppError, AppResult, AuthenticationFailureDetail, AuthenticationFailureReason,
    connections::{CredentialResolver, ResolvedCredential},
};
use kerminal_domain::connections::{CredentialRef, SshAuthentication};
use russh::{
    MethodKind,
    client::{AuthResult, Handle},
    keys::{
        HashAlg, PrivateKeyWithHashAlg,
        agent::client::{AgentClient, AgentStream},
    },
};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use super::{
    MAX_PRIVATE_KEY_BYTES, RusshHandler, RusshPeerSession, russh_error, validation::connect_timeout,
};

/// 在单一绝对截止时间和取消令牌下执行认证子步骤，避免预检缺失导致的副作用越界。
///
/// @author kongweiguang
pub(super) async fn run_auth_step<T, F>(
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
    cancel_message: &'static str,
    timeout_operation: &'static str,
    future: F,
) -> AppResult<T>
where
    F: Future<Output = AppResult<T>>,
{
    // 已过期或被取消时不能先轮询 future 一次，否则锁/网络副作用可能越过预算。
    if cancel.is_cancelled() {
        return Err(AppError::cancelled(cancel_message));
    }
    if tokio::time::Instant::now() >= deadline {
        return Err(AppError::timeout(timeout_operation));
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(AppError::cancelled(cancel_message)),
        result = tokio::time::timeout_at(deadline, future) => match result {
            Ok(result) => result,
            Err(_) => Err(AppError::timeout(timeout_operation)),
        },
    }
}

/// 统一在认证截止时间内解析凭据引用，收敛 Password/PrivateKey/Passphrase 三处重复样板。
///
/// @author kongweiguang
async fn resolve_credential_within(
    credentials: &dyn CredentialResolver,
    reference: &CredentialRef,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
) -> AppResult<ResolvedCredential> {
    run_auth_step(
        cancel,
        deadline,
        "SSH authentication cancelled",
        "SSH credential resolution",
        async { credentials.resolve(reference, cancel).await },
    )
    .await
}

/// 在认证预算内取得 session handle 锁，锁等待同样可取消且不会无限阻塞。
pub(super) async fn acquire_auth_handle<'a>(
    session: &'a Arc<RusshPeerSession>,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
) -> AppResult<tokio::sync::MutexGuard<'a, Handle<RusshHandler>>> {
    run_auth_step(
        cancel,
        deadline,
        "SSH authentication cancelled",
        "SSH authentication",
        async { Ok(session.handle.lock().await) },
    )
    .await
}

/// 把服务端公布的方法名转换为脱敏诊断列表；空列表保持为空，不推断不支持任何认证。
fn auth_failure_methods(remaining_methods: &russh::MethodSet) -> Vec<String> {
    remaining_methods.iter().map(String::from).collect()
}

/// 统一把 russh 认证结果映射为成功或带脱敏诊断的稳定认证失败错误。
fn finish_auth_result(
    result: AuthResult,
    rejected_reason: AuthenticationFailureReason,
) -> AppResult<()> {
    match result {
        AuthResult::Success => Ok(()),
        AuthResult::Failure {
            remaining_methods,
            partial_success,
        } => Err(AppError::authentication_failed_with_detail(
            AuthenticationFailureDetail::new(
                if partial_success {
                    AuthenticationFailureReason::AdditionalAuthenticationRequired
                } else {
                    rejected_reason
                },
                auth_failure_methods(&remaining_methods),
            ),
        )),
    }
}

/// 仅在密钥可信后解析一次凭据，并以同一绝对截止时间完成当前 route hop 的认证。
///
/// 显式无认证先发送 none；仅当服务器未要求额外认证且明确公布 password 时，
/// 才在同一预算内发送一次空密码，绝不读取本机 SSH Agent。
/// @author kongweiguang
pub(super) async fn authenticate_peer(
    session: &Arc<RusshPeerSession>,
    authentication: &SshAuthentication,
    credentials: &dyn CredentialResolver,
    cancel: &CancellationToken,
    timeout_ms: u64,
) -> AppResult<()> {
    let username = session.endpoint.username.clone();
    let deadline = tokio::time::Instant::now() + connect_timeout(timeout_ms);
    match authentication {
        SshAuthentication::NoAuth => {
            let mut handle = acquire_auth_handle(session, cancel, deadline).await?;
            let first = run_auth_step(
                cancel,
                deadline,
                "SSH authentication cancelled",
                "SSH authentication",
                async {
                    handle
                        .authenticate_none(username.clone())
                        .await
                        .map_err(|error| russh_error("SSH none authentication failed", error))
                },
            )
            .await?;
            let AuthResult::Failure {
                remaining_methods,
                partial_success,
            } = first
            else {
                return Ok(());
            };
            if partial_success {
                return Err(AppError::authentication_failed_with_detail(
                    AuthenticationFailureDetail::new(
                        AuthenticationFailureReason::AdditionalAuthenticationRequired,
                        auth_failure_methods(&remaining_methods),
                    ),
                ));
            }
            if !remaining_methods.contains(&MethodKind::Password) {
                return Err(AppError::authentication_failed_with_detail(
                    AuthenticationFailureDetail::new(
                        AuthenticationFailureReason::NoAuthRejected,
                        auth_failure_methods(&remaining_methods),
                    ),
                ));
            }
            let second = run_auth_step(
                cancel,
                deadline,
                "SSH authentication cancelled",
                "SSH authentication",
                async {
                    handle
                        .authenticate_password(username, String::new())
                        .await
                        .map_err(|error| {
                            russh_error("SSH empty-password authentication failed", error)
                        })
                },
            )
            .await?;
            finish_auth_result(second, AuthenticationFailureReason::NoAuthRejected)
        }
        SshAuthentication::Password { secret } => {
            let ResolvedCredential::Password(password) =
                resolve_credential_within(credentials, secret, cancel, deadline).await?
            else {
                return Err(AppError::invalid(
                    "SSH password credential has the wrong type",
                ));
            };
            let mut handle = acquire_auth_handle(session, cancel, deadline).await?;
            let result = run_auth_step(
                cancel,
                deadline,
                "SSH authentication cancelled",
                "SSH authentication",
                async {
                    handle
                        .authenticate_password(username, password.as_str().to_owned())
                        .await
                        .map_err(|error| russh_error("SSH password authentication failed", error))
                },
            )
            .await?;
            finish_auth_result(result, AuthenticationFailureReason::Rejected)
        }
        SshAuthentication::PrivateKey {
            path,
            secret,
            passphrase,
        } => {
            let key_bytes = match secret {
                Some(secret) => {
                    match resolve_credential_within(credentials, secret, cancel, deadline).await? {
                        ResolvedCredential::PrivateKey(bytes) => bytes,
                        _ => {
                            return Err(AppError::invalid(
                                "SSH private-key credential has the wrong type",
                            ));
                        }
                    }
                }
                None => {
                    let path = path
                        .as_ref()
                        .ok_or_else(|| AppError::invalid("SSH private-key source is missing"))?;
                    let bytes = run_auth_step(
                        cancel,
                        deadline,
                        "SSH private-key loading cancelled",
                        "SSH private-key loading",
                        async {
                            let file = tokio::fs::File::open(path).await.map_err(|error| {
                                AppError::infrastructure_with_source(
                                    "SSH private-key file could not be read",
                                    error,
                                )
                            })?;
                            let mut bytes = Vec::with_capacity(8192);
                            file.take((MAX_PRIVATE_KEY_BYTES + 1) as u64)
                                .read_to_end(&mut bytes)
                                .await
                                .map_err(|error| {
                                    AppError::infrastructure_with_source(
                                        "SSH private-key file could not be read",
                                        error,
                                    )
                                })?;
                            if bytes.len() > MAX_PRIVATE_KEY_BYTES {
                                return Err(AppError::invalid(
                                    "SSH private key exceeds the supported size",
                                ));
                            }
                            Ok(bytes)
                        },
                    )
                    .await?;
                    Zeroizing::new(bytes)
                }
            };
            let passphrase = if let Some(reference) = passphrase {
                match resolve_credential_within(credentials, reference, cancel, deadline).await? {
                    ResolvedCredential::KeyPassphrase(value) => Some(value),
                    _ => {
                        return Err(AppError::invalid(
                            "SSH key passphrase credential has the wrong type",
                        ));
                    }
                }
            } else {
                None
            };
            if key_bytes.len() > MAX_PRIVATE_KEY_BYTES {
                return Err(AppError::invalid(
                    "SSH private key exceeds the supported size",
                ));
            }
            let key = run_auth_step(
                cancel,
                deadline,
                "SSH private-key decoding cancelled",
                "SSH private-key decoding",
                async {
                    // 阻塞解析无法中途抢占，但输入已受 MAX_PRIVATE_KEY_BYTES 约束、秘密置于 Zeroizing，
                    // 且任务启动和完成前检查取消，避免排队任务继续解析或持有已取消结果。
                    let decode_cancel = cancel.clone();
                    let key_decode = tokio::task::spawn_blocking(move || {
                        if decode_cancel.is_cancelled() {
                            return Err(AppError::cancelled("SSH private-key decoding cancelled"));
                        }
                        let key_text = std::str::from_utf8(&key_bytes).map_err(|error| {
                            AppError::infrastructure_with_source(
                                "SSH private-key encoding is invalid",
                                error,
                            )
                        })?;
                        let key = russh::keys::decode_secret_key(
                            key_text,
                            passphrase.as_ref().map(|value| value.as_str()),
                        )
                        .map_err(|error| {
                            AppError::infrastructure_with_source(
                                "SSH private key could not be decoded",
                                error,
                            )
                        })?;
                        if decode_cancel.is_cancelled() {
                            return Err(AppError::cancelled("SSH private-key decoding cancelled"));
                        }
                        Ok(key)
                    });
                    match key_decode.await {
                        Ok(result) => result,
                        Err(error) => Err(AppError::infrastructure_with_source(
                            "SSH private-key worker failed",
                            error,
                        )),
                    }
                },
            )
            .await?;
            // RSA 服务器常同时公布 rsa-sha2-* 并拒绝旧 ssh-rsa；必须按当前 peer 的
            // server-sig-algs 选择哈希，否则同一 id_rsa 在 OpenSSH 可用而这里认证失败。
            // 协商与签名共用一次认证超时，避免扩展信息等待另占一份完整预算。
            let mut handle = acquire_auth_handle(session, cancel, deadline).await?;
            let result = run_auth_step(
                cancel,
                deadline,
                "SSH authentication cancelled",
                "SSH authentication",
                async {
                    let rsa_hash = if key.algorithm().is_rsa() {
                        negotiated_rsa_hash(&handle).await?
                    } else {
                        None
                    };
                    let key = PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash);
                    handle
                        .authenticate_publickey(username, key)
                        .await
                        .map_err(|error| russh_error("SSH public-key authentication failed", error))
                },
            )
            .await?;
            finish_auth_result(result, AuthenticationFailureReason::Rejected)
        }
        SshAuthentication::Agent => authenticate_agent(session, cancel, deadline).await,
    }
}

/// 使用系统 SSH agent 逐个尝试身份；不可用的认证提供方映射为稳定认证错误，保留脱敏诊断源。
/// 私钥不离开 agent，Windows 优先连接 OpenSSH named pipe。
///
/// @author kongweiguang
async fn authenticate_agent(
    session: &Arc<RusshPeerSession>,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
) -> AppResult<()> {
    #[cfg(windows)]
    let mut agent = run_auth_step(
        cancel,
        deadline,
        "SSH agent connection cancelled",
        "SSH agent connection",
        async {
            AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent")
                .await
                .map_err(unavailable_ssh_agent)
        },
    )
    .await?;
    #[cfg(unix)]
    let mut agent = run_auth_step(
        cancel,
        deadline,
        "SSH agent connection cancelled",
        "SSH agent connection",
        async {
            AgentClient::connect_env()
                .await
                .map_err(unavailable_ssh_agent)
        },
    )
    .await?;
    #[cfg(not(any(unix, windows)))]
    return Err(AppError::capability_not_supported(
        "SSH agent on this platform",
    ));

    #[cfg(any(unix, windows))]
    {
        authenticate_agent_identities_until(session, &mut agent, cancel, deadline).await
    }
}

/// 逐个尝试 agent 身份。RSA 身份按当前 peer 公布的 server-sig-algs 选择 SHA-2，非 RSA
/// 身份继续传 `None`；协商结果在同一 peer 内缓存，避免每个身份重复等待扩展信息。
/// partial_success 或服务端不再公布 publickey 时立即停止，避免无意义轮询其他身份。
///
/// @author kongweiguang
pub(super) async fn authenticate_agent_identities_until<S>(
    session: &Arc<RusshPeerSession>,
    agent: &mut AgentClient<S>,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
) -> AppResult<()>
where
    S: AgentStream + Send + Unpin,
{
    let identities = run_auth_step(
        cancel,
        deadline,
        "SSH agent identity request cancelled",
        "SSH agent identity request",
        async {
            agent
                .request_identities()
                .await
                .map_err(unavailable_ssh_agent)
        },
    )
    .await?;
    let mut handle = acquire_auth_handle(session, cancel, deadline).await?;
    // 外层 None 表示尚未查询；Some(None) 表示服务端明确未公布 SHA-2，应沿用旧签名。
    let mut rsa_hash: Option<Option<HashAlg>> = None;
    let mut last_methods = Vec::new();
    for identity in identities {
        let public_key = identity.public_key().into_owned();
        let is_rsa = public_key.algorithm().is_rsa();
        let cached_rsa_hash = rsa_hash;
        let (result, used_rsa_hash) = run_auth_step(
            cancel,
            deadline,
            "SSH agent authentication cancelled",
            "SSH agent authentication",
            async {
                // RSA 身份的协商与本次签名共用同一认证绝对预算。
                let hash_alg = if is_rsa {
                    match cached_rsa_hash {
                        Some(hash) => hash,
                        None => negotiated_rsa_hash(&handle).await?,
                    }
                } else {
                    None
                };
                let result = handle
                    .authenticate_publickey_with(
                        session.endpoint.username.clone(),
                        public_key,
                        hash_alg,
                        agent,
                    )
                    .await
                    .map_err(|error| {
                        AppError::infrastructure_with_source("SSH agent signing failed", error)
                    })?;
                Ok::<_, AppError>((result, hash_alg))
            },
        )
        .await?;
        // 只缓存 RSA 身份的结果；非 RSA 的 None 不覆盖“尚未查询”状态。
        if is_rsa {
            rsa_hash = Some(used_rsa_hash);
        }
        match result {
            AuthResult::Success => return Ok(()),
            AuthResult::Failure {
                remaining_methods,
                partial_success,
            } => {
                last_methods = auth_failure_methods(&remaining_methods);
                if partial_success {
                    return Err(AppError::authentication_failed_with_detail(
                        AuthenticationFailureDetail::new(
                            AuthenticationFailureReason::AdditionalAuthenticationRequired,
                            last_methods,
                        ),
                    ));
                }
                if !remaining_methods.contains(&MethodKind::PublicKey) {
                    return Err(AppError::authentication_failed_with_detail(
                        AuthenticationFailureDetail::new(
                            AuthenticationFailureReason::Rejected,
                            last_methods,
                        ),
                    ));
                }
            }
        }
    }
    Err(AppError::authentication_failed_with_detail(
        AuthenticationFailureDetail::new(AuthenticationFailureReason::Rejected, last_methods),
    ))
}

/// 查询当前 peer 的 RSA 签名算法。服务端未支持扩展或没有公布 SHA-2 时返回 `None`，
/// 沿用 russh 原有的旧 ssh-rsa 签名以保持老服务器兼容；认证被拒后不静默降级重试，
/// 避免把真实的授权失败掩盖成算法回退。调用方把本调用放在既有认证超时与取消范围内，
/// 因此这里不再单独叠加超时；russh 内部等待扩展信息最多 1 秒。
///
/// @author kongweiguang
pub(super) async fn negotiated_rsa_hash(
    handle: &Handle<RusshHandler>,
) -> AppResult<Option<HashAlg>> {
    handle
        .best_supported_rsa_hash()
        .await
        .map(|rsa_hash| rsa_hash.flatten())
        .map_err(|error| russh_error("SSH RSA signature negotiation failed", error))
}

/// 将认证提供方不可用转为稳定认证分类，底层原因仅留在受控的诊断链中。
///
/// @author kongweiguang
pub(super) fn unavailable_ssh_agent(
    error: impl std::error::Error + Send + Sync + 'static,
) -> AppError {
    AppError::authentication_failed().with_source(error)
}
