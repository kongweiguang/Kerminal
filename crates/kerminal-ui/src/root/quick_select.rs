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

use super::{
    RootView,
    terminal_viewport::{copy_frame_matches, verify_live_copy_frame},
};

/// 提示坐标只对生成时的 binding、revision 和视口有效。
pub(super) struct QuickSelectState {
    binding: UiSessionBinding,
    captured: RenderSnapshot,
    verification: Option<gpui_kit::Task<()>>,
    matches: Arc<[QuickSelectMatch]>,
    prefix: String,
}

impl RootView {
    /// 使用当前会话（含断开/退出后的只读历史终端）的可见快照分配提示；没有命中时明确提示而不进入吞键状态。
    ///
    /// @author kongweiguang
    pub(super) fn start_quick_select(&mut self, cx: &mut Context<Self>) {
        let Some(binding) = self
            .logical_focused_pane_binding(cx)
            .or_else(|| self.logical_focused_terminal_view_binding(cx))
        else {
            return;
        };
        let Some(snapshot) = self.terminal_snapshot_for_binding(&binding) else {
            return;
        };
        match find_quick_select(snapshot) {
            Ok(matches) if !matches.is_empty() => {
                self.quick_select = Some(QuickSelectState {
                    binding,
                    captured: snapshot.clone(),
                    verification: None,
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
        } else if state.verification.is_some() {
            return true;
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
                    self.commit_quick_select(selected.text, cx);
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

    /// 最后一个提示键只发起一次引擎核对。退出或重新选择会撤销旧任务的剪贴板写入资格。
    ///
    /// @author kongweiguang
    fn commit_quick_select(&mut self, text: String, cx: &mut Context<Self>) {
        let Some(state) = self.quick_select.as_mut() else {
            return;
        };
        let binding = state.binding.clone();
        let query_binding = binding.clone();
        let captured = state.captured.clone();
        let matches = state.matches.clone();
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        state.verification = Some(cx.spawn(async move |root, cx| {
            let verified = executor
                .run(move |_| async move {
                    verify_live_copy_frame(sessions.as_ref(), &query_binding, &captured).await
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                let Some(state) = root
                    .quick_select
                    .as_ref()
                    .filter(|state| Arc::ptr_eq(&state.matches, &matches))
                else {
                    return;
                };
                if state.can_commit(
                    root.logical_focused_pane_binding(cx).as_ref(),
                    root.terminal_snapshot_for_binding(&binding),
                    verified,
                ) {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                } else {
                    root.status = Some(crate::locale::text(
                        "终端目标或内容已变化，快速选择已取消复制。",
                        "The terminal target or content changed. Quick Select cancelled the copy.",
                    ));
                }
                root.quick_select = None;
                root.refresh_transient_terminal(cx);
            });
        }));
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

impl QuickSelectState {
    /// 运行态核对结果与当前 UI 投影须同时有效，避免回执排队期间又换了焦点或视口。
    fn can_commit(
        &self,
        focus: Option<&UiSessionBinding>,
        frame: Option<&RenderSnapshot>,
        verified: kerminal_application::AppResult<()>,
    ) -> bool {
        focus == Some(&self.binding)
            && verified.is_ok()
            && frame.is_some_and(|frame| quick_snapshot_matches(self, frame))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_quick_select.rs"]
mod tests;

/// 两个快照条件共同阻止重绘或视口变化后继续使用旧的提示坐标。
///
/// @author kongweiguang
fn quick_snapshot_matches(state: &QuickSelectState, snapshot: &RenderSnapshot) -> bool {
    state.binding.session_id == snapshot.session_id && copy_frame_matches(&state.captured, snapshot)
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
