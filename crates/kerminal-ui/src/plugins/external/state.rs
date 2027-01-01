//! Native views merge plugin data in memory only; drafts and visible pagination are independent of async requests.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use serde_json::{Map, Value};

const MAX_PATCH_BYTES: usize = 1024 * 1024;
const MAX_FETCH_ROWS: usize = 500;
const MAX_CACHED_ROWS: usize = 4096;

/// Bindings only allow object key chains, avoiding mistaking array positions for field identities stable across updates.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct BindingPath(Vec<String>);

impl BindingPath {
    /// Two-way and read-only bindings share the path model; the optional `$` is not part of the object keys.
    pub fn parse(path: &str) -> Result<Self, ViewStateError> {
        let path = path.strip_prefix('$').unwrap_or(path);
        let segments = path.split('.').map(str::to_owned).collect::<Vec<_>>();
        if path.len() > 256
            || segments.iter().any(|segment| {
                segment.is_empty()
                    || !segment
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            })
        {
            return Err(ViewStateError::InvalidPath);
        }
        Ok(Self(segments))
    }

    /// Exposes the split keys for control and error locating, avoiding repeated path-syntax interpretation at each call site.
    pub fn segments(&self) -> &[String] {
        &self.0
    }
}

/// State errors carry no plugin data, so callers can map them to fixed localized feedback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewStateError {
    InvalidPath,
    PathThroughNonObject,
    PatchTooLarge,
    Closed,
    Busy,
    Stale,
    InvalidRange,
    InvalidPage,
    SequenceExhausted,
}

/// Request tickets pin button and generation; late receipts cannot clear the busy state of newer requests.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionTicket {
    node: String,
    generation: u64,
    sequence: u64,
}

/// Page request identity includes both collection revision and instance generation, preventing stale rows from reappearing after query changes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PageTicket {
    node: String,
    generation: u64,
    revision: u64,
    sequence: u64,
    range: Range<usize>,
}

impl PageTicket {
    /// Ranges use half-open coordinates, consistent with the `[start, end]` semantics in the RPC.
    pub fn range(&self) -> Range<usize> {
        self.range.clone()
    }

    /// Collection identity comes from the validated static node and must never be inferred from row numbers or display copy.
    pub fn node(&self) -> &str {
        &self.node
    }

    /// Lets the runtime pin the request to the process generation at issuance time.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// Display rows retain source coordinates; even when showing a stale page during refresh they never masquerade as data at new positions.
#[derive(Clone, Debug, PartialEq)]
pub struct PageRow {
    index: usize,
    value: Value,
}

impl PageRow {
    /// List ordering and selection use source coordinates, never guessed from the current display order.
    pub fn index(&self) -> usize {
        self.index
    }

    /// Returns raw rows without expanding unknown fields; the static view declaration chooses what to display.
    pub fn value(&self) -> &Value {
        &self.value
    }
}

struct CachedRow {
    sequence: u64,
    value: Value,
}

#[derive(Default)]
struct PageState {
    revision: u64,
    desired: Option<Range<usize>>,
    queued: Vec<Range<usize>>,
    pending: BTreeMap<u64, Range<usize>>,
    rows: BTreeMap<usize, CachedRow>,
    total: Option<usize>,
    previous_total: Option<usize>,
    total_sequence: u64,
    displayed: Vec<PageRow>,
}

/// Each view entity owns its state exclusively; server snapshots and display values are kept apart to protect uncommitted input.
pub struct ViewState {
    remote: Value,
    data: Value,
    dirty: BTreeSet<BindingPath>,
    new_values: BTreeSet<BindingPath>,
    generation: u64,
    sequence: u64,
    closed: bool,
    actions: BTreeMap<String, u64>,
    pages: BTreeMap<String, PageState>,
}

impl ViewState {
    /// Raw data is copied only once; instance restarts preserve this display data and the user drafts.
    pub fn new(data: Value, generation: u64) -> Self {
        Self {
            remote: data.clone(),
            data,
            dirty: BTreeSet::new(),
            new_values: BTreeSet::new(),
            generation,
            sequence: 0,
            closed: false,
            actions: BTreeMap::new(),
            pages: BTreeMap::new(),
        }
    }

    /// Action snapshots use the data the user sees, but secret fields must be excluded from this model by the caller.
    pub fn data(&self) -> &Value {
        &self.data
    }

