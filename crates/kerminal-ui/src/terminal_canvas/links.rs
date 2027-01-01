//! Discovers limited viewport links that can be shared between the terminal canvas and the Context, along with security-related targets.
//!
//! It only relies on the UTF-8/cell mapping and out-of-bounds soft line breaking markers provided
//! by RenderSnapshot. Candidate targets will not enter Debug, display labels, or cross-boundary
//! events. They are still subject to the allowlist restrictions of SafeTerminalLink before being
//! allowed to proceed.
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::sessions::TerminalSize;
use kerminal_terminal::snapshot::{RenderSnapshot, TerminalPoint, TerminalRow};
use linkify::{LinkFinder, LinkKind};
use url::Url;

use crate::features::terminal_tools::{SafeTerminalLink, validate_terminal_link};

const MAX_SCAN_BYTES: usize = 1024 * 1024;
const MAX_LOGICAL_GROUP_BYTES: usize = 64 * 1024;
const MAX_CANDIDATES: usize = 128;

/// The link originates from explicit OSC 8 markers present in the terminal interface, or can be recognized as being part of normal screen text.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum TerminalLinkSource {
    Osc8,
    Text,
}

/// The candidate ID can be stably located within the same snapshot using the source and absolute semi-open coordinates, without carrying a URI.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct TerminalLinkCandidateId {
    pub source: TerminalLinkSource,
    pub start: TerminalPoint,
    pub end: TerminalPoint,
}

/// The session version shared between the context and the canvas; new generations, size changes, or scrollbacks can render old candidates ineffective.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TerminalLinkSnapshotIdentity {
    pub binding: UiSessionBinding,
    pub revision: u64,
    pub scrollback_offset: usize,
    pub size: TerminalSize,
}

/// A clickable candidate object only exposes information related to its security status and stable coordinates. Secure targets can only be accessed through controlled methods.
#[derive(Clone)]
pub(crate) struct TerminalLinkCandidate {
    id: TerminalLinkCandidateId,
    label: Arc<str>,
    link: SafeTerminalLink,
}

impl TerminalLinkCandidate {
    /// The context section only displays the parsed hostname. Paths, queries, fragments, or credentials are not displayed in the sidebar.
    pub(crate) fn label(&self) -> &str {
        &self.label
    }

    /// Only after re-verification of the identity and candidate ID, can Root provide the unforgeable HTTP(S) target to the opener.
    pub(crate) fn safe_link(&self) -> &SafeTerminalLink {
        &self.link
    }

    /// Return the stable identity used for the event, to prevent the Context or canvas from generating another link ID on its own.
    pub(crate) fn id(&self) -> TerminalLinkCandidateId {
        self.id
    }

    /// Return to the partially opened absolute terminal range. Wide characters and combined characters are determined by the cell span, rather than being calculated based on the UTF-8 length.
    pub(crate) fn range(&self) -> Range<TerminalPoint> {
        self.id.start..self.id.end
    }

    /// Return to the OSC 8 or plain text sources, which are used for displaying the source type in the limited projection of the Context.
    pub(crate) fn source(&self) -> TerminalLinkSource {
        self.id.source
    }
}

/// Current viewport scanning results; when `partial` is true, the unscanned areas cannot be assumed to be disconnected.
#[derive(Clone)]
pub(crate) struct TerminalLinkSnapshot {
    pub identity: TerminalLinkSnapshotIdentity,
    pub candidates: Arc<[TerminalLinkCandidate]>,
    pub partial: bool,
}

/// Each pane retains a separate viewport index. The rows that change are grouped based on flexible line-breaking logic, thereby avoiding the need for full scans during rendering or mouse movement.
#[derive(Default)]
pub(crate) struct TerminalLinkDiscoveryCache {
    snapshot: Option<Arc<TerminalLinkSnapshot>>,
    groups: BTreeMap<i64, CachedLogicalGroup>,
    row_to_group: BTreeMap<u16, i64>,
    layout: Vec<RowLayout>,
    partial: bool,
    requires_full_rebuild: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct RowLayout {
    viewport_row: u16,
    absolute_line: i64,
    wrapped: bool,
}

struct CachedLogicalGroup {
    candidates: Vec<TerminalLinkCandidate>,
    scanned_bytes: usize,
    partial: bool,
}

struct LogicalGroup<'a> {
    key: i64,
    rows: Vec<&'a TerminalRow>,
}

