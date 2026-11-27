//! Workspace 的纯领域模型与递归终端布局操作。
//!
//! @author kongweiguang

use std::{collections::BTreeSet, fmt};

use serde::{Deserialize, Serialize};

use crate::identity::PaneId;

/// 与已保存 v3 workspace session 中方向字符串保持一致。
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SplitDirection {
    Horizontal,
    Vertical,
}

/// 焦点导航方向独立于分屏轴，调用方无需根据布局结构推断相邻 pane。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaneNavigationDirection {
    Up,
    Down,
    Left,
    Right,
}

/// v3 使用子 pane/split ID 作为键；保留键形状以便旧布局原样读写。
pub type SplitLayoutSizes = std::collections::BTreeMap<String, f64>;

/// 终端布局只保存结构和稳定 ID，不持有 GPUI Entity 或终端会话资源。
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TerminalLayoutNode {
    Pane {
        #[serde(rename = "paneId")]
        pane_id: PaneId,
    },
    Split {
        id: String,
        direction: SplitDirection,
        children: Vec<TerminalLayoutNode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sizes: Option<SplitLayoutSizes>,
    },
}

/// 布局命令拒绝悬空 pane 和非法比例，避免持久化后无法恢复的树形结构。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkspaceLayoutError {
    PaneNotFound(PaneId),
    DuplicatePane(PaneId),
    DuplicateSplit(String),
    InvalidStructure(String),
    SplitNotFound(String),
    InvalidSplitSizes(String),
}

impl fmt::Display for WorkspaceLayoutError {
    /// 提供可显示且不依赖 UI 的错误文本，供 application 层映射到产品消息。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PaneNotFound(id) => write!(formatter, "pane not found: {id}"),
            Self::DuplicatePane(id) => write!(formatter, "pane already exists: {id}"),
            Self::DuplicateSplit(id) => write!(formatter, "split already exists: {id}"),
            Self::InvalidStructure(reason) => {
                write!(formatter, "invalid workspace layout: {reason}")
            }
            Self::SplitNotFound(id) => write!(formatter, "split not found: {id}"),
            Self::InvalidSplitSizes(id) => write!(formatter, "invalid child sizes for split: {id}"),
        }
    }
}

impl std::error::Error for WorkspaceLayoutError {}

impl TerminalLayoutNode {
    /// 创建单 pane 初始布局，保持新 Tab 与 v3 的 `{ type: pane, paneId }` 一致。
    pub fn pane(pane_id: PaneId) -> Self {
        Self::Pane { pane_id }
    }

    /// 深度优先列出 pane ID，顺序稳定且与布局中的显示顺序相同。
    pub fn pane_ids(&self) -> Vec<PaneId> {
        let mut ids = Vec::new();
        self.collect_pane_ids(&mut ids);
        ids
    }

    /// 检查 pane 是否被布局树引用，避免调用方复制递归遍历规则。
    pub fn contains_pane(&self, pane_id: &PaneId) -> bool {
        match self {
            Self::Pane { pane_id: current } => current == pane_id,
            Self::Split { children, .. } => {
                children.iter().any(|child| child.contains_pane(pane_id))
            }
        }
    }

    /// 按实际分屏权重投影整棵树，选择方向上最近且正交投影重叠最多的叶子。
    ///
    /// @author kongweiguang
    pub fn adjacent_pane(
        &self,
        current: &PaneId,
        direction: PaneNavigationDirection,
    ) -> Option<PaneId> {
        self.validate().ok()?;
        let mut panes = Vec::new();
        project_panes(self, PaneRect::unit(), &mut panes);
        let origin = panes.iter().find(|(id, _)| id == current)?.1;
        let mut best: Option<(PaneId, f64, f64)> = None;
        for (id, rect) in panes {
            if &id == current {
                continue;
            }
            let (distance, overlap) = origin.distance_and_overlap(rect, direction);
            if distance < 0.0 || overlap <= 0.0 {
                continue;
            }
            if best
                .as_ref()
                .is_none_or(|(_, best_distance, best_overlap)| {
                    distance < *best_distance
                        || (distance == *best_distance && overlap > *best_overlap)
                })
            {
                best = Some((id, distance, overlap));
            }
        }
        best.map(|(id, _, _)| id)
    }

