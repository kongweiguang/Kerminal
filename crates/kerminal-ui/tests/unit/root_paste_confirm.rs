//! 多行粘贴预览与合并对跨平台换行和 Unicode 的约束。
//!
//! @author kongweiguang

use super::{PREVIEW_LINE_CHARS, input_target_matches, preview, single_line};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};

/// Windows、Unix 与孤立 CR 的混合内容按真实行数计数，末尾空行不能漏掉。
///
/// @author kongweiguang
#[test]
fn preview_counts_all_newline_forms_and_preserves_trailing_empty_line() {
    let (count, shown) = preview("一\r\n二\r三\n四\n");
    assert_eq!(count, 5);
    assert_eq!(shown, "一\n二\n三\n四");
}

/// 长 Unicode 行按字符截断，预览不拆分 UTF-8 字节并标明还有未显示内容。
///
/// @author kongweiguang
#[test]
fn preview_truncates_long_unicode_lines_on_character_boundaries() {
    let text = "字".repeat(PREVIEW_LINE_CHARS + 1);
    let (count, shown) = preview(&text);
    assert_eq!(count, 1);
    assert_eq!(shown, format!("{}…", "字".repeat(PREVIEW_LINE_CHARS)));
}

/// 同一 SessionId 重连、切换 pane 或替换输入实体都必须撤销原确认，防止过期粘贴。
///
/// @author kongweiguang
#[test]
fn confirmation_rejects_stale_binding_and_input_entity() {
    let original = UiSessionBinding {
        session_id: SessionId::new(),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
        session_generation: 1,
    };
    let mut reconnected = original.clone();
    reconnected.session_generation += 1;
    let mut moved = original.clone();
    moved.owner = SessionOwner::Ui {
        tab_id: TabId::new(),
        pane_id: PaneId::new(),
    };
    assert!(input_target_matches(
        &original,
        Some(&original),
        Some(&original),
        true
    ));
    assert!(!input_target_matches(
        &original,
        Some(&reconnected),
        Some(&reconnected),
        true
    ));
    assert!(!input_target_matches(
        &original,
        Some(&moved),
        Some(&original),
        true
    ));
    assert!(!input_target_matches(
        &original,
        Some(&original),
        Some(&original),
        false
    ));
    assert!(!input_target_matches(
        &original,
        None,
        Some(&original),
        true
    ));
}

/// CRLF 只合并一次，保留其余空白与尾随换行，避免悄悄改变相邻参数。
///
/// @author kongweiguang
#[test]
fn single_line_preserves_non_newline_text() {
    assert_eq!(single_line("a\r\nb\rc\nd\n"), "a b c d ");
}