struct CellMap {
    bytes: Range<usize>,
    range: Range<TerminalPoint>,
}

struct GroupScan {
    candidates: Vec<TerminalLinkCandidate>,
    bytes_scanned: usize,
    partial: bool,
    requires_rescan: bool,
}

impl TerminalLinkDiscoveryCache {
    /// Only snapshots corresponding to the complete UI binding are accepted. Indexes of the same revision are reused, and dirty rows update the affected logic groups.
    ///
    /// Soft line-breaking topology changes are also included in the list of invalid entries, so
    /// that both the old candidates resulting from the split and the new candidates formed after
    /// the merge can be removed. Changes in viewport status, translation of line numbers, or full
    /// reconstruction during budget constraints are all necessary measures to prevent outdated
    /// links from remaining in the system.
    ///
    /// @author kongweiguang
    pub(crate) fn update(
        &mut self,
        binding: &UiSessionBinding,
        snapshot: &RenderSnapshot,
    ) -> Option<Arc<TerminalLinkSnapshot>> {
        if binding.session_id != snapshot.session_id {
            return None;
        }

        let identity = TerminalLinkSnapshotIdentity {
            binding: binding.clone(),
            revision: snapshot.revision,
            scrollback_offset: snapshot.scrollback_offset,
            size: snapshot.size,
        };
        let groups = logical_groups(&snapshot.rows);
        let row_to_group = row_group_map(&groups);
        let layout = row_layout(&snapshot.rows);

        let Some(current) = self.snapshot.clone() else {
            return Some(self.rebuild(identity, groups, row_to_group, layout));
        };

        if same_view(&current.identity, &identity) {
            if snapshot.revision < current.identity.revision
                && !(current.identity.revision > u64::MAX / 2 && snapshot.revision < u64::MAX / 2)
            {
                return None;
            }
            if snapshot.revision == current.identity.revision && self.layout == layout {
                return Some(current.clone());
            }
        }

        if !same_view(&current.identity, &identity)
            || snapshot.revision < current.identity.revision
            || row_positions_changed(&self.layout, &layout)
            || self.requires_full_rebuild
        {
            return Some(self.rebuild(identity, groups, row_to_group, layout));
        }

        let mut affected_rows = BTreeSet::new();
        for row in snapshot.dirty_rows.iter().copied() {
            add_neighbor_rows(row, &mut affected_rows);
        }
        for (old, new) in self.layout.iter().zip(&layout) {
            if old.wrapped != new.wrapped {
                add_neighbor_rows(new.viewport_row, &mut affected_rows);
            }
        }

        if affected_rows.is_empty() {
            self.snapshot = Some(Arc::new(TerminalLinkSnapshot {
                identity,
                candidates: current.candidates.clone(),
                partial: self.partial,
            }));
            return self.snapshot.clone();
        }

        if affected_rows
            .iter()
            .any(|row| !self.row_to_group.contains_key(row) && !row_to_group.contains_key(row))
        {
            return Some(self.rebuild(identity, groups, row_to_group, layout));
        }

        let mut affected_keys = BTreeSet::new();
        for row in &affected_rows {
            if let Some(key) = self.row_to_group.get(row) {
                affected_keys.insert(*key);
            }
            if let Some(key) = row_to_group.get(row) {
                affected_keys.insert(*key);
            }
        }

        if affected_keys.is_empty() {
            return Some(self.rebuild(identity, groups, row_to_group, layout));
        }

        for key in &affected_keys {
            self.groups.remove(key);
        }
        let mut bytes_remaining = MAX_SCAN_BYTES.saturating_sub(self.cached_bytes());
        let mut candidates_remaining = MAX_CANDIDATES.saturating_sub(self.cached_candidates());
        let mut partial = self.groups.values().any(|group| group.partial);
        let mut requires_full_rebuild = false;

        for group in groups {
            if !affected_keys.contains(&group.key) {
                continue;
            }
            let scan = scan_group(&group, bytes_remaining, candidates_remaining);
            bytes_remaining = bytes_remaining.saturating_sub(scan.bytes_scanned);
            candidates_remaining = candidates_remaining.saturating_sub(scan.candidates.len());
            self.groups.insert(
                group.key,
                CachedLogicalGroup {
                    candidates: scan.candidates,
                    scanned_bytes: scan.bytes_scanned,
                    partial: scan.partial,
                },
            );
            if scan.partial {
                partial = true;
            }
            if scan.requires_rescan {
                requires_full_rebuild = true;
                break;
            }
        }

        self.row_to_group = row_to_group;
        self.layout = layout;
        self.partial = partial;
        self.requires_full_rebuild = requires_full_rebuild;
        let next = self.make_snapshot(identity);
        self.snapshot = Some(next.clone());
        Some(next)
    }

