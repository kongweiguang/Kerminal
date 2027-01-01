//! The external contributor identity shares the same entry point as the previous configuration, thereby preventing the toolbar from permanently restricting namespace naming.
//!
//! @author kongweiguang

use kerminal_application::{plugins::ToolId, preferences::ToolRailToolId};

/// The name must not be changed, and the plugin identity must not be lost during serialization.
#[test]
fn namespaced_tool_identity_round_trips_without_changing_builtins() {
    for value in [
        "sftp",
        "example.notes",
        "acme.notes/panel",
        "acme.notes-/panel",
        "acme.notes-",
    ] {
        let identity = ToolRailToolId::from_id(value).expect("valid identity");
        assert_eq!(identity.as_str(), value);
        let encoded = serde_json::to_string(&identity).expect("serialize");
        let decoded: ToolRailToolId = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, identity);
    }
}

/// The length of the identity must still comply with the rules defined by the publisher plugin syntax. It’s not allowed to use an excessively long length to conceal invalid namespace prefixes.
#[test]
fn identity_bounds_reject_paths_and_preserve_long_contributions() {
    let longest = format!("{}.{}/{}", "a".repeat(39), "a".repeat(63), "b".repeat(63));
    assert_eq!(ToolRailToolId::from_id(&longest).unwrap().as_str(), longest);
    assert!(ToolRailToolId::from_id(&"a".repeat(193)).is_err());
    for value in [
        "/panel",
        "acme.notes/",
        "acme.notes/a/b",
        "acme.notes/../x",
        "a/..",
        "a/ b",
    ] {
        assert!(ToolId::new(value).is_err(), "{value}");
    }
}
