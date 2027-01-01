//! Pane/header projections and toolbar components for split-view broadcast.
//!
//! @author kongweiguang

mod toolbar;

/// Draft validation and send admission share the existing byte budget, so multi-byte text never yields different conclusions across the two layers.
/// Invalid drafts are preserved for the user to fix; only the reason is returned here without truncating or replacing the input.
///
/// @author kongweiguang
pub(crate) fn broadcast_draft_error(draft: &str) -> Option<gpui_kit::SharedString> {
    if draft.len() > 16 * 1024 {
        Some(crate::locale::text(
            "命令超过 16 KiB，请缩短后发送；草稿已保留。",
            "Command exceeds 16 KiB. Shorten it before sending; the draft is preserved.",
        ))
    } else if draft.contains('\0') {
        Some(crate::locale::text(
            "命令包含不支持的空字符，请移除后发送。",
            "Command contains a null character. Remove it before sending.",
        ))
    } else {
        None
    }
}

pub(crate) use toolbar::{
    WorkspaceBroadcastBar, WorkspaceBroadcastBarEvent, WorkspaceBroadcastBarProjection,
    WorkspaceBroadcastDeliveryProjection, WorkspaceBroadcastTargetProjection,
};

/// The pane header only presents the broadcast target state of the current tab and holds no PTY or business binding.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct PaneBroadcastProjection {
    pub visible: bool,
    pub selected: bool,
    pub enabled: bool,
}

/// Broadcast target selection is always explicit state, so focus changes never accidentally rewrite the user's custom selection.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum WorkspaceBroadcastTargetMode {
    #[default]
    All,
    Current,
    Custom,
}
