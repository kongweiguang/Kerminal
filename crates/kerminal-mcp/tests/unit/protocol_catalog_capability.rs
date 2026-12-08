//! 冻结工具目录与核心工具族、端点作用域的一致性回归。
//!
//! 通过 `#[path]` 作为 `protocol` 的子模块编译，直接复用生产目录与工具族映射；
//! 测试实现留在 `tests/unit/`，src 仅保留模块声明。
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use super::*;

/// 冻结目录中的核心工具数量、端点划分、工具族映射与已移除工具边界必须保持一致。
///
/// 撤回 13 个伪内置单元后，`"kerminal"` 为唯一核心提供方；这里同时断言
/// 全局/会话作用域划分、已知工具家族映射以及已移除名称不会出现在目录中。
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

    // 防回归门禁：所有暴露的内置工具名必须与 `tool_names::ALL_BUILTIN` 精确一致，
    // 且满足跨宿主安全规则（无点号、仅 [A-Za-z0-9_-]、长度 <= 64）并映射到已知工具族。
    let catalog_names = enabled
        .iter()
        .map(|definition| definition.name.as_str())
        .collect::<BTreeSet<_>>();
    let constant_names = tool_names::ALL_BUILTIN
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    assert_eq!(
        catalog_names, constant_names,
        "tool_catalog.json and protocol::tool_names::ALL_BUILTIN must stay strictly aligned"
    );
    for definition in &enabled {
        assert!(
            kerminal_plugin_protocol::is_valid_mcp_tool_name(&definition.name),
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