    /// Only candidates that use exactly the same binding/revision are considered. Old URIs will not be accepted for expired Context events.
    ///
    /// @author kongweiguang
    pub(crate) fn resolve(
        &self,
        identity: &TerminalLinkSnapshotIdentity,
        id: TerminalLinkCandidateId,
    ) -> Option<&SafeTerminalLink> {
        let snapshot = self.snapshot.as_ref()?;
        if &snapshot.identity != identity {
            return None;
        }
        snapshot
            .candidates
            .iter()
            .find(|candidate| candidate.id() == id)
            .map(TerminalLinkCandidate::safe_link)
    }

    /// Return the latest immutable projections to the Root. This process involves passing the accepted snapshots to the Context.
    ///
    /// @author kongweiguang
    pub(crate) fn snapshot(&self) -> Option<&Arc<TerminalLinkSnapshot>> {
        self.snapshot.as_ref()
    }

    /// Replace the index with a fully visible viewport. The full path update only occurs during initial setup, when the viewport configuration changes, when the row axis is moved, or after a partial update.
    ///
    /// @author kongweiguang
    fn rebuild(
        &mut self,
        identity: TerminalLinkSnapshotIdentity,
        groups: Vec<LogicalGroup<'_>>,
        row_to_group: BTreeMap<u16, i64>,
        layout: Vec<RowLayout>,
    ) -> Arc<TerminalLinkSnapshot> {
        self.groups.clear();
        self.partial = false;
        self.requires_full_rebuild = false;

        let mut bytes_remaining = MAX_SCAN_BYTES;
        let mut candidates_remaining = MAX_CANDIDATES;
        for group in groups {
            let scan = scan_group(&group, bytes_remaining, candidates_remaining);
            bytes_remaining = bytes_remaining.saturating_sub(scan.bytes_scanned);
            candidates_remaining = candidates_remaining.saturating_sub(scan.candidates.len());
            self.groups.insert(
                group.key,
                CachedLogicalGroup {
                    candidates: scan.candidates,
                    scanned_bytes: scan.bytes_scanned,
                    partial: scan.partial,
                },
            );
            if scan.partial {
                self.partial = true;
            }
            if scan.requires_rescan {
                self.requires_full_rebuild = true;
                break;
            }
        }

        self.row_to_group = row_to_group;
        self.layout = layout;
        let next = self.make_snapshot(identity);
        self.snapshot = Some(next.clone());
        next
    }

    /// Summarized cached bytes; partial caches will be recreated upon subsequent changes, preventing the misinterpretation of truncated states as complete ones.
    ///
    /// @author kongweiguang
    fn cached_bytes(&self) -> usize {
        self.groups.values().map(|group| group.scanned_bytes).sum()
    }

    /// Summarizes the number of cached candidates, allowing for incremental scanning of the remaining budget without having to copy all security targets.
    ///
    /// @author kongweiguang
    fn cached_candidates(&self) -> usize {
        self.groups
            .values()
            .map(|group| group.candidates.len())
            .sum()
    }

