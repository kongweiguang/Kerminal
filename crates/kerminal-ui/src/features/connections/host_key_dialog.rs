//! 严格 SSH 主机密钥挑战的识别、确认与回读。连接续接由持有原握手的调用方负责。
//!
//! @author kongweiguang

use std::{cell::Cell, error::Error as _, rc::Rc};

use gpui_kit::{App, Window, component::WindowExt as _, div, prelude::*};
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::{ChangedHostKey, HostKeyStatus, KnownHostsRepository, UnknownHostKey},
};

/// 保留握手提供的端点与公钥，只有首次未知的密钥可以提交信任记录。
#[derive(Clone, Debug)]
pub(crate) enum HostKeyIssue {
    Unknown(UnknownHostKey),
    Changed(ChangedHostKey),
}

/// 取消优先于底层挑战，仅按错误来源的具体类型识别指纹问题，避免误弹确认框。
/// @author kongweiguang
pub(crate) fn host_key_issue_from_error(error: &AppError) -> Option<HostKeyIssue> {
    if error.public_code() == PublicErrorCode::Cancelled {
        return None;
    }
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(issue) = cause.downcast_ref::<UnknownHostKey>() {
            return Some(HostKeyIssue::Unknown(issue.clone()));
        }
        if let Some(issue) = cause.downcast_ref::<ChangedHostKey>() {
            return Some(HostKeyIssue::Changed(issue.clone()));
        }
        source = cause.source();
    }
    None
}

/// 写入成功或提交结果未知时都要对原端点和密钥严格回读，只有匹配才允许续接。
/// @author kongweiguang
pub(crate) async fn record_and_verify_unknown_host_key(
    known_hosts: &dyn KnownHostsRepository,
    issue: &UnknownHostKey,
) -> AppResult<()> {
    let write_error = match known_hosts
        .record_unknown(&issue.endpoint, &issue.identity)
        .await
    {
        Ok(()) => None,
        Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => Some(error),
        Err(error) => return Err(error),
    };
    match known_hosts
        .inspect_strict(&issue.endpoint, &issue.identity)
        .await
    {
        Ok(HostKeyStatus::Known) => Ok(()),
        Ok(HostKeyStatus::Unknown | HostKeyStatus::Changed { .. }) => {
            Err(write_error.unwrap_or_else(|| AppError::conflict("主机指纹回读不一致，连接未继续")))
        }
        Err(error) => Err(write_error.unwrap_or(error)),
    }
}

/// 变化指纹始终拒绝，不能复用首次未知密钥的信任动作。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HostKeyChallengeKind {
    Unknown,
    Changed,
}

/// 所有字段都来自同一次握手挑战，调用方需自行绑定连接和代次。
#[derive(Clone, Debug)]
pub(crate) struct HostKeyChallenge {
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    pub fingerprint_sha256: String,
    pub kind: HostKeyChallengeKind,
}

/// 仅表达用户选择；信任与继续连接必须等调用方实际写入并核对。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HostKeyDecision {
    TrustAndContinue,
    Cancel,
}

/// 使用 Kit 顶层模态并将关闭归一为取消，避免 Escape 留下悬挂的握手请求。
/// @author kongweiguang
pub(crate) fn open_host_key_dialog(
    challenge: HostKeyChallenge,
    window: &mut Window,
    cx: &mut App,
    on_decision: impl Fn(HostKeyDecision, &mut Window, &mut App) + 'static,
) {
    let decided = Rc::new(Cell::new(false));
    let callback = Rc::new(on_decision);
    window.open_alert_dialog(cx, move |alert, _, _| {
        let detail = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(crate::locale::text(
                format!("主机：{}", challenge.host),
                format!("Host: {}", challenge.host),
            ))
            .child(crate::locale::text(
                format!("端口：{}", challenge.port),
                format!("Port: {}", challenge.port),
            ))
            .child(crate::locale::text(
                format!("算法：{}", challenge.algorithm),
                format!("Algorithm: {}", challenge.algorithm),
            ))
            .child(crate::locale::text(
                format!("SHA-256：{}", challenge.fingerprint_sha256),
                format!("SHA-256: {}", challenge.fingerprint_sha256),
            ));
        let title = match challenge.kind {
            HostKeyChallengeKind::Unknown => {
                crate::locale::text("未知主机指纹", "Unknown host fingerprint")
            }
            HostKeyChallengeKind::Changed => crate::locale::text(
                "主机指纹已变更，连接被拒绝",
                "Host fingerprint changed; connection rejected",
            ),
        };
        let on_close_decided = decided.clone();
        let on_close_callback = callback.clone();
        let alert = alert
            .title(title)
            .description(detail)
            .keyboard(true)
            .on_close(move |_, window, cx| {
                if !on_close_decided.replace(true) {
                    on_close_callback(HostKeyDecision::Cancel, window, cx);
                }
            });
        if challenge.kind == HostKeyChallengeKind::Unknown {
            let ok_decided = decided.clone();
            let ok_callback = callback.clone();
            let cancel_decided = decided.clone();
            let cancel_callback = callback.clone();
            alert
                .confirm()
                .ok_text(crate::locale::text("信任并继续连接", "Trust and continue"))
                .cancel_text(crate::locale::text("取消", "Cancel"))
                .on_ok(move |_, window, cx| {
                    if !ok_decided.replace(true) {
                        ok_callback(HostKeyDecision::TrustAndContinue, window, cx);
                    }
                    true
                })
                .on_cancel(move |_, window, cx| {
                    if !cancel_decided.replace(true) {
                        cancel_callback(HostKeyDecision::Cancel, window, cx);
                    }
                    true
                })
        } else {
            let cancel_decided = decided.clone();
            let cancel_callback = callback.clone();
            alert
                .ok_text(crate::locale::text("取消", "Cancel"))
                .on_ok(move |_, window, cx| {
                    if !cancel_decided.replace(true) {
                        cancel_callback(HostKeyDecision::Cancel, window, cx);
                    }
                    true
                })
        }
    });
}