    /// 从叶子向上查找有目标方向相邻兄弟的最近同轴 split；正数扩大当前子树。
    ///
    /// `delta_percent` 是该 split 总权重的百分比；只改变相邻两项并各保留至少 10%。
    /// 若已有布局的这两项合计不足 20%，无法同时满足约束，返回比例错误而不改写。
    ///
    /// @author kongweiguang
    pub fn adjust_pane_split_ratio(
        &self,
        current: &PaneId,
        direction: PaneNavigationDirection,
        delta_percent: f64,
    ) -> Result<Option<Self>, WorkspaceLayoutError> {
        self.validate()?;
        if !self.contains_pane(current) {
            return Err(WorkspaceLayoutError::PaneNotFound(current.clone()));
        }
        if !delta_percent.is_finite() {
            return Err(WorkspaceLayoutError::InvalidStructure(
                "split adjustment must be finite".to_owned(),
            ));
        }
        let Some(next) = adjust_split_inner(self, current, direction, delta_percent)? else {
            return Ok(None);
        };
        next.validate()?;
        Ok(Some(next))
    }

    /// 验证可持久化结构，包含 split 唯一性和 child-size 映射而不只验证叶子 ID。
    pub fn validate(&self) -> Result<(), WorkspaceLayoutError> {
        validate_unique_pane_ids(self)
    }

    /// 在目标 pane 旁增加一个叶子；先拒绝重复 ID，防止两处渲染同一 session。
    pub fn split_pane(
        &self,
        target: &PaneId,
        new_pane: PaneId,
        direction: SplitDirection,
        split_id: impl Into<String>,
        before: bool,
    ) -> Result<Self, WorkspaceLayoutError> {
        self.validate()?;
        if self.contains_pane(&new_pane) {
            return Err(WorkspaceLayoutError::DuplicatePane(new_pane));
        }
        if !self.contains_pane(target) {
            return Err(WorkspaceLayoutError::PaneNotFound(target.clone()));
        }

        let split_id = split_id.into();
        if split_id.trim().is_empty() {
            return Err(WorkspaceLayoutError::InvalidStructure(
                "split ID cannot be empty".to_owned(),
            ));
        }
        if self.contains_split(&split_id) {
            return Err(WorkspaceLayoutError::DuplicateSplit(split_id));
        }
        let next = self.split_pane_inner(target, new_pane, direction, &split_id, before);
        next.validate()?;
        Ok(next)
    }

    /// 把新 pane 追加为目标的相邻兄弟，并要求其父 split 方向一致。
    ///
    /// 多目标分屏一次打开多个主机时，继续对来源做链式二分会把来源越压越窄；
    /// 这里复用同一层平铺 split 并保留既有比例，只有找不到同方向父 split 时才返回 None，
    /// 由调用方退回普通 `split_pane`，保持单目标分屏的既有几何语义。
    ///
    /// @author kongweiguang
    pub fn add_sibling_pane(
        &self,
        target: &PaneId,
        new_pane: PaneId,
        direction: SplitDirection,
        before: bool,
    ) -> Result<Option<Self>, WorkspaceLayoutError> {
        self.validate()?;
        if self.contains_pane(&new_pane) {
            return Err(WorkspaceLayoutError::DuplicatePane(new_pane));
        }
        if !self.contains_pane(target) {
            return Err(WorkspaceLayoutError::PaneNotFound(target.clone()));
        }
        let Some(next) = self.add_sibling_pane_inner(target, &new_pane, direction, before) else {
            return Ok(None);
        };
        next.validate()?;
        Ok(Some(next))
    }

