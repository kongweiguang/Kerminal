//! The actual column width of the file browser and the external regression of the metadata time projection.
//!
//! @author kongweiguang

use super::*;

/// Only construct the existing metadata contract to avoid testing dependencies on the file system clock or real connections.
///
/// @author kongweiguang
fn entry(endpoint: FileEndpoint, modified: Option<&str>) -> FileEntry {
    FileEntry {
        endpoint,
        name: "sample.txt".to_owned(),
        kind: FileEntryKind::File,
        size: Some(64),
        modified: modified.map(str::to_owned),
        permissions: None,
        is_hidden: false,
        raw: None,
    }
}

/// The expected values are generated according to the host's local time zone and current year format rules, to avoid testing dependencies on the host's fixed time zone.
///
/// @author kongweiguang
fn expected_local_modified(timestamp: DateTime<Utc>) -> String {
    let local = timestamp.with_timezone(&Local);
    if local.year() == Local::now().year() {
        local.format("%m-%d %H:%M").to_string()
    } else {
        local.format("%Y-%m-%d").to_string()
    }
}

/// The regular width follows the same pattern as the “main” element, with the permission column not being displayed when the width is less than 540px.
///
/// @author kongweiguang
#[test]
fn dock_width_keeps_size_and_modified_columns() {
    for width in [400., 480., 500., 520., 539.] {
        let columns = FileTableColumns::for_width(px(width));
        assert!(columns.size);
        assert!(columns.modified);
        assert!(!columns.permissions);
    }
}

/// Only the names are retained when the width is extremely narrow. When the width reaches 320px, the recovery time is restored. When the width reaches 400px, both the recovery time and the size of the columns are restored.
///
/// @author kongweiguang
#[test]
fn narrow_width_reduces_metadata_before_name_space() {
    for width in [0., 220., 240., 319.] {
        let columns = FileTableColumns::for_width(px(width));
        assert!(!columns.size);
        assert!(!columns.modified);
        assert!(!columns.permissions);
    }
    for width in [320., 399.] {
        let columns = FileTableColumns::for_width(px(width));
        assert!(!columns.size);
        assert!(columns.modified);
        assert!(!columns.permissions);
    }
    let columns = FileTableColumns::for_width(px(400.));
    assert!(columns.size);
    assert!(columns.modified);
    assert!(!columns.permissions);
}

/// The permission column should be displayed starting from 540px in size. Below the breakpoint, the name, size, and time columns should remain intact.
///
/// @author kongweiguang
#[test]
fn right_dock_width_keeps_permission_column_reachable() {
    for width in [540., 600., 640., 670., 680.] {
        let columns = FileTableColumns::for_width(px(width));
        assert!(columns.size && columns.modified && columns.permissions);
    }
    for width in [400., 500., 539.] {
        let columns = FileTableColumns::for_width(px(width));
        assert!(columns.size && columns.modified && !columns.permissions);
    }
}

/// The Local/SFTP duration in nanoseconds for the same moment must be displayed along with the total duration of the container in seconds. Do not assume that the units will be inferred based on the length of the strings.
///
/// @author kongweiguang
#[test]
fn endpoint_timestamp_units_project_the_same_local_time() {
    let local = entry(
        FileEndpoint::Local {
            path: PathBuf::from("sample.txt"),
        },
        Some("1700000000123456789"),
    );
    let remote = entry(
        FileEndpoint::remote(kerminal_core::model::identity::HostId::new(), "/sample.txt").unwrap(),
        Some("1700000000123456789"),
    );
    let container = entry(
        FileEndpoint::Container {
            host_id: None,
            runtime: kerminal_core::model::files::ContainerRuntime::Docker,
            container_id: "test-container".to_owned(),
            path: RemotePath::parse_container("/sample.txt").unwrap(),
        },
        Some("1700000000"),
    );
    for value in [local, remote, container] {
        let timestamp = file_modified_timestamp(&value).unwrap();
        assert_eq!(
            format_file_modified(&value),
            expected_local_modified(timestamp)
        );
        assert_eq!(
            format_file_modified_tooltip(&value),
            timestamp
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        );
    }
}

/// The nanosecond remainder and leap day are handled by the library. Values that are missing, invalid, or exceed the specified display range must be clearly marked as placeholders.
///
/// @author kongweiguang
#[test]
fn invalid_or_out_of_range_metadata_never_fabricates_a_date() {
    for modified in [None, Some(""), Some("invalid"), Some("i128 overflow")] {
        let value = entry(
            FileEndpoint::Local {
                path: PathBuf::from("sample.txt"),
            },
            modified,
        );
        assert_eq!(format_file_modified(&value), "—");
    }
    for raw in ["0", "951782400000000001"] {
        let value = entry(
            FileEndpoint::Local {
                path: PathBuf::from("sample.txt"),
            },
            Some(raw),
        );
        assert_eq!(
            format_file_modified(&value),
            expected_local_modified(file_modified_timestamp(&value).unwrap())
        );
    }
    for raw in [
        "253402300800000000000",
        "170141183460469231731687303715884105727",
        "170141183460469231731687303715884105728",
    ] {
        let value = entry(
            FileEndpoint::Local {
                path: PathBuf::from("sample.txt"),
            },
            Some(raw),
        );
        assert_eq!(format_file_modified(&value), "—");
    }
}

/// In the table, the POSIX mode field contains special bits. The type of each entry is indicated by the first character of the directory, file, or link name.
///
/// @author kongweiguang
#[test]
fn symbolic_permissions_show_entry_type_and_special_bits() {
    use kerminal_core::model::files::FileEntryKind;

    assert_eq!(
        crate::features::files::permissions::format_posix_mode(FileEntryKind::Directory, 0o755),
        "drwxr-xr-x"
    );
    assert_eq!(
        crate::features::files::permissions::format_posix_mode(FileEntryKind::File, 0o4755),
        "-rwsr-xr-x"
    );
    assert_eq!(
        crate::features::files::permissions::format_posix_mode(FileEntryKind::Symlink, 0o777),
        "lrwxrwxrwx"
    );
}
