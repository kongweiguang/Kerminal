//! 扩展页面纯数据模型、状态判定与列表/详情投影辅助。
//!
//! 将规则判定与视图模型从异步编排和 GPUI 绘制中剥离，便于单元测试直接验证
//! 选择优先级、drop-in 安全门禁、版本投影和空态分类。
//!
//! @author kongweiguang

use crate::plugins::tools::ToolIcon;
use crate::theme::ThemeTokens;
use gpui_kit::{Hsla, SharedString, assets::IconName};
use kerminal_application::extensions::{
    CatalogIdentity, CatalogPlugin, CatalogSelection, DropInInspection, ExtensionChange,
    ExtensionIcon, ExtensionsOverview, InstallProgress, InstalledPluginView,
    LocalPackageInspection, PendingPluginOperation,
};
use kerminal_domain::plugins::{PluginId, PluginInstallStatus};
use kerminal_plugin_protocol::Platform;
use std::{path::PathBuf, sync::Arc};

/// 单次绘制最多补取多少条市场图标。
///
/// 目录可能包含数千个条目，但图标只是辅助识别信息：无上限地预取会把一次滚动
/// 变成成百上千个网络请求，并让列表长时间停留在占位图标上。安装记录始终全量
/// 读取，目录条目只补前若干条；加载失败或超出预算的条目统一显示 Puzzle，
/// 不会阻塞列表，也不会因图标迟到改变行高。
pub(super) const MAX_CATALOG_ICON_PREFETCH: usize = 32;

/// 列表筛选只影响目录组的可见性，不改变安装状态或选中身份。
///
/// 统一列表不再有市场/已安装两种阅读模式；分类只收窄“可安装”目录组，
/// 已安装与待重启组始终完整可见，避免筛选把本地管理入口藏起来。
///
/// @author kongweiguang
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct Filter {
    pub(super) category: Option<String>,
}

/// 选择来源：目录、安装记录或 pending 行按目录与记录规则投影。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SelectedEntry {
    Plugin(PluginId),
}

impl SelectedEntry {
    /// 列表、README 回执与详情查询只需要稳定身份，来源由调用方另行判断。
    pub(super) fn id(&self) -> &PluginId {
        match self {
            Self::Plugin(id) => id,
        }
    }
}

/// 详情页签：把概览说明、权限声明和扩展元信息分栏展示，
/// 避免把所有信息堆在顶部固定区挤占正文阅读空间。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum DetailTab {
    #[default]
    Overview,
    Permissions,
    Info,
}

impl DetailTab {
    /// TabBar 按连续下标选中；保持显式映射避免依赖枚举底层序数。
    pub(super) fn index(self) -> usize {
        match self {
            Self::Overview => 0,
            Self::Permissions => 1,
            Self::Info => 2,
        }
    }

    /// 下标越界时回退概览，避免异常点击把详情带入未知页签。
    pub(super) fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Permissions,
            2 => Self::Info,
            _ => Self::Overview,
        }
    }
}

/// 未经市场审核的文件、不可逆数据删除与未确认 drop-in 必须经过明确确认。
#[derive(Clone)]
pub(super) enum Confirmation {
    File(PathBuf, LocalPackageInspection),
    Install(CatalogSelection),
    /// 批量更新在确认时冻结整份计划：同一目录身份与逐项目标版本一次确认，
    /// 执行阶段不再重新解析目录，避免确认后静默换包或换版本。
    BatchUpdate(BatchUpdatePlan),
    DeleteData(PluginId),
    /// 手动投放记录在确认时仍绑定观察到的指纹与修订，目录被替换就不能继续。
    DropIn(DropInInspection),
}

/// 单项与批量共用同一可更新判定后的候选，界面只负责展示与冻结。
#[derive(Clone, Debug)]
pub(super) struct UpdateCandidate {
    pub(super) id: PluginId,
    pub(super) name: String,
    pub(super) from: String,
    pub(super) selection: CatalogSelection,
    /// 完全访问在确认弹层逐项标出；清单权限只是声明，不是沙箱。
    pub(super) full_access: bool,
}