    /// 只查找直接包含目标的父 split；深层子树方向不同时交给调用方决定，不跨层猜测布局意图。
    fn add_sibling_pane_inner(
        &self,
        target: &PaneId,
        new_pane: &PaneId,
        direction: SplitDirection,
        before: bool,
    ) -> Option<Self> {
        let Self::Split {
            id,
            direction: current_direction,
            children,
            sizes,
        } = self
        else {
            return None;
        };
        if let Some(index) = children
            .iter()
            .position(|child| matches!(child, Self::Pane { pane_id } if pane_id == target))
        {
            if *current_direction != direction {
                return None;
            }
            let insert_at = if before { index } else { index + 1 };
            let mut next_children = children.clone();
            next_children.insert(
                insert_at,
                Self::Pane {
                    pane_id: new_pane.clone(),
                },
            );
            let next_sizes = sizes
                .as_ref()
                .map(|sizes| extend_sizes_with_average(children, sizes, new_pane));
            return Some(Self::Split {
                id: id.clone(),
                direction: *current_direction,
                children: next_children,
                sizes: next_sizes,
            });
        }
        for (index, child) in children.iter().enumerate() {
            if !child.contains_pane(target) {
                continue;
            }
            let next_child = child.add_sibling_pane_inner(target, new_pane, direction, before)?;
            let mut next_children = children.clone();
            next_children[index] = next_child;
            // 子 split 的 ID 不变，父层比例键不受影响，无需重算。
            return Some(Self::Split {
                id: id.clone(),
                direction: *current_direction,
                children: next_children,
                sizes: sizes.clone(),
            });
        }
        None
    }

    /// 更新一个 splitter 的持久化比例；比例键必须与当前子节点完全匹配。
    pub fn resize_split(
        &self,
        split_id: &str,
        sizes: SplitLayoutSizes,
    ) -> Result<Self, WorkspaceLayoutError> {
        self.validate()?;
        let Some(children) = self.find_split_children(split_id) else {
            return Err(WorkspaceLayoutError::SplitNotFound(split_id.to_owned()));
        };
        if !valid_child_sizes(children, &sizes) {
            return Err(WorkspaceLayoutError::InvalidSplitSizes(split_id.to_owned()));
        }
        Ok(self.resize_split_inner(split_id, &sizes))
    }

    /// 删除 pane 并折叠只有一个 child 的 split，防止空容器残留在 v3 树中。
    pub fn remove_pane(&self, pane_id: &PaneId) -> Result<Option<Self>, WorkspaceLayoutError> {
        self.validate()?;
        if !self.contains_pane(pane_id) {
            return Err(WorkspaceLayoutError::PaneNotFound(pane_id.clone()));
        }
        let next = remove_pane_inner(self, pane_id);
        if let Some(layout) = &next {
            layout.validate()?;
        }
        Ok(next)
    }

    /// 在树结构不变的情况下交换两个 pane 的位置，比例保留在原来的布局槽位。
    pub fn swap_panes(
        &self,
        first: &PaneId,
        second: &PaneId,
    ) -> Result<Self, WorkspaceLayoutError> {
        self.validate()?;
        if !self.contains_pane(first) {
            return Err(WorkspaceLayoutError::PaneNotFound(first.clone()));
        }
        if !self.contains_pane(second) {
            return Err(WorkspaceLayoutError::PaneNotFound(second.clone()));
        }
        if first == second {
            return Ok(self.clone());
        }
        let next = swap_pane_ids(self, first, second);
        next.validate()?;
        Ok(next)
    }

    /// 检查 split ID 是否已用过；v3 把它作为父布局的 child-weight key。
    fn contains_split(&self, split_id: &str) -> bool {
        match self {
            Self::Pane { .. } => false,
            Self::Split { id, children, .. } => {
                id == split_id || children.iter().any(|child| child.contains_split(split_id))
            }
        }
    }