    /// Generates an immutable projection sorted by terminal coordinates. The candidate target remains encapsulated within private fields and will not be included in the Debug output.
    ///
    /// @author kongweiguang
    fn make_snapshot(&self, identity: TerminalLinkSnapshotIdentity) -> Arc<TerminalLinkSnapshot> {
        let mut candidates = self
            .groups
            .values()
            .flat_map(|group| group.candidates.iter().cloned())
            .collect::<Vec<_>>();
        candidates.sort_by_key(candidate_sort_key);
        Arc::new(TerminalLinkSnapshot {
            identity,
            candidates: candidates.into(),
            partial: self.partial,
        })
    }
}

/// When the canvas is clicked, only the logical row groups that are hit are scanned; the full viewport cache of Context is still maintained incrementally by Root at the snapshot reception point.
///
/// @author kongweiguang
pub(crate) fn link_at_point(
    rows: &[TerminalRow],
    point: TerminalPoint,
) -> Option<SafeTerminalLink> {
    let group = logical_groups(rows)
        .into_iter()
        .find(|group| group.rows.iter().any(|row| row.absolute_line == point.line))?;
    scan_group(&group, MAX_LOGICAL_GROUP_BYTES, MAX_CANDIDATES)
        .candidates
        .into_iter()
        .filter(|candidate| range_contains(&candidate.range(), point))
        .min_by_key(|candidate| {
            (
                match candidate.source() {
                    TerminalLinkSource::Osc8 => 0,
                    TerminalLinkSource::Text => 1,
                },
                candidate_sort_key(candidate),
            )
        })
        .map(|candidate| candidate.link)
}

/// Group the current viewport into groups based on the WRAPLINE markers of previous physical lines. URLs between these groups will not be concatenated with each other.
///
/// @author kongweiguang
fn logical_groups(rows: &[TerminalRow]) -> Vec<LogicalGroup<'_>> {
    let mut rows = rows.iter().collect::<Vec<_>>();
    rows.sort_by_key(|row| row.viewport_row);
    let mut groups = Vec::new();
    let mut current: Vec<&TerminalRow> = Vec::new();

    for row in rows {
        let joins_previous = current.last().is_some_and(|previous| {
            previous.wrapped
                && previous.viewport_row.saturating_add(1) == row.viewport_row
                && previous.absolute_line.saturating_add(1) == row.absolute_line
        });
        if !current.is_empty() && !joins_previous {
            groups.push(LogicalGroup {
                key: current[0].absolute_line,
                rows: std::mem::take(&mut current),
            });
        }
        current.push(row);
    }
    if !current.is_empty() {
        groups.push(LogicalGroup {
            key: current[0].absolute_line,
            rows: current,
        });
    }
    groups
}

