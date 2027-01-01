//! The Logs panel shares the same historical query scope and pagination rules with the command workspace.
//!
//! @author kongweiguang

/// The read slots directly reuse the shared primitive `crate::primitives::AsyncSlot<()>`, eliminating the need for duplicate generations and canceling logic.
pub(super) use crate::primitives::AsyncSlot;
pub(super) type HistoryReadState = AsyncSlot<()>;
use gpui_kit::SharedString;
use kerminal_application::commands::CommandHistoryClearRequest;
use kerminal_domain::{
    commands::{
        CommandHistoryEntry, CommandHistoryListRequest, CommandHistorySource, CommandHistoryTarget,
    },
    identity::{HostId, PaneId, SessionId},
};

pub(super) const PAGE_SIZE: usize = 8;

/// Both the query and cleanup processes generate data from the same immutable range, thereby ensuring that the range of items displayed in the list matches the range used for deleting items.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct HistoryScope {
    pub(super) target: Option<CommandHistoryTarget>,
    pub(super) pane_id: Option<PaneId>,
    pub(super) remote_host_id: Option<HostId>,
    pub(super) session_id: Option<SessionId>,
}

impl HistoryScope {
    /// The command workspace retains the original optional session queries; when there are no sessions, the workspace history can still explicitly list global records.
    ///
    /// @author kongweiguang
    pub(super) fn session(session_id: Option<SessionId>) -> Self {
        Self {
            session_id,
            ..Self::default()
        }
    }

    /// The “Logs” section consists of panes, targets, and trusted hosts. It serves as a compatibility mechanism for older versions of the system. Logs are not associated with any specific temporary sessions.
    ///
    /// @author kongweiguang
    pub(super) fn pane(
        target: CommandHistoryTarget,
        pane_id: PaneId,
        remote_host_id: Option<HostId>,
    ) -> Self {
        Self {
            target: Some(target),
            pane_id: Some(pane_id),
            remote_host_id,
            session_id: None,
        }
    }

    /// Both listing and searching only modify the query fields, without affecting the target range that the caller has frozen.
    ///
    /// @author kongweiguang
    pub(super) fn list_request(
        &self,
        query: String,
        source: Option<CommandHistorySource>,
        limit: usize,
    ) -> CommandHistoryListRequest {
        CommandHistoryListRequest {
            query: (!query.trim().is_empty()).then_some(query),
            source,
            target: self.target,
            pane_id: self.pane_id.clone(),
            remote_host_id: self.remote_host_id.clone(),
            session_id: self.session_id.clone(),
            limit: Some(limit),
        }
    }

    /// Ignores search filters and source filtering. However, still uses the complete range of panes/ targets/hosts captured during the click event.
    ///
    /// @author kongweiguang
    pub(super) fn clear_request(&self) -> CommandHistoryClearRequest {
        CommandHistoryClearRequest {
            target: self.target,
            pane_id: self.pane_id.clone(),
            remote_host_id: self.remote_host_id.clone(),
            session_id: self.session_id.clone(),
        }
    }

    /// The rows that are being deleted still belong to the current projection range. This ensures that the “Delete” button isn’t redrawn, thereby preventing any potential errors in using it for new targets.
    ///
    /// @author kongweiguang
    pub(super) fn contains_entry(&self, entry: &CommandHistoryEntry) -> bool {
        self.target.is_none_or(|target| entry.target == target)
            && self
                .pane_id
                .as_ref()
                .is_none_or(|pane_id| entry.pane_id.as_ref() == Some(pane_id))
            && self
                .remote_host_id
                .as_ref()
                .is_none_or(|host_id| entry.remote_host_id.as_ref() == Some(host_id))
            && self
                .session_id
                .as_ref()
                .is_none_or(|session_id| entry.session_id.as_ref() == Some(session_id))
    }
}

/// Dynamic capacity is combined with page numbers for precise control; searches, deletions, window scaling operations, and verification readings must all occur within the same page range.
///
/// @author kongweiguang
pub(super) fn page_window(page: usize, total: usize, page_size: usize) -> (usize, usize, usize) {
    let page_size = page_size.max(1);
    let page_count = total.div_ceil(page_size).max(1);
    let page = page.clamp(1, page_count);
    let start = (page - 1) * page_size;
    (page, start, (start + page_size).min(total))
}

/// The command history is stored in Unix seconds, and is displayed in the format of month/day/hour/minute. Non-numeric and invalid timestamps are kept as they are, to prevent attempts at falsifying dates.
///
/// @author kongweiguang
pub(super) fn history_timestamp(value: &str) -> String {
    value
        .parse::<i64>()
        .ok()
        .filter(|seconds| *seconds > 0)
        .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
        .map(|timestamp| {
            timestamp
                .with_timezone(&chrono::Local)
                .format("%m/%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| value.to_owned())
}

/// The UI labels are correlated with the listed fields in the historical data, thereby avoiding the need to print the original debug names directly.
///
/// @author kongweiguang
pub(super) fn source_label(source: CommandHistorySource) -> SharedString {
    match source {
        CommandHistorySource::User => crate::locale::text("用户", "User"),
        CommandHistorySource::Broadcast => crate::locale::text("批量", "Broadcast"),
        CommandHistorySource::Snippet => crate::locale::text("片段", "Snippet"),
        CommandHistorySource::Workflow => crate::locale::text("工作流", "Workflow"),
        CommandHistorySource::Tool => crate::locale::text("工具", "Tool"),
    }
}

/// A localized short label for historical target types, shared between the right rail and the command workspace.
///
/// @author kongweiguang
pub(super) fn target_label(target: CommandHistoryTarget) -> SharedString {
    match target {
        CommandHistoryTarget::Local => crate::locale::text("本地", "Local"),
        CommandHistoryTarget::Ssh => crate::locale::text("SSH", "SSH"),
        CommandHistoryTarget::Telnet => crate::locale::text("Telnet", "Telnet"),
        CommandHistoryTarget::Serial => crate::locale::text("串口", "Serial"),
        CommandHistoryTarget::Container => crate::locale::text("容器", "Container"),
    }
}

/// Readable metadata for the history row of the assembly command workspace, uniformly localized the source/target/work directory with the local timestamp format.
///
/// @author kongweiguang
pub(super) fn history_workspace_metadata(entry: &CommandHistoryEntry) -> String {
    let source = source_label(entry.source);
    let target = target_label(entry.target);
    let cwd = entry
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            crate::locale::text("工作目录未知", "Working directory unknown").to_string()
        });
    let created_at = history_timestamp(&entry.created_at);
    if created_at.trim().is_empty() {
        format!("{source} · {target} · {cwd}")
    } else {
        format!("{source} · {target} · {cwd} · {created_at}")
    }
}
