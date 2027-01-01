//! OSC 133 command-block cards and bounded transcript projection; the terminal grid is never rewritten and output sources are never guessed.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    fmt,
};

use gpui_kit::{
    ClickEvent, Context, EventEmitter, IntoElement, Render, Window, component::button::Button, div,
    prelude::*, px,
};
use kerminal_application::sessions::{
    CommandBlockId, CommandBlockState, CommandBlockText, CommandBlockTextUnknownReason,
    CommandBlockUnknownReason,
};
use kerminal_domain::identity::{AgentSessionId, SessionId};

use crate::theme::ThemeTokens;

#[path = "command_block_image.rs"]
pub(crate) mod image_export;

const MAX_VISIBLE_BLOCKS: usize = 128;
const MAX_COMMAND_BYTES: usize = 4096;
const MAX_OUTPUT_BYTES: usize = 12 * 1024;
const MAX_COPY_BYTES: usize = 256 * 1024;
const TRUNCATION_MARKER: &str = "\n… 输出已裁切 …";

/// Stores unknown-result hints per source command block and target Agent, without binding to changing output revisions.
#[derive(Clone, Default)]
struct AgentSubmissionUnknowns {
    by_block: HashMap<CommandBlockId, HashSet<AgentSessionId>>,
}

impl AgentSubmissionUnknowns {
    /// Records an unknown result for the target Agent; changes in source output cannot prove whether the earlier input was delivered.
    fn mark(&mut self, block_id: CommandBlockId, agent_session_id: AgentSessionId) {
        self.by_block
            .entry(block_id)
            .or_default()
            .insert(agent_session_id);
    }

    /// Releases a block's unknown hint only when the source snapshot evicts that block.
    fn retain_live_blocks(&mut self, live_blocks: &HashSet<CommandBlockId>) {
        self.by_block
            .retain(|block_id, _| live_blocks.contains(block_id));
    }

    /// Drops stale view projections when the source session or connection generation changes.
    fn clear(&mut self) {
        self.by_block.clear();
    }

    /// Provides all targets still pending verification for a card, without affecting send actions for other Agents.
    fn agents_for(&self, block_id: CommandBlockId) -> Vec<AgentSessionId> {
        self.by_block
            .get(&block_id)
            .map(|agents| agents.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// Currently known output text comes only from an independent transcript query, never derived from screen lines or command-block body text.
#[derive(Clone, Eq, PartialEq)]
pub enum CommandBlockContent {
    NotRequested,
    Loading,
    Available {
        text: String,
        capture_revision: Option<u64>,
        truncated: bool,
        complete: bool,
    },
    Incomplete {
        text: String,
        capture_revision: Option<u64>,
        reason: String,
        truncated: bool,
    },
    Unavailable(CommandBlockContentUnavailable),
}

/// Stable reason when a content query yields no copyable body; only the sanitized public message is kept for external errors.
#[derive(Clone, Eq, PartialEq)]
pub enum CommandBlockContentUnavailable {
    NotCaptured,
    SensitiveOrUnsafe,
    WriteNotAcknowledged,
    Evicted,
    CaptureUnavailable,
    Incomplete(String),
    QueryFailed(String),
}

/// Real metadata of a command block and its independent output transcript, for card actions to correlate by stable domain ID.
#[derive(Clone, Eq, PartialEq)]
pub struct CommandBlockProjection {
    pub id: CommandBlockId,
    pub command: CommandBlockText,
    pub state: CommandBlockState,
    pub content: CommandBlockContent,
}

/// Identity of the latest committed command block safe to prefetch; Root must read the transcript by its block ID.
///
/// @author kongweiguang
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct LatestSubmittedCommandBlock {
    pub(crate) id: CommandBlockId,
    pub(crate) session_generation: u64,
    pub(crate) capture_revision: Option<u64>,
    pub(crate) command: String,
}

impl fmt::Debug for LatestSubmittedCommandBlock {
    /// Diagnostics keep only command-block identity and revision, never writing terminal command body into formatted output.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LatestSubmittedCommandBlock")
            .field("id", &self.id)
            .field("session_generation", &self.session_generation)
            .field("capture_revision", &self.capture_revision)
            .field("command", &"<redacted>")
            .finish()
    }
}

/// An operation explicitly initiated by the user on a card; Root re-verifies the source and resource generations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandBlockAction {
    ToggleExpanded { expanded: bool },
    CopyText,
    CopyImage,
    SendToAgent,
}

/// Intents emitted by child controls always bind to the session and OSC command-block ID that created them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandBlockEvent {
    pub session_id: SessionId,
    pub block_id: CommandBlockId,
    pub capture_revision: Option<u64>,
    pub action: CommandBlockAction,
}