    /// Controls read only along object paths; missing fields and non-object intermediates explicitly return empty values.
    pub fn value(&self, path: &BindingPath) -> Option<&Value> {
        value_at(&self.data, path.segments())
    }

    /// Reads the latest server value independently, so conflict handling never has to reverse-infer from display values.
    pub fn remote_value(&self, path: &BindingPath) -> Option<&Value> {
        value_at(&self.remote, path.segments())
    }

    /// Local markers belong only to dirty fields hit by patches and never pollute other fields' state.
    pub fn has_new_value(&self, path: &BindingPath) -> bool {
        self.new_values.contains(path)
    }

    /// Uncommitted state is recorded per binding path, allowing parent objects and child fields to each retain their own intent.
    pub fn is_dirty(&self, path: &BindingPath) -> bool {
        self.dirty.contains(path)
    }

    /// Before the host closes a page it must recognize any unconfirmed binding, avoiding skipping draft confirmation.
    pub fn has_drafts(&self) -> bool {
        !self.dirty.is_empty()
    }

    /// Acceptance isolation only reads dirty binding identities and must never use them to modify user drafts.
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn acceptance_dirty_paths(&self) -> Vec<String> {
        self.dirty
            .iter()
            .map(|path| path.segments().join("."))
            .collect()
    }

    /// User input updates display data first; when a non-object exists in the middle of the path, refuse to overwrite the existing structure.
    pub fn edit(&mut self, path: &BindingPath, value: Value) -> Result<bool, ViewStateError> {
        self.ensure_open()?;
        if self.value(path) == Some(&value) {
            return Ok(false);
        }
        validate_write_path(&self.data, path.segments())?;
        set_value(&mut self.data, path.segments(), value);
        self.dirty.insert(path.clone());
        self.clear_equal_drafts();
        Ok(true)
    }

    /// Accepting a remote value only lifts recovery protection for the target and its child fields; unrelated drafts must not auto-converge toward static defaults.
    pub fn accept_remote(&mut self, path: &BindingPath) -> Result<(), ViewStateError> {
        self.ensure_open()?;
        let value = self.remote_value(path).cloned();
        restore_value(&mut self.data, path.segments(), value);
        self.dirty.retain(|entry| !is_prefix(path, entry));
        self.new_values.retain(|entry| !is_prefix(path, entry));
        let remaining = self
            .dirty
            .iter()
            .map(|entry| (entry.clone(), self.value(entry).cloned()))
            .collect::<Vec<_>>();
        self.data = self.remote.clone();
        for (entry, value) in remaining {
            restore_value(&mut self.data, entry.segments(), value);
        }
        self.clear_equal_drafts();
        Ok(())
    }

    /// Only a committed receipt for the target lifts the matching recovery protection; unrelated fields still wait for their own authoritative baseline.
    pub fn confirm(&mut self, path: &BindingPath) -> Result<(), ViewStateError> {
        self.ensure_open()?;
        let value = self.value(path).cloned();
        restore_value(&mut self.remote, path.segments(), value);
        self.dirty.retain(|entry| !is_prefix(path, entry));
        self.new_values.retain(|entry| !is_prefix(path, entry));
        self.clear_equal_drafts();
        Ok(())
    }

    /// The marker may be cleared once the user has seen it, but the draft itself is kept until confirmed or the remote value is explicitly accepted.
    pub fn acknowledge_new_value(&mut self, path: &BindingPath) {
        self.new_values.remove(path);
    }

    /// Compares the remote snapshot of dirty paths before and after the patch, marking "new value" only when the remote value or a non-object ancestor structure actually changed;
    /// a full patch re-carrying equal-value fields never reports false conflicts, staying consistent with `replace_remote` semantics.
    ///
    /// @author kongweiguang
    pub fn apply_patch(&mut self, patch: &Value) -> Result<(), ViewStateError> {
        self.ensure_open()?;
        let size = serde_json::to_vec(patch)
            .map_err(|_| ViewStateError::PatchTooLarge)?
            .len();
        if size > MAX_PATCH_BYTES {
            return Err(ViewStateError::PatchTooLarge);
        }
        let protected = self
            .dirty
            .iter()
            .map(|path| {
                (
                    path.clone(),
                    self.value(path).cloned(),
                    RemotePathSnapshot::capture(&self.remote, path.segments()),
                )
            })
            .collect::<Vec<_>>();
        merge_patch(&mut self.remote, patch);
        merge_patch(&mut self.data, patch);
        for (path, value, snapshot) in protected {
            if snapshot.changed_in(&self.remote, path.segments()) {
                self.new_values.insert(path.clone());
            }
            restore_value(&mut self.data, path.segments(), value);
        }
        self.clear_equal_drafts();
        Ok(())
    }

