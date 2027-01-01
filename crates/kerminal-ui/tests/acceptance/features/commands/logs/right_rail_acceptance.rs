//! This is a dedicated entry for accessing production logs, intended only for use in isolation acceptance processes.
//!
//! @author kongweiguang

use gpui_kit::{Context, Window};
use kerminal_core::model::{
    commands::{CommandHistoryRecordRequest, CommandHistorySource, CommandHistoryTarget},
    identity::HostId,
    sessions::SessionOwner,
};
use kerminal_core::{AppError, sessions::UiSessionBinding};
use tokio_util::sync::CancellationToken;

use super::{HistoryFillStatus, LogsTarget, LogsView, logs_page_window};

const USER_SEED_COUNT: usize = 23;
const TOOL_SEED_COUNT: usize = 1;

#[derive(Default)]
pub(super) struct LogsAcceptanceState {
    generation: u64,
    seed: Option<SeedRun>,
}

struct SeedRun {
    generation: u64,
    run_id: String,
    prefix: String,
    binding: UiSessionBinding,
    target: LogsTarget,
    expected_count: usize,
    recorded_count: usize,
    phase: SeedPhase,
    error: Option<String>,
    cancellation: Option<CancellationToken>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SeedPhase {
    Pending,
    Complete,
    Failed,
}

pub struct RightRailAcceptanceLogsSnapshot {
    run_id: String,
    prefix: String,
    query: String,
    source: Option<CommandHistorySource>,
    page: usize,
    page_count: usize,
    page_size: usize,
    total_entries: usize,
    seeded_entries: usize,
    fill_confirmed: bool,
    entries: Vec<RightRailAcceptanceLogsEntry>,
}

pub struct RightRailAcceptanceLogsEntry {
    id: String,
    command: String,
    source: CommandHistorySource,
}

impl RightRailAcceptanceLogsSnapshot {
    /// Provide external acceptance for driver verification and regression, to avoid mistaking the snapshot from the previous run as the current result.
    ///
    /// @author kongweiguang
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    /// Ensure that the drives being inspected maintain consistent search, deletion, and cleanup policies, thereby avoiding the need to deal with irrelevant historical data.
    ///
    /// @author kongweiguang
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// The driver used for acceptance checks should apply the same conditions as those used for completed queries. This ensures that not only the database results are verified, but also the interface status is taken into consideration.
    ///
    /// @author kongweiguang
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Provide a way for the acceptance process to distinguish between source filtering settings and query texts. Ensure that source filtering actually takes effect on the production list.
    ///
    /// @author kongweiguang
    pub fn source(&self) -> Option<CommandHistorySource> {
        self.source
    }

    /// Use the 1-based page numbers provided in the production interface to easily verify the actual selections made after pagination operations.
    ///
    /// @author kongweiguang
    pub fn page(&self) -> usize {
        self.page
    }

    /// Based on the current search criteria and source filtering, the calculation boundary is determined. This ensures that the number of pages and their distribution change accordingly with the results.
    ///
    /// @author kongweiguang
    pub fn page_count(&self) -> usize {
        self.page_count
    }

    /// Read-back the actual layout capacity. Acceptance cannot continue to hardcode the eight pagination contracts for all windows.
    ///
    /// @author kongweiguang
    pub fn page_size(&self) -> usize {
        self.page_size
    }

    /// Count the number of results for each page, avoiding misinterpreting the number of rows on the current page as the total number of results.
    ///
    /// @author kongweiguang
    pub fn total_entries(&self) -> usize {
        self.total_entries
    }

    /// Read-back the number of successful history service confirmations to prevent misidentifying seeds that are skipped by the policy or partially failed as successfully written.
    ///
    /// @author kongweiguang
    pub fn seeded_entries(&self) -> usize {
        self.seeded_entries
    }

    /// Read-back the production feedback to ensure that passive capacity rebalancing does not result in the loss of successful fill notifications.
    ///
    /// @author kongweiguang
    pub fn fill_confirmed(&self) -> bool {
        self.fill_confirmed
    }

    /// Only the acceptance fields of the current page are exposed, allowing the driver to verify the actual list and limit deletions to only those records that are visible.
    ///
    /// @author kongweiguang
    pub fn entries(&self) -> &[RightRailAcceptanceLogsEntry] {
        &self.entries
    }
}

impl RightRailAcceptanceLogsEntry {
    /// It is used solely to associate the deletion operation with the currently visible records. This prevents unnecessary operations using list indices or old target IDs.
    ///
    /// @author kongweiguang
    pub fn id(&self) -> &str {
        &self.id
    }

