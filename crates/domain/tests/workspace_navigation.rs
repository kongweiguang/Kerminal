//! 几何导航和分屏比例调整的独立领域回归。
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use kerminal_domain::{
    connections::SshHostKeyPolicy,
    identity::PaneId,
    sessions::{SerialDisplayOptions, SerialLineControl, SerialLineEnding},
    workspace::{
        PaneNavigationDirection as Nav, SplitDirection as Axis, TerminalLayoutNode as Node,
        WorkspaceLayoutError,
    },
};

/// 使用稳定身份构造布局，避免测试依赖随机 UUID。
fn pane(id: &str) -> Node {
    Node::pane(PaneId::parse(id).expect("valid test pane"))
}

/// 显式构造嵌套方向及权重，覆盖同层与跨层计算。
fn split(id: &str, axis: Axis, children: Vec<Node>, weights: &[(&str, f64)]) -> Node {
    Node::Split {
        id: id.to_owned(),
        direction: axis,
        children,
        sizes: (!weights.is_empty()).then(|| {
            weights
                .iter()
                .map(|(id, weight)| ((*id).to_owned(), *weight))
                .collect()
        }),
    }
}

/// 从指定布局提取权重，允许验证不变项和原权重尺度。
fn sizes(layout: &Node) -> &BTreeMap<String, f64> {
    let Node::Split {
        sizes: Some(sizes), ..
    } = layout
    else {
        panic!("weighted split expected")
    };
    sizes
}

/// 不等高的嵌套列必须按真实重叠选相邻 pane，不能只按树遍历顺序选择。
#[test]
fn navigation_projects_nested_weighted_layout_in_all_directions() {
    let layout = split(
        "root",
        Axis::Horizontal,
        vec![
            split(
                "left",
                Axis::Vertical,
                vec![pane("a"), pane("b")],
                &[("a", 6.0), ("b", 4.0)],
            ),
            split(
                "right",
                Axis::Vertical,
                vec![pane("c"), pane("d")],
                &[("c", 2.0), ("d", 8.0)],
            ),
        ],
        &[("left", 4.0), ("right", 6.0)],
    );
    let id = |value| PaneId::parse(value).expect("valid test pane");
    assert_eq!(layout.adjacent_pane(&id("a"), Nav::Right), Some(id("d")));
    assert_eq!(layout.adjacent_pane(&id("b"), Nav::Right), Some(id("d")));
    assert_eq!(layout.adjacent_pane(&id("c"), Nav::Left), Some(id("a")));
    assert_eq!(layout.adjacent_pane(&id("c"), Nav::Down), Some(id("d")));
    assert_eq!(layout.adjacent_pane(&id("b"), Nav::Up), Some(id("a")));
    assert_eq!(layout.adjacent_pane(&id("c"), Nav::Up), None);
    assert_eq!(layout.adjacent_pane(&id("missing"), Nav::Left), None);
}

/// 先调整最近同轴祖先，边缘无兄弟时继续向上寻找对应方向的分隔线。
#[test]
fn adjustment_uses_nearest_available_ancestor_and_preserves_weight_sums() {
    let layout = split(
        "root",
        Axis::Horizontal,
        vec![
            split(
                "inner",
                Axis::Horizontal,
                vec![pane("a"), pane("b")],
                &[("a", 20.0), ("b", 30.0)],
            ),
            pane("c"),
            pane("d"),
        ],
        &[("inner", 40.0), ("c", 35.0), ("d", 25.0)],
    );
    let id = |value| PaneId::parse(value).expect("valid test pane");
    let next = layout
        .adjust_pane_split_ratio(&id("a"), Nav::Right, 10.0)
        .expect("valid")
        .expect("inner split");
    let Node::Split { children, .. } = &next else {
        panic!("root")
    };
    assert_eq!(sizes(&children[0])["a"], 25.0);
    assert_eq!(sizes(&children[0])["b"], 25.0);
    assert_eq!(sizes(&next), sizes(&layout));

    let next = layout
        .adjust_pane_split_ratio(&id("b"), Nav::Right, 10.0)
        .expect("valid")
        .expect("root split");
    assert_eq!(sizes(&next)["inner"], 50.0);
    assert_eq!(sizes(&next)["c"], 25.0);
    assert_eq!(sizes(&next)["d"], 25.0);
    assert_eq!(sizes(&next).values().sum::<f64>(), 100.0);
    assert_eq!(
        layout.adjust_pane_split_ratio(&id("a"), Nav::Up, 5.0),
        Ok(None)
    );
}