/// 批量计划一旦确认就不可变；重试必须重新计算候选并重新确认，不能重放旧身份。
#[derive(Clone, Debug)]
pub(super) struct BatchUpdatePlan {
    pub(super) items: Vec<UpdateCandidate>,
}

/// 批量停止原因保留到收尾，反馈才能区分已提交、未知与未处理。
#[derive(Clone, Debug)]
pub(super) struct BatchFailure {
    pub(super) id: PluginId,
    pub(super) name: String,
    pub(super) reason: String,
    /// 提交结果未知（含执行器外层失败），必须回读后才能重新开放写入。
    pub(super) unknown: bool,
    /// 安装已返回成功，但随后的权威回读失败；该项已提交事实不能丢。
    pub(super) committed: bool,
}

/// 批量执行中的当前项；行内进度与工具栏活动槽都从这里取同一事实。
#[derive(Clone, Debug)]
pub(super) struct BatchProgress {
    pub(super) index: usize,
    pub(super) total: usize,
    pub(super) id: PluginId,
}

/// 在途写操作的阶段分类；为详情头部与操作按钮提供清晰忙态文案，不暴露在未提交状态外。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WriteStage {
    Enabling,
    Disabling,
    Uninstalling,
    ConfirmingDropIn,
    DeletingData,
    InstallingFile,
    InstallingCatalog,
    BatchUpdating,
}

impl WriteStage {
    /// 将写阶段映射为本地化状态文案，确保按钮和详情头部提示口径一致。
    ///
    /// @author kongweiguang
    pub(super) fn label(self) -> SharedString {
        match self {
            Self::Enabling => crate::locale::text("正在启用…", "Enabling…"),
            Self::Disabling => crate::locale::text("正在禁用…", "Disabling…"),
            Self::Uninstalling => crate::locale::text("正在提交卸载…", "Submitting uninstall…"),
            Self::ConfirmingDropIn => {
                crate::locale::text("正在确认并启用…", "Confirming and enabling…")
            }
            Self::DeletingData => crate::locale::text("正在删除数据…", "Deleting data…"),
            Self::InstallingFile => {
                crate::locale::text("正在安装本地包…", "Installing local package…")
            }
            Self::InstallingCatalog => crate::locale::text("正在安装…", "Installing…"),
            Self::BatchUpdating => crate::locale::text("正在批量更新…", "Updating extensions…"),
        }
    }
}

/// 记录当前在途写操作归属的扩展与阶段；写入收尾即清零。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ActiveWrite {
    pub(super) id: PluginId,
    pub(super) stage: WriteStage,
}

/// 图标队列中的单项请求：已安装插件读取包内图标，市场条目读取目录图标。
#[derive(Clone)]
pub(super) enum IconJob {
    Installed(PluginId),
    Catalog(PluginId),
}

/// 已完成读取的图标结果；`None` 是“确认没有可渲染图标”，不是未读取。
pub(super) enum IconLoaded {
    Installed(Option<ExtensionIcon>),
    Catalog(Option<Arc<[u8]>>),
}

#[derive(Clone)]
pub(super) enum Operation {
    Install(CatalogSelection),
    /// 整份计划一次确认后串行执行；重试必须重新计算，不重放这里的旧计划。
    BatchUpdate(BatchUpdatePlan),
    File(PathBuf, LocalPackageInspection),
    Change(ExtensionChange),
    /// 确认使用观察时冻结的指纹；目录内容变化则视为冲突而不是重试。
    ConfirmDropIn {
        id: PluginId,
        fingerprint: String,
    },
    Delete(PluginId),
}

/// 重试意图同时保留操作与反馈来源，避免跨记录误挂失败提示。
#[derive(Clone)]
pub(super) struct RetryOperation {
    pub(super) operation: Operation,
    pub(super) feedback: Option<SelectedEntry>,
}

/// drop-in 行与详情共用的语义状态；与本地化文案分离，便于测试和复用。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DropInState {
    PendingConfirmation,
    Ready,
    Missing,
    Corrupt,
    Unsupported,
}