    /// It is used to verify prefix-based searches and source-based pagination mechanisms. It ensures that only the necessary command texts are exposed during read operations.
    ///
    /// @author kongweiguang
    pub fn command(&self) -> &str {
        &self.command
    }

    /// Used to compare User/Tool samples with filter results. It is not required for the drive to read all historical data.
    ///
    /// @author kongweiguang
    pub fn source(&self) -> CommandHistorySource {
        self.source
    }
}

impl LogsAcceptanceState {
    /// When the target changes or the right rail is hidden, any pending writes to the seed will be invalidated, as the writeback process is tied to a single pane.
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_pending(&mut self, reason: &str) -> bool {
        let Some(seed) = self.seed.as_mut() else {
            return false;
        };
        if seed.phase != SeedPhase::Pending {
            return false;
        }
        if let Some(cancellation) = seed.cancellation.take() {
            cancellation.cancel();
        }
        seed.phase = SeedPhase::Failed;
        seed.error = Some(reason.to_owned());
        true
    }
}

impl LogsView {
    /// Write the unique fixture prefix using CommandsService, and associate each record with a verified, accessible SSH panel.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_seed_history(
        &mut self,
        run_id: &str,
        binding: &UiSessionBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        validate_run_id(run_id)?;
        let target = self.acceptance_target(binding)?.clone();
        if let Some(seed) = self.acceptance.seed.as_ref() {
            if seed.run_id == run_id {
                if seed.binding != *binding || seed.target != target {
                    return Err("同一验收 runId 已绑定到不同的 Logs target".to_owned());
                }
                return match seed.phase {
                    SeedPhase::Pending | SeedPhase::Complete => Ok(true),
                    SeedPhase::Failed => Err(seed
                        .error
                        .clone()
                        .unwrap_or_else(|| "右栏日志验收种子写入失败".to_owned())),
                };
            }
            if seed.phase == SeedPhase::Pending {
                return Err("另一个右栏日志验收种子仍在写入".to_owned());
            }
        }
        if self.loading || self.clear_target_in_flight.is_some() {
            return Err("命令历史仍有操作进行中，不能开始验收种子写入".to_owned());
        }

        let prefix = format!("rr-ui-{run_id}-");
        let requests = acceptance_seed_requests(&prefix, &target, binding)?;
        let generation = self.acceptance.generation.wrapping_add(1).max(1);
        self.acceptance.generation = generation;
        let cancellation = CancellationToken::new();
        self.acceptance.seed = Some(SeedRun {
            generation,
            run_id: run_id.to_owned(),
            prefix: prefix.clone(),
            binding: binding.clone(),
            target: target.clone(),
            expected_count: requests.len(),
            recorded_count: 0,
            phase: SeedPhase::Pending,
            error: None,
            cancellation: Some(cancellation.clone()),
        });

        self.cancel_read();
        self.generation = self.generation.wrapping_add(1).max(1);
        self.read_key = None;
        self.loaded_read_key = None;
        self.entries.clear();
        self.query_value = prefix.clone();
        self.query
            .update(cx, |input, cx| input.set_value(prefix, window, cx));
        self.source = None;
        self.page = 1;
        self.loading = true;
        self.error = None;
        self.status = None;
        cx.notify();

        let commands = self.commands.clone();
        let executor = self.executor.clone();
        let expected_count = requests.len();
        let binding = binding.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(
                    cancellation.clone(),
                    move |operation_cancellation| async move {
                        let mut recorded_count = 0;
                        for request in requests {
                            if operation_cancellation.is_cancelled() {
                                return Err(AppError::cancelled("右栏日志验收种子写入已取消"));
                            }
                            let result = commands.record_history(request).await?;
                            if !result.recorded {
                                return Err(AppError::invalid("右栏日志验收种子记录未写入"));
                            }
                            recorded_count += 1;
                        }
                        Ok(recorded_count)
                    },
                )
                .await;