    /// A full snapshot establishes authoritative baselines for all paths before equal-value drafts may converge, while preserving drafts that differ from the server.
    ///
    /// @author kongweiguang
    pub fn replace_remote(&mut self, data: Value) -> Result<(), ViewStateError> {
        self.ensure_open()?;
        let drafts = self
            .dirty
            .iter()
            .map(|path| {
                (
                    path.clone(),
                    self.value(path).cloned(),
                    RemotePathSnapshot::capture(&self.remote, path.segments()),
                )
            })
            .collect::<Vec<_>>();
        self.remote = data.clone();
        self.data = data;
        for (path, value, snapshot) in drafts {
            if snapshot.changed_in(&self.remote, path.segments()) {
                self.new_values.insert(path.clone());
            }
            restore_value(&mut self.data, path.segments(), value);
        }
        self.clear_equal_drafts();
        Ok(())
    }

    /// Only one request is allowed per button; actions on other buttons proceed independently.
    pub fn begin_action(&mut self, node: &str) -> Result<ActionTicket, ViewStateError> {
        self.ensure_open()?;
        if self.actions.contains_key(node) {
            return Err(ViewStateError::Busy);
        }
        let sequence = self.next_sequence()?;
        self.actions.insert(node.to_owned(), sequence);
        Ok(ActionTicket {
            node: node.to_owned(),
            generation: self.generation,
            sequence,
        })
    }

    /// Only receipts matching button, generation and sequence number can clear the busy state.
    pub fn finish_action(&mut self, ticket: &ActionTicket) -> Result<(), ViewStateError> {
        self.ensure_current(ticket.generation)?;
        if self.actions.get(&ticket.node) != Some(&ticket.sequence) {
            return Err(ViewStateError::Stale);
        }
        self.actions.remove(&ticket.node);
        Ok(())
    }

    /// Busyness belongs to the originating button instance and is never inferred onto other buttons by same-named actions.
    pub fn is_action_busy(&self, node: &str) -> bool {
        self.actions.contains_key(node)
    }

    /// Merges adjacent ranges produced by the same layout pass and remembers the last requested visible range.
    pub fn queue_page(&mut self, node: &str, range: Range<usize>) -> Result<(), ViewStateError> {
        self.ensure_open()?;
        if node.is_empty() || range.start >= range.end || range.end - range.start > MAX_FETCH_ROWS {
            return Err(ViewStateError::InvalidRange);
        }
        let page = self.pages.entry(node.to_owned()).or_default();
        page.desired = Some(range.clone());
        page.queued.push(range);
        merge_ranges(&mut page.queued);
        refresh_display(page);
        Ok(())
    }

    /// Both cache and in-flight requests participate in dedup; merged long ranges are split into protocol-acceptable small requests.
    pub fn take_page_requests(&mut self, node: &str) -> Result<Vec<PageTicket>, ViewStateError> {
        self.ensure_open()?;
        let Some(page) = self.pages.get(node) else {
            return Ok(Vec::new());
        };
        let ranges = missing_ranges(page);
        let requests = ranges.iter().try_fold(0_u64, |count, range| {
            let length = range.end - range.start;
            let chunks = length / MAX_FETCH_ROWS + usize::from(length % MAX_FETCH_ROWS != 0);
            count
                .checked_add(u64::try_from(chunks).map_err(|_| ViewStateError::SequenceExhausted)?)
                .ok_or(ViewStateError::SequenceExhausted)
        })?;
        self.sequence
            .checked_add(requests)
            .ok_or(ViewStateError::SequenceExhausted)?;
        let mut tickets = Vec::new();
        for range in ranges {
            let mut start = range.start;
            while start < range.end {
                let end = start.saturating_add(MAX_FETCH_ROWS).min(range.end);
                let sequence = self.next_sequence()?;
                let page = self.pages.get_mut(node).ok_or(ViewStateError::Stale)?;
                page.pending.insert(sequence, start..end);
                tickets.push(PageTicket {
                    node: node.to_owned(),
                    generation: self.generation,
                    revision: page.revision,
                    sequence,
                    range: start..end,
                });
                start = end;
            }
        }
        if let Some(page) = self.pages.get_mut(node) {
            page.queued.clear();
        }
        Ok(tickets)
    }

