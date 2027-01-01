//! The pagination status of the P0.4 probe, which does not depend on GPUI or process transmission.
//!
//! @author kongweiguang

use std::ops::Range;

/// The identity of the row is provided by the data source; the scrolling position cannot replace this identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeRow {
    index: usize,
    title: String,
    subtitle: String,
}

impl ProbeRow {
    /// The complete row is created by the RPC adapter, preventing the UI from generating fake row contents when necessary data is missing.
    pub fn new(index: usize, title: String, subtitle: String) -> Self {
        Self {
            index,
            title,
            subtitle,
        }
    }

    /// Verify the stability of the identity by comparing it with the expected response range. This helps prevent incorrect pages from contaminating the existing content.
    pub fn index(&self) -> usize {
        self.index
    }

    /// Return the title of the data source. The data will not be recalculated or read during rendering.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The subtitle and the main title come from the same response. All data from the previous screen remains intact.
    pub fn subtitle(&self) -> &str {
        &self.subtitle
    }
}

/// RPC requests are limited to the actual visible range. IDs are used to distinguish between late responses and duplicate requests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageRequest {
    id: u64,
    range: Range<usize>,
}

impl PageRequest {
    /// It means that the protocols used for both preheating and frame-by-frame visualization requests are the same.
    pub fn new(id: u64, range: Range<usize>) -> Self {
        Self { id, range }
    }

    /// The request identity is used for verifying cross-process acknowledgments.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Return to the semi-open interval, which coincides with the boundary of the GPUI’s visible range.
    pub fn range(&self) -> Range<usize> {
        self.range.clone()
    }
}

/// The receipt retains the original request information; the recipient still needs to verify each item individually.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageResponse {
    request: PageRequest,
    rows: Vec<ProbeRow>,
}

impl PageResponse {
    /// The RPC transmission only encapsulates the return values. Verifying the ownership of a particular page is left to the state owner.
    pub fn new(request: PageRequest, rows: Vec<ProbeRow>) -> Self {
        Self { request, rows }
    }
}

/// Only one ongoing request and one page of actual data can be retained at a time, to avoid clearing old content during scrolling.
#[derive(Debug)]
pub struct PageCache {
    total: usize,
    page: PageResponse,
    pending: Option<PageRequest>,
    next_id: u64,
}

impl PageCache {
    /// The first screen must be successfully pulled by the same RPC to avoid creating empty placeholder rows.
    pub fn new(total: usize, initial: PageResponse) -> Result<Self, &'static str> {
        Self::validate_page(total, &initial)?;
        Ok(Self {
            total,
            next_id: initial.request.id.saturating_add(1),
            page: initial,
            pending: None,
        })
    }

    /// Only one visual range can be requested at a time. The overlapping parts within the middle range will be automatically merged into the next request.
    pub fn request_visible(
        &mut self,
        visible: Range<usize>,
    ) -> Result<Option<PageRequest>, &'static str> {
        if visible.start >= visible.end || visible.end > self.total {
            return Err("invalid visible range");
        }
        if self.pending.is_some()
            || (self.page.request.range.start <= visible.start
                && self.page.request.range.end >= visible.end)
        {
            return Ok(None);
        }
        let request = PageRequest::new(self.next_id, visible);
        self.next_id = self.next_id.checked_add(1).ok_or("request id exhausted")?;
        self.pending = Some(request.clone());
        Ok(Some(request))
    }

    /// Only accepts responses that match the requested data and whose identity is confirmed at each step. If the request fails, the old page remains available for use.
    pub fn accept(&mut self, response: PageResponse) -> Result<(), &'static str> {
        if self.pending.as_ref() != Some(&response.request) {
            return Err("stale or mismatched response");
        }
        Self::validate_page(self.total, &response)?;
        self.pending = None;
        self.page = response;
        Ok(())
    }

    /// When no hit occurs, the actual rows from the previous page are used; when the viewport expands, old rows are not reused to fill new positions.
    pub fn project(&self, visible: Range<usize>) -> Vec<ProbeRow> {
        let page_range = &self.page.request.range;
        if page_range.start <= visible.start && page_range.end >= visible.end {
            visible
                .map(|index| self.page.rows[index - page_range.start].clone())
                .collect()
        } else {
            self.page.rows.iter().take(visible.len()).cloned().collect()
        }
    }

    /// Feedback whether caching is used for the current range, to distinguish between pages that were refreshed during different periods.
    pub fn covers(&self, visible: &Range<usize>) -> bool {
        self.page.request.range.start <= visible.start && self.page.request.range.end >= visible.end
    }

    /// Wait for the last RPC before ending the measurement process. This ensures that any incomplete pages are not counted as successful results.
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Verify the boundaries based on semi-open intervals and row identities. No exceptions are allowed to replace the previous page.
    fn validate_page(total: usize, page: &PageResponse) -> Result<(), &'static str> {
        let range = &page.request.range;
        if range.start >= range.end
            || range.end > total
            || page.rows.len() != range.end - range.start
        {
            return Err("invalid page range or row count");
        }
        if page
            .rows
            .iter()
            .enumerate()
            .any(|(offset, row)| row.index != range.start + offset)
        {
            return Err("page row identity mismatch");
        }
        Ok(())
    }
}
