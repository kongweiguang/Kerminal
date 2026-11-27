//! 快速选择只绑定一次可见快照，不将提示键发送到终端进程。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{ClipboardItem, Context, KeyDownEvent, SharedString};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_terminal::{
    QuickSelectFilter, QuickSelectMatch, filter_quick_select, find_quick_select,
    snapshot::RenderSnapshot,
};

use super::RootView;

/// 提示坐标只对生成时的 binding、revision 和视口有效。
pub(super) struct QuickSelectState {
    binding: UiSessionBinding,
    revision: u64,
    scrollback_offset: usize,
    matches: Arc<[QuickSelectMatch]>,
    prefix: String,
}

impl RootView {
    /// 使用当前会话的可见快照分配提示；没有命中时明确提示而不进入吞键状态。
    ///
    /// @author kongweiguang
    pub(super) fn start_quick_select(&mut self, cx: &mut Context<Self>) {
        let Some(binding) = self.logical_focused_pane_binding(cx) else {
            return;
        };
        let Some(snapshot) = self.terminal_snapshot_for_binding(&binding) else {
            return;
        };
        let revision = snapshot.revision;
        let scrollback_offset = snapshot.scrollback_offset;
        match find_quick_select(snapshot) {
            Ok(matches) if !matches.is_empty() => {
                self.quick_select = Some(QuickSelectState {
                    binding,
                    revision,
                    scrollback_offset,
                    matches: Arc::from(matches),
                    prefix: String::new(),
                });
            }
            Ok(_) => {
                self.status = Some(crate::locale::text(
                    "可见终端中没有可快速选择的内容。",
                    "There are no selectable items in the visible terminal.",
                ))
            }
            Err(error) => {
                self.status = Some(crate::locale::text(
                    format!("快速选择不可用：{error}"),
                    format!("Quick Select is unavailable: {error}"),
                ))
            }
        }
        self.refresh_transient_terminal(cx);
    }

    /// 按键必须来自原焦点；快照变动后旧坐标作废，选择文本只复制一次并退出。
    ///
    /// @author kongweiguang
    pub(super) fn handle_quick_select_key(
        &mut self,
        binding: &UiSessionBinding,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(state) = self.quick_select.as_ref() else {
            return false;
        };
        if &state.binding != binding {
            self.quick_select = None;
            self.refresh_transient_terminal(cx);
            return false;
        }
        let current = self
            .terminal_snapshot_for_binding(binding)
            .is_some_and(|snapshot| quick_snapshot_matches(state, snapshot));
        if !current {
            self.quick_select = None;
            self.status = Some(crate::locale::text(
                "终端内容已变化，请重新快速选择。",
                "Terminal content changed; start Quick Select again.",
            ));
            self.refresh_transient_terminal(cx);
            return true;
        }
        let key = event.keystroke.key.as_str();
        if key.eq_ignore_ascii_case("escape") {
            self.quick_select = None;
        } else if key.eq_ignore_ascii_case("backspace") {
            if let Some(state) = self.quick_select.as_mut() {
                state.prefix.pop();
            }
        } else if !event.keystroke.modifiers.control
            && !event.keystroke.modifiers.alt
            && !event.keystroke.modifiers.platform
            && let Some(character) = quick_label_character(event)
            && let Some(state) = self.quick_select.as_mut()
        {
            state.prefix.push(character);
            match filter_quick_select(&state.matches, &state.prefix) {
                QuickSelectFilter::Exact(selected) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(selected.text));
                    self.quick_select = None;
                }
                QuickSelectFilter::Candidates(candidates) if candidates.is_empty() => {
                    state.prefix.pop();
                }
                QuickSelectFilter::Candidates(_) => {}
            }
        }
        self.refresh_transient_terminal(cx);
        true
    }

    /// 提示状态期间拒绝同一目标的任何平台文本或粘贴事件，防止 IME 和异步回调绕过按键门禁。
    ///
    /// @author kongweiguang
    pub(super) fn quick_select_blocks_input(&self, binding: &UiSessionBinding) -> bool {
        self.quick_select
            .as_ref()
            .is_some_and(|state| &state.binding == binding)
    }

    /// 输入所有者失焦、退出或重连时丢弃短暂提示，避免旧视图恢复后接收后续按键。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_quick_select_for_session(
        &mut self,
        session_id: &kerminal_domain::identity::SessionId,
        cx: &mut Context<Self>,
    ) {
        if self
            .quick_select
            .as_ref()
            .is_some_and(|state| &state.binding.session_id == session_id)
        {
            self.quick_select = None;
            self.refresh_transient_terminal(cx);
        }
    }

    /// 只把同一有效快照的提示交给 Canvas，异步输出不能让旧位置覆盖新内容。
    ///
    /// @author kongweiguang
    pub(super) fn quick_select_frame(
        &self,
        binding: Option<&UiSessionBinding>,
        snapshot: &RenderSnapshot,
    ) -> (Arc<[QuickSelectMatch]>, SharedString) {
        self.quick_select
            .as_ref()
            .filter(|state| {
                Some(&state.binding) == binding && quick_snapshot_matches(state, snapshot)
            })
            .map(|state| (state.matches.clone(), state.prefix.clone().into()))
            .unwrap_or_else(|| (Arc::from([]), SharedString::default()))
    }
}

/// 两个快照条件共同阻止重绘或视口变化后继续使用旧的提示坐标。
///
/// @author kongweiguang
fn quick_snapshot_matches(state: &QuickSelectState, snapshot: &RenderSnapshot) -> bool {
    state.binding.session_id == snapshot.session_id
        && state.revision == snapshot.revision
        && state.scrollback_offset == snapshot.scrollback_offset
}

/// 提示标签仅接受 ASCII 字母；平台字符优先可兼容大小写但不会把组合文本写入 PTY。
///
/// @author kongweiguang
fn quick_label_character(event: &KeyDownEvent) -> Option<char> {
    let value = event
        .keystroke
        .key_char
        .as_deref()
        .unwrap_or(&event.keystroke.key);
    let mut chars = value.chars();
    let character = chars.next()?;
    (chars.next().is_none() && character.is_ascii_alphabetic())
        .then(|| character.to_ascii_lowercase())
}