    /// Commit only after fully validating the row count; older receipts can neither roll back the total nor overwrite newer rows.
    pub fn finish_page(
        &mut self,
        ticket: &PageTicket,
        total: usize,
        rows: Vec<Value>,
    ) -> Result<(), ViewStateError> {
        self.ensure_page_ticket(ticket)?;
        let expected = ticket
            .range
            .end
            .min(total)
            .saturating_sub(ticket.range.start);
        let page = self
            .pages
            .get_mut(&ticket.node)
            .ok_or(ViewStateError::Stale)?;
        page.pending.remove(&ticket.sequence);
        if rows.len() != expected {
            return Err(ViewStateError::InvalidPage);
        }
        if ticket.sequence > page.total_sequence {
            page.total = Some(total);
            page.total_sequence = ticket.sequence;
            page.rows.retain(|index, _| *index < total);
        }
        let current_total = page.total.unwrap_or(total);
        for (offset, value) in rows.into_iter().enumerate() {
            let index = ticket.range.start + offset;
            if index >= current_total {
                break;
            }
            if page
                .rows
                .get(&index)
                .is_none_or(|row| row.sequence < ticket.sequence)
            {
                page.rows.insert(
                    index,
                    CachedRow {
                        sequence: ticket.sequence,
                        value,
                    },
                );
            }
        }
        trim_cache(page);
        refresh_display(page);
        Ok(())
    }

    /// Failure only reverts the matching in-flight marker; previously fully displayed content stays visible for the user.
    pub fn fail_page(&mut self, ticket: &PageTicket) -> Result<(), ViewStateError> {
        self.ensure_page_ticket(ticket)?;
        let page = self
            .pages
            .get_mut(&ticket.node)
            .ok_or(ViewStateError::Stale)?;
        page.pending.remove(&ticket.sequence);
        Ok(())
    }

    /// Old rows are replaced only after the new visible range has fully arrived, avoiding placeholder flicker while scrolling.
    pub fn page_rows(&self, node: &str) -> &[PageRow] {
        self.pages
            .get(node)
            .map_or(&[], |page| page.displayed.as_slice())
    }

    /// The old total is kept during refresh until the data for the corresponding range can be switched over wholesale.
    pub fn page_total(&self, node: &str) -> Option<usize> {
        self.pages
            .get(node)
            .and_then(|page| page.previous_total.or(page.total))
    }

    /// Invalidate old receipts immediately, but keep old rows and total until the new result is fully visible.
    pub fn invalidate_page(&mut self, node: &str) -> Result<(), ViewStateError> {
        self.ensure_open()?;
        let page = self.pages.entry(node.to_owned()).or_default();
        invalidate_page(page)
    }

    /// On process restart, void all in-flight tickets while preserving user drafts and the last displayed data.
    pub fn advance_generation(&mut self, generation: u64) -> Result<(), ViewStateError> {
        self.ensure_open()?;
        if generation <= self.generation {
            return Err(ViewStateError::Stale);
        }
        if self.pages.values().any(|page| page.revision == u64::MAX) {
            return Err(ViewStateError::SequenceExhausted);
        }
        self.generation = generation;
        self.actions.clear();
        for page in self.pages.values_mut() {
            invalidate_page(page)?;
        }
        Ok(())
    }

    /// After close, no new work or late results are accepted; repeated close stays idempotent.
    pub fn close(&mut self) {
        self.closed = true;
        self.actions.clear();
        for page in self.pages.values_mut() {
            page.queued.clear();
            page.pending.clear();
        }
    }

    /// Only equal-value drafts with a confirmed remote baseline may be cleared, protecting uncommitted input that still differs from the remote.
    /// @author kongweiguang
    fn clear_equal_drafts(&mut self) {
        let equal = self
            .dirty
            .iter()
            .filter(|path| {
                value_at(&self.data, path.segments()) == value_at(&self.remote, path.segments())
            })
            .cloned()
            .collect::<Vec<_>>();
        for path in equal {
            self.dirty.remove(&path);
            self.new_values.remove(&path);
        }
    }

    /// Sequence numbers must never wrap around, preventing old tickets from becoming valid again in extreme cases.
    fn next_sequence(&mut self) -> Result<u64, ViewStateError> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or(ViewStateError::SequenceExhausted)?;
        Ok(self.sequence)
    }

