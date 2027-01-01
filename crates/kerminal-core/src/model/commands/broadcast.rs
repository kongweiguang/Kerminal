//! Risk description for multi-terminal broadcast; the confirmation UI is the caller's responsibility.
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use super::history::CommandHistoryTarget;
use crate::model::identity::PaneId;

/// Broadcast risk dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BroadcastRisk {
    Batch,
    Remote,
    Destructive,
}

/// A sendable target; only targets that support terminal input can enter the broadcast set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BroadcastTarget {
    pub pane_id: PaneId,
    pub title: String,
    pub target: CommandHistoryTarget,
}

/// The analysis result contains only the bytes to send and the confirmation rationale; it performs no writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BroadcastAnalysis {
    pub command: String,
    pub data: String,
    pub targets: Vec<BroadcastTarget>,
    pub risks: Vec<BroadcastRisk>,
    pub reasons: Vec<String>,
    pub requires_confirmation: bool,
}

impl BroadcastAnalysis {
    /// Uniformly appends the terminal carriage return and computes batch/remote/destructive risk.
    pub fn analyze(command: &str, targets: Vec<BroadcastTarget>) -> Self {
        let command = command.trim().to_owned();
        let mut risks = Vec::new();
        let mut reasons = Vec::new();
        if targets.len() > 1 {
            risks.push(BroadcastRisk::Batch);
            reasons.push(format!("将发送到 {} 个分屏", targets.len()));
        }
        if targets
            .iter()
            .any(|target| !matches!(&target.target, CommandHistoryTarget::Local))
        {
            risks.push(BroadcastRisk::Remote);
            reasons.push("包含远程或设备分屏".to_owned());
        }
        let destructive = destructive_reasons(&command);
        if !destructive.is_empty() {
            risks.push(BroadcastRisk::Destructive);
            reasons.extend(destructive);
        }
        let requires_confirmation = !risks.is_empty();
        let data = format!("{command}\r");
        Self {
            command,
            data,
            targets,
            risks,
            reasons,
            requires_confirmation,
        }
    }

    /// Does not start a partial broadcast task on an empty command or with no targets.
    pub fn is_sendable(&self) -> bool {
        !self.command.is_empty() && !self.targets.is_empty()
    }
}

/// Recognizes common irreversible commands and prompts the user to confirm without trying to parse arbitrary shell syntax.
fn destructive_reasons(command: &str) -> Vec<String> {
    let lower = command.to_ascii_lowercase();
    let checks = [
        (
            lower.contains("rm -rf") || lower.contains("rm -fr"),
            "包含 rm 递归删除",
        ),
        (
            lower.contains("remove-item") && lower.contains("-recurse"),
            "包含 PowerShell 递归删除",
        ),
        (lower.contains("del /s"), "包含 Windows 批量删除"),
        (
            lower.split_whitespace().any(|part| part == "format"),
            "包含格式化命令",
        ),
        (lower.contains("mkfs"), "包含文件系统格式化"),
        (
            lower.contains("dd ") && lower.contains("of="),
            "包含磁盘写入命令",
        ),
        (
            ["shutdown", "reboot", "poweroff", "halt"]
                .iter()
                .any(|word| lower.split_whitespace().any(|part| part == *word)),
            "包含关机或重启命令",
        ),
        (
            lower.contains("drop database") || lower.contains("truncate table"),
            "包含数据库破坏性操作",
        ),
        (lower.contains("kubectl delete"), "包含 Kubernetes 删除操作"),
        (
            lower.contains("docker rm") || lower.contains("podman rm"),
            "包含容器删除操作",
        ),
        (lower.contains("git reset --hard"), "包含 Git 强制重置"),
        (lower.contains("chmod -r 777"), "包含递归放宽权限"),
    ];
    checks
        .iter()
        .filter_map(|(matches, reason)| matches.then_some((*reason).to_owned()))
        .collect()
}