            let _ = this.update(cx, |view, cx| {
                view.finish_acceptance_seed(
                    generation,
                    &target,
                    &binding,
                    expected_count,
                    result,
                    cx,
                );
            });
        })
        .detach();
        Ok(true)
    }

    /// Reports indicate that both seed writing and querying operations are complete. However, empty results can still be distinguished from incomplete operations. Additionally, some write errors are retained in the reports.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_seed_ready(
        &self,
        run_id: &str,
        binding: &UiSessionBinding,
    ) -> Result<bool, String> {
        let seed = self.acceptance_seed(run_id, binding)?;
        match seed.phase {
            SeedPhase::Pending => Ok(false),
            SeedPhase::Failed => Err(seed
                .error
                .clone()
                .unwrap_or_else(|| "右栏日志验收种子写入失败".to_owned())),
            SeedPhase::Complete => {
                if seed.recorded_count != seed.expected_count {
                    return Err("日志验收种子回执数量与预期不一致".to_owned());
                }
                if let Some(error) = self.error.as_ref() {
                    return Err(format!("日志历史查询失败：{error}"));
                }
                Ok(self.right_rail_acceptance_history_ready(binding))
            }
        }
    }

    /// Only records under the current run prefix are returned, to avoid the acceptance code accessing irrelevant command history.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_snapshot(
        &self,
        run_id: &str,
        binding: &UiSessionBinding,
    ) -> Result<RightRailAcceptanceLogsSnapshot, String> {
        let seed = self.acceptance_seed(run_id, binding)?;
        if seed.phase != SeedPhase::Complete {
            return Err("右栏日志验收种子尚未完成".to_owned());
        }
        if !self.right_rail_acceptance_history_ready(binding) {
            return Err("日志历史尚未完成当前查询".to_owned());
        }
        if self
            .entries
            .iter()
            .any(|entry| !entry.command.starts_with(&seed.prefix))
        {
            return Err("日志结果包含本次验收前缀之外的历史记录".to_owned());
        }

        let (page, start, end) = logs_page_window(self.page, self.entries.len(), self.page_size);
        let entries = self.entries[start..end]
            .iter()
            .map(|entry| RightRailAcceptanceLogsEntry {
                id: entry.id.clone(),
                command: entry.command.clone(),
                source: entry.source,
            })
            .collect();
        Ok(RightRailAcceptanceLogsSnapshot {
            run_id: seed.run_id.clone(),
            prefix: seed.prefix.clone(),
            query: self.query_value.clone(),
            source: self.source,
            page,
            page_count: self.entries.len().div_ceil(self.page_size).max(1),
            page_size: self.page_size,
            total_entries: self.entries.len(),
            seeded_entries: seed.recorded_count,
            fill_confirmed: matches!(
                self.fill_feedback.status,
                Some(HistoryFillStatus::Confirmed(_))
            ),
            entries,
        })
    }

    /// After synchronizing and retaining the input data, proceed to the production search modification interface. It is not possible to bypass the rules related to successful feedback and the expiration of focus tickets.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_set_query(
        &mut self,
        run_id: &str,
        binding: &UiSessionBinding,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let prefix = self.acceptance_mutation_prefix(run_id, binding)?;
        if !query.starts_with(&prefix) {
            return Err("验收搜索必须保留本次唯一历史前缀".to_owned());
        }
        self.ensure_acceptance_idle()?;
        if self.query_value == query {
            return Ok(());
        }
        self.query
            .update(cx, |input, cx| input.set_value(query.clone(), window, cx));
        self.set_query(query, cx);
        cx.notify();
        Ok(())
    }

    /// By resetting the regular pagination of Logs and modifying the source filtering through the cancelable reloading path.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_set_source(
        &mut self,
        run_id: &str,
        binding: &UiSessionBinding,
        source: Option<CommandHistorySource>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.acceptance_mutation_prefix(run_id, binding)?;
        self.ensure_acceptance_idle()?;
        self.set_source(source, cx);
        Ok(())
    }

    /// First, verify that the target page exists based on the actual layout capacity. Then, switch pages by following the logic for generating pagination boundaries.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_set_page(
        &mut self,
        run_id: &str,
        binding: &UiSessionBinding,
        page: usize,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.acceptance_mutation_prefix(run_id, binding)?;
        self.ensure_acceptance_idle()?;
        let page_count = self.entries.len().div_ceil(self.page_size).max(1);
        if !(1..=page_count).contains(&page) {
            return Err("右栏日志验收请求的页码超出当前结果范围".to_owned());
        }
        self.set_page(page, cx);
        Ok(())
    }

    /// Only the records that are currently visible and belong to this run prefix will be deleted by removing the corresponding paths.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_delete_entry(
        &mut self,
        run_id: &str,
        binding: &UiSessionBinding,
        entry_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let prefix = self.acceptance_mutation_prefix(run_id, binding)?;
        self.ensure_acceptance_idle()?;
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.id == entry_id && entry.command.starts_with(&prefix))
            .ok_or_else(|| "验收只能删除当前前缀下可见的日志记录".to_owned())?;
        let entry_id = entry.id.clone();
        self.delete_entry(&entry_id, cx);
        Ok(())
    }

    /// The production pane is used to clear the list only when “unique run” is the only filtering condition.
    ///
    /// @author kongweiguang
    pub(crate) fn right_rail_acceptance_clear_history(
        &mut self,
        run_id: &str,
        binding: &UiSessionBinding,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let prefix = self.acceptance_mutation_prefix(run_id, binding)?;
        self.ensure_acceptance_idle()?;
        if self.query_value != prefix || self.source.is_some() {
            return Err("清空验收历史前必须恢复唯一前缀搜索并移除来源筛选".to_owned());
        }
        self.clear_history(cx);
        Ok(())
    }

    /// Only asynchronous receipts from the current generation, pane, and activity state are accepted. This ensures that old writes do not overwrite new targets.
    ///
    /// @author kongweiguang
    fn finish_acceptance_seed(
        &mut self,
        generation: u64,
        target: &LogsTarget,
        binding: &UiSessionBinding,
        expected_count: usize,
        result: kerminal_core::AppResult<usize>,
        cx: &mut Context<Self>,
    ) {
        let Some(seed) = self.acceptance.seed.as_mut() else {
            return;
        };
        if seed.generation != generation || seed.phase != SeedPhase::Pending {
            return;
        }
        seed.cancellation = None;
        if self.target.as_ref() != Some(target)
            || target.binding() != binding
            || seed.binding != *binding
            || !self.active
        {
            seed.phase = SeedPhase::Failed;
            seed.error = Some("验收种子写入期间 Logs 目标或活动 pane 已变化".to_owned());
            return;
        }

        match result {
            Ok(recorded_count) if recorded_count == expected_count => {
                seed.recorded_count = recorded_count;
                seed.phase = SeedPhase::Complete;
                self.loading = false;
                self.error = None;
                self.reload_history(cx);
            }
            Ok(recorded_count) => {
                let error = format!("验收种子仅写入 {recorded_count}/{expected_count} 条历史记录");
                seed.recorded_count = recorded_count;
                seed.phase = SeedPhase::Failed;
                seed.error = Some(error.clone());
                self.loading = false;
                self.error = Some(error);
            }
            Err(error) => {
                let error = error.public_message().to_owned();
                seed.phase = SeedPhase::Failed;
                seed.error = Some(error.clone());
                self.loading = false;
                self.error = Some(error);
            }
        }
        cx.notify();
    }

    /// Only writing to logs that are currently active and have the same scope as the visible SSH pane is allowed.
    ///
    /// @author kongweiguang
    fn acceptance_target(&self, binding: &UiSessionBinding) -> Result<&LogsTarget, String> {
        if !self.active {
            return Err("Logs 工具当前未激活".to_owned());
        }
        let target = self
            .target
            .as_ref()
            .ok_or_else(|| "Logs 当前没有绑定 UI pane".to_owned())?;
        if target.binding() != binding {
            return Err("Logs binding 与 fixture pane 不一致".to_owned());
        }
        if target.target != CommandHistoryTarget::Ssh
            || target.scope.target != Some(CommandHistoryTarget::Ssh)
            || target.scope.remote_host_id.is_none()
        {
            return Err("日志验收只允许写入绑定到可信 SSH host 的 UI pane".to_owned());
        }
        let Some(pane_id) = target.scope.pane_id.as_ref() else {
            return Err("Logs pane scope 不完整".to_owned());
        };
        if !matches!(
            &binding.owner,
            SessionOwner::Ui { pane_id: owner_pane, .. } if owner_pane == pane_id
        ) {
            return Err("Logs pane scope 与 fixture binding owner 不一致".to_owned());
        }
        Ok(target)
    }

    /// Bind subsequent read and write operations to the same run, binding, and target. Requests that fail due to expiration or incorrect parameters will be rejected.
    ///
    /// @author kongweiguang
    fn acceptance_seed(
        &self,
        run_id: &str,
        binding: &UiSessionBinding,
    ) -> Result<&SeedRun, String> {
        let seed = self
            .acceptance
            .seed
            .as_ref()
            .ok_or_else(|| "右栏日志验收种子尚未启动".to_owned())?;
        if seed.run_id != run_id {
            return Err("右栏日志验收 runId 与当前种子不一致".to_owned());
        }
        if seed.binding != *binding || seed.target.binding() != binding {
            return Err("右栏日志验收种子属于不同 fixture binding".to_owned());
        }
        if self.target.as_ref() != Some(&seed.target) {
            return Err("右栏日志验收种子的 pane target 已发生变化".to_owned());
        }
        if !self.active {
            return Err("Logs 工具在验收过程中已停用".to_owned());
        }
        Ok(seed)
    }

    /// Return the unique command prefix used in this operation. This ensures that all acceptance filtering and write operations remain within the isolated record range.
    ///
    /// @author kongweiguang
    fn acceptance_mutation_prefix(
        &self,
        run_id: &str,
        binding: &UiSessionBinding,
    ) -> Result<String, String> {
        let seed = self.acceptance_seed(run_id, binding)?;
        if seed.phase != SeedPhase::Complete {
            return Err(seed
                .error
                .clone()
                .unwrap_or_else(|| "右栏日志验收种子尚未完成".to_owned()));
        }
        if !self.query_value.starts_with(&seed.prefix) {
            return Err("当前搜索已离开本次验收历史范围".to_owned());
        }
        Ok(seed.prefix.clone())
    }

    /// Serialize the acceptance actions to prevent incomplete queries, deletions, or clean-ups from overlapping with the next state check.
    ///
    /// @author kongweiguang
    fn ensure_acceptance_idle(&self) -> Result<(), String> {
        if self.loading || self.clear_target_in_flight.is_some() {
            return Err("日志历史仍有操作进行中".to_owned());
        }
        if let Some(error) = self.error.as_ref() {
            return Err(format!("日志历史当前不可操作：{error}"));
        }
        Ok(())
    }
}