/// 详情动作策略集中判定：未确认 drop-in 暴露确认入口，其余沿用现有管理入口或不可用卸载入口。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StoredActionsPolicy {
    ConfirmDropIn,
    Unavailable,
    Manage,
}

/// 空态必须区分“状态未知”“仍在读取”“搜索无匹配”“分类无匹配”“目录失败”和真实空列表；
/// 把失败或过滤结果说成“暂无扩展”会误导用户。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum EmptyStateKind {
    SearchNoMatch,
    StateUnknown,
    StateReading,
    CatalogUnavailable,
    CatalogReading,
    CategoryEmpty(String),
    Empty,
}

/// 行数据只描述当前条目，按钮动作在渲染时绑定，保证内容、筛选与安装状态共用一个来源。
#[derive(Clone)]
pub(super) struct ExtensionRow {
    pub(super) element_key: String,
    pub(super) selection: SelectedEntry,
    /// 行首固定图标槽的内容；未加载或读取失败时由投影统一回退 Puzzle。
    pub(super) icon: ToolIcon,
    pub(super) name: String,
    pub(super) description: String,
    pub(super) progress: Option<String>,
    pub(super) status: Option<(SharedString, RowTone)>,
    pub(super) action: Option<ExtensionRowAction>,
    pub(super) installing: bool,
    pub(super) cancel_enabled: bool,
    pub(super) selected: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RowGroup {
    Market,
    External,
    Pending,
    OrphanData,
}

impl RowGroup {
    /// 原生验收与快照使用稳定字符串，不把本地化组标题当选择器。
    pub(super) fn acceptance_kind(self) -> &'static str {
        match self {
            RowGroup::External => "installed",
            RowGroup::Pending => "pending",
            RowGroup::Market => "market",
            RowGroup::OrphanData => "orphan-data",
        }
    }
}

/// 列表条目把组标题和行合成同一序列：渲染、键盘移动与滚动定位消费同一份索引。
///
/// @author kongweiguang
#[derive(Clone)]
pub(super) enum ListEntry {
    Header {
        group: RowGroup,
        count: usize,
    },
    /// 行结构远大于标题，装箱让条目向量按指针移动。
    Row(Box<ExtensionRow>),
}

/// 行内快捷动作目标：安装/更新目录扩展，或清理已彻底卸载扩展的残留数据。
///
/// @author kongweiguang
#[derive(Clone)]
pub(super) enum ExtensionRowActionKind {
    Install(CatalogSelection),
    DeleteData(PluginId),
}

/// 安装动作绑定已选中的受信目录版本，清理动作绑定孤儿数据扩展身份，渲染后不重算目标。
#[derive(Clone)]
pub(super) struct ExtensionRowAction {
    pub(super) label: SharedString,
    pub(super) kind: ExtensionRowActionKind,
    pub(super) disabled: bool,
}

/// 行状态只使用语义角色，不用颜色单独承载含义。
#[derive(Clone, Copy)]
pub(super) enum RowTone {
    Muted,
    Warning,
    Error,
}

impl RowTone {
    /// 将语义色调映射到当前主题令牌，确保深浅主题与全部色板对比度一致。
    pub(super) fn color(self, theme: ThemeTokens) -> Hsla {
        match self {
            RowTone::Muted => theme.muted,
            RowTone::Warning => theme.warning,
            RowTone::Error => theme.error,
        }
    }
}

/// 反馈归属默认按插件记录来源投影。
///
/// @author kongweiguang
pub(super) fn operation_entry(operation: &Operation) -> Option<SelectedEntry> {
    match operation {
        Operation::Install(selection) => Some(SelectedEntry::Plugin(selection.id.clone())),
        Operation::BatchUpdate(_) => None,
        Operation::File(_, inspection) => Some(SelectedEntry::Plugin(inspection.id.clone())),
        Operation::Change(change) => match change {
            ExtensionChange::Enable(id)
            | ExtensionChange::Disable(id)
            | ExtensionChange::Uninstall(id)
            | ExtensionChange::RemoveMissingRecord(id) => Some(SelectedEntry::Plugin(id.clone())),
        },
        Operation::ConfirmDropIn { id, .. } => Some(SelectedEntry::Plugin(id.clone())),
        Operation::Delete(id) => Some(SelectedEntry::Plugin(id.clone())),
    }
}