/// For each viewport row, record the logical group to which it belongs. The dirty-row parameter allows for the updating of old keys that need to be cleared, both before and after merging.
///
/// @author kongweiguang
fn row_group_map(groups: &[LogicalGroup<'_>]) -> BTreeMap<u16, i64> {
    groups
        .iter()
        .flat_map(|group| {
            group
                .rows
                .iter()
                .map(move |row| (row.viewport_row, group.key))
        })
        .collect()
}

/// The absolute row topology is preserved. Any changes to the vertical axis with the same scrollback offset require reconstruction. However, changes related to horizontal scrolling only affect the local area of the display.
///
/// @author kongweiguang
fn row_layout(rows: &[TerminalRow]) -> Vec<RowLayout> {
    let mut layout = rows
        .iter()
        .map(|row| RowLayout {
            viewport_row: row.viewport_row,
            absolute_line: row.absolute_line,
            wrapped: row.wrapped,
        })
        .collect::<Vec<_>>();
    layout.sort_by_key(|row| row.viewport_row);
    layout
}

/// When the binding or viewport parameters change, it is not possible to reuse previous candidates for pane arrangement, generation, size, or scrolling behavior.
///
/// @author kongweiguang
fn same_view(left: &TerminalLinkSnapshotIdentity, right: &TerminalLinkSnapshotIdentity) -> bool {
    left.binding == right.binding
        && left.scrollback_offset == right.scrollback_offset
        && left.size == right.size
}

/// A change in the line number indicates that the visible screen or snapshot window has moved. In this case, it is not possible to use the coordinate index of the partially dirty row.
///
/// @author kongweiguang
fn row_positions_changed(old: &[RowLayout], new: &[RowLayout]) -> bool {
    old.len() != new.len()
        || old.iter().zip(new).any(|(left, right)| {
            left.viewport_row != right.viewport_row || left.absolute_line != right.absolute_line
        })
}

/// A single “damage” can alter the group and adjacent boundaries of the marked rows. The invalid set expands by one physical row on both sides.
///
/// @author kongweiguang
fn add_neighbor_rows(row: u16, affected: &mut BTreeSet<u16>) {
    affected.insert(row);
    if row > 0 {
        affected.insert(row - 1);
    }
    if row < u16::MAX {
        affected.insert(row + 1);
    }
}

/// Scans a sequence of continuous soft line breaks. If the budget is exceeded, only those OSC8 elements that are still visible will be retained. However, any candidate text that does not meet the requirements will be marked as “partial”.
///
/// @author kongweiguang
fn scan_group(group: &LogicalGroup<'_>, max_bytes: usize, max_candidates: usize) -> GroupScan {
    if max_candidates == 0 {
        return GroupScan {
            candidates: Vec::new(),
            bytes_scanned: 0,
            partial: true,
            requires_rescan: true,
        };
    }

    let text_bytes = group
        .rows
        .iter()
        .flat_map(|row| row.runs.iter())
        .map(|run| run.text.len())
        .fold(0usize, usize::saturating_add);
    let too_large = text_bytes > max_bytes || text_bytes > MAX_LOGICAL_GROUP_BYTES;
    let mut candidates = Vec::new();
    let mut osc_covered = Vec::new();
    let mut text_offset = 0usize;
    let mut partial = false;
    let mut requires_rescan = false;

    for row in &group.rows {
        for run in row.runs.iter() {
            let run_start = text_offset;
            text_offset = text_offset.saturating_add(run.text.len());
            if let Some(hyperlink) = run.hyperlink.as_ref() {
                if run_start < text_offset {
                    osc_covered.push(run_start..text_offset);
                }
                if let Ok(link) = validate_terminal_link(&hyperlink.uri)
                    && let Some(candidate) = candidate(
                        TerminalLinkSource::Osc8,
                        TerminalPoint {
                            line: row.absolute_line,
                            column: run.start_column,
                        },
                        TerminalPoint {
                            line: row.absolute_line,
                            column: run.end_column,
                        },
                        link,
                    )
                {
                    if candidates.len() < max_candidates {
                        candidates.push(candidate);
                    } else {
                        partial = true;
                        requires_rescan = true;
                    }
                }
            }
        }
    }

    if too_large {
        sort_candidates(&mut candidates);
        return GroupScan {
            candidates,
            bytes_scanned: max_bytes.min(text_bytes),
            partial: true,
            requires_rescan: true,
        };
    }

    let mut text = String::with_capacity(text_bytes);
    let mut cell_maps = Vec::new();
    let mut byte_offset = 0usize;
    for row in &group.rows {
        for run in row.runs.iter() {
            let run_offset = byte_offset;
            text.push_str(&run.text);
            byte_offset = byte_offset.saturating_add(run.text.len());
            for span in run.cell_spans.iter() {
                if span.byte_range.start >= span.byte_range.end
                    || span.byte_range.end > run.text.len()
                    || span.column_range.start >= span.column_range.end
                {
                    continue;
                }
                cell_maps.push(CellMap {
                    bytes: run_offset + span.byte_range.start..run_offset + span.byte_range.end,
                    range: TerminalPoint {
                        line: row.absolute_line,
                        column: span.column_range.start,
                    }..TerminalPoint {
                        line: row.absolute_line,
                        column: span.column_range.end,
                    },
                });
            }
        }
    }

    if !partial {
        let mut finder = LinkFinder::new();
        finder.kinds(&[LinkKind::Url]);
        finder.url_must_have_scheme(true);
        for found in finder.links(&text) {
            let start_byte = found.start();
            let end_byte = found.end();
            if start_byte >= end_byte
                || osc_covered
                    .iter()
                    .any(|range| start_byte < range.end && range.start < end_byte)
            {
                continue;
            }
            if candidates.len() >= max_candidates {
                partial = true;
                requires_rescan = true;
                break;
            }
            let (Some(start), Some(end)) = (
                point_for_start(&cell_maps, start_byte),
                point_after_byte(&cell_maps, end_byte),
            ) else {
                partial = true;
                requires_rescan = true;
                continue;
            };
            let Ok(link) = validate_terminal_link(found.as_str()) else {
                continue;
            };
            if let Some(candidate) = candidate(TerminalLinkSource::Text, start, end, link) {
                candidates.push(candidate);
            }
        }
    }

    // If the end of the viewport explicitly contains the word “WRAPLINE”, then the URL at the end may not have been fully transmitted, and thus cannot be considered a valid candidate.
    if let Some(last_row) = group.rows.last().filter(|row| row.wrapped) {
        let visible_end_column = last_row.runs.last().map_or(0, |run| run.end_column);
        candidates.retain(|candidate| {
            let range = candidate.range();
            candidate.source() == TerminalLinkSource::Osc8
                || range.end.line != last_row.absolute_line
                || range.end.column < visible_end_column
        });
        partial = true;
    }

    sort_candidates(&mut candidates);
    GroupScan {
        candidates,
        bytes_scanned: text_bytes,
        partial,
        requires_rescan,
    }
}

/// Map the starting byte of the LinkFinder to the Alacritty cell containing that UTF-8 byte, thereby avoiding unnecessary width calculations.
///
/// @author kongweiguang
fn point_for_start(maps: &[CellMap], byte: usize) -> Option<TerminalPoint> {
    maps.iter()
        .find(|map| map.bytes.start <= byte && byte < map.bytes.end)
        .map(|map| map.range.start)
}

/// Map the end of the half-open byte to the last character of the half-open list in the cell.
///
/// @author kongweiguang
fn point_after_byte(maps: &[CellMap], byte_end: usize) -> Option<TerminalPoint> {
    let byte = byte_end.checked_sub(1)?;
    maps.iter()
        .find(|map| map.bytes.start <= byte && byte < map.bytes.end)
        .map(|map| map.range.end)
}

/// Extract the hostname value without path and query parameters from the verified URI. This value is stored independently in a private field for secure purposes.
///
/// @author kongweiguang
fn candidate(
    source: TerminalLinkSource,
    start: TerminalPoint,
    end: TerminalPoint,
    link: SafeTerminalLink,
) -> Option<TerminalLinkCandidate> {
    if point_key(start) >= point_key(end) {
        return None;
    }
    let parsed = Url::parse(link.as_str()).ok()?;
    let label: Arc<str> = Arc::from(parsed.host_str()?);
    Some(TerminalLinkCandidate {
        id: TerminalLinkCandidateId { source, start, end },
        label,
        link,
    })
}

/// It supports semi-open range detection based on absolute rows and columns. This means that regular URLs can cover multiple physical lines with soft line breaks.
///
/// @author kongweiguang
fn range_contains(range: &Range<TerminalPoint>, point: TerminalPoint) -> bool {
    point_key(range.start) <= point_key(point) && point_key(point) < point_key(range.end)
}

/// Convert the coordinates into a stable and comparable format. TerminalPoint deliberately avoids implementing a full sequence order, to prevent the general sorting semantics from being misused.
///
/// @author kongweiguang
fn point_key(point: TerminalPoint) -> (i64, u16) {
    (point.line, point.column)
}

/// First, let’s display OSC 8. Next, sort the elements based on absolute coordinates and source positions. This ensures that the order of repainting and Context projection is stable.
///
/// @author kongweiguang
fn sort_candidates(candidates: &mut [TerminalLinkCandidate]) {
    candidates.sort_by_key(candidate_sort_key);
}

/// Generate stable sorting keys that do not contain any URI information.
///
/// @author kongweiguang
fn candidate_sort_key(candidate: &TerminalLinkCandidate) -> (i64, u16, u8, i64, u16) {
    (
        candidate.id.start.line,
        candidate.id.start.column,
        match candidate.source() {
            TerminalLinkSource::Osc8 => 0,
            TerminalLinkSource::Text => 1,
        },
        candidate.id.end.line,
        candidate.id.end.column,
    )
}

#[cfg(test)]
#[path = "../../tests/unit/terminal_link_discovery.rs"]
mod tests;