/// UTF-8 byte range for display on a command card only; ranges are corrected to character boundaries before rendering.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextHighlightRange {
    pub start_byte: usize,
    pub end_byte: usize,
}

/// A display fragment validated on UTF-8 boundaries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextSegment {
    pub text: String,
    pub highlighted: bool,
}

/// Command cards keep collapsed state, but only for entries still referenced by the current bounded snapshot.
pub struct CommandBlockTimeline {
    session_id: Option<SessionId>,
    session_generation: Option<u64>,
    revision: u64,
    blocks: Vec<CommandBlockProjection>,
    expanded: HashSet<CommandBlockId>,
    notices: HashMap<CommandBlockId, String>,
    agent_submission_unknowns: AgentSubmissionUnknowns,
    snapshot_error: Option<String>,
}

impl EventEmitter<CommandBlockEvent> for CommandBlockTimeline {}

impl CommandBlockTimeline {
    /// Starts with an empty snapshot; no placeholder content is shown before session and OSC data are known.
    pub fn new() -> Self {
        Self {
            session_id: None,
            session_generation: None,
            revision: 0,
            blocks: Vec::new(),
            expanded: HashSet::new(),
            notices: HashMap::new(),
            agent_submission_unknowns: AgentSubmissionUnknowns::default(),
            snapshot_error: None,
        }
    }

    /// Clears old cards on session or OSC generation change, avoiding reuse of command-block identities across reconnects.
    pub fn set_session(&mut self, session_id: Option<SessionId>, cx: &mut Context<Self>) {
        if self.session_id == session_id {
            return;
        }
        self.session_id = session_id;
        self.session_generation = None;
        self.revision = 0;
        self.blocks.clear();
        self.expanded.clear();
        self.notices.clear();
        self.agent_submission_unknowns.clear();
        self.snapshot_error = None;
        cx.notify();
    }

    /// Accepts new snapshots only for this session, preserving async bodies and user collapse state for blocks still present.
    pub fn set_blocks(
        &mut self,
        session_id: &SessionId,
        session_generation: u64,
        revision: u64,
        blocks: Vec<CommandBlockProjection>,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id) {
            return;
        }
        if !should_accept_snapshot(
            self.session_generation,
            self.revision,
            session_generation,
            revision,
        ) {
            return;
        }

