//! Consistency regression for the frozen tool catalog, core tool families, and endpoint scopes.
//!
//! Compiled as a submodule of `protocol` via `#[path]`, directly reusing production catalog and
//! tool-family mapping; the test implementation stays in `tests/unit/`, while src keeps only the
//! module declaration.
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use super::*;

/// The core tool count, endpoint partition, tool-family mapping, and removed-tool boundary in
/// the frozen catalog must stay consistent.
///
/// After withdrawing 13 pseudo-built-in units, `"kerminal"` is the only core provider; this also
/// asserts the global/session scope partition, known tool family mapping, and that removed names
/// do not appear in the catalog.
///
/// @author kongweiguang
#[test]
fn frozen_catalog_matches_core_families_and_endpoint_scopes() {
    let enabled = frozen_catalog()
        .tools
        .iter()
        .filter(|definition| definition.enabled && definition.exposed_to_mcp)
        .collect::<Vec<_>>();
    assert_eq!(enabled.len(), 23);

    let global = enabled
        .iter()
        .filter(|definition| !definition.agent_scoped)
        .map(|definition| definition.name.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(global.len(), 22);
    assert!(!global.contains(tool_names::KERMINAL_AGENT_TARGET_CONTEXT));
    assert!(!global.contains("ssh.exec"));

    // Anti-regression gate: all exposed built-in tool names must exactly match
    // `BUILTIN_TOOL_FAMILIES`, satisfy the cross-host safety rule (no dots, only [A-Za-z0-9_-],
    // length <= 64), and map to a known tool family.
    let catalog_names = enabled
        .iter()
        .map(|definition| definition.name.as_str())
        .collect::<BTreeSet<_>>();
    let table_names = BUILTIN_TOOL_FAMILIES
        .iter()
        .map(|(name, _)| *name)
        .collect::<BTreeSet<_>>();
    assert_eq!(
        catalog_names, table_names,
        "tool_catalog.json and protocol::BUILTIN_TOOL_FAMILIES must stay strictly aligned"
    );
    assert_eq!(
        BUILTIN_TOOL_FAMILIES.len(),
        enabled.len(),
        "BUILTIN_TOOL_FAMILIES must not contain duplicate entries"
    );
    for definition in &enabled {
        let valid_chars = (1..=64).contains(&definition.name.len())
            && definition
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        assert!(
            valid_chars && kerminal_plugin_protocol::is_valid_mcp_tool_name(&definition.name),
            "MCP tool name must satisfy cross-host pattern ^[A-Za-z0-9_-]{{1,64}}$: {}",
            definition.name
        );
        assert!(
            !definition.name.contains('.'),
            "MCP tool name must not contain dots: {}",
            definition.name
        );
        assert_ne!(
            tool_family(&definition.name),
            "unknown",
            "tool_family must explicitly map {}",
            definition.name
        );
    }

    let scoped_only = enabled
        .iter()
        .filter(|definition| definition.agent_scoped)
        .map(|definition| definition.name.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        scoped_only,
        BTreeSet::from([tool_names::KERMINAL_AGENT_TARGET_CONTEXT])
    );

    let families = enabled
        .iter()
        .map(|definition| tool_family(&definition.name))
        .collect::<BTreeSet<_>>();
    assert_eq!(
        families,
        BTreeSet::from([
            "agent-session",
            "config",
            "credentials",
            "discovery",
            "history",
            "hosts",
            "port-forward",
            "sftp",
            "ssh",
            "terminal",
        ])
    );
}