/// 已安装版本和目录版本只按语义版本比较，不使用字符串排序。
///
/// 选择同时冻结当前验签目录身份；没有真实目录时返回 None，避免构造无快照绑定的目标。
///
/// @author kongweiguang
pub(super) fn selection(
    plugin: &CatalogPlugin,
    host_api: &str,
    identity: Option<&CatalogIdentity>,
) -> Option<CatalogSelection> {
    let identity = identity?.clone();
    let platform = Platform::current()?;
    let version = plugin
        .versions
        .iter()
        .filter(|version| {
            version.compatible_with(host_api).unwrap_or(false)
                && version
                    .assets
                    .iter()
                    .any(|asset| asset.platform == platform || asset.platform == Platform::Any)
        })
        .max_by(|a, b| a.version.as_semver().cmp(b.version.as_semver()))?;
    let asset = version
        .assets
        .iter()
        .find(|asset| asset.platform == platform)
        .or_else(|| {
            version
                .assets
                .iter()
                .find(|asset| asset.platform == Platform::Any)
        })?;
    Some(CatalogSelection {
        id: plugin.id.clone(),
        version: version.version.clone(),
        platform: asset.platform,
        identity,
    })
}

/// 本地化信息缺失时稳定回退英文或插件 ID，不能假设所有市场条目都有中文。
pub(super) fn label<'a>(
    map: &'a std::collections::BTreeMap<String, String>,
    fallback: &'a str,
) -> &'a str {
    let (preferred, fallback_language) = match crate::locale::current_language() {
        crate::locale::UiLanguage::ZhCn => ("zh-CN", "en"),
        crate::locale::UiLanguage::EnUs => ("en", "zh-CN"),
    };
    map.get(preferred)
        .or_else(|| {
            if preferred == "en" {
                map.get("en-US")
            } else {
                map.get("zh")
            }
        })
        .or_else(|| map.get(fallback_language))
        .or_else(|| {
            if fallback_language == "en" {
                map.get("en-US")
            } else {
                map.get("zh")
            }
        })
        .map_or(fallback, String::as_str)
}

/// 已安装扩展计数，只统计外部插件安装记录（供验收快照使用）。
#[cfg(feature = "right-rail-acceptance")]
pub(super) fn installed_total(overview: Option<&ExtensionsOverview>) -> usize {
    overview.map_or(0, |overview| overview.installed.len())
}

/// 已在 `state.enabled` 中登记（无论启用还是停用）的扩展属于受管理记录，不得视为手动 drop-in。
///
/// @author kongweiguang
pub(super) fn is_registered_plugin(overview: Option<&ExtensionsOverview>, id: &PluginId) -> bool {
    overview.is_some_and(|overview| overview.state.enabled.contains_key(id))
}

/// 未确认的手动投放即使同 id 出现在市场目录，也必须由记录行提供确认入口；
/// 已在 `state.enabled` 登记为停用 (`false`) 的市场或本地扩展不能误判为未确认 drop-in。
///
/// @author kongweiguang
pub(super) fn unconfirmed_drop_in<'a>(
    overview: Option<&'a ExtensionsOverview>,
    id: &PluginId,
) -> Option<&'a InstalledPluginView> {
    let overview = overview?;
    if overview.state.enabled.contains_key(id) {
        return None;
    }
    overview.installed.get(id).filter(|installed| {
        !installed.enabled && !installed.dev_link && installed.status == PluginInstallStatus::Ready
    })
}