        let generation_changed = self.session_generation != Some(session_generation);
        if generation_changed {
            self.expanded.clear();
            self.notices.clear();
            self.agent_submission_unknowns.clear();
            self.blocks.clear();
        }
        let mut previous = self
            .blocks
            .drain(..)
            .map(|block| (block.id, block))
            .collect::<HashMap<_, _>>();
        let blocks = blocks
            .into_iter()
            .rev()
            .take(MAX_VISIBLE_BLOCKS)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|mut block| {
                if let Some(old) = previous.remove(&block.id)
                    && block.content == CommandBlockContent::NotRequested
                {
                    block.content = old.content;
                }
                block
            })
            .collect::<Vec<_>>();
        let live_ids = blocks.iter().map(|block| block.id).collect::<HashSet<_>>();
        self.expanded.retain(|block_id| live_ids.contains(block_id));
        self.notices
            .retain(|block_id, _| live_ids.contains(block_id));
        self.agent_submission_unknowns.retain_live_blocks(&live_ids);
        self.session_generation = Some(session_generation);
        self.revision = revision;
        self.blocks = blocks;
        self.snapshot_error = None;
        cx.notify();
    }

    /// When async content returns, checks both session generation and still-retained block ID.
    pub fn set_content(
        &mut self,
        session_id: &SessionId,
        session_generation: u64,
        block_id: CommandBlockId,
        content: CommandBlockContent,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id)
            || self.session_generation != Some(session_generation)
            || !self.blocks.iter().any(|block| block.id == block_id)
        {
            return;
        }
        if let Some(block) = self.blocks.iter_mut().find(|block| block.id == block_id) {
            block.content = content;
        }
        cx.notify();
    }

    /// Stores the unknown-result hint for the target Agent; neither new transcripts nor subsequent ACKs may treat it as verified.
    pub fn mark_agent_submission_unknown(
        &mut self,
        session_id: &SessionId,
        session_generation: u64,
        block_id: CommandBlockId,
        agent_session_id: AgentSessionId,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id)
            || self.session_generation != Some(session_generation)
            || !self.blocks.iter().any(|block| block.id == block_id)
        {
            return;
        }
        self.agent_submission_unknowns
            .mark(block_id, agent_session_id);
        cx.notify();
    }

    /// Operation receipts are written back only to cards still in the current generation, so old failures never show up in a new session.
    pub fn set_notice(
        &mut self,
        session_id: &SessionId,
        session_generation: u64,
        block_id: CommandBlockId,
        notice: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id)
            || self.session_generation != Some(session_generation)
            || !self.blocks.iter().any(|block| block.id == block_id)
        {
            return;
        }
        if let Some(notice) = notice {
            self.notices.insert(block_id, notice);
        } else {
            self.notices.remove(&block_id);
        }
        cx.notify();
    }

    /// Keeps visible diagnostics when a snapshot query fails, so an empty rail never looks like a successful query with no commands.
    pub fn set_snapshot_error(
        &mut self,
        session_id: &SessionId,
        message: String,
        cx: &mut Context<Self>,
    ) {
        if self.session_id.as_ref() != Some(session_id) {
            return;
        }
        self.snapshot_error = Some(message);
        cx.notify();
    }

    /// Refresh events only re-read transcripts of expanded blocks, avoiding loading the session's entire history body into the UI.
    pub fn expanded_block_ids(&self) -> Vec<CommandBlockId> {
        self.expanded.iter().copied().collect()
    }

    /// Returns this view's authoritative session/generation for Root to bind async task owners.
    pub fn binding(&self) -> Option<(&SessionId, u64)> {
        Some((self.session_id.as_ref()?, self.session_generation?))
    }

    /// Hides the entire rail when the command-block list is empty, never creating fake execution records.
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty() && self.snapshot_error.is_none()
    }

    /// Returns blocks still belonging to the current snapshot, for Root to re-validate content before copying or async actions.
    pub(crate) fn block(&self, block_id: CommandBlockId) -> Option<&CommandBlockProjection> {
        self.blocks.iter().find(|block| block.id == block_id)
    }

    /// Explicitly verifies that a card ID belongs to the current bounded snapshot, avoiding stale buttons triggering meaningless domain queries.
    pub(crate) fn contains_block(&self, block_id: CommandBlockId) -> bool {
        self.block(block_id).is_some()
    }

    /// Builds payload only from real transcripts already present on the current card; unread or unknown bodies stay non-exportable.
    pub(crate) fn export_text(&self, block_id: CommandBlockId) -> Option<String> {
        block_export_text(self.block(block_id)?)
    }

    /// Returns the exportable transcript generation of this card, so operation events can reject stale content.
    pub(crate) fn export_revision(&self, block_id: CommandBlockId) -> Option<u64> {
        block_export_revision(self.block(block_id)?)
    }

    /// Reads extended state of a card in the current session/generation, so Root only queries explicitly expanded transcripts.
    pub(crate) fn is_expanded(&self, block_id: CommandBlockId) -> bool {
        self.expanded.contains(&block_id)
    }

    /// Exposes only stable identities from the current bounded snapshot, letting Root cancel async requests for evicted blocks.
    pub(crate) fn block_ids(&self) -> Vec<CommandBlockId> {
        self.blocks.iter().map(|block| block.id).collect()
    }

    /// Like main, takes the latest committed non-empty block; never falls back to an old command when the latest block body is unknown.
    ///
    /// @author kongweiguang
    pub(crate) fn latest_submitted_command_block(&self) -> Option<LatestSubmittedCommandBlock> {
        let block = self
            .blocks
            .iter()
            .rev()
            .find(|block| match &block.command {
                CommandBlockText::Known(command) => !command.trim().is_empty(),
                CommandBlockText::Unknown(_) => true,
            })?;
        let (_, session_generation) = self.binding()?;
        if block.id.session_generation != session_generation {
            return None;
        }
        let CommandBlockText::Known(command) = &block.command else {
            return None;
        };

        Some(LatestSubmittedCommandBlock {
            id: block.id,
            session_generation,
            capture_revision: self.export_revision(block.id),
            command: command.clone(),
        })
    }

    /// Overwrites old body with a safe state, so continued exposure of stale output is avoided when a content query fails.
    pub(crate) fn set_content_state(
        &mut self,
        session_id: &SessionId,
        session_generation: u64,
        block_id: CommandBlockId,
        content: CommandBlockContent,
        cx: &mut Context<Self>,
    ) {
        self.set_content(session_id, session_generation, block_id, content, cx);
    }

    /// Output is read only when explicitly expanded by the user; Root handles async query cancellation and owner verification.
    fn toggle_expanded(&mut self, block_id: CommandBlockId, cx: &mut Context<Self>) {
        let Some(session_id) = self.session_id.clone() else {
            return;
        };
        let expanded = if self.expanded.remove(&block_id) {
            false
        } else {
            self.expanded.insert(block_id);
            true
        };
        if expanded
            && let Some(block) = self.blocks.iter_mut().find(|block| block.id == block_id)
            && block.content == CommandBlockContent::NotRequested
        {
            block.content = CommandBlockContent::Loading;
        }
        self.emit_action(
            session_id,
            block_id,
            CommandBlockAction::ToggleExpanded { expanded },
            cx,
        );
        cx.notify();
    }

    /// Events keep stable session and block targets; Root then verifies the real pane/Agent owner.
    fn emit_action(
        &self,
        session_id: SessionId,
        block_id: CommandBlockId,
        action: CommandBlockAction,
        cx: &mut Context<Self>,
    ) {
        cx.emit(CommandBlockEvent {
            session_id,
            block_id,
            capture_revision: self.export_revision(block_id),
            action,
        });
    }
}

