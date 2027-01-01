//! Single-hop SSH authentication flow: unified absolute budget, cancellation gating, credential resolution, and RSA SHA-2 signature algorithm negotiation.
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

/// Runs authentication sub-steps under a single absolute deadline and cancellation token, preventing side effects from escaping the budget when pre-checks are missing.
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
    // When expired or cancelled the future must not be polled even once, otherwise lock/network side effects could escape the budget.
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

/// Uniformly resolves credential references within the authentication deadline, consolidating the Password/PrivateKey/Passphrase boilerplate duplicated in three places.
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

/// Acquires the session handle lock within the authentication budget; lock waiting is likewise cancellable and never blocks indefinitely.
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

/// Converts server-advertised method names into a redacted diagnostic list; an empty list stays empty and does not imply that no authentication is supported.
fn auth_failure_methods(remaining_methods: &russh::MethodSet) -> Vec<String> {
    remaining_methods.iter().map(String::from).collect()
}

/// Uniformly maps russh authentication results to success or a stable authentication failure error carrying redacted diagnostics.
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

/// Resolves credentials only once after the host key is trusted, completing authentication for the current route hop under the same absolute deadline.
///
/// Explicit no-authentication sends `none` first; only when the server requires no extra authentication and explicitly advertises `password`
/// is a single empty password sent within the same budget. The local SSH Agent is never read.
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
                    // Blocking parsing cannot be preempted mid-way, but input is bounded by MAX_PRIVATE_KEY_BYTES, secrets sit in Zeroizing,
                    // and cancellation is checked before task start and completion, so queued tasks neither keep parsing nor hold cancelled results.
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
            // RSA servers often advertise rsa-sha2-* while rejecting legacy ssh-rsa; the hash must be chosen per the current peer's
            // server-sig-algs, otherwise the same id_rsa works in OpenSSH but fails authentication here.
            // Negotiation and signing share one authentication timeout, so waiting for extension info does not consume a second full budget.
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

/// Tries identities one by one through the system SSH agent; an unavailable authentication provider maps to a stable authentication error, preserving redacted diagnostic sources.
/// Private keys never leave the agent; on Windows the OpenSSH named pipe is preferred.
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

/// Tries agent identities one by one. RSA identities choose SHA-2 per the current peer's advertised server-sig-algs, while non-RSA
/// identities keep passing `None`; negotiation results are cached per peer, avoiding repeated extension-info waits for each identity.
/// Stops immediately on partial_success or when the server no longer advertises publickey, avoiding pointless polling of other identities.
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
    // The outer None means not yet queried; Some(None) means the server explicitly did not advertise SHA-2, so the legacy signature is kept.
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
                // Negotiation for RSA identities shares the same absolute authentication budget as this signing operation.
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
        // Only RSA identity results are cached; a non-RSA None does not overwrite the "not yet queried" state.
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

/// Queries the current peer's RSA signature algorithm. Returns `None` when the server does not support the extension or did not advertise SHA-2,
/// keeping russh's original legacy ssh-rsa signature for compatibility with old servers; after authentication is rejected there is no silent downgrade retry,
/// so a real authorization failure is never disguised as an algorithm fallback. Callers place this call inside the existing authentication timeout and
/// cancellation scope, so no extra timeout is layered here; russh waits at most 1 second internally for extension info.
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

/// Converts authentication-provider unavailability into a stable authentication classification; underlying causes remain only in the controlled diagnostic chain.
///
/// @author kongweiguang
pub(super) fn unavailable_ssh_agent(
    error: impl std::error::Error + Send + Sync + 'static,
) -> AppError {
    AppError::authentication_failed().with_source(error)
}