/// 记录状态来自磁盘与总览投影，观察结果补充当前磁盘证据。
///
/// @author kongweiguang
pub(super) fn drop_in_state(
    installed: &InstalledPluginView,
    inspection: Option<&DropInInspection>,
) -> DropInState {
    let status = inspection.map_or(installed.status, |value| value.status);
    match status {
        PluginInstallStatus::Ready if !installed.enabled && !installed.dev_link => {
            if inspection.is_some_and(drop_in_confirmable) {
                DropInState::PendingConfirmation
            } else {
                DropInState::Ready
            }
        }
        PluginInstallStatus::Ready => DropInState::Ready,
        PluginInstallStatus::Missing => DropInState::Missing,
        PluginInstallStatus::Corrupt => DropInState::Corrupt,
        PluginInstallStatus::Unsupported { .. } => DropInState::Unsupported,
    }
}

/// 只有就绪、具备指纹且尚未启用的观察结果能进入确认流程；损坏内容不能伪装成可确认。
///
/// @author kongweiguang
pub(super) fn drop_in_confirmable(inspection: &DropInInspection) -> bool {
    !inspection.enabled
        && inspection.status == PluginInstallStatus::Ready
        && inspection.fingerprint.is_some()
}

/// 依据磁盘状态与启用标志判定详情可执行动作；损坏/缺失/不支持状态仍保留卸载入口。
///
/// @author kongweiguang
pub(super) fn stored_actions_policy(
    installed: &InstalledPluginView,
    inspection: Option<&DropInInspection>,
) -> StoredActionsPolicy {
    match drop_in_state(installed, inspection) {
        DropInState::PendingConfirmation => StoredActionsPolicy::ConfirmDropIn,
        DropInState::Ready => StoredActionsPolicy::Manage,
        DropInState::Missing | DropInState::Corrupt | DropInState::Unsupported => {
            StoredActionsPolicy::Unavailable
        }
    }
}

/// 确认操作冻结观察时的指纹；缺少指纹不能构造可执行意图。
///
/// @author kongweiguang
pub(super) fn drop_in_confirmation_operation(inspection: &DropInInspection) -> Option<Operation> {
    if !drop_in_confirmable(inspection) {
        return None;
    }
    inspection
        .fingerprint
        .clone()
        .map(|fingerprint| Operation::ConfirmDropIn {
            id: inspection.id.clone(),
            fingerprint,
        })
}

/// 状态失败和读取中优先于搜索/分类文案；仅当目录仍在刷新时返回 `CatalogReading`，
/// 若首次刷新被取消或目录缺失但未在刷新，则落入提供“刷新目录 / 商店来源…”恢复按钮的 `CatalogUnavailable`，
/// 避免用户取消首次刷新后永久卡死在加载提示。
///
/// @author kongweiguang
pub(super) fn empty_state_kind(
    query: &str,
    category: Option<&str>,
    catalog_present: bool,
    catalog_error: bool,
    catalog_refreshing: bool,
    state_present: bool,
    state_error: bool,
) -> EmptyStateKind {
    if state_error {
        EmptyStateKind::StateUnknown
    } else if !state_present {
        EmptyStateKind::StateReading
    } else if !query.trim().is_empty() {
        EmptyStateKind::SearchNoMatch
    } else if catalog_refreshing && (!catalog_present || catalog_error) {
        EmptyStateKind::CatalogReading
    } else if catalog_error || !catalog_present {
        EmptyStateKind::CatalogUnavailable
    } else if let Some(category) = category {
        EmptyStateKind::CategoryEmpty(category.to_owned())
    } else {
        EmptyStateKind::Empty
    }
}

/// 可见条目里行的下标；组标题不参与方向键移动，但仍占据滚动序号。
///
/// @author kongweiguang
pub(super) fn row_entry_indices(entries: &[ListEntry]) -> Vec<usize> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| matches!(entry, ListEntry::Row(_)).then_some(index))
        .collect()
}

/// 非空组才写标题，空组完全消失；组顺序由调用方决定。
pub(super) fn push_group(entries: &mut Vec<ListEntry>, group: RowGroup, rows: Vec<ExtensionRow>) {
    if rows.is_empty() {
        return;
    }
    entries.push(ListEntry::Header {
        group,
        count: rows.len(),
    });
    entries.extend(rows.into_iter().map(|row| ListEntry::Row(Box::new(row))));
}