/// The timeline is shown only when the policy is enabled and real command blocks exist, avoiding empty panels or fake placeholders.
pub fn command_block_timeline_visible(rail_visible: bool, has_blocks: bool) -> bool {
    rail_visible && has_blocks
}

/// Accepts only non-regressing revisions for the current OSC generation; a new generation may restart from a smaller revision.
pub(crate) fn should_accept_snapshot(
    current_generation: Option<u64>,
    current_revision: u64,
    incoming_generation: u64,
    incoming_revision: u64,
) -> bool {
    current_generation != Some(incoming_generation) || incoming_revision >= current_revision
}

impl Default for CommandBlockTimeline {
    /// The default timeline must stay empty until Root supplies a sourced command-block projection.
    fn default() -> Self {
        Self::new()
    }
}

impl Render for CommandBlockTimeline {
    /// Displays independent collapsible cards with sourced content; status and errors use a uniform readable font size, narrow cards may wrap, while terminal body keeps its original compact font size.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let session_id = self.session_id.clone();
        let expanded = self.expanded.clone();
        let notices = self.notices.clone();
        let agent_submission_unknowns = self.agent_submission_unknowns.clone();
        let snapshot_error = self.snapshot_error.clone();
        let cards = self
            .blocks
            .iter()
            .rev()
            .map(|block| {
                let block_id = block.id;
                let is_expanded = expanded.contains(&block_id);
                let command = command_label(&block.command);
                let status = outcome_label(block.state);
                let status_color = match block.state {
                    CommandBlockState::Finished {
                        exit_code: Some(code),
                    } if code != 0 => theme.error,
                    CommandBlockState::Unknown(_) => theme.error,
                    _ => theme.muted,
                };
                let expand_label = if is_expanded {
                    crate::locale::text("收起输出", "Collapse output")
                } else {
                    crate::locale::text("展开输出", "Expand output")
                };
                let mut header = div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .min_w(px(0.))
                            .text_size(theme.text_xs)
                            .text_color(status_color)
                            .child(status),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new(format!("terminal-command-block-expand-{block_id:?}"))
                            .compact()
                            .label(expand_label)
                            .on_click(cx.listener(move |timeline, _: &ClickEvent, _, cx| {
                                timeline.toggle_expanded(block_id, cx);
                            })),
                    );
                let can_export = block_export_text(block).is_some();
                if can_export {
                    let copy_session = session_id.clone();
                    header = header.child(
                        Button::new(format!("terminal-command-block-copy-text-{block_id:?}"))
                            .compact()
                            .label(crate::locale::text("复制文本", "Copy text"))
                            .on_click(cx.listener(move |timeline, _: &ClickEvent, _, cx| {
                                if let Some(session_id) = copy_session.clone() {
                                    timeline.emit_action(
                                        session_id,
                                        block_id,
                                        CommandBlockAction::CopyText,
                                        cx,
                                    );
                                }
                            })),
                    );
                    let image_session = session_id.clone();
                    header = header.child(
                        Button::new(format!("terminal-command-block-copy-image-{block_id:?}"))
                            .compact()
                            .label(crate::locale::text("复制图片", "Copy image"))
                            .on_click(cx.listener(move |timeline, _: &ClickEvent, _, cx| {
                                if let Some(session_id) = image_session.clone() {
                                    timeline.emit_action(
                                        session_id,
                                        block_id,
                                        CommandBlockAction::CopyImage,
                                        cx,
                                    );
                                }
                            })),
                    );
                    let agent_session = session_id.clone();
                    header = header.child(
                        Button::new(format!("terminal-command-block-send-agent-{block_id:?}"))
                            .compact()
                            .label(crate::locale::text("发送到 Agent", "Send to Agent"))
                            .on_click(cx.listener(move |timeline, _: &ClickEvent, _, cx| {
                                if let Some(session_id) = agent_session.clone() {
                                    timeline.emit_action(
                                        session_id,
                                        block_id,
                                        CommandBlockAction::SendToAgent,
                                        cx,
                                    );
                                }
                            })),
                    );
                }

                let mut card = div()
                    .id(format!("terminal-command-block-{}", block_dom_id(block_id)))
                    .w_full()
                    .p_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .rounded_md()
                    .bg(theme.panel)
                    .text_color(theme.foreground)
                    .child(header)
                    .child(div().text_color(theme.foreground).child(command));

                if is_expanded {
                    card = card.child(render_content(&block.content, &theme));
                }
                if let Some(notice) = notices.get(&block_id) {
                    card = card.child(
                        div()
                            .id(format!(
                                "terminal-command-block-notice-{}",
                                block_dom_id(block_id)
                            ))
                            .w_full()
                            .text_size(theme.text_xs)
                            .text_color(theme.error)
                            .child(notice.clone()),
                    );
                }
                for agent_session_id in agent_submission_unknowns.agents_for(block_id) {
                    card = card.child(
                        div()
                            .id(format!(
                                "terminal-command-block-agent-unknown-{}-{}",
                                block_dom_id(block_id),
                                agent_session_id
                            ))
                            .w_full()
                            .text_size(theme.text_xs)
                            .text_color(theme.error)
                            .child(crate::locale::text(
                                format!(
                                    "向 Agent {agent_session_id} 的上次提交结果仍未知；再次发送可能重复，请先检查该 Agent 终端。"
                                ),
                                format!(
                                    "The previous submission to Agent {agent_session_id} is still unknown; another send may duplicate it. Inspect that Agent terminal first."
                                ),
                            )),
                    );
                }
                card
            })
            .collect::<Vec<_>>();

        let mut timeline = div()
            .id("terminal-command-block-timeline")
            .w_full()
            .flex()
            .flex_col()
            .gap_1();
        if let Some(error) = snapshot_error {
            timeline = timeline.child(
                div()
                    .id("terminal-command-block-snapshot-error")
                    .w_full()
                    .p_2()
                    .rounded_md()
                    .text_color(theme.error)
                    .child(error),
            );
        }
        timeline.children(cards)
    }
}

