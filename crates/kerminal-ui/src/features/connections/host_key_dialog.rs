//! Strictly identify, confirm, and read-back the SSH host key challenges. The connection continuation is handled by the caller who held the original handshake.
//!
//! @author kongweiguang

use std::{cell::Cell, error::Error as _, rc::Rc};

use gpui_kit::{App, Window, component::WindowExt as _, div, prelude::*};
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::{ChangedHostKey, HostKeyStatus, KnownHostsRepository, UnknownHostKey},
};

/// Keep the endpoints and public keys provided during the handshake. Only those keys that are new to us can be included in the trust record.
#[derive(Clone, Debug)]
pub(crate) enum HostKeyIssue {
    Unknown(UnknownHostKey),
    Changed(ChangedHostKey),
}

/// Cancel takes precedence over underlying challenges. Only fingerprint issues related to specific error sources are identified, avoiding the unnecessary display of confirmation boxes.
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

/// When the write operation is successful or the submission result is unknown, it is necessary to perform a strict read-back on the original endpoint and key. Only when the results match can the process continue.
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

/// The change request is always rejected. It’s not possible to reuse the trust mechanism based on the initial unknown key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HostKeyChallengeKind {
    Unknown,
    Changed,
}

/// All fields originate from the same handshake challenge. The caller must manually bind the connection and generation.
#[derive(Clone, Debug)]
pub(crate) struct HostKeyChallenge {
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    pub fingerprint_sha256: String,
    pub kind: HostKeyChallengeKind,
}

/// It only represents the choices made by the user. Trust and continued connection must be confirmed after the data is actually written and verified by the caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HostKeyDecision {
    TrustAndContinue,
    Cancel,
}

/// Use the top-level modal of the Kit, and close the normalization to cancel it. This will prevent Escape from leaving behind any hanging handshake requests.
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