    /// 递归收集 pane ID；调用方提供缓冲区，避免每层 split 都创建临时 Vec。
    fn collect_pane_ids(&self, ids: &mut Vec<PaneId>) {
        match self {
            Self::Pane { pane_id } => ids.push(pane_id.clone()),
            Self::Split { children, .. } => {
                for child in children {
                    child.collect_pane_ids(ids);
                }
            }
        }
    }

    /// 仅变更命中的叶子；父 split 的比例键随被替换 child 一起迁移。
    fn split_pane_inner(
        &self,
        target: &PaneId,
        new_pane: PaneId,
        direction: SplitDirection,
        split_id: &str,
        before: bool,
    ) -> Self {
        match self {
            Self::Pane { pane_id } if pane_id == target => {
                let target = Self::Pane {
                    pane_id: pane_id.clone(),
                };
                let added = Self::Pane { pane_id: new_pane };
                let children = if before {
                    vec![added, target]
                } else {
                    vec![target, added]
                };
                Self::Split {
                    id: split_id.to_owned(),
                    direction,
                    children,
                    sizes: None,
                }
            }
            Self::Pane { .. } => self.clone(),
            Self::Split {
                id,
                direction: current_direction,
                children,
                sizes,
            } => {
                let next_children = children
                    .iter()
                    .map(|child| {
                        child.split_pane_inner(
                            target,
                            new_pane.clone(),
                            direction,
                            split_id,
                            before,
                        )
                    })
                    .collect::<Vec<_>>();
                let next_sizes = sizes
                    .as_ref()
                    .map(|map| rekey_sizes(children, &next_children, map));
                Self::Split {
                    id: id.clone(),
                    direction: *current_direction,
                    children: next_children,
                    sizes: next_sizes,
                }
            }
        }
    }

    /// 定位 split 的直接 child 集合，以便在不重建树的情况下校验比例键。
    fn find_split_children(&self, split_id: &str) -> Option<&[Self]> {
        match self {
            Self::Pane { .. } => None,
            Self::Split { id, children, .. } if id == split_id => Some(children),
            Self::Split { children, .. } => children
                .iter()
                .find_map(|child| child.find_split_children(split_id)),
        }
    }

    /// 仅更新唯一匹配节点的比例，避免重复 split ID 引发多处同时变更。
    fn resize_split_inner(&self, split_id: &str, sizes: &SplitLayoutSizes) -> Self {
        match self {
            Self::Pane { .. } => self.clone(),
            Self::Split {
                id,
                direction,
                children,
                sizes: current,
            } => Self::Split {
                id: id.clone(),
                direction: *direction,
                children: children
                    .iter()
                    .map(|child| child.resize_split_inner(split_id, sizes))
                    .collect(),
                sizes: if id == split_id {
                    Some(sizes.clone())
                } else {
                    current.clone()
                },
            },
        }
    }
}

/// 使用归一化矩形隔离几何计算，避免 UI 布局和物理像素影响焦点导航。
#[derive(Clone, Copy)]
struct PaneRect {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl PaneRect {
    /// 固定根矩形便于跨窗口大小比较各 pane 的距离和重叠。
    fn unit() -> Self {
        Self {
            left: 0.0,
            top: 0.0,
            right: 1.0,
            bottom: 1.0,
        }
    }