/// Generates sanitized status text; unknown command bodies never enter the element tree or Debug output.
fn command_label(command: &CommandBlockText) -> String {
    match command {
        CommandBlockText::Known(command) => {
            format!("$ {}", truncate_at_boundary(command, MAX_COMMAND_BYTES))
        }
        CommandBlockText::Unknown(reason) => match reason {
            CommandBlockTextUnknownReason::NotCaptured => {
                crate::locale::text("命令正文未捕获", "Command text was not captured").to_string()
            }
            CommandBlockTextUnknownReason::SensitiveOrUnsafe => crate::locale::text(
                "命令正文因安全规则隐藏",
                "Command text is hidden by safety rules",
            )
            .to_string(),
            CommandBlockTextUnknownReason::WriteNotAcknowledged => {
                crate::locale::text("命令正文未确认写入", "Command text was not acknowledged")
                    .to_string()
            }
        },
    }
}

/// Exit codes keep their real values; the reason for Unknown is also shown explicitly, so disconnects are never disguised as failure or success.
fn outcome_label(state: CommandBlockState) -> String {
    match state {
        CommandBlockState::Running => crate::locale::text("执行中", "Running").to_string(),
        CommandBlockState::Finished { exit_code: Some(0) } => {
            crate::locale::text("成功 · 退出码 0", "Succeeded · exit code 0").to_string()
        }
        CommandBlockState::Finished {
            exit_code: Some(code),
        } => crate::locale::text(
            format!("失败 · 退出码 {code}"),
            format!("Failed · exit code {code}"),
        )
        .to_string(),
        CommandBlockState::Finished { exit_code: None } => {
            crate::locale::text("已结束 · 退出码未知", "Finished · exit code unknown").to_string()
        }
        CommandBlockState::Unknown(reason) => unknown_state_label(reason),
    }
}