/// 极端调整会夹住两侧，非法权重与缺失 pane 则不会伪装为成功。
#[test]
fn adjustment_clamps_and_rejects_impossible_or_invalid_inputs() {
    let id = |value| PaneId::parse(value).expect("valid test pane");
    let layout = split("root", Axis::Vertical, vec![pane("a"), pane("b")], &[]);
    let next = layout
        .adjust_pane_split_ratio(&id("a"), Nav::Down, 1000.0)
        .expect("valid")
        .expect("split");
    assert!((sizes(&next)["a"] - 0.9).abs() < 1e-12);
    assert!((sizes(&next)["b"] - 0.1).abs() < 1e-12);
    let next = layout
        .adjust_pane_split_ratio(&id("b"), Nav::Up, -1000.0)
        .expect("valid")
        .expect("split");
    assert!((sizes(&next)["b"] - 0.1).abs() < 1e-12);
    assert!(matches!(
        layout.adjust_pane_split_ratio(&id("a"), Nav::Down, f64::NAN),
        Err(WorkspaceLayoutError::InvalidStructure(_))
    ));
    assert_eq!(
        layout.adjust_pane_split_ratio(&id("missing"), Nav::Down, 1.0),
        Err(WorkspaceLayoutError::PaneNotFound(id("missing")))
    );
    let crowded = split(
        "crowded",
        Axis::Horizontal,
        vec![pane("a"), pane("b"), pane("c")],
        &[("a", 0.04), ("b", 0.05), ("c", 0.91)],
    );
    assert_eq!(
        crowded.adjust_pane_split_ratio(&id("a"), Nav::Right, 5.0),
        Err(WorkspaceLayoutError::InvalidSplitSizes(
            "crowded".to_owned()
        ))
    );
}

/// 权重允许使用极大有限值，投影不应因求和溢出丢失邻接关系。
#[test]
fn navigation_normalizes_large_weights_and_rejects_invalid_layout() {
    let id = |value| PaneId::parse(value).expect("valid test pane");
    let layout = split(
        "wide",
        Axis::Horizontal,
        vec![pane("a"), pane("b")],
        &[("a", f64::MAX), ("b", f64::MAX)],
    );
    assert_eq!(layout.adjacent_pane(&id("a"), Nav::Right), Some(id("b")));
    assert_eq!(
        layout.adjust_pane_split_ratio(&id("a"), Nav::Right, 5.0),
        Err(WorkspaceLayoutError::InvalidSplitSizes("wide".to_owned()))
    );
    let duplicate = split("invalid", Axis::Horizontal, vec![pane("a"), pane("a")], &[]);
    assert_eq!(duplicate.adjacent_pane(&id("a"), Nav::Right), None);
}

/// 主机密钥策略的持久化名称与默认值固定，便于后续配置适配器复用。
#[test]
fn ssh_host_key_policy_has_stable_defaults_and_names() {
    assert_eq!(SshHostKeyPolicy::default(), SshHostKeyPolicy::AutoTrust);
    assert_eq!(
        serde_json::to_string(&SshHostKeyPolicy::AutoTrust).expect("encode"),
        "\"autoTrust\""
    );
    assert_eq!(
        serde_json::from_str::<SshHostKeyPolicy>("\"strict\"").expect("decode"),
        SshHostKeyPolicy::Strict
    );
    assert!(serde_json::from_str::<SshHostKeyPolicy>("\"unknown\"").is_err());
}

/// 缺省串口控制保持线路状态，显示行为采用无附加处理的 LF。
#[test]
fn serial_debug_contract_has_safe_defaults() {
    let display = SerialDisplayOptions::default();
    assert_eq!(display.line_ending, SerialLineEnding::Lf);
    assert!(
        !display.hex_view && !display.hex_send && !display.show_timestamps && !display.local_echo
    );
    assert_eq!(
        SerialLineControl::default(),
        SerialLineControl {
            dtr: None,
            rts: None
        }
    );
}
