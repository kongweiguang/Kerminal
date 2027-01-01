//! State regression of the paging probe, runnable independently of desktop and GPU.
//!
//! @author kongweiguang

#[path = "acceptance/plugins/native_probe/state.rs"]
mod state;

use state::{PageCache, PageRequest, PageResponse, ProbeRow};

/// Build pages with explicit provenance, covering real stale data across page turns.
fn page(id: u64, range: std::ops::Range<usize>) -> PageResponse {
    let rows = range
        .clone()
        .map(|index| ProbeRow::new(index, format!("title {index}"), format!("path {index}")))
        .collect();
    PageResponse::new(PageRequest::new(id, range), rows)
}

/// Keep the complete old page before the request completes, and use the latest viewport for the next request.
#[test]
fn preserves_previous_rows_and_coalesces_the_latest_viewport() {
    let mut cache = PageCache::new(100_000, page(0, 0..4)).unwrap();
    let requested = cache.request_visible(5..9).unwrap().unwrap();
    assert!(cache.is_pending());
    assert_eq!(requested.range(), 5..9);
    assert!(cache.request_visible(20..24).unwrap().is_none());
    let stale = cache.project(20..24);
    assert_eq!(
        stale.iter().map(ProbeRow::index).collect::<Vec<_>>(),
        vec![0, 1, 2, 3]
    );
    assert_eq!(stale[0].title(), "title 0");
    assert_eq!(stale[0].subtitle(), "path 0");
    cache.accept(page(requested.id(), 5..9)).unwrap();
    assert!(!cache.is_pending());
    assert_eq!(
        cache.request_visible(20..24).unwrap().unwrap().range(),
        20..24
    );
}

/// Late, line-missing and wrong-identity data must never override a real page already displayed.
#[test]
fn rejects_stale_and_invalid_pages_without_losing_existing_rows() {
    let mut cache = PageCache::new(100_000, page(0, 0..3)).unwrap();
    let request = cache.request_visible(50..53).unwrap().unwrap();
    assert!(cache.accept(page(request.id() + 1, 50..53)).is_err());
    assert!(cache.accept(page(request.id(), 50..52)).is_err());
    let wrong_rows = vec![ProbeRow::new(99, "wrong".into(), "wrong".into()); 3];
    assert!(
        cache
            .accept(PageResponse::new(request.clone(), wrong_rows))
            .is_err()
    );
    assert_eq!(
        cache
            .project(50..53)
            .iter()
            .map(ProbeRow::index)
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    cache.accept(page(request.id(), 50..53)).unwrap();
    assert!(cache.covers(&(50..53)));
    assert_eq!(
        cache
            .project(50..53)
            .iter()
            .map(ProbeRow::index)
            .collect::<Vec<_>>(),
        vec![50, 51, 52]
    );
}

/// Ranges must stay within one hundred thousand lines, and the first screen must also be completed real data.
#[test]
fn validates_boundaries_and_initial_data() {
    assert!(PageCache::new(100_000, page(0, 0..0)).is_err());
    let mut cache = PageCache::new(100_000, page(0, 0..2)).unwrap();
    assert!(cache.request_visible(100_000..100_001).is_err());
    assert!(cache.request_visible(10..10).is_err());
    assert_eq!(
        cache
            .request_visible(99_998..100_000)
            .unwrap()
            .unwrap()
            .range(),
        99_998..100_000
    );
}

/// When the viewport grows, keep existing rows; never impersonate not-yet-received new data with duplicate identities.
#[test]
fn expanding_viewport_does_not_duplicate_the_last_cached_row() {
    let mut cache = PageCache::new(100_000, page(0, 0..2)).unwrap();
    let request = cache.request_visible(20..24).unwrap().unwrap();
    assert_eq!(
        cache
            .project(20..24)
            .iter()
            .map(ProbeRow::index)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
    cache.accept(page(request.id(), 20..24)).unwrap();
    assert_eq!(
        cache
            .project(21..23)
            .iter()
            .map(ProbeRow::index)
            .collect::<Vec<_>>(),
        vec![21, 22]
    );
}