/// Maps status-unknown reasons to short hints, avoiding silent degradation to a normal running state.
fn unknown_state_label(reason: CommandBlockUnknownReason) -> String {
    match reason {
        CommandBlockUnknownReason::Superseded => {
            crate::locale::text("结果被新命令取代", "Superseded").to_string()
        }
        CommandBlockUnknownReason::Disconnected => {
            crate::locale::text("连接已断开", "Disconnected").to_string()
        }
        CommandBlockUnknownReason::ReaderFailed => {
            crate::locale::text("输出读取失败", "Output read failed").to_string()
        }
        CommandBlockUnknownReason::WriterFailed => {
            crate::locale::text("输入写入失败", "Input write failed").to_string()
        }
        CommandBlockUnknownReason::Closed => {
            crate::locale::text("会话已关闭", "Session closed").to_string()
        }
        CommandBlockUnknownReason::Reconnected => {
            crate::locale::text("会话已重连", "Session reconnected").to_string()
        }
    }
}

/// Concatenates only the command and known/partially known transcripts; sensitive or evicted bodies cannot be copied or sent to an Agent.
pub(crate) fn block_export_text(block: &CommandBlockProjection) -> Option<String> {
    let CommandBlockText::Known(command) = &block.command else {
        return None;
    };
    block_export_revision(block)?;
    let (output, status_suffix) = match &block.content {
        CommandBlockContent::Available {
            text,
            truncated,
            complete,
            ..
        } => (
            text.as_str(),
            if *truncated {
                crate::locale::text("\n… 转录已截断 …", "\n… transcript was truncated …")
                    .to_string()
            } else if !complete {
                crate::locale::text(
                    "\n… 输出仍在采集；当前内容可能不完整 …",
                    "\n… output is still being captured and may be incomplete …",
                )
                .to_string()
            } else {
                String::new()
            },
        ),
        CommandBlockContent::Incomplete {
            text,
            reason,
            truncated,
            ..
        } => (
            text.as_str(),
            format!(
                "\n\n… {}: {}{} …",
                crate::locale::text("输出不完整", "Output is incomplete"),
                reason,
                if *truncated {
                    crate::locale::text("；转录已截断", "; transcript was truncated")
                } else {
                    "".into()
                },
            ),
        ),
        CommandBlockContent::NotRequested
        | CommandBlockContent::Loading
        | CommandBlockContent::Unavailable(_) => return None,
    };
    let mut payload = format!("$ {command}\n{output}");
    if status_suffix.is_empty() {
        return Some(truncate_with_marker(&payload, MAX_COPY_BYTES));
    }
    payload = truncate_with_marker(&payload, MAX_COPY_BYTES.saturating_sub(status_suffix.len()));
    payload.push_str(&status_suffix);
    Some(payload)
}