/// 待重启首次安装没有 installed 记录，单独成行展示已提交状态。
pub(super) fn pending_only_row(id: &PluginId, selected: bool) -> ExtensionRow {
    ExtensionRow {
        element_key: id.as_str().to_owned(),
        selection: SelectedEntry::Plugin(id.clone()),
        icon: ToolIcon::builtin(IconName::Puzzle),
        name: id.as_str().to_owned(),
        description: crate::locale::text(
            "安装已提交 · 重启后生效",
            "Installation submitted; restart required",
        )
        .to_string(),
        progress: None,
        status: Some((
            crate::locale::text("重启生效", "Restart required"),
            RowTone::Warning,
        )),
        action: None,
        installing: false,
        cancel_enabled: false,
        selected,
    }
}

/// 已彻底卸载生效但 `plugins/data/<id>` 或加密凭据仍残留的数据目录行；提供显式清理入口。
///
/// @author kongweiguang
pub(super) fn orphan_data_row(
    id: &PluginId,
    name: String,
    icon: ToolIcon,
    disabled: bool,
    selected: bool,
) -> ExtensionRow {
    ExtensionRow {
        element_key: id.as_str().to_owned(),
        selection: SelectedEntry::Plugin(id.clone()),
        icon,
        name,
        description: crate::locale::text(
            "已卸载，仍保留配置或数据目录",
            "Uninstalled; settings or data directory remains",
        )
        .to_string(),
        progress: None,
        status: None,
        action: Some(ExtensionRowAction {
            label: crate::locale::text("清理数据…", "Clean up…"),
            kind: ExtensionRowActionKind::DeleteData(id.clone()),
            disabled,
        }),
        installing: false,
        cancel_enabled: false,
        selected,
    }
}

/// 搜索同时匹配名称、身份、作者与描述；界面看到什么就能搜到什么。
pub(super) fn query_matches(query: &str, values: &[&str]) -> bool {
    query.is_empty()
        || values
            .iter()
            .any(|value| value.to_lowercase().contains(query))
}

/// 已安装记录的行状态；磁盘缺失与损坏优先于待重启标记。
///
/// @author kongweiguang
pub(super) fn installed_row_status(
    drop_state: Option<DropInState>,
    pending_change: bool,
    installed: &InstalledPluginView,
) -> (SharedString, RowTone) {
    match drop_state {
        Some(state @ (DropInState::Missing | DropInState::Corrupt | DropInState::Unsupported)) => {
            drop_in_status_label(state)
        }
        Some(DropInState::PendingConfirmation) if !pending_change => {
            drop_in_status_label(DropInState::PendingConfirmation)
        }
        _ if pending_change => (
            crate::locale::text("重启生效", "Restart required"),
            RowTone::Warning,
        ),
        _ => (
            if installed.enabled {
                crate::locale::text("已启用", "Enabled")
            } else {
                crate::locale::text("已禁用", "Disabled")
            },
            RowTone::Muted,
        ),
    }
}

/// 已安装记录的第二行说明来源与磁盘事实，避免只显示一个 ID。
///
/// @author kongweiguang
pub(super) fn installed_description(
    drop_state: Option<DropInState>,
    installed: &InstalledPluginView,
    catalog_description: Option<&str>,
) -> String {
    match drop_state {
        Some(DropInState::PendingConfirmation) => crate::locale::text(
            "手动放入，等待确认",
            "Manually added; awaiting confirmation",
        )
        .to_string(),
        _ if installed.dev_link => {
            crate::locale::text("开发链接扩展", "Dev-linked extension").to_string()
        }
        _ => catalog_description
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                crate::locale::text(
                    "本地安装或目录中不可用",
                    "Installed locally or unavailable in the catalog",
                )
                .to_string()
            }),
    }
}