    /// Unified close check so all state-mutating async entry points obey the same lifecycle.
    fn ensure_open(&self) -> Result<(), ViewStateError> {
        if self.closed {
            Err(ViewStateError::Closed)
        } else {
            Ok(())
        }
    }

    /// Generations are assigned by the host; stale results from before a process restart must never write back into the current instance.
    fn ensure_current(&self, generation: u64) -> Result<(), ViewStateError> {
        self.ensure_open()?;
        if self.generation == generation {
            Ok(())
        } else {
            Err(ViewStateError::Stale)
        }
    }

    /// Both range and sequence number must match a still in-flight request, preventing duplicate or forged receipts from taking effect.
    fn ensure_page_ticket(&self, ticket: &PageTicket) -> Result<(), ViewStateError> {
        self.ensure_current(ticket.generation)?;
        let page = self.pages.get(&ticket.node).ok_or(ViewStateError::Stale)?;
        if page.revision != ticket.revision
            || page.pending.get(&ticket.sequence) != Some(&ticket.range)
        {
            return Err(ViewStateError::Stale);
        }
        Ok(())
    }
}

/// Missing paths and explicit null are represented separately so draft restoration can correctly perform deletion.
fn value_at<'a>(root: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter()
        .try_fold(root, |value, segment| value.as_object()?.get(segment))
}

/// Check the entire existing prefix before writing; on failure no ancestor or sibling field is changed.
fn validate_write_path(root: &Value, path: &[String]) -> Result<(), ViewStateError> {
    let mut value = root;
    for segment in path.iter().take(path.len().saturating_sub(1)) {
        let object = value
            .as_object()
            .ok_or(ViewStateError::PathThroughNonObject)?;
        let Some(next) = object.get(segment) else {
            return Ok(());
        };
        value = next;
    }
    if value.is_object() {
        Ok(())
    } else {
        Err(ViewStateError::PathThroughNonObject)
    }
}

/// The caller validates the write path first; restore operations reuse the same object creation logic.
fn set_value(root: &mut Value, path: &[String], value: Value) {
    restore_value(root, path, Some(value));
}