/// When the application-layer capture revision is missing, the body may be displayed but cannot be copied or submitted to an Agent.
pub(crate) fn block_export_revision(block: &CommandBlockProjection) -> Option<u64> {
    match &block.content {
        CommandBlockContent::Available {
            capture_revision: Some(revision),
            ..
        }
        | CommandBlockContent::Incomplete {
            capture_revision: Some(revision),
            ..
        } => Some(*revision),
        _ => None,
    }
}

/// If the same command block has gained a newer transcript revision after the event was emitted, the old action must be discarded.
pub(crate) fn capture_revision_matches(expected: Option<u64>, current: Option<u64>) -> bool {
    expected.is_some() && expected == current
}

/// Caps the text budget shared by copy and preview, so abnormal captured content never fills the clipboard or image-encoding memory.
fn truncate_with_marker(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes == 0 {
        return String::new();
    }
    if max_bytes < TRUNCATION_MARKER.len() {
        let end = previous_char_boundary(TRUNCATION_MARKER, max_bytes);
        return TRUNCATION_MARKER[..end].to_owned();
    }
    let content_budget = max_bytes.saturating_sub(TRUNCATION_MARKER.len());
    let end = previous_char_boundary(text, content_budget.min(text.len()));
    format!("{}{}", &text[..end], TRUNCATION_MARKER)
}

/// Distinguishes preview clipping from backend truncation, and never fabricates placeholder body for unknown content.
fn render_content(content: &CommandBlockContent, theme: &ThemeTokens) -> gpui_kit::AnyElement {
    let (text, notice) = match content {
        CommandBlockContent::NotRequested => (
            crate::locale::text("展开后读取输出。", "Expand to load output.").to_string(),
            None,
        ),
        CommandBlockContent::Loading => (
            crate::locale::text("正在读取输出…", "Loading output…").to_string(),
            None,
        ),
        CommandBlockContent::Available {
            text,
            truncated,
            complete,
            ..
        } => {
            let locally_truncated = text.len() > MAX_OUTPUT_BYTES;
            let preview = truncate_at_boundary(text, MAX_OUTPUT_BYTES);
            let notice = if *truncated || locally_truncated {
                Some(crate::locale::text("输出已截断", "Output is truncated").to_string())
            } else if !complete {
                Some(
                    crate::locale::text("输出仍在采集", "Output is still being captured")
                        .to_string(),
                )
            } else {
                None
            };
            (preview, notice)
        }
        CommandBlockContent::Incomplete {
            text,
            reason,
            truncated,
            ..
        } => {
            let preview = truncate_at_boundary(text, MAX_OUTPUT_BYTES);
            let suffix = if *truncated {
                crate::locale::text(" · 已截断", " · truncated")
            } else {
                "".into()
            };
            (
                preview,
                Some(format!(
                    "{}{} · {}",
                    crate::locale::text("输出不完整", "Incomplete output"),
                    suffix,
                    reason
                )),
            )
        }
        CommandBlockContent::Unavailable(reason) => (content_unavailable_label(reason), None),
    };
    let mut output = div()
        .id("terminal-command-block-output")
        .w_full()
        .max_h(px(260.))
        .overflow_y_scroll()
        .p_2()
        .rounded_sm()
        .bg(theme.background)
        .text_size(px(11.))
        .text_color(theme.foreground)
        .child(text);
    if let Some(notice) = notice {
        output = output.child(
            div()
                .w_full()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(notice),
        );
    }
    output.into_any_element()
}