/// drop-in 的磁盘证据在列表和详情使用同一组文案与色调，避免两处判断漂移。
///
/// @author kongweiguang
pub(super) fn drop_in_status_label(state: DropInState) -> (SharedString, RowTone) {
    match state {
        DropInState::PendingConfirmation => (
            crate::locale::text("待确认", "Needs confirmation"),
            RowTone::Warning,
        ),
        DropInState::Ready => (crate::locale::text("就绪", "Ready"), RowTone::Muted),
        DropInState::Missing => (
            crate::locale::text("文件缺失", "Files missing"),
            RowTone::Error,
        ),
        DropInState::Corrupt => (crate::locale::text("损坏", "Broken"), RowTone::Error),
        DropInState::Unsupported => (
            crate::locale::text("不受支持", "Unsupported"),
            RowTone::Muted,
        ),
    }
}

/// 分类筛选值保持目录原文。
pub(super) fn category_label(category: &str) -> SharedString {
    SharedString::from(category.to_owned())
}

/// 详情版本行先说明当前与可用版本，再补充重启状态，避免用户把待重启误当成已生效。
///
/// @author kongweiguang
pub(super) fn detail_version_line(
    available: Option<&CatalogSelection>,
    current: Option<&InstalledPluginView>,
    pending: Option<&PendingPluginOperation>,
) -> String {
    if let Some(change) = pending {
        return match change {
            PendingPluginOperation::Install { .. } => crate::locale::text(
                "安装已提交 · 重启后生效",
                "Installation submitted · Restart required",
            )
            .to_string(),
            PendingPluginOperation::Update { version } => {
                match (current.and_then(|item| item.version.as_ref()), version) {
                    (Some(current_ver), Some(to)) => crate::locale::text(
                        format!("当前 v{current_ver} · 更新至 v{to} 已提交 · 重启后生效"),
                        format!(
                            "Current v{current_ver} · Update to v{to} submitted · Restart required"
                        ),
                    )
                    .to_string(),
                    _ => crate::locale::text(
                        "更新已提交 · 重启后生效",
                        "Update submitted · Restart required",
                    )
                    .to_string(),
                }
            }
            PendingPluginOperation::Remove => {
                match current.and_then(|item| item.version.as_ref()) {
                    Some(current_ver) => crate::locale::text(
                        format!("当前 v{current_ver} · 变更已提交 · 重启后生效"),
                        format!("Current v{current_ver} · Change submitted · Restart required"),
                    )
                    .to_string(),
                    None => crate::locale::text(
                        "变更已提交 · 重启后生效",
                        "Change submitted · Restart required",
                    )
                    .to_string(),
                }
            }
        };
    }
    match (current.and_then(|item| item.version.as_ref()), available) {
        (Some(current_ver), Some(available)) => {
            if available.version.as_semver() > current_ver.as_semver() {
                format!("v{current_ver} → v{}", available.version)
            } else if &available.version == current_ver {
                format!("v{current_ver}")
            } else {
                crate::locale::text(
                    format!("当前 v{current_ver} · 目录 v{}", available.version),
                    format!("Current v{current_ver} · Catalog v{}", available.version),
                )
                .to_string()
            }
        }
        (Some(current_ver), None) => format!("v{current_ver}"),
        (None, Some(available)) => format!("v{}", available.version),
        (None, None) => {
            crate::locale::text("不支持当前平台", "Not supported on this platform").to_string()
        }
    }
}

/// 进度属于当前安装行；下载显示百分比与 MB，避免裸字节数难以判断规模。
pub(super) fn progress_label(progress: &InstallProgress) -> String {
    match progress {
        InstallProgress::Preparing => crate::locale::text("准备中", "Preparing").to_string(),
        InstallProgress::Downloading { received, total } => {
            let received_mb = *received as f64 / 1_048_576.0;
            if *total == 0 {
                crate::locale::text(
                    format!("下载中 · {received_mb:.1} MB"),
                    format!("Downloading · {received_mb:.1} MB"),
                )
                .to_string()
            } else {
                let percent = (*received as f64 / *total as f64 * 100.).round() as u32;
                let total_mb = *total as f64 / 1_048_576.0;
                crate::locale::text(
                    format!("下载中 · {percent}% · {received_mb:.1}/{total_mb:.1} MB"),
                    format!("Downloading · {percent}% · {received_mb:.1}/{total_mb:.1} MB"),
                )
                .to_string()
            }
        }
        InstallProgress::Verifying => crate::locale::text("校验中", "Verifying").to_string(),
        InstallProgress::Publishing => crate::locale::text("保存中", "Saving").to_string(),
    }
}

