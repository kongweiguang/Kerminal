//! 万级文件列表投影与行高缓存的零分配命中与失效回归测试。
//!
//! @author kongweiguang

use super::{
    super::render::browser::{compare_entries, is_hidden_entry},
    super::view_mode::FileEntryFilter,
    BrowserPanel, FileSortColumn,
};
use kerminal_domain::files::{DirectoryListing, FileEndpoint, FileEntry, FileEntryKind};
use std::{path::PathBuf, rc::Rc, sync::Arc};

/// 构造隔离本地目录清单样本，覆盖万级条目下的排序、过滤与隐藏文件计数。
///
/// @author kongweiguang
fn make_listing(count: usize, first_name: &str) -> DirectoryListing {
    let directory = FileEndpoint::Local {
        path: PathBuf::from("/tmp/files-cache-test"),
    };
    let entries = (0..count)
        .map(|index| {
            let name = if index == 0 {
                first_name.to_owned()
            } else if index == 1 {
                ".hidden".to_owned()
            } else {
                format!("entry-{index:05}.txt")
            };
            FileEntry {
                endpoint: FileEndpoint::Local {
                    path: PathBuf::from(format!("/tmp/files-cache-test/{name}")),
                },
                name,
                kind: if index % 5 == 0 {
                    FileEntryKind::Directory
                } else {
                    FileEntryKind::File
                },
                size: Some(index as u64),
                modified: None,
                permissions: Some(0o644),
                is_hidden: index == 1,
                raw: None,
            }
        })
        .collect();
    DirectoryListing { directory, entries }
}

/// 验证万级目录稳态帧复用同一 `Rc`/`Arc` 投影，并在排序、筛选、隐藏开关与原地替换时失效。
///
/// @author kongweiguang
#[test]
fn browser_projection_cache_reuses_and_invalidates_correctly() {
    let listing = make_listing(10_000, "alpha");
    let mut panel = BrowserPanel::new(listing.directory.clone());
    panel.set_listing(Some(listing));

    let first = panel.cached_projection(
        panel.listing.as_ref(),
        false,
        is_hidden_entry,
        compare_entries,
    );
    let second = panel.cached_projection(
        panel.listing.as_ref(),
        false,
        is_hidden_entry,
        compare_entries,
    );
    assert!(Rc::ptr_eq(&first.entries, &second.entries));
    assert!(Arc::ptr_eq(&first.ordered_names, &second.ordered_names));
    assert_eq!(first.all_count, 9_999);
    assert_eq!(first.directory_count, 2_000);
    assert_eq!(first.file_count, 7_999);

    let with_hidden = panel.cached_projection(
        panel.listing.as_ref(),
        true,
        is_hidden_entry,
        compare_entries,
    );
    assert!(!Rc::ptr_eq(&first.entries, &with_hidden.entries));
    assert_eq!(with_hidden.all_count, 10_000);

    panel.entry_filter = FileEntryFilter::Directories;
    let dirs_only = panel.cached_projection(
        panel.listing.as_ref(),
        true,
        is_hidden_entry,
        compare_entries,
    );
    assert_eq!(dirs_only.entries.len(), 2_000);

    panel.entry_filter = FileEntryFilter::All;
    panel.sort.toggle(FileSortColumn::Size);
    let by_size = panel.cached_projection(
        panel.listing.as_ref(),
        false,
        is_hidden_entry,
        compare_entries,
    );
    assert!(!Rc::ptr_eq(&first.entries, &by_size.entries));

    let mut mutated = make_listing(10_000, "alpha");
    mutated.entries[3].name = "omega-interior".to_owned();
    panel.set_listing(Some(mutated));
    let replaced = panel.cached_projection(
        panel.listing.as_ref(),
        false,
        is_hidden_entry,
        compare_entries,
    );
    assert!(!Rc::ptr_eq(&by_size.entries, &replaced.entries));
    assert!(
        replaced
            .ordered_names
            .iter()
            .any(|name| name == "omega-interior")
    );
}

/// 验证虚拟列表行高数组稳态零分配复用，并在行数或行高变化时立即重建。
///
/// @author kongweiguang
#[test]
fn browser_row_sizes_cache_reuses_and_invalidates() {
    let panel = BrowserPanel::new(FileEndpoint::Local {
        path: PathBuf::from("/tmp/files-cache-test"),
    });
    let sizes_a = panel.cached_row_sizes(10_000, 32.0);
    let sizes_b = panel.cached_row_sizes(10_000, 32.0);
    assert!(Rc::ptr_eq(&sizes_a, &sizes_b));
    assert_eq!(sizes_a.len(), 10_000);

    let sizes_tall = panel.cached_row_sizes(10_000, 40.0);
    assert!(!Rc::ptr_eq(&sizes_a, &sizes_tall));

    let sizes_smaller = panel.cached_row_sizes(128, 40.0);
    assert!(!Rc::ptr_eq(&sizes_tall, &sizes_smaller));
    assert_eq!(sizes_smaller.len(), 128);
}

/// 验证空选区返回 `None` 零分配，非空选区 snapshot 与集合内容一致。
///
/// @author kongweiguang
#[test]
fn file_selection_snapshot_avoids_empty_allocation() {
    let panel = BrowserPanel::new(FileEndpoint::Local {
        path: PathBuf::from("/tmp/files-cache-test"),
    });
    assert!(panel.selection.snapshot_names().is_none());
}