/// Maps missing, sensitive, or evicted transcript reasons; never masquerades as a successful query with an empty string.
fn content_unavailable_label(reason: &CommandBlockContentUnavailable) -> String {
    match reason {
        CommandBlockContentUnavailable::NotCaptured => {
            crate::locale::text("输出未采集", "Output was not captured").to_string()
        }
        CommandBlockContentUnavailable::SensitiveOrUnsafe => crate::locale::text(
            "输出因安全规则不可用",
            "Output is unavailable due to safety rules",
        )
        .to_string(),
        CommandBlockContentUnavailable::WriteNotAcknowledged => crate::locale::text(
            "命令输入未确认，输出未关联",
            "Command input was not acknowledged; output is not associated",
        )
        .to_string(),
        CommandBlockContentUnavailable::Evicted => crate::locale::text(
            "输出已从有限缓冲中移除",
            "Output was evicted from the bounded buffer",
        )
        .to_string(),
        CommandBlockContentUnavailable::CaptureUnavailable => {
            crate::locale::text("输出转录当前不可用", "Output transcript is unavailable")
                .to_string()
        }
        CommandBlockContentUnavailable::Incomplete(reason) => crate::locale::text(
            format!("输出不完整 · {reason}"),
            format!("Output is incomplete · {reason}"),
        )
        .to_string(),
        CommandBlockContentUnavailable::QueryFailed(message) => message.clone(),
    }
}

/// Normalizes untrusted byte ranges so segments never split UTF-8 characters and overlapping hits are drawn only once.
pub fn normalized_text_segments(text: &str, ranges: &[TextHighlightRange]) -> Vec<TextSegment> {
    if text.is_empty() {
        return Vec::new();
    }

    let mut normalized = ranges
        .iter()
        .filter_map(|range| {
            if range.start_byte >= range.end_byte || range.start_byte >= text.len() {
                return None;
            }
            let start = previous_char_boundary(text, range.start_byte.min(text.len()));
            let end = next_char_boundary(text, range.end_byte.min(text.len()));
            (start < end).then_some(start..end)
        })
        .collect::<Vec<_>>();
    normalized.sort_by_key(|range| (range.start, range.end));

    let mut merged: Vec<std::ops::Range<usize>> = Vec::new();
    for range in normalized {
        if let Some(previous) = merged.last_mut()
            && range.start <= previous.end
        {
            previous.end = previous.end.max(range.end);
            continue;
        }
        merged.push(range);
    }

    let mut segments = Vec::with_capacity(merged.len().saturating_mul(2).saturating_add(1));
    let mut cursor = 0;
    for range in merged {
        if cursor < range.start {
            segments.push(TextSegment {
                text: text[cursor..range.start].to_owned(),
                highlighted: false,
            });
        }
        segments.push(TextSegment {
            text: text[range.clone()].to_owned(),
            highlighted: true,
        });
        cursor = range.end;
    }
    if cursor < text.len() {
        segments.push(TextSegment {
            text: text[cursor..].to_owned(),
            highlighted: false,
        });
    }
    segments
}

/// Clips display text safely on UTF-8 boundaries without changing real output or copy payload.
fn truncate_at_boundary(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let end = previous_char_boundary(text, max_bytes);
    format!("{}…", &text[..end])
}

/// Moves forward to a character boundary for safely trimming misaligned UTF-8 offsets.
fn previous_char_boundary(text: &str, mut offset: usize) -> usize {
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// Moves backward to a character boundary, ensuring hit ranges never produce illegal string slices.
fn next_char_boundary(text: &str, mut offset: usize) -> usize {
    while offset < text.len() && !text.is_char_boundary(offset) {
        offset += 1;
    }
    offset
}

/// Generates stable DOM keys, avoiding reliance on Debug formatting as UI identity.
fn block_dom_id(block_id: CommandBlockId) -> String {
    format!(
        "{}-{}-{}",
        block_id.session_generation, block_id.prompt_epoch, block_id.ordinal
    )
}

#[cfg(test)]
#[path = "../../../tests/unit/terminal_command_blocks.rs"]
mod tests;
