//! Pure domain model and recursive terminal layout operations for Workspace.
//!
//! @author kongweiguang

use std::{collections::BTreeSet, fmt};

use serde::{Deserialize, Serialize};

use crate::model::identity::PaneId;

/// Consistent with the direction strings in a saved v3 workspace session.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SplitDirection {
    Horizontal,
    Vertical,
}

/// Focus navigation direction is independent of the split axis; callers need not infer adjacent panes from the layout structure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaneNavigationDirection {
    Up,
    Down,
    Left,
    Right,
}

/// v3 uses the child pane/split ID as the key; the key shape is preserved so old layouts read and write as-is.
pub type SplitLayoutSizes = std::collections::BTreeMap<String, f64>;

/// The terminal layout holds only structure and stable IDs, not GPUI Entities or terminal session resources.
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

/// Layout commands reject dangling panes and illegal ratios, avoiding tree structures that cannot be restored after persistence.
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
    /// Provides displayable UI-independent error text, for the application layer to map to product messages.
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
    /// Creates a single-pane initial layout, keeping a new Tab consistent with v3's `{ type: pane, paneId }`.
    pub fn pane(pane_id: PaneId) -> Self {
        Self::Pane { pane_id }
    }

    /// Lists pane IDs depth-first; the order is stable and matches the display order in the layout.
    pub fn pane_ids(&self) -> Vec<PaneId> {
        let mut ids = Vec::new();
        self.collect_pane_ids(&mut ids);
        ids
    }

    /// Checks whether a pane is referenced by the layout tree, avoiding callers duplicating the recursive traversal rule.
    pub fn contains_pane(&self, pane_id: &PaneId) -> bool {
        match self {
            Self::Pane { pane_id: current } => current == pane_id,
            Self::Split { children, .. } => {
                children.iter().any(|child| child.contains_pane(pane_id))
            }
        }
    }

    /// Projects the whole tree by actual split weights, choosing the leaf that is nearest in the direction and has the most orthogonal overlap.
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

    /// Searches upward from the leaf for the nearest same-axis split that has an adjacent sibling in the target direction; a positive number expands the current subtree.
    ///
    /// `delta_percent` is a percentage of that split total weight; only the two adjacent items are changed, each keeping at least 10%.
    /// If the two items of the existing layout total less than 20%, the constraints cannot both be met, so a ratio error is returned without rewriting.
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

    /// Validates the persistable structure, including split uniqueness and the child-size map, not just leaf IDs.
    pub fn validate(&self) -> Result<(), WorkspaceLayoutError> {
        validate_unique_pane_ids(self)
    }

    /// Adds a leaf next to the target pane; rejects duplicate IDs first, preventing two places from rendering the same session.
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

    /// Appends the new pane as an adjacent sibling of the target, requiring its parent split to have the same direction.
    ///
    /// When opening multiple hosts in one multi-target split, continuing chained bisection on the source would squeeze it ever narrower;
    /// here the same-level tiled split is reused and existing ratios are preserved; None is returned only when no same-direction parent split is found,
    /// and the caller falls back to ordinary `split_pane`, preserving the existing geometry semantics of single-target splits.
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

    /// Looks only for the parent split directly containing the target; when a deeper subtree differs in direction, the caller decides, without guessing layout intent across layers.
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
            // The child split ID is unchanged and the parent weight keys are unaffected, so no recomputation is needed.
            return Some(Self::Split {
                id: id.clone(),
                direction: *current_direction,
                children: next_children,
                sizes: sizes.clone(),
            });
        }
        None
    }

    /// Updates a splitter persisted ratio; the ratio keys must exactly match the current children.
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

    /// Deletes a pane and collapses a split with only one child, preventing an empty container from remaining in the v3 tree.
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

    /// Swaps the positions of two panes without changing the tree structure; ratios stay in their original layout slots.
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

    /// Checks whether a split ID has been used; v3 uses it as the parent layout child-weight key.
    fn contains_split(&self, split_id: &str) -> bool {
        match self {
            Self::Pane { .. } => false,
            Self::Split { id, children, .. } => {
                id == split_id || children.iter().any(|child| child.contains_split(split_id))
            }
        }
    }

    /// Recursively collects pane IDs; the caller provides the buffer, avoiding creating a temporary Vec for each split layer.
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

    /// Only changes the matching leaf; the parent split ratio keys migrate together with the replaced child.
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

    /// Locates a split direct child set, so ratio keys can be validated without rebuilding the tree.
    fn find_split_children(&self, split_id: &str) -> Option<&[Self]> {
        match self {
            Self::Pane { .. } => None,
            Self::Split { id, children, .. } if id == split_id => Some(children),
            Self::Split { children, .. } => children
                .iter()
                .find_map(|child| child.find_split_children(split_id)),
        }
    }

    /// Updates only the ratio of the uniquely matching node, avoiding multiple simultaneous changes from duplicate split IDs.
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

/// Uses a normalized rectangle to isolate geometry computation, avoiding UI layout and physical pixels affecting focus navigation.
#[derive(Clone, Copy)]
struct PaneRect {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl PaneRect {
    /// Fixes the root rectangle for comparing pane distances and overlap across window sizes.
    fn unit() -> Self {
        Self {
            left: 0.0,
            top: 0.0,
            right: 1.0,
            bottom: 1.0,
        }
    }

    /// Distance on the direction axis is computed by edges; orthogonal-axis overlap excludes panes that only touch at a corner.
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

/// Converts each layer relative weight into a rectangle; after scaling by the maximum weight, sums to avoid overflow when summing valid large numbers.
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

/// Recursively prioritizes deeper adjustable ancestors, keeping other weights and subtrees unchanged when returning across layers.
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

/// Child sizes map one-to-one by stable ID; non-finite or non-positive values cannot safely participate in flex layout.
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

/// Returns the child map key consistent with the old workspace session.
fn layout_child_id(child: &TerminalLayoutNode) -> &str {
    match child {
        TerminalLayoutNode::Pane { pane_id } => pane_id.as_str(),
        TerminalLayoutNode::Split { id, .. } => id,
    }
}

/// Builds a new ratio table from the child tree slots, avoiding overwriting each other original weight when swapping two IDs.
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

/// Allocating a sibling uses the mean of existing weights to keep the old divider positions; default weight continues to split evenly.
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

/// Shrinks the split after removing a single leaf and remaps the surviving child weight keys to the new tree slots.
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

/// When swapping pane IDs, keeps spatial weights belonging to layout slots, then rebuilds ratio keys by the new child IDs.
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

/// Validates pane/split IDs, split structure, and ratio mapping; rejects trees that cannot be safely redrawn when restoring v3 data.
pub fn validate_unique_pane_ids(layout: &TerminalLayoutNode) -> Result<(), WorkspaceLayoutError> {
    let mut pane_ids = BTreeSet::new();
    let mut split_ids = BTreeSet::new();
    validate_node(layout, &mut pane_ids, &mut split_ids)
}

/// Recursively validates all invariants, so resize/split/restore share one persistence boundary.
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