/// Restoring drafts may rebuild ancestors replaced by the remote, but deleting missing values never creates objects out of thin air.
fn restore_value(root: &mut Value, path: &[String], value: Option<Value>) {
    let Some((first, remaining)) = path.split_first() else {
        if let Some(value) = value {
            *root = value;
        }
        return;
    };
    if value.is_none() {
        if let Some(object) = root.as_object_mut() {
            if remaining.is_empty() {
                object.remove(first);
            } else if let Some(child) = object.get_mut(first) {
                restore_value(child, remaining, None);
            }
        }
        return;
    }
    if !root.is_object() {
        *root = Value::Object(Map::new());
    }
    if let Some(object) = root.as_object_mut() {
        if remaining.is_empty() {
            if let Some(value) = value {
                object.insert(first.clone(), value);
            }
        } else {
            let child = object
                .entry(first.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            restore_value(child, remaining, value);
        }
    }
}

/// Follows RFC 7386: objects merge recursively, null deletes members, other values replace wholesale.
fn merge_patch(target: &mut Value, patch: &Value) {
    let Some(patch) = patch.as_object() else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    if let Some(object) = target.as_object_mut() {
        for (key, value) in patch {
            if value.is_null() {
                object.remove(key);
            } else {
                merge_patch(object.entry(key.clone()).or_insert(Value::Null), value);
            }
        }
    }
}

/// Records the leaf values and non-object ancestor snapshots of binding paths before the remote update, for precisely judging whether the remote changed materially.
///
/// Compared with merely checking whether a patch touches a key, before/after value comparison completely eliminates false
/// "new value" reports when full patches retransmit equal-value fields, while keeping conflict hints when ancestors are replaced between object and non-object.
///
/// @author kongweiguang
struct RemotePathSnapshot {
    value: Option<Value>,
    non_object_ancestors: Vec<(usize, Value)>,
}

impl RemotePathSnapshot {
    /// Collects the leaf value of a path in the current remote document plus all non-object ancestor nodes.
    fn capture(remote: &Value, segments: &[String]) -> Self {
        let value = value_at(remote, segments).cloned();
        let mut non_object_ancestors = Vec::new();
        for len in 0..segments.len() {
            if let Some(ancestor) = value_at(remote, &segments[..len])
                && !ancestor.is_object()
            {
                non_object_ancestors.push((len, ancestor.clone()));
            }
        }
        Self {
            value,
            non_object_ancestors,
        }
    }

    /// Compares against the merged remote document, returning `true` only when the leaf value changed or a non-object ancestor structure changed.
    fn changed_in(&self, remote: &Value, segments: &[String]) -> bool {
        if self.value.as_ref() != value_at(remote, segments) {
            return true;
        }
        let mut current = Vec::new();
        for len in 0..segments.len() {
            if let Some(ancestor) = value_at(remote, &segments[..len])
                && !ancestor.is_object()
            {
                current.push((len, ancestor));
            }
        }
        if current.len() != self.non_object_ancestors.len() {
            return true;
        }
        current.iter().zip(&self.non_object_ancestors).any(
            |((cur_len, cur_val), (old_len, old_val))| cur_len != old_len || *cur_val != old_val,
        )
    }
}

/// Uses segmented prefix comparison, avoiding `form.a` falsely matching `form.ab`.
fn is_prefix(prefix: &BindingPath, path: &BindingPath) -> bool {
    path.segments().starts_with(prefix.segments())
}

/// Merges overlapping and adjacent ranges first, reducing duplicate RPC requests within the same frame.
fn merge_ranges(ranges: &mut Vec<Range<usize>>) {
    ranges.sort_unstable_by_key(|range| (range.start, range.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges.drain(..) {
        if let Some(last) = merged.last_mut().filter(|last| range.start <= last.end) {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    *ranges = merged;
}

/// Subtracts existing cache and in-flight requests from pending ranges, avoiding repeated row requests during layout.
fn missing_ranges(page: &PageState) -> Vec<Range<usize>> {
    let mut covered = page.pending.values().cloned().collect::<Vec<_>>();
    covered.extend(
        page.rows
            .keys()
            .filter_map(|index| index.checked_add(1).map(|end| *index..end)),
    );
    merge_ranges(&mut covered);
    let mut missing = Vec::new();
    for range in &page.queued {
        let end = page.total.map_or(range.end, |total| range.end.min(total));
        let mut cursor = range.start;
        if cursor >= end {
            continue;
        }
        for existing in &covered {
            if existing.end <= cursor {
                continue;
            }
            if existing.start >= end {
                break;
            }
            if existing.start > cursor {
                missing.push(cursor..existing.start.min(end));
            }
            cursor = cursor.max(existing.end);
            if cursor >= end {
                break;
            }
        }
        if cursor < end {
            missing.push(cursor..end);
        }
    }
    merge_ranges(&mut missing);
    missing
}

/// Switches the display only when the entire target range has data; failures and partial returns never fabricate empty rows.
fn refresh_display(page: &mut PageState) {
    let (Some(range), Some(total)) = (&page.desired, page.total) else {
        return;
    };
    let end = range.end.min(total);
    let mut displayed = Vec::with_capacity(end.saturating_sub(range.start));
    for index in range.start..end {
        let Some(row) = page.rows.get(&index) else {
            return;
        };
        displayed.push(PageRow {
            index,
            value: row.value.clone(),
        });
    }
    page.displayed = displayed;
    page.previous_total = Some(total);
}

/// The cache is bounded; rows farthest from the current visible range are evicted first without affecting already displayed copies.
fn trim_cache(page: &mut PageState) {
    let excess = page.rows.len().saturating_sub(MAX_CACHED_ROWS);
    if excess == 0 {
        return;
    }
    let desired = page.desired.clone().unwrap_or(0..0);
    let mut candidates = page.rows.keys().copied().collect::<Vec<_>>();
    candidates.sort_unstable_by_key(|index| {
        std::cmp::Reverse(if *index < desired.start {
            desired.start - *index
        } else {
            index.saturating_sub(desired.end.saturating_sub(1))
        })
    });
    for index in candidates.into_iter().take(excess) {
        page.rows.remove(&index);
    }
}

/// Only clears the request cache; old display values and the total are kept until a new complete range arrives.
fn invalidate_page(page: &mut PageState) -> Result<(), ViewStateError> {
    page.revision = page
        .revision
        .checked_add(1)
        .ok_or(ViewStateError::SequenceExhausted)?;
    page.previous_total = page.previous_total.or(page.total);
    page.total = None;
    page.total_sequence = 0;
    page.rows.clear();
    page.pending.clear();
    page.queued.clear();
    if let Some(range) = &page.desired {
        page.queued.push(range.clone());
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../tests/unit/external_native_state.rs"]
mod tests;
