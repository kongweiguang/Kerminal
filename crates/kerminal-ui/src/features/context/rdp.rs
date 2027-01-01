//! It includes the RDP security context and the information displayed by the inspector.
//!
//! @author kongweiguang

use super::{
    ContextConnectionKind, ContextRdpProjection, ContextTargetSummary,
    projection::safe_context_text,
};
use crate::features::rdp::view::RdpViewSnapshot;

/// Only consume snapshots of entities that contain content; null values and zero resolutions indicate that the server has not yet reported such entities.
///
/// @author kongweiguang
pub(crate) fn target_summary(snapshot: RdpViewSnapshot) -> ContextTargetSummary {
    let clean = |value: String| {
        let value = safe_context_text(&value);
        (!value.trim().is_empty()).then_some(value)
    };
    let rdp = ContextRdpProjection {
        host_id: snapshot.host_id,
        host_name: safe_context_text(&snapshot.host_name),
        endpoint: clean(snapshot.endpoint),
        phase: snapshot.phase,
        resolution: (snapshot.resolution.0 > 0 && snapshot.resolution.1 > 0)
            .then_some(snapshot.resolution),
        rtt_ms: snapshot.rtt_ms,
        cert_sha256: snapshot.cert_sha256.and_then(clean),
        cert_subject: snapshot.cert_subject.and_then(clean),
        clipboard_ready: snapshot.clipboard_ready,
        shared_folder_names: snapshot
            .shared_folder_names
            .into_iter()
            .filter_map(clean)
            .collect(),
    };
    ContextTargetSummary {
        kind: ContextConnectionKind::Rdp,
        label: rdp.host_name.clone(),
        host_id: Some(rdp.host_id.clone()),
        container_id: None,
        reference: None,
        rdp: Some(rdp),
    }
}

/// RDP only displays the secure identity and actual phase of the session itself. Endpoints that are not reported remain empty.
///
/// @author kongweiguang
pub(crate) fn target_rows(rdp: &ContextRdpProjection) -> Vec<(gpui_kit::SharedString, String)> {
    vec![
        (
            crate::locale::text("协议", "Protocol"),
            crate::locale::text("RDP (内置)", "RDP (Built-in)").to_string(),
        ),
        (crate::locale::text("主机", "Host"), rdp.host_name.clone()),
        (
            crate::locale::text("端点", "Endpoint"),
            rdp.endpoint.clone().unwrap_or_else(|| "—".to_owned()),
        ),
        (
            crate::locale::text("连接状态", "Connection"),
            crate::features::rdp::phase_label(rdp.phase).to_string(),
        ),
    ]
}

/// Resources are arranged in a fixed order and quantity. Metadata that arrives later will not interfere with the clipboard and shared directories.
///
/// @author kongweiguang
pub(crate) fn resource_rows(rdp: &ContextRdpProjection) -> Vec<(gpui_kit::SharedString, String)> {
    vec![
        (
            crate::locale::text("分辨率", "Resolution"),
            rdp.resolution.map_or_else(
                || "—".to_owned(),
                |(width, height)| format!("{width}×{height}"),
            ),
        ),
        (
            crate::locale::text("往返延迟", "Round-trip latency"),
            rdp.rtt_ms
                .map_or_else(|| "—".to_owned(), |rtt| format!("{rtt} ms")),
        ),
        (
            crate::locale::text("证书 SHA-256", "Certificate SHA-256"),
            rdp.cert_sha256.clone().unwrap_or_else(|| "—".to_owned()),
        ),
        (
            crate::locale::text("证书主体", "Certificate subject"),
            rdp.cert_subject.clone().unwrap_or_else(|| "—".to_owned()),
        ),
        (
            crate::locale::text("剪贴板同步", "Clipboard sync"),
            if rdp.clipboard_ready {
                crate::locale::text("就绪", "Ready").to_string()
            } else {
                crate::locale::text("未就绪", "Not ready").to_string()
            },
        ),
        (
            crate::locale::text("共享文件夹", "Shared folders"),
            if rdp.shared_folder_names.is_empty() {
                crate::locale::text("无", "None").to_string()
            } else {
                rdp.shared_folder_names.join("、")
            },
        ),
    ]
}