/// 权限原名始终可见，未知权限不被猜成安全能力。
pub(super) fn permission_description(permission: &str) -> SharedString {
    match permission {
        "ui.notify" => crate::locale::text("显示通知", "Show notifications"),
        "ui.dialog" => crate::locale::text(
            "显示确认和输入对话框",
            "Show confirmation and input dialogs",
        ),
        "ui.file-picker" => crate::locale::text("请求用户选择文件", "Ask the user to select files"),
        "clipboard.read" => crate::locale::text("读取剪贴板", "Read the clipboard"),
        "clipboard.write" => crate::locale::text("写入剪贴板", "Write to the clipboard"),
        "open-external" => {
            crate::locale::text("在浏览器打开 HTTPS 链接", "Open HTTPS links in the browser")
        }
        "hosts.read" => {
            crate::locale::text("读取不含凭据的主机列表", "Read hosts without credentials")
        }
        "terminal.write" => crate::locale::text(
            "向所选终端粘贴文本",
            "Paste text into the selected terminal",
        ),
        "events.subscribe" => crate::locale::text("订阅宿主事件", "Subscribe to host events"),
        "secrets" => {
            crate::locale::text("访问此插件的密钥槽", "Access this extension's secret slots")
        }
        "full-access" => crate::locale::text(
            "以当前用户权限运行",
            "Run with the current user's permissions",
        ),
        value if value.starts_with("network:") => {
            crate::locale::text("访问指定网络主机", "Access the specified network host")
        }
        _ => crate::locale::text(
            "查看扩展文档了解此权限",
            "See the extension documentation for this permission",
        ),
    }
}

/// 隔离窗口验收只暴露页面中已有的状态，不触发网络或修改插件。
#[cfg(feature = "right-rail-acceptance")]
#[derive(Clone, Debug, serde::Serialize)]
pub struct ExtensionsAcceptanceSnapshot {
    pub catalog_entries: usize,
    pub installed: usize,
    pub pending: usize,
    pub offline: bool,
    pub busy: bool,
    pub selected: Option<String>,
    pub error: Option<String>,
    /// 目录与状态失败分开暴露，验收可证明任一失败没有阻断另一侧。
    pub catalog_error: Option<String>,
    pub state_error: Option<String>,
    pub readme_error: Option<String>,
    pub confirmation_visible: bool,
    pub confirmation_kind: Option<&'static str>,
    pub confirmation_id: Option<String>,
    pub confirmation_permissions: Option<Vec<String>>,
    pub pending_restart: bool,
    /// 正文实测宽度：验收先等它降到单栏区间再点击行。
    pub content_width: Option<f32>,
    /// 窄窗详情是否处于“返回列表”态。
    pub back_to_list: bool,
    /// 统一列表的组顺序与计数。
    pub groups: Vec<ExtensionGroupSnapshot>,
    /// 批量更新候选数，不受搜索/分类影响。
    pub update_candidates: usize,
    /// 批量确认中冻结的逐项“id 旧版本→目标版本”。
    pub batch_items: Vec<String>,
    /// 批量执行中的当前项“序号/总数 id”。
    pub batch_progress: Option<String>,
    /// 真实生效来源地址。
    pub source_url: String,
    /// 来源弹层是否打开。
    pub source_dialog_open: bool,
    /// 来源保存/回读是否仍在进行。
    pub source_saving: bool,
    /// 来源保存或回读失败原因。
    pub source_error: Option<String>,
}

/// 验收只读取组标题投影，不复制分组规则。
#[cfg(feature = "right-rail-acceptance")]
#[derive(Clone, Debug, serde::Serialize)]
pub struct ExtensionGroupSnapshot {
    pub kind: &'static str,
    pub count: usize,
    pub collapsed: bool,
}