/// Use the same pane scope used for querying and cleaning production logs to construct acceptance records.
///
/// @author kongweiguang
fn acceptance_seed_requests(
    prefix: &str,
    target: &LogsTarget,
    binding: &UiSessionBinding,
) -> Result<Vec<CommandHistoryRecordRequest>, String> {
    let (tab_id, pane_id) = match &binding.owner {
        SessionOwner::Ui { tab_id, pane_id } => (tab_id.clone(), pane_id.clone()),
        SessionOwner::Agent { .. } | SessionOwner::Mcp | SessionOwner::Service { .. } => {
            return Err("日志验收只允许来自 UI pane 的 binding".to_owned());
        }
    };
    let history_target = target
        .scope
        .target
        .ok_or_else(|| "Logs 历史 target scope 缺失".to_owned())?;
    let scope_pane_id = target
        .scope
        .pane_id
        .as_ref()
        .ok_or_else(|| "Logs 历史 pane scope 缺失".to_owned())?;
    if scope_pane_id != &pane_id || target.target != history_target {
        return Err("Logs target 与验收 pane scope 不一致".to_owned());
    }
    let remote_host_id: Option<HostId> = target.scope.remote_host_id.clone();
    let session_id = binding.session_id.clone();
    let pane_id = Some(pane_id);
    let tab_id = Some(tab_id);
    let mut requests = Vec::with_capacity(USER_SEED_COUNT + TOOL_SEED_COUNT);
    for index in 1..=USER_SEED_COUNT {
        requests.push(seed_request(
            format!("{prefix}user-{index:02}"),
            CommandHistorySource::User,
            history_target,
            session_id.clone(),
            pane_id.clone(),
            tab_id.clone(),
            remote_host_id.clone(),
        ));
    }
    for index in 1..=TOOL_SEED_COUNT {
        requests.push(seed_request(
            format!("{prefix}tool-{index:02}"),
            CommandHistorySource::Tool,
            history_target,
            session_id.clone(),
            pane_id.clone(),
            tab_id.clone(),
            remote_host_id.clone(),
        ));
    }
    if requests
        .iter()
        .any(|request| !request.command.starts_with(prefix))
    {
        return Err("右栏日志验收种子前缀构造不一致".to_owned());
    }
    Ok(requests)
}

/// Construct a non-sensitive command history record, and do not execute any commands in the remote session.
///
/// @author kongweiguang
fn seed_request(
    command: String,
    source: CommandHistorySource,
    target: CommandHistoryTarget,
    session_id: kerminal_core::model::identity::SessionId,
    pane_id: Option<kerminal_core::model::identity::PaneId>,
    tab_id: Option<kerminal_core::model::identity::TabId>,
    remote_host_id: Option<HostId>,
) -> CommandHistoryRecordRequest {
    CommandHistoryRecordRequest {
        command,
        source,
        target,
        record: Some(true),
        session_id: Some(session_id),
        pane_id,
        tab_id,
        profile_id: None,
        remote_host_id,
        cwd: None,
        shell: None,
    }
}

/// Limit the character set of the run ID, ensuring that the prefix remains stable and can be used for historical queries.
///
/// @author kongweiguang
fn validate_run_id(run_id: &str) -> Result<(), String> {
    if run_id.is_empty()
        || run_id.len() > 64
        || !run_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err("右栏日志验收 runId 只能包含 1 至 64 个 ASCII 字母、数字或连字符".to_owned());
    }
    Ok(())
}
