//! Pure parsing regressions for plugin acceptance X11 process evidence.
//!
//! @author kongweiguang

use super::{ProcessStatus, matches_command, normalize_display, parse_status, server_is_owned};

/// Reject remote displays, other screens, or prefix/suffix confusion, avoiding identifying ordinary desktops as private Xvfb.
///
/// @author kongweiguang
#[test]
fn local_display_is_normalized_without_accepting_remote_forms() {
    assert_eq!(normalize_display(":99"), Some(":99"));
    assert_eq!(normalize_display(":99.0"), Some(":99"));
    for invalid in [
        "",
        ":",
        ":99.1",
        ":99.00",
        "localhost:99",
        "unix:99",
        ":99x",
        ":-1",
        ":4294967296",
    ] {
        assert_eq!(normalize_display(invalid), None, "{invalid}");
    }
}

/// Compare NUL-separated arguments item by item; substrings in other display or TCP options cannot count as valid evidence.
///
/// @author kongweiguang
#[test]
fn command_requires_exact_xvfb_display_and_tcp_disable() {
    assert!(matches_command(
        b"/usr/bin/Xvfb\0:99\0-screen\0\x30\0-nolisten\0tcp\0",
        ":99"
    ));
    assert!(matches_command(b"Xvfb\0:99.0\0-nolisten\0tcp\0", ":99"));
    for command in [
        b"/usr/bin/Xvfb\0:990\0-nolisten\0tcp\0".as_slice(),
        b"/usr/bin/not-Xvfb\0:99\0-nolisten\0tcp\0",
        b"/usr/bin/Xvfb\0:99\0-nolisten\0unix\0",
        b"/usr/bin/Xvfb\0:99\0-nolisten\0tcp\0-listen\0tcp\0",
        b"/usr/bin/Xvfb\0:99\0-nolisten\0tcp",
    ] {
        assert!(!matches_command(command, ":99"));
    }
}

/// The full four-field UID and single PPid are required ownership inputs; on corruption never fall back to defaults.
///
/// @author kongweiguang
#[test]
fn status_requires_unique_parent_and_all_uid_fields() {
    assert_eq!(
        parse_status("Name:\tXvfb\nPPid:\t12\nUid:\t1000\t1000\t1000\t1000\n"),
        Some(ProcessStatus {
            parent_pid: 12,
            uids: [1000; 4]
        })
    );
    assert!(parse_status("PPid: 12\nUid: 1000 1000 1000\n").is_none());
    assert!(parse_status("PPid: 12\nPPid: 13\nUid: 1000 1000 1000 1000\n").is_none());
    assert!(parse_status("PPid: 12\nUid: 1000 1000 1000 1000 1000\n").is_none());
}

/// Even when display and arguments match, reject other users, PID 1, or services outside the ancestor chain.
///
/// @author kongweiguang
#[test]
fn server_must_be_a_same_uid_sibling_of_an_actual_ancestor() {
    let current = ProcessStatus {
        parent_pid: 20,
        uids: [1000; 4],
    };
    let parents = [20, 12, 8];
    assert!(server_is_owned(
        &ProcessStatus {
            parent_pid: 12,
            uids: [1000; 4]
        },
        &current,
        &parents
    ));
    assert!(!server_is_owned(
        &ProcessStatus {
            parent_pid: 1,
            uids: [1000; 4]
        },
        &current,
        &[1, 20]
    ));
    assert!(!server_is_owned(
        &ProcessStatus {
            parent_pid: 21,
            uids: [1000; 4]
        },
        &current,
        &parents
    ));
    assert!(!server_is_owned(
        &ProcessStatus {
            parent_pid: 12,
            uids: [1001; 4]
        },
        &current,
        &parents
    ));
}
