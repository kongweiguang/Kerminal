//! 严格主机密钥确认的独立视图；信任记录和连接续接仍由调用方负责。
//!
//! @author kongweiguang

#![allow(dead_code, reason = "独立确认组件等待连接服务提供可续接的指纹挑战")]

use std::{cell::Cell, rc::Rc};

use gpui_kit::{App, Window, component::WindowExt as _, div, prelude::*};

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
            .child(format!(
                "{}: {}",
                crate::locale::text("主机", "Host"),
                challenge.host
            ))
            .child(format!(
                "{}: {}",
                crate::locale::text("端口", "Port"),
                challenge.port
            ))
            .child(format!(
                "{}: {}",
                crate::locale::text("算法", "Algorithm"),
                challenge.algorithm
            ))
            .child(format!("SHA-256: {}", challenge.fingerprint_sha256));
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