    /// 方向轴距离以边界计算，正交轴重叠排除仅在角落相接的 pane。
    fn distance_and_overlap(self, other: Self, direction: PaneNavigationDirection) -> (f64, f64) {
        match direction {
            PaneNavigationDirection::Left => (
                self.left - other.right,
                self.bottom.min(other.bottom) - self.top.max(other.top),
            ),
            PaneNavigationDirection::Right => (
                other.left - self.right,
                self.bottom.min(other.bottom) - self.top.max(other.top),
            ),
            PaneNavigationDirection::Up => (
                self.top - other.bottom,
                self.right.min(other.right) - self.left.max(other.left),
            ),
            PaneNavigationDirection::Down => (
                other.top - self.bottom,
                self.right.min(other.right) - self.left.max(other.left),
            ),
        }
    }
}

/// 将每层相对权重转换为矩形；按最大权重缩放后求和，避免合法大数求和溢出。
fn project_panes(node: &TerminalLayoutNode, rect: PaneRect, panes: &mut Vec<(PaneId, PaneRect)>) {
    match node {
        TerminalLayoutNode::Pane { pane_id } => panes.push((pane_id.clone(), rect)),
        TerminalLayoutNode::Split {
            direction,
            children,
            sizes,
            ..
        } => {
            let weights: Vec<f64> = children
                .iter()
                .map(|child| {
                    sizes
                        .as_ref()
                        .and_then(|map| map.get(layout_child_id(child)))
                        .copied()
                        .unwrap_or(1.0)
                })
                .collect();
            let max = weights.iter().copied().fold(0.0_f64, f64::max);
            let total: f64 = weights.iter().map(|weight| weight / max).sum();
            let mut start = match direction {
                SplitDirection::Horizontal => rect.left,
                SplitDirection::Vertical => rect.top,
            };
            let end = match direction {
                SplitDirection::Horizontal => rect.right,
                SplitDirection::Vertical => rect.bottom,
            };
            let length = end - start;
            for (index, (child, weight)) in children.iter().zip(weights).enumerate() {
                let next = if index + 1 == children.len() {
                    end
                } else {
                    start + length * (weight / max) / total
                };
                let child_rect = match direction {
                    SplitDirection::Horizontal => PaneRect {
                        left: start,
                        right: next,
                        ..rect
                    },
                    SplitDirection::Vertical => PaneRect {
                        top: start,
                        bottom: next,
                        ..rect
                    },
                };
                project_panes(child, child_rect, panes);
                start = next;
            }
        }
    }
}

/// 递归优先处理更深的可调整祖先，跨层返回时保持其它权重与子树原样。
fn adjust_split_inner(
    node: &TerminalLayoutNode,
    current: &PaneId,
    direction: PaneNavigationDirection,
    delta_percent: f64,
) -> Result<Option<TerminalLayoutNode>, WorkspaceLayoutError> {
    let TerminalLayoutNode::Split {
        id,
        direction: axis,
        children,
        sizes,
    } = node
    else {
        return Ok(None);
    };
    let Some(index) = children
        .iter()
        .position(|child| child.contains_pane(current))
    else {
        return Ok(None);
    };
    if let Some(updated) = adjust_split_inner(&children[index], current, direction, delta_percent)?
    {
        let mut next = children.clone();
        next[index] = updated;
        return Ok(Some(TerminalLayoutNode::Split {
            id: id.clone(),
            direction: *axis,
            children: next,
            sizes: sizes.clone(),
        }));
    }
    let (wanted_axis, before) = match direction {
        PaneNavigationDirection::Left => (SplitDirection::Horizontal, true),
        PaneNavigationDirection::Right => (SplitDirection::Horizontal, false),
        PaneNavigationDirection::Up => (SplitDirection::Vertical, true),
        PaneNavigationDirection::Down => (SplitDirection::Vertical, false),
    };
    if *axis != wanted_axis {
        return Ok(None);
    }
    let neighbor = if before {
        index.checked_sub(1)
    } else {
        (index + 1 < children.len()).then_some(index + 1)
    };
    let Some(neighbor) = neighbor else {
        return Ok(None);
    };
    let mut next_sizes = sizes.clone().unwrap_or_else(|| {
        children
            .iter()
            .map(|child| {
                (
                    layout_child_id(child).to_owned(),
                    1.0 / children.len() as f64,
                )
            })
            .collect()
    });
    let current_key = layout_child_id(&children[index]);
    let neighbor_key = layout_child_id(&children[neighbor]);
    let total: f64 = next_sizes.values().sum();
    let pair = next_sizes[current_key] + next_sizes[neighbor_key];
    let minimum = total * 0.1;
    if !total.is_finite() || !pair.is_finite() || minimum <= 0.0 || pair < 2.0 * minimum {
        return Err(WorkspaceLayoutError::InvalidSplitSizes(id.clone()));
    }
    let updated = (next_sizes[current_key] + total * (delta_percent.clamp(-100.0, 100.0) / 100.0))
        .clamp(minimum, pair - minimum);
    next_sizes.insert(current_key.to_owned(), updated);
    next_sizes.insert(neighbor_key.to_owned(), pair - updated);
    Ok(Some(TerminalLayoutNode::Split {
        id: id.clone(),
        direction: *axis,
        children: children.clone(),
        sizes: Some(next_sizes),
    }))
}

/// 子节点大小按稳定 ID 一一映射；非有限或非正值无法安全参与 flex 布局。
fn valid_child_sizes(children: &[TerminalLayoutNode], sizes: &SplitLayoutSizes) -> bool {
    if children.len() < 2 || sizes.len() != children.len() {
        return false;
    }
    children.iter().all(|child| {
        sizes
            .get(layout_child_id(child))
            .is_some_and(|size| size.is_finite() && *size > 0.0)
    })
}

/// 返回与旧 workspace session 一致的 child map 键。
fn layout_child_id(child: &TerminalLayoutNode) -> &str {
    match child {
        TerminalLayoutNode::Pane { pane_id } => pane_id.as_str(),
        TerminalLayoutNode::Split { id, .. } => id,
    }
}

/// 按 child 的树槽位构造新比例表，避免交换两个 ID 时覆盖对方原始权重。
fn rekey_sizes(
    old_children: &[TerminalLayoutNode],
    new_children: &[TerminalLayoutNode],
    old_sizes: &SplitLayoutSizes,
) -> SplitLayoutSizes {
    old_children
        .iter()
        .zip(new_children)
        .filter_map(|(old, new)| {
            old_sizes
                .get(layout_child_id(old))
                .map(|weight| (layout_child_id(new).to_owned(), *weight))
        })
        .collect()
}

/// 追加兄弟时以既有权重均值分配新 pane，保持旧分隔位置的比例关系；缺省权重继续均分。
fn extend_sizes_with_average(
    old_children: &[TerminalLayoutNode],
    old_sizes: &SplitLayoutSizes,
    new_pane: &PaneId,
) -> SplitLayoutSizes {
    let mut next = old_children
        .iter()
        .filter_map(|child| {
            old_sizes
                .get(layout_child_id(child))
                .map(|weight| (layout_child_id(child).to_owned(), *weight))
        })
        .collect::<SplitLayoutSizes>();
    let count = next.len().max(1) as f64;
    let average = next.values().copied().sum::<f64>() / count;
    let weight = if average.is_finite() && average > 0.0 {
        average
    } else {
        1.0
    };
    next.insert(new_pane.as_str().to_owned(), weight);
    next
}

/// 删除单一叶子后收缩 split，并将 surviving child 的权重键重映射到新树槽位。
fn remove_pane_inner(node: &TerminalLayoutNode, pane_id: &PaneId) -> Option<TerminalLayoutNode> {
    match node {
        TerminalLayoutNode::Pane { pane_id: current } if current == pane_id => None,
        TerminalLayoutNode::Pane { .. } => Some(node.clone()),
        TerminalLayoutNode::Split {
            id,
            direction,
            children,
            sizes,
        } => {
            let survivors = children
                .iter()
                .filter_map(|child| remove_pane_inner(child, pane_id).map(|next| (child, next)))
                .collect::<Vec<_>>();
            match survivors.len() {
                0 => None,
                1 => survivors.into_iter().next().map(|(_, child)| child),
                _ => {
                    let next_sizes = sizes.as_ref().map(|old_sizes| {
                        survivors
                            .iter()
                            .filter_map(|(old, new)| {
                                old_sizes
                                    .get(layout_child_id(old))
                                    .map(|weight| (layout_child_id(new).to_owned(), *weight))
                            })
                            .collect()
                    });
                    Some(TerminalLayoutNode::Split {
                        id: id.clone(),
                        direction: *direction,
                        children: survivors.into_iter().map(|(_, child)| child).collect(),
                        sizes: next_sizes,
                    })
                }
            }
        }
    }
}

/// 交换 pane ID 时保持空间权重属于布局槽位，随后按新 child ID 重建比例键。
fn swap_pane_ids(node: &TerminalLayoutNode, first: &PaneId, second: &PaneId) -> TerminalLayoutNode {
    match node {
        TerminalLayoutNode::Pane { pane_id } if pane_id == first => TerminalLayoutNode::Pane {
            pane_id: second.clone(),
        },
        TerminalLayoutNode::Pane { pane_id } if pane_id == second => TerminalLayoutNode::Pane {
            pane_id: first.clone(),
        },
        TerminalLayoutNode::Pane { .. } => node.clone(),
        TerminalLayoutNode::Split {
            id,
            direction,
            children,
            sizes,
        } => {
            let next_children = children
                .iter()
                .map(|child| swap_pane_ids(child, first, second))
                .collect::<Vec<_>>();
            let next_sizes = sizes
                .as_ref()
                .map(|map| rekey_sizes(children, &next_children, map));
            TerminalLayoutNode::Split {
                id: id.clone(),
                direction: *direction,
                children: next_children,
                sizes: next_sizes,
            }
        }
    }
}

/// 验证 pane/split ID、split 结构和比例映射；恢复 v3 数据时拒绝无法安全重绘的树。
pub fn validate_unique_pane_ids(layout: &TerminalLayoutNode) -> Result<(), WorkspaceLayoutError> {
    let mut pane_ids = BTreeSet::new();
    let mut split_ids = BTreeSet::new();
    validate_node(layout, &mut pane_ids, &mut split_ids)
}

/// 递归验证所有不变量，使 resize/split/restore 共用一套持久化边界。
fn validate_node(
    node: &TerminalLayoutNode,
    pane_ids: &mut BTreeSet<PaneId>,
    split_ids: &mut BTreeSet<String>,
) -> Result<(), WorkspaceLayoutError> {
    match node {
        TerminalLayoutNode::Pane { pane_id } => {
            if !pane_ids.insert(pane_id.clone()) {
                return Err(WorkspaceLayoutError::DuplicatePane(pane_id.clone()));
            }
        }
        TerminalLayoutNode::Split {
            id,
            children,
            sizes,
            ..
        } => {
            if id.trim().is_empty() {
                return Err(WorkspaceLayoutError::InvalidStructure(
                    "split ID cannot be empty".to_owned(),
                ));
            }
            if !split_ids.insert(id.clone()) {
                return Err(WorkspaceLayoutError::DuplicateSplit(id.clone()));
            }
            if children.len() < 2 {
                return Err(WorkspaceLayoutError::InvalidStructure(format!(
                    "split {id} must contain at least two children"
                )));
            }
            let mut child_ids = BTreeSet::new();
            for child in children {
                // Report globally duplicated identities precisely before checking a sibling-key collision.
                validate_node(child, pane_ids, split_ids)?;
                if !child_ids.insert(layout_child_id(child).to_owned()) {
                    return Err(WorkspaceLayoutError::InvalidStructure(format!(
                        "split {id} has ambiguous child IDs"
                    )));
                }
            }
            if sizes
                .as_ref()
                .is_some_and(|sizes| !valid_child_sizes(children, sizes))
            {
                return Err(WorkspaceLayoutError::InvalidSplitSizes(id.clone()));
            }
        }
    }
    Ok(())
}
